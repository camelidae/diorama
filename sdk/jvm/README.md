# `ryd-sdk` (JVM / Kotlin)

UniFFI-backed JVM/Kotlin bindings for the `ryd` embedded Kubernetes cluster (`crates/ryd-sdk`).

## Coordinates

- Group: `io.heimsbru`
- Artifact: `ryd-sdk`
- Repository: `https://maven.pkg.github.com/heimsbru/ryd`

The base JAR (`io.heimsbru:ryd-sdk:<ver>`) contains only the Kotlin/UniFFI bindings and the pure-Java `zstd` native loader. Add the platform-classified JAR matching your target OS/architecture so the compressed native library (`libryd_sdk.so` / `libryd_sdk.dylib`) is available on the classpath:

```kotlin
dependencies {
    implementation("io.heimsbru:ryd-sdk:<ver>")
    runtimeOnly("io.heimsbru:ryd-sdk:<ver>:macos-aarch64") // or :linux-x86_64, :linux-aarch64
}
```

Available classifiers:
- `linux-x86_64`
- `linux-aarch64`
- `macos-aarch64`

## Usage

```kotlin
import io.heimsbru.ryd.RydSdk

fun main() {
    val cluster = RydSdk.startCluster(RydSdk.defaultClusterConfig())
    try {
        println("API server: ${cluster.apiServerUrl()}")
        println(cluster.kubeconfigYaml())
    } finally {
        cluster.stop()
    }
}
```

`RydSdk` calls `NativeLoader.ensureLoaded()`, which extracts `/ryd-native/<platform>/<libname>.zst` to `~/.cache/ryd/native/<sha256>/<libname>` (overridable via `RYD_CACHE_DIR`), verifies the optional `.sha256` checksum, and prepends the cache directory to `jna.library.path`.

## Local Binding Generation & Staging

Build the stripped `dist` native library, compress with `zstd -19`, stage into `sdk/jvm/build/native/<platform>/`, and generate Kotlin sources into `sdk/jvm/src/generated/kotlin`:

```sh
cargo build --locked --profile dist -p ryd-sdk
mkdir -p sdk/jvm/build/native/macos-aarch64
zstd -19 -f target/dist/libryd_sdk.dylib -o sdk/jvm/build/native/macos-aarch64/libryd_sdk.dylib.zst
(cd target/dist && shasum -a 256 libryd_sdk.dylib) > sdk/jvm/build/native/macos-aarch64/libryd_sdk.dylib.sha256
cargo run --locked -p ryd-sdk --bin uniffi-bindgen -- \
  generate --library target/dist/libryd_sdk.dylib \
  --language kotlin \
  --out-dir sdk/jvm/src/generated/kotlin
```

For Linux `x86_64` / `aarch64`, stage `libryd_sdk.so.zst` and `libryd_sdk.so.sha256` under `sdk/jvm/build/native/linux-x86_64/` or `sdk/jvm/build/native/linux-aarch64/`.

## Publishing

Automated releases run via `.github/workflows/sdk-publish.yml` on `sdk-v*` tags and `workflow_dispatch`.
