use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use ryd_apiserver::KubernetesApiClient;
use ryd_apiserver::time::now_rfc3339;

use crate::config::{
    IS_DEFAULT_CLASS_ANNOTATION, LOCAL_PATH_PROVISIONER_NAME, LOCAL_PATH_STORAGE_CLASS_NAME,
    LocalPathConfig, NODE_HOSTNAME_LABEL, PV_PROTECTION_FINALIZER, PVC_PROTECTION_FINALIZER,
    STORAGE_PROVISIONED_BY_ANNOTATION, VOLUME_SELECTED_NODE_ANNOTATION,
};
use crate::error::{Result, StorageError};
use crate::manifests::{
    generate_csi_driver, generate_csi_node, generate_csi_storage_capacity,
    generate_volume_attachment, generate_volume_attributes_class, provisioner_labels,
};

struct ClaimRef<'a> {
    namespace: &'a str,
    name: &'a str,
    uid: &'a str,
}

/// Names of the `PersistentVolumeClaims` a Pod mounts.
pub fn pod_claim_names(pod: &Value) -> impl Iterator<Item = &str> {
    pod.pointer("/spec/volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|vol| {
            vol.pointer("/persistentVolumeClaim/claimName")
                .and_then(Value::as_str)
        })
}

/// Names of every namespace, always including `default`.
pub async fn list_namespace_names(client: &KubernetesApiClient) -> Result<Vec<String>> {
    let list = client.list_namespaces().await?;
    let mut names: Vec<String> = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ns| ns.pointer("/metadata/name").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect();
    if !names.iter().any(|name| name == "default") {
        names.push("default".to_string());
    }
    Ok(names)
}

/// Action taken during persistent volume claim deletion and reclaim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum VolumeReclaimAction {
    /// Volume data and `PersistentVolume` object are retained on the host.
    Retained { pv_name: String, path: String },
    /// Volume directory on host and `PersistentVolume` object were deleted.
    Deleted { pv_name: String, path: String },
}

/// Safely resolve a subpath under an allowed base storage root.
///
/// Ensures the path:
/// 1. Contains no null bytes or path traversal sequences (`..`).
/// 2. Is not absolute.
/// 3. Resolves strictly inside `base_dir` and is not equal to `base_dir` itself.
pub fn safe_resolve_volume_path(base_dir: &Path, relative_subpath: &str) -> Result<PathBuf> {
    if relative_subpath.is_empty() {
        return Err(StorageError::PathSecurityViolation(
            "subpath cannot be empty".to_string(),
        ));
    }

    if relative_subpath.contains('\0') {
        return Err(StorageError::PathSecurityViolation(
            "subpath contains null bytes".to_string(),
        ));
    }

    let sub_path = Path::new(relative_subpath);
    if sub_path.is_absolute() {
        return Err(StorageError::PathSecurityViolation(format!(
            "subpath cannot be absolute: {relative_subpath}"
        )));
    }

    for component in sub_path.components() {
        match component {
            std::path::Component::ParentDir => {
                return Err(StorageError::PathSecurityViolation(format!(
                    "path traversal detected in subpath: {relative_subpath}"
                )));
            },
            std::path::Component::Normal(_) | std::path::Component::CurDir => {},
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(StorageError::PathSecurityViolation(format!(
                    "invalid path component in subpath: {relative_subpath}"
                )));
            },
        }
    }

    let candidate = base_dir.join(sub_path);

    if candidate == base_dir {
        return Err(StorageError::PathSecurityViolation(
            "subpath resolves to the storage root itself".to_string(),
        ));
    }

    if !candidate.starts_with(base_dir) {
        return Err(StorageError::PathSecurityViolation(format!(
            "candidate path {} escapes storage root {}",
            candidate.display(),
            base_dir.display()
        )));
    }

    Ok(candidate)
}

