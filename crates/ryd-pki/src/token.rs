use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::prelude::*;
use rcgen::{KeyPair, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x509_parser::prelude::*;

use crate::PkiError;

/// Default finite lifetime for cluster join tokens (1 hour).
pub const DEFAULT_JOIN_TOKEN_TTL_SECS: u64 = 3600;
/// Minimum decoded byte length required for an embedded join token secret.
const MIN_TOKEN_SECRET_BYTES: usize = 16;

/// Node role encoded in a k0s-style cluster join token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JoinRole {
    Controller,
    Worker,
}

impl JoinRole {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::Worker => "worker",
        }
    }
}

impl fmt::Display for JoinRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JoinRole {
    type Err = PkiError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "controller" => Ok(Self::Controller),
            "worker" => Ok(Self::Worker),
            _ => Err(PkiError::InvalidToken),
        }
    }
}

/// Computes lowercase hex SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn random_bytes<const N: usize>() -> Result<[u8; N], PkiError> {
    let mut buf = [0u8; N];
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")?;
        f.read_exact(&mut buf)?;
        Ok(buf)
    }
    #[cfg(not(unix))]
    {
        Err(PkiError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "CSPRNG unavailable on non-unix target",
        )))
    }
}

/// Cryptographically signed k0s-style join token containing the cluster CA,
/// discovery endpoints, role, high-entropy secret, finite expiration, and RSA-SHA256 signature.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinToken {
    pub role: JoinRole,
    pub api_endpoint: String,
    pub peer_addr: SocketAddr,
    pub ca_cert_pem: String,
    pub datastore_ca_cert_pem: String,
    pub token_id: String,
    #[serde(default)]
    pub token_secret: String,
    pub expires_at: Option<u64>,
    pub signature_b64: String,
}

