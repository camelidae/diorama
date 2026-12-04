//! Full-duplex HTTP/3 over QUIC transport for `ryd-datastore` powered by `tokio-quiche`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use boring::ssl::{SslContextBuilder, SslFiletype, SslMethod, SslVerifyMode};
use boring::x509::X509;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use ryd_pki::cluster::ClusterPki;
use ryd_pki::token::{JoinRequest, JoinResponse, JoinRole};
use ryd_pki::x509_parser::prelude::*;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio_quiche::http3::driver::{
    ClientH3Event, H3Event, InboundFrame, InboundFrameStream, IncomingH3Headers, NewClientRequest,
    OutboundFrame, OutboundFrameSender, ServerH3Event,
};
use tokio_quiche::http3::settings::Http3Settings;
use tokio_quiche::metrics::DefaultMetrics;
use tokio_quiche::quic::{ConnectionHook, HandshakeInfo, QuicheConnection};
use tokio_quiche::quiche::h3::{Header, NameValue};
use tokio_quiche::settings::{CertificateKind, Hooks, QuicSettings, TlsCertificatePaths};
use tokio_quiche::socket::Socket;
use tokio_quiche::{
    ApplicationOverQuic, ClientH3Driver, ConnectionParams, QuicResult, ServerH3Driver, listen,
};

use crate::engine::DatastoreEngine;
use crate::error::DatastoreError;
use crate::model::{RemoteKvRequest, RemoteKvResponse, WatchReceiver};
use crate::raft::{FrameDecoder, ProposalOutcome, RaftMessage, encode_frame};

const RAFT_STREAM_PATH: &[u8] = b"/ryd.datastore.v1/raft";
const JOIN_PATH: &[u8] = b"/ryd.datastore.v1/join";
const KV_RPC_PATH: &[u8] = b"/ryd.datastore.v1/kv";
const NODE_ID_HEADER: &[u8] = b"x-ryd-node-id";
const MAX_JOIN_BODY_BYTES: usize = 512 * 1024;
const MAX_KV_RPC_BYTES: usize = 16 * 1024 * 1024;

fn base_quic_settings(verify_peer: bool) -> QuicSettings {
    let mut settings = QuicSettings::default();
    settings.max_idle_timeout = Some(Duration::from_secs(30));
    settings.max_recv_udp_payload_size = 1400;
    settings.max_send_udp_payload_size = 1400;
    settings.disable_client_ip_validation = true;
    settings.verify_peer = verify_peer;
    settings
}

fn server_quic_settings() -> QuicSettings {
    base_quic_settings(true)
}

fn client_quic_settings(verify_peer: bool) -> QuicSettings {
    base_quic_settings(verify_peer)
}

#[derive(Clone, Debug)]
struct VerifiedPeerIdentity {
    allow_server_auth: bool,
    allow_client_auth: bool,
}

impl VerifiedPeerIdentity {
    fn from_der(der: &[u8]) -> Result<Self, String> {
        let (_, cert) =
            X509Certificate::from_der(der).map_err(|err| format!("invalid peer cert: {err}"))?;
        if let Ok(Some(bc)) = cert.basic_constraints()
            && bc.value.ca
        {
            return Err("CA certificate cannot be used as peer identity".into());
        }
        let (allow_server_auth, allow_client_auth) = match cert.extended_key_usage() {
            Ok(Some(eku)) => (
                eku.value.server_auth || eku.value.any,
                eku.value.client_auth || eku.value.any,
            ),
            Ok(None) => (true, true),
            Err(err) => return Err(format!("invalid peer EKU: {err}")),
        };
        Ok(Self {
            allow_server_auth,
            allow_client_auth,
        })
    }

    fn is_authorized_for_kv(&self) -> bool {
        self.allow_client_auth
    }

    fn is_authorized_for_raft(&self) -> bool {
        self.allow_server_auth && self.allow_client_auth
    }
}

struct DatastoreJoinCaHook {
    ca_certs: Vec<X509>,
}

impl ConnectionHook for DatastoreJoinCaHook {
    fn create_custom_ssl_context_builder(
        &self,
        _settings: TlsCertificatePaths<'_>,
    ) -> Option<SslContextBuilder> {
        let mut builder = SslContextBuilder::new(SslMethod::tls()).ok()?;
        let store = builder.cert_store_mut();
        for cert in &self.ca_certs {
            store.add_cert(cert.clone()).ok()?;
        }
        builder.set_verify(SslVerifyMode::PEER);
        Some(builder)
    }
}

struct DatastoreMtlsHook {
    ca_file: PathBuf,
    is_server: bool,
}

