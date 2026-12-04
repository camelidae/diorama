//! Pod Security Admission regression tests (`pod-security.kubernetes.io/{enforce,warn,audit}`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use ryd_apiserver::{
    ApiserverAdapter, ApiserverConfig, ApiserverError, ApiserverService, KubernetesStorage,
};
use ryd_datastore::{DatastoreConfig, DatastoreEngine};
use ryd_pki::cluster::{ClusterPki, ClusterPkiConfig};

fn setup_service(dir: &TempDir, allow_privileged: bool) -> (ApiserverService, std::path::PathBuf) {
    let node_ip: IpAddr = "127.0.0.1".parse().unwrap();
    let pki_dir = dir.path().join("pki");
    std::fs::create_dir_all(&pki_dir).unwrap();
    ClusterPki::new(ClusterPkiConfig::new(
        pki_dir.clone(),
        "test-node".to_string(),
        node_ip,
    ))
    .reconcile()
    .expect("pki reconcile");

    let mut apiserver_config = ApiserverConfig::default_for_pki(&pki_dir, node_ip);
    apiserver_config.allow_privileged = allow_privileged;
    if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") {
        apiserver_config.secure_port = listener.local_addr().unwrap().port();
    }

    let ds_config = DatastoreConfig::new(dir.path().join("datastore"));
    let (engine, _) = DatastoreEngine::open(ds_config).expect("datastore open");
    let storage = KubernetesStorage::new(engine.client(), "/registry");
    (ApiserverService::new(apiserver_config, storage), pki_dir)
}

fn privileged_host_pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": name },
        "spec": {
            "hostPID": true,
            "hostNetwork": true,
            "volumes": [{ "name": "host-root", "hostPath": { "path": "/" } }],
            "containers": [{
                "name": "app",
                "image": "busybox:1.36",
                "securityContext": { "privileged": true }
            }]
        }
    })
}

fn baseline_plain_pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": name },
        "spec": {
            "containers": [{
                "name": "app",
                "image": "nginx:1.27"
            }]
        }
    })
}

fn restricted_compliant_pod(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": name },
        "spec": {
            "securityContext": {
                "runAsNonRoot": true,
                "seccompProfile": { "type": "RuntimeDefault" }
            },
            "containers": [{
                "name": "app",
                "image": "nginx:1.27",
                "securityContext": {
                    "allowPrivilegeEscalation": false,
                    "capabilities": { "drop": ["ALL"] }
                }
            }]
        }
    })
}

async fn create_labelled_namespace(
    admin: &ryd_apiserver::KubernetesApiClient,
    name: &str,
    labels: Value,
) {
    let mut ns = admin.create_namespace(name).await.unwrap();
    ns["metadata"]["labels"] = labels;
    admin
        .replace_namespaced_or_cluster_namespace(name, ns)
        .await
        .unwrap();
}

trait NamespaceReplaceExt {
    async fn replace_namespaced_or_cluster_namespace(
        &self,
        name: &str,
        ns: Value,
    ) -> Result<Value, ApiserverError>;
}

impl NamespaceReplaceExt for ryd_apiserver::KubernetesApiClient {
    async fn replace_namespaced_or_cluster_namespace(
        &self,
        name: &str,
        ns: Value,
    ) -> Result<Value, ApiserverError> {
        let key = format!("{}/namespaces/{name}", self.storage().prefix());
        let bytes = serde_json::to_vec(&ns)?;
        let existing = self.storage().get(&key).await?.unwrap();
        self.storage()
            .update(&key, bytes, Some(existing.mod_revision))
            .await?;
        self.get_namespace(name).await
    }
}