impl fmt::Debug for JoinToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinToken")
            .field("role", &self.role)
            .field("api_endpoint", &self.api_endpoint)
            .field("peer_addr", &self.peer_addr)
            .field("token_id", &self.token_id)
            .field("token_secret", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("signature_b64", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl JoinToken {
    /// Creates and signs a join token using the cluster CA in `pki_dir`.
    /// When `ttl_secs` is `None`, defaults to [`DEFAULT_JOIN_TOKEN_TTL_SECS`].
    pub fn create_from_pki_dir(
        pki_dir: &Path,
        role: JoinRole,
        api_endpoint: String,
        peer_addr: SocketAddr,
        ttl_secs: Option<u64>,
    ) -> Result<Self, PkiError> {
        let ttl = ttl_secs.unwrap_or(DEFAULT_JOIN_TOKEN_TTL_SECS);
        if ttl == 0 {
            return Err(PkiError::InvalidToken);
        }

        let ca_cert_pem = std::fs::read_to_string(pki_dir.join("ca.crt"))?;
        let ca_key_pem = std::fs::read_to_string(pki_dir.join("ca.key"))?;
        let datastore_ca_cert_pem = std::fs::read_to_string(pki_dir.join("datastore-ca.crt"))?;

        let id_bytes: [u8; 6] = random_bytes()?;
        let mut token_id = String::with_capacity(id_bytes.len() * 2);
        for b in id_bytes {
            let _ = write!(token_id, "{b:02x}");
        }
        let secret_bytes: [u8; MIN_TOKEN_SECRET_BYTES] = random_bytes()?;
        let token_secret = base64url_encode(&secret_bytes);

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let expires_at = Some(now_secs.saturating_add(ttl));

        let mut token = Self {
            role,
            api_endpoint,
            peer_addr,
            ca_cert_pem,
            datastore_ca_cert_pem,
            token_id,
            token_secret,
            expires_at,
            signature_b64: String::new(),
        };
        let payload = token.signing_payload();
        let sig = sign_with_rsa_key(&ca_key_pem, payload.as_bytes())?;
        token.signature_b64 = base64url_encode(&sig);
        Ok(token)
    }

    fn signing_payload(&self) -> String {
        format!(
            "ryd-join-v2|{}|{}|{}|{}|{}|{}|{}|{}",
            self.role.as_str(),
            self.api_endpoint,
            self.peer_addr,
            self.token_id,
            self.expires_at.unwrap_or(0),
            self.token_secret,
            sha256_hex(self.ca_cert_pem.as_bytes()),
            sha256_hex(self.datastore_ca_cert_pem.as_bytes()),
        )
    }

    /// Encodes the token as a single-line base64url string (matching `k0s token create` UX).
    pub fn encode(&self) -> Result<String, PkiError> {
        let json_bytes = serde_json::to_vec(self).map_err(|_| PkiError::InvalidToken)?;
        Ok(base64url_encode(&json_bytes))
    }

    /// Decodes a base64url join token and verifies its cryptographic signature, secret, and expiration.
    pub fn decode(encoded: &str) -> Result<Self, PkiError> {
        let raw = base64url_decode(encoded.trim())?;
        let token: Self = serde_json::from_slice(&raw).map_err(|_| PkiError::InvalidToken)?;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        token.verify(None, now_secs)?;
        Ok(token)
    }

    /// Verifies the token's signature against its embedded CA (and optional expected CA),
    /// embedded secret, and finite expiry.
    pub fn verify(
        &self,
        expected_ca_cert_pem: Option<&str>,
        now_secs: u64,
    ) -> Result<(), PkiError> {
        if let Some(expected) = expected_ca_cert_pem
            && self.ca_cert_pem.trim() != expected.trim()
        {
            return Err(PkiError::InvalidCert);
        }
        let exp = self.expires_at.ok_or(PkiError::InvalidToken)?;
        if now_secs > exp {
            return Err(PkiError::InvalidToken);
        }
        let decoded_secret = base64url_decode(&self.token_secret)?;
        if decoded_secret.len() < MIN_TOKEN_SECRET_BYTES {
            return Err(PkiError::InvalidToken);
        }
        let sig = base64url_decode(&self.signature_b64)?;
        let payload = self.signing_payload();
        verify_rsa_signature_with_cert(&self.ca_cert_pem, &sig, payload.as_bytes())
    }

    /// Returns the Kubernetes Secret name (`bootstrap-token-<token_id>`) in `kube-system`.
    #[must_use]
    pub fn secret_name(&self) -> String {
        format!("bootstrap-token-{}", self.token_id)
    }

    /// Materializes a Kubernetes `v1/Secret` (`type: bootstrap.kubernetes.io/token`) in `kube-system`.
    #[must_use]
    pub fn to_bootstrap_secret_json(&self) -> serde_json::Value {
        let mut data = serde_json::Map::new();
        data.insert(
            "token-id".to_string(),
            serde_json::Value::String(BASE64_STANDARD.encode(self.token_id.as_bytes())),
        );
        data.insert(
            "token-secret-sha256".to_string(),
            serde_json::Value::String(
                BASE64_STANDARD.encode(sha256_hex(self.token_secret.as_bytes()).as_bytes()),
            ),
        );
        data.insert(
            "usage-bootstrap-authentication".to_string(),
            serde_json::Value::String(BASE64_STANDARD.encode(b"true")),
        );
        data.insert(
            "usage-ryd-role".to_string(),
            serde_json::Value::String(BASE64_STANDARD.encode(self.role.as_str().as_bytes())),
        );
        if let Some(exp) = self.expires_at {
            data.insert(
                "expiration".to_string(),
                serde_json::Value::String(BASE64_STANDARD.encode(exp.to_string().as_bytes())),
            );
        }
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "type": "bootstrap.kubernetes.io/token",
            "metadata": {
                "name": self.secret_name(),
                "namespace": "kube-system"
            },
            "data": data
        })
    }

    /// Parses a `BootstrapTokenRecord` from a `bootstrap.kubernetes.io/token` Secret JSON object.
    #[must_use]
    pub fn from_bootstrap_secret_json(secret: &serde_json::Value) -> Option<BootstrapTokenRecord> {
        if secret.get("type")?.as_str()? != "bootstrap.kubernetes.io/token" {
            return None;
        }
        let data = secret.get("data")?.as_object()?;
        let token_id_b64 = data.get("token-id")?.as_str()?;
        let token_id = String::from_utf8(BASE64_STANDARD.decode(token_id_b64).ok()?).ok()?;
        let token_secret_sha256 = data
            .get("token-secret-sha256")
            .and_then(|v| v.as_str())
            .and_then(|b64| BASE64_STANDARD.decode(b64).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());
        let role = if let Some(role_b64) = data.get("usage-ryd-role").and_then(|v| v.as_str()) {
            let role_str = String::from_utf8(BASE64_STANDARD.decode(role_b64).ok()?).ok()?;
            JoinRole::from_str(&role_str).ok()?
        } else {
            JoinRole::Worker
        };
        let expires_at = data
            .get("expiration")
            .and_then(|v| v.as_str())
            .and_then(|b64| BASE64_STANDARD.decode(b64).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|s| s.parse::<u64>().ok());
        Some(BootstrapTokenRecord {
            token_id,
            token_secret_sha256,
            role,
            expires_at,
        })
    }
}

/// Metadata decoded from a `bootstrap.kubernetes.io/token` Secret in `kube-system`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapTokenRecord {
    pub token_id: String,
    #[serde(default)]
    pub token_secret_sha256: Option<String>,
    pub role: JoinRole,
    pub expires_at: Option<u64>,
}

