//! Multi-node behaviour of the in-process provisioner: one API server, a
//! separate storage root per simulated node.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

use ryd_apiserver::{ApiserverConfig, ApiserverService, KubernetesApiClient, KubernetesStorage};
use ryd_datastore::{DatastoreConfig, DatastoreEngine};
use ryd_pki::cluster::{ClusterPki, ClusterPkiConfig};
use ryd_storage::{
    LocalPathConfig, LocalPathService, StorageError, VOLUME_SELECTED_NODE_ANNOTATION, volume_owner,
};
use serde_json::{Value, json};

const NODE_A: &str = "node-a";
const NODE_B: &str = "node-b";

struct Cluster {
    _temp: TempDir,
    _apiserver: ApiserverService,
    client: KubernetesApiClient,
    root_a: PathBuf,
    root_b: PathBuf,
    controller: LocalPathService,
    agent_b: LocalPathService,
}

impl Cluster {
    async fn start() -> Self {
        let temp = TempDir::new().unwrap();
        let node_ip: IpAddr = "192.0.2.1".parse().unwrap();
        let pki_dir = temp.path().join("pki");
        std::fs::create_dir_all(&pki_dir).unwrap();
        let pki = ClusterPki::new(ClusterPkiConfig::new(
            pki_dir.clone(),
            NODE_A.to_string(),
            node_ip,
        ));
        pki.reconcile().unwrap();
        let (engine, _) =
            DatastoreEngine::open(DatastoreConfig::new(temp.path().join("datastore"))).unwrap();
        let storage = KubernetesStorage::new(engine.client(), "/registry");
        let apiserver =
            ApiserverService::new(ApiserverConfig::default_for_pki(&pki_dir, node_ip), storage);
        apiserver.check_prerequisites().await.unwrap();
        let client = apiserver.admin_client();

        let root_a = temp.path().join("node-a/local-path-storage");
        let root_b = temp.path().join("node-b/local-path-storage");
        let controller =
            LocalPathService::controller(config_for(&root_a), Arc::new(client.clone()), NODE_A);
        let agent_b = Self::agent(&client, &root_b);
        controller.start().await.unwrap();
        agent_b.start().await.unwrap();
        client
            .create_storage_class(json!({
                "apiVersion": "storage.k8s.io/v1",
                "kind": "StorageClass",
                "metadata": { "name": "local-path-delete" },
                "provisioner": "rancher.io/local-path",
                "reclaimPolicy": "Delete",
                "volumeBindingMode": "WaitForFirstConsumer",
            }))
            .await
            .unwrap();
        client.create_namespace("apps").await.unwrap();
        Self {
            _temp: temp,
            _apiserver: apiserver,
            client,
            root_a,
            root_b,
            controller,
            agent_b,
        }
    }

    /// A fresh node-b service, as after a `ryd` restart on that node.
    fn agent(client: &KubernetesApiClient, root: &Path) -> LocalPathService {
        LocalPathService::node_agent(config_for(root), Arc::new(client.clone()), NODE_B)
    }

    async fn sync_all(&self) {
        self.controller.sync_once().await;
        self.agent_b.sync_once().await;
    }

    async fn claim(&self, name: &str, class: &str) -> Value {
        self.client
            .create_pvc(
                "apps",
                json!({
                    "apiVersion": "v1",
                    "kind": "PersistentVolumeClaim",
                    "metadata": { "name": name, "namespace": "apps" },
                    "spec": {
                        "accessModes": ["ReadWriteOnce"],
                        "storageClassName": class,
                        "resources": { "requests": { "storage": "1Gi" } }
                    }
                }),
            )
            .await
            .unwrap()
    }

    async fn pod(&self, name: &str, claim: &str, node: &str) {
        self.client
            .create_pod(
                "apps",
                json!({
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "metadata": { "name": name, "namespace": "apps" },
                    "spec": {
                        "nodeName": node,
                        "containers": [{ "name": "app", "image": "example.invalid/app" }],
                        "volumes": [{ "name": "data", "persistentVolumeClaim": { "claimName": claim } }]
                    }
                }),
            )
            .await
            .unwrap();
    }

    async fn delete_pod(&self, name: &str) {
        self.client
            .delete_pod_options("apps", name, Some(0))
            .await
            .unwrap();
    }

    async fn bound_volume(&self, claim: &str) -> Value {
        let pvc = self.client.get_pvc("apps", claim).await.unwrap();
        assert_eq!(pvc["status"]["phase"], "Bound", "claim {claim}: {pvc}");
        let name = pvc["spec"]["volumeName"].as_str().unwrap();
        self.client.get_pv(name).await.unwrap()
    }

    async fn volumes_for(&self, claim: &str) -> Vec<Value> {
        let list = self.client.list_pvs().await.unwrap();
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|pv| pv["spec"]["claimRef"]["name"] == claim)
            .cloned()
            .collect()
    }
}

fn config_for(root: &Path) -> LocalPathConfig {
    LocalPathConfig::new().with_storage_path(root.display().to_string())
}

