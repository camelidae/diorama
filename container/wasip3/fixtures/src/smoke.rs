use crate::output;
use anyhow::{Result, ensure};
use serde_json::json;
use std::{
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn run(repository: &str) -> Result<()> {
    let prefix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    for (n, (tag, wasi, policy)) in [
        ("single", true, "Always"),
        ("indexed", true, "Always"),
        ("mixed", true, "Always"),
        ("mixed", false, "IfNotPresent"),
        ("mixed", true, "IfNotPresent"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("p3-{prefix}-{n}");
        let mut container = json!({
            "name": "probe",
            "image": format!("{repository}:{tag}"),
            "imagePullPolicy": policy,
            "resources": {"limits": {"memory": "128Mi", "cpu": "500m"}}
        });
        if wasi {
            container["args"] = json!(["hello", "from-pod"]);
            container["env"] = json!([{"name":"P3_TEST","value":"from-env"}]);
        } else {
            container["command"] = json!(["/bin/sh", "-c", "echo native-ok"]);
        }
        let mut spec = json!({"restartPolicy":"Never","containers":[container]});
        if wasi {
            spec["runtimeClassName"] = json!("wasmtime");
        }
        let pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":name},"spec":spec});
        output(
            Command::new("kubectl").args(["apply", "-f", "-"]),
            Some(&pod.to_string()),
        )?;
        let result = (|| -> Result<()> {
            output(
                Command::new("kubectl").args([
                    "wait",
                    "--for=jsonpath={.status.phase}=Succeeded",
                    &format!("pod/{name}"),
                    "--timeout=120s",
                ]),
                None,
            )?;
            let logs = output(Command::new("kubectl").args(["logs", &name]), None)?;
            let expected: &[&str] = if wasi {
                &["hello from WASI 0.3", "arg=from-pod", "env=from-env"]
            } else {
                &["native-ok"]
            };
            ensure!(
                expected.iter().all(|text| logs.contains(text)),
                "unexpected logs for {name}: {logs}"
            );
            println!("PASS {tag} wasi={wasi} policy={policy}: {logs}");
            Ok(())
        })();
        let cleanup = output(
            Command::new("kubectl").args(["delete", "pod", &name, "--wait=false"]),
            None,
        );
        result?;
        cleanup?;
    }
    Ok(())
}
