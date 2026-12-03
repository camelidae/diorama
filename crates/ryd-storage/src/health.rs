use serde::{Deserialize, Serialize};

/// Health and readiness report for in-process local-path storage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPathHealthReport {
    /// True if storage can serve claims on this node (or storage is disabled).
    pub is_healthy: bool,

    /// Whether the `local-path` `StorageClass` exists in the cluster.
    pub storage_class_found: bool,

    /// Whether this node's storage root exists and accepts writes.
    pub storage_root_writable: bool,

    /// Descriptive summary of storage health.
    pub message: String,
}
