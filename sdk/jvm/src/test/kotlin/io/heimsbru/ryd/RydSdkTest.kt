package io.heimsbru.ryd

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable
import uniffi.ryd_sdk.defaultClusterConfig
import uniffi.ryd_sdk.fullNodeClusterConfig
import uniffi.ryd_sdk.startCluster
import java.io.ByteArrayInputStream
import java.net.URI
import java.net.http.HttpClient
import java.net.http.HttpRequest
import java.net.http.HttpResponse
import java.nio.charset.StandardCharsets
import java.security.KeyFactory
import java.security.KeyStore
import java.security.cert.CertificateFactory
import java.security.spec.PKCS8EncodedKeySpec
import java.time.Duration
import java.util.Base64
import javax.net.ssl.KeyManagerFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory

class RydSdkTest {
    @Test
    fun startClusterServesTlsAndStopsIdempotently() {
        val cluster = startCluster(defaultClusterConfig())
        try {
            val apiServerUrl = cluster.apiServerUrl()
            assertTrue(
                apiServerUrl.startsWith("https://"),
                "Expected https:// apiServerUrl, got: $apiServerUrl",
            )
            assertTrue(
                cluster.kubeconfigYaml().contains(apiServerUrl),
                "Expected kubeconfigYaml to contain $apiServerUrl",
            )
            val caCertPem = cluster.caCertPem()
            assertTrue(
                caCertPem.contains("BEGIN CERTIFICATE"),
                "Expected caCertPem to contain BEGIN CERTIFICATE",
            )

            val certFactory = CertificateFactory.getInstance("X.509")
            val caCert = ByteArrayInputStream(caCertPem.toByteArray(StandardCharsets.UTF_8)).use {
                certFactory.generateCertificate(it)
            }
            val keyStore = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
                load(null, null)
                setCertificateEntry("ryd-ca", caCert)
            }
            val tmf = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply {
                init(keyStore)
            }
            val sslContext = SSLContext.getInstance("TLS").apply {
                init(null, tmf.trustManagers, null)
            }

            val client = HttpClient.newBuilder()
                .sslContext(sslContext)
                .build()
            val request = HttpRequest.newBuilder()
                .uri(URI.create("$apiServerUrl/readyz"))
                .GET()
                .build()
            val response = client.send(request, HttpResponse.BodyHandlers.ofString())
            assertEquals(
                200,
                response.statusCode(),
                "Expected 200 from /readyz over TLS, got ${response.statusCode()} (${response.body()})",
            )
        } finally {
            cluster.stop()
            cluster.stop()
        }
    }

    @Test
    @EnabledIfEnvironmentVariable(named = "RYD_SDK_RUN_FULL_NODE_TEST", matches = "1")
    fun fullNodeRunsBusyboxPod() {
        val cluster = startCluster(fullNodeClusterConfig())
        try {
            val apiServerUrl = cluster.apiServerUrl()
            val sslContext = buildMutualTlsSslContext(cluster.caCertPem(), cluster.kubeconfigYaml())
            val client = HttpClient.newBuilder()
                .sslContext(sslContext)
                .connectTimeout(Duration.ofSeconds(10))
                .build()

            val podManifest = """
                {
                  "apiVersion": "v1",
                  "kind": "Pod",
                  "metadata": {
                    "name": "busybox-sdk-test",
                    "namespace": "default"
                  },
                  "spec": {
                    "restartPolicy": "Never",
                    "containers": [
                      {
                        "name": "busybox",
                        "image": "busybox:1.36",
                        "command": ["sh", "-c", "echo hello-from-ryd && sleep 2"]
                      }
                    ]
                  }
                }
            """.trimIndent()

            val createRequest = HttpRequest.newBuilder()
                .uri(URI.create("$apiServerUrl/api/v1/namespaces/default/pods"))
                .header("Content-Type", "application/json")
                .POST(HttpRequest.BodyPublishers.ofString(podManifest))
                .build()
            val createResponse = client.send(createRequest, HttpResponse.BodyHandlers.ofString())
            assertTrue(
                createResponse.statusCode() in 200..201,
                "Expected 200/201 creating pod, got ${createResponse.statusCode()} (${createResponse.body()})",
            )

            val phaseRegex = Regex(""""phase"\s*:\s*"(Running|Succeeded)"""")
            val deadlineNanos = System.nanoTime() + Duration.ofSeconds(120).toNanos()
            var lastBody = ""
            var observedPhase: String? = null

            while (System.nanoTime() < deadlineNanos) {
                val getRequest = HttpRequest.newBuilder()
                    .uri(URI.create("$apiServerUrl/api/v1/namespaces/default/pods/busybox-sdk-test"))
                    .GET()
                    .build()
                val getResponse = client.send(getRequest, HttpResponse.BodyHandlers.ofString())
                assertEquals(
                    200,
                    getResponse.statusCode(),
                    "Expected 200 polling pod, got ${getResponse.statusCode()} (${getResponse.body()})",
                )
                lastBody = getResponse.body()
                val match = phaseRegex.find(lastBody)
                if (match != null) {
                    observedPhase = match.groupValues[1]
                    break
                }
                Thread.sleep(500)
            }

            assertTrue(
                observedPhase == "Running" || observedPhase == "Succeeded",
                "Timed out waiting for busybox-sdk-test to reach Running or Succeeded; last body:\n$lastBody",
            )
            println("Observed busybox-sdk-test phase=$observedPhase")
        } finally {
            cluster.stop()
        }
    }

    private fun buildMutualTlsSslContext(caCertPem: String, kubeconfigYaml: String): SSLContext {
        val certFactory = CertificateFactory.getInstance("X.509")
        val caCert = ByteArrayInputStream(caCertPem.toByteArray(StandardCharsets.UTF_8)).use {
            certFactory.generateCertificate(it)
        }
        val trustStore = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
            load(null, null)
            setCertificateEntry("ryd-ca", caCert)
        }
        val tmf = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply {
            init(trustStore)
        }

        val clientCertPem = decodeKubeconfigField(kubeconfigYaml, "client-certificate-data")
        val clientKeyPemText = String(decodeKubeconfigField(kubeconfigYaml, "client-key-data"), StandardCharsets.UTF_8)
        val clientCert = ByteArrayInputStream(clientCertPem).use {
            certFactory.generateCertificate(it)
        }
        val keyDer = decodePemBody(clientKeyPemText)
        val pkcs8Der = if (clientKeyPemText.contains("BEGIN RSA PRIVATE KEY")) {
            wrapPkcs1InPkcs8(keyDer)
        } else {
            keyDer
        }
        val privateKey = KeyFactory.getInstance("RSA").generatePrivate(PKCS8EncodedKeySpec(pkcs8Der))

        val emptyPassword = CharArray(0)
        val identityStore = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
            load(null, null)
            setKeyEntry("admin", privateKey, emptyPassword, arrayOf(clientCert))
        }
        val kmf = KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm()).apply {
            init(identityStore, emptyPassword)
        }

        return SSLContext.getInstance("TLS").apply {
            init(kmf.keyManagers, tmf.trustManagers, null)
        }
    }

    private fun decodeKubeconfigField(kubeconfigYaml: String, key: String): ByteArray {
        val match = Regex("""$key:\s*(\S+)""").find(kubeconfigYaml)
            ?: error("Missing $key in kubeconfig")
        return Base64.getDecoder().decode(match.groupValues[1])
    }

    private fun decodePemBody(pem: String): ByteArray {
        val base64 = pem
            .lineSequence()
            .filter { line -> !line.startsWith("-----") && line.isNotBlank() }
            .joinToString("")
        return Base64.getDecoder().decode(base64)
    }

    private fun wrapPkcs1InPkcs8(pkcs1Der: ByteArray): ByteArray {
        // PKCS#8 PrivateKeyInfo:
        // SEQUENCE { INTEGER 0, SEQUENCE { OID 1.2.840.113549.1.1.1, NULL }, OCTET STRING pkcs1Der }
        val versionAndAlgId = byteArrayOf(
            0x02, 0x01, 0x00,
            0x30, 0x0D,
            0x06, 0x09, 0x2A, 0x86.toByte(), 0x48, 0x86.toByte(), 0xF7.toByte(), 0x0D, 0x01, 0x01, 0x01,
            0x05, 0x00,
        )
        val octetString = byteArrayOf(0x04) + encodeDerLength(pkcs1Der.size) + pkcs1Der
        val inner = versionAndAlgId + octetString
        return byteArrayOf(0x30) + encodeDerLength(inner.size) + inner
    }

    private fun encodeDerLength(len: Int): ByteArray = when {
        len < 0x80 -> byteArrayOf(len.toByte())
        len <= 0xFF -> byteArrayOf(0x81.toByte(), len.toByte())
        else -> byteArrayOf(0x82.toByte(), (len shr 8).toByte(), len.toByte())
    }
}
