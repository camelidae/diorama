# ryd-storage

Native, in-process local-path persistent storage on every ryd node. No provisioner
Deployment, helper Pod, storage image, ConfigMap, ServiceAccount or RBAC resources
are installed. The StorageClass keeps the identifier `rancher.io/local-path`.

## Roles and defaults

Controller nodes run API-only claim placement plus their own node agent. Workers
run only their node agent, using the remote admin API client. The supervisor
component ID remains `local-path-provisioner`; it is not a workload.

Storage is enabled by default. The default `local-path` StorageClass uses
`WaitForFirstConsumer`, `Retain`, and the default-class annotation. Disabling storage
creates no resources or directories and starts no reconciliation loop.

The placement controller records `volume.kubernetes.io/selected-node` from a
scheduled, non-terminal consuming Pod's `spec.nodeName`. No consumer or no node
means wait; there is no first-listed-node fallback. `Immediate` assigns claims to
the placing controller's own node.

Agents provision only claims selected for their node and reclaim only their own
PVs. PV node affinity pins data to that node, even when `shared_path` overrides
the storage root. This is local storage, not replicated or movable storage.

The normal root is `<path>/local-path-storage`; `shared_path` overrides it.
On macOS this host path is expected to be inside the existing VM `host_shares`
mount. Real VM qualification must confirm identical guest paths, Pod writes on
the host, and Delete cleanup; simulated API tests do not qualify that boundary.

## Lifecycle

The agent creates a mode-0777 directory named
`<namespace>_<claim>_pvc-<uid>`, creates PV `pvc-<uid>`, then binds the claim.
Resource-version guarded updates and deterministic names allow restart/retry
convergence. A mismatched claim UID is never reused.

After the claim is absent (or replaced by another UID) and no non-terminal Pod
references its name, the owning agent marks the PV `Released`. `Retain` keeps
data and PV. `Delete` safely removes the directory under that agent's root,
removes the PV protection finalizer, then deletes the PV.

Readiness checks a writable local root and, on controllers, the applied
StorageClass. It does not wait for Pods. Startup errors degrade storage without
stopping the core API. The agent loop retries provisioning/reclaim errors.

## Documentation and verification

- [Resource generation](docs/localpath-generation.md)
- [Reconciliation and supervision](docs/localpath-reconciliation.md)
- [Volume lifecycle](docs/localpath-volume-lifecycle.md)

`cargo test --locked -p ryd-storage --test suite` covers two simulated nodes with
separate roots, restart recovery, claim UID reuse, owner-only Delete, Retain,
image-free readiness, and absence of external provisioner resources.
