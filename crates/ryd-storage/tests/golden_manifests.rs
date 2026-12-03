use ryd_storage::{
    DEFAULT_ALLOW_VOLUME_EXPANSION, DEFAULT_APP_LABEL_KEY, DEFAULT_APP_LABEL_VALUE,
    DEFAULT_BASE_STORAGE_PATH, DEFAULT_RECLAIM_POLICY, DEFAULT_STORAGE_DIR_NAME,
    DEFAULT_VOLUME_BINDING_MODE, IS_DEFAULT_CLASS_ANNOTATION, LOCAL_PATH_PROVISIONER_NAME,
    LOCAL_PATH_STORAGE_CLASS_NAME, LocalPathConfig, PV_PROTECTION_FINALIZER,
    PVC_PROTECTION_FINALIZER, STORAGE_PROVISIONED_BY_ANNOTATION, VOLUME_SELECTED_NODE_ANNOTATION,
    generate_csi_driver, generate_csi_node, generate_csi_storage_capacity, generate_storage_class,
    generate_volume_attachment, generate_volume_attributes_class, provisioner_labels,
};

#[test]
fn test_default_constants_and_contract() {
    assert_eq!(LOCAL_PATH_STORAGE_CLASS_NAME, "local-path");
    assert_eq!(LOCAL_PATH_PROVISIONER_NAME, "rancher.io/local-path");
    assert_eq!(DEFAULT_STORAGE_DIR_NAME, "local-path-storage");
    assert_eq!(DEFAULT_BASE_STORAGE_PATH, "/var/lib/ryd/local-path-storage");
    assert_eq!(DEFAULT_RECLAIM_POLICY, "Retain");
    assert_eq!(DEFAULT_VOLUME_BINDING_MODE, "WaitForFirstConsumer");
    assert_eq!(DEFAULT_APP_LABEL_KEY, "app");
    assert_eq!(DEFAULT_APP_LABEL_VALUE, "local-path-provisioner");
}

#[test]
fn test_labels_are_stable() {
    let labels = provisioner_labels();
    assert_eq!(labels.len(), 1);
    assert_eq!(
        labels.get("app"),
        Some(&"local-path-provisioner".to_string())
    );
}

#[test]
fn test_storage_class_default_and_non_default() {
    // Default StorageClass has annotation
    let default_config = LocalPathConfig::new().with_default_class(true);
    let sc_default = generate_storage_class(&default_config);
    let annotations = sc_default.metadata.annotations.unwrap();
    assert_eq!(
        annotations.get("storageclass.kubernetes.io/is-default-class"),
        Some(&"true".to_string())
    );
    assert_eq!(sc_default.provisioner, "rancher.io/local-path");
    assert_eq!(
        sc_default.volume_binding_mode.as_deref(),
        Some("WaitForFirstConsumer")
    );
    assert_eq!(sc_default.reclaim_policy.as_deref(), Some("Retain"));

    // Non-default StorageClass has no annotations
    let non_default_config = LocalPathConfig::new().with_default_class(false);
    let sc_non_default = generate_storage_class(&non_default_config);
    assert!(sc_non_default.metadata.annotations.is_none());
}

#[test]
fn test_storage_class_custom_reclaim_and_binding() {
    let custom_config = LocalPathConfig::new()
        .with_reclaim_policy("Delete")
        .with_volume_binding_mode("Immediate");
    let sc = generate_storage_class(&custom_config);
    assert_eq!(sc.reclaim_policy.as_deref(), Some("Delete"));
    assert_eq!(sc.volume_binding_mode.as_deref(), Some("Immediate"));
}

#[test]
fn test_from_ryd_config_default_and_custom() {
    let mut root_config = ryd_config::Config {
        path: "/var/lib/my-cluster".to_string(),
        ..Default::default()
    };
    root_config.storage.local_path.enabled = true;
    root_config.storage.local_path.shared_path = String::new();

    let storage_cfg = LocalPathConfig::from_ryd_config(&root_config);
    assert!(storage_cfg.enabled);
    assert_eq!(
        storage_cfg.storage_path,
        "/var/lib/my-cluster/local-path-storage"
    );
    assert_eq!(storage_cfg.shared_path, None);

    // Custom shared path
    root_config.storage.local_path.shared_path = "/shared/nfs".to_string();
    let shared_cfg = LocalPathConfig::from_ryd_config(&root_config);
    assert_eq!(shared_cfg.shared_path, Some("/shared/nfs".to_string()));

    // Disabled mode
    root_config.storage.local_path.enabled = false;
    let disabled_cfg = LocalPathConfig::from_ryd_config(&root_config);
    assert!(!disabled_cfg.enabled);
}