#[tokio::test]
async fn pod_security_enforce_restricted_rejects_privileged_host_ns_host_path() {
    let temp = TempDir::new().unwrap();
    let (service, _) = setup_service(&temp, true);
    service.check_prerequisites().await.unwrap();
    let admin = service.admin_client();

    create_labelled_namespace(
        &admin,
        "restricted-ns",
        json!({ "pod-security.kubernetes.io/enforce": "restricted" }),
    )
    .await;

    let err = admin
        .create_pod("restricted-ns", privileged_host_pod("bad-pod"))
        .await
        .expect_err(
            "privileged/hostPID/hostNetwork/hostPath pod must be rejected under restricted",
        );
    assert!(
        matches!(err, ApiserverError::AdmissionDenied { .. }),
        "expected AdmissionDenied, got {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("privileged"), "got: {msg}");
    assert!(msg.contains("hostPID"), "got: {msg}");
    assert!(msg.contains("hostNetwork"), "got: {msg}");
    assert!(msg.contains("hostPath"), "got: {msg}");

    let err_plain = admin
        .create_pod("restricted-ns", baseline_plain_pod("plain-pod"))
        .await
        .expect_err("baseline-only pod must be rejected under enforce=restricted");
    assert!(matches!(err_plain, ApiserverError::AdmissionDenied { .. }));

    let ok_pod = admin
        .create_pod("restricted-ns", restricted_compliant_pod("safe-pod"))
        .await
        .expect("restricted-compliant pod must be admitted");
    assert_eq!(ok_pod["metadata"]["name"], "safe-pod");
}

#[tokio::test]
async fn pod_security_enforce_baseline_rejects_privileged_and_allows_plain_pod() {
    let temp = TempDir::new().unwrap();
    let (service, _) = setup_service(&temp, true);
    service.check_prerequisites().await.unwrap();
    let admin = service.admin_client();

    create_labelled_namespace(
        &admin,
        "baseline-ns",
        json!({ "pod-security.kubernetes.io/enforce": "baseline" }),
    )
    .await;

    for (name, spec) in [
        (
            "priv-pod",
            json!({
                "containers": [{ "name": "c", "image": "busybox", "securityContext": { "privileged": true } }]
            }),
        ),
        (
            "hostpid-pod",
            json!({
                "hostPID": true,
                "containers": [{ "name": "c", "image": "busybox" }]
            }),
        ),
        (
            "hostnet-pod",
            json!({
                "hostNetwork": true,
                "containers": [{ "name": "c", "image": "busybox" }]
            }),
        ),
        (
            "hostpath-pod",
            json!({
                "volumes": [{ "name": "v", "hostPath": { "path": "/var/log" } }],
                "containers": [{ "name": "c", "image": "busybox" }]
            }),
        ),
    ] {
        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": name },
            "spec": spec,
        });
        let err = admin
            .create_pod("baseline-ns", pod)
            .await
            .expect_err("pod violating baseline must be rejected");
        assert!(
            matches!(err, ApiserverError::AdmissionDenied { .. }),
            "{name}: got {err:?}"
        );
    }

    let ok_pod = admin
        .create_pod("baseline-ns", baseline_plain_pod("plain-pod"))
        .await
        .expect("plain pod must be admitted under enforce=baseline");
    assert_eq!(ok_pod["metadata"]["name"], "plain-pod");
}

#[tokio::test]
async fn pod_security_allows_privileged_and_unlabelled_namespaces() {
    let temp = TempDir::new().unwrap();
    let (service, _) = setup_service(&temp, true);
    service.check_prerequisites().await.unwrap();
    let admin = service.admin_client();

    create_labelled_namespace(
        &admin,
        "priv-ns",
        json!({ "pod-security.kubernetes.io/enforce": "privileged" }),
    )
    .await;
    admin.create_namespace("unlabelled-ns").await.unwrap();

    admin
        .create_pod("priv-ns", privileged_host_pod("priv-pod"))
        .await
        .expect("privileged namespace must admit privileged pod");
    admin
        .create_pod("unlabelled-ns", privileged_host_pod("unlabelled-pod"))
        .await
        .expect("unlabelled namespace must admit privileged pod");
}

