use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use diorama_apiserver::{KubernetesApiClient, WatchEvent, WatchEventType};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;

use diorama_supervisor::{
    Adapter, AdapterContext, AdapterError, AdapterFuture, ComponentKind, ComponentSpec,
    FailurePolicy, Registration, StopPhase,
};

use crate::service::KubeletService;

pub const COMPONENT_KUBELET: &str = "kubelet";
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_mins(1);
/// How often the kubelet lists pods and compares them with the runtime.
pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
/// How often the node lease is renewed.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct KubeletAdapter {
    service: KubeletService,
    reconcile_interval: Duration,
    heartbeat_interval: Duration,
}

impl KubeletAdapter {
    #[must_use]
    pub fn new(service: KubeletService) -> Self {
        Self {
            service,
            reconcile_interval: DEFAULT_RECONCILE_INTERVAL,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
        }
    }

    #[must_use]
    pub fn with_reconcile_interval(mut self, interval: Duration) -> Self {
        self.reconcile_interval = interval;
        self
    }

    #[must_use]
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    pub fn registration(
        id: impl Into<String>,
        service: KubeletService,
        prerequisites: Vec<String>,
        timeout: Duration,
    ) -> Registration {
        let spec = ComponentSpec {
            id: id.into(),
            prerequisites,
            kind: ComponentKind::LongRunning,
            failure_policy: FailurePolicy::Fatal,
            startup_timeout: timeout,
        };
        Registration::new(spec, Self::new(service))
    }
}

impl Adapter for KubeletAdapter {
    fn run(self: Box<Self>, mut context: AdapterContext) -> AdapterFuture {
        Box::pin(async move {
            // 1. Start service (runs prerequisites check and performs registration)
            if let Err(err) = self.service.start().await {
                return Err(AdapterError {
                    code: err.diagnostic_code(),
                });
            }

            // 2. Check readiness
            match self.service.check_readiness().await {
                Ok(report) if report.is_healthy && report.node_ready => {},
                Ok(_) => {
                    return Err(AdapterError {
                        code: "kubelet-readiness-failed",
                    });
                },
                Err(err) => {
                    return Err(AdapterError {
                        code: err.diagnostic_code(),
                    });
                },
            }

            // 3. Signal readiness to supervisor coordinator
            if !context.ready() {
                return Err(AdapterError {
                    code: "kubelet-readiness-rejected",
                });
            }

            let work = Arc::new(Notify::new());
            let mut tasks = JoinSet::new();
            tasks.spawn(watch_pods(
                self.service.client(),
                work.clone(),
                self.reconcile_interval,
            ));
            tasks.spawn(run_heartbeat_loop(
                self.service.clone(),
                self.heartbeat_interval,
            ));
            let mut deadline = Instant::now();
            loop {
                tokio::select! {
                    biased;
                    phase = context.changed() => {
                        if matches!(phase, StopPhase::Graceful | StopPhase::Force) {
                            break;
                        }
                        continue;
                    }
                    () = tokio::time::sleep_until(deadline) => {}
                    () = work.notified() => {}
                }
                let started = Instant::now();
                match self.service.reconcile_once().await {
                    Ok(report) if report.bound + report.failed + report.orphans_stopped > 0 => {
                        log_event(
                            "kubelet_reconcile",
                            &format!(
                                "\"bound\":{},\"synced\":{},\"failed\":{},\"orphans_stopped\":{}",
                                report.bound, report.synced, report.failed, report.orphans_stopped
                            ),
                        );
                    },
                    Ok(_) => {},
                    Err(err) => log_event(
                        "kubelet_reconcile_failed",
                        &format!("\"code\":\"{}\"", err.diagnostic_code()),
                    ),
                }
                deadline = Instant::now() + self.reconcile_interval;
                if let Some(probe) = self.service.reconciler().next_readiness_probe(started) {
                    deadline = deadline.min(probe);
                }
            }
            tasks.shutdown().await;
            self.service.stop();
            Ok(())
        })
    }
}

/// Notify retains one wakeup while a pass is in flight. A new subscription
/// also triggers a full pass, covering changes missed during reconnect.
async fn watch_pods(client: KubernetesApiClient, work: Arc<Notify>, retry: Duration) {
    loop {
        if let Ok(mut watch) = client.watch_resource("", "pods", None).await {
            work.notify_one();
            while let Ok(event) = watch.recv().await {
                if pod_work_changed(&event) {
                    work.notify_one();
                }
            }
        }
        tokio::time::sleep(retry).await;
    }
}

fn pod_work_changed(event: &WatchEvent) -> bool {
    let Some(previous) = &event.prev_kv else {
        return true;
    };
    if event.event_type == WatchEventType::Delete {
        return true;
    }
    let (Ok(old), Ok(new)) = (
        serde_json::from_slice::<Value>(&previous.value),
        serde_json::from_slice::<Value>(&event.kv.value),
    ) else {
        return true;
    };
    // The kubelet publishes status during reconciliation. Feeding those writes
    // back into the loop would keep an otherwise idle node busy.
    [
        "/spec",
        "/metadata/deletionTimestamp",
        "/metadata/finalizers",
        "/metadata/labels",
        "/metadata/annotations",
    ]
    .iter()
    .any(|path| old.pointer(path) != new.pointer(path))
}

fn log_event(event: &str, fields: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "{{\"schema\":1,\"level\":\"info\",\"component\":\"kubelet\",\"event\":\"{event}\",{fields}}}"
    );
}

async fn run_heartbeat_loop(service: KubeletService, interval: Duration) {
    let mut heartbeat = tokio::time::interval(interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.reset();
    loop {
        heartbeat.tick().await;
        if let Err(err) = service.heartbeat().await {
            log_event(
                "kubelet_heartbeat_failed",
                &format!("\"code\":\"{}\"", err.diagnostic_code()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diorama_datastore::KeyValue;
    use serde_json::json;

    #[test]
    fn pod_watch_wakes_on_desired_changes_and_ignores_status_writes() {
        let pod = json!({"metadata":{"name":"hello"},"spec":{"containers":[]}});
        let record = |doc: &Value| KeyValue {
            key: "/registry/pods/default/hello".into(),
            value: serde_json::to_vec(doc).unwrap(),
            create_revision: 1,
            mod_revision: 1,
            version: 1,
        };
        let mut event = WatchEvent {
            event_type: WatchEventType::Put,
            kv: record(&pod),
            prev_kv: None,
        };
        assert!(pod_work_changed(&event));
        event.prev_kv = Some(record(&pod));
        let mut updated = pod.clone();
        updated["status"] = json!({"phase":"Running"});
        updated["metadata"]["resourceVersion"] = json!("2");
        event.kv = record(&updated);
        assert!(!pod_work_changed(&event));

        updated["spec"]["nodeName"] = json!("node");
        event.kv = record(&updated);
        assert!(pod_work_changed(&event));
        let mut terminating = pod.clone();
        terminating["metadata"]["deletionTimestamp"] = json!("2026-11-28T00:00:00Z");
        event.kv = record(&terminating);
        assert!(pod_work_changed(&event));
        event.kv = record(&pod);
        event.event_type = WatchEventType::Delete;
        assert!(pod_work_changed(&event));
    }
}
