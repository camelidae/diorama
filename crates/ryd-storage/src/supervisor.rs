use std::time::Duration;

use ryd_supervisor::{
    Adapter, AdapterContext, AdapterError, AdapterFuture, ComponentKind, ComponentSpec,
    FailurePolicy, Registration, StopPhase,
};

use crate::service::LocalPathService;

pub const COMPONENT_LOCAL_PATH: &str = "local-path-provisioner";

pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_mins(1);

/// Interval between passes of the placement, provisioning and reclaim loop.
pub const SYNC_INTERVAL: Duration = Duration::from_millis(250);

fn spawn_sync_loop(service: LocalPathService) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SYNC_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            service.sync_once().await;
        }
    })
}

/// Supervisor adapter for in-process local-path storage.
///
/// Uses `FailurePolicy::Degrade` so storage failures leave the core
/// Kubernetes control plane healthy while reporting diagnostic status.
#[derive(Clone, Debug)]
pub struct LocalPathAdapter {
    service: LocalPathService,
}

impl LocalPathAdapter {
    #[must_use]
    pub fn new(service: LocalPathService) -> Self {
        Self { service }
    }

    pub fn registration(
        id: impl Into<String>,
        service: LocalPathService,
        prerequisites: Vec<String>,
        timeout: Duration,
    ) -> Registration {
        let spec = ComponentSpec {
            id: id.into(),
            prerequisites,
            kind: ComponentKind::LongRunning,
            failure_policy: FailurePolicy::Degrade,
            startup_timeout: timeout,
        };
        Registration::new(spec, Self::new(service))
    }
}

fn adapter_error(err: &crate::error::StorageError) -> AdapterError {
    AdapterError {
        code: err.diagnostic_code(),
    }
}

impl Adapter for LocalPathAdapter {
    fn run(self: Box<Self>, mut context: AdapterContext) -> AdapterFuture {
        Box::pin(async move {
            if !self.service.config().enabled {
                if !context.ready() {
                    return Err(AdapterError {
                        code: "storage-readiness-rejected",
                    });
                }
                while context.changed().await == StopPhase::Running {}
                self.service.stop();
                return Ok(());
            }

            self.service
                .check_prerequisites()
                .await
                .map_err(|e| adapter_error(&e))?;
            self.service.start().await.map_err(|e| adapter_error(&e))?;
            let timeout = self.service.config().readiness_timeout;
            self.service
                .wait_for_readiness(timeout)
                .await
                .map_err(|e| adapter_error(&e))?;

            let sync = spawn_sync_loop(self.service.clone());
            if !context.ready() {
                sync.abort();
                return Err(AdapterError {
                    code: "storage-readiness-rejected",
                });
            }
            while context.changed().await == StopPhase::Running {}
            sync.abort();
            self.service.stop();
            Ok(())
        })
    }
}