#[test]
fn test_invalid_reclaim_policy_rejected() {
    let err = LocalPathConfig::new()
        .with_reclaim_policy("Recycle")
        .validate()
        .unwrap_err();
    assert!(
        matches!(err, ryd_storage::StorageError::InvalidConfiguration(ref msg) if msg.contains("unsupported reclaim policy"))
    );
}

#[test]
fn test_invalid_volume_binding_mode_rejected() {
    let err = LocalPathConfig::new()
        .with_volume_binding_mode("CustomMode")
        .validate()
        .unwrap_err();
    assert!(
        matches!(err, ryd_storage::StorageError::InvalidConfiguration(ref msg) if msg.contains("unsupported volume binding mode"))
    );
}

#[test]
fn test_constants_and_annotations() {
    const { assert!(DEFAULT_ALLOW_VOLUME_EXPANSION) };
    assert_eq!(PVC_PROTECTION_FINALIZER, "kubernetes.io/pvc-protection");
    assert_eq!(PV_PROTECTION_FINALIZER, "kubernetes.io/pv-protection");
    assert_eq!(
        STORAGE_PROVISIONED_BY_ANNOTATION,
        "pv.kubernetes.io/provisioned-by"
    );
    assert_eq!(
        VOLUME_SELECTED_NODE_ANNOTATION,
        "volume.kubernetes.io/selected-node"
    );
    assert_eq!(
        IS_DEFAULT_CLASS_ANNOTATION,
        "storageclass.kubernetes.io/is-default-class"
    );
}

#[test]
fn test_csi_manifest_generators() {
    let driver = generate_csi_driver("rancher.io/local-path", true, false, true);
    assert_eq!(driver["apiVersion"], "storage.k8s.io/v1");
    assert_eq!(driver["kind"], "CSIDriver");
    assert_eq!(driver["metadata"]["name"], "rancher.io/local-path");
    assert_eq!(driver["spec"]["attachRequired"], true);
    assert_eq!(driver["spec"]["podInfoOnMount"], false);
    assert_eq!(driver["spec"]["storageCapacity"], true);

    let topo_keys = vec!["kubernetes.io/hostname"];
    let node = generate_csi_node(
        "worker-1",
        "rancher.io/local-path",
        "node-uuid-1",
        &topo_keys,
    );
    assert_eq!(node["apiVersion"], "storage.k8s.io/v1");
    assert_eq!(node["kind"], "CSINode");
    assert_eq!(node["metadata"]["name"], "worker-1");
    let drivers = node["spec"]["drivers"].as_array().unwrap();
    assert_eq!(drivers[0]["name"], "rancher.io/local-path");
    assert_eq!(drivers[0]["nodeID"], "node-uuid-1");
    assert_eq!(drivers[0]["topologyKeys"][0], "kubernetes.io/hostname");

    let mut topo = std::collections::BTreeMap::new();
    topo.insert("kubernetes.io/hostname".to_string(), "worker-1".to_string());
    let cap = generate_csi_storage_capacity(
        "cap-1",
        "default",
        "local-path",
        10_737_418_240,
        Some(&topo),
    );
    assert_eq!(cap["apiVersion"], "storage.k8s.io/v1");
    assert_eq!(cap["kind"], "CSIStorageCapacity");
    assert_eq!(cap["storageClassName"], "local-path");
    assert_eq!(cap["capacity"], "10737418240");
    assert_eq!(
        cap["nodeTopology"]["matchLabels"]["kubernetes.io/hostname"],
        "worker-1"
    );

    let va = generate_volume_attachment("va-test", "rancher.io/local-path", "worker-1", "pvc-123");
    assert_eq!(va["apiVersion"], "storage.k8s.io/v1");
    assert_eq!(va["kind"], "VolumeAttachment");
    assert_eq!(va["spec"]["attacher"], "rancher.io/local-path");
    assert_eq!(va["spec"]["nodeName"], "worker-1");
    assert_eq!(va["spec"]["source"]["persistentVolumeName"], "pvc-123");

    let mut params = std::collections::BTreeMap::new();
    params.insert("iops".to_string(), "3000".to_string());
    let vac = generate_volume_attributes_class("silver-vac", "rancher.io/local-path", &params);
    assert_eq!(vac["apiVersion"], "storage.k8s.io/v1");
    assert_eq!(vac["kind"], "VolumeAttributesClass");
    assert_eq!(vac["metadata"]["name"], "silver-vac");
    assert_eq!(vac["driverName"], "rancher.io/local-path");
    assert_eq!(vac["parameters"]["iops"], "3000");
}

#[test]
fn test_allow_volume_expansion_and_csi_enabled_config() {
    let config = LocalPathConfig::new()
        .with_allow_volume_expansion(true)
        .with_csi_enabled(true);
    assert!(config.allow_volume_expansion);
    assert!(config.csi_enabled);

    let sc = generate_storage_class(&config);
    assert_eq!(sc.allow_volume_expansion, Some(true));
}
