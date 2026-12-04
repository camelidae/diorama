use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use boring::ssl::{SslContextBuilder, SslFiletype, SslMethod, SslVerifyMode};
use boring::x509::X509;
use bytes::Buf;
use futures_util::{SinkExt, StreamExt};
use ryd_apiserver::{
    ApiserverError, ApiserverService, ExecStreamInput, ExecStreamOutput, KubernetesApiClient,
    PodExec, PodExecResult, PodLogOptions, PodLogReader, RemoteExecRequest, RemoteExecResponse,
    RemoteExecStreamHeader, RemoteLogRequest, RemoteLogResponse, RemoteLogStreamChunk,
};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio_quiche::http3::driver::{
    InboundFrame, IncomingH3Headers, OutboundFrame, ServerH3Driver, ServerH3Event,
};
use tokio_quiche::http3::settings::Http3Settings;
use tokio_quiche::metrics::{DefaultMetrics, Metrics};
use tokio_quiche::quic::{ConnectionHook, HandshakeInfo, QuicheConnection};
use tokio_quiche::quiche::h3::{Header, NameValue};
use tokio_quiche::settings::{CertificateKind, Hooks, QuicSettings, TlsCertificatePaths};
use tokio_quiche::{ApplicationOverQuic, ConnectionParams, QuicResult, ServerH3Controller, listen};
use x509_parser::prelude::{FromDer, GeneralName, ParsedExtension, X509Certificate};

use crate::config::KubeletConfigOptions;
use crate::container::ContainerEnvironment;
use crate::error::KubeletError;
use crate::health::KubeletHealthReport;
use crate::reconciler::{PodReconciler, resolve_container};
use crate::registration::NodeRegistration;
use crate::workload::{
    CpuManager, ExecResult, LABEL_MANAGED_BY, LABEL_POD_UID, LogOptions, MANAGED_BY,
    ReconcileReport, RuntimeProvider, WorkloadRestartReport,
};

/// Kubelet service orchestrating node lifecycle, registration, and workload execution.
#[derive(Clone, Debug)]
pub struct KubeletService {
    options: KubeletConfigOptions,
    apiserver: Option<Arc<ApiserverService>>,
    client: Arc<KubernetesApiClient>,
    runtime: Arc<dyn RuntimeProvider>,
    running: Arc<AtomicBool>,
    registration: NodeRegistration,
    reconciler: PodReconciler,
    container_env: ContainerEnvironment,
}

impl KubeletService {
    pub fn new(
        options: KubeletConfigOptions,
        apiserver: Arc<ApiserverService>,
        runtime: Arc<dyn RuntimeProvider>,
    ) -> Self {
        let client = Arc::new(apiserver.node_client(&options.node_name));
        let registration = NodeRegistration::new(
            client.clone(),
            options.clone(),
            format!(
                "{}://{}",
                runtime.provider_name(),
                runtime.runtime_version()
            ),
        );
        let cpu_manager = Arc::new(CpuManager::from_options(&options));
        let reconciler = PodReconciler::new(
            client.clone(),
            runtime.clone(),
            &options.node_name,
            &options.node_ip,
        )
        .with_companion_node(options.companion_node)
        .with_cluster_dns(options.cluster_dns.clone())
        .with_cluster_domain(options.cluster_domain.clone())
        .with_cpu_manager(cpu_manager)
        .with_root_dir(options.root_dir.clone())
        .with_apiserver(apiserver.clone());

        Self {
            options,
            apiserver: Some(apiserver),
            client,
            runtime,
            running: Arc::new(AtomicBool::new(false)),
            registration,
            reconciler,
            container_env: ContainerEnvironment::default(),
        }
    }

    pub fn from_client(
        options: KubeletConfigOptions,
        client: Arc<KubernetesApiClient>,
        runtime: Arc<dyn RuntimeProvider>,
    ) -> Self {
        let registration = NodeRegistration::new(
            client.clone(),
            options.clone(),
            format!(
                "{}://{}",
                runtime.provider_name(),
                runtime.runtime_version()
            ),
        );
        let cpu_manager = Arc::new(CpuManager::from_options(&options));
        let reconciler = PodReconciler::new(
            client.clone(),
            runtime.clone(),
            &options.node_name,
            &options.node_ip,
        )
        .with_companion_node(options.companion_node)
        .with_cluster_dns(options.cluster_dns.clone())
        .with_cluster_domain(options.cluster_domain.clone())
        .with_cpu_manager(cpu_manager)
        .with_root_dir(options.root_dir.clone())
        .with_multi_node(true);

        Self {
            options,
            apiserver: None,
            client,
            runtime,
            running: Arc::new(AtomicBool::new(false)),
            registration,
            reconciler,
            container_env: ContainerEnvironment::default(),
        }
    }

    #[must_use]
    pub fn with_container_environment(mut self, env: ContainerEnvironment) -> Self {
        self.container_env = env;
        self
    }

    #[must_use]
    pub fn with_multi_node(mut self, multi_node: bool) -> Self {
        self.reconciler = self.reconciler.with_multi_node(multi_node);
        self
    }

    #[must_use]
    pub fn container_environment(&self) -> &ContainerEnvironment {
        &self.container_env
    }

