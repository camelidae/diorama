use crate::{DEADLINE, IDLE, Route, SOCKET, bind_socket};
use anyhow::{Context, Result, ensure};
use reqwest::{Certificate, Client};
use serde::Deserialize;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixStream},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep, timeout},
};

const IDENTITY: &str = "/run/identity";
const POLL: Duration = Duration::from_millis(150);

struct Api {
    client: Client,
    namespace: String,
}

#[derive(Deserialize)]
struct Replicas {
    replicas: u32,
}
#[derive(Deserialize)]
struct Scale {
    spec: Replicas,
    status: Replicas,
}

impl Api {
    async fn scale_request(
        &self,
        deployment: &str,
        desired: Option<u32>,
    ) -> Result<reqwest::Response> {
        let url = format!(
            "https://kubernetes.default.svc/apis/apps/v1/namespaces/{}/deployments/{deployment}/scale",
            self.namespace
        );
        let request = match desired {
            Some(n) => self
                .client
                .patch(url)
                .json(&serde_json::json!({"spec":{"replicas":n}}))
                .header("content-type", "application/merge-patch+json"),
            None => self.client.get(url),
        };
        let token = std::fs::read_to_string(format!("{IDENTITY}/token"))?;
        Ok(request.bearer_auth(token.trim()).send().await?)
    }

    async fn get_scale(&self, deployment: &str) -> Result<Option<Scale>> {
        let response = self.scale_request(deployment, None).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }

    async fn set_replicas(&self, deployment: &str, desired: u32) -> Result<()> {
        self.scale_request(deployment, Some(desired))
            .await?
            .error_for_status()?;
        Ok(())
    }
}

struct State {
    ready: bool,
    // Set on startup and before any attempted scale-up. Clear only after a confirmed downscale.
    reconcile_idle: bool,
    leases: usize,
    starting: Option<OwnedSemaphorePermit>,
    last_release: Instant,
}

struct Target {
    route: Route,
    state: Mutex<State>,
    connections: Semaphore,
}

struct Controller {
    api: Api,
    targets: Vec<Target>,
    // One startup at a time across all enrolled workloads. The timestamp also
    // bounds the rate of new scale-ups independently of gateway admission.
    last_start: Mutex<Option<Instant>>,
    startup_slot: Arc<Semaphore>,
}

impl Controller {
    async fn activate(&self, target: &Target, state: &mut State) -> Result<()> {
        // activate holds the route lock. A permit left here by a previous
        // request means its start failed or timed out; the reaper owns its drain.
        ensure!(state.starting.is_none(), "previous startup is draining");
        let permit = self.startup_slot.clone().acquire_owned().await?;
        let name = &target.route.deployment;
        let mut scale = self
            .api
            .get_scale(name)
            .await?
            .context("deployment missing")?;
        ensure!(
            scale.spec.replicas <= 1,
            "target is managed by another scaler"
        );
        state.starting = Some(permit);
        if scale.spec.replicas == 0 {
            // A request may arrive just after scale-down. Never send it to a
            // terminating pod still present in the Service routing table.
            while scale.status.replicas != 0 || reachable(&target.route).await {
                sleep(POLL).await;
                scale = self
                    .api
                    .get_scale(name)
                    .await?
                    .context("deployment removed during drain")?;
                ensure!(scale.spec.replicas == 0, "target changed during drain");
            }
            let mut budget = self.last_start.lock().await;
            if let Some(last) = *budget {
                tokio::time::sleep_until(last + Duration::from_secs(2)).await;
            }
            *budget = Some(Instant::now());
            self.api.set_replicas(name, 1).await?;
            eprintln!("scale up {name}");
        }
        while !reachable(&target.route).await {
            sleep(POLL).await;
        }
        state.starting.take();
        state.ready = true;
        Ok(())
    }

