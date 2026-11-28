mod e2e;
mod oci;
mod smoke;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

#[derive(Parser)]
#[command(about = "Run Diorama WASI fixtures on disposable infrastructure")]
struct Cli {
    #[command(subcommand)]
    command: Fixture,
}

#[derive(Subcommand)]
enum Fixture {
    /// Package a P3 component as a single-platform OCI archive.
    Image {
        wasm: PathBuf,
        output: PathBuf,
        #[arg(default_value = "localhost/diorama-p3-probe:dev")]
        name: String,
    },
    /// Publish single, indexed, and mixed-platform probe tags.
    Registry {
        probe: PathBuf,
        native: PathBuf,
        registry: reqwest::Url,
    },
    /// Exercise all probe tags on the current kubectl context.
    Smoke { repository: String },
    /// Run the scale-to-zero acceptance suite on a new local node.
    E2e(e2e::Options),
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Fixture::Image { wasm, output, name } => oci::image(&wasm, &output, &name),
        Fixture::Registry {
            probe,
            native,
            registry,
        } => oci::publish(&probe, &native, registry),
        Fixture::Smoke { repository } => smoke::run(&repository),
        Fixture::E2e(options) => e2e::run(options),
    }
}

/// Capture stdout for machine-readable results and leave diagnostics on stderr.
/// Arguments may contain credentials, so report only the program on failure.
fn output(command: &mut Command, input: Option<&str>) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    let written = input
        .map(|s| child.stdin.take().unwrap().write_all(s.as_bytes()))
        .transpose();
    let result = child.wait_with_output()?;
    ensure!(
        result.status.success(),
        "{program} exited with {}",
        result.status
    );
    written?;
    Ok(String::from_utf8(result.stdout)?.trim_end().to_string())
}
