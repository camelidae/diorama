// UniFFI's `setup_scaffolding!()` and `#[uniffi::export]` macros expand to FFI
// extern/unsafe glue that bridges Rust types across the C ABI.
#![allow(unsafe_code)]

mod full_node;

use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use ryd_apiserver::{ApiserverAdapter, ApiserverConfig, ApiserverService, KubernetesStorage};
use ryd_controller::{ControllerManagerAdapter, ControllerManagerConfig, ControllerManagerService};
use ryd_datastore::{DatastoreConfig, DatastoreEngine};
use ryd_pki::cluster::{ClusterPki, ClusterPkiConfig};
use ryd_supervisor::{StopHandle, Supervisor, SupervisorReport, stop_channel};
use tempfile::TempDir;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

uniffi::setup_scaffolding!();

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Errors returned by the `ryd` polyglot SDK.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SdkError {
    #[error("invalid cluster configuration: {reason}")]
    InvalidConfig { reason: String },
    #[error("PKI initialization failed: {reason}")]
    Pki { reason: String },
    #[error("datastore initialization failed: {reason}")]
    Datastore { reason: String },
    #[error("cluster startup failed: {reason}")]
    Startup { reason: String },
    #[error("cluster shutdown failed: {reason}")]
    Shutdown { reason: String },
    #[error("I/O error: {reason}")]
    Io { reason: String },
}

impl From<std::io::Error> for SdkError {
    fn from(err: std::io::Error) -> Self {
        Self::Io {
            reason: err.to_string(),
        }
    }
}

/// Execution mode for an embedded `ryd` cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ClusterMode {
    /// Runs the control plane only (datastore, PKI, API server, controller manager).
    ControlPlane,
    /// Runs a full single-node cluster including the `oci-lib` CRI runtime and kubelet.
    FullNode,
}

/// Configuration for launching an embedded `ryd` Kubernetes cluster.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ClusterConfig {
    /// Optional directory for persistent datastore and PKI state.
    /// When omitted, a temporary directory is created and removed on shutdown.
    pub data_dir: Option<String>,
    /// IP address the API server HTTPS listener binds to.
    pub bind_address: String,
    /// HTTPS port for the API server (`0` selects an ephemeral port).
    pub port: u16,
    /// Cluster name written into the generated kubeconfig.
    pub cluster_name: String,
    /// Execution mode (`ControlPlane` or `FullNode`).
    pub mode: ClusterMode,
}

/// Returns the default embedded cluster configuration (`127.0.0.1`, ephemeral port, control plane only).
#[uniffi::export]
pub fn default_cluster_config() -> ClusterConfig {
    ClusterConfig {
        data_dir: None,
        bind_address: "127.0.0.1".to_string(),
        port: 0,
        cluster_name: "ryd".to_string(),
        mode: ClusterMode::ControlPlane,
    }
}

/// Returns an embedded cluster configuration with a full OCI node runtime (`ClusterMode::FullNode`).
#[uniffi::export]
pub fn full_node_cluster_config() -> ClusterConfig {
    ClusterConfig {
        mode: ClusterMode::FullNode,
        ..default_cluster_config()
    }
}

#[derive(Debug)]
struct ClusterRuntime {
    stop_handle: StopHandle,
    supervisor_task: JoinHandle<SupervisorReport>,
    runtime: Runtime,
    _datastore_engine: DatastoreEngine,
    _temp_dir: Option<TempDir>,
}

/// Handle to a running embedded `ryd` cluster.
///
/// Stopping happens explicitly via [`ClusterHandle::stop`] or automatically on [`Drop`].
#[derive(Debug, uniffi::Object)]
pub struct ClusterHandle {
    api_server_url: String,
    kubeconfig_yaml: String,
    ca_cert_pem: String,
    inner: Mutex<Option<ClusterRuntime>>,
}

#[uniffi::export]
impl ClusterHandle {
    /// Returns the HTTPS base URL of the API server (for example `https://127.0.0.1:54321`).
    pub fn api_server_url(&self) -> String {
        self.api_server_url.clone()
    }

    /// Returns a self-contained admin kubeconfig YAML targeting this cluster.
    pub fn kubeconfig_yaml(&self) -> String {
        self.kubeconfig_yaml.clone()
    }

    /// Returns the cluster root CA certificate in PEM format.
    pub fn ca_cert_pem(&self) -> String {
        self.ca_cert_pem.clone()
    }

