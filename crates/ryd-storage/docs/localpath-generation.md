# Local-path resource generation

`ryd-storage` generates the cluster-scoped `local-path` StorageClass:

- provisioner: `rancher.io/local-path`
- volumeBindingMode: `WaitForFirstConsumer`
- reclaimPolicy: `Retain`
- default-class annotation: `storageclass.kubernetes.io/is-default-class: "true"`
- volume expansion allowed by default

`LocalPathConfig` can override the binding/reclaim policies and default-class
status. Invalid policies fail validation. Optional CSI resource generators remain
available; enabling `csi_enabled` reconciles an informational CSIDriver, not an
external CSI process.

There is no provisioner Namespace, Deployment, helper ConfigMap, ServiceAccount,
Role, ClusterRole, RoleBinding or ClusterRoleBinding. Storage runs in ryd itself;
there are no provisioner/helper image configuration fields or archive assets.

`tests/golden_manifests.rs` checks StorageClass defaults and shared-root selection.
`tests/reconciliation_real_api.rs` checks the applied objects and proves external
provisioner resources are absent. The former external-manifest golden fixture has
been removed rather than preserved as a compatibility path.
