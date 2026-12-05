package io.heimsbru.ryd

import io.airlift.compress.zstd.ZstdInputStream
import uniffi.ryd_sdk.ClusterConfig
import uniffi.ryd_sdk.ClusterHandle
import java.io.File
import java.io.InputStream
import java.nio.charset.StandardCharsets
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.Locale

object NativeLoader {
    private data class PlatformInfo(
        val platform: String,
        val libName: String,
    )

    @Volatile
    private var loaded: Boolean = false

    @Synchronized
    fun ensureLoaded() {
        if (loaded) {
            return
        }

        val info = detectPlatform()
        if (info == null) {
            loaded = true
            return
        }

        val resourcePrefix = "/ryd-native/${info.platform}"
        val zstPath = "$resourcePrefix/${info.libName}.zst"
        val zstStream = NativeLoader::class.java.getResourceAsStream(zstPath)
        if (zstStream == null) {
            loaded = true
            return
        }

        val expectedSha256 = readOptionalSha256("$resourcePrefix/${info.libName}.sha256")
        val nativeCacheRoot = resolveCacheDir().resolve("native")

        val targetDir: Path = zstStream.use { rawStream ->
            if (expectedSha256 != null) {
                val dir = nativeCacheRoot.resolve(expectedSha256)
                val targetFile = dir.resolve(info.libName)
                if (!Files.isRegularFile(targetFile)) {
                    Files.createDirectories(dir)
                    val tmpFile = Files.createTempFile(dir, "${info.libName}.", ".tmp")
                    try {
                        val actualSha256 = decompressWithSha256(rawStream, tmpFile)
                        if (actualSha256 != expectedSha256) {
                            throw IllegalStateException(
                                "SHA-256 mismatch for $zstPath: expected $expectedSha256, got $actualSha256",
                            )
                        }
                        moveAtomically(tmpFile, targetFile)
                    } finally {
                        Files.deleteIfExists(tmpFile)
                    }
                }
                dir
            } else {
                Files.createDirectories(nativeCacheRoot)
                val tmpFile = Files.createTempFile(nativeCacheRoot, "${info.libName}.", ".tmp")
                try {
                    val actualSha256 = decompressWithSha256(rawStream, tmpFile)
                    val dir = nativeCacheRoot.resolve(actualSha256)
                    val targetFile = dir.resolve(info.libName)
                    if (!Files.isRegularFile(targetFile)) {
                        Files.createDirectories(dir)
                        moveAtomically(tmpFile, targetFile)
                    }
                    dir
                } finally {
                    Files.deleteIfExists(tmpFile)
                }
            }
        }

        prependJnaLibraryPath(targetDir.toAbsolutePath().toString())
        loaded = true
    }

    private fun detectPlatform(): PlatformInfo? {
        val osName = System.getProperty("os.name").orEmpty().lowercase(Locale.ROOT)
        val osArch = System.getProperty("os.arch").orEmpty().lowercase(Locale.ROOT)

        val arch = when (osArch) {
            "amd64", "x86_64" -> "x86_64"
            "aarch64", "arm64" -> "aarch64"
            else -> return null
        }

        return when {
            osName.contains("linux") -> PlatformInfo("linux-$arch", "libryd_sdk.so")
            (osName.contains("mac") || osName.contains("darwin")) && arch == "aarch64" ->
                PlatformInfo("macos-aarch64", "libryd_sdk.dylib")
            else -> null
        }
    }

    private fun resolveCacheDir(): Path {
        val envOverride = System.getenv("RYD_CACHE_DIR")?.trim()?.takeIf { it.isNotEmpty() }
        return if (envOverride != null) {
            Path.of(envOverride)
        } else {
            Path.of(System.getProperty("user.home"), ".cache", "ryd")
        }
    }

    private fun readOptionalSha256(resourcePath: String): String? {
        val stream = NativeLoader::class.java.getResourceAsStream(resourcePath) ?: return null
        val text = stream.use { String(it.readAllBytes(), StandardCharsets.UTF_8) }
        val token = text.trim().split(Regex("\\s+")).firstOrNull()?.lowercase(Locale.ROOT)
            ?: throw IllegalStateException("Empty SHA-256 resource at $resourcePath")
        require(token.matches(Regex("[0-9a-f]{64}"))) {
            "Invalid SHA-256 digest in $resourcePath: $token"
        }
        return token
    }

    private fun decompressWithSha256(compressedStream: InputStream, destination: Path): String {
        val digest = MessageDigest.getInstance("SHA-256")
        val buffer = ByteArray(64 * 1024)
        ZstdInputStream(compressedStream).use { zstd ->
            Files.newOutputStream(destination).use { out ->
                while (true) {
                    val read = zstd.read(buffer)
                    if (read < 0) break
                    digest.update(buffer, 0, read)
                    out.write(buffer, 0, read)
                }
            }
        }
        return digest.digest().joinToString("") { byte -> "%02x".format(byte) }
    }

    private fun moveAtomically(source: Path, target: Path) {
        try {
            Files.move(source, target, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        } catch (_: AtomicMoveNotSupportedException) {
            Files.move(source, target, StandardCopyOption.REPLACE_EXISTING)
        }
    }

    private fun prependJnaLibraryPath(dir: String) {
        val existing = System.getProperty("jna.library.path")
        if (existing.isNullOrBlank()) {
            System.setProperty("jna.library.path", dir)
        } else {
            val parts = existing.split(File.pathSeparator)
            if (dir !in parts) {
                System.setProperty("jna.library.path", "$dir${File.pathSeparator}$existing")
            }
        }
    }
}

object RydSdk {
    fun defaultClusterConfig(): ClusterConfig {
        NativeLoader.ensureLoaded()
        return uniffi.ryd_sdk.defaultClusterConfig()
    }

    fun fullNodeClusterConfig(): ClusterConfig {
        NativeLoader.ensureLoaded()
        return uniffi.ryd_sdk.fullNodeClusterConfig()
    }

    fun startCluster(config: ClusterConfig = defaultClusterConfig()): ClusterHandle {
        NativeLoader.ensureLoaded()
        return uniffi.ryd_sdk.startCluster(config)
    }
}
