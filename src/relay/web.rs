//! The web client that the relay serves.

use std::sync::LazyLock;

use crate::http_service::http::{Body, Request, Response};
use crate::http_service::session::sha256_hex;

const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub struct Asset {
    path: &'static str,
    kind: &'static str,
    text: &'static str,
}

static ASSETS: [Asset; 4] = [
    Asset { path: "/", kind: "text/html; charset=utf-8", text: include_str!("../../assets/relay/index.html") },
    Asset { path: "/app.js", kind: "text/javascript; charset=utf-8", text: include_str!("../../assets/relay/app.js") },
    Asset { path: "/style.css", kind: "text/css; charset=utf-8", text: include_str!("../../assets/relay/style.css") },
    Asset { path: "/icon.svg", kind: "image/svg+xml", text: include_str!("../../assets/relay/icon.svg") },
];

static TAGS: LazyLock<[String; 4]> = LazyLock::new(|| ASSETS.each_ref().map(|asset| format!("\"{}\"", &sha256_hex(asset.text)[..32])));

/// The place of an asset in the list, for a method that reads.
pub fn find(method: &str, path: &str) -> Option<usize> {
    if !matches!(method, "GET" | "HEAD") {
        return None;
    }
    ASSETS.iter().position(|asset| asset.path == path)
}

fn unchanged(request: &Request, tag: &str) -> bool {
    let presented = request.headers.get("if-none-match").unwrap_or_default();
    presented.split(',').any(|value| value.trim().trim_start_matches("W/") == tag)
}

pub fn answer(index: usize, request: &Request) -> Response {
    let (asset, tag) = (&ASSETS[index], &TAGS[index]);
    let mut response = Response::empty(200)
        .with_header("content-type", asset.kind)
        .with_header("cache-control", "no-cache")
        .with_header("content-security-policy", POLICY)
        .with_header("referrer-policy", "no-referrer")
        .with_header("x-content-type-options", "nosniff")
        .with_header("etag", tag.clone());
    if unchanged(request, tag) {
        response.status = 304;
        return response;
    }
    response.body = Body::Full(asset.text.as_bytes().to_vec());
    response
}