impl ConnectionHook for DatastoreMtlsHook {
    fn create_custom_ssl_context_builder(
        &self,
        settings: TlsCertificatePaths<'_>,
    ) -> Option<SslContextBuilder> {
        let mut builder = SslContextBuilder::new(SslMethod::tls()).ok()?;
        builder.set_certificate_chain_file(settings.cert).ok()?;
        builder
            .set_private_key_file(settings.private_key, SslFiletype::PEM)
            .ok()?;
        builder.set_ca_file(&self.ca_file).ok()?;
        if self.is_server {
            let ca_pem = std::fs::read(&self.ca_file).ok()?;
            let ca_certs = X509::stack_from_pem(&ca_pem).ok()?;
            for ca_cert in ca_certs {
                builder.add_client_ca(&ca_cert).ok()?;
            }
        }
        builder.set_verify(SslVerifyMode::PEER);
        Some(builder)
    }
}

struct DatastoreH3App {
    inner: ServerH3Driver,
    peer_identity_tx: Option<oneshot::Sender<Option<VerifiedPeerIdentity>>>,
}

impl ApplicationOverQuic for DatastoreH3App {
    fn on_conn_established(
        &mut self,
        qconn: &mut QuicheConnection,
        handshake_info: &HandshakeInfo,
    ) -> QuicResult<()> {
        let peer_identity = match qconn.peer_cert() {
            Some(der) => Some(
                VerifiedPeerIdentity::from_der(der)
                    .map_err(|err| format!("peer certificate rejected: {err}"))?,
            ),
            None => None,
        };
        if let Some(tx) = self.peer_identity_tx.take() {
            let _ = tx.send(peer_identity);
        }
        self.inner.on_conn_established(qconn, handshake_info)
    }

    fn should_act(&self) -> bool {
        self.inner.should_act()
    }

    fn wait_for_data(
        &mut self,
        qconn: &mut QuicheConnection,
    ) -> impl std::future::Future<Output = QuicResult<()>> + Send {
        self.inner.wait_for_data(qconn)
    }

    fn process_reads(&mut self, qconn: &mut QuicheConnection) -> QuicResult<()> {
        self.inner.process_reads(qconn)
    }

    fn process_writes(&mut self, qconn: &mut QuicheConnection) -> QuicResult<()> {
        self.inner.process_writes(qconn)
    }

    fn on_conn_close<M: tokio_quiche::metrics::Metrics>(
        &mut self,
        qconn: &mut QuicheConnection,
        metrics: &M,
        connection_result: &QuicResult<()>,
    ) {
        self.inner.on_conn_close(qconn, metrics, connection_result);
    }
}

fn resolve_server_ca_file(
    engine: &DatastoreEngine,
    cert_file: &Path,
) -> Result<PathBuf, DatastoreError> {
    let candidate = engine
        .config()
        .ca_file
        .clone()
        .or_else(|| cert_file.parent().map(|dir| dir.join("datastore-ca.crt")))
        .ok_or_else(|| {
            DatastoreError::AuthenticationConfig(
                "missing datastore CA file for peer mTLS listener".into(),
            )
        })?;
    validate_ca_file(&candidate)?;
    Ok(candidate)
}

fn validate_ca_file(ca_file: &Path) -> Result<(), DatastoreError> {
    let bytes = std::fs::read(ca_file).map_err(|err| {
        DatastoreError::AuthenticationConfig(format!(
            "failed to read datastore CA at {}: {err}",
            ca_file.display()
        ))
    })?;
    let certs = X509::stack_from_pem(&bytes).map_err(|err| {
        DatastoreError::AuthenticationConfig(format!(
            "invalid datastore CA PEM at {}: {err}",
            ca_file.display()
        ))
    })?;
    if certs.is_empty() {
        return Err(DatastoreError::AuthenticationConfig(format!(
            "datastore CA at {} contained no certificates",
            ca_file.display()
        )));
    }
    Ok(())
}

fn build_client_hooks(
    explicit_ca: Option<&Path>,
    cert_file: Option<&Path>,
) -> (QuicSettings, Hooks) {
    let ca_candidate = explicit_ca.map(Path::to_path_buf).or_else(|| {
        cert_file
            .and_then(|p| p.parent())
            .map(|dir| dir.join("datastore-ca.crt"))
    });
    if let (Some(ca), Some(_)) = (ca_candidate.as_ref(), cert_file)
        && validate_ca_file(ca).is_ok()
    {
        return (
            client_quic_settings(true),
            Hooks {
                connection_hook: Some(Arc::new(DatastoreMtlsHook {
                    ca_file: ca.clone(),
                    is_server: false,
                })),
            },
        );
    }
    (client_quic_settings(false), Hooks::default())
}