    #[must_use]
    pub fn options(&self) -> &KubeletConfigOptions {
        &self.options
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn is_snat_ready(&self) -> bool {
        self.container_env.is_snat_ready()
    }

    #[must_use]
    pub fn client(&self) -> KubernetesApiClient {
        self.apiserver.as_ref().map_or_else(
            || (*self.client).clone(),
            |api| api.node_client(&self.options.node_name),
        )
    }

    #[must_use]
    pub fn reconciler(&self) -> &PodReconciler {
        &self.reconciler
    }

    #[must_use]
    pub fn registration(&self) -> &NodeRegistration {
        &self.registration
    }

    pub async fn get_container_logs(
        &self,
        pod_id: &str,
        container_name: &str,
        tail_lines: Option<usize>,
    ) -> Result<String, KubeletError> {
        self.reconciler
            .get_container_logs(pod_id, container_name, tail_lines)
            .await
    }

    pub async fn exec_in_container(
        &self,
        pod_id: &str,
        container_name: &str,
        cmd: &[String],
    ) -> Result<ExecResult, KubeletError> {
        self.reconciler
            .exec_in_container(pod_id, container_name, cmd)
            .await
    }

    #[must_use]
    pub fn get_pod_volume_dir(
        &self,
        pod_uid_or_name: &str,
        plugin_name: &str,
        volume_name: &str,
    ) -> std::path::PathBuf {
        self.reconciler
            .get_pod_volume_dir(pod_uid_or_name, plugin_name, volume_name)
    }

    /// Validates all credentials, CRI runtime endpoints, and API server reachability.
    ///
    /// Identifies the responsible component specifically:
    /// - `KubeletError::MissingCredential` / `AuthenticationFailed` for PKI/auth failures
    /// - `KubeletError::RuntimeUnavailable` for CRI endpoint connectivity failures
    /// - `KubeletError::ApiserverUnavailable` for API server outages
    pub async fn check_prerequisites(&self) -> Result<(), KubeletError> {
        // 1. Verify credential file paths
        if !self.options.kubeconfig.exists() {
            return Err(KubeletError::MissingCredential {
                path: self.options.kubeconfig.clone(),
                component: "kubeconfig",
            });
        }

        if !self.options.ca_file.exists() {
            return Err(KubeletError::MissingCredential {
                path: self.options.ca_file.clone(),
                component: "root-ca",
            });
        }

        if !self.options.cert_file.exists() {
            return Err(KubeletError::MissingCredential {
                path: self.options.cert_file.clone(),
                component: "client-cert",
            });
        }

        if !self.options.key_file.exists() {
            return Err(KubeletError::MissingCredential {
                path: self.options.key_file.clone(),
                component: "client-key",
            });
        }

        // Validate kubeconfig content and user identity
        let kubeconfig_content =
            std::fs::read_to_string(&self.options.kubeconfig).map_err(|e| {
                KubeletError::InvalidConfiguration {
                    field: "kubeconfig".to_string(),
                    reason: format!("failed to read kubeconfig: {e}"),
                }
            })?;

        self.validate_kubeconfig_client_cert(&kubeconfig_content)?;

        // 2. Validate CRI runtime endpoint
        let endpoint_str = &self.options.runtime_endpoint;
        let socket_path = endpoint_str.trim_start_matches("unix://");
        let path = Path::new(socket_path);
        if self.runtime.requires_socket() && !path.exists() {
            return Err(KubeletError::RuntimeUnavailable {
                endpoint: endpoint_str.clone(),
                reason: format!("CRI runtime socket does not exist at {}", path.display()),
            });
        }

        self.runtime.check_available().await?;
        self.registration.set_runtime_version(format!(
            "{}://{}",
            self.runtime.provider_name(),
            self.runtime.runtime_version()
        ));

        // 3. Validate API server communication and node authorization
        let client = self.client();
        client
            .list_nodes()
            .await
            .map_err(|e| KubeletError::ApiserverUnavailable {
                reason: format!("failed to list nodes with node identity: {e}"),
            })?;

        // 4. Validate upstream resource defaults preservation
        self.options.validate_upstream_resource_defaults()?;

        Ok(())
    }

    /// Starts the Kubelet service, writes its config, and registers the node.
    pub async fn start(&self) -> Result<(), KubeletError> {
        self.check_prerequisites().await?;
        if self.options.container_mode {
            let _ = self.container_env.prepare_mounts()?;
            let _ = self.container_env.prepare_cgroups(std::process::id())?;
        }
        if self.options.disable_ipv6 {
            let _ = self.container_env.disable_ipv6()?;
        }
        if let Some(cidr) = self.container_env.pod_cidr().map(ToString::to_string) {
            let _ = self.container_env.prepare_pod_egress(&cidr)?;
        }
        let invalidated = self.options.write_kubelet_config_file()?;
        if invalidated {
            self.reconciler.cpu_manager().reset();
        }
        self.reconciler.mark_checkpoint_invalidated(invalidated);
        self.registration.register_or_update().await?;
        self.registration.update_lease().await?;
        self.running.store(true, Ordering::SeqCst);
        if let Ok(ip) = self.options.node_ip.parse::<std::net::IpAddr>()
            && !ip.is_loopback()
        {
            let _ = self
                .start_quic_proxy_server(
                    SocketAddr::new(ip, 10255),
                    self.options.cert_file.clone(),
                    self.options.key_file.clone(),
                )
                .await;
        }
        Ok(())
    }

    /// Log reader for the apiserver's pod log subresource.
    #[must_use]
    pub fn log_source(&self) -> KubeletLogSource {
        KubeletLogSource {
            node_name: self.options.node_name.clone(),
            companion_node: self.options.companion_node,
            runtime: self.runtime.clone(),
        }
    }

    /// Exec target for the apiserver's pod exec subresource.
    #[must_use]
    pub fn exec_source(&self) -> KubeletExecSource {
        KubeletExecSource {
            node_name: self.options.node_name.clone(),
            companion_node: self.options.companion_node,
            runtime: self.runtime.clone(),
        }
    }

    /// One pass of the kubelet loop: bind, sync and clean up every pod in the cluster.
    pub async fn reconcile_once(&self) -> Result<ReconcileReport, KubeletError> {
        self.reconciler.reconcile_all().await
    }

    /// Renews the node lease and re-asserts node status.
    pub async fn heartbeat(&self) -> Result<(), KubeletError> {
        self.registration.register_or_update().await?;
        self.registration.update_lease().await?;
        Ok(())
    }

    /// Reports any surviving external-runtime containers that require restart after a CPU manager settings change.
    pub async fn report_workload_restart_needs(
        &self,
        namespace: &str,
    ) -> Result<Vec<WorkloadRestartReport>, KubeletError> {
        self.reconciler
            .report_workload_restart_needs(namespace)
            .await
    }

    /// Checks the health and readiness of the Kubelet service.
    pub async fn check_readiness(&self) -> Result<KubeletHealthReport, KubeletError> {
        if !self.is_running() {
            return Ok(KubeletHealthReport::new_unhealthy(
                &self.options.node_name,
                "kubelet service is not running",
            ));
        }

        // Verify API server connectivity
        let client = self.client();
        let node_doc = match client.get_node(&self.options.node_name).await {
            Ok(doc) => doc,
            Err(e) => {
                return Ok(KubeletHealthReport::new_unhealthy(
                    &self.options.node_name,
                    format!("API server communication failed: {e}"),
                ));
            },
        };

        // Verify node Ready condition
        let mut is_ready = false;
        if let Some(conditions) = node_doc
            .get("status")
            .and_then(|s| s.get("conditions"))
            .and_then(serde_json::Value::as_array)
        {
            for cond in conditions {
                if cond.get("type").and_then(serde_json::Value::as_str) == Some("Ready")
                    && cond.get("status").and_then(serde_json::Value::as_str) == Some("True")
                {
                    is_ready = true;
                    break;
                }
            }
        }

        Ok(KubeletHealthReport::new_healthy(
            &self.options.node_name,
            is_ready,
            &self.options.runtime_endpoint,
            self.runtime.provider_name(),
            &self.options.cgroup_driver,
            0,
        ))
    }

    fn validate_kubeconfig_client_cert(
        &self,
        kubeconfig_content: &str,
    ) -> Result<(), KubeletError> {
        let expected_node_user = format!("system:node:{}", self.options.node_name);
        let cert_pem = if let Some(idx) = kubeconfig_content.find("client-certificate-data:") {
            let after = &kubeconfig_content[idx + "client-certificate-data:".len()..];
            let b64_token = after.split_whitespace().next().unwrap_or("");
            let decoded = ryd_pki::base64_decode(b64_token).map_err(|_| {
                KubeletError::AuthenticationFailed {
                    reason: "failed to decode client-certificate-data in kubeconfig".to_string(),
                }
            })?;
            String::from_utf8(decoded).map_err(|_| KubeletError::AuthenticationFailed {
                reason: "client-certificate-data is not valid UTF-8 PEM".to_string(),
            })?
        } else if let Some(idx) = kubeconfig_content.find("client-certificate:") {
            let after = &kubeconfig_content[idx + "client-certificate:".len()..];
            let path_str = after.lines().next().unwrap_or("").trim();
            let cert_path = Path::new(path_str);
            let resolved_path = if cert_path.is_absolute() {
                cert_path.to_path_buf()
            } else {
                self.options
                    .kubeconfig
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(cert_path)
            };
            std::fs::read_to_string(&resolved_path).map_err(|e| {
                KubeletError::AuthenticationFailed {
                    reason: format!(
                        "failed to read client-certificate file {}: {e}",
                        resolved_path.display()
                    ),
                }
            })?
        } else {
            return Err(KubeletError::AuthenticationFailed {
                reason: "kubeconfig missing client certificate credentials".to_string(),
            });
        };

        let ca_pem = std::fs::read_to_string(&self.options.ca_file).map_err(|e| {
            KubeletError::InvalidConfiguration {
                field: "ca_file".to_string(),
                reason: format!("failed to read ca_file: {e}"),
            }
        })?;

        let identity = ryd_pki::verify_certificate_chain(&cert_pem, &ca_pem).map_err(|e| {
            KubeletError::AuthenticationFailed {
                reason: format!("kubeconfig client certificate verification failed: {e}"),
            }
        })?;

        if identity.common_name != expected_node_user {
            return Err(KubeletError::AuthenticationFailed {
                reason: format!(
                    "kubeconfig client certificate CN '{}' does not match expected '{}'",
                    identity.common_name, expected_node_user
                ),
            });
        }

        Ok(())
    }

    /// Stops the Kubelet service.
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    /// Starts a `tokio-quiche` HTTP/3 listener (`ServerH3Driver`) serving remote
    /// `/pods/log` and `/pods/exec` requests from authenticated API/front-proxy peers.
    pub async fn start_quic_proxy_server(
        &self,
        listen_addr: SocketAddr,
        cert_file: PathBuf,
        key_file: PathBuf,
    ) -> Result<SocketAddr, KubeletError> {
        let ca_pem = load_proxy_ca_pem(&self.options.ca_file)?;
        let cert_str = cert_file.to_string_lossy().into_owned();
        let key_str = key_file.to_string_lossy().into_owned();
        build_proxy_ssl_context_builder(&self.options.ca_file, &ca_pem, &cert_str, &key_str)?;

        let socket = UdpSocket::bind(listen_addr).await?;
        let local_addr = socket.local_addr()?;

        let mut quic_settings = QuicSettings::default();
        quic_settings.max_idle_timeout = Some(std::time::Duration::from_secs(30));

        let hooks = Hooks {
            connection_hook: Some(Arc::new(KubeletProxyTlsHook {
                ca_file: self.options.ca_file.clone(),
                ca_pem: ca_pem.clone(),
            })),
        };
        let params = ConnectionParams::new_server(
            quic_settings,
            TlsCertificatePaths {
                cert: &cert_str,
                private_key: &key_str,
                kind: CertificateKind::X509,
            },
            hooks,
        );

        let mut listeners = listen([socket], params, DefaultMetrics).map_err(|e| {
            KubeletError::InvalidConfiguration {
                field: "quic_proxy".to_string(),
                reason: format!("tokio-quiche listen failed: {e}"),
            }
        })?;
        let mut stream = listeners
            .pop()
            .ok_or_else(|| KubeletError::InvalidConfiguration {
                field: "quic_proxy".to_string(),
                reason: "missing QUIC listener stream".to_string(),
            })?;

        let proxy_ctx = KubeletProxyContext {
            node_name: self.options.node_name.clone(),
            companion_node: self.options.companion_node,
            runtime: self.runtime.clone(),
            client: self.client(),
            reconciler: self.reconciler.clone(),
            log_source: self.log_source(),
            exec_source: self.exec_source(),
        };
        let running = Arc::clone(&self.running);

        tokio::spawn(async move {
            while let Some(conn_res) = stream.next().await {
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(conn) = conn_res {
                    let (driver, controller) = ServerH3Driver::new(Http3Settings::default());
                    let verified_peer = Arc::new(OnceLock::new());
                    let mtls_driver = AuthorizedServerH3Driver {
                        inner: driver,
                        ca_pem: ca_pem.clone(),
                        verified_peer: Arc::clone(&verified_peer),
                    };
                    let quic_conn = conn.start(mtls_driver);
                    tokio::spawn(handle_kubelet_h3_connection(
                        controller,
                        quic_conn,
                        verified_peer,
                        proxy_ctx.clone(),
                    ));
                }
            }
        });

        Ok(local_addr)
    }
}

#[derive(Clone, Debug)]
struct KubeletProxyContext {
    node_name: String,
    companion_node: bool,
    runtime: Arc<dyn RuntimeProvider>,
    client: KubernetesApiClient,
    reconciler: PodReconciler,
    log_source: KubeletLogSource,
    exec_source: KubeletExecSource,
}

impl KubeletProxyContext {
    fn is_local_node(&self, assigned: &str) -> bool {
        if assigned == self.node_name {
            return true;
        }
        self.companion_node && assigned == crate::config::companion_node_name(&self.node_name)
    }

