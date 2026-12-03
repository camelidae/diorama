use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ryd_apiserver::client::KubernetesApiClient;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::config::{LOCAL_PATH_STORAGE_CLASS_NAME, LocalPathConfig};
use crate::controller::LocalPathPlacementController;
use crate::error::{Result, StorageError};
use crate::health::LocalPathHealthReport;
use crate::reconciler::{LocalPathReconciler, ReconciliationReport};
use crate::volume::LocalPathVolumeManager;

/// Which parts of the in-process provisioner a node runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalPathRole {
    /// Control-plane node: applies the `StorageClass`, places claims, and runs
    /// the node agent for its own node.
    Controller,
    /// Worker node: runs only the node agent for its own node.
    NodeAgent,
}

/// In-process `local-path` storage for one node.
#[derive(Clone)]
pub struct LocalPathService {
    config: LocalPathConfig,
    client: Arc<KubernetesApiClient>,
    node_name: String,
    role: LocalPathRole,
    running: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    last_report: Arc<RwLock<Option<ReconciliationReport>>>,
    injected_failure: Arc<AtomicBool>,
}

impl std::fmt::Debug for LocalPathService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPathService")
            .field("config", &self.config)
            .field("node_name", &self.node_name)
            .field("role", &self.role)
            .field("running", &self.is_running())
            .field("ready", &self.is_ready())
            .finish_non_exhaustive()
    }
}

