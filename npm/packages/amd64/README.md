# `@ryd/amd64`

Linux `x86_64` (`amd64`) native binaries for [`@ryd/cli`](https://www.npmjs.com/package/@ryd/cli).

## Installation

Install the top-level [`@ryd/cli`](https://www.npmjs.com/package/@ryd/cli) package rather than installing `@ryd/amd64` directly. Your package manager will automatically select `@ryd/amd64` on Linux `x64` (`x86_64` / `amd64`) hosts via `optionalDependencies`:

```sh
npm install -g @ryd/cli
# or
bun add -g @ryd/cli
```

## Included Binaries

All executables are compressed with UPX (`--best --lzma`):

- **`bin/ryd`**: Ultra-lightweight (~8 MB) single-node Kubernetes distribution daemon (embedded MVCC/WAL datastore, API server, controller manager, kubelet, proxy, CoreDNS, and `local-path` storage).
- **`bin/rydctl`**: Operator CLI for host readiness checks (`check`), offline bundle installation (`install`), add-on management (`addon load`), upgrades (`upgrade`), and cleanup (`reset` / `uninstall`).
- **`bin/oci-cri`**: Bundled CRI v1 container runtime (`heimsbru/oci-lib`) for zero-dependency execution over `/run/oci-cri/oci-cri.sock`.

## Programmatic Usage

```js
import { binDir, rydPath, rydctlPath, ociCriPath } from "@ryd/amd64";
```

See [`@ryd/cli`](https://www.npmjs.com/package/@ryd/cli) and the [GitHub repository](https://github.com/heimsbru/ryd) for full CLI documentation.

## License

Apache-2.0
