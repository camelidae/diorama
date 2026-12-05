use ryd_sdk::{ClusterMode, default_cluster_config, full_node_cluster_config, start_cluster};

#[test]
fn cluster_config_helpers_set_expected_modes() {
    let control_plane = default_cluster_config();
    assert_eq!(control_plane.mode, ClusterMode::ControlPlane);

    let full_node = full_node_cluster_config();
    assert_eq!(full_node.mode, ClusterMode::FullNode);
    assert_eq!(full_node.bind_address, "127.0.0.1");
    assert_eq!(full_node.port, 0);
}

#[test]
fn embedded_cluster_starts_exposes_credentials_and_stops_idempotently() {
    let handle = start_cluster(default_cluster_config()).expect("start_cluster should succeed");

    let url = handle.api_server_url();
    assert!(
        url.starts_with("https://"),
        "expected https:// api_server_url, got: {url}"
    );

    let kubeconfig = handle.kubeconfig_yaml();
    assert!(
        kubeconfig.contains("clusters:"),
        "expected kubeconfig to contain 'clusters:', got:\n{kubeconfig}"
    );
    assert!(
        kubeconfig.contains(&url),
        "expected kubeconfig to contain api_server_url '{url}', got:\n{kubeconfig}"
    );

    let ca_pem = handle.ca_cert_pem();
    assert!(
        ca_pem.contains("BEGIN CERTIFICATE"),
        "expected CA cert PEM to contain 'BEGIN CERTIFICATE', got:\n{ca_pem}"
    );

    handle.stop().expect("first stop() should succeed");
    handle
        .stop()
        .expect("second stop() should be idempotent and succeed");
}
