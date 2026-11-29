// Parser fixtures for Semgrep, not compiled workspace source.
fn tls(client: Client) {
    // ruleid: ryd-invalid-tls-certificates
    client.danger_accept_invalid_certs(true);
    // ok: ryd-invalid-tls-certificates
    client.danger_accept_invalid_certs(false);
    // ruleid: ryd-invalid-tls-hostnames
    client.danger_accept_invalid_hostnames(true);
    // ok: ryd-invalid-tls-hostnames
    client.danger_accept_invalid_hostnames(false);
    // ruleid: ryd-native-tls-verification
    client.set_verify(openssl::ssl::SslVerifyMode::NONE);
    // ok: ryd-native-tls-verification
    client.set_verify(openssl::ssl::SslVerifyMode::PEER);
    // ruleid: ryd-native-tls-verification
    client.ssl_verify_peer(false);
    // ruleid: ryd-native-tls-verification
    client.ssl_verify_host(false);
    // ok: ryd-native-tls-verification
    client.ssl_verify_peer(true);
    // ok: ryd-native-tls-verification
    client.ssl_verify_host(true);
}

fn hashes(data: &[u8]) {
    // ruleid: ryd-weak-hash
    let _ = md5::compute(data);
    // ruleid: ryd-weak-hash
    let _ = md5::Md5::new();
    // ruleid: ryd-weak-hash
    let _ = sha1::Sha1::new();
    // ruleid: ryd-weak-hash
    let _ = sha1::Sha1::digest(data);
    // ok: ryd-weak-hash
    let _ = sha2::Sha256::digest(data);
}

fn commands(input: &str) {
    // ruleid: ryd-formatted-shell-command
    std::process::Command::new("sh").arg("-c").arg(format!("echo {}", input));
    // ruleid: ryd-formatted-shell-command
    std::process::Command::new("/bin/bash").arg("-c").arg(format!("echo {}", input));
    // ok: ryd-formatted-shell-command
    std::process::Command::new("echo").arg(input);
    // ok: ryd-formatted-shell-command
    std::process::Command::new("sh").arg("-c").arg("echo fixed");
}
