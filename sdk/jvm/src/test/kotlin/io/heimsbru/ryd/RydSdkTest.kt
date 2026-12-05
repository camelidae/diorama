package io.heimsbru.ryd

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import uniffi.ryd_sdk.defaultClusterConfig
import uniffi.ryd_sdk.startCluster
import java.io.ByteArrayInputStream
import java.net.URI
import java.net.http.HttpClient
import java.net.http.HttpRequest
import java.net.http.HttpResponse
import java.nio.charset.StandardCharsets
import java.security.KeyStore
import java.security.cert.CertificateFactory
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
}
