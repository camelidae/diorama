//! Check all locked versions against the unaffected and patched `RustSec` ranges.

use semver::{Version, VersionReq};
use serde::Deserialize;

#[derive(Deserialize)]
struct Lockfile {
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
}

fn check_versions(name: &str, advisory: &str, safe_ranges: &[&str]) -> crate::Result<()> {
    let lock: Lockfile = toml::from_str(include_str!("../../../Cargo.lock"))?;
    let ranges = safe_ranges
        .iter()
        .map(|range| VersionReq::parse(range))
        .collect::<Result<Vec<_>, _>>()?;
    let mut matched = 0usize;
    for package in lock.package.iter().filter(|package| package.name == name) {
        matched += 1;
        let version = Version::parse(&package.version)?;
        assert!(
            ranges.iter().any(|range| range.matches(&version)),
            "{name} {version} is affected by {advisory}. Safe versions: {}",
            safe_ranges.join(" or ")
        );
    }
    assert!(matched > 0, "expected {name} to appear in Cargo.lock");
    Ok(())
}

#[test]
fn kube_client_cluster_ca_trust() -> crate::Result<()> {
    check_versions(
        "kube-client",
        "RUSTSEC-2026-0600",
        &["<0.64.0", ">=4.2.1, <5.0.0", ">=5.2.0"],
    )
}

#[test]
fn rustix_xattr_buffer_initialization() -> crate::Result<()> {
    check_versions("rustix", "RUSTSEC-2026-0486", &["<1.0.0", ">=1.1.6"])
}

#[test]
fn url_nested_blob_origin() -> crate::Result<()> {
    check_versions("url", "RUSTSEC-2026-0592", &[">=2.5.9"])
}
