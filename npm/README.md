# `@ryd/cli`

Single-node Kubernetes distribution daemon (`ryd`), operator CLI (`rydctl`), and bundled `oci-cri` container runtime, packaged as Linux executables (`x86_64` / `amd64` and `arm64` / `aarch64`) for zero-dependency execution.

## Overview

`ryd` is an ultra-lightweight (~8 MB) single-node Kubernetes distribution written in Rust. `@ryd/cli` ships three executables via platform-specific optional dependencies:

- **`ryd`**: The single-node Kubernetes daemon and startup adapter. It validates node configuration (`ryd.io/v1alpha1`), prepares the Linux host and network environment, and supervises the embedded control plane and node components:
  - Embedded MVCC/WAL datastore
  - Kubernetes API server (`v1.37.1` discovery/protobuf schema)
  - Controller manager (`Deployment`, `ReplicaSet`, `StatefulSet`, `DaemonSet`, `Job`, `Endpoints`, `EndpointSlice`, garbage collection, namespace lifecycle)
  - Kubelet (`rydlet`), `kube-proxy`, CoreDNS, and `local-path` storage provisioner
- **`rydctl`**: The operator CLI for host readiness checks (`check`), prerequisite preparation, offline bundle installation (`install`), add-on loading (`addon load`), transactional upgrades (`upgrade`), and cleanup (`reset` / `uninstall`).
- **`oci-cri`**: Prebuilt CRI v1 container runtime (`heimsbru/oci-lib`) automatically started by `@ryd/cli` on `/run/oci-cri/oci-cri.sock` when no external CRI runtime or override is specified.

## Installation

Install `@ryd/cli` globally with npm, Bun, or pnpm on Linux (`x86_64` or `arm64` / `aarch64`):

```sh
npm install -g @ryd/cli
# or
bun add -g @ryd/cli
# or
pnpm add -g @ryd/cli
```

Your package manager automatically installs the matching platform binary package via `optionalDependencies`:

| Package | OS | CPU Architecture | Contents |
| --- | --- | --- | --- |
| [`@ryd/amd64`](https://www.npmjs.com/package/@ryd/amd64) | `linux` | `x64` (`x86_64` / `amd64`) | `ryd` + `rydctl` + `oci-cri` |
| [`@ryd/arm64`](https://www.npmjs.com/package/@ryd/arm64) | `linux` | `arm64` (`aarch64`) | `ryd` + `rydctl` + `oci-cri` |
| [`@ryd/aarch64`](https://www.npmjs.com/package/@ryd/aarch64) | `linux` | `arm64` (`aarch64`) | `ryd` + `rydctl` + `oci-cri` |

All distributed binaries are compressed with UPX (`--best --lzma`).

## Usage

### `ryd` (Node Daemon)

When invoked via `@ryd/cli`, `ryd` defaults `RYD_CONTAINER_RUNTIME_ENDPOINT=unix:///run/oci-cri/oci-cri.sock` and starts the bundled `oci-cri` daemon automatically unless you pass read-only flags (`--version`, `--help`, `--print-config`) or override the runtime via `RYD_CONTAINER_RUNTIME` / `--container-runtime-endpoint`.

```sh
# Print version or CLI help without starting services
ryd --version
ryd --help

# Print the resolved effective configuration (YAML) without mutating host state
ryd --print-config

# Start the single-node Kubernetes daemon (requires root on Linux)
sudo ryd

# Start with a custom configuration file
sudo ryd --config /etc/ryd/config.yaml

# Override the container runtime mode explicitly (containerd or external CRI socket)
sudo RYD_CONTAINER_RUNTIME=containerd ryd
```

Configuration precedence follows:

```text
defaults < config file < RYD_* environment variables < explicit CLI flags
```

### `rydctl` (Operator CLI)

```sh
# Inspect CLI commands and flags
rydctl --help
rydctl version

# Run non-mutating host readiness preflight probes
sudo rydctl check

# Install from a verified offline host or container bundle
sudo rydctl install --offline-install=./ryd-v0.1.1-linux-amd64-host-offline.tar.gz --path=/var/lib/ryd
rydctl install --run-mode=container --offline-install=./ryd-v0.1.1-linux-amd64-container-offline.tar.gz

# Upgrade or clean up an installation
sudo rydctl upgrade --version=v0.1.1 --offline-install=./ryd-v0.1.1-linux-amd64-host-offline.tar.gz
sudo rydctl reset
sudo rydctl uninstall
```

## Programmatic API

`@ryd/cli` exports helpers for resolving or spawning the platform binaries from Node.js or Bun:

```js
import {
  buildRuntimeEnv,
  resolveBinaryPath,
  resolvePlatformPackages,
  runBinary,
} from "@ryd/cli";

// Locate the absolute path to the native binaries for the current host
const rydPath = resolveBinaryPath("ryd");
const rydctlPath = resolveBinaryPath("rydctl");
const ociCriPath = resolveBinaryPath("oci-cri");

// Build environment variables with RYD_CONTAINER_RUNTIME_ENDPOINT default
const env = buildRuntimeEnv("ryd", process.env);

// Spawn `ryd --version` and inherit stdio
runBinary("ryd", ["--version"]);
```

## Building and Publishing (Maintainers)

From the `npm/` directory (or via `make -C npm <target>` from the repository root):

```sh
# Run TypeScript typechecks and unit tests
make -C npm check

# Stage binaries from a release artifact directory (fetches pinned oci-cri and compresses with UPX)
make -C npm stage FROM_DIR=../release VERSION=0.1.1

# Dry-run or publish @ryd/amd64, @ryd/arm64, @ryd/aarch64, and @ryd/cli
make -C npm publish-dry-run
make -C npm publish
```

Tagged GitHub releases automatically assemble, verify, and publish all four packages with npm OIDC provenance (`npm publish --provenance`) via [`.github/workflows/release.yml`](https://github.com/heimsbru/ryd/blob/main/.github/workflows/release.yml).

## License

Apache-2.0
