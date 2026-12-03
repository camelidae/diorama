# Local-path volume lifecycle

## Placement and provisioning

For `WaitForFirstConsumer`, claims wait until a non-terminal consuming Pod has a
nonempty `spec.nodeName`. The API-only placement controller records that node in
`volume.kubernetes.io/selected-node`. `Immediate` records the placing controller's
own node. Existing selection is not overwritten.

The selected node's agent creates directory `<namespace>_<claim>_pvc-<uid>` under
its configured root with mode 0777, creates deterministic PV `pvc-<uid>`, and binds
the PVC. PVs use `spec.local.path`, `volumeMode: Filesystem`, a claimRef including
UID, the class's reclaim policy, and hostname node affinity.

On retry the agent verifies the deterministic PV's claim namespace/name/UID and
owner before binding. PVC updates carry resourceVersion; a stale update cannot
overwrite a newer selection. Directory-only and directory-plus-PV partial states
converge after restart. Reusing a claim name with a new UID creates a new volume.
Deleting/replacing a Pod alone does not release the volume.

## Reclaim

An agent considers only local-path PVs owned by its node. Hostname node affinity
is authoritative; the selected-node annotation is a fallback when affinity is
absent. Claims must be absent or have a different UID, and no non-terminal Pod in
the namespace may reference the claim name. API errors are not treated as absence.

The owning agent marks the PV `Released` with a resource-version guarded update.

- `Retain`: leave PV and all data intact.
- `Delete`: call `safe_teardown_volume_dir` under this agent's root, remove only
  the PV protection finalizer, then delete the PV. Missing directories and already
  deleted PVs are harmless retries.

Non-owning nodes do not release, remove finalizers, delete PVs or touch volume
directories. Teardown refuses the storage root, traversal, paths outside the root,
and symlink components below the root. The configured root is trusted node
configuration; these checks are not a general hostile-filesystem sandbox.

## Platform qualification

Linux uses host local directories. macOS uses the host directory inside the
existing VM host share, with the same path visible to the guest. A live VM must
verify a Pod write appears on the host and Delete removes that directory.
Multi-node suite tests use one real in-process API and distinct temporary roots,
not real Linux mounts or a qualified VM.