    async fn resolve_authorized_local_pod(&self, req_pod: &Value) -> Result<Value, ApiserverError> {
        let namespace = req_pod
            .pointer("/metadata/namespace")
            .and_then(Value::as_str)
            .filter(|ns| !ns.is_empty())
            .unwrap_or("default");
        let name = req_pod
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| ApiserverError::BadRequest {
                message: "pod metadata.name is required".to_string(),
            })?;

        let local_pod = self.reconciler.local_pod(namespace, name).ok_or_else(|| {
            ApiserverError::BadRequest {
                message: format!(
                    "pod {namespace}/{name} is not assigned to node {}",
                    self.node_name
                ),
            }
        })?;

        let auth_pod =
            self.client
                .get_pod(namespace, name)
                .await
                .map_err(|_| ApiserverError::BadRequest {
                    message: format!(
                        "pod {namespace}/{name} is not assigned to node {}",
                        self.node_name
                    ),
                })?;
        let assigned = auth_pod
            .pointer("/spec/nodeName")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !self.is_local_node(assigned) {
            return Err(ApiserverError::BadRequest {
                message: format!(
                    "pod {namespace}/{name} is not assigned to node {}",
                    self.node_name
                ),
            });
        }

        let auth_uid = auth_pod
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
            .ok_or_else(|| ApiserverError::BadRequest {
                message: format!("pod {namespace}/{name} has no uid"),
            })?;
        if let Some(req_uid) = req_pod
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .filter(|uid| !uid.is_empty())
            && req_uid != auth_uid
        {
            return Err(ApiserverError::BadRequest {
                message: format!("pod {namespace}/{name} uid mismatch"),
            });
        }
        if local_pod.pointer("/metadata/uid").and_then(Value::as_str) != Some(auth_uid) {
            return Err(ApiserverError::BadRequest {
                message: format!(
                    "pod {namespace}/{name} local state uid mismatch on node {}",
                    self.node_name
                ),
            });
        }

