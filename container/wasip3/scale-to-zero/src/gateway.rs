use crate::{DEADLINE, Route, SOCKET};
use anyhow::{Result, ensure};
use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri, body::Incoming,
    client::conn::http1 as client, header, server::conn::http1 as server, service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    collections::HashMap,
    convert::Infallible,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream, UnixStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout},
};

type HttpBody = UnsyncBoxBody<Bytes, anyhow::Error>;

struct Destination {
    route: Route,
    token: Option<Vec<u8>>,
    limit: Arc<Semaphore>,
    window: Mutex<(Instant, u32)>,
}

impl Destination {
    fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let supplied = values
            .next()
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
        values.next().is_none() && supplied.is_some_and(|v| bool::from(v.ct_eq(expected)))
    }

    fn admit(&self) -> bool {
        let mut window = self.window.lock().expect("rate counter");
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (Instant::now(), 0);
        }
        if window.1 >= 16 {
            return false;
        }
        window.1 += 1;
        true
    }
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let nominated: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|v| header::HeaderName::from_bytes(v.trim().as_bytes()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn reply(status: StatusCode) -> Response<HttpBody> {
    let mut response = Response::new(
        Full::new(Bytes::from_static(
            status.canonical_reason().unwrap_or("").as_bytes(),
        ))
        .map_err(|never| match never {})
        .boxed_unsync(),
    );
    *response.status_mut() = status;
    response
}

struct Exchange {
    body: Incoming,
    lease: UnixStream,
    _backend: BackendConnection,
    _capacity: OwnedSemaphorePermit,
}

struct BackendConnection(tokio::task::AbortHandle);

impl Drop for BackendConnection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Body for Exchange {
    type Data = Bytes;
    type Error = anyhow::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>>>> {
        let mut notification = [0u8];
        if Pin::new(&mut self.lease)
            .poll_read(cx, &mut ReadBuf::new(&mut notification))
            .is_ready()
        {
            return Poll::Ready(Some(Err(anyhow::anyhow!("activation lease closed"))));
        }
        Pin::new(&mut self.body)
            .poll_frame(cx)
            .map(|item| item.map(|frame| frame.map_err(Into::into)))
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

async fn forward(
    req: Request<Incoming>,
    target: &Destination,
    capacity: OwnedSemaphorePermit,
) -> Result<Response<HttpBody>> {
    forward_on(req, target, capacity, std::path::Path::new(SOCKET)).await
}

async fn forward_on(
    mut req: Request<Incoming>,
    target: &Destination,
    capacity: OwnedSemaphorePermit,
    socket_path: &std::path::Path,
) -> Result<Response<HttpBody>> {
    let (mut lease, socket) = timeout(DEADLINE, async {
        let mut lease = UnixStream::connect(socket_path).await?;
        lease
            .write_u8(u8::try_from(target.route.path.len())?)
            .await?;
        lease.write_all(target.route.path.as_bytes()).await?;
        ensure!(lease.read_u8().await? == 1, "activation refused");
        match TcpStream::connect(target.route.backend).await {
            Ok(socket) => Ok((lease, socket)),
            Err(e) => {
                let _ = lease.write_u8(1).await;
                Err(anyhow::Error::from(e))
            },
        }
    })
    .await??;
    let uri = match req.uri().query() {
        Some(query) => format!("/?{query}").parse()?,
        None => Uri::from_static("/"),
    };
    *req.uri_mut() = uri;
    let headers = req.headers_mut();
    strip_hop_headers(headers);
    for key in [
        "authorization",
        "forwarded",
        "x-forwarded-host",
        "x-forwarded-for",
        "x-forwarded-proto",
    ] {
        headers.remove(key);
    }
    headers.insert(header::HOST, target.route.backend.to_string().parse()?);
    let (mut sender, connection) = match client::handshake(TokioIo::new(socket)).await {
        Ok(pair) => pair,
        Err(e) => {
            let _ = lease.write_u8(1).await;
            return Err(anyhow::Error::from(e));
        },
    };
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    let backend = BackendConnection(task.abort_handle());
    let mut response = tokio::select! {
        r = timeout(Duration::from_secs(60), sender.send_request(req)) => match r {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => {
                let _ = lease.write_u8(1).await;
                return Err(anyhow::Error::from(e));
            },
            Err(e) => {
                let _ = lease.write_u8(1).await;
                return Err(anyhow::Error::from(e));
            },
        },
        _ = lease.read_u8() => anyhow::bail!("controller disconnected"),
    };
    strip_hop_headers(response.headers_mut());
    let (parts, body) = response.into_parts();
    Ok(Response::from_parts(
        parts,
        Exchange {
            body,
            lease,
            _backend: backend,
            _capacity: capacity,
        }
        .boxed_unsync(),
    ))
}

async fn dispatch(
    req: Request<Incoming>,
    routes: &HashMap<String, Destination>,
) -> Response<HttpBody> {
    if req.uri().authority().is_some()
        || req.method() == Method::CONNECT
        || req.headers().contains_key(header::UPGRADE)
    {
        return reply(StatusCode::BAD_REQUEST);
    }
    let Some(target) = routes.get(req.uri().path()) else {
        return reply(StatusCode::NOT_FOUND);
    };
    if !target.authorized(req.headers()) {
        let mut response = reply(StatusCode::UNAUTHORIZED);
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        return response;
    }
    if !target.admit() {
        return reply(StatusCode::TOO_MANY_REQUESTS);
    }
    let Ok(capacity) = target.limit.clone().try_acquire_owned() else {
        return reply(StatusCode::SERVICE_UNAVAILABLE);
    };
    forward(req, target, capacity).await.unwrap_or_else(|e| {
        eprintln!("route {}: {e:#}", target.route.path);
        reply(StatusCode::SERVICE_UNAVAILABLE)
    })
}

pub(super) async fn run(routes: Vec<Route>) -> Result<()> {
    let mut table = HashMap::new();
    for route in routes {
        let token = route
            .token_file
            .as_ref()
            .map(std::fs::read_to_string)
            .transpose()?
            .map(|v| v.trim().as_bytes().to_vec());
        ensure!(
            token.as_ref().is_none_or(|t| t.len() >= 32),
            "route credential must be at least 32 bytes"
        );
        table.insert(
            route.path.clone(),
            Destination {
                route,
                token,
                limit: Arc::new(Semaphore::new(8)),
                window: Mutex::new((Instant::now(), 0)),
            },
        );
    }
    let routes = Arc::new(table);
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    let connections = Arc::new(Semaphore::new(64));
    loop {
        let (socket, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                eprintln!("gateway accept error: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            },
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            continue;
        };
        let routes = routes.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service = service_fn(move |req| {
                let routes = routes.clone();
                async move { Ok::<_, Infallible>(dispatch(req, &routes).await) }
            });
            let _ = server::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(5))
                .serve_connection(TokioIo::new(socket), service)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    async fn serve_one_gateway_request(
        gw_listener: TcpListener,
        target: Arc<Destination>,
        sock_path: std::path::PathBuf,
    ) {
        let (socket, _) = gw_listener.accept().await.unwrap();
        let service = service_fn(move |req| {
            let target = target.clone();
            let sock_path = sock_path.clone();
            async move {
                let permit = target.limit.clone().try_acquire_owned().unwrap();
                let resp = forward_on(req, &target, permit, &sock_path)
                    .await
                    .unwrap_or_else(|_| reply(StatusCode::SERVICE_UNAVAILABLE));
                Ok::<_, Infallible>(resp)
            }
        });
        let _ = server::Builder::new()
            .serve_connection(TokioIo::new(socket), service)
            .await;
    }

    #[tokio::test]
    async fn forward_signals_backend_failure_when_request_fails_after_connect() {
        let sock_path =
            std::env::temp_dir().join(format!("activation-gw-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let controller_sock = UnixListener::bind(&sock_path).unwrap();
        let controller = tokio::spawn(async move {
            let (mut stream, _) = controller_sock.accept().await.unwrap();
            let len = usize::from(stream.read_u8().await.unwrap());
            let mut key = vec![0u8; len];
            stream.read_exact(&mut key).await.unwrap();
            assert_eq!(key, b"/hello");
            stream.write_all(&[1]).await.unwrap();
            let mut failure = [0u8];
            let n = stream.read(&mut failure).await.unwrap();
            (n, failure[0])
        });

        // Backend accepts TCP and immediately drops it so send_request fails after connect.
        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let backend = tokio::spawn(async move {
            let (conn, _) = backend_listener.accept().await.unwrap();
            drop(conn);
        });

        let target = Arc::new(Destination {
            route: Route {
                path: "/hello".to_owned(),
                deployment: "hello".to_owned(),
                backend: backend_addr,
                token_file: None,
                public: true,
            },
            token: None,
            limit: Arc::new(Semaphore::new(8)),
            window: Mutex::new((Instant::now(), 0)),
        });

        // Drive forward_on through a real hyper::body::Incoming via a local server.
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let gw = tokio::spawn(serve_one_gateway_request(
            gw_listener,
            target,
            sock_path.clone(),
        ));

        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{gw_addr}/hello"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

        let (bytes_read, signal) = controller.await.unwrap();
        assert_eq!(
            (bytes_read, signal),
            (1, 1),
            "gateway must write failure byte 1 when backend fails after TCP connect"
        );
        let _ = backend.await;
        let _ = gw.await;
        let _ = std::fs::remove_file(sock_path);
    }
}
