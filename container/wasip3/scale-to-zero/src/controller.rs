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
    base_url: String,
    token_path: std::path::PathBuf,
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
    /// Build the in-cluster client from the CA and namespace mounted in the controller.
    fn from_identity() -> Result<Self> {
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
        Ok(Self {
            client,
            base_url: "https://kubernetes.default.svc".to_owned(),
            token_path: format!("{IDENTITY}/token").into(),
            namespace,
        })
    }

    /// Address the scale subresource in the controller's namespace.
    fn scale_url(&self, deployment: &str) -> String {
        format!(
            "{}/apis/apps/v1/namespaces/{}/deployments/{deployment}/scale",
            self.base_url, self.namespace
        )
    }

    /// Reload the projected token for each request so rotation takes effect.
    async fn send_authenticated(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let token = tokio::fs::read_to_string(&self.token_path).await?;
        Ok(request.bearer_auth(token.trim()).send().await?)
    }

    async fn get_scale(&self, deployment: &str) -> Result<Option<Scale>> {
        let request = self.client.get(self.scale_url(deployment));
        let response = self.send_authenticated(request).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }

    async fn set_replicas(&self, deployment: &str, desired: u32) -> Result<()> {
        let request = self
            .client
            .patch(self.scale_url(deployment))
            .json(&serde_json::json!({"spec":{"replicas":desired}}))
            .header("content-type", "application/merge-patch+json");
        self.send_authenticated(request).await?.error_for_status()?;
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

impl Target {
    /// Reconcile on startup in case the previous controller left a Deployment running.
    fn new(route: Route) -> Self {
        Self {
            route,
            connections: Semaphore::new(8),
            state: Mutex::new(State {
                ready: false,
                reconcile_idle: true,
                leases: 0,
                starting: None,
                last_release: Instant::now(),
            }),
        }
    }
}

impl State {
    /// Failed starts drain immediately. Healthy targets get the full idle interval.
    fn due_for_downscale(&self) -> bool {
        self.leases == 0
            && self.reconcile_idle
            && (self.starting.is_some() || self.last_release.elapsed() >= IDLE)
    }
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
    /// Wait for the previous pod and its Service endpoint to drain before a cold start.
    async fn wait_for_drain(&self, route: &Route, mut scale: Scale) -> Result<()> {
        while scale.status.replicas != 0 || reachable(route).await {
            sleep(POLL).await;
            scale = self
                .api
                .get_scale(&route.deployment)
                .await?
                .context("deployment removed during drain")?;
            ensure!(scale.spec.replicas == 0, "target changed during drain");
        }
        Ok(())
    }

    /// Space scale-up attempts across routes, including attempts whose PATCH fails.
    async fn scale_up(&self, name: &str) -> Result<()> {
        let mut last_start = self.last_start.lock().await;
        if let Some(last) = *last_start {
            tokio::time::sleep_until(last + Duration::from_secs(2)).await;
        }
        *last_start = Some(Instant::now());
        self.api.set_replicas(name, 1).await?;
        eprintln!("scale up {name}");
        Ok(())
    }

    /// Hold the route lock through activation. After a failed start the reaper
    /// retains the shared startup permit until the workload has drained.
    async fn activate(&self, target: &Target, state: &mut State) -> Result<()> {
        ensure!(state.starting.is_none(), "previous startup is draining");
        let permit = self.startup_slot.clone().acquire_owned().await?;
        let name = &target.route.deployment;
        let scale = self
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
            self.wait_for_drain(&target.route, scale).await?;
            self.scale_up(name).await?;
        }
        while !reachable(&target.route).await {
            sleep(POLL).await;
        }
        state.starting.take();
        state.ready = true;
        Ok(())
    }

    /// Decode the gateway's length-prefixed key and resolve it to an enrolled route.
    async fn read_target(&self, socket: &mut UnixStream) -> Result<&Target> {
        let mut key = [0u8; 128];
        let len = usize::from(socket.read_u8().await?);
        ensure!(len > 0 && len <= key.len(), "invalid route key");
        socket.read_exact(&mut key[..len]).await?;
        self.targets
            .iter()
            .find(|t| t.route.path.as_bytes() == &key[..len])
            .context("unknown route")
    }

    /// Count a lease only after the backend is ready, under the same route lock.
    async fn acquire_lease(&self, target: &Target) -> Result<()> {
        let mut state = target.state.lock().await;
        if !state.ready {
            state.reconcile_idle = true;
            self.activate(target, &mut state).await?;
        }
        state.leases += 1;
        Ok(())
    }

    /// Keep the route's connection permit until the gateway releases the lease.
    async fn handle(&self, mut socket: UnixStream) -> Result<()> {
        let target = timeout(Duration::from_secs(1), self.read_target(&mut socket)).await??;
        let _capacity = target.connections.try_acquire()?;
        timeout(DEADLINE, self.acquire_lease(target)).await??;
        let backend_failed = wait_for_release(&mut socket).await;
        let mut state = target.state.lock().await;
        state.leases -= 1;
        state.last_release = Instant::now();
        if backend_failed {
            state.ready = false;
        }
        Ok(())
    }

    /// Reconcile an idle target without blocking on an activation in progress.
    async fn reap(&self, target: &Target) -> Result<()> {
        let Ok(mut state) = target.state.try_lock() else {
            return Ok(());
        };
        if !state.due_for_downscale() {
            return Ok(());
        }
        state.ready = false;
        let name = &target.route.deployment;
        if let Some(scale) = self.api.get_scale(name).await? {
            if scale.spec.replicas > 1 {
                // Another scaler owns this Deployment; release any held startup slot.
                state.starting.take();
                state.reconcile_idle = false;
                return Ok(());
            }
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

    /// Poll enrolled targets and back off after a reconciliation error.
    async fn reconcile_idle_targets(self: Arc<Self>) {
        loop {
            sleep(Duration::from_millis(250)).await;
            for target in &self.targets {
                if let Err(e) = self.reap(target).await {
                    eprintln!("idle reconciliation: {e:#}");
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// Accept gateway connections on the shared Unix socket, up to the controller-wide limit.
    async fn serve(self: Arc<Self>) -> Result<()> {
        let listener = bind_socket(Path::new(SOCKET))?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(SOCKET, std::fs::Permissions::from_mode(0o660))?;
        let limit = Arc::new(Semaphore::new(32));
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    eprintln!("controller accept error: {e}");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                },
            };
            let Ok(permit) = limit.clone().try_acquire_owned() else {
                continue;
            };
            let controller = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(e) = controller.handle(socket).await {
                    eprintln!("lease: {e:#}");
                }
            });
        }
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

/// Acknowledge the lease and wait for the gateway to close it or report a backend failure.
async fn wait_for_release(socket: &mut UnixStream) -> bool {
    let mut failure = [0u8];
    socket.write_all(&[1]).await.is_ok()
        && matches!(socket.read(&mut failure).await, Ok(1))
        && failure[0] == 1
}

pub(super) async fn run(routes: Vec<Route>) -> Result<()> {
    let controller = Arc::new(Controller {
        api: Api::from_identity()?,
        targets: routes.into_iter().map(Target::new).collect(),
        last_start: Mutex::new(None),
        startup_slot: Arc::new(Semaphore::new(1)),
    });
    tokio::spawn(controller.clone().reconcile_idle_targets());
    controller.serve().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::{Method, Response, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    async fn serve_mock_scale_conn(
        stream: TcpStream,
        patches: Arc<AtomicUsize>,
        spec_replicas: u32,
        status_replicas: u32,
    ) {
        let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            let patches = patches.clone();
            async move {
                if req.method() == Method::PATCH {
                    patches.fetch_add(1, Ordering::SeqCst);
                }
                let body = format!(
                    r#"{{"spec":{{"replicas":{spec_replicas}}},"status":{{"replicas":{status_replicas}}}}}"#
                );
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(body))))
            }
        });
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(stream), svc)
            .await;
    }

    async fn mock_scale_api(
        spec_replicas: u32,
        status_replicas: u32,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let patches = Arc::new(AtomicUsize::new(0));
        let patches_srv = patches.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_mock_scale_conn(
                    stream,
                    patches_srv.clone(),
                    spec_replicas,
                    status_replicas,
                ));
            }
        });
        (format!("http://{addr}"), patches, task)
    }

    fn test_controller(base_url: String, token_path: std::path::PathBuf) -> Controller {
        Controller {
            api: Api {
                client: Client::builder().no_proxy().build().unwrap(),
                base_url,
                token_path,
                namespace: "http-activation".to_owned(),
            },
            targets: vec![Target::new(Route {
                path: "/hello".to_owned(),
                deployment: "hello".to_owned(),
                backend: "127.0.0.1:1".parse().unwrap(),
                token_file: None,
                public: true,
            })],
            last_start: Mutex::new(None),
            startup_slot: Arc::new(Semaphore::new(1)),
        }
    }

    #[tokio::test]
    async fn reap_releases_startup_slot_when_deployment_scaled_above_one() {
        let (base_url, patches, server) = mock_scale_api(2, 2).await;
        let token_path =
            std::env::temp_dir().join(format!("activation-tok-{}", std::process::id()));
        tokio::fs::write(&token_path, "test-token").await.unwrap();
        let controller = test_controller(base_url, token_path.clone());
        let permit = controller
            .startup_slot
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        {
            let mut state = controller.targets[0].state.lock().await;
            state.starting = Some(permit);
            state.reconcile_idle = true;
        }

        controller.reap(&controller.targets[0]).await.unwrap();

        let state = controller.targets[0].state.lock().await;
        assert!(state.starting.is_none());
        assert!(!state.reconcile_idle);
        assert_eq!(patches.load(Ordering::SeqCst), 0);
        assert!(
            controller.startup_slot.try_acquire().is_ok(),
            "global startup_slot must be released when another scaler owns the Deployment"
        );
        server.abort();
        let _ = tokio::fs::remove_file(token_path).await;
    }

    #[tokio::test]
    async fn reap_scales_down_from_one_and_retains_slot_while_draining() {
        let (base_url, patches, server) = mock_scale_api(1, 1).await;
        let token_path =
            std::env::temp_dir().join(format!("activation-tok-drain-{}", std::process::id()));
        tokio::fs::write(&token_path, "test-token").await.unwrap();
        let controller = test_controller(base_url, token_path.clone());
        let permit = controller
            .startup_slot
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        {
            let mut state = controller.targets[0].state.lock().await;
            state.starting = Some(permit);
            state.reconcile_idle = true;
        }

        controller.reap(&controller.targets[0]).await.unwrap();

        let state = controller.targets[0].state.lock().await;
        assert!(state.starting.is_some());
        assert_eq!(patches.load(Ordering::SeqCst), 1);
        server.abort();
        let _ = tokio::fs::remove_file(token_path).await;
    }
}
