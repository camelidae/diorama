# HTTP scale-to-zero on a local Diorama node

The gateway owns the exact route `/hello`. It authenticates the caller, opens a lease on the controller's Unix socket and waits for the Wasmtime shim to accept TCP connections. It forwards the original request to `/` on the configured Service, including its query string and body. Each request still gets a fresh WASI guest in the shim. The gateway releases the lease when the response stream ends or the exchange is dropped. After 30 idle seconds the controller requests zero replicas. A request during shutdown waits for the old endpoint to drain before starting a new pod.

The demo pod has a TCP readiness probe on port 8080 with a one-second period. During initial startup, the kubelet retries a failed TCP readiness check after 100, 200 and 400 milliseconds, then uses the configured period. A successful readiness transition also ends the fast retries. This check opens a TCP connection without invoking the WASI guest.

The gateway and controller are separate unprivileged containers. Only the controller gets a Kubernetes token. Enrollment requires a route in the operator-owned ConfigMap and a namespaced Role granting `get` and `patch` on the named `deployments/scale`. The controller accepts only configured route keys over its socket. It allows one cold start at a time across its routes and spaces starts at least two seconds apart. Each route accepts up to eight concurrent exchanges and 16 authenticated requests per second. A full queue or a 20-second startup timeout returns HTTP 503. The rate limit returns 429.

Run one controller for the enrolled Deployments and give it exclusive ownership of their replica counts. This example uses one namespace and a trusted Podman network. The backend Service is reachable within the cluster, so send all application traffic through the gateway for authentication and idle accounting. The host publishes the HTTP gateway on loopback. Routes are private unless explicitly marked `"public":true`. Restart the activation Deployment after changing route configuration or rotating its gateway credential.

If a cold start times out, the controller immediately begins scaling that workload down. Retries for that route receive 503 while it drains. Other routes may use the shared startup slot once the failed Deployment reaches zero replicas and its Service stops accepting connections. If the Deployment was deleted during startup, the controller still checks that the Service has drained before releasing the slot.

## Install

Use a Diorama node built with the HTTP-capable Wasmtime shim and this repository's scale-subresource authorization change. Publish `127.0.0.1:18082:30082` when creating the node container. Point `KUBECONFIG` at that node, set `node` to the Podman container name, and run these commands from this directory.

Build a static Linux executable for the node architecture. This ARM64 example assumes a musl cross toolchain on the build host. On Linux ARM64, a native musl compiler also works.

```sh
rustup target add aarch64-unknown-linux-musl
export CC_aarch64_unknown_linux_musl=aarch64-unknown-linux-musl-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-unknown-linux-musl-gcc
cargo build --locked --release --target aarch64-unknown-linux-musl
umask 077
work=$(mktemp -d)
mkdir "$work/image"
cp Containerfile target/aarch64-unknown-linux-musl/release/diorama-http-activation "$work/image/"
podman build --platform linux/arm64 -t localhost/diorama-http-activation:local "$work/image"
podman save --format oci-archive localhost/diorama-http-activation:local | gzip > "$work/activation.tar.gz"
```

Package the compiled HTTP component using the in-tree `dioramactl`. The manifests use the node's local containerd store. Keep both archives in Diorama's add-on image directory so it can import them again at node startup.

```sh
dioramactl wasm deploy "$component" --name hello --kind deployment --port 8080 \
  --image localhost/wasi-http:dev --dry-run -o "$work/wasm"
gzip -c "$work/wasm/app.image.tar" > "$work/hello.tar.gz"
podman exec "$node" mkdir -p /var/lib/diorama/images/addons
for image in activation hello; do
  archive="/var/lib/diorama/images/addons/$image.tar.gz"
  podman cp "$work/$image.tar.gz" "$node:$archive"
  podman exec "$node" ctr -a /var/lib/diorama/containerd/state/containerd.sock -n k8s.io \
    images import --all-platforms "$archive"
done
kubectl apply -f workload.yaml
```

Create the route using the allocated Service IP and the cluster's CA. The CA command extracts only the public certificate from the current kubeconfig.

```sh
ip=$(kubectl -n http-activation get svc hello -o jsonpath='{.spec.clusterIP}')
printf '[{"path":"/hello","deployment":"hello","backend":"%s:8080","token_file":"/run/private/token"}]\n' "$ip" > "$work/routes.json"
openssl rand -hex 32 > "$work/token"
kubectl config view --minify --flatten --raw -o jsonpath='{.clusters[0].cluster.certificate-authority-data}' |
  openssl base64 -d -A > "$work/ca.crt"
kubectl -n http-activation create configmap activation-routes --from-file="$work/routes.json"
kubectl -n http-activation create configmap activation-ca --from-file="$work/ca.crt"
kubectl -n http-activation create secret generic activation-gateway-key --from-file="$work/token"
kubectl apply -f activation.yaml
kubectl -n http-activation rollout status deployment/activation
```

## Exercise a cold request

In a second terminal, watch the workload pods with `kubectl -n http-activation get pods -l app=hello -w`. Start the request when the list is empty.

```sh
{ printf 'Authorization: Bearer '; cat "$work/token"; } > "$work/hello.header"
curl --noproxy '*' -sS -H @"$work/hello.header" \
  -w '\nHTTP %{http_code}  TTFB %{time_starttransfer}s\n' http://127.0.0.1:18082/hello
```

Expect `200` and `Hello, WASI!` on that request. A second request while warm avoids pod startup. After the final response, allow 30 seconds for the scale patch and a few more seconds for pod removal. The shared activation pod stays running. Observe scaling decisions with `kubectl -n http-activation logs deployment/activation -c controller`.

## Run the acceptance tests

The suite creates a disposable Diorama node and private credentials, installs the gateway and controller, and exercises two real WASI Deployments. Use a local node image that includes the HTTP shim, CoreDNS, pause and BusyBox. From this directory, build the Linux activation binary for the node as above, then run the following commands with the matching node image and binary.

```sh
rustup target add wasm32-wasip3
cargo build --locked --release --target wasm32-wasip3 --target-dir target --manifest-path tests/guest/Cargo.toml
ENGINE=podman cargo run --locked --manifest-path ../fixtures/Cargo.toml -- e2e "$node_image" "$activation_binary" target/wasm32-wasip3/release/activation_test_guest.wasm
```

The suite checks private-route authentication at zero, shared startup for concurrent requests, a 35-second streaming response, a request during shutdown, failed-start recovery and cleanup. It also restarts the controller while the guest is warm and checks that it can resume serving the same pod and scale it to zero without further traffic. CI runs the same tests against the candidate Linux node and shim.