fn client_bind_addr(peer_addr: SocketAddr) -> SocketAddr {
    match peer_addr {
        SocketAddr::V4(v4) if v4.ip().is_loopback() => {
            SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0)
        },
        SocketAddr::V4(_) => {
            SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0)
        },
        SocketAddr::V6(v6) if v6.ip().is_loopback() => {
            SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 0)
        },
        SocketAddr::V6(_) => {
            SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0)
        },
    }
}

pub async fn start_quic_server(
    listen_addr: SocketAddr,
    cert_file: PathBuf,
    key_file: PathBuf,
    engine: DatastoreEngine,
) -> Result<SocketAddr, DatastoreError> {
    let (local_addr, _handle) =
        start_quic_server_with_handle(listen_addr, cert_file, key_file, engine).await?;
    Ok(local_addr)
}

pub(crate) async fn start_quic_server_with_handle(
    listen_addr: SocketAddr,
    cert_file: PathBuf,
    key_file: PathBuf,
    engine: DatastoreEngine,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), DatastoreError> {
    let udp = match UdpSocket::bind(listen_addr).await {
        Ok(sock) => sock,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            let fallback = SocketAddr::new(listen_addr.ip(), 0);
            UdpSocket::bind(fallback).await?
        },
        Err(err) => return Err(DatastoreError::Io(err)),
    };
    let local_addr = udp.local_addr()?;

    let ca_file = resolve_server_ca_file(&engine, &cert_file)?;
    let cert_str = cert_file.to_string_lossy().into_owned();
    let key_str = key_file.to_string_lossy().into_owned();
    let tls_cert = TlsCertificatePaths {
        cert: &cert_str,
        private_key: &key_str,
        kind: CertificateKind::X509,
    };
    let hooks = Hooks {
        connection_hook: Some(Arc::new(DatastoreMtlsHook {
            ca_file,
            is_server: true,
        })),
    };
    let params = ConnectionParams::new_server(server_quic_settings(), tls_cert, hooks);
    let mut listeners = listen([udp], params, DefaultMetrics)?;
    let mut accept_stream = listeners.remove(0);

    let handle = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Some(Ok(conn)) = accept_stream.next().await {
            let (driver, controller) = ServerH3Driver::new(Http3Settings::default());
            let (peer_identity_tx, peer_identity_rx) = oneshot::channel();
            let app = DatastoreH3App {
                inner: driver,
                peer_identity_tx: Some(peer_identity_tx),
            };
            let quic_conn = conn.start(app);
            connections.spawn(handle_server_connection(
                engine.clone(),
                local_addr,
                controller,
                peer_identity_rx,
                quic_conn,
            ));
        }
    });

    Ok((local_addr, handle))
}

async fn handle_server_connection<T: Send + 'static>(
    engine: DatastoreEngine,
    local_addr: SocketAddr,
    mut controller: tokio_quiche::ServerH3Controller,
    peer_identity_rx: oneshot::Receiver<Option<VerifiedPeerIdentity>>,
    quic_conn: T,
) {
    let _keep_alive = quic_conn;
    let Ok(peer_identity) = peer_identity_rx.await else {
        return;
    };
    let mut streams = tokio::task::JoinSet::new();
    while let Some(event) = controller.event_receiver_mut().recv().await {
        if let ServerH3Event::Headers {
            incoming_headers, ..
        } = event
        {
            streams.spawn(handle_server_stream(
                engine.clone(),
                local_addr,
                peer_identity.clone(),
                incoming_headers,
            ));
        }
    }
}

async fn send_error_status(mut send: OutboundFrameSender, status: &[u8], body: &'static [u8]) {
    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", status)],
            None,
        ))
        .await
        .is_ok()
    {
        let _ = send
            .send(OutboundFrame::Body(Bytes::from_static(body), true))
            .await;
    }
}

