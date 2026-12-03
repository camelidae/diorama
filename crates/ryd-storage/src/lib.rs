#![forbid(unsafe_code)]

//! In-process `local-path` persistent storage for ryd.
//!
//! Every node runs a node agent that creates volume directories under its own
//! storage root and the matching `PersistentVolumes`, and reclaims its own
//! released volumes. The control-plane node additionally applies the default
//! `local-path` `StorageClass` and records claim placement. No provisioner
//! Deployment or helper image is involved.

pub mod config;
pub mod controller;
pub mod error;
pub mod health;
pub mod manifests;
pub mod reconciler;
pub mod service;
pub mod supervisor;
pub mod volume;

pub use config::{
    DEFAULT_ALLOW_VOLUME_EXPANSION, DEFAULT_APP_LABEL_KEY, DEFAULT_APP_LABEL_VALUE,
    DEFAULT_BASE_STORAGE_PATH, DEFAULT_READINESS_TIMEOUT, DEFAULT_RECLAIM_POLICY,
    DEFAULT_STORAGE_DIR_NAME, DEFAULT_VOLUME_BINDING_MODE, IS_DEFAULT_CLASS_ANNOTATION,
    LOCAL_PATH_PROVISIONER_NAME, LOCAL_PATH_STORAGE_CLASS_NAME, LocalPathConfig,
    NODE_HOSTNAME_LABEL, PV_PROTECTION_FINALIZER, PVC_PROTECTION_FINALIZER,
    STORAGE_PROVISIONED_BY_ANNOTATION, VOLUME_SELECTED_NODE_ANNOTATION,
};
pub use controller::LocalPathPlacementController;
pub use error::{Result, StorageError};
pub use health::LocalPathHealthReport;
pub use manifests::{
    generate_csi_driver, generate_csi_node, generate_csi_storage_capacity, generate_storage_class,
    generate_volume_attachment, generate_volume_attributes_class, provisioner_labels,
};
pub use reconciler::{LocalPathReconciler, ReconciliationReport};
pub use service::{LocalPathRole, LocalPathService};
pub use supervisor::{
    COMPONENT_LOCAL_PATH, DEFAULT_STARTUP_TIMEOUT, LocalPathAdapter, SYNC_INTERVAL,
};
pub use volume::{
    ClaimClass, LocalPathVolumeManager, VolumeReclaimAction, bound_volume_name,
    resolve_claim_class, safe_resolve_volume_path, safe_teardown_volume_dir, selected_node,
    volume_owner,
};
