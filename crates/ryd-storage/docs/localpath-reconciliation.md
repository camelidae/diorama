# In-process local-path reconciliation

Controller nodes register `LocalPathService` with `LocalPathRole::Controller`;
workers register `LocalPathRole::NodeAgent`. Both roles include their own
node-scoped volume manager. `LocalPathPlacementController` is API-only and never
accesses the filesystem.

Startup validates configuration and API access. Controllers apply the StorageClass
and optional CSIDriver. Every node prepares and probes its own root. Readiness is
a writable root plus the StorageClass on controllers; workers can become ready
before the class exists. No workload readiness is involved.

`LocalPathAdapter` uses `FailurePolicy::Degrade` and the existing component ID
`local-path-provisioner`. After startup/readiness, its 250ms loop performs:

1. Controller role: assign pending claims using the scheduled consumer's node,
   or its own node for `Immediate`. Writes carry the listed resourceVersion.
2. All nodes: provision unbound local-path claims selected for their own name.
3. All nodes: release/reclaim only PVs owned by their own node.

Conflicting writes are retried on the next pass. Errors are logged per claim or
volume so unrelated work can converge. Shutdown aborts the loop task, then marks
the service stopped. Disabled storage starts no loop and applies nothing.

The root is `<path>/local-path-storage` unless `shared_path` is set. A shared root
does not remove node ownership enforcement or make the volumes portable.
