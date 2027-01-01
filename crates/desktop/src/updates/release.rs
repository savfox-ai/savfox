// Adapted from Inkson under Apache-2.0.
// Copyright 2025-2026 The Arkret Project Authors
// This product includes software developed by the Arkret Project (https://arkret.dev).
//! Stable portable desktop bundles published by release.yml.
use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{install, platform};

pub(super) const API: &str = "https://api.github.com/repos/savfox-ai/savfox/releases/latest";
const LIMIT: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Package {
    pub tag: String,
    pub name: String,
    pub size: u64,
    pub(super) url: String,
    pub(super) digest: Option<String>,
}

fn select(
    release: &Release,
    current: &str,
    os: &str,
    arch: &str,
    setup: bool,
) -> Result<Option<Package>> {
    let tag = release.tag_name.clone();
    let version = Version::parse(tag.strip_prefix('v').context("tag")?)?;
    ensure!(
        !release.draft && !release.prerelease && version.pre.is_empty() && version.build.is_empty()
    );
    if !version.cmp_precedence(&Version::parse(current)?).is_gt() {
        return Ok(None);
    }
    let suffix = match (os, arch) {
        ("windows", "x86_64") if setup => "windows-x86_64-msvc-setup.exe",
        ("windows", "x86_64") => "windows-x86_64-msvc.zip",
        ("macos", "aarch64") => "macos-aarch64.tar.gz",
        ("macos", "x86_64") => "macos-x86_64.tar.gz",
        ("linux", "x86_64") => "linux-x86_64-gnu.tar.gz",
        _ => anyhow::bail!("unsupported platform"),
    };
    let name = format!("savfox-desktop-{tag}-{suffix}");
    let mut matched = release.assets.iter().filter(|a| a.name == name);
    let asset = matched.next().context("Missing desktop package")?;
    ensure!(matched.next().is_none(), "Ambiguous desktop package");
    ensure!((1..=LIMIT).contains(&asset.size));
    let digest = asset
        .digest
        .as_deref()
        .map(|s| s.strip_prefix("sha256:").context("digest"))
        .transpose()?
        .map(str::to_owned);
    if digest.is_none() {
        ensure!(
            release
                .assets
                .iter()
                .any(|a| a.name == format!("{name}.sha256"))
        );
    }
    let url = format!(
        "{}/releases/download/{tag}/{name}",
        env!("CARGO_PKG_REPOSITORY")
    );
    Ok(Some(Package {
        tag,
        name,
        size: asset.size,
        url,
        digest,
    }))
}

pub(super) enum Check {
    Unpublished,
    Current,
    Available(Package),
}

const MANIFEST: &str = "savfox-desktop-windows-manifest.json";

#[derive(Deserialize)]
struct Manifest {
    schema: u8,
    version: String,
    commit: String,
    packages: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    platform: String,
    target: String,
    kind: String,
    size: u64,
    sha256: String,
}

fn verify_manifest(bytes: &[u8], asset: &Asset, p: &Package, setup: bool) -> Result<()> {
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    ensure!(asset.size == bytes.len() as u64 && asset.digest.as_ref() == Some(&digest));
    let manifest: Manifest = serde_json::from_slice(bytes)?;
    ensure!(
        manifest.schema == 1
            && format!("v{}", manifest.version) == p.tag
            && manifest.commit.len() == 40
            && manifest.commit.bytes().all(|c| c.is_ascii_hexdigit())
    );
    let kind = if setup { "installer" } else { "portable" };
    let mut rows = manifest
        .packages
        .iter()
        .filter(|r| r.kind == kind && r.platform == "windows-amd64");
    let row = rows.next().context("Missing Windows package")?;
    ensure!(
        rows.next().is_none()
            && manifest
                .packages
                .iter()
                .filter(|r| r.name == row.name)
                .count()
                == 1
    );
    ensure!(
        row.target == "x86_64-pc-windows-msvc"
            && row.name == p.name
            && row.size == p.size
            && p.digest.as_ref() == Some(&row.sha256),
        "Release manifest mismatch"
    );
    Ok(())
}

