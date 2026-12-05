# `ryd-sdk` (JVM / Kotlin)

UniFFI-backed JVM/Kotlin bindings for the `ryd` embedded Kubernetes cluster (`crates/ryd-sdk`).

## Coordinates

- Group: `io.heimsbru`
- Artifact: `ryd-sdk`
- Repository: `https://maven.pkg.github.com/heimsbru/ryd`

## Usage

```kotlin
import uniffi.ryd_sdk.defaultClusterConfig
import uniffi.ryd_sdk.startCluster

fun main() {
    val cluster = startCluster(defaultClusterConfig())
    try {
        println("API server: ${cluster.apiServerUrl()}")
        println(cluster.kubeconfigYaml())
    } finally {
        cluster.stop()
    }
}
```

## Local Binding Generation

Build the native library and generate Kotlin sources into `sdk/jvm/src/generated/kotlin`:

```sh
cargo build --release -p ryd-sdk
mkdir -p sdk/jvm/src/main/resources/darwin-aarch64
cp target/release/libryd_sdk.dylib sdk/jvm/src/main/resources/darwin-aarch64/
cargo run --locked -p ryd-sdk --bin uniffi-bindgen -- \
  generate --library target/release/libryd_sdk.dylib \
  --language kotlin \
  --out-dir sdk/jvm/src/generated/kotlin
```

For Linux x86_64/aarch64, place `libryd_sdk.so` under `sdk/jvm/src/main/resources/linux-x86-64/` or `linux-aarch64/`.

## Publishing

Automated releases run via `.github/workflows/sdk-publish.yml` on `sdk-v*` tags and `workflow_dispatch`.