/// Least-privilege cluster PKI, node leaf credentials, and Raft topology material returned when
/// a `controller` node joins. Does not export CA private keys (`ca.key`, `request-header-ca.key`,
/// `datastore-ca.key`); all leaf certificates are issued by the seed controller.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerJoinMaterial {
    pub assigned_node_id: u64,
    pub peers: BTreeMap<u64, SocketAddr>,
    pub ca_cert_pem: String,
    pub request_header_ca_cert_pem: String,
    pub datastore_ca_cert_pem: String,
    pub service_account_key_pem: String,
    pub node_credentials: BTreeMap<String, String>,
}

impl fmt::Debug for ControllerJoinMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControllerJoinMaterial")
            .field("assigned_node_id", &self.assigned_node_id)
            .field("peers", &self.peers)
            .field("service_account_key_pem", &"<redacted>")
            .field("node_credentials_count", &self.node_credentials.len())
            .finish_non_exhaustive()
    }
}

/// Signed node credentials returned when a `worker` node joins.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerJoinMaterial {
    #[serde(default = "default_worker_node_id")]
    pub assigned_node_id: u64,
    #[serde(default)]
    pub peer_addr: Option<SocketAddr>,
    pub api_endpoint: String,
    pub ca_cert_pem: String,
    pub kubelet_cert_pem: String,
    pub kubelet_key_pem: String,
    pub kube_proxy_cert_pem: String,
    pub kube_proxy_key_pem: String,
    pub datastore_ca_cert_pem: String,
    pub datastore_server_cert_pem: String,
    pub datastore_server_key_pem: String,
}

fn default_worker_node_id() -> u64 {
    2
}

impl fmt::Debug for WorkerJoinMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerJoinMaterial")
            .field("assigned_node_id", &self.assigned_node_id)
            .field("peer_addr", &self.peer_addr)
            .field("api_endpoint", &self.api_endpoint)
            .field("kubelet_key_pem", &"<redacted>")
            .field("kube_proxy_key_pem", &"<redacted>")
            .field("datastore_server_key_pem", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// Request sent by a joining node to the seed controller's `/cluster/join` H3 endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinRequest {
    pub token: JoinToken,
    pub node_name: String,
    pub node_ip: std::net::IpAddr,
    pub listen_peer_addr: Option<SocketAddr>,
}

/// Response returned by the seed controller's `/cluster/join` H3 endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinResponse {
    Controller(Box<ControllerJoinMaterial>),
    Worker(Box<WorkerJoinMaterial>),
    Rejected(String),
}

pub fn verify_rsa_signature_with_cert(
    cert_pem: &str,
    sig: &[u8],
    data: &[u8],
) -> Result<(), PkiError> {
    let parsed_pem = ::pem::parse(cert_pem).map_err(|_| PkiError::InvalidCert)?;
    let (_, cert) =
        X509Certificate::from_der(parsed_pem.contents()).map_err(|_| PkiError::InvalidCert)?;
    let alg_id = AlgorithmIdentifier {
        algorithm: x509_parser::oid_registry::OID_PKCS1_SHA256WITHRSA,
        parameters: None,
    };
    let bit_string = x509_parser::asn1_rs::BitString::new(0, sig);
    x509_parser::verify::verify_signature(cert.public_key(), &alg_id, &bit_string, data)
        .map_err(|_| PkiError::InvalidSignature)
}

#[must_use]
pub fn base64url_encode(data: &[u8]) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(data)
}

pub fn base64url_decode(data: &str) -> Result<Vec<u8>, PkiError> {
    BASE64_URL_SAFE_NO_PAD
        .decode(data)
        .map_err(|_| PkiError::InvalidToken)
}

pub fn sign_with_rsa_key(key_pem: &str, data: &[u8]) -> Result<Vec<u8>, PkiError> {
    let key_pair = KeyPair::from_pem(key_pem).map_err(PkiError::Rcgen)?;
    key_pair.sign(data).map_err(PkiError::Rcgen)
}

pub fn public_key_pem_from_private_key_pem(key_pem: &str) -> Result<String, PkiError> {
    let key_pair = KeyPair::from_pem(key_pem).map_err(PkiError::Rcgen)?;
    Ok(key_pair.public_key_pem())
}