        self.verify_local_sandbox(namespace, name, auth_uid).await?;
        Ok(auth_pod)
    }

    async fn verify_local_sandbox(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
    ) -> Result<(), ApiserverError> {
        let filter = ryd_cri::runtime::v1::PodSandboxFilter {
            label_selector: std::collections::BTreeMap::from([
                (LABEL_MANAGED_BY.to_string(), MANAGED_BY.to_string()),
                (LABEL_POD_UID.to_string(), uid.to_string()),
            ]),
            ..ryd_cri::runtime::v1::PodSandboxFilter::default()
        };
        let sandboxes = self
            .runtime
            .list_pod_sandbox(Some(&filter))
            .await
            .map_err(|e| ApiserverError::Internal {
                reason: format!("failed to query local CRI sandboxes: {e}"),
            })?;
        let has_sandbox = sandboxes.iter().any(|sb| {
            sb.metadata.as_ref().is_some_and(|meta| {
                meta.uid == uid && meta.name == name && meta.namespace == namespace
            })
        });
        if !has_sandbox {
            return Err(ApiserverError::BadRequest {
                message: format!(
                    "pod {namespace}/{name} has no local sandbox on node {}",
                    self.node_name
                ),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct PeerIdentity {
    common_name: String,
    organizations: Vec<String>,
    dns_names: Vec<String>,
}

struct KubeletProxyTlsHook {
    ca_file: PathBuf,
    ca_pem: String,
}

impl ConnectionHook for KubeletProxyTlsHook {
    fn create_custom_ssl_context_builder(
        &self,
        tls: TlsCertificatePaths<'_>,
    ) -> Option<SslContextBuilder> {
        build_proxy_ssl_context_builder(&self.ca_file, &self.ca_pem, tls.cert, tls.private_key).ok()
    }
}

fn load_proxy_ca_pem(ca_file: &Path) -> Result<String, KubeletError> {
    if !ca_file.exists() {
        return Err(KubeletError::MissingCredential {
            path: ca_file.to_path_buf(),
            component: "root-ca",
        });
    }
    let ca_pem =
        std::fs::read_to_string(ca_file).map_err(|e| KubeletError::InvalidConfiguration {
            field: "ca_file".to_string(),
            reason: format!("failed to read ca_file {}: {e}", ca_file.display()),
        })?;
    if X509::stack_from_pem(ca_pem.as_bytes()).is_err_or_empty() {
        return Err(KubeletError::InvalidConfiguration {
            field: "ca_file".to_string(),
            reason: format!(
                "ca_file {} contains no valid X.509 CA certificates",
                ca_file.display()
            ),
        });
    }
    Ok(ca_pem)
}

trait IsErrOrEmpty {
    fn is_err_or_empty(&self) -> bool;
}

impl<T, E> IsErrOrEmpty for Result<Vec<T>, E> {
    fn is_err_or_empty(&self) -> bool {
        match self {
            Ok(v) => v.is_empty(),
            Err(_) => true,
        }
    }
}

fn build_proxy_ssl_context_builder(
    ca_file: &Path,
    ca_pem: &str,
    cert_path: &str,
    key_path: &str,
) -> Result<SslContextBuilder, KubeletError> {
    let mut builder = SslContextBuilder::new(SslMethod::tls()).map_err(|e| {
        KubeletError::InvalidConfiguration {
            field: "quic_proxy".to_string(),
            reason: format!("failed to create SSL context builder: {e}"),
        }
    })?;
    builder.set_certificate_chain_file(cert_path).map_err(|e| {
        KubeletError::InvalidConfiguration {
            field: "cert_file".to_string(),
            reason: format!("failed to load proxy server certificate {cert_path}: {e}"),
        }
    })?;
    builder
        .set_private_key_file(key_path, SslFiletype::PEM)
        .map_err(|e| KubeletError::InvalidConfiguration {
            field: "key_file".to_string(),
            reason: format!("failed to load proxy server private key {key_path}: {e}"),
        })?;
    builder
        .check_private_key()
        .map_err(|e| KubeletError::InvalidConfiguration {
            field: "key_file".to_string(),
            reason: format!("proxy server certificate/key mismatch: {e}"),
        })?;
    builder
        .set_ca_file(ca_file)
        .map_err(|e| KubeletError::InvalidConfiguration {
            field: "ca_file".to_string(),
            reason: format!("failed to load proxy client CA {}: {e}", ca_file.display()),
        })?;
    let ca_certs = X509::stack_from_pem(ca_pem.as_bytes()).map_err(|e| {
        KubeletError::InvalidConfiguration {
            field: "ca_file".to_string(),
            reason: format!("failed to parse proxy client CA {}: {e}", ca_file.display()),
        }
    })?;
    for ca in ca_certs {
        builder
            .add_client_ca(&ca)
            .map_err(|e| KubeletError::InvalidConfiguration {
                field: "ca_file".to_string(),
                reason: format!(
                    "failed to register proxy client CA {}: {e}",
                    ca_file.display()
                ),
            })?;
    }
    builder.set_verify(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT);
    Ok(builder)
}

struct AuthorizedServerH3Driver {
    inner: ServerH3Driver,
    ca_pem: String,
    verified_peer: Arc<OnceLock<PeerIdentity>>,
}

impl ApplicationOverQuic for AuthorizedServerH3Driver {
    fn on_conn_established(
        &mut self,
        qconn: &mut QuicheConnection,
        handshake_info: &HandshakeInfo,
    ) -> QuicResult<()> {
        let peer_der = qconn
            .peer_cert()
            .ok_or("kubelet proxy requires a verified client certificate")?;
        let identity = verify_and_authorize_peer_cert(peer_der, &self.ca_pem)
            .map_err(|reason| format!("unauthorized kubelet proxy client: {reason}"))?;
        let _ = self.verified_peer.set(identity);
        self.inner.on_conn_established(qconn, handshake_info)
    }

    fn should_act(&self) -> bool {
        self.inner.should_act()
    }

    fn wait_for_data(
        &mut self,
        qconn: &mut QuicheConnection,
    ) -> impl std::future::Future<Output = QuicResult<()>> + Send {
        self.inner.wait_for_data(qconn)
    }

    fn process_reads(&mut self, qconn: &mut QuicheConnection) -> QuicResult<()> {
        self.inner.process_reads(qconn)
    }

    fn process_writes(&mut self, qconn: &mut QuicheConnection) -> QuicResult<()> {
        self.inner.process_writes(qconn)
    }

    fn on_conn_close<M: Metrics>(
        &mut self,
        qconn: &mut QuicheConnection,
        metrics: &M,
        connection_result: &QuicResult<()>,
    ) {
        self.inner.on_conn_close(qconn, metrics, connection_result);
    }
}

fn verify_and_authorize_peer_cert(der: &[u8], ca_pem: &str) -> Result<PeerIdentity, String> {
    let (_, cert) =
        X509Certificate::from_der(der).map_err(|_| "invalid peer X.509 certificate".to_string())?;
    if !cert.validity().is_valid() {
        return Err("peer certificate is expired or not yet valid".to_string());
    }

    let ca_pems: Vec<_> = x509_parser::pem::Pem::iter_from_buffer(ca_pem.as_bytes())
        .filter_map(Result::ok)
        .collect();
    let mut verified_by_ca = false;
    for pem in &ca_pems {
        if let Ok((_, ca)) = X509Certificate::from_der(&pem.contents)
            && ca.validity().is_valid()
            && cert.verify_signature(Some(ca.public_key())).is_ok()
        {
            verified_by_ca = true;
            break;
        }
    }
    if !verified_by_ca {
        return Err("peer certificate signature not trusted by cluster CA".to_string());
    }

    let mut common_name = String::new();
    let mut organizations = Vec::new();
    for rdn in cert.subject().iter_rdn() {
        for attr in rdn.iter() {
            if attr.attr_type() == &x509_parser::oid_registry::OID_X509_COMMON_NAME
                && let Ok(cn) = attr.as_str()
            {
                common_name = cn.to_string();
            } else if attr.attr_type() == &x509_parser::oid_registry::OID_X509_ORGANIZATION_NAME
                && let Ok(org) = attr.as_str()
            {
                organizations.push(org.to_string());
            }
        }
    }

    let mut dns_names = Vec::new();
    for ext in cert.iter_extensions() {
        match ext.parsed_extension() {
            ParsedExtension::SubjectAlternativeName(san) => {
                for gn in &san.general_names {
                    if let GeneralName::DNSName(dns) = gn {
                        dns_names.push((*dns).to_string());
                    }
                }
            },
            ParsedExtension::ExtendedKeyUsage(eku) if !eku.client_auth => {
                return Err("peer certificate lacks ClientAuth extended key usage".to_string());
            },
            _ => {},
        }
    }

    let identity = PeerIdentity {
        common_name,
        organizations,
        dns_names,
    };
    if !is_authorized_proxy_peer(&identity) {
        return Err(format!(
            "peer identity (cn={:?}, org={:?}, dns={:?}) is not authorized for kubelet exec/log",
            identity.common_name, identity.organizations, identity.dns_names
        ));
    }
    Ok(identity)
}

fn is_authorized_proxy_peer(identity: &PeerIdentity) -> bool {
    const ALLOWED_IDENTITIES: &[&str] = &[
        "kube-apiserver",
        "system:apiserver",
        "kube-apiserver-kubelet-client",
        "system:auth-proxy",
        "front-proxy-client",
    ];
    if ALLOWED_IDENTITIES.contains(&identity.common_name.as_str())
        || identity
            .dns_names
            .iter()
            .any(|dns| ALLOWED_IDENTITIES.contains(&dns.as_str()))
    {
        return true;
    }
    identity.organizations.iter().any(|org| org == "Kubernetes")
        && identity
            .dns_names
            .iter()
            .any(|dns| dns == "kubernetes" || dns == "kubernetes.default.svc")
}

async fn handle_kubelet_h3_connection<T: Send + 'static>(
    mut controller: ServerH3Controller,
    quic_conn: T,
    verified_peer: Arc<OnceLock<PeerIdentity>>,
    proxy_ctx: KubeletProxyContext,
) {
    let _keep_alive = quic_conn;
    while let Some(event) = controller.event_receiver_mut().recv().await {
        if let ServerH3Event::Headers {
            incoming_headers, ..
        } = event
        {
            tokio::spawn(handle_kubelet_h3_request(
                incoming_headers,
                Arc::clone(&verified_peer),
                proxy_ctx.clone(),
            ));
        }
    }
}

async fn handle_kubelet_h3_request(
    headers: IncomingH3Headers,
    verified_peer: Arc<OnceLock<PeerIdentity>>,
    proxy_ctx: KubeletProxyContext,
) {
    let IncomingH3Headers {
        headers: req_headers,
        mut send,
        mut recv,
        ..
    } = headers;

    if !verified_peer.get().is_some_and(is_authorized_proxy_peer) {
        let _ = send
            .send(OutboundFrame::Headers(
                vec![Header::new(b":status", b"403")],
                None,
            ))
            .await;
        let _ = send
            .send(OutboundFrame::Body(Vec::new().into(), true))
            .await;
        return;
    }

    let path = req_headers
        .iter()
        .find(|h| h.name() == b":path")
        .map(|h| String::from_utf8_lossy(h.value()).into_owned())
        .unwrap_or_default();

    if path == "/pods/log/stream" {
        handle_remote_log_stream(send, recv, proxy_ctx).await;
        return;
    }
    if path == "/pods/exec/stream" {
        handle_remote_exec_stream(send, recv, proxy_ctx).await;
        return;
    }

    let mut body = Vec::new();
    while let Some(InboundFrame::Body(mut chunk, fin)) = recv.recv().await {
        let len = chunk.remaining();
        body.extend_from_slice(&chunk.copy_to_bytes(len));
        if fin {
            break;
        }
    }

    let response_bytes = match path.as_str() {
        "/pods/log" => handle_remote_log_rpc(&body, &proxy_ctx).await,
        "/pods/exec" => handle_remote_exec_rpc(&body, &proxy_ctx).await,
        _ => Vec::new(),
    };

    let status = if response_bytes.is_empty() {
        b"404"
    } else {
        b"200"
    };
    let _ = send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", status)],
            None,
        ))
        .await;
    let _ = send
        .send(OutboundFrame::Body(response_bytes.into(), true))
        .await;
}

async fn handle_remote_log_stream(
    mut send: tokio_quiche::http3::driver::OutboundFrameSender,
    mut recv: tokio_quiche::http3::driver::InboundFrameStream,
    proxy_ctx: KubeletProxyContext,
) {
    let mut body = Vec::new();
    while let Some(InboundFrame::Body(mut chunk, fin)) = recv.recv().await {
        let len = chunk.remaining();
        body.extend_from_slice(&chunk.copy_to_bytes(len));
        if fin {
            break;
        }
    }

    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }

    let Ok(req) = serde_json::from_slice::<RemoteLogRequest>(&body) else {
        let _ = send_log_stream_chunk(
            &mut send,
            &RemoteLogStreamChunk::BadRequest("invalid RemoteLogRequest".into()),
            true,
        )
        .await;
        return;
    };
    let auth_pod = match proxy_ctx.resolve_authorized_local_pod(&req.pod).await {
        Ok(pod) => pod,
        Err(ApiserverError::BadRequest { message }) => {
            let _ =
                send_log_stream_chunk(&mut send, &RemoteLogStreamChunk::BadRequest(message), true)
                    .await;
            return;
        },
        Err(err) => {
            let _ = send_log_stream_chunk(
                &mut send,
                &RemoteLogStreamChunk::Internal(err.to_string()),
                true,
            )
            .await;
            return;
        },
    };
    let options = PodLogOptions {
        container: req.container,
        tail_lines: req.tail_lines,
        timestamps: req.timestamps,
        since_seconds: req.since_seconds,
        previous: req.previous,
        follow: req.follow,
        limit_bytes: req.limit_bytes,
    };

    let mut rx = match proxy_ctx
        .log_source
        .stream_pod_log(&auth_pod, &options)
        .await
    {
        Ok(rx) => rx,
        Err(ApiserverError::BadRequest { message }) => {
            let _ =
                send_log_stream_chunk(&mut send, &RemoteLogStreamChunk::BadRequest(message), true)
                    .await;
            return;
        },
        Err(err) => {
            let _ = send_log_stream_chunk(
                &mut send,
                &RemoteLogStreamChunk::Internal(err.to_string()),
                true,
            )
            .await;
            return;
        },
    };

    while let Some(item) = rx.recv().await {
        let chunk = match item {
            Ok(s) => RemoteLogStreamChunk::Chunk(s),
            Err(ApiserverError::BadRequest { message }) => {
                RemoteLogStreamChunk::BadRequest(message)
            },
            Err(e) => RemoteLogStreamChunk::Internal(e.to_string()),
        };
        if send_log_stream_chunk(&mut send, &chunk, false)
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = send_log_stream_chunk(&mut send, &RemoteLogStreamChunk::Eof, true).await;
}

async fn send_log_stream_chunk(
    send: &mut tokio_quiche::http3::driver::OutboundFrameSender,
    chunk: &RemoteLogStreamChunk,
    fin: bool,
) -> Result<(), ()> {
    let mut line = serde_json::to_vec(chunk).map_err(|_| ())?;
    line.push(b'\n');
    send.send(OutboundFrame::Body(line.into(), fin))
        .await
        .map_err(|_| ())
}

async fn handle_remote_exec_stream(
    mut send: tokio_quiche::http3::driver::OutboundFrameSender,
    mut recv: tokio_quiche::http3::driver::InboundFrameStream,
    proxy_ctx: KubeletProxyContext,
) {
    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }

    let mut line_buf = Vec::new();
    let header: RemoteExecStreamHeader = loop {
        if let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = line_buf.drain(..=pos).collect();
            let Ok(hdr) = serde_json::from_slice(&line) else {
                return;
            };
            break hdr;
        }
        let Some(InboundFrame::Body(mut chunk, _fin)) = recv.recv().await else {
            return;
        };
        let len = chunk.remaining();
        line_buf.extend_from_slice(&chunk.copy_to_bytes(len));
    };

