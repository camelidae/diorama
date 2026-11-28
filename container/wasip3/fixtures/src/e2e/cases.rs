use super::{
    node::{NS, Node},
    wait_for,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{io::Read, sync::Barrier, thread, time::Duration};

const HELLO: &str = "Hello, WASI!";

/// Propagate request errors and preserve panics from scoped worker threads.
fn join<T>(worker: thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn running_but_unready(p: &Value) -> bool {
    let status = &p["status"];
    status["phase"] == "Running"
        && status["conditions"].as_array().is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c["type"] == "Ready" && c["status"] == "False")
        })
}

impl Node {
    fn same_pod(&self, uid: &str) -> Result<bool> {
        let pods = self.pods("hello")?;
        Ok(pods.len() == 1 && pods[0]["metadata"]["uid"] == uid)
    }

    fn expect_hello(&self) -> Result<()> {
        let (status, body) = self.get("/hello")?;
        ensure!(
            status == 200 && body == HELLO,
            "healthy route returned HTTP {status}: {body}"
        );
        Ok(())
    }

    /// Four concurrent cold requests must observe the same guest, including its UID.
    fn concurrent_start(&self) -> Result<String> {
        let barrier = Barrier::new(4);
        thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        self.get("/hello?uid")
                    })
                })
                .collect();
            let results = workers.into_iter().map(join).collect::<Result<Vec<_>>>()?;
            let uid = &results[0].1;
            ensure!(
                results
                    .iter()
                    .all(|(status, value)| *status == 200 && value == uid)
                    && self.same_pod(uid)?,
                "concurrent cold requests did not share one pod: {results:?}"
            );
            Ok(uid.clone())
        })
    }

    fn streaming_lease(&self) -> Result<()> {
        let mut stream = self.request("/hello?stream", true)?;
        ensure!(
            stream.status() == 200,
            "stream returned HTTP {}",
            stream.status()
        );
        let mut first = [0; 5];
        stream.read_exact(&mut first)?;
        ensure!(&first == b"first", "missing initial stream chunk");
        thread::sleep(Duration::from_secs(31));
        ensure!(
            self.replicas("hello")? == 1,
            "an open stream must outlive the idle timer"
        );
        let mut rest = String::new();
        stream.read_to_string(&mut rest)?;
        ensure!(rest == HELLO, "stream ended with {rest:?}");
        Ok(())
    }

    pub fn lifecycle(&self) -> Result<()> {
        self.idle()?;
        ensure!(
            self.request("/hello", false)?.status() == 401,
            "private route accepted an unauthenticated request"
        );
        for _ in 0..5 {
            thread::sleep(Duration::from_millis(200));
            ensure!(
                self.replicas("hello")? == 0 && self.pods("hello")?.is_empty(),
                "an unauthorized request woke the backend"
            );
        }
        let original = self.concurrent_start()?;
        self.streaming_lease()?;
        wait_for("idle scale-down patch", 60, || {
            Ok(self.replicas("hello")? == 0)
        })?;
        ensure!(
            self.pods("hello")?
                .iter()
                .any(|p| p["metadata"]["uid"] == original),
            "expected the previous pod to still be draining"
        );
        let (status, uid) = self.get("/hello?uid")?;
        ensure!(
            status == 200 && uid != original && self.same_pod(&uid)?,
            "reactivation did not reach a fresh pod"
        );
        self.idle()
    }

    pub fn failed_start(&self) -> Result<()> {
        self.idle()?;
        self.expect_hello()?;
        self.idle()?;
        thread::scope(|scope| -> Result<()> {
            let first = scope.spawn(|| self.get("/broken"));
            wait_for("broken guest running but unready", 15, || {
                Ok(self.pods("broken")?.iter().any(running_but_unready))
            })?;
            ensure!(join(first)?.0 == 503, "unready backend did not time out");
            let retry = scope.spawn(|| self.get("/broken"));
            let healthy = scope.spawn(|| self.expect_hello());
            while !healthy.is_finished() {
                let list = self.resource(&["deployments"])?;
                let deployments = list["items"].as_array().context("missing deployments")?;
                let replicas = |name: &str| {
                    deployments
                        .iter()
                        .find(|d| d["metadata"]["name"] == name)
                        .and_then(|d| d["spec"]["replicas"].as_u64())
                        .with_context(|| format!("missing {name} replica count"))
                };
                ensure!(
                    replicas("hello")? + replicas("broken")? <= 1,
                    "cold-start budget exceeded"
                );
                thread::sleep(Duration::from_millis(100));
            }
            join(healthy)?;
            ensure!(
                join(retry)?.0 == 503,
                "retry of unready route must return 503"
            );
            Ok(())
        })?;
        wait_for("failed workload to drain", 60, || {
            Ok(self.replicas("broken")? == 0 && self.pods("broken")?.is_empty())
        })?;
        self.idle()
    }

    pub fn deleted_during_start(&self) -> Result<()> {
        self.idle()?;
        thread::scope(|scope| -> Result<()> {
            let request = scope.spawn(|| self.get("/broken"));
            wait_for("a pod before deleting the starting deployment", 15, || {
                Ok(self.replicas("broken")? == 1 && !self.pods("broken")?.is_empty())
            })?;
            self.k(&["-n", NS, "delete", "deployment/broken"], None)?;
            ensure!(
                join(request)?.0 == 503,
                "expected 503 after deleting starting deployment"
            );
            Ok(())
        })?;
        self.expect_hello()?;
        self.idle()
    }

    fn container_statuses(&self) -> Result<Vec<Value>> {
        let pods = self.pods("activation")?;
        ensure!(pods.len() == 1, "expected one activation pod");
        Ok(serde_json::from_value(
            pods[0]["status"]["containerStatuses"].clone(),
        )?)
    }

    /// Restart only the controller and verify the gateway keeps its original container ID.
    fn restart_controller(&self) -> Result<()> {
        fn id<'a>(statuses: &'a [Value], name: &str) -> Result<&'a str> {
            statuses
                .iter()
                .find(|s| s["name"] == name)
                .and_then(|s| s["containerID"].as_str())
                .with_context(|| format!("missing {name} container ID"))
        }
        let old = self.container_statuses()?;
        let controller = id(&old, "controller")?;
        self.kill_controller(controller)?;
        wait_for(
            "replacement controller in the original gateway pod",
            60,
            || {
                let current = self.container_statuses()?;
                ensure!(
                    id(&current, "gateway")? == id(&old, "gateway")?,
                    "gateway unexpectedly restarted"
                );
                Ok(current.iter().any(|s| {
                    s["name"] == "controller"
                        && s["ready"] == true
                        && s["containerID"].as_str().is_some_and(|id| id != controller)
                }))
            },
        )
    }

    pub fn controller_restart(&self) -> Result<()> {
        self.idle()?;
        let (status, uid) = self.get("/hello?uid")?;
        ensure!(
            status == 200 && self.same_pod(&uid)?,
            "expected a warm guest"
        );
        self.restart_controller()?;
        ensure!(
            self.get("/hello?uid")? == (200, uid),
            "new controller did not serve the same warm guest"
        );
        self.restart_controller()?;
        self.idle()
    }
}