fn entries(root: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = dir
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn volume_path(pv: &Value) -> PathBuf {
    PathBuf::from(pv["spec"]["local"]["path"].as_str().unwrap())
}

#[tokio::test]
async fn only_the_selected_node_creates_the_volume() {
    let cluster = Cluster::start().await;
    cluster.claim("data", "local-path").await;
    cluster.pod("writer", "data", NODE_B).await;

    cluster.controller.sync_once().await;
    let pvc = cluster.client.get_pvc("apps", "data").await.unwrap();
    assert_eq!(
        pvc["metadata"]["annotations"][VOLUME_SELECTED_NODE_ANNOTATION],
        NODE_B
    );
    assert!(
        pvc["spec"]["volumeName"].is_null(),
        "the controller node must not provision a claim placed on another node"
    );
    assert!(
        entries(&cluster.root_a).is_empty(),
        "controller root must stay empty"
    );

    let wrong_node = cluster
        .controller
        .volume_manager()
        .provision_volume_for_pvc("apps", "data", NODE_B)
        .await
        .unwrap_err();
    assert!(
        matches!(wrong_node, StorageError::NotVolumeOwner(_)),
        "{wrong_node:?}"
    );

    cluster.agent_b.sync_once().await;
    let pv = cluster.bound_volume("data").await;
    assert_eq!(volume_owner(&pv), Some(NODE_B));
    assert!(volume_path(&pv).starts_with(&cluster.root_b));
    assert!(volume_path(&pv).is_dir());
    assert_eq!(entries(&cluster.root_b).len(), 1);
    assert!(
        entries(&cluster.root_a).is_empty(),
        "node A's root must stay empty"
    );
    assert_eq!(cluster.volumes_for("data").await.len(), 1);
}

#[tokio::test]
async fn immediate_binding_places_claims_on_the_controller_node() {
    let cluster = Cluster::start().await;
    cluster
        .client
        .create_storage_class(json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "StorageClass",
            "metadata": { "name": "local-path-now" },
            "provisioner": "rancher.io/local-path",
            "reclaimPolicy": "Retain",
            "volumeBindingMode": "Immediate",
        }))
        .await
        .unwrap();
    cluster.claim("eager", "local-path-now").await;
    cluster.sync_all().await;
    let pv = cluster.bound_volume("eager").await;
    assert_eq!(volume_owner(&pv), Some(NODE_A));
    assert!(volume_path(&pv).starts_with(&cluster.root_a));
    assert!(
        entries(&cluster.root_b).is_empty(),
        "node B root must stay empty"
    );
}

#[tokio::test]
async fn claims_without_a_consumer_wait() {
    let cluster = Cluster::start().await;
    cluster.claim("idle", "local-path").await;
    for _ in 0..3 {
        cluster.sync_all().await;
    }
    let pvc = cluster.client.get_pvc("apps", "idle").await.unwrap();
    assert!(pvc["metadata"]["annotations"][VOLUME_SELECTED_NODE_ANNOTATION].is_null());
    assert!(pvc["spec"]["volumeName"].is_null());
    assert!(
        cluster.volumes_for("idle").await.is_empty(),
        "no volume before a consumer"
    );
}

#[tokio::test]
async fn restart_mid_provision_converges_without_duplicates() {
    let cluster = Cluster::start().await;
    let pvc = cluster.claim("crashy", "local-path").await;
    let uid = pvc["metadata"]["uid"].as_str().unwrap().to_string();
    cluster.pod("writer", "crashy", NODE_B).await;
    cluster.controller.sync_once().await;

    // The previous node-b process created the directory and the PV, then
    // stopped before binding the claim.
    let pv_name = format!("pvc-{uid}");
    let dir = cluster.root_b.join(format!("apps_crashy_{pv_name}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("partial"), b"kept").unwrap();
    cluster
        .client
        .create_pv(json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {
                "name": pv_name,
                "annotations": {
                    "pv.kubernetes.io/provisioned-by": "rancher.io/local-path",
                    VOLUME_SELECTED_NODE_ANNOTATION: NODE_B,
                },
                "finalizers": ["kubernetes.io/pv-protection"],
            },
            "spec": {
                "capacity": { "storage": "1Gi" },
                "accessModes": ["ReadWriteOnce"],
                "persistentVolumeReclaimPolicy": "Retain",
                "storageClassName": "local-path",
                "local": { "path": dir.display().to_string() },
                "nodeAffinity": { "required": { "nodeSelectorTerms": [{ "matchExpressions": [{
                    "key": "kubernetes.io/hostname", "operator": "In", "values": [NODE_B]
                }]}]}},
                "claimRef": { "namespace": "apps", "name": "crashy", "uid": uid },
            },
            "status": { "phase": "Bound" }
        }))
        .await
        .unwrap();

    let restarted = Cluster::agent(&cluster.client, &cluster.root_b);
    restarted.start().await.unwrap();
    for _ in 0..3 {
        restarted.sync_once().await;
        cluster.controller.sync_once().await;
    }
    let pv = cluster.bound_volume("crashy").await;
    assert_eq!(pv["metadata"]["name"], pv_name);
    assert_eq!(cluster.volumes_for("crashy").await.len(), 1);
    assert_eq!(entries(&cluster.root_b).len(), 1);
    assert_eq!(std::fs::read(dir.join("partial")).unwrap(), b"kept");

    // Directory created, PV not yet created.
    let pvc = cluster.claim("half", "local-path").await;
    let half_dir = cluster.root_b.join(format!(
        "apps_half_pvc-{}",
        pvc["metadata"]["uid"].as_str().unwrap()
    ));
    std::fs::create_dir_all(&half_dir).unwrap();
    cluster.pod("half-writer", "half", NODE_B).await;
    cluster.controller.sync_once().await;
    let again = Cluster::agent(&cluster.client, &cluster.root_b);
    again.sync_once().await;
    again.sync_once().await;
    assert_eq!(volume_path(&cluster.bound_volume("half").await), half_dir);
    assert_eq!(cluster.volumes_for("half").await.len(), 1);
}