#[tokio::test]
async fn allow_privileged_false_rejects_privileged_even_in_unlabelled_namespace() {
    let temp = TempDir::new().unwrap();
    let (service, _) = setup_service(&temp, false);
    service.check_prerequisites().await.unwrap();
    let admin = service.admin_client();

    admin.create_namespace("open-ns").await.unwrap();
    let err = admin
        .create_pod("open-ns", privileged_host_pod("priv-pod"))
        .await
        .expect_err("allow_privileged=false must reject privileged pod");
    assert!(matches!(err, ApiserverError::AdmissionDenied { .. }));
}

fn load_certs(path: &std::path::Path) -> Vec<CertificateDer<'static>> {
    let bytes = std::fs::read(path).unwrap();
    CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn load_key(path: &std::path::Path) -> PrivateKeyDer<'static> {
    let bytes = std::fs::read(path).unwrap();
    PrivateKeyDer::from_pem_slice(&bytes).unwrap()
}

async fn https_request(
    addr: std::net::SocketAddr,
    pki: &std::path::Path,
    method: &str,
    path: &str,
    content_type: &str,
    body: &str,
) -> (u16, String) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    for cert in load_certs(&pki.join("ca.crt")) {
        roots.add(cert).unwrap();
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            load_certs(&pki.join("admin.crt")),
            load_key(&pki.join("admin.key")),
        )
        .unwrap();
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let server_name = ServerName::try_from("127.0.0.1").unwrap();
    let mut tls = connector.connect(server_name, tcp).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {content_type}\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tls.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8(response).unwrap();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[tokio::test]
async fn pod_security_http_warn_headers_and_ephemeralcontainers_enforcement() {
    let temp = TempDir::new().unwrap();
    let (service, pki) = setup_service(&temp, true);
    let registration = ApiserverAdapter::registration(
        "apiserver",
        service.clone(),
        Vec::new(),
        Duration::from_secs(10),
    );
    let supervisor = ryd_supervisor::Supervisor::new(vec![registration]).unwrap();
    let (stop_handle, stop_receiver) = ryd_supervisor::stop_channel();
    let supervisor = tokio::spawn(async move { supervisor.run(stop_receiver).await });

    let addr = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(addr) = service.bound_addr() {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("listener bound");

    let ns_body = json!({
        "apiVersion": "v1",
        "kind": "Namespace",
        "metadata": {
            "name": "warn-ns",
            "labels": {
                "pod-security.kubernetes.io/enforce": "baseline",
                "pod-security.kubernetes.io/warn": "restricted",
                "pod-security.kubernetes.io/audit": "restricted"
            }
        }
    })
    .to_string();
    let (status, resp) = https_request(
        addr,
        &pki,
        "POST",
        "/api/v1/namespaces",
        "application/json",
        &ns_body,
    )
    .await;
    assert_eq!(status, 201, "{resp}");

    // Baseline-compliant pod succeeds with Warning header for restricted violation.
    let (status, resp) = https_request(
        addr,
        &pki,
        "POST",
        "/api/v1/namespaces/warn-ns/pods",
        "application/json",
        &baseline_plain_pod("warn-pod").to_string(),
    )
    .await;
    assert_eq!(status, 201, "{resp}");
    let lower = resp.to_ascii_lowercase();
    assert!(
        lower.contains("warning: 299 - \"would violate podsecurity \\\"restricted:latest\\\""),
        "expected PodSecurity Warning header, got:\n{resp}"
    );

    // Ephemeral container violating baseline (privileged: true) is rejected with 403.
    let ephem_patch = json!({
        "spec": {
            "ephemeralContainers": [{
                "name": "debug",
                "image": "busybox",
                "securityContext": { "privileged": true }
            }]
        }
    })
    .to_string();
    let (status, resp) = https_request(
        addr,
        &pki,
        "PATCH",
        "/api/v1/namespaces/warn-ns/pods/warn-pod/ephemeralcontainers",
        "application/strategic-merge-patch+json",
        &ephem_patch,
    )
    .await;
    assert_eq!(status, 403, "{resp}");

    stop_handle.stop();
    let _ = supervisor.await;
}
