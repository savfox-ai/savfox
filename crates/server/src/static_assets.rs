use rust_embed::Embed;
use salvo::prelude::*;

#[derive(Embed)]
#[folder = "static"]
struct StaticAssets;

/// Bundle URLs are stable across releases. Revalidate even the SPA fallback
/// so clients never mix a cached JS loader with a new WASM module.
#[handler]
pub(crate) async fn spa_handler(req: &mut Request, res: &mut Response) {
    let path = req.uri().path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let (path, file) = if let Some(file) = StaticAssets::get(path) {
        (path, file)
    } else {
        let Some(index) = StaticAssets::get("index.html") else {
            res.status_code(StatusCode::NOT_FOUND);
            return;
        };
        ("index.html", index)
    };
    let etag = format!("\"{}\"", hex::encode(file.metadata.sha256_hash()));
    res.headers_mut().insert(
        "cache-control",
        salvo::http::header::HeaderValue::from_static("no-cache"),
    );
    res.headers_mut()
        .insert("etag", etag.parse().expect("quoted hexadecimal ETag"));
    if req
        .headers()
        .get_all("if-none-match")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
    {
        res.status_code(StatusCode::NOT_MODIFIED);
        return;
    }
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    res.headers_mut().insert(
        "content-type",
        mime.as_ref().parse().expect("valid MIME header"),
    );
    match file.data {
        std::borrow::Cow::Borrowed(bytes) => res.write_body(bytes),
        std::borrow::Cow::Owned(bytes) => res.write_body(bytes),
    }
    .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires canonical scripts/build-web.ps1 artifacts"]
    async fn built_frontend_assets_are_served_with_spa_fallback() {
        let static_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
        let index = std::fs::read(static_dir.join("index.html"))
            .expect("run scripts/build-web.ps1 before this verification");
        assert!(!index.is_empty());
        let script = StaticAssets::iter()
            .find(|path| path.ends_with(".js"))
            .expect("canonical frontend has JavaScript");
        let wasm = StaticAssets::iter()
            .find(|path| path.ends_with(".wasm"))
            .expect("canonical frontend has WebAssembly");
        for path in ["/", "/channels", script.as_ref(), wasm.as_ref()] {
            let mut request = Request::new();
            *request.uri_mut() = format!("/{}", path.trim_start_matches('/'))
                .parse()
                .unwrap();
            let mut response = Response::new();
            spa_handler
                .handle(
                    &mut request,
                    &mut Depot::new(),
                    &mut response,
                    &mut FlowCtrl::new(Vec::new()),
                )
                .await;
            assert_eq!(
                response.status_code.unwrap_or(StatusCode::OK),
                StatusCode::OK
            );
            let expected = if path == "/" || path == "/channels" {
                index.clone()
            } else {
                std::fs::read(static_dir.join(path)).unwrap()
            };
            let salvo::http::ResBody::Once(body) = response.take_body() else {
                panic!("the static response must contain the exact generated artifact");
            };
            assert_eq!(body.as_ref(), expected.as_slice());
            assert!(response.headers().contains_key("content-type"));
            assert_eq!(response.headers()["cache-control"], "no-cache");
            let tag = response.headers()["etag"].to_str().unwrap();
            request.headers_mut().insert(
                "if-none-match",
                format!("\"old\", W/{tag}").parse().unwrap(),
            );
            let mut cached = Response::new();
            spa_handler
                .handle(
                    &mut request,
                    &mut Depot::new(),
                    &mut cached,
                    &mut FlowCtrl::new(Vec::new()),
                )
                .await;
            assert_eq!(cached.status_code, Some(StatusCode::NOT_MODIFIED));
            assert_eq!(cached.headers()["etag"], tag);
            assert!(matches!(cached.take_body(), salvo::http::ResBody::None));
        }
    }
}