#[tokio::test]
async fn retain_keeps_data_and_released_volume() {
    let cluster = Cluster::start().await;
    cluster.claim("keep", "local-path").await;
    cluster.pod("writer", "keep", NODE_B).await;
    cluster.sync_all().await;
    let pv = cluster.bound_volume("keep").await;
    let file = volume_path(&pv).join("payload");
    std::fs::write(&file, b"precious").unwrap();

    cluster.delete_pod("writer").await;
    cluster.client.delete_pvc("apps", "keep").await.unwrap();
    for _ in 0..3 {
        cluster.sync_all().await;
    }
    let pv_name = pv["metadata"]["name"].as_str().unwrap();
    let released = cluster.client.get_pv(pv_name).await.unwrap();
    assert_eq!(released["status"]["phase"], "Released");
    assert_eq!(std::fs::read(&file).unwrap(), b"precious");
}

#[tokio::test]
async fn delete_reclaims_only_on_the_owner_after_the_last_consumer() {
    let cluster = Cluster::start().await;
    cluster.claim("scratch", "local-path-delete").await;
    cluster.pod("writer", "scratch", NODE_B).await;
    cluster.sync_all().await;
    let pv = cluster.bound_volume("scratch").await;
    let pv_name = pv["metadata"]["name"].as_str().unwrap().to_string();
    let dir_b = volume_path(&pv);
    std::fs::write(dir_b.join("data"), b"x").unwrap();

    // Same directory name on node A, which must never be deleted.
    let dir_name = dir_b.file_name().unwrap();
    let decoy = cluster.root_a.join(dir_name);
    std::fs::create_dir_all(&decoy).unwrap();
    std::fs::write(decoy.join("data"), b"node-a").unwrap();

    cluster.client.delete_pvc("apps", "scratch").await.unwrap();
    cluster.sync_all().await;
    assert_eq!(
        cluster.client.get_pv(&pv_name).await.unwrap()["status"]["phase"],
        "Bound",
        "a Pod still uses the claim"
    );
    assert!(dir_b.join("data").exists());

    cluster.delete_pod("writer").await;
    for _ in 0..3 {
        cluster.controller.sync_once().await;
    }
    assert!(
        cluster.client.get_pv(&pv_name).await.is_ok(),
        "node A must not reclaim node B's volume"
    );
    assert!(dir_b.exists());

    cluster.agent_b.sync_once().await;
    assert!(cluster.client.get_pv(&pv_name).await.is_err());
    assert!(!dir_b.exists());
    assert_eq!(std::fs::read(decoy.join("data")).unwrap(), b"node-a");

    cluster.sync_all().await;
    assert!(decoy.exists());
}

#[tokio::test]
async fn reused_claim_name_gets_a_new_volume() {
    let cluster = Cluster::start().await;
    cluster.claim("reuse", "local-path").await;
    cluster.pod("first", "reuse", NODE_B).await;
    cluster.sync_all().await;
    let first = cluster.bound_volume("reuse").await;
    std::fs::write(volume_path(&first).join("old"), b"old").unwrap();

    cluster.delete_pod("first").await;
    cluster.client.delete_pvc("apps", "reuse").await.unwrap();
    cluster.claim("reuse", "local-path").await;
    cluster.pod("second", "reuse", NODE_B).await;
    for _ in 0..3 {
        cluster.sync_all().await;
    }

    let second = cluster.bound_volume("reuse").await;
    assert_ne!(first["metadata"]["name"], second["metadata"]["name"]);
    assert_ne!(volume_path(&first), volume_path(&second));
    assert!(!volume_path(&second).join("old").exists());
    assert_eq!(
        std::fs::read(volume_path(&first).join("old")).unwrap(),
        b"old"
    );
    let old = cluster
        .client
        .get_pv(first["metadata"]["name"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        old["spec"]["claimRef"]["uid"],
        first["spec"]["claimRef"]["uid"]
    );
}
