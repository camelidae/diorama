use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ryd_apiserver::{ApiserverService, ClusterPodRouter, PodExec, PodLogReader};
use ryd_supervisor::{Registration, SupervisorReport};
use rydlet::{
    CriRuntimeProvider, KubeletAdapter, KubeletConfigOptions, KubeletService, RuntimeProvider,
};
use serde_json::Value;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::{POLL_INTERVAL, SdkError, block_on_safe};

pub(crate) const FULL_NODE_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);
const COMPONENT_OCI_CRI: &str = "oci-cri";
const FULL_NODE_POD_CIDR: &str = "10.42.0.0/16";

pub(crate) fn register_full_node_components(
    registrations: &mut Vec<Registration>,
    root_dir: &Path,
    pki_dir: &Path,
    node_name: &str,
    bind_ip: IpAddr,
    apiserver_service: &Arc<ApiserverService>,
) -> Result<(), SdkError> {
    let cri_dir = root_dir.join("oci-cri");
    std::fs::create_dir_all(&cri_dir)?;
    let cri_socket_path = cri_dir.join("cri.sock");

    registrations.push(build_cri_registration(
        root_dir,
        &cri_dir,
        &cri_socket_path,
    )?);

    let kubelet_dir = root_dir.join("kubelet");
    std::fs::create_dir_all(&kubelet_dir)?;
    let mut kubelet_opts = KubeletConfigOptions::default_for_pki(
        pki_dir,
        node_name,
        bind_ip.to_string(),
        &kubelet_dir,
    );
    kubelet_opts.runtime_endpoint = format!("unix://{}", cri_socket_path.display());

    let runtime_provider: Arc<dyn RuntimeProvider> =
        Arc::new(CriRuntimeProvider::new(cri_socket_path));
    let kubelet_service =
        KubeletService::new(kubelet_opts, apiserver_service.clone(), runtime_provider);

    let log_reader: Arc<dyn PodLogReader> = Arc::new(kubelet_service.log_source());
    let exec: Arc<dyn PodExec> = Arc::new(kubelet_service.exec_source());
    let router = Arc::new(
        ClusterPodRouter::new(node_name.to_string(), apiserver_service.storage().clone())
            .with_local_log_reader(log_reader)
            .with_local_exec(exec)
            .with_client_tls(
                apiserver_service.config().tls_cert_file.clone(),
                apiserver_service.config().tls_private_key_file.clone(),
            ),
    );
    apiserver_service.set_pod_log_reader(router.clone());
    apiserver_service.set_pod_exec(router);

    registrations.push(KubeletAdapter::registration(
        "kubelet",
        kubelet_service,
        vec!["apiserver".to_string(), COMPONENT_OCI_CRI.to_string()],
        FULL_NODE_STARTUP_TIMEOUT,
    ));

    Ok(())
}

#[cfg(target_os = "macos")]
fn build_cri_registration(
    root_dir: &Path,
    _cri_dir: &Path,
    cri_socket_path: &Path,
) -> Result<Registration, SdkError> {
    let helper = macos_vm::locate_rydctl().map_err(|err| SdkError::Startup {
        reason: format!("unable to locate rydctl VM helper: {err}"),
    })?;
    Ok(macos_vm::VmRuntimeAdapter::registration(
        helper,
        root_dir.to_path_buf(),
        cri_socket_path.to_path_buf(),
        FULL_NODE_POD_CIDR.to_string(),
        FULL_NODE_STARTUP_TIMEOUT,
    ))
}