/// Safely teardown a volume directory on host without endangering unrelated host data.
///
/// Refuses to remove the base directory, paths outside the base directory,
/// or paths with directory traversal components.
pub fn safe_teardown_volume_dir(base_dir: &Path, vol_dir: &Path) -> Result<()> {
    if vol_dir == base_dir {
        return Err(StorageError::PathSecurityViolation(format!(
            "refusing to teardown base storage root {}",
            base_dir.display()
        )));
    }

    for component in vol_dir.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err(StorageError::PathSecurityViolation(format!(
                "path traversal in volume directory: {}",
                vol_dir.display()
            )));
        }
    }

    if !vol_dir.starts_with(base_dir) {
        return Err(StorageError::PathSecurityViolation(format!(
            "volume directory {} escapes storage root {}",
            vol_dir.display(),
            base_dir.display()
        )));
    }

    // Validate that no component between base_dir and vol_dir is a symlink
    let mut current = base_dir.to_path_buf();
    if let Ok(rel) = vol_dir.strip_prefix(base_dir) {
        for component in rel.components() {
            current.push(component);
            if std::fs::symlink_metadata(&current).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(StorageError::PathSecurityViolation(format!(
                    "symlink component detected in volume path: {}",
                    current.display()
                )));
            }
        }
    }

    if vol_dir.exists() {
        let meta = std::fs::symlink_metadata(vol_dir).map_err(|e| {
            StorageError::ReclaimFailed(format!(
                "failed to inspect volume directory metadata {}: {e}",
                vol_dir.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(StorageError::PathSecurityViolation(format!(
                "refusing to remove symlinked volume path {}",
                vol_dir.display()
            )));
        }
        if !meta.is_dir() {
            return Err(StorageError::PathSecurityViolation(format!(
                "volume path {} is not a directory",
                vol_dir.display()
            )));
        }
        std::fs::remove_dir_all(vol_dir).map_err(|e| {
            StorageError::ReclaimFailed(format!(
                "failed to remove volume directory {}: {e}",
                vol_dir.display()
            ))
        })?;
        info!(
            "successfully removed volume directory {} during reclaim",
            vol_dir.display()
        );
    } else {
        warn!(
            "volume directory {} did not exist during reclaim teardown",
            vol_dir.display()
        );
    }

    Ok(())
}

/// `StorageClass` settings that apply to a claim served by this provisioner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimClass {
    /// Name of the `StorageClass` the claim resolves to.
    pub name: String,
    /// `PersistentVolume` reclaim policy (`Retain` or `Delete`).
    pub reclaim_policy: String,
    /// `WaitForFirstConsumer` or `Immediate`.
    pub binding_mode: String,
}

/// Resolves the local-path `StorageClass` that serves `pvc`.
///
/// Returns `None` when the claim disables dynamic provisioning (`""`), names a
/// class of another provisioner, or names a class that does not exist. A claim
/// without `storageClassName` uses the default class when it is a local-path class.
pub async fn resolve_claim_class(
    client: &KubernetesApiClient,
    config: &LocalPathConfig,
    pvc: &Value,
) -> Result<Option<ClaimClass>> {
    let class_doc = match pvc
        .pointer("/spec/storageClassName")
        .and_then(Value::as_str)
    {
        Some("") => return Ok(None),
        Some(name) => match client.get_storage_class(name).await {
            Ok(doc) => doc,
            Err(ryd_apiserver::ApiserverError::NotFound { .. })
                if name == LOCAL_PATH_STORAGE_CLASS_NAME =>
            {
                return Ok(Some(ClaimClass {
                    name: name.to_string(),
                    reclaim_policy: config.reclaim_policy.clone(),
                    binding_mode: config.volume_binding_mode.clone(),
                }));
            },
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => return Ok(None),
            Err(err) => return Err(err.into()),
        },
        None => {
            let list = client.list_storage_classes().await?;
            let default = list["items"].as_array().into_iter().flatten().find(|sc| {
                sc.pointer("/metadata/annotations")
                    .and_then(|a| a.get(IS_DEFAULT_CLASS_ANNOTATION))
                    .and_then(Value::as_str)
                    == Some("true")
            });
            match default {
                Some(doc) => doc.clone(),
                None => return Ok(None),
            }
        },
    };
    if class_doc["provisioner"].as_str() != Some(LOCAL_PATH_PROVISIONER_NAME) {
        return Ok(None);
    }
    Ok(Some(ClaimClass {
        name: class_doc["metadata"]["name"]
            .as_str()
            .unwrap_or(LOCAL_PATH_STORAGE_CLASS_NAME)
            .to_string(),
        reclaim_policy: class_doc["reclaimPolicy"]
            .as_str()
            .unwrap_or(&config.reclaim_policy)
            .to_string(),
        binding_mode: class_doc["volumeBindingMode"]
            .as_str()
            .unwrap_or(&config.volume_binding_mode)
            .to_string(),
    }))
}

/// Node recorded in a claim's `volume.kubernetes.io/selected-node` annotation.
#[must_use]
pub fn selected_node(pvc: &Value) -> Option<&str> {
    pvc.pointer("/metadata/annotations")
        .and_then(|a| a.get(VOLUME_SELECTED_NODE_ANNOTATION))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|node| !node.is_empty())
}

/// Volume name a claim is bound to, if any.
#[must_use]
pub fn bound_volume_name(pvc: &Value) -> Option<&str> {
    pvc.pointer("/spec/volumeName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

/// Node that owns a local-path `PersistentVolume`.
///
/// The `kubernetes.io/hostname` node affinity is authoritative; the
/// selected-node annotation is only consulted when the affinity is absent.
#[must_use]
pub fn volume_owner(pv: &Value) -> Option<&str> {
    let terms = pv
        .pointer("/spec/nodeAffinity/required/nodeSelectorTerms")
        .and_then(Value::as_array);
    let from_affinity = terms.into_iter().flatten().find_map(|term| {
        term["matchExpressions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|expr| {
                expr["key"].as_str() == Some(NODE_HOSTNAME_LABEL)
                    && expr["operator"].as_str() == Some("In")
            })
            .and_then(|expr| expr["values"].get(0))
            .and_then(Value::as_str)
    });
    from_affinity.or_else(|| {
        pv.pointer("/metadata/annotations")
            .and_then(|a| a.get(VOLUME_SELECTED_NODE_ANNOTATION))
            .and_then(Value::as_str)
    })
}

fn is_local_path_volume(pv: &Value) -> bool {
    pv.pointer("/metadata/annotations")
        .and_then(|a| a.get(STORAGE_PROVISIONED_BY_ANNOTATION))
        .and_then(Value::as_str)
        == Some(LOCAL_PATH_PROVISIONER_NAME)
}

fn create_volume_dir(vol_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(vol_dir)?;
    let meta = std::fs::symlink_metadata(vol_dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(StorageError::PathSecurityViolation(format!(
            "volume path {} is not a plain directory",
            vol_dir.display()
        )));
    }
    // Matches the upstream setup script (`mkdir -m 0777`) so non-root
    // containers can write to a freshly provisioned volume.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(vol_dir, std::fs::Permissions::from_mode(0o777))?;
    }
    Ok(())
}