    /// Stops the embedded cluster and releases its resources. Calling this multiple times is idempotent.
    pub fn stop(&self) -> Result<(), SdkError> {
        let runtime = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(rt) = runtime {
            shutdown_runtime(rt)?;
        }
        Ok(())
    }
}

impl Drop for ClusterHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Boots an in-process datastore, cluster PKI, API server, and controller manager.
#[allow(clippy::needless_pass_by_value)]
#[uniffi::export]
pub fn start_cluster(config: ClusterConfig) -> Result<Arc<ClusterHandle>, SdkError> {
    let bind_ip: IpAddr = config
        .bind_address
        .parse()
        .map_err(|err| SdkError::InvalidConfig {
            reason: format!("invalid bind_address '{}': {err}", config.bind_address),
        })?;
    if config.cluster_name.trim().is_empty() {
        return Err(SdkError::InvalidConfig {
            reason: "cluster_name must not be empty".to_string(),
        });
    }

    let (root_dir, temp_dir) = resolve_data_dir(config.data_dir.as_deref())?;
    let pki_dir = root_dir.join("pki");
    let datastore_dir = root_dir.join("datastore");
    std::fs::create_dir_all(&pki_dir)?;
    std::fs::create_dir_all(&datastore_dir)?;

    let port = resolve_port(bind_ip, config.port)?;
    reconcile_pki(&pki_dir, &config.cluster_name, bind_ip)?;

    let (datastore_engine, _) = DatastoreEngine::open(DatastoreConfig::new(datastore_dir))
        .map_err(|err| SdkError::Datastore {
            reason: err.to_string(),
        })?;
    let storage = KubernetesStorage::new(datastore_engine.client(), "/registry");

    let mut apiserver_cfg = ApiserverConfig::default_for_pki(&pki_dir, bind_ip);
    apiserver_cfg.bind_address = bind_ip;
    apiserver_cfg.secure_port = port;
    let apiserver_service = Arc::new(ApiserverService::new(apiserver_cfg, storage));
    let supervisor = build_supervisor(&config, &root_dir, &pki_dir, bind_ip, &apiserver_service)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let (stop_handle, stop_receiver) = stop_channel();
    let supervisor_task = runtime.spawn(async move { supervisor.run(stop_receiver).await });

    let bound_addr = match wait_for_apiserver(&runtime, &apiserver_service, &supervisor_task) {
        Ok(addr) => addr,
        Err(err) => {
            abort_startup(&runtime, &stop_handle, supervisor_task);
            return Err(err);
        },
    };

    if config.mode == ClusterMode::FullNode
        && let Err(err) = full_node::wait_for_node_ready(
            &runtime,
            &apiserver_service,
            &config.cluster_name,
            &supervisor_task,
        )
    {
        abort_startup(&runtime, &stop_handle, supervisor_task);
        return Err(err);
    }

    let api_server_url = format!("https://{bound_addr}");
    let ca_cert_pem = std::fs::read_to_string(pki_dir.join("ca.crt"))?;
    let admin_cert = std::fs::read(pki_dir.join("admin.crt"))?;
    let admin_key = std::fs::read(pki_dir.join("admin.key"))?;
    let kubeconfig_yaml = format_kubeconfig_yaml(
        &api_server_url,
        &config.cluster_name,
        ca_cert_pem.as_bytes(),
        &admin_cert,
        &admin_key,
    );

    Ok(Arc::new(ClusterHandle {
        api_server_url,
        kubeconfig_yaml,
        ca_cert_pem,
        inner: Mutex::new(Some(ClusterRuntime {
            stop_handle,
            supervisor_task,
            runtime,
            _datastore_engine: datastore_engine,
            _temp_dir: temp_dir,
        })),
    }))
}