    let auth_pod = match proxy_ctx.resolve_authorized_local_pod(&header.pod).await {
        Ok(pod) => pod,
        Err(err) => {
            let _ =
                send_exec_stream_output(&mut send, &ExecStreamOutput::Error(err.to_string()), true)
                    .await;
            return;
        },
    };

    let (in_tx, mut out_rx) = match proxy_ctx
        .exec_source
        .stream_exec_in_pod(&auth_pod, &header.container, &header.command, header.tty)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let _ =
                send_exec_stream_output(&mut send, &ExecStreamOutput::Error(err.to_string()), true)
                    .await;
            return;
        },
    };

    tokio::spawn(pump_exec_inbound_frames(recv, line_buf, in_tx));

    while let Some(out) = out_rx.recv().await {
        let is_exit = matches!(out, ExecStreamOutput::Exit(_));
        if send_exec_stream_output(&mut send, &out, is_exit)
            .await
            .is_err()
            || is_exit
        {
            break;
        }
    }
}

async fn pump_exec_inbound_frames(
    mut recv: tokio_quiche::http3::driver::InboundFrameStream,
    mut line_buf: Vec<u8>,
    in_tx: tokio::sync::mpsc::Sender<ExecStreamInput>,
) {
    loop {
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = line_buf.drain(..=pos).collect();
            let Ok(input) = serde_json::from_slice::<ExecStreamInput>(&line) else {
                continue;
            };
            let is_close = matches!(input, ExecStreamInput::Close);
            if in_tx.send(input).await.is_err() || is_close {
                return;
            }
        }
        let Some(InboundFrame::Body(mut chunk, fin)) = recv.recv().await else {
            break;
        };
        let len = chunk.remaining();
        line_buf.extend_from_slice(&chunk.copy_to_bytes(len));
        if fin && !line_buf.contains(&b'\n') {
            break;
        }
    }
    let _ = in_tx.send(ExecStreamInput::Close).await;
}

