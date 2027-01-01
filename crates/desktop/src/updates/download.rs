// Adapted from Inkson under Apache-2.0.
// Copyright 2025-2026 The Arkret Project Authors
// This product includes software developed by the Arkret Project (https://arkret.dev).
//! Release metadata and bounded, independently positioned HTTP range streams.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use futures_util::future::try_join_all;
use reqwest::{Client, Response, StatusCode, header};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::Package;

pub(super) fn client() -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .user_agent(concat!("Savfox-Desktop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(1800))
        .build()?)
}

pub(super) async fn bounded(client: &Client, url: &str, max: usize) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= max);
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn request(client: &Client, p: &Package, start: u64, end: u64) -> Result<Response> {
    let mut get = client
        .get(&p.url)
        .header(header::ACCEPT_ENCODING, "identity");
    if end - start < p.size {
        get = get.header(header::RANGE, format!("bytes={start}-{}", end - 1));
    }
    Ok(get.send().await?.error_for_status()?)
}

async fn write(
    response: Response,
    tmp: &tempfile::NamedTempFile,
    start: u64,
    end: u64,
    total: u64,
    progress: &(impl Fn(u64) + Sync),
) -> Result<()> {
    let mut response = response;
    if end - start == total {
        ensure!(response.status() == StatusCode::OK);
    } else {
        ensure!(response.status() == StatusCode::PARTIAL_CONTENT);
        let expected = format!("bytes {start}-{}/{total}", end - 1);
        ensure!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .is_some_and(|v| v == expected.as_str())
        );
    }
    ensure!(response.content_length().is_none_or(|n| n == end - start));
    let mut out = tokio::fs::File::from_std(tmp.reopen()?);
    out.seek(std::io::SeekFrom::Start(start)).await?;
    let mut offset = start;
    while let Some(bytes) = response.chunk().await? {
        offset += bytes.len() as u64;
        ensure!(offset <= end);
        out.write_all(&bytes).await?;
        progress(bytes.len() as u64);
    }
    ensure!(offset == end);
    out.flush().await?;
    Ok(())
}

async fn verify(path: &Path, p: &Package) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    ensure!(file.metadata().await?.len() == p.size);
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(
        p.digest.as_deref() == Some(hex::encode(hash.finalize()).as_str()),
        "SHA-256 mismatch"
    );
    Ok(())
}

pub(super) fn installer(p: &Package) -> PathBuf {
    crate::data_dir().join("updates").join(&p.name)
}

pub(super) async fn fetch(
    p: &Package,
    parallel: u8,
    progress: impl Fn(u64) + Send + Sync,
) -> Result<PathBuf> {
    let dir = crate::data_dir().join("updates");
    ensure!(dir.is_absolute());
    tokio::fs::create_dir_all(&dir).await?;
    download(&client()?, p, &dir, parallel, progress).await
}

async fn download(
    client: &Client,
    p: &Package,
    dir: &Path,
    parallel: u8,
    progress: impl Fn(u64) + Send + Sync,
) -> Result<PathBuf> {
    let path = dir.join(&p.name);
    if verify(&path, p).await.is_ok() {
        return Ok(path);
    }
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    let count = u64::from(parallel.clamp(1, 20)).min(p.size);
    let end = p.size / count;
    // Reuse the first response when a server ignores Range.
    let first = request(client, p, 0, end).await?;
    if first.status() == StatusCode::OK {
        write(first, &tmp, 0, p.size, p.size, &progress).await?;
    } else {
        let file = &tmp;
        let report = &progress;
        let rest = try_join_all((1..count).map(|i| async move {
            let start = p.size * i / count;
            let stop = p.size * (i + 1) / count;
            write(
                request(client, p, start, stop).await?,
                file,
                start,
                stop,
                p.size,
                report,
            )
            .await
        }));
        tokio::try_join!(write(first, &tmp, 0, end, p.size, &progress), rest)?;
    }
    verify(tmp.path(), p).await?;
    tmp.persist(&path)?;
    Ok(path)
}

pub(super) async fn cached(p: &Package) -> bool {
    verify(&installer(p), p).await.is_ok()
}

#[cfg(test)]
mod tests;
