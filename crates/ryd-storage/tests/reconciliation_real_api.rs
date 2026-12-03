use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

use ryd_apiserver::{ApiserverConfig, ApiserverService, KubernetesApiClient, KubernetesStorage};
use ryd_datastore::{DatastoreConfig, DatastoreEngine};
use ryd_pki::cluster::{ClusterPki, ClusterPkiConfig};
use ryd_storage::{
    COMPONENT_LOCAL_PATH, LOCAL_PATH_PROVISIONER_NAME, LOCAL_PATH_STORAGE_CLASS_NAME,
    LocalPathAdapter, LocalPathConfig, LocalPathReconciler, LocalPathService, StorageError,
};
use ryd_supervisor::{
    Adapter, AdapterContext, AdapterError, AdapterFuture, ComponentKind, ComponentSpec,
    FailurePolicy, LifecycleObserver, LifecycleSnapshot, Registration, StopCause, Supervisor,
    stop_channel,
};

fn setup_test_cluster(dir: &TempDir) -> (ApiserverService, KubernetesApiClient) {
    let node_ip: IpAddr = "192.0.2.1".parse().unwrap();
    let pki_dir = dir.path().join("pki");
    std::fs::create_dir_all(&pki_dir).unwrap();
    let datastore_dir = dir.path().join("datastore");

    let pki_config = ClusterPkiConfig::new(pki_dir.clone(), "test-node".to_string(), node_ip);
    let pki = ClusterPki::new(pki_config);
    pki.reconcile().expect("PKI reconcile");

    let (engine, _) = DatastoreEngine::open(DatastoreConfig::new(datastore_dir)).unwrap();
    let storage = KubernetesStorage::new(engine.client(), "/registry");

    let apiserver_config = ApiserverConfig::default_for_pki(&pki_dir, node_ip);
    let apiserver_service = ApiserverService::new(apiserver_config, storage);
    let client = apiserver_service.admin_client();

    (apiserver_service, client)
}

fn temp_config(dir: &TempDir) -> LocalPathConfig {
    LocalPathConfig::new().with_storage_path(dir.path().join("storage").display().to_string())
}

struct CoreWorker<F>(F);
impl<F, Fut> Adapter for CoreWorker<F>
where
    F: FnOnce(AdapterContext) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), AdapterError>> + Send + 'static,
{
    fn run(self: Box<Self>, context: AdapterContext) -> AdapterFuture {
        Box::pin((self.0)(context))
    }
}

async fn until(
    observer: &mut LifecycleObserver,
    predicate: impl Fn(&LifecycleSnapshot) -> bool,
) -> Arc<LifecycleSnapshot> {
    loop {
        let snapshot = observer.snapshot();
        if predicate(&snapshot) {
            return snapshot;
        }
        observer.changed().await.unwrap();
    }
}

async fn assert_no_provisioner_workloads(client: &KubernetesApiClient) {
    assert!(
        client.get_namespace("local-path-storage").await.is_err(),
        "no provisioner namespace may be created"
    );
    for namespace in ["local-path-storage", "kube-system", "default"] {
        let deployments = client.list_deployments(namespace).await.unwrap();
        assert!(
            deployments["items"].as_array().is_none_or(Vec::is_empty),
            "no Deployment may be created in {namespace}"
        );
        let config_maps = client.list_configmaps(namespace).await.unwrap();
        assert!(
            config_maps["items"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|cm| cm["metadata"]["name"] != "local-path-config"),
            "no helper ConfigMap may be created in {namespace}"
        );
    }
    assert!(
        client
            .get_cluster_role("local-path-provisioner-role")
            .await
            .is_err()
    );
    assert!(
        client
            .get_cluster_role_binding("local-path-provisioner-bind")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn reconcile_applies_only_storage_class_and_csi_driver() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let config = temp_config(&temp);
    let report = LocalPathReconciler::new(&config)
        .reconcile(&client)
        .await
        .unwrap();
    assert!(report.storage_class_created);
    assert!(report.csi_driver_created);

    let sc = client
        .get_storage_class(LOCAL_PATH_STORAGE_CLASS_NAME)
        .await
        .unwrap();
    assert_eq!(sc["provisioner"], LOCAL_PATH_PROVISIONER_NAME);
    assert_eq!(sc["volumeBindingMode"], "WaitForFirstConsumer");
    assert_eq!(sc["reclaimPolicy"], "Retain");
    assert_eq!(
        sc["metadata"]["annotations"]["storageclass.kubernetes.io/is-default-class"],
        "true"
    );

    let service = LocalPathService::controller(config, Arc::new(client.clone()), "test-node");
    service.start().await.unwrap();
    assert_no_provisioner_workloads(&client).await;
}

#[tokio::test]
async fn repeat_reconcile_converges_without_recreating() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let reconciler = LocalPathReconciler::new(&temp_config(&temp));
    reconciler.reconcile(&client).await.unwrap();
    let report = reconciler.reconcile(&client).await.unwrap();
    assert!(!report.storage_class_created);
    assert!(report.storage_class_updated);
    assert!(!report.csi_driver_created);
}