fn build_supervisor(
    config: &ClusterConfig,
    root_dir: &Path,
    pki_dir: &Path,
    bind_ip: IpAddr,
    apiserver_service: &Arc<ApiserverService>,
) -> Result<Supervisor, SdkError> {
    let controller_cfg = ControllerManagerConfig::default_for_pki(pki_dir, bind_ip);
    let controller_service =
        ControllerManagerService::new(controller_cfg, apiserver_service.clone());

    let mut registrations = vec![
        ApiserverAdapter::registration(
            "apiserver",
            (**apiserver_service).clone(),
            Vec::new(),
            STARTUP_TIMEOUT,
        ),
        ControllerManagerAdapter::registration(
            "controller-manager",
            controller_service,
            vec!["apiserver".to_string()],
            STARTUP_TIMEOUT,
        ),
    ];

    if config.mode == ClusterMode::FullNode {
        full_node::register_full_node_components(
            &mut registrations,
            root_dir,
            pki_dir,
            &config.cluster_name,
            bind_ip,
            apiserver_service,
        )?;
    }

    Supervisor::new(registrations).map_err(|err| SdkError::Startup {
        reason: err.to_string(),
    })
}

fn resolve_data_dir(data_dir: Option<&str>) -> Result<(PathBuf, Option<TempDir>), SdkError> {
    match data_dir {
        Some(dir) if !dir.trim().is_empty() => Ok((PathBuf::from(dir), None)),
        Some(_) => Err(SdkError::InvalidConfig {
            reason: "data_dir must not be blank when provided".to_string(),
        }),
        None => {
            let temp = tempfile::tempdir()?;
            let path = temp.path().to_path_buf();
            Ok((path, Some(temp)))
        },
    }
}

fn resolve_port(bind_ip: IpAddr, port: u16) -> Result<u16, SdkError> {
    if port != 0 {
        return Ok(port);
    }
    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))?;
    let assigned = listener.local_addr()?.port();
    Ok(assigned)
}

fn reconcile_pki(pki_dir: &Path, cluster_name: &str, bind_ip: IpAddr) -> Result<(), SdkError> {
    let pki_cfg = ClusterPkiConfig::new(pki_dir.to_path_buf(), cluster_name.to_string(), bind_ip);
    ClusterPki::new(pki_cfg)
        .reconcile()
        .map_err(|err| SdkError::Pki {
            reason: err.to_string(),
        })?;
    Ok(())
}

fn wait_for_apiserver(
    runtime: &Runtime,
    service: &ApiserverService,
    supervisor_task: &JoinHandle<SupervisorReport>,
) -> Result<SocketAddr, SdkError> {
    block_on_safe(runtime, async {
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(addr) = service.bound_addr() {
                return Ok(addr);
            }
            if supervisor_task.is_finished() {
                return Err(SdkError::Startup {
                    reason: "cluster supervisor exited before API server became ready".to_string(),
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(SdkError::Startup {
                    reason: "timed out waiting for API server listener".to_string(),
                });
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
}

fn abort_startup(
    runtime: &Runtime,
    stop_handle: &StopHandle,
    supervisor_task: JoinHandle<SupervisorReport>,
) {
    stop_handle.stop();
    block_on_safe(runtime, async {
        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, supervisor_task).await;
    });
}

fn shutdown_runtime(mut rt: ClusterRuntime) -> Result<(), SdkError> {
    rt.stop_handle.stop();
    let result = block_on_safe(&rt.runtime, async {
        tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut rt.supervisor_task).await
    });
    match result {
        Ok(Ok(_report)) => Ok(()),
        Ok(Err(err)) => Err(SdkError::Shutdown {
            reason: format!("supervisor task failed during shutdown: {err}"),
        }),
        Err(_) => Err(SdkError::Shutdown {
            reason: "timed out waiting for cluster shutdown".to_string(),
        }),
    }
}

fn block_on_safe<F>(runtime: &Runtime, future: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(future))
                .join()
                .expect("runtime helper thread panicked")
        })
    } else {
        runtime.block_on(future)
    }
}

fn format_kubeconfig_yaml(
    server_url: &str,
    cluster_name: &str,
    ca_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
) -> String {
    let ca_b64 = BASE64_STANDARD.encode(ca_pem);
    let cert_b64 = BASE64_STANDARD.encode(client_cert_pem);
    let key_b64 = BASE64_STANDARD.encode(client_key_pem);
    format!(
        "apiVersion: v1
clusters:
- cluster:
    certificate-authority-data: {ca_b64}
    server: {server_url}
  name: {cluster_name}
contexts:
- context:
    cluster: {cluster_name}
    user: admin
  name: admin@{cluster_name}
current-context: admin@{cluster_name}
kind: Config
preferences: {{}}
users:
- name: admin
  user:
    client-certificate-data: {cert_b64}
    client-key-data: {key_b64}
"
    )
}