    async fn handle(&self, mut socket: UnixStream) -> Result<()> {
        // Resolve a bounded route key against the controller's own enrollment.
        let mut key = [0u8; 128];
        let len = timeout(Duration::from_secs(1), async {
            let len = usize::from(socket.read_u8().await?);
            ensure!(len > 0 && len <= key.len(), "invalid route key");
            socket.read_exact(&mut key[..len]).await?;
            Ok::<_, anyhow::Error>(len)
        })
        .await??;
        let target = self
            .targets
            .iter()
            .find(|t| t.route.path.as_bytes() == &key[..len])
            .context("unknown route")?;
        let _capacity = target.connections.try_acquire()?;
        timeout(DEADLINE, async {
            let mut state = target.state.lock().await;
            if !state.ready {
                state.reconcile_idle = true;
                self.activate(target, &mut state).await?;
            }
            state.leases += 1;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        // The gateway keeps this socket until the response body ends or the
        // caller disconnects. A gateway crash releases every outstanding lease.
        let mut failure = [0u8];
        let backend_failed = if socket.write_all(&[1]).await.is_ok() {
            matches!(socket.read(&mut failure).await, Ok(1)) && failure[0] == 1
        } else {
            false
        };
        let mut state = target.state.lock().await;
        state.leases -= 1;
        state.last_release = Instant::now();
        if backend_failed {
            state.ready = false;
        }
        Ok(())
    }

    async fn reap(&self, target: &Target) -> Result<()> {
        let Ok(mut state) = target.state.try_lock() else {
            return Ok(());
        };
        if state.leases != 0 || !state.reconcile_idle {
            return Ok(());
        }
        // A timed-out patch may already have created a pod. Drain it immediately
        // and keep the shared permit until both the scale status and Service agree.
        if state.starting.is_none() && state.last_release.elapsed() < IDLE {
            return Ok(());
        }
        state.ready = false;
        let name = &target.route.deployment;
        if let Some(scale) = self.api.get_scale(name).await? {
            if scale.spec.replicas == 1 {
                self.api.set_replicas(name, 0).await?;
                eprintln!("scale down {name}");
            }
            if state.starting.is_some() && (scale.spec.replicas != 0 || scale.status.replicas != 0)
            {
                return Ok(());
            }
        }
        // A deleted Deployment can still have a terminating Service endpoint.
        if state.starting.is_some() && reachable(&target.route).await {
            return Ok(());
        }
        state.starting.take();
        state.reconcile_idle = false;
        Ok(())
    }
}

async fn reachable(route: &Route) -> bool {
    matches!(
        timeout(
            Duration::from_millis(250),
            TcpStream::connect(route.backend)
        )
        .await,
        Ok(Ok(_))
    )
}

pub(super) async fn run(routes: Vec<Route>) -> Result<()> {
    let ca = std::fs::read(format!("{IDENTITY}/ca.crt"))?;
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .add_root_certificate(Certificate::from_pem(&ca)?)
        .build()?;
    let namespace = std::fs::read_to_string(format!("{IDENTITY}/namespace"))?
        .trim()
        .to_owned();
    let targets = routes
        .into_iter()
        .map(|route| Target {
            route,
            connections: Semaphore::new(8),
            state: Mutex::new(State {
                ready: false,
                reconcile_idle: true,
                leases: 0,
                starting: None,
                last_release: Instant::now(),
            }),
        })
        .collect();
    let controller = Arc::new(Controller {
        api: Api { client, namespace },
        targets,
        last_start: Mutex::new(None),
        startup_slot: Arc::new(Semaphore::new(1)),
    });
    let timer = controller.clone();
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_millis(250)).await;
            for target in &timer.targets {
                if let Err(e) = timer.reap(target).await {
                    eprintln!("idle reconciliation: {e:#}");
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
    let listener = bind_socket(Path::new(SOCKET))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o660))?;
    let limit = Arc::new(Semaphore::new(32));
    loop {
        let (socket, _) = listener.accept().await?;
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let controller = controller.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = controller.handle(socket).await {
                eprintln!("lease: {e:#}");
            }
        });
    }
}