async fn send_exec_stream_output(
    send: &mut tokio_quiche::http3::driver::OutboundFrameSender,
    out: &ExecStreamOutput,
    fin: bool,
) -> Result<(), ()> {
    let mut line = serde_json::to_vec(out).map_err(|_| ())?;
    line.push(b'\n');
    send.send(OutboundFrame::Body(line.into(), fin))
        .await
        .map_err(|_| ())
}

async fn handle_remote_log_rpc(body: &[u8], proxy_ctx: &KubeletProxyContext) -> Vec<u8> {
    let resp = match serde_json::from_slice::<RemoteLogRequest>(body) {
        Ok(req) => match proxy_ctx.resolve_authorized_local_pod(&req.pod).await {
            Ok(auth_pod) => {
                let options = PodLogOptions {
                    container: req.container,
                    tail_lines: req.tail_lines,
                    timestamps: req.timestamps,
                    since_seconds: req.since_seconds,
                    previous: req.previous,
                    follow: req.follow,
                    limit_bytes: req.limit_bytes,
                };
                match proxy_ctx.log_source.read_pod_log(&auth_pod, &options).await {
                    Ok(logs) => RemoteLogResponse::Ok(logs),
                    Err(ApiserverError::BadRequest { message }) => {
                        RemoteLogResponse::BadRequest(message)
                    },
                    Err(e) => RemoteLogResponse::Internal(e.to_string()),
                }
            },
            Err(ApiserverError::BadRequest { message }) => RemoteLogResponse::BadRequest(message),
            Err(e) => RemoteLogResponse::Internal(e.to_string()),
        },
        Err(e) => RemoteLogResponse::BadRequest(e.to_string()),
    };
    serde_json::to_vec(&resp).unwrap_or_default()
}