async fn handle_server_stream(
    engine: DatastoreEngine,
    local_addr: SocketAddr,
    peer_identity: Option<VerifiedPeerIdentity>,
    incoming: IncomingH3Headers,
) {
    let IncomingH3Headers {
        headers,
        mut send,
        recv,
        ..
    } = incoming;

    let path = headers
        .iter()
        .find(|h| h.name() == b":path")
        .map(NameValue::value);
    if path == Some(JOIN_PATH) {
        handle_join_stream(engine, local_addr, send, recv).await;
        return;
    }
    if path == Some(KV_RPC_PATH) {
        let Some(identity) = peer_identity.as_ref() else {
            send_error_status(send, b"401", b"client certificate required").await;
            return;
        };
        if !identity.is_authorized_for_kv() {
            send_error_status(send, b"403", b"peer certificate not authorized for kv").await;
            return;
        }
        handle_kv_rpc_stream(engine, send, recv).await;
        return;
    }
    if path != Some(RAFT_STREAM_PATH) {
        if peer_identity.is_none() {
            send_error_status(send, b"401", b"client certificate required").await;
        } else {
            send_error_status(send, b"404", b"unknown datastore path").await;
        }
        return;
    }

    let Some(identity) = peer_identity.as_ref() else {
        send_error_status(send, b"401", b"client certificate required").await;
        return;
    };
    if !identity.is_authorized_for_raft() {
        send_error_status(send, b"403", b"peer certificate not authorized for raft").await;
        return;
    }

    let peer_id = headers
        .iter()
        .find(|h| h.name().eq_ignore_ascii_case(NODE_ID_HEADER))
        .and_then(|h| std::str::from_utf8(h.value()).ok())
        .and_then(|v| v.parse::<u64>().ok());

    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }

    run_full_duplex_stream(engine, peer_id, send, recv).await;
}

async fn handle_join_stream(
    engine: DatastoreEngine,
    local_addr: SocketAddr,
    mut send: OutboundFrameSender,
    mut recv: InboundFrameStream,
) {
    let mut body = Vec::new();
    while let Some(frame) = recv.recv().await {
        if let InboundFrame::Body(chunk, fin) = frame {
            if body.len().saturating_add(chunk.len()) > MAX_JOIN_BODY_BYTES {
                return;
            }
            body.extend_from_slice(&chunk);
            if fin {
                break;
            }
        }
    }

    let response = match serde_json::from_slice::<JoinRequest>(&body) {
        Ok(req) => evaluate_join_request(&engine, local_addr, req).await,
        Err(err) => JoinResponse::Rejected(format!("invalid join request payload: {err}")),
    };

    let Ok(resp_bytes) = serde_json::to_vec(&response) else {
        return;
    };
    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }
    let _ = send
        .send(OutboundFrame::Body(Bytes::from(resp_bytes), true))
        .await;
}

async fn handle_kv_rpc_stream(
    engine: DatastoreEngine,
    mut send: OutboundFrameSender,
    mut recv: InboundFrameStream,
) {
    let mut body = Vec::new();
    while let Some(frame) = recv.recv().await {
        if let InboundFrame::Body(chunk, fin) = frame {
            if body.len().saturating_add(chunk.len()) > MAX_KV_RPC_BYTES {
                return;
            }
            body.extend_from_slice(&chunk);
            if fin {
                break;
            }
        }
    }

    let Ok(req) = serde_json::from_slice::<RemoteKvRequest>(&body) else {
        return;
    };

    if let RemoteKvRequest::Watch { prefix } = req {
        stream_watch_events(engine, prefix, send).await;
        return;
    }

    let resp = execute_kv_rpc(&engine, req).await;
    let Ok(resp_bytes) = serde_json::to_vec(&resp) else {
        return;
    };
    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }
    let _ = send
        .send(OutboundFrame::Body(Bytes::from(resp_bytes), true))
        .await;
}

async fn execute_kv_rpc(engine: &DatastoreEngine, req: RemoteKvRequest) -> RemoteKvResponse {
    match req {
        RemoteKvRequest::CurrentRevision => {
            RemoteKvResponse::Revision(engine.current_revision().await)
        },
        RemoteKvRequest::Get { key } => {
            RemoteKvResponse::Value(engine.get(&key).await.ok().flatten())
        },
        RemoteKvRequest::List { prefix } => {
            RemoteKvResponse::List(engine.list(&prefix).await.unwrap_or_default())
        },
        RemoteKvRequest::Create { key, value } => RemoteKvResponse::Mutated(
            ProposalOutcome::from_create_result(engine.create(&key, value).await),
        ),
        RemoteKvRequest::Update {
            key,
            value,
            expected_mod_revision,
        } => RemoteKvResponse::Mutated(ProposalOutcome::from_update_result(
            engine.update(&key, value, expected_mod_revision).await,
        )),
        RemoteKvRequest::Delete {
            key,
            expected_mod_revision,
        } => RemoteKvResponse::Mutated(ProposalOutcome::from_delete_result(
            engine.delete(&key, expected_mod_revision).await,
        )),
        RemoteKvRequest::Watch { .. } => RemoteKvResponse::Revision(0),
    }
}