/// Node-scoped volume provisioner and reclaimer for local-path storage.
///
/// Every node runs one manager for its own node name and storage root. A
/// manager only creates directories and `PersistentVolumes` for claims whose
/// selected node is its own node, and only reclaims volumes whose node affinity
/// names its own node. Names are deterministic (`pvc-<uid>`) and API writes are
/// guarded by `resourceVersion`, so retries and restarts converge.
#[derive(Debug, Clone)]
pub struct LocalPathVolumeManager {
    config: LocalPathConfig,
    client: KubernetesApiClient,
    node_name: String,
}

impl LocalPathVolumeManager {
    /// Create a manager that acts for `node_name`.
    #[must_use]
    pub fn new(
        config: LocalPathConfig,
        client: KubernetesApiClient,
        node_name: impl Into<String>,
    ) -> Self {
        Self {
            config,
            client,
            node_name: node_name.into(),
        }
    }

    /// Effective base directory for volume provisioning (shared path or standard storage path).
    #[must_use]
    pub fn effective_base_path(&self) -> PathBuf {
        PathBuf::from(self.config.effective_base_path())
    }

    /// Access reference to current configuration.
    #[must_use]
    pub fn config(&self) -> &LocalPathConfig {
        &self.config
    }

    /// Access reference to API client.
    #[must_use]
    pub fn client(&self) -> &KubernetesApiClient {
        &self.client
    }

    /// Node this manager provisions and reclaims volumes for.
    #[must_use]
    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    fn ensure_enabled(&self) -> Result<()> {
        if self.config.enabled {
            Ok(())
        } else {
            Err(StorageError::Disabled)
        }
    }

    fn ensure_owner(&self, node: &str, what: &str) -> Result<()> {
        if node.trim() == self.node_name {
            Ok(())
        } else {
            Err(StorageError::NotVolumeOwner(format!(
                "{what} belongs to node '{}', not '{}'",
                node.trim(),
                self.node_name
            )))
        }
    }

    /// Provision a volume for a claim placed on this manager's node and bind the claim.
    ///
    /// `node_name` must be this manager's node, and so must the claim's
    /// selected-node annotation when it is already set.
    #[allow(clippy::similar_names)]
    pub async fn provision_volume_for_pvc(
        &self,
        pvc_namespace: &str,
        pvc_name: &str,
        node_name: &str,
    ) -> Result<Value> {
        self.ensure_enabled()?;
        self.ensure_owner(node_name, &format!("placement of PVC '{pvc_name}'"))?;
        let pvc = self.client.get_pvc(pvc_namespace, pvc_name).await?;
        if let Some(volume) = bound_volume_name(&pvc) {
            return Ok(self.client.get_pv(volume).await?);
        }
        if let Some(selected) = selected_node(&pvc) {
            self.ensure_owner(selected, &format!("PVC '{pvc_name}'"))?;
        }
        let Some(class) = resolve_claim_class(&self.client, &self.config, &pvc).await? else {
            return Err(StorageError::VolumeBindingFailed(format!(
                "PVC '{pvc_name}' has an empty storageClassName (dynamic provisioning disabled) \
                 or requests a StorageClass not served by {LOCAL_PATH_PROVISIONER_NAME}"
            )));
        };
        let pvc_uid = pvc["metadata"]["uid"].as_str().ok_or_else(|| {
            StorageError::VolumeBindingFailed(format!(
                "PVC '{pvc_name}' in namespace '{pvc_namespace}' is missing metadata.uid"
            ))
        })?;
        let pv_name = format!("pvc-{pvc_uid}");
        let dir_name = format!("{pvc_namespace}_{pvc_name}_{pv_name}");
        let vol_dir = safe_resolve_volume_path(&self.effective_base_path(), &dir_name)?;
        create_volume_dir(&vol_dir)?;

        let claim = ClaimRef {
            namespace: pvc_namespace,
            name: pvc_name,
            uid: pvc_uid,
        };
        let pv = match self.client.get_pv(&pv_name).await {
            Ok(existing) => existing,
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => {
                let doc = self.volume_document(&pvc, &pv_name, &vol_dir, &class, &claim);
                match self.client.create_pv(doc).await {
                    Ok(created) => created,
                    // A concurrent attempt may have created the deterministic PV first.
                    Err(err) => self.client.get_pv(&pv_name).await.map_err(|_| err)?,
                }
            },
            Err(err) => return Err(err.into()),
        };
        self.verify_volume_claim(&pv, &claim)?;
        self.bind_claim(pvc, &pv_name).await?;
        info!(
            "provisioned and bound volume {pv_name} on node {} at {}",
            self.node_name,
            vol_dir.display()
        );
        Ok(pv)
    }