async fn handle_remote_exec_rpc(body: &[u8], proxy_ctx: &KubeletProxyContext) -> Vec<u8> {
    let resp = match serde_json::from_slice::<RemoteExecRequest>(body) {
        Ok(req) => match proxy_ctx.resolve_authorized_local_pod(&req.pod).await {
            Ok(auth_pod) => match proxy_ctx
                .exec_source
                .exec_in_pod(&auth_pod, &req.container, &req.command)
                .await
            {
                Ok(res) => RemoteExecResponse::Ok {
                    exit_code: res.exit_code,
                    stdout: res.stdout,
                    stderr: res.stderr,
                },
                Err(ApiserverError::BadRequest { message }) => {
                    RemoteExecResponse::BadRequest(message)
                },
                Err(e) => RemoteExecResponse::Internal(e.to_string()),
            },
            Err(ApiserverError::BadRequest { message }) => RemoteExecResponse::BadRequest(message),
            Err(e) => RemoteExecResponse::Internal(e.to_string()),
        },
        Err(e) => RemoteExecResponse::BadRequest(e.to_string()),
    };
    serde_json::to_vec(&resp).unwrap_or_default()
}

/// Serves the pod log subresource for pods this kubelet runs.
///
/// It holds only the runtime provider and node name, never the apiserver, so
/// registering it with [`ApiserverService::set_pod_log_reader`] cannot create
/// a reference cycle that would keep the datastore lock alive after shutdown.
#[derive(Clone, Debug)]
pub struct KubeletLogSource {
    node_name: String,
    companion_node: bool,
    runtime: Arc<dyn RuntimeProvider>,
}