impl LocalPathService {
    /// Creates storage for `node_name` acting in `role`.
    #[must_use]
    pub fn new(
        config: LocalPathConfig,
        client: Arc<KubernetesApiClient>,
        node_name: impl Into<String>,
        role: LocalPathRole,
    ) -> Self {
        Self {
            config,
            client,
            node_name: node_name.into(),
            role,
            running: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(false)),
            last_report: Arc::new(RwLock::new(None)),
            injected_failure: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Storage for a control-plane node.
    #[must_use]
    pub fn controller(
        config: LocalPathConfig,
        client: Arc<KubernetesApiClient>,
        node_name: impl Into<String>,
    ) -> Self {
        Self::new(config, client, node_name, LocalPathRole::Controller)
    }

    /// Storage for a worker node.
    #[must_use]
    pub fn node_agent(
        config: LocalPathConfig,
        client: Arc<KubernetesApiClient>,
        node_name: impl Into<String>,
    ) -> Self {
        Self::new(config, client, node_name, LocalPathRole::NodeAgent)
    }

    #[must_use]
    pub fn config(&self) -> &LocalPathConfig {
        &self.config
    }

    #[must_use]
    pub fn client(&self) -> &Arc<KubernetesApiClient> {
        &self.client
    }

    #[must_use]
    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    #[must_use]
    pub fn role(&self) -> LocalPathRole {
        self.role
    }

    #[must_use]
    pub fn volume_manager(&self) -> LocalPathVolumeManager {
        LocalPathVolumeManager::new(
            self.config.clone(),
            (*self.client).clone(),
            self.node_name.clone(),
        )
    }

    #[must_use]
    pub fn placement_controller(&self) -> LocalPathPlacementController {
        LocalPathPlacementController::new(
            self.config.clone(),
            (*self.client).clone(),
            self.node_name.clone(),
        )
    }

    /// Runs one pass of the storage loop.
    ///
    /// A controller first records placement for pending claims. Every node
    /// then provisions claims selected for itself and reclaims its own
    /// released volumes. Errors are logged; the next pass retries.
    pub async fn sync_once(&self) {
        if !self.config.enabled {
            return;
        }
        if self.role == LocalPathRole::Controller
            && let Err(error) = self.placement_controller().assign_pending_claims().await
        {
            warn!(%error, "could not place local-path claims");
        }
        let manager = self.volume_manager();
        if let Err(error) = manager.provision_selected_claims().await {
            warn!(%error, "could not provision local-path claims");
        }
        if let Err(error) = manager.reclaim_released_volumes().await {
            warn!(%error, "could not reclaim released local-path volumes");
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    /// Obtains the most recent reconciliation report, if any reconciliation has occurred.
    pub async fn last_reconciliation(&self) -> Option<ReconciliationReport> {
        self.last_report.read().await.clone()
    }

    /// Injects or clears a failure for fault-tolerance verification.
    pub fn set_injected_failure(&self, fail: bool) {
        self.injected_failure.store(fail, Ordering::SeqCst);
    }

    fn check_injected(&self, stage: &str) -> Result<()> {
        if self.injected_failure.load(Ordering::SeqCst) {
            return Err(StorageError::InjectedFailure(format!(
                "injected local-path {stage} failure"
            )));
        }
        Ok(())
    }

    /// Verifies that the Kubernetes API is reachable and the configuration is valid.
    pub async fn check_prerequisites(&self) -> Result<()> {
        self.check_injected("prerequisite check")?;
        self.config.validate()?;
        self.client
            .list_namespaces()
            .await
            .map_err(|e| StorageError::Api(format!("failed to connect to apiserver: {e}")))?;
        Ok(())
    }

    /// Applies the cluster-scoped objects (controller role only) and prepares
    /// this node's storage root.
    pub async fn reconcile(&self) -> Result<ReconciliationReport> {
        self.check_injected("reconciliation")?;
        let report = if self.role == LocalPathRole::Controller {
            LocalPathReconciler::new(&self.config)
                .reconcile(&self.client)
                .await?
        } else {
            ReconciliationReport::default()
        };
        if self.config.enabled {
            ensure_writable_root(&self.storage_root(), &self.node_name)?;
        }
        *self.last_report.write().await = Some(report.clone());
        Ok(report)
    }

    /// Starts the service by reconciling cluster objects and the storage root.
    pub async fn start(&self) -> Result<ReconciliationReport> {
        info!(node = %self.node_name, role = ?self.role, "starting local-path storage");
        self.running.store(true, Ordering::SeqCst);
        self.reconcile().await
    }

    /// Polls [`Self::check_readiness`] until it reports healthy or `timeout` elapses.
    pub async fn wait_for_readiness(&self, timeout: Duration) -> Result<()> {
        if !self.config.enabled {
            self.ready.store(true, Ordering::SeqCst);
            return Ok(());
        }
        self.check_injected("readiness")?;
        let start = Instant::now();
        let mut attempts = 0;
        loop {
            attempts += 1;
            if self.check_readiness().await?.is_healthy {
                return Ok(());
            }
            if start.elapsed() >= timeout {
                return Err(StorageError::ReadinessTimeout {
                    elapsed: start.elapsed(),
                    attempts,
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Reports whether storage can serve claims on this node.
    ///
    /// Healthy means the storage root exists and is writable and, on a
    /// controller, the `local-path` `StorageClass` has been applied.
    pub async fn check_readiness(&self) -> Result<LocalPathHealthReport> {
        if !self.config.enabled {
            self.ready.store(true, Ordering::SeqCst);
            return Ok(LocalPathHealthReport {
                is_healthy: true,
                storage_class_found: false,
                storage_root_writable: false,
                message: "local-path storage is disabled".to_string(),
            });
        }
        let storage_class_found = match self
            .client
            .get_storage_class(LOCAL_PATH_STORAGE_CLASS_NAME)
            .await
        {
            Ok(_) => true,
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => false,
            Err(err) => return Err(StorageError::Apiserver(err)),
        };
        let root = self.storage_root();
        let root_error = probe_writable(&root, &self.node_name).err();
        let storage_root_writable = root_error.is_none();
        let needs_class = self.role == LocalPathRole::Controller;
        let is_healthy = storage_root_writable && (storage_class_found || !needs_class);
        self.ready.store(is_healthy, Ordering::SeqCst);
        let message = match (&root_error, storage_class_found || !needs_class) {
            (None, true) => format!("local-path storage is ready at {}", root.display()),
            (Some(error), _) => format!(
                "local-path storage root {} is not writable: {error}",
                root.display()
            ),
            (None, false) => {
                format!("StorageClass {LOCAL_PATH_STORAGE_CLASS_NAME} has not been applied")
            },
        };
        Ok(LocalPathHealthReport {
            is_healthy,
            storage_class_found,
            storage_root_writable,
            message,
        })
    }

    fn storage_root(&self) -> PathBuf {
        PathBuf::from(self.config.effective_base_path())
    }

    /// Stops the local-path storage service.
    pub fn stop(&self) {
        info!("stopping local-path storage service");
        self.running.store(false, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
    }
}

fn ensure_writable_root(root: &Path, node_name: &str) -> Result<()> {
    std::fs::create_dir_all(root)?;
    probe_writable(root, node_name)
}

/// Writes and removes a per-node probe file. The node name keeps nodes that
/// share one storage root from racing on the same probe.
fn probe_writable(root: &Path, node_name: &str) -> Result<()> {
    let meta = std::fs::metadata(root)?;
    if !meta.is_dir() {
        return Err(StorageError::ReadinessFailed {
            reason: format!("{} is not a directory", root.display()),
        });
    }
    let probe = root.join(format!(".ryd-write-probe-{node_name}"));
    std::fs::write(&probe, b"ok")?;
    std::fs::remove_file(&probe)?;
    Ok(())
}