async fn stream_watch_events(
    engine: DatastoreEngine,
    prefix: String,
    mut send: OutboundFrameSender,
) {
    if send
        .send(OutboundFrame::Headers(
            vec![Header::new(b":status", b"200")],
            None,
        ))
        .await
        .is_err()
    {
        return;
    }
    let mut watch_rx = engine.watch(&prefix).await;
    while let Ok(event) = watch_rx.recv().await {
        let Ok(mut payload) = serde_json::to_vec(&event) else {
            continue;
        };
        payload.push(b'\n');
        if send
            .send(OutboundFrame::Body(Bytes::from(payload), false))
            .await
            .is_err()
        {
            break;
        }
    }
}

pub async fn execute_remote_kv_rpc(
    peer_addr: SocketAddr,
    cert_file: Option<&std::path::Path>,
    key_file: Option<&std::path::Path>,
    request: &RemoteKvRequest,
) -> Result<RemoteKvResponse, DatastoreError> {
    let udp = UdpSocket::bind(client_bind_addr(peer_addr)).await?;
    udp.connect(peer_addr).await?;
    let socket = Socket::try_from(udp)?;

    let cert_str = cert_file.map(|p| p.to_string_lossy().into_owned());
    let key_str = key_file.map(|p| p.to_string_lossy().into_owned());
    let tls_cert = match (&cert_str, &key_str) {
        (Some(c), Some(k)) => Some(TlsCertificatePaths {
            cert: c,
            private_key: k,
            kind: CertificateKind::X509,
        }),
        _ => None,
    };

    let (settings, hooks) = build_client_hooks(None, cert_file);
    let params = ConnectionParams::new_client(settings, tls_cert, hooks);
    let (driver, mut controller) = ClientH3Driver::new(Http3Settings::default());
    let quic_conn =
        tokio_quiche::quic::connect_with_config(socket, Some("localhost"), &params, driver)
            .await
            .map_err(|err| DatastoreError::Fatal(format!("tokio-quiche kv connect: {err}")))?;

    let (body_tx, body_rx) = oneshot::channel();
    let req = NewClientRequest {
        request_id: 1,
        headers: vec![
            Header::new(b":method", b"POST"),
            Header::new(b":scheme", b"https"),
            Header::new(b":authority", b"localhost"),
            Header::new(b":path", KV_RPC_PATH),
        ],
        body_writer: Some(body_tx),
    };
    controller
        .request_sender()
        .send(req)
        .map_err(|_| DatastoreError::Fatal("failed to dispatch H3 kv request".into()))?;

    let mut send = body_rx
        .await
        .map_err(|_| DatastoreError::Fatal("failed to obtain H3 kv body sender".into()))?;
    let payload = serde_json::to_vec(request)?;
    send.send(OutboundFrame::Body(Bytes::from(payload), true))
        .await
        .map_err(|_| DatastoreError::Fatal("failed to send H3 kv payload".into()))?;

    let _keep_conn = quic_conn;
    let resp_bytes = read_client_response_body(&mut controller).await?;
    let response: RemoteKvResponse = serde_json::from_slice(&resp_bytes)
        .map_err(|err| DatastoreError::Fatal(format!("invalid H3 kv response: {err}")))?;
    Ok(response)
}

pub async fn start_remote_kv_watch(
    peer_addr: SocketAddr,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    prefix: String,
) -> WatchReceiver {
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        let _ = run_remote_kv_watch_stream(peer_addr, cert_file, key_file, prefix, tx).await;
    });
    WatchReceiver::new(rx)
}

async fn run_remote_kv_watch_stream(
    peer_addr: SocketAddr,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    prefix: String,
    tx: mpsc::Sender<crate::model::WatchEvent>,
) -> Result<(), DatastoreError> {
    let udp = UdpSocket::bind(client_bind_addr(peer_addr)).await?;
    udp.connect(peer_addr).await?;
    let socket = Socket::try_from(udp)?;

    let cert_str = cert_file.as_ref().map(|p| p.to_string_lossy().into_owned());
    let key_str = key_file.as_ref().map(|p| p.to_string_lossy().into_owned());
    let tls_cert = match (&cert_str, &key_str) {
        (Some(c), Some(k)) => Some(TlsCertificatePaths {
            cert: c,
            private_key: k,
            kind: CertificateKind::X509,
        }),
        _ => None,
    };

    let (settings, hooks) = build_client_hooks(None, cert_file.as_deref());
    let params = ConnectionParams::new_client(settings, tls_cert, hooks);
    let (driver, mut controller) = ClientH3Driver::new(Http3Settings::default());
    let quic_conn =
        tokio_quiche::quic::connect_with_config(socket, Some("localhost"), &params, driver)
            .await
            .map_err(|err| DatastoreError::Fatal(format!("tokio-quiche watch connect: {err}")))?;

    let (body_tx, body_rx) = oneshot::channel();
    let req = NewClientRequest {
        request_id: 1,
        headers: vec![
            Header::new(b":method", b"POST"),
            Header::new(b":scheme", b"https"),
            Header::new(b":authority", b"localhost"),
            Header::new(b":path", KV_RPC_PATH),
        ],
        body_writer: Some(body_tx),
    };
    controller
        .request_sender()
        .send(req)
        .map_err(|_| DatastoreError::Fatal("failed to dispatch H3 watch request".into()))?;

    let mut send = body_rx
        .await
        .map_err(|_| DatastoreError::Fatal("failed to obtain H3 watch body sender".into()))?;
    let payload = serde_json::to_vec(&RemoteKvRequest::Watch { prefix })?;
    send.send(OutboundFrame::Body(Bytes::from(payload), true))
        .await
        .map_err(|_| DatastoreError::Fatal("failed to send H3 watch payload".into()))?;

    let _keep_conn = quic_conn;
    read_watch_stream_events(&mut controller, &tx).await;
    Ok(())
}

