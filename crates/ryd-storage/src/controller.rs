use std::collections::BTreeMap;

use ryd_apiserver::KubernetesApiClient;
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::config::{LocalPathConfig, VOLUME_SELECTED_NODE_ANNOTATION};
use crate::error::Result;
use crate::volume::{
    bound_volume_name, list_namespace_names, pod_claim_names, resolve_claim_class, selected_node,
};

/// Control-plane placement loop for local-path claims.
///
/// It only talks to the API and never touches a filesystem. For each unbound
/// local-path claim without a selected node it records the node in
/// `volume.kubernetes.io/selected-node`:
/// - `WaitForFirstConsumer`: the `spec.nodeName` of a Pod that mounts the claim;
/// - `Immediate`: the node running this controller.
///
/// The node agent on the selected node then provisions the volume.
#[derive(Debug, Clone)]
pub struct LocalPathPlacementController {
    config: LocalPathConfig,
    client: KubernetesApiClient,
    node_name: String,
}

impl LocalPathPlacementController {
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

    /// Records a selected node on every claim that can be placed now.
    ///
    /// Returns `(namespace, claim, node)` for each claim it assigned. Each write
    /// carries the listed `resourceVersion`; a conflicting write is skipped and
    /// retried on the next pass.
    pub async fn assign_pending_claims(&self) -> Result<Vec<(String, String, String)>> {
        let mut assigned = Vec::new();
        if !self.config.enabled {
            return Ok(assigned);
        }
        for namespace in list_namespace_names(&self.client).await? {
            let consumers = self.consumer_nodes(&namespace).await?;
            let pvcs = self.client.list_pvcs(&namespace).await?;
            for pvc in pvcs["items"].as_array().into_iter().flatten() {
                if bound_volume_name(pvc).is_some() || selected_node(pvc).is_some() {
                    continue;
                }
                let Some(name) = pvc["metadata"]["name"].as_str() else {
                    continue;
                };
                let Some(class) = resolve_claim_class(&self.client, &self.config, pvc).await?
                else {
                    continue;
                };
                let node = if class.binding_mode == "Immediate" {
                    self.node_name.clone()
                } else if let Some(node) = consumers.get(name) {
                    node.clone()
                } else {
                    continue;
                };
                let mut updated = pvc.clone();
                if !updated["metadata"]["annotations"].is_object() {
                    updated["metadata"]["annotations"] = json!({});
                }
                updated["metadata"]["annotations"][VOLUME_SELECTED_NODE_ANNOTATION] = json!(node);
                match self.client.update_pvc(&namespace, name, updated).await {
                    Ok(_) => {
                        info!(
                            namespace,
                            claim = name,
                            node,
                            "selected node for local-path claim"
                        );
                        assigned.push((namespace.clone(), name.to_string(), node));
                    },
                    Err(error) => {
                        debug!(%error, namespace, claim = name, "claim placement retry pending");
                    },
                }
            }
        }
        Ok(assigned)
    }

    /// Maps claim names to the node of the first scheduled, non-terminal Pod mounting them.
    async fn consumer_nodes(&self, namespace: &str) -> Result<BTreeMap<String, String>> {
        let pods = self.client.list_pods(namespace).await?;
        let mut nodes = BTreeMap::new();
        for pod in pods["items"].as_array().into_iter().flatten() {
            let phase = pod.pointer("/status/phase").and_then(Value::as_str);
            if matches!(phase, Some("Succeeded" | "Failed")) {
                continue;
            }
            let Some(node) = pod
                .pointer("/spec/nodeName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|node| !node.is_empty())
            else {
                continue;
            };
            for claim in pod_claim_names(pod) {
                nodes
                    .entry(claim.to_string())
                    .or_insert_with(|| node.to_string());
            }
        }
        Ok(nodes)
    }
}