    fn verify_volume_claim(&self, pv: &Value, claim: &ClaimRef<'_>) -> Result<()> {
        let pv_name = pv["metadata"]["name"].as_str().unwrap_or_default();
        let claim_ref = &pv["spec"]["claimRef"];
        let matches = claim_ref["namespace"].as_str() == Some(claim.namespace)
            && claim_ref["name"].as_str() == Some(claim.name)
            && claim_ref["uid"].as_str().is_none_or(|uid| uid == claim.uid);
        if !matches {
            return Err(StorageError::VolumeBindingFailed(format!(
                "PV '{pv_name}' already exists with mismatched claimRef ({:?}/{:?}/{:?})",
                claim_ref["namespace"].as_str(),
                claim_ref["name"].as_str(),
                claim_ref["uid"].as_str(),
            )));
        }
        let owner = volume_owner(pv).unwrap_or_default();
        self.ensure_owner(owner, &format!("PV '{pv_name}'"))
    }

    fn volume_document(
        &self,
        pvc: &Value,
        pv_name: &str,
        vol_dir: &Path,
        class: &ClaimClass,
        claim: &ClaimRef<'_>,
    ) -> Value {
        let capacity = pvc
            .pointer("/spec/resources/requests/storage")
            .cloned()
            .unwrap_or_else(|| json!("1Gi"));
        let access_modes = pvc
            .pointer("/spec/accessModes")
            .cloned()
            .unwrap_or_else(|| json!(["ReadWriteOnce"]));
        json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {
                "name": pv_name,
                "annotations": {
                    STORAGE_PROVISIONED_BY_ANNOTATION: LOCAL_PATH_PROVISIONER_NAME,
                    VOLUME_SELECTED_NODE_ANNOTATION: self.node_name,
                },
                "finalizers": [PV_PROTECTION_FINALIZER],
                "labels": provisioner_labels(),
            },
            "spec": {
                "capacity": { "storage": capacity },
                "accessModes": access_modes,
                "volumeMode": "Filesystem",
                "persistentVolumeReclaimPolicy": class.reclaim_policy,
                "storageClassName": class.name,
                "local": { "path": vol_dir.display().to_string() },
                "nodeAffinity": {
                    "required": {
                        "nodeSelectorTerms": [{
                            "matchExpressions": [{
                                "key": NODE_HOSTNAME_LABEL,
                                "operator": "In",
                                "values": [self.node_name],
                            }]
                        }]
                    }
                },
                "claimRef": {
                    "apiVersion": "v1",
                    "kind": "PersistentVolumeClaim",
                    "namespace": claim.namespace,
                    "name": claim.name,
                    "uid": claim.uid,
                }
            },
            "status": { "phase": "Bound" }
        })
    }

    /// Binds the claim to `pv_name`. The write carries the claim's
    /// `resourceVersion`, so a stale copy fails and is retried on the next pass.
    async fn bind_claim(&self, mut pvc: Value, pv_name: &str) -> Result<Value> {
        let namespace = pvc["metadata"]["namespace"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let name = pvc["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        pvc["spec"]["volumeName"] = json!(pv_name);
        if !pvc["metadata"]["annotations"].is_object() {
            pvc["metadata"]["annotations"] = json!({});
        }
        pvc["metadata"]["annotations"][VOLUME_SELECTED_NODE_ANNOTATION] = json!(self.node_name);
        if !pvc["metadata"]["finalizers"].is_array() {
            pvc["metadata"]["finalizers"] = json!([]);
        }
        if let Some(finalizers) = pvc["metadata"]["finalizers"].as_array_mut()
            && !finalizers
                .iter()
                .any(|f| f.as_str() == Some(PVC_PROTECTION_FINALIZER))
        {
            finalizers.push(json!(PVC_PROTECTION_FINALIZER));
        }
        if !pvc["status"].is_object() {
            pvc["status"] = json!({});
        }
        pvc["status"]["phase"] = json!("Bound");
        Ok(self.client.update_pvc(&namespace, &name, pvc).await?)
    }

    /// Provision volumes for every claim of a Pod scheduled to this manager's node.
    pub async fn bind_volumes_for_pod(
        &self,
        pod_namespace: &str,
        pod_name: &str,
    ) -> Result<Vec<Value>> {
        self.ensure_enabled()?;
        let pod = self.client.get_pod(pod_namespace, pod_name).await?;
        let node_name = pod
            .pointer("/spec/nodeName")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| {
                StorageError::VolumeBindingFailed(format!(
                    "pod '{pod_name}' has no node placement assigned (WaitForFirstConsumer waiting)"
                ))
            })?;
        if node_name.is_empty() {
            return Err(StorageError::VolumeBindingFailed(format!(
                "pod '{pod_name}' node placement is empty"
            )));
        }
        self.ensure_owner(node_name, &format!("pod '{pod_name}'"))?;
        let mut bound_pvs = Vec::new();
        for claim in pod_claim_names(&pod) {
            bound_pvs.push(
                self.provision_volume_for_pvc(pod_namespace, claim, node_name)
                    .await?,
            );
        }
        Ok(bound_pvs)
    }

    /// Provision every unbound local-path claim whose selected node is this node.
    ///
    /// Failures are logged per claim and retried on the next pass.
    pub async fn provision_selected_claims(&self) -> Result<Vec<String>> {
        self.ensure_enabled()?;
        let mut provisioned = Vec::new();
        for namespace in list_namespace_names(&self.client).await? {
            let pvcs = self.client.list_pvcs(&namespace).await?;
            for pvc in pvcs["items"].as_array().into_iter().flatten() {
                if bound_volume_name(pvc).is_some()
                    || selected_node(pvc) != Some(self.node_name.as_str())
                {
                    continue;
                }
                let Some(name) = pvc["metadata"]["name"].as_str() else {
                    continue;
                };
                match self
                    .provision_volume_for_pvc(&namespace, name, &self.node_name)
                    .await
                {
                    Ok(pv) => provisioned.push(
                        pv["metadata"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    ),
                    Err(error) => {
                        debug!(%error, namespace, claim = name, "local-path provisioning pending");
                    },
                }
            }
        }
        Ok(provisioned)
    }

    /// Release and reclaim this node's volumes whose claims are gone and unused.
    ///
    /// `Retain` volumes become `Released` with data intact. `Delete` volumes
    /// have their directory removed from this node's storage root, then lose the
    /// protection finalizer and are deleted. Volumes owned by other nodes are
    /// never touched.
    pub async fn reclaim_released_volumes(&self) -> Result<Vec<VolumeReclaimAction>> {
        if !self.config.enabled {
            return Ok(Vec::new());
        }
        let volumes = self.client.list_pvs().await?;
        let mut actions = Vec::new();
        for pv in volumes["items"].as_array().into_iter().flatten() {
            if !is_local_path_volume(pv) || volume_owner(pv) != Some(self.node_name.as_str()) {
                continue;
            }
            match self.reclaim_volume(pv.clone()).await {
                Ok(Some(action)) => actions.push(action),
                Ok(None) => {},
                Err(error) => {
                    warn!(%error, pv = pv["metadata"]["name"].as_str(), "local-path reclaim pending");
                },
            }
        }
        Ok(actions)
    }

    async fn reclaim_volume(&self, mut pv: Value) -> Result<Option<VolumeReclaimAction>> {
        let phase = pv.pointer("/status/phase").and_then(Value::as_str);
        if !matches!(phase, Some("Bound" | "Released")) {
            return Ok(None);
        }
        let was_released = phase == Some("Released");
        if !self.claim_released(&pv).await? {
            return Ok(None);
        }
        let pv_name = pv["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let path = pv
            .pointer("/spec/local/path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !was_released {
            pv["status"]["phase"] = json!("Released");
            pv = self.client.update_pv(&pv_name, pv).await?;
        }
        let policy = pv
            .pointer("/spec/persistentVolumeReclaimPolicy")
            .and_then(Value::as_str)
            .unwrap_or(&self.config.reclaim_policy);
        if policy != "Delete" {
            if was_released {
                return Ok(None);
            }
            info!("retained volume {pv_name} on host at {path} with phase Released");
            return Ok(Some(VolumeReclaimAction::Retained { pv_name, path }));
        }
        if !path.is_empty() {
            safe_teardown_volume_dir(&self.effective_base_path(), Path::new(&path))?;
        }
        if let Some(finalizers) = pv["metadata"]["finalizers"].as_array_mut()
            && finalizers
                .iter()
                .any(|f| f.as_str() == Some(PV_PROTECTION_FINALIZER))
        {
            finalizers.retain(|f| f.as_str() != Some(PV_PROTECTION_FINALIZER));
            self.client.update_pv(&pv_name, pv).await?;
        }
        match self.client.delete_pv(&pv_name).await {
            Ok(()) | Err(ryd_apiserver::ApiserverError::NotFound { .. }) => {},
            Err(err) => return Err(err.into()),
        }
        info!("deleted volume {pv_name} and its directory {path}");
        Ok(Some(VolumeReclaimAction::Deleted { pv_name, path }))
    }

    /// Whether the claim a volume was provisioned for is gone and no Pod still
    /// references its name. A claim recreated under the same name has a new
    /// UID and counts as gone.
    async fn claim_released(&self, pv: &Value) -> Result<bool> {
        let claim_ref = &pv["spec"]["claimRef"];
        let (Some(namespace), Some(name)) =
            (claim_ref["namespace"].as_str(), claim_ref["name"].as_str())
        else {
            return Ok(false);
        };
        match self.client.get_pvc(namespace, name).await {
            Ok(pvc) => {
                let same_claim = claim_ref["uid"]
                    .as_str()
                    .is_none_or(|uid| pvc["metadata"]["uid"].as_str() == Some(uid));
                if same_claim {
                    return Ok(false);
                }
            },
            Err(ryd_apiserver::ApiserverError::NotFound { .. }) => {},
            Err(err) => return Err(err.into()),
        }
        Ok(!self.is_pvc_in_use(namespace, name).await?)
    }

    /// Delete an unused claim and reclaim its volume on this node.
    ///
    /// - `Retain`: the PVC is deleted and the PV becomes `Released`; host data stays.
    /// - `Delete`: the volume directory and the PV are removed as well.
    pub async fn reclaim_pvc(
        &self,
        pvc_namespace: &str,
        pvc_name: &str,
    ) -> Result<VolumeReclaimAction> {
        self.ensure_enabled()?;
        let mut pvc = self.client.get_pvc(pvc_namespace, pvc_name).await?;
        if self.is_pvc_in_use(pvc_namespace, pvc_name).await? {
            return Err(StorageError::VolumeBindingFailed(format!(
                "PVC '{pvc_name}' in namespace '{pvc_namespace}' is currently in use by an active pod (pvc-protection prevents deletion)"
            )));
        }
        let vol_name = bound_volume_name(&pvc)
            .ok_or_else(|| {
                StorageError::VolumeNotFound(format!(
                    "PVC '{pvc_name}' does not have a bound volumeName"
                ))
            })?
            .to_string();
        let pv = self.client.get_pv(&vol_name).await?;
        self.ensure_owner(
            volume_owner(&pv).unwrap_or_default(),
            &format!("PV '{vol_name}'"),
        )?;

        if let Some(finalizers) = pvc["metadata"]["finalizers"].as_array_mut() {
            finalizers.retain(|f| f.as_str() != Some(PVC_PROTECTION_FINALIZER));
            pvc = self.client.update_pvc(pvc_namespace, pvc_name, pvc).await?;
        }
        drop(pvc);
        self.client.delete_pvc(pvc_namespace, pvc_name).await?;

        let pv = self.client.get_pv(&vol_name).await?;
        self.reclaim_volume(pv).await?.ok_or_else(|| {
            StorageError::ReclaimFailed(format!(
                "volume '{vol_name}' was not released after deleting its claim"
            ))
        })
    }
    /// Check whether a PVC is actively referenced by any non-completed Pod in the namespace.
    pub async fn is_pvc_in_use(&self, pvc_namespace: &str, pvc_name: &str) -> Result<bool> {
        let pod_list = self.client.list_pods(pvc_namespace).await?;
        let Some(pods) = pod_list.get("items").and_then(Value::as_array) else {
            return Ok(false);
        };

        for pod in pods {
            let phase = pod
                .pointer("/status/phase")
                .and_then(Value::as_str)
                .unwrap_or("Pending");
            if phase == "Succeeded" || phase == "Failed" {
                continue;
            }
            let Some(volumes) = pod.pointer("/spec/volumes").and_then(Value::as_array) else {
                continue;
            };
            let in_use = volumes.iter().any(|vol| {
                vol.pointer("/persistentVolumeClaim/claimName")
                    .and_then(Value::as_str)
                    == Some(pvc_name)
            });
            if in_use {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Verifies bi-directional binding consistency between a PVC and its bound PV.
    pub async fn verify_binding(&self, pvc_namespace: &str, pvc_name: &str) -> Result<bool> {
        let pvc = self.client.get_pvc(pvc_namespace, pvc_name).await?;
        let vol_name = pvc
            .pointer("/spec/volumeName")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                StorageError::VolumeNotFound(format!("PVC '{pvc_name}' has no volumeName"))
            })?;
        let pv = self.client.get_pv(vol_name).await?;

        let pvc_uid = pvc
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .unwrap_or("");
        let claim_ns = pv
            .pointer("/spec/claimRef/namespace")
            .and_then(Value::as_str)
            .unwrap_or("");
        let claim_name = pv
            .pointer("/spec/claimRef/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let claim_uid = pv
            .pointer("/spec/claimRef/uid")
            .and_then(Value::as_str)
            .unwrap_or("");

        let claim_phase = pvc.pointer("/status/phase").and_then(Value::as_str);
        let volume_phase = pv.pointer("/status/phase").and_then(Value::as_str);

        Ok(claim_ns == pvc_namespace
            && claim_name == pvc_name
            && (claim_uid.is_empty() || claim_uid == pvc_uid)
            && claim_phase == Some("Bound")
            && volume_phase == Some("Bound"))
    }

    /// Ensures the PVC protection finalizer (`kubernetes.io/pvc-protection`) is present.
    pub async fn ensure_pvc_protection(
        &self,
        pvc_namespace: &str,
        pvc_name: &str,
    ) -> Result<Value> {
        let mut pvc = self.client.get_pvc(pvc_namespace, pvc_name).await?;
        if let Some(obj) = pvc.as_object_mut() {
            let meta = obj
                .entry("metadata".to_string())
                .or_insert_with(|| json!({}));
            if let Some(meta_obj) = meta.as_object_mut() {
                let finalizers = meta_obj
                    .entry("finalizers".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(arr) = finalizers.as_array_mut()
                    && !arr
                        .iter()
                        .any(|v| v.as_str() == Some(PVC_PROTECTION_FINALIZER))
                {
                    arr.push(json!(PVC_PROTECTION_FINALIZER));
                    return self
                        .client
                        .update_pvc(pvc_namespace, pvc_name, pvc)
                        .await
                        .map_err(StorageError::Apiserver);
                }
            }
        }
        Ok(pvc)
    }

    /// Removes the PVC protection finalizer (`kubernetes.io/pvc-protection`).
    pub async fn remove_pvc_protection(
        &self,
        pvc_namespace: &str,
        pvc_name: &str,
    ) -> Result<Value> {
        let mut pvc = self.client.get_pvc(pvc_namespace, pvc_name).await?;
        if let Some(finalizers) = pvc
            .pointer_mut("/metadata/finalizers")
            .and_then(Value::as_array_mut)
        {
            finalizers.retain(|f| f.as_str() != Some(PVC_PROTECTION_FINALIZER));
            return self
                .client
                .update_pvc(pvc_namespace, pvc_name, pvc)
                .await
                .map_err(StorageError::Apiserver);
        }
        Ok(pvc)
    }

    /// Ensures the PV protection finalizer (`kubernetes.io/pv-protection`) is present.
    pub async fn ensure_pv_protection(&self, pv_name: &str) -> Result<Value> {
        let mut pv = self.client.get_pv(pv_name).await?;
        if let Some(obj) = pv.as_object_mut() {
            let meta = obj
                .entry("metadata".to_string())
                .or_insert_with(|| json!({}));
            if let Some(meta_obj) = meta.as_object_mut() {
                let finalizers = meta_obj
                    .entry("finalizers".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(arr) = finalizers.as_array_mut()
                    && !arr
                        .iter()
                        .any(|v| v.as_str() == Some(PV_PROTECTION_FINALIZER))
                {
                    arr.push(json!(PV_PROTECTION_FINALIZER));
                    return self
                        .client
                        .update_pv(pv_name, pv)
                        .await
                        .map_err(StorageError::Apiserver);
                }
            }
        }
        Ok(pv)
    }

    /// Removes the PV protection finalizer (`kubernetes.io/pv-protection`).
    pub async fn remove_pv_protection(&self, pv_name: &str) -> Result<Value> {
        let mut pv = self.client.get_pv(pv_name).await?;
        if let Some(finalizers) = pv
            .pointer_mut("/metadata/finalizers")
            .and_then(Value::as_array_mut)
        {
            finalizers.retain(|f| f.as_str() != Some(PV_PROTECTION_FINALIZER));
            return self
                .client
                .update_pv(pv_name, pv)
                .await
                .map_err(StorageError::Apiserver);
        }
        Ok(pv)
    }

    /// Register or ensure a `CSIDriver` object exists in the cluster.
    pub async fn ensure_csi_driver(
        &self,
        driver_name: &str,
        attach_required: bool,
        pod_info_on_mount: bool,
        storage_capacity: bool,
    ) -> Result<Value> {
        if let Ok(existing) = self
            .client
            .get_cluster_object("storage.k8s.io", "csidrivers", driver_name)
            .await
        {
            Ok(existing)
        } else {
            let doc = generate_csi_driver(
                driver_name,
                attach_required,
                pod_info_on_mount,
                storage_capacity,
            );
            self.client
                .create_cluster_object("storage.k8s.io", "CSIDriver", "csidrivers", doc)
                .await
                .map_err(StorageError::Apiserver)
        }
    }

    /// Get a `CSIDriver` object.
    pub async fn get_csi_driver(&self, driver_name: &str) -> Result<Value> {
        self.client
            .get_cluster_object("storage.k8s.io", "csidrivers", driver_name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Delete a `CSIDriver` object.
    pub async fn delete_csi_driver(&self, driver_name: &str) -> Result<()> {
        self.client
            .delete_cluster_object("storage.k8s.io", "csidrivers", driver_name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Register or ensure a `CSINode` object exists in the cluster.
    pub async fn ensure_csi_node(
        &self,
        node_name: &str,
        driver_name: &str,
        node_id: &str,
        topology_keys: &[&str],
    ) -> Result<Value> {
        if let Ok(existing) = self
            .client
            .get_cluster_object("storage.k8s.io", "csinodes", node_name)
            .await
        {
            Ok(existing)
        } else {
            let doc = generate_csi_node(node_name, driver_name, node_id, topology_keys);
            self.client
                .create_cluster_object("storage.k8s.io", "CSINode", "csinodes", doc)
                .await
                .map_err(StorageError::Apiserver)
        }
    }

    /// Get a `CSINode` object.
    pub async fn get_csi_node(&self, node_name: &str) -> Result<Value> {
        self.client
            .get_cluster_object("storage.k8s.io", "csinodes", node_name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Delete a `CSINode` object.
    pub async fn delete_csi_node(&self, node_name: &str) -> Result<()> {
        self.client
            .delete_cluster_object("storage.k8s.io", "csinodes", node_name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Record or update storage capacity in `CSIStorageCapacity`.
    pub async fn record_storage_capacity(
        &self,
        namespace: &str,
        name: &str,
        storage_class: &str,
        capacity_bytes: i64,
        node_topology: Option<&BTreeMap<String, String>>,
    ) -> Result<Value> {
        let doc = generate_csi_storage_capacity(
            namespace,
            name,
            storage_class,
            capacity_bytes,
            node_topology,
        );
        match self
            .client
            .get_namespaced_object("storage.k8s.io", "csistoragecapacities", namespace, name)
            .await
        {
            Ok(_) => self
                .client
                .replace_namespaced_object(
                    "storage.k8s.io",
                    "CSIStorageCapacity",
                    "csistoragecapacities",
                    namespace,
                    name,
                    doc,
                )
                .await
                .map_err(StorageError::Apiserver),
            Err(_) => self
                .client
                .create_namespaced_object(
                    "storage.k8s.io",
                    "CSIStorageCapacity",
                    "csistoragecapacities",
                    namespace,
                    doc,
                )
                .await
                .map_err(StorageError::Apiserver),
        }
    }

    /// Get recorded storage capacity in bytes.
    pub async fn get_storage_capacity(&self, namespace: &str, name: &str) -> Result<Option<i64>> {
        let doc = self
            .client
            .get_namespaced_object("storage.k8s.io", "csistoragecapacities", namespace, name)
            .await
            .map_err(StorageError::Apiserver)?;
        let capacity_str = doc.get("capacity").and_then(Value::as_str);
        if let Some(cap) = capacity_str {
            let bytes = cap.parse::<i64>().unwrap_or(0);
            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    /// Delete a `CSIStorageCapacity` object.
    pub async fn delete_storage_capacity(&self, namespace: &str, name: &str) -> Result<()> {
        self.client
            .delete_namespaced_object("storage.k8s.io", "csistoragecapacities", namespace, name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Create a `VolumeAttachment` resource.
    pub async fn create_volume_attachment(
        &self,
        name: &str,
        attacher: &str,
        node_name: &str,
        pv_name: &str,
    ) -> Result<Value> {
        let doc = generate_volume_attachment(name, attacher, node_name, pv_name);
        self.client
            .create_cluster_object(
                "storage.k8s.io",
                "VolumeAttachment",
                "volumeattachments",
                doc,
            )
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Get a `VolumeAttachment` resource.
    pub async fn get_volume_attachment(&self, name: &str) -> Result<Value> {
        self.client
            .get_cluster_object("storage.k8s.io", "volumeattachments", name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Update attachment status of a `VolumeAttachment` (`attached: true | false`).
    pub async fn set_volume_attachment_status(&self, name: &str, attached: bool) -> Result<Value> {
        let mut doc = self
            .client
            .get_cluster_object("storage.k8s.io", "volumeattachments", name)
            .await
            .map_err(StorageError::Apiserver)?;
        if let Some(status) = doc.get_mut("status").and_then(Value::as_object_mut) {
            status.insert("attached".to_string(), json!(attached));
        } else if let Some(obj) = doc.as_object_mut() {
            obj.insert("status".to_string(), json!({ "attached": attached }));
        }
        self.client
            .replace_cluster_object(
                "storage.k8s.io",
                "VolumeAttachment",
                "volumeattachments",
                name,
                doc,
            )
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Delete a `VolumeAttachment` resource.
    pub async fn delete_volume_attachment(&self, name: &str) -> Result<()> {
        self.client
            .delete_cluster_object("storage.k8s.io", "volumeattachments", name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Create a `VolumeAttributesClass` resource (Issue #503).
    pub async fn create_volume_attributes_class(
        &self,
        name: &str,
        driver_name: &str,
        parameters: &std::collections::BTreeMap<String, String>,
    ) -> Result<Value> {
        let doc = generate_volume_attributes_class(name, driver_name, parameters);
        self.client
            .create_cluster_object(
                "storage.k8s.io",
                "VolumeAttributesClass",
                "volumeattributesclasses",
                doc,
            )
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Get a `VolumeAttributesClass` resource (Issue #503).
    pub async fn get_volume_attributes_class(&self, name: &str) -> Result<Value> {
        self.client
            .get_cluster_object("storage.k8s.io", "volumeattributesclasses", name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Delete a `VolumeAttributesClass` resource (Issue #503).
    pub async fn delete_volume_attributes_class(&self, name: &str) -> Result<()> {
        self.client
            .delete_cluster_object("storage.k8s.io", "volumeattributesclasses", name)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Update PVC status condition (Issue #456).
    pub async fn update_pvc_condition(
        &self,
        namespace: &str,
        name: &str,
        condition_type: &str,
        status: &str,
        reason: &str,
        message: &str,
    ) -> Result<Value> {
        let mut pvc = self
            .client
            .get_pvc(namespace, name)
            .await
            .map_err(StorageError::Apiserver)?;
        let condition = json!({
            "type": condition_type,
            "status": status,
            "reason": reason,
            "message": message,
            "lastTransitionTime": now_rfc3339()
        });
        if let Some(obj) = pvc.as_object_mut() {
            let status_obj = obj.entry("status".to_string()).or_insert_with(|| json!({}));
            if let Some(s) = status_obj.as_object_mut() {
                let conditions = s
                    .entry("conditions".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(arr) = conditions.as_array_mut() {
                    arr.retain(|c| c.get("type").and_then(Value::as_str) != Some(condition_type));
                    arr.push(condition);
                }
            }
        }
        self.client
            .update_pvc(namespace, name, pvc)
            .await
            .map_err(StorageError::Apiserver)
    }

    /// Update PV status phase and optional reason/message (Issue #456).
    pub async fn update_pv_status_details(
        &self,
        name: &str,
        phase: &str,
        reason: Option<&str>,
        message: Option<&str>,
    ) -> Result<Value> {
        let mut pv = self
            .client
            .get_pv(name)
            .await
            .map_err(StorageError::Apiserver)?;
        if let Some(obj) = pv.as_object_mut() {
            let status_obj = obj.entry("status".to_string()).or_insert_with(|| json!({}));
            if let Some(status) = status_obj.as_object_mut() {
                status.insert("phase".to_string(), json!(phase));
                if let Some(r) = reason {
                    status.insert("reason".to_string(), json!(r));
                }
                if let Some(m) = message {
                    status.insert("message".to_string(), json!(m));
                }
            }
        }
        self.client
            .update_pv(name, pv)
            .await
            .map_err(StorageError::Apiserver)
    }
}