async fn read_watch_stream_events(
    controller: &mut tokio_quiche::ClientH3Controller,
    tx: &mpsc::Sender<crate::model::WatchEvent>,
) {
    while let Some(event) = controller.event_receiver_mut().recv().await {
        if let ClientH3Event::Core(H3Event::IncomingHeaders(IncomingH3Headers {
            headers,
            mut recv,
            ..
        })) = event
        {
            let status_ok = headers
                .iter()
                .find(|h| h.name() == b":status")
                .is_some_and(|h| h.value() == b"200");
            if status_ok {
                pump_watch_body_frames(&mut recv, tx).await;
            }
            break;
        }
    }
}

async fn pump_watch_body_frames(
    recv: &mut tokio_quiche::http3::driver::InboundFrameStream,
    tx: &mpsc::Sender<crate::model::WatchEvent>,
) {
    let mut line_buf = Vec::new();
    while let Some(InboundFrame::Body(chunk, fin)) = recv.recv().await {
        line_buf.extend_from_slice(&chunk);
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = line_buf.drain(..=pos).collect();
            if let Ok(evt) = serde_json::from_slice::<crate::model::WatchEvent>(&line)
                && tx.send(evt).await.is_err()
            {
                return;
            }
        }
        if fin {
            break;
        }
    }
}

async fn evaluate_join_request(
    engine: &DatastoreEngine,
    local_addr: SocketAddr,
    req: JoinRequest,
) -> JoinResponse {
    let Some(ca_file) = &engine.config().ca_file else {
        return JoinResponse::Rejected("seed node PKI directory is not configured".into());
    };
    let Some(pki_dir) = ca_file.parent() else {
        return JoinResponse::Rejected("invalid seed node PKI directory".into());
    };
    let Ok(ca_cert_pem) = tokio::fs::read_to_string(pki_dir.join("ca.crt")).await else {
        return JoinResponse::Rejected("failed to read seed cluster ca.crt".into());
    };
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Err(err) = req.token.verify(Some(&ca_cert_pem), now_secs) {
        return JoinResponse::Rejected(format!("join token verification failed: {err}"));
    }
    if let Err(reason) = engine
        .verify_and_consume_bootstrap_token(&req.token, now_secs)
        .await
    {
        return JoinResponse::Rejected(reason);
    }

    match req.token.role {
        JoinRole::Controller => {
            let joiner_peer_addr = req
                .listen_peer_addr
                .unwrap_or_else(|| SocketAddr::new(req.node_ip, 2380));
            let (assigned_id, peers) = engine
                .raft()
                .allocate_peer_id(local_addr, &engine.config().peers, joiner_peer_addr)
                .await;
            match ClusterPki::export_controller_join_material(
                pki_dir,
                assigned_id,
                peers,
                &req.node_name,
                req.node_ip,
            ) {
                Ok(material) => JoinResponse::Controller(Box::new(material)),
                Err(err) => {
                    JoinResponse::Rejected(format!("failed to export controller PKI: {err}"))
                },
            }
        },
        JoinRole::Worker => {
            match ClusterPki::issue_worker_join_material(
                pki_dir,
                &req.node_name,
                req.node_ip,
                &req.token.api_endpoint,
            ) {
                Ok(mut material) => {
                    material.assigned_node_id = engine.raft().allocate_worker_id();
                    material.peer_addr = Some(local_addr);
                    JoinResponse::Worker(Box::new(material))
                },
                Err(err) => JoinResponse::Rejected(format!("failed to issue worker PKI: {err}")),
            }
        },
    }
}