pub fn verify_rsa_signature(pub_key_pem: &str, sig: &[u8], data: &[u8]) -> Result<(), PkiError> {
    let parsed_pem = ::pem::parse(pub_key_pem).map_err(|_| PkiError::InvalidKey)?;
    let (_, spki) =
        SubjectPublicKeyInfo::from_der(parsed_pem.contents()).map_err(|_| PkiError::InvalidKey)?;
    let alg_id = AlgorithmIdentifier {
        algorithm: x509_parser::oid_registry::OID_PKCS1_SHA256WITHRSA,
        parameters: None,
    };
    let bit_string = x509_parser::asn1_rs::BitString::new(0, sig);
    x509_parser::verify::verify_signature(&spki, &alg_id, &bit_string, data)
        .map_err(|_| PkiError::InvalidSignature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{PKCS_RSA_SHA256, RsaKeySize};

    #[test]
    fn test_rsa_token_helpers() {
        let key_pair = KeyPair::generate_rsa_for(&PKCS_RSA_SHA256, RsaKeySize::_2048).unwrap();
        let key_pem = key_pair.serialize_pem();
        let pub_pem = public_key_pem_from_private_key_pem(&key_pem).unwrap();

        let message = b"sample-kubernetes-jwt-claims";
        let sig = sign_with_rsa_key(&key_pem, message).unwrap();
        assert!(verify_rsa_signature(&pub_pem, &sig, message).is_ok());

        let encoded_sig = base64url_encode(&sig);
        let decoded_sig = base64url_decode(&encoded_sig).unwrap();
        assert_eq!(sig, decoded_sig);

        // Verification fails with tampered message
        assert!(verify_rsa_signature(&pub_pem, &sig, b"tampered").is_err());
    }

    #[test]
    fn test_join_token_defaults_finite_expiry_and_embedded_secret() {
        let dir = tempfile::tempdir().unwrap();
        let pki_dir = dir.path().join("pki");
        crate::cluster::ClusterPki::new(crate::cluster::ClusterPkiConfig::new(
            pki_dir.clone(),
            "seed-node".to_string(),
            "127.0.0.1".parse().unwrap(),
        ))
        .reconcile()
        .unwrap();

        let token = JoinToken::create_from_pki_dir(
            &pki_dir,
            JoinRole::Worker,
            "https://127.0.0.1:6443".to_string(),
            "127.0.0.1:2380".parse().unwrap(),
            None,
        )
        .unwrap();

        let exp = token
            .expires_at
            .expect("default token must have finite expiry");
        assert!(exp > 0);
        let decoded_secret = base64url_decode(&token.token_secret).unwrap();
        assert!(decoded_secret.len() >= MIN_TOKEN_SECRET_BYTES);

        let encoded = token.encode().unwrap();
        let decoded = JoinToken::decode(&encoded).unwrap();
        assert_eq!(decoded.token_id, token.token_id);

        // Zero TTL must be rejected.
        assert!(
            JoinToken::create_from_pki_dir(
                &pki_dir,
                JoinRole::Worker,
                "https://127.0.0.1:6443".to_string(),
                "127.0.0.1:2380".parse().unwrap(),
                Some(0),
            )
            .is_err()
        );

        // Expired token must be rejected.
        assert!(decoded.verify(None, exp + 1).is_err());

        // Token without expiry must be rejected.
        let mut never = decoded.clone();
        never.expires_at = None;
        assert!(never.verify(None, exp - 1).is_err());

        // Token with missing/tampered secret must be rejected.
        let mut no_secret = decoded.clone();
        no_secret.token_secret.clear();
        assert!(no_secret.verify(None, exp - 1).is_err());

        let mut tampered_secret = decoded;
        tampered_secret.token_secret = base64url_encode(&[0xAA; 16]);
        assert!(tampered_secret.verify(None, exp - 1).is_err());
    }

    #[test]
    fn test_controller_join_material_omits_ca_private_keys() {
        let dir = tempfile::tempdir().unwrap();
        let seed_pki = dir.path().join("seed-pki");
        crate::cluster::ClusterPki::new(crate::cluster::ClusterPkiConfig::new(
            seed_pki.clone(),
            "seed-node".to_string(),
            "127.0.0.1".parse().unwrap(),
        ))
        .reconcile()
        .unwrap();

        let peers = BTreeMap::from([(1, "127.0.0.1:2380".parse().unwrap())]);
        let material = crate::cluster::ClusterPki::export_controller_join_material(
            &seed_pki,
            2,
            peers,
            "ctrl-2",
            "127.0.0.1".parse().unwrap(),
        )
        .unwrap();

        let joined_pki = dir.path().join("joined-pki");
        crate::cluster::ClusterPki::install_controller_join_material(&joined_pki, &material)
            .unwrap();

        assert!(!joined_pki.join("ca.key").exists());
        assert!(!joined_pki.join("request-header-ca.key").exists());
        assert!(!joined_pki.join("datastore-ca.key").exists());
        assert!(joined_pki.join("ca.crt").exists());
        assert!(joined_pki.join("datastore-ca.crt").exists());
        assert!(joined_pki.join("service-account.key").exists());
        assert!(joined_pki.join("datastore-server.crt").exists());
        assert!(joined_pki.join("kube-apiserver.crt").exists());
    }
}