#[tokio::test]
async fn disabled_mode_creates_no_components() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let config = temp_config(&temp).with_enabled(false);
    let report = LocalPathReconciler::new(&config)
        .reconcile(&client)
        .await
        .unwrap();
    assert_eq!(report.total_changes(), 0);
    assert!(
        client
            .get_storage_class(LOCAL_PATH_STORAGE_CLASS_NAME)
            .await
            .is_err()
    );

    let service = LocalPathService::controller(config, Arc::new(client.clone()), "test-node");
    let reg = LocalPathAdapter::registration(
        COMPONENT_LOCAL_PATH,
        service,
        vec![],
        Duration::from_secs(5),
    );
    let (supervisor, mut observer) = Supervisor::new(vec![reg])
        .expect("supervisor creation")
        .with_observer();
    let (stop_handle, stop_receiver) = stop_channel();
    let sup_handle = tokio::spawn(async move { supervisor.run(stop_receiver).await });
    let snap = until(&mut observer, |s| {
        s.components
            .iter()
            .all(|c| c.state == ryd_supervisor::ComponentState::Ready)
    })
    .await;
    assert!(!snap.degraded);
    assert!(!temp.path().join("storage").exists());

    stop_handle.stop();
    let sup_report = sup_handle.await.expect("supervisor task joins");
    assert!(matches!(sup_report.cause, StopCause::Requested));
    assert!(sup_report.failures.is_empty(), "{:?}", sup_report.failures);
}

#[tokio::test]
async fn readiness_needs_no_pods() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let config = temp_config(&temp);
    let service =
        LocalPathService::controller(config.clone(), Arc::new(client.clone()), "test-node");
    let before = service.check_readiness().await.unwrap();
    assert!(!before.is_healthy, "no StorageClass and no root yet");

    service.start().await.unwrap();
    service
        .wait_for_readiness(Duration::from_secs(2))
        .await
        .unwrap();
    let health = service.check_readiness().await.unwrap();
    assert!(health.is_healthy, "{}", health.message);
    assert!(health.storage_class_found);
    assert!(health.storage_root_writable);
    assert!(service.is_ready());
    assert!(temp.path().join("storage").is_dir());
    let pods = client.list_all_pods().await.unwrap();
    assert!(pods["items"].as_array().is_none_or(Vec::is_empty));

    let worker_root = temp.path().join("worker-storage");
    let worker = LocalPathService::node_agent(
        config.with_storage_path(worker_root.display().to_string()),
        Arc::new(client.clone()),
        "worker-a",
    );
    let report = worker.start().await.unwrap();
    assert_eq!(
        report.total_changes(),
        0,
        "workers apply no cluster objects"
    );
    assert!(worker.check_readiness().await.unwrap().is_healthy);
    assert!(worker_root.is_dir());
}

#[tokio::test]
async fn unusable_storage_root_is_not_ready() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let blocker = temp.path().join("not-a-dir");
    std::fs::write(&blocker, b"file").unwrap();
    let config = LocalPathConfig::new()
        .with_storage_path(blocker.display().to_string())
        .with_readiness_timeout(Duration::from_millis(100));
    let service = LocalPathService::controller(config, Arc::new(client.clone()), "test-node");
    LocalPathReconciler::new(service.config())
        .reconcile(&client)
        .await
        .unwrap();
    let health = service.check_readiness().await.unwrap();
    assert!(!health.is_healthy);
    assert!(health.storage_class_found);
    assert!(!health.storage_root_writable);
    let err = service
        .wait_for_readiness(Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StorageError::ReadinessTimeout { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn adapter_becomes_ready_and_degrades_on_injected_failure() {
    let temp = TempDir::new().unwrap();
    let (apiserver, client) = setup_test_cluster(&temp);
    apiserver.check_prerequisites().await.unwrap();

    let healthy =
        LocalPathService::controller(temp_config(&temp), Arc::new(client.clone()), "test-node");
    let reg = LocalPathAdapter::registration(
        COMPONENT_LOCAL_PATH,
        healthy,
        vec![],
        Duration::from_secs(5),
    );
    let (supervisor, mut observer) = Supervisor::new(vec![reg]).unwrap().with_observer();
    let (stop_handle, stop_receiver) = stop_channel();
    let handle = tokio::spawn(async move { supervisor.run(stop_receiver).await });
    let snap = until(&mut observer, |s| {
        s.components
            .iter()
            .all(|c| c.state == ryd_supervisor::ComponentState::Ready)
    })
    .await;
    assert!(!snap.degraded);
    stop_handle.stop();
    let report = handle.await.unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);

    let failing =
        LocalPathService::controller(temp_config(&temp), Arc::new(client.clone()), "test-node");
    failing.set_injected_failure(true);
    let storage_reg = LocalPathAdapter::registration(
        COMPONENT_LOCAL_PATH,
        failing,
        vec![],
        Duration::from_secs(5),
    );
    let core_reg = Registration::new(
        ComponentSpec {
            id: "core-controlplane".to_string(),
            prerequisites: vec![],
            kind: ComponentKind::LongRunning,
            failure_policy: FailurePolicy::Fatal,
            startup_timeout: Duration::from_secs(5),
        },
        CoreWorker(|mut ctx: AdapterContext| async move {
            assert!(ctx.ready());
            while ctx.changed().await == ryd_supervisor::StopPhase::Running {}
            Ok(())
        }),
    );
    let (supervisor, mut observer) = Supervisor::new(vec![core_reg, storage_reg])
        .unwrap()
        .with_observer();
    let (stop_handle, stop_receiver) = stop_channel();
    let handle = tokio::spawn(async move { supervisor.run(stop_receiver).await });
    let snap = until(&mut observer, |s| s.degraded).await;
    let failure = snap
        .failures
        .iter()
        .find(|f| f.component == COMPONENT_LOCAL_PATH)
        .expect("storage failure must be recorded");
    assert_eq!(
        failure.kind,
        ryd_supervisor::FailureKind::Adapter("storage-injected-failure")
    );
    assert!(client.create_namespace("post-degrade").await.is_ok());
    stop_handle.stop();
    let report = handle.await.unwrap();
    assert!(matches!(report.cause, StopCause::Requested));
    assert_eq!(report.failures.len(), 1);
}