/// Sends a k0s-style node join request to the seed controller over `tokio-quiche` HTTP/3.
/// Verifies the seed controller's TLS certificate against the CA pinned in `request.token`.
pub async fn request_cluster_join(
    peer_addr: SocketAddr,
    request: &JoinRequest,
) -> Result<JoinResponse, DatastoreError> {
    let ca_certs =
        X509::stack_from_pem(request.token.datastore_ca_cert_pem.as_bytes()).map_err(|err| {
            DatastoreError::AuthenticationConfig(format!(
                "invalid datastore CA in join token: {err}"
            ))
        })?;
    if ca_certs.is_empty() {
        return Err(DatastoreError::AuthenticationConfig(
            "join token missing datastore CA certificate".into(),
        ));
    }

    let udp = UdpSocket::bind(client_bind_addr(peer_addr)).await?;
    udp.connect(peer_addr).await?;
    let socket = Socket::try_from(udp)?;

    let tls_cert = Some(TlsCertificatePaths {
        cert: "",
        private_key: "",
        kind: CertificateKind::X509,
    });
    let hooks = Hooks {
        connection_hook: Some(Arc::new(DatastoreJoinCaHook { ca_certs })),
    };
    let params = ConnectionParams::new_client(client_quic_settings(true), tls_cert, hooks);
    let (driver, mut controller) = ClientH3Driver::new(Http3Settings::default());
    let quic_conn =
        tokio_quiche::quic::connect_with_config(socket, Some("localhost"), &params, driver)
            .await
            .map_err(|err| DatastoreError::Fatal(format!("tokio-quiche join connect: {err}")))?;

    let (body_tx, body_rx) = oneshot::channel();
    let req = NewClientRequest {
        request_id: 1,
        headers: vec![
            Header::new(b":method", b"POST"),
            Header::new(b":scheme", b"https"),
            Header::new(b":authority", b"localhost"),
            Header::new(b":path", JOIN_PATH),
        ],
        body_writer: Some(body_tx),
    };
    controller
        .request_sender()
        .send(req)
        .map_err(|_| DatastoreError::Fatal("failed to dispatch H3 join request".into()))?;

    let mut send = body_rx
        .await
        .map_err(|_| DatastoreError::Fatal("failed to obtain H3 join body sender".into()))?;
    let payload = serde_json::to_vec(request)?;
    send.send(OutboundFrame::Body(Bytes::from(payload), true))
        .await
        .map_err(|_| DatastoreError::Fatal("failed to send H3 join payload".into()))?;

    let _keep_conn = quic_conn;
    let resp_bytes = read_client_response_body(&mut controller).await?;

    let response: JoinResponse = serde_json::from_slice(&resp_bytes)
        .map_err(|err| DatastoreError::Fatal(format!("invalid H3 join response: {err}")))?;
    Ok(response)
}

async fn read_client_response_body(
    controller: &mut tokio_quiche::ClientH3Controller,
) -> Result<Vec<u8>, DatastoreError> {
    let mut resp_bytes = Vec::new();
    while let Some(event) = controller.event_receiver_mut().recv().await {
        if let ClientH3Event::Core(H3Event::IncomingHeaders(IncomingH3Headers {
            headers,
            mut recv,
            ..
        })) = event
        {
            let status = headers
                .iter()
                .find(|h| h.name() == b":status")
                .and_then(|h| std::str::from_utf8(h.value()).ok())
                .unwrap_or("");
            while let Some(InboundFrame::Body(chunk, fin)) = recv.recv().await {
                resp_bytes.extend_from_slice(&chunk);
                if fin {
                    break;
                }
            }
            if status != "200" {
                let reason = String::from_utf8_lossy(&resp_bytes);
                return Err(DatastoreError::Fatal(format!(
                    "H3 request rejected with status {status}: {reason}"
                )));
            }
            return Ok(resp_bytes);
        }
    }
    Err(DatastoreError::Fatal(
        "H3 connection closed without response headers".into(),
    ))
}