#[cfg(target_os = "linux")]
// Other target_os cfg branches (macOS and unsupported targets) return Err.
#[allow(clippy::unnecessary_wraps)]
fn build_cri_registration(
    _root_dir: &Path,
    cri_dir: &Path,
    cri_socket_path: &Path,
) -> Result<Registration, SdkError> {
    let config = ryd_oci::Config {
        socket: cri_socket_path.to_path_buf(),
        root: cri_dir.join("root"),
        state_root: cri_dir.join("state"),
        pod_cidr: FULL_NODE_POD_CIDR.to_string(),
        insecure_registries: true,
        ..ryd_oci::Config::default()
    };
    let service = ryd_oci::OciCriService::new(config, FULL_NODE_STARTUP_TIMEOUT);
    Ok(Registration::new(
        ryd_oci::OciCriService::component_spec(FULL_NODE_STARTUP_TIMEOUT),
        service,
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn build_cri_registration(
    _root_dir: &Path,
    _cri_dir: &Path,
    _cri_socket_path: &Path,
) -> Result<Registration, SdkError> {
    Err(SdkError::Startup {
        reason: "FullNode mode is only supported on Linux and macOS".to_string(),
    })
}

pub(crate) fn wait_for_node_ready(
    runtime: &Runtime,
    apiserver_service: &ApiserverService,
    node_name: &str,
    supervisor_task: &JoinHandle<SupervisorReport>,
) -> Result<(), SdkError> {
    let client = apiserver_service.admin_client();
    block_on_safe(runtime, async {
        let deadline = tokio::time::Instant::now() + FULL_NODE_STARTUP_TIMEOUT;
        loop {
            if let Ok(node) = client.get_node(node_name).await
                && is_node_ready(&node)
            {
                return Ok(());
            }
            if supervisor_task.is_finished() {
                return Err(SdkError::Startup {
                    reason: "cluster supervisor exited before node became Ready".to_string(),
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(SdkError::Startup {
                    reason: format!("timed out waiting for node '{node_name}' to become Ready"),
                });
            }
            tokio::time::sleep(POLL_INTERVAL * 5).await;
        }
    })
}

fn is_node_ready(node: &Value) -> bool {
    node.get("status")
        .and_then(|status| status.get("conditions"))
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|cond| {
                cond.get("type").and_then(Value::as_str) == Some("Ready")
                    && cond.get("status").and_then(Value::as_str) == Some("True")
            })
        })
}

#[cfg(target_os = "macos")]
mod macos_vm {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command as StdCommand, Stdio};
    use std::time::Duration;

    use ryd_cri::{CriEndpoint, RuntimeEndpoints, probe_cri_readiness};
    use ryd_supervisor::{
        Adapter, AdapterContext, AdapterError, AdapterFuture, ComponentKind, ComponentSpec,
        FailurePolicy, Registration, StopPhase,
    };
    use tokio::process::{Child, Command};

    use super::COMPONENT_OCI_CRI;

    const READINESS_INTERVAL: Duration = Duration::from_millis(50);
    const CHILD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug)]
    pub(super) struct VmRuntimeAdapter {
        executable: PathBuf,
        state_dir: PathBuf,
        socket_path: PathBuf,
        pod_cidr: String,
        startup_timeout: Duration,
    }

    impl VmRuntimeAdapter {
        pub(super) fn registration(
            executable: PathBuf,
            state_dir: PathBuf,
            socket_path: PathBuf,
            pod_cidr: String,
            startup_timeout: Duration,
        ) -> Registration {
            let spec = ComponentSpec {
                id: COMPONENT_OCI_CRI.to_owned(),
                prerequisites: Vec::new(),
                kind: ComponentKind::LongRunning,
                failure_policy: FailurePolicy::Fatal,
                startup_timeout,
            };
            Registration::new(
                spec,
                Self {
                    executable,
                    state_dir,
                    socket_path,
                    pod_cidr,
                    startup_timeout,
                },
            )
        }
    }

    impl Adapter for VmRuntimeAdapter {
        fn run(self: Box<Self>, mut context: AdapterContext) -> AdapterFuture {
            Box::pin(async move {
                if context.stop_phase() != StopPhase::Running {
                    return Ok(());
                }
                let mut child = spawn_vm_helper(&self)?;
                let endpoint =
                    CriEndpoint::from_path(&self.socket_path).map_err(|_| AdapterError {
                        code: "oci_cri_vm_invalid_socket",
                    })?;
                let endpoints = RuntimeEndpoints::single(endpoint);
                let readiness =
                    probe_cri_readiness(&endpoints, self.startup_timeout, READINESS_INTERVAL);
                tokio::pin!(readiness);
                let mut ready = false;
                loop {
                    tokio::select! {
                        status = child.wait() => {
                            if let Ok(status) = status {
                                eprintln!("rydctl vm serve exited: {status}");
                            }
                            return Err(AdapterError { code: "oci_cri_vm_helper_exited" });
                        }
                        result = &mut readiness, if !ready => {
                            if result.is_err() {
                                stop_child(&mut child).await;
                                return Err(AdapterError { code: "oci_cri_vm_readiness_failed" });
                            }
                            ready = true;
                            context.ready();
                        }
                        phase = context.changed() => {
                            if phase != StopPhase::Running {
                                stop_child(&mut child).await;
                                return Ok(());
                            }
                        }
                    }
                }
            })
        }
    }

    fn spawn_vm_helper(adapter: &VmRuntimeAdapter) -> Result<Child, AdapterError> {
        ensure_macos_store_image(&adapter.state_dir);
        let mut command = Command::new(&adapter.executable);
        command
            .args(["vm", "serve", "--path"])
            .arg(&adapter.state_dir)
            .args(["--socket"])
            .arg(&adapter.socket_path)
            .args(["--pod-cidr", &adapter.pod_cidr])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command.as_std_mut().process_group(0);
        command.spawn().map_err(|error| {
            eprintln!(
                "failed to start {} vm serve: {error}",
                adapter.executable.display()
            );
            AdapterError {
                code: "oci_cri_vm_helper_start_failed",
            }
        })
    }

    fn ensure_macos_store_image(state_dir: &Path) {
        const STORE_SIZE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
        let root_dir = state_dir.join("oci-cri").join("root");
        let img_path = root_dir.join("rok-store.img");
        if img_path.exists() {
            return;
        }
        let Some(mkfs) = locate_mkfs_ext4() else {
            return;
        };
        if std::fs::create_dir_all(&root_dir).is_err() {
            return;
        }
        let Ok(file) = std::fs::File::create(&img_path) else {
            return;
        };
        if file.set_len(STORE_SIZE_BYTES).is_err() {
            let _ = std::fs::remove_file(&img_path);
            return;
        }
        drop(file);
        let status = StdCommand::new(mkfs)
            .args(["-F", "-q"])
            .arg(&img_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !matches!(status, Ok(exit) if exit.success()) {
            let _ = std::fs::remove_file(&img_path);
        }
    }

    fn locate_mkfs_ext4() -> Option<PathBuf> {
        for fixed in [
            "/opt/homebrew/opt/e2fsprogs/sbin/mkfs.ext4",
            "/usr/local/opt/e2fsprogs/sbin/mkfs.ext4",
        ] {
            let candidate = PathBuf::from(fixed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for directory in std::env::split_paths(&path) {
                let candidate = directory.join("mkfs.ext4");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    pub(super) fn locate_rydctl() -> io::Result<PathBuf> {
        for var in ["RYDCTL_PATH", "RYD_VM_HELPER"] {
            if let Some(path) = std::env::var_os(var) {
                let candidate = PathBuf::from(path);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        let current_exe = std::env::current_exe()?;
        if let Some(parent) = current_exe.parent() {
            for dir in [Some(parent), parent.parent()] {
                if let Some(candidate) = dir.map(|p| p.join("rydctl"))
                    && candidate.is_file()
                {
                    return Ok(candidate);
                }
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for directory in std::env::split_paths(&path) {
                let candidate = directory.join("rydctl");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "rydctl binary not found via RYDCTL_PATH, next to executable, or on PATH",
        ))
    }

    async fn stop_child(child: &mut Child) {
        if let Some(pid) = child.id() {
            let _ = StdCommand::new("/bin/kill")
                .args(["-TERM", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if tokio::time::timeout(CHILD_SHUTDOWN_TIMEOUT, child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}
