use super::wait_for;
use crate::{oci, output};
use anyhow::{Context, Result};
use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, Permissions},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tempfile::TempDir;

pub(super) const NS: &str = "http-activation";
const CTR: &[&str] = &[
    "ctr",
    "-a",
    "/var/lib/ryd/containerd/state/containerd.sock",
    "-n",
    "k8s.io",
];

pub(super) struct Node {
    engine: String,
    work: TempDir,
    name: String,
    image: String,
    token: String,
    http: Client,
    port: u16,
}

impl Node {
    pub fn new() -> Result<Self> {
        let work = tempfile::tempdir()?;
        let mut random = [0u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let token = hex::encode(random);
        let name = format!(
            "activation-e2e-{}",
            work.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .trim_start_matches('.')
                .to_ascii_lowercase()
        );
        Ok(Self {
            engine: env::var("ENGINE").unwrap_or_else(|_| "docker".into()),
            image: format!("localhost/{name}:test"),
            name,
            token,
            work,
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(50))
                .build()?,
            port: 0,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    pub fn k(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let timeout = if args.contains(&"wait") || args.contains(&"rollout") {
            "--request-timeout=125s"
        } else {
            "--request-timeout=8s"
        };
        output(
            Command::new("kubectl")
                .arg("--kubeconfig")
                .arg(self.path("kubeconfig"))
                .arg(timeout)
                .args(args),
            input,
        )
    }

    pub fn resource(&self, args: &[&str]) -> Result<Value> {
        let mut cmd = vec!["-n", NS, "get"];
        cmd.extend(args);
        cmd.extend(["-o", "json"]);
        Ok(serde_json::from_str(&self.k(&cmd, None)?)?)
    }

    pub fn replicas(&self, name: &str) -> Result<u64> {
        self.resource(&["deployment", name])?["spec"]["replicas"]
            .as_u64()
            .context("missing desired replica count")
    }

    pub fn pods(&self, name: &str) -> Result<Vec<Value>> {
        serde_json::from_value(
            self.resource(&["pods", "-l", &format!("app={name}")])?["items"].take(),
        )
        .context("expected pod list")
    }

    pub fn idle(&self) -> Result<()> {
        wait_for("hello to return to zero pods", 60, || {
            Ok(self.replicas("hello")? == 0 && self.pods("hello")?.is_empty())
        })
    }

    pub fn request(&self, path: &str, authenticated: bool) -> Result<Response> {
        let request = self
            .http
            .get(format!("http://127.0.0.1:{}{path}", self.port));
        let request = if authenticated {
            request.bearer_auth(&self.token)
        } else {
            request
        };
        Ok(request.send()?)
    }

    pub fn get(&self, path: &str) -> Result<(u16, String)> {
        let response = self.request(path, true)?;
        Ok((response.status().as_u16(), response.text()?))
    }

    fn port_for(&self, port: &str) -> Result<u16> {
        let address = output(
            Command::new(&self.engine).args(["port", &self.name, port]),
            None,
        )?;
        Ok(address
            .rsplit_once(':')
            .context("missing published port")?
            .1
            .parse()?)
    }

    pub fn install(&mut self, image: &str, binary: &Path, wasm: &Path) -> Result<()> {
        output(
            Command::new(&self.engine).args([
                "run",
                "-d",
                "--pull=never",
                "--privileged",
                "--name",
                &self.name,
                "--tmpfs",
                "/tmp",
                "--tmpfs",
                "/run",
                "-p",
                "127.0.0.1::6443",
                "-p",
                "127.0.0.1::30082",
                image,
            ]),
            None,
        )?;
        self.port = self.port_for("30082/tcp")?;
        self.connect_cluster()?;
        self.check_dns()?;
        self.import_images(binary, wasm)?;
        self.deploy_workloads()?;
        self.deploy_gateway()?;
        wait_for("gateway to serve its private route", 60, || {
            Ok(self
                .request("/hello", false)
                .is_ok_and(|r| r.status() == 401))
        })
    }

    fn connect_cluster(&self) -> Result<()> {
        let api = self.port_for("6443/tcp")?;
        let config = "/var/lib/ryd/pki/admin.kubeconfig";
        wait_for("node kubeconfig", 120, || {
            Ok(Command::new(&self.engine)
                .args(["exec", &self.name, "test", "-s", config])
                .status()?
                .success())
        })?;
        let text = output(
            Command::new(&self.engine).args(["exec", &self.name, "cat", config]),
            None,
        )?;
        let mut config = String::new();
        for line in text.lines() {
            if line.trim_start().starts_with("server:") {
                config.push_str(&line[..line.len() - line.trim_start().len()]);
                config.push_str(&format!("server: https://127.0.0.1:{api}"));
            } else {
                config.push_str(line);
            }
            config.push('\n');
        }
        fs::write(self.path("kubeconfig"), config)?;
        wait_for("node registration", 120, || {
            let Ok(text) = self.k(&["get", "nodes", "-o", "json"], None) else {
                return Ok(false);
            };
            Ok(serde_json::from_str::<Value>(&text)?["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty()))
        })?;
        self.k(
            &[
                "wait",
                "--for=condition=Ready",
                "nodes",
                "--all",
                "--timeout=120s",
            ],
            None,
        )?;
        Ok(())
    }

    fn check_dns(&self) -> Result<()> {
        // DNS probe image is a test fixture, not a storage dependency.
        output(
            self.ctr().args(["images", "pull", "docker.io/library/busybox:latest"]),
            None,
        )?;
        self.k(
            &[
                "-n",
                "kube-system",
                "rollout",
                "status",
                "deployment/coredns",
                "--timeout=120s",
            ],
            None,
        )?;
        self.k(
            &[
                "run",
                "dns-check",
                "--restart=Never",
                "--image=docker.io/library/busybox:latest",
                "--image-pull-policy=Never",
                "--command",
                "--",
                "sh",
                "-c",
                "until nslookup kubernetes.default.svc.cluster.local; do sleep 1; done",
            ],
            None,
        )?;
        self.k(
            &[
                "wait",
                "--for=jsonpath={.status.phase}=Succeeded",
                "pod/dns-check",
                "--timeout=90s",
            ],
            None,
        )?;
        self.k(&["delete", "pod/dns-check"], None)?;
        Ok(())
    }

    fn ctr(&self) -> Command {
        let mut cmd = Command::new(&self.engine);
        cmd.args(["exec", "-i", &self.name]).args(CTR);
        cmd
    }

    pub fn kill_controller(&self, id: &str) -> Result<()> {
        output(
            self.ctr().args([
                "tasks",
                "kill",
                "--signal",
                "SIGKILL",
                id.strip_prefix("containerd://").unwrap_or(id),
            ]),
            None,
        )?;
        Ok(())
    }

    fn import_images(&self, binary: &Path, wasm: &Path) -> Result<()> {
        let dir = self.path("image");
        fs::create_dir(&dir)?;
        let executable = dir.join("ryd-http-activation");
        fs::copy(binary, &executable)?;
        fs::set_permissions(&executable, Permissions::from_mode(0o700))?;
        fs::write(
            dir.join("Containerfile"),
            include_str!("../../../scale-to-zero/Containerfile"),
        )?;
        output(
            Command::new(&self.engine)
                .args(["build", "-f"])
                .arg(dir.join("Containerfile"))
                .args(["-t", &self.image])
                .arg(&dir),
            None,
        )?;
        let activation = self.path("activation.tar");
        output(
            Command::new(&self.engine)
                .args(["save", "-o"])
                .arg(&activation)
                .arg(&self.image),
            None,
        )?;
        let guest = self.path("guest.tar");
        oci::image(wasm, &guest, "localhost/wasi-http:dev")?;
        for archive in [&activation, &guest] {
            output(
                self.ctr()
                    .args(["images", "import", "--all-platforms", "--no-unpack", "-"])
                    .stdin(File::open(archive)?),
                None,
            )?;
        }
        Ok(())
    }

    fn deploy_workloads(&self) -> Result<()> {
        let workload = include_str!("../../../scale-to-zero/workload.yaml")
            .replace("[\"hello\"]", "[\"hello\", \"broken\"]");
        self.k(&["apply", "-f", "-"], Some(&workload))?;
        for doc in workload
            .split("---")
            .filter(|doc| doc.contains("kind: Deployment\n") || doc.contains("kind: Service\n"))
        {
            self.k(
                &["apply", "-f", "-"],
                Some(
                    &doc.replace("hello", "broken")
                        .replace("tcpSocket: {port: 8080}", "tcpSocket: {port: 8081}"),
                ),
            )?;
        }
        let patch = json!([
            {
                "op": "add",
                "path": "/spec/template/spec/containers/0/env",
                "value": [{"name": "POD_UID", "valueFrom": {"fieldRef": {"fieldPath": "metadata.uid"}}}]
            },
            {
                "op": "add",
                "path": "/spec/template/spec/containers/0/lifecycle",
                "value": {"preStop": {"sleep": {"seconds": 3}}}
            }
        ]);
        self.k(
            &[
                "-n",
                NS,
                "patch",
                "deployment/hello",
                "--type=json",
                "-p",
                &patch.to_string(),
            ],
            None,
        )?;
        Ok(())
    }

    fn deploy_gateway(&self) -> Result<()> {
        let mut routes = Vec::new();
        for name in ["hello", "broken"] {
            let svc = self.resource(&["service", name])?;
            let ip = svc["spec"]["clusterIP"]
                .as_str()
                .context("missing service IP")?;
            routes.push(json!({
                "path": format!("/{name}"),
                "deployment": name,
                "backend": format!("{ip}:8080"),
                "token_file": "/run/private/token"
            }));
        }
        self.k(
            &[
                "-n",
                NS,
                "create",
                "configmap",
                "activation-routes",
                &format!("--from-literal=routes.json={}", json!(routes)),
            ],
            None,
        )?;
        let ca = self.path("ca.crt");
        output(
            Command::new(&self.engine)
                .args(["cp", &format!("{}:/var/lib/ryd/pki/ca.crt", self.name)])
                .arg(&ca),
            None,
        )?;
        self.k(
            &[
                "-n",
                NS,
                "create",
                "configmap",
                "activation-ca",
                &format!("--from-file={}", ca.display()),
            ],
            None,
        )?;
        let token = self.path("token");
        fs::write(&token, &self.token)?;
        self.k(
            &[
                "-n",
                NS,
                "create",
                "secret",
                "generic",
                "activation-gateway-key",
                &format!("--from-file={}", token.display()),
            ],
            None,
        )?;
        self.k(
            &["apply", "-f", "-"],
            Some(
                &include_str!("../../../scale-to-zero/activation.yaml")
                    .replace("localhost/ryd-http-activation:local", &self.image),
            ),
        )?;
        self.k(
            &[
                "-n",
                NS,
                "rollout",
                "status",
                "deployment/activation",
                "--timeout=120s",
            ],
            None,
        )?;
        Ok(())
    }

    pub fn diagnostics(&self) {
        for args in [
            vec!["get", "pods", "-o", "wide"],
            vec![
                "logs",
                "deployment/activation",
                "-c",
                "controller",
                "--tail=30",
            ],
        ] {
            let mut command = vec!["-n", NS];
            command.extend(args);
            if let Ok(text) = self.k(&command, None) {
                eprintln!("{text}");
            }
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = Command::new(&self.engine)
            .args(["rm", "-fv", &self.name])
            .status();
        let _ = Command::new(&self.engine)
            .args(["rmi", &self.image])
            .status();
    }
}