pub async fn connect_quic_peer(
    peer_id: u64,
    peer_addr: SocketAddr,
    cert_file: Option<PathBuf>,
    key_file: Option<PathBuf>,
    engine: DatastoreEngine,
) -> Result<(), DatastoreError> {
    let udp = UdpSocket::bind(client_bind_addr(peer_addr)).await?;
    udp.connect(peer_addr).await?;
    let socket = Socket::try_from(udp)?;

    let cert_str = cert_file.as_ref().map(|p| p.to_string_lossy().into_owned());
    let key_str = key_file.as_ref().map(|p| p.to_string_lossy().into_owned());
    let tls_cert = match (&cert_str, &key_str) {
        (Some(c), Some(k)) => Some(TlsCertificatePaths {
            cert: c,
            private_key: k,
            kind: CertificateKind::X509,
        }),
        _ => None,
    };

    let (settings, hooks) =
        build_client_hooks(engine.config().ca_file.as_deref(), cert_file.as_deref());
    let params = ConnectionParams::new_client(settings, tls_cert, hooks);
    let (driver, mut controller) = ClientH3Driver::new(Http3Settings::default());
    let quic_conn =
        tokio_quiche::quic::connect_with_config(socket, Some("localhost"), &params, driver)
            .await
            .map_err(|err| DatastoreError::Fatal(format!("tokio-quiche connect failed: {err}")))?;

    let (body_tx, body_rx) = oneshot::channel();
    let node_id_bytes = engine.raft().node_id().to_string().into_bytes();
    let req = NewClientRequest {
        request_id: 1,
        headers: vec![
            Header::new(b":method", b"POST"),
            Header::new(b":scheme", b"https"),
            Header::new(b":authority", b"localhost"),
            Header::new(b":path", RAFT_STREAM_PATH),
            Header::new(NODE_ID_HEADER, &node_id_bytes),
        ],
        body_writer: Some(body_tx),
    };
    controller
        .request_sender()
        .send(req)
        .map_err(|_| DatastoreError::Fatal("failed to dispatch H3 request".into()))?;

    let send = body_rx
        .await
        .map_err(|_| DatastoreError::Fatal("failed to obtain OutboundFrameSender".into()))?;

    // Send an initial heartbeat/handshake frame to flush the request headers and open the stream
    let mut send_init = send;
    let init_frame = encode_frame(&RaftMessage::AppendEntriesAck {
        term: engine.raft().current_term().await,
        from_id: engine.raft().node_id(),
        match_revision: engine.current_revision().await,
        success: true,
    })?;
    send_init
        .send(OutboundFrame::Body(init_frame, false))
        .await
        .map_err(|_| DatastoreError::Fatal("failed to send initial stream frame".into()))?;

    tokio::spawn(async move {
        let _keep_conn = quic_conn;
        while let Some(event) = controller.event_receiver_mut().recv().await {
            if let ClientH3Event::Core(H3Event::IncomingHeaders(IncomingH3Headers {
                headers,
                recv,
                ..
            })) = event
            {
                let status_ok = headers
                    .iter()
                    .find(|h| h.name() == b":status")
                    .is_some_and(|h| h.value() == b"200");
                if status_ok {
                    run_full_duplex_stream(engine, Some(peer_id), send_init, recv).await;
                }
                break;
            }
        }
    });

    Ok(())
}

async fn current_peer_ids(engine: &DatastoreEngine) -> Vec<u64> {
    let mut peer_ids: Vec<u64> = engine.config().peers.keys().copied().collect();
    for id in engine.raft().dynamic_peers().await.keys().copied() {
        if !peer_ids.contains(&id) {
            peer_ids.push(id);
        }
    }
    peer_ids
}

async fn run_full_duplex_stream(
    engine: DatastoreEngine,
    peer_id: Option<u64>,
    mut send: OutboundFrameSender,
    mut recv: InboundFrameStream,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<RaftMessage>();
    if let Some(pid) = peer_id {
        engine.raft().register_peer_sender(pid, tx.clone()).await;
        if engine.raft().is_leader().await {
            let _ = engine.replicate_snapshot_to_peer(pid).await;
            engine.raft().broadcast_heartbeat().await;
        }
    }

    let mut decoder = FrameDecoder::new();

    loop {
        tokio::select! {
            Some(outbound_msg) = rx.recv() => {
                let Ok(bytes) = encode_frame(&outbound_msg) else {
                    continue;
                };
                if send.send(OutboundFrame::Body(bytes, false)).await.is_err() {
                    break;
                }
            }
            frame_opt = recv.recv() => {
                let Some(frame) = frame_opt else {
                    break;
                };
                if let InboundFrame::Body(chunk, fin) = frame {
                    if let Ok(messages) = decoder.push_and_decode(&chunk) {
                        let peer_ids = current_peer_ids(&engine).await;
                        for msg in messages {
                            if let Some((target_peer, reply)) = engine
                                .raft()
                                .handle_message(&engine, &peer_ids, msg)
                                .await
                                && (peer_id == Some(target_peer) || peer_id.is_none())
                            {
                                let _ = tx.send(reply);
                            }
                        }
                    }
                    if fin {
                        break;
                    }
                }
            }
        }
    }

    if let Some(pid) = peer_id {
        engine.raft().remove_peer_sender(pid).await;
    }
}
