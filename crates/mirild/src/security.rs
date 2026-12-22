//! Request guard: Host allowlist (DNS rebinding) and Origin allowlist (CORS).
//!
//! A web page can make the browser send requests to `127.0.0.1:<port>`.
//! Two checks stop it from using the API:
//!
//! - **Host**: a rebinding attack points the attacker's DNS name at
//!   127.0.0.1, so the browser treats the daemon as same-origin, but the
//!   Host header still carries the attacker's name. Only loopback names
//!   (plus configured ones) are served.
//! - **Origin**: browsers attach `Origin` to cross-site requests, including
//!   "simple" multipart POSTs that skip CORS preflight. Any request with an
//!   Origin outside the allowlist is refused outright (not merely left
//!   without CORS headers), so a page cannot even trigger work blindly.
//!   Native clients (curl, SDKs) send no Origin and are unaffected.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

#[derive(Clone, Default)]
pub struct Security {
    hosts: Arc<Vec<String>>,
    origins: Arc<Vec<String>>,
}

impl Security {
    /// `extra_hosts` adds to the loopback names; `origins` are exact
    /// `scheme://host[:port]` strings (no wildcards).
    pub fn new(extra_hosts: &[String], origins: &[String]) -> Self {
        let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "[::1]"]
            .into_iter()
            .map(String::from)
            .collect();
        hosts.extend(extra_hosts.iter().map(|h| normalize_host(h)));
        Self {
            hosts: Arc::new(hosts),
            origins: Arc::new(
                origins
                    .iter()
                    .map(|o| o.trim_end_matches('/').to_ascii_lowercase())
                    .collect(),
            ),
        }
    }

    pub fn host_allowed(&self, host_header: &str) -> bool {
        let h = normalize_host(host_header);
        self.hosts.contains(&h)
    }

    pub fn origin_allowed(&self, origin: &str) -> bool {
        let o = origin.to_ascii_lowercase();
        self.origins.contains(&o)
    }
}

/// Lowercase, drop the port and a trailing dot; IPv6 literals keep brackets.
fn normalize_host(h: &str) -> String {
    let h = h.trim().to_ascii_lowercase();
    let host = if h.starts_with('[') {
        match h.find(']') {
            Some(end) => h[..=end].to_string(),
            None => h,
        }
    } else if h.matches(':').count() > 1 {
        format!("[{h}]") // bare IPv6 in config
    } else {
        h.split(':').next().unwrap_or_default().to_string()
    };
    host.trim_end_matches('.').to_string()
}

fn deny(msg: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "application/json")],
        format!(r#"{{"error":{{"message":"{msg}","type":"forbidden"}}}}"#),
    )
        .into_response()
}

pub async fn guard(State(sec): State<Security>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()));
    if !host.is_some_and(|h| sec.host_allowed(&h)) {
        return deny("host not allowed (add it to [daemon] allowed_hosts)");
    }

    let origin = req.headers().get(header::ORIGIN).cloned();
    if let Some(o) = &origin {
        if !o.to_str().is_ok_and(|o| sec.origin_allowed(o)) {
            return deny("origin not allowed (add it to [daemon] cors_origins)");
        }
        if req.method() == Method::OPTIONS {
            return preflight(o.clone());
        }
    }

    let mut resp = next.run(req).await;
    if let Some(o) = origin {
        let h = resp.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
        h.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    resp
}

fn preflight(origin: HeaderValue) -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, origin),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, DELETE"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type, authorization, x-miril-priority"),
            ),
            (
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static("600"),
            ),
            (header::VARY, HeaderValue::from_static("Origin")),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_allowlist() {
        let s = Security::new(&["miril.lan".into(), "::2".into()], &[]);
        for ok in [
            "localhost",
            "localhost:7341",
            "LOCALHOST.",
            "127.0.0.1:7341",
            "[::1]:7341",
            "[::1]",
            "miril.lan:80",
            "[::2]:1",
        ] {
            assert!(s.host_allowed(ok), "{ok} refused");
        }
        for bad in [
            "evil.com",
            "localhost.evil.com",
            "127.0.0.1.nip.io",
            "127.0.0.2",
            "0.0.0.0",
            "",
            "[::1",
            "attacker.miril.lan",
        ] {
            assert!(!s.host_allowed(bad), "{bad} allowed");
        }
    }

    #[test]
    fn origin_allowlist_is_exact() {
        let s = Security::new(&[], &["http://localhost:5173/".into()]);
        assert!(s.origin_allowed("http://localhost:5173"));
        assert!(!s.origin_allowed("http://localhost:5174"));
        assert!(!s.origin_allowed("null"));
        assert!(!Security::default().origin_allowed("http://localhost:5173"));
    }
}
