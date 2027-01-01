// Adapted from Inkson under Apache-2.0.
// Copyright 2025-2026 The Arkret Project Authors
// This product includes software developed by the Arkret Project (https://arkret.dev).
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::Barrier;

use super::*;

const CONTENT: &str = "0123456789abcde";
async fn fixture(mode: &'static str) -> (Client, Package) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback download fixture");
    let url = format!(
        "http://{}/installer",
        listener.local_addr().expect("loopback download fixture")
    );
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .expect("loopback download fixture");
    let p = Package {
        tag: "v1.0.0".into(),
        name: "installer".into(),
        size: CONTENT.len() as u64,
        url,
        digest: Some(hex::encode(Sha256::digest(CONTENT.as_bytes()))),
    };
    tokio::spawn(async move {
        let count = if matches!(mode, "parallel" | "stall") {
            4
        } else {
            1
        };
        let barrier = Arc::new(Barrier::new(count));
        for _ in 0..count {
            let (mut sock, _) = listener.accept().await.expect("loopback download fixture");
            let barrier = barrier.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                while !buf.ends_with(b"\r\n\r\n") {
                    buf.push(sock.read_u8().await.expect("loopback download fixture"));
                }
                let request = String::from_utf8(buf)
                    .expect("loopback download fixture")
                    .to_lowercase();
                if mode == "single" || mode == "fallback" {
                    assert_eq!(request.contains("range: bytes="), mode == "fallback");
                    sock.write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{CONTENT}")
                            .as_bytes(),
                    )
                    .await
                    .expect("loopback download fixture");
                    return;
                }
                let range = request
                    .split("range: bytes=")
                    .nth(1)
                    .expect("loopback download fixture")
                    .lines()
                    .next()
                    .expect("loopback download fixture");
                let (a, b) = range.split_once('-').expect("loopback download fixture");
                let body = &CONTENT[a.parse::<usize>().expect("loopback download fixture")
                    ..=b.parse::<usize>().expect("loopback download fixture")];
                let total = if mode == "wrong" { 16 } else { 15 };
                sock.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {range}/{total}\r\n\r\n",body.len()).as_bytes()).await.expect("loopback download fixture");
                // No body can complete until every range has been requested.
                barrier.wait().await;
                let mut bytes = body.as_bytes();
                if mode == "stall" {
                    // Keep every range alive with a partially written response.
                    // Closing the listener after the first range would fail fast.
                    sock.write_all(&bytes[..1])
                        .await
                        .expect("loopback download fixture");
                    bytes = &bytes[1..];
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                let _ = sock.write_all(bytes).await;
            });
        }
    });
    (client, p)
}

#[tokio::test]
async fn parallel_ranges_single_stream_and_ignored_range() {
    for mode in ["parallel", "single", "fallback"] {
        let (client, p) = fixture(mode).await;
        let dir = tempfile::tempdir().expect("loopback download fixture");
        let count = std::sync::atomic::AtomicU64::new(0);
        let path = download(
            &client,
            &p,
            dir.path(),
            if mode == "single" { 1 } else { 4 },
            |n| {
                count.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .await
        .expect("loopback download fixture");
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), p.size);
        assert_eq!(
            std::fs::read_to_string(&path).expect("loopback download fixture"),
            CONTENT
        );
        std::fs::write(&path, "X123456789abcde").expect("loopback download fixture");
        assert!(verify(&path, &p).await.is_err());
    }
}

#[tokio::test]
async fn invalid_range_bad_digest_and_cancellation_never_publish() {
    for mode in ["wrong", "fallback", "stall"] {
        let (client, mut p) = fixture(mode).await;
        if mode == "fallback" {
            p.digest = Some("0".repeat(64));
        }
        let dir = tempfile::tempdir().expect("loopback download fixture");
        let received = std::sync::atomic::AtomicU64::new(0);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            download(&client, &p, dir.path(), 4, |n| {
                received.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            }),
        )
        .await;
        if mode == "stall" {
            assert!(result.is_err());
            assert_eq!(received.load(std::sync::atomic::Ordering::Relaxed), 4);
        } else {
            assert!(result.expect("loopback download fixture").is_err());
        }
        assert_eq!(
            std::fs::read_dir(dir.path())
                .expect("loopback download fixture")
                .count(),
            0
        );
    }
}
