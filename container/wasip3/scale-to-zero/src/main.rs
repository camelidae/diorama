mod controller;
mod gateway;

use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{collections::HashSet, path::Path, time::Duration};

const SOCKET: &str = "/run/activation/controller.sock";
const DEADLINE: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    path: String,
    deployment: String,
    // Stable ClusterIP and port, supplied by the operator.
    backend: std::net::SocketAddr,
    // Private routes get a gateway-only bearer token file.
    token_file: Option<String>,
    #[serde(default)]
    public: bool,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let routes: Vec<Route> =
        serde_json::from_slice(&std::fs::read("/etc/activation/routes.json")?)?;
    ensure!(
        !routes.is_empty() && routes.len() <= 32,
        "expected 1–32 routes"
    );
    let mut names = HashSet::new();
    let mut paths = HashSet::new();
    for route in &routes {
        ensure!(
            route.path.len() <= 128
                && route.path.starts_with('/')
                && route
                    .path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b)),
            "invalid route"
        );
        ensure!(
            !route.deployment.is_empty()
                && route
                    .deployment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid deployment"
        );
        ensure!(
            route.public == route.token_file.is_none(),
            "set a token_file or explicitly set public to true"
        );
        ensure!(
            paths.insert(&route.path) && names.insert(&route.deployment),
            "duplicate route or deployment"
        );
    }
    match std::env::args().nth(1).as_deref() {
        Some("gateway") => gateway::run(routes).await,
        Some("controller") => controller::run(routes).await,
        _ => anyhow::bail!("expected gateway or controller"),
    }
}

fn bind_socket(path: &Path) -> Result<tokio::net::UnixListener> {
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(tokio::net::UnixListener::bind(path)?)
}
