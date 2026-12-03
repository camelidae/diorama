use ryd_apiserver::client::KubernetesApiClient;
use serde_json::json;
use tracing::{debug, info};

use crate::config::{
    IS_DEFAULT_CLASS_ANNOTATION, LOCAL_PATH_PROVISIONER_NAME, LOCAL_PATH_STORAGE_CLASS_NAME,
    LocalPathConfig,
};
use crate::error::{Result, StorageError};
use crate::manifests::generate_csi_driver;

/// Summary of cluster objects created or updated during reconciliation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ReconciliationReport {
    pub storage_class_created: bool,
    pub storage_class_updated: bool,
    pub csi_driver_created: bool,
    pub csi_driver_updated: bool,
}

impl ReconciliationReport {
    /// Returns total number of resources created or updated.
    #[must_use]
    pub fn total_changes(&self) -> usize {
        usize::from(self.storage_class_created || self.storage_class_updated)
            + usize::from(self.csi_driver_created || self.csi_driver_updated)
    }
}

/// Idempotent reconciler for the cluster-scoped objects of the in-process provisioner.
///
/// Volumes are provisioned by node agents inside `ryd`, so the only objects
/// applied here are the `local-path` `StorageClass` and, when enabled, the
/// informational `CSIDriver`.
#[derive(Clone, Debug)]
pub struct LocalPathReconciler {
    config: LocalPathConfig,
}

impl LocalPathReconciler {
    #[must_use]
    pub fn new(config: &LocalPathConfig) -> Self {
        Self {
            config: config.clone(),
        }
    }

    /// Applies the `StorageClass` and optional `CSIDriver`.
    ///
    /// A disabled configuration returns an empty report and applies nothing.
    pub async fn reconcile(&self, client: &KubernetesApiClient) -> Result<ReconciliationReport> {
        let mut report = ReconciliationReport::default();
        if !self.config.enabled {
            debug!("local-path storage is disabled; skipping reconciliation");
            return Ok(report);
        }
        self.config.validate()?;
        self.reconcile_storage_class(client, &mut report).await?;
        self.reconcile_csi_driver(client, &mut report).await?;
        info!(
            "local-path storage reconciliation completed (total changes: {})",
            report.total_changes()
        );
        Ok(report)
    }

    async fn reconcile_storage_class(
        &self,
        client: &KubernetesApiClient,
        report: &mut ReconciliationReport,
    ) -> Result<()> {
        let mut metadata = json!({ "name": LOCAL_PATH_STORAGE_CLASS_NAME });
        if self.config.default_class {
            metadata["annotations"] = json!({ IS_DEFAULT_CLASS_ANNOTATION: "true" });
        }
        let sc_val = json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "StorageClass",
            "metadata": metadata,
            "provisioner": LOCAL_PATH_PROVISIONER_NAME,
            "volumeBindingMode": self.config.volume_binding_mode,
            "reclaimPolicy": self.config.reclaim_policy,
            "allowVolumeExpansion": self.config.allow_volume_expansion,
        });
        match client
            .get_storage_class(LOCAL_PATH_STORAGE_CLASS_NAME)
            .await
        {
            Ok(_) => {
                client
                    .update_storage_class(LOCAL_PATH_STORAGE_CLASS_NAME, sc_val)
                    .await?;
                report.storage_class_updated = true;
                debug!("updated StorageClass {LOCAL_PATH_STORAGE_CLASS_NAME}");
            },
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => {
                client.create_storage_class(sc_val).await?;
                report.storage_class_created = true;
                debug!("created StorageClass {LOCAL_PATH_STORAGE_CLASS_NAME}");
            },
            Err(err) => return Err(StorageError::Apiserver(err)),
        }
        Ok(())
    }

    async fn reconcile_csi_driver(
        &self,
        client: &KubernetesApiClient,
        report: &mut ReconciliationReport,
    ) -> Result<()> {
        if !self.config.csi_enabled {
            return Ok(());
        }
        let driver_doc = generate_csi_driver(LOCAL_PATH_PROVISIONER_NAME, false, true, true);
        match client
            .get_cluster_object("storage.k8s.io", "csidrivers", LOCAL_PATH_PROVISIONER_NAME)
            .await
        {
            Ok(_) => {
                client
                    .replace_cluster_object(
                        "storage.k8s.io",
                        "CSIDriver",
                        "csidrivers",
                        LOCAL_PATH_PROVISIONER_NAME,
                        driver_doc,
                    )
                    .await?;
                report.csi_driver_updated = true;
            },
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => {
                client
                    .create_cluster_object("storage.k8s.io", "CSIDriver", "csidrivers", driver_doc)
                    .await?;
                report.csi_driver_created = true;
            },
            Err(err) => return Err(StorageError::Apiserver(err)),
        }
        Ok(())
    }
}
