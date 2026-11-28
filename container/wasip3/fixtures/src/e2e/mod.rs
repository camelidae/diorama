//! Acceptance cases run against one disposable node and its private kubeconfig.
mod cases;
mod node;

use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use node::Node;
use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Case {
    All,
    Lifecycle,
    Recovery,
    Deletion,
    Restart,
}

#[derive(Args)]
pub struct Options {
    node_image: String,
    activation_binary: PathBuf,
    guest_wasm: PathBuf,
    #[arg(long, value_enum, default_value = "all")]
    case: Case,
}

fn wait_for(
    description: &str,
    seconds: u64,
    mut observe: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if observe()? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("timed out waiting for {description}")
}

pub fn run(options: Options) -> Result<()> {
    let mut node = Node::new()?;
    let result = (|| -> Result<()> {
        node.install(
            &options.node_image,
            &options.activation_binary,
            &options.guest_wasm,
        )?;
        for (case, test) in [
            (Case::Lifecycle, Node::lifecycle as fn(&Node) -> Result<()>),
            (Case::Recovery, Node::failed_start),
            (Case::Deletion, Node::deleted_during_start),
            (Case::Restart, Node::controller_restart),
        ] {
            if options.case == Case::All || options.case == case {
                test(&node)?;
                println!("PASS {}", case.to_possible_value().unwrap().get_name());
            }
        }
        Ok(())
    })();
    if result.is_err() {
        node.diagnostics();
    }
    result
}