pub(super) async fn check() -> Result<Check> {
    let client = platform::client()?;
    let bytes = match platform::bounded(&client, API, 2 * 1024 * 1024).await {
        Err(error)
            if error
                .downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(StatusCode::NOT_FOUND) =>
        {
            return Ok(Check::Unpublished);
        }
        result => result?,
    };
    let release: Release = serde_json::from_slice(&bytes)?;
    let setup = install::needs_setup()?;
    let Some(mut p) = select(
        &release,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        setup,
    )?
    else {
        return Ok(Check::Current);
    };
    if cfg!(windows) {
        let mut matches = release.assets.iter().filter(|a| a.name == MANIFEST);
        let asset = matches.next().context("Missing Windows manifest")?;
        ensure!(matches.next().is_none() && (1..=65536).contains(&asset.size));
        let url = format!(
            "{}/releases/download/{}/{MANIFEST}",
            env!("CARGO_PKG_REPOSITORY"),
            p.tag
        );
        let bytes = platform::bounded(&client, &url, 65536).await?;
        verify_manifest(&bytes, asset, &p, setup)?;
    } else if p.digest.is_none() {
        let bytes = platform::bounded(&client, &format!("{}.sha256", p.url), 512).await?;
        let text = std::str::from_utf8(&bytes)?.trim_end();
        p.digest = Some(
            text.strip_suffix(&format!("  {}", p.name))
                .context("checksum filename")?
                .to_owned(),
        );
    }
    ensure!(
        p.digest
            .as_ref()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    );
    p.digest = p.digest.map(|v| v.to_ascii_lowercase());
    Ok(Check::Available(p))
}

#[test]
fn stable_version_and_platform_match_release_workflow() {
    for (os, arch, suffix) in [
        ("windows", "x86_64", "windows-x86_64-msvc.zip"),
        ("macos", "aarch64", "macos-aarch64.tar.gz"),
        ("macos", "x86_64", "macos-x86_64.tar.gz"),
        ("linux", "x86_64", "linux-x86_64-gnu.tar.gz"),
    ] {
        let release = |tag: &str| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: format!("savfox-desktop-{tag}-{suffix}"),
                size: 42,
                digest: Some(format!("sha256:{}", "0".repeat(64))),
            }],
        };
        assert!(
            select(&release("v0.10.0"), "0.9.9", os, arch, false)
                .expect("valid test data")
                .is_some()
        );
        assert!(
            select(&release("v0.10.0"), "0.10.0", os, arch, false)
                .expect("valid test data")
                .is_none()
        );
        assert!(
            select(&release("v0.10.0"), "1.0.0", os, arch, false)
                .expect("valid test data")
                .is_none()
        );
        assert!(select(&release("v1.0.0-beta"), "0.1.0", os, arch, false).is_err());
        assert!(select(&release("v1.0.0"), "0.1.0", "windows", "aarch64", false).is_err());
    }
}

#[test]
fn windows_setup_must_match_release_and_manifest() -> Result<()> {
    use serde_json::json;
    let hash = "a".repeat(64);
    let name = "savfox-desktop-v1.0.0-windows-x86_64-msvc-setup.exe";
    let release = Release {
        tag_name: "v1.0.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![Asset {
            name: name.into(),
            size: 42,
            digest: Some(format!("sha256:{hash}")),
        }],
    };
    assert!(select(&release, "0.3.1", "windows", "x86_64", false).is_err());
    let p = select(&release, "0.3.1", "windows", "x86_64", true)?.context("missing installer")?;
    let row = json!({"name":name,"kind":"installer","sha256":hash,"size":42,"target":"x86_64-pc-windows-msvc","platform":"windows-amd64"});
    for duplicate in [false, true] {
        let rows = if duplicate {
            vec![row.clone(), row.clone()]
        } else {
            vec![row.clone()]
        };
        let bytes = serde_json::to_vec(
            &json!({"schema":1,"version":"1.0.0","commit":"b".repeat(40),"packages":rows}),
        )?;
        let manifest = Asset {
            name: MANIFEST.into(),
            size: bytes.len() as u64,
            digest: Some(format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))),
        };
        assert_eq!(
            verify_manifest(&bytes, &manifest, &p, true).is_ok(),
            !duplicate
        );
        assert!(verify_manifest(&bytes, &manifest, &p, false).is_err());
        assert!(verify_manifest(b"{}", &manifest, &p, true).is_err());
    }
    Ok(())
}