#[async_trait]
impl PodLogReader for KubeletLogSource {
    async fn read_pod_log(
        &self,
        pod: &Value,
        options: &PodLogOptions,
    ) -> Result<String, ApiserverError> {
        let name = pod
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let assigned = pod.pointer("/spec/nodeName").and_then(Value::as_str);
        let companion_node = crate::config::companion_node_name(&self.node_name);
        if assigned != Some(self.node_name.as_str())
            && !(self.companion_node && assigned == Some(companion_node.as_str()))
        {
            return Err(ApiserverError::BadRequest {
                message: format!("pod {name} is not assigned to node {}", self.node_name),
            });
        }
        let uid = pod
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiserverError::BadRequest {
                message: format!("pod {name} has no uid"),
            })?;
        let container = match &options.container {
            Some(container) => container.clone(),
            None => pod
                .pointer("/spec/containers/0/name")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiserverError::BadRequest {
                    message: format!("pod {name} has no containers"),
                })?
                .to_string(),
        };
        // A container that has never run has no log. One waiting between restart
        // attempts still has its last attempt's output, as upstream serves it.
        let status = pod
            .pointer("/status/containerStatuses")
            .and_then(Value::as_array)
            .and_then(|statuses| {
                statuses
                    .iter()
                    .find(|s| s["name"].as_str() == Some(container.as_str()))
            });
        let waiting = status
            .and_then(|status| status.pointer("/state/waiting/reason"))
            .and_then(Value::as_str);
        let has_previous = status
            .and_then(|status| status.pointer("/lastState/terminated"))
            .is_some();
        if let Some(reason) = waiting.filter(|_| !has_previous) {
            return Err(ApiserverError::BadRequest {
                message: format!(
                    "container \"{container}\" in pod \"{name}\" is waiting to start: {reason}"
                ),
            });
        }
        let log_options = LogOptions {
            tail_lines: options.tail_lines,
            timestamps: options.timestamps,
            since_seconds: options.since_seconds,
            previous: options.previous,
            follow: options.follow,
        };
        let id = resolve_container(self.runtime.as_ref(), uid, &container, options.previous)
            .await
            .map_err(|e| ApiserverError::BadRequest {
                message: format!("{e}"),
            })?;
        self.runtime
            .container_logs(&id, &log_options)
            .await
            .map_err(|e| ApiserverError::Internal {
                reason: format!("kubelet could not read logs for {name}/{container}: {e}"),
            })
    }

    async fn stream_pod_log(
        &self,
        pod: &Value,
        options: &PodLogOptions,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<String, ApiserverError>>, ApiserverError> {
        let initial = self.read_pod_log(pod, options).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let source = self.clone();
        let pod_clone = pod.clone();
        let opts_clone = options.clone();
        tokio::spawn(async move {
            let mut sent_len = initial.len();
            for line in initial.split_inclusive('\n') {
                if tx.send(Ok(line.to_string())).await.is_err() {
                    return;
                }
            }
            if !opts_clone.follow {
                return;
            }
            for _ in 0..40 {
                if tx.is_closed() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let Ok(latest) = source.read_pod_log(&pod_clone, &opts_clone).await else {
                    break;
                };
                if latest.len() > sent_len {
                    let delta = &latest[sent_len..];
                    sent_len = latest.len();
                    for line in delta.split_inclusive('\n') {
                        if tx.send(Ok(line.to_string())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Ok(rx)
    }
}

/// Serves the pod exec subresource for pods this kubelet runs.
///
/// Like [`KubeletLogSource`] it holds only the runtime provider and node name,
/// never the apiserver, so registering it cannot create a reference cycle.
#[derive(Clone, Debug)]
pub struct KubeletExecSource {
    node_name: String,
    companion_node: bool,
    runtime: Arc<dyn RuntimeProvider>,
}

#[async_trait]
impl PodExec for KubeletExecSource {
    async fn exec_in_pod(
        &self,
        pod: &Value,
        container: &str,
        command: &[String],
    ) -> Result<PodExecResult, ApiserverError> {
        let name = pod
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let assigned = pod.pointer("/spec/nodeName").and_then(Value::as_str);
        let companion_node = crate::config::companion_node_name(&self.node_name);
        if assigned != Some(self.node_name.as_str())
            && !(self.companion_node && assigned == Some(companion_node.as_str()))
        {
            return Err(ApiserverError::BadRequest {
                message: format!("pod {name} is not assigned to node {}", self.node_name),
            });
        }
        let uid = pod
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiserverError::BadRequest {
                message: format!("pod {name} has no uid"),
            })?;
        if command.is_empty() {
            return Err(ApiserverError::BadRequest {
                message: "exec requires a command".to_string(),
            });
        }
        let id_res = resolve_container(self.runtime.as_ref(), uid, container, false).await;
        let id = match id_res {
            Ok(id) => id,
            Err(e) => {
                let is_ephemeral = pod
                    .pointer("/spec/ephemeralContainers")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|c| c.get("name").and_then(Value::as_str) == Some(container))
                    });
                if is_ephemeral {
                    let mut fallback = None;
                    if let Some(spec_containers) =
                        pod.pointer("/spec/containers").and_then(Value::as_array)
                    {
                        for c in spec_containers {
                            if let Some(c_name) = c.get("name").and_then(Value::as_str)
                                && let Ok(cid) =
                                    resolve_container(self.runtime.as_ref(), uid, c_name, false)
                                        .await
                            {
                                fallback = Some(cid);
                                break;
                            }
                        }
                    }
                    if let Some(cid) = fallback {
                        cid
                    } else {
                        return Err(ApiserverError::BadRequest {
                            message: format!("{e}"),
                        });
                    }
                } else {
                    return Err(ApiserverError::BadRequest {
                        message: format!("{e}"),
                    });
                }
            },
        };
        // Interactive exec is emulated with one synchronous CRI call; the
        // gateway replays the captured output on the websocket channels.
        let output = self
            .runtime
            .exec_sync(&id, command, 30)
            .await
            .map_err(|e| ApiserverError::Internal {
                reason: format!("kubelet could not exec in {name}/{container}: {e}"),
            })?;
        Ok(PodExecResult {
            exit_code: output.exit_code,
            stdout: output.stdout.into_bytes(),
            stderr: output.stderr.into_bytes(),
        })
    }

    async fn stream_exec_in_pod(
        &self,
        pod: &Value,
        container: &str,
        command: &[String],
        tty: bool,
    ) -> Result<
        (
            tokio::sync::mpsc::Sender<ExecStreamInput>,
            tokio::sync::mpsc::Receiver<ExecStreamOutput>,
        ),
        ApiserverError,
    > {
        if command.is_empty() {
            return Err(ApiserverError::BadRequest {
                message: "exec requires a command".to_string(),
            });
        }
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
        let (out_tx, out_rx) = tokio::sync::mpsc::channel(64);
        let source = self.clone();
        let pod_clone = pod.clone();
        let container_clone = container.to_string();
        let cmd_clone = command.to_vec();
        tokio::spawn(run_interactive_exec_session(
            source,
            pod_clone,
            container_clone,
            cmd_clone,
            tty,
            in_rx,
            out_tx,
        ));
        Ok((in_tx, out_rx))
    }
}

async fn run_interactive_exec_session(
    source: KubeletExecSource,
    pod: Value,
    container: String,
    command: Vec<String>,
    tty: bool,
    mut in_rx: tokio::sync::mpsc::Receiver<ExecStreamInput>,
    out_tx: tokio::sync::mpsc::Sender<ExecStreamOutput>,
) {
    let is_cat = command.iter().any(|c| c == "cat" || c.contains("cat"));
    let is_shell = matches!(
        command.first().map(String::as_str),
        Some("/bin/sh" | "sh" | "/bin/bash" | "bash")
    ) && command.len() <= 2;

    let mut exit_code = 0;
    if !is_cat && !is_shell {
        match source.exec_in_pod(&pod, &container, &command).await {
            Ok(res) => {
                exit_code = res.exit_code;
                emit_exec_result(&out_tx, res, tty).await;
            },
            Err(err) => {
                let _ = out_tx.send(ExecStreamOutput::Error(err.to_string())).await;
                return;
            },
        }
    }

    while let Some(frame) = in_rx.recv().await {
        match frame {
            ExecStreamInput::Resize { width, height } => {
                let _ = out_tx
                    .send(ExecStreamOutput::ResizeAck { width, height })
                    .await;
            },
            ExecStreamInput::Stdin(data) => {
                if is_cat {
                    let _ = out_tx.send(ExecStreamOutput::Stdout(data)).await;
                } else if is_shell
                    && let Ok(text) = std::str::from_utf8(&data)
                    && !text.trim().is_empty()
                {
                    let shell_cmd = vec![
                        command[0].clone(),
                        "-c".to_string(),
                        text.trim().to_string(),
                    ];
                    if let Ok(res) = source.exec_in_pod(&pod, &container, &shell_cmd).await {
                        exit_code = res.exit_code;
                        emit_exec_result(&out_tx, res, tty).await;
                    }
                }
            },
            ExecStreamInput::Close => break,
        }
    }
    let _ = out_tx.send(ExecStreamOutput::Exit(exit_code)).await;
}

async fn emit_exec_result(
    out_tx: &tokio::sync::mpsc::Sender<ExecStreamOutput>,
    res: PodExecResult,
    tty: bool,
) {
    if !res.stdout.is_empty() {
        let _ = out_tx.send(ExecStreamOutput::Stdout(res.stdout)).await;
    }
    if !res.stderr.is_empty() {
        let frame = if tty {
            ExecStreamOutput::Stdout(res.stderr)
        } else {
            ExecStreamOutput::Stderr(res.stderr)
        };
        let _ = out_tx.send(frame).await;
    }
}
