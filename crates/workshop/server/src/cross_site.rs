//! Cross-site request blocking and Content-Security-Policy headers for
//! the loopback workshop server.
//!
//! Any webpage the user visits can issue requests to `127.0.0.1`, so
//! without these checks the workspace-write and WebSocket endpoints are
//! open to CSRF and DNS rebinding. Three layers close the hole. The
//! [`guard`] middleware wraps the API router: it refuses any request a
//! browser marks `Sec-Fetch-Site: cross-site`, refuses any request whose
//! `Host` names a non-loopback authority (a DNS-rebound page's requests
//! are same-origin under Sec-Fetch and can declare any content type, so
//! the attacker's hostname in `Host` is the one signal rebinding cannot
//! forge), and requires body-bearing requests to declare
//! `application/json`, which forces a CORS preflight no cross-site page
//! passes. WebSocket upgrades bypass Sec-Fetch in older browsers, so all
//! three upgrade handlers additionally check the `Origin`. The `/ws` and
//! `/agents/ws` handlers use [`origin_allowed`]: an `Origin` header, when
//! present, must be a loopback http(s) origin - which admits both the
//! desktop app webview (it loads the workshop's own loopback URL) and a
//! browser tab on the workshop's address, and refuses every foreign site.
//! The `/v1/realtime` handler is stricter: a browser `Origin` must match
//! the request's own authority, host and port. A request with no `Origin`
//! is a native client, not a browser, and passes. A fourth layer, when the
//! server has a token (`ServerConfig::token`, which the desktop app makes
//! per start), refuses every API request and WebSocket upgrade that carries
//! neither the `workshop-token` cookie nor the `tkn` query parameter with
//! it, so another local account cannot reach the API; [`remember`] sets the
//! cookie on the response to a request that brings the right `tkn`, which
//! is how the desktop app's window gets it. `/health` and the UI assets
//! stay outside the guard so the desktop app probe and heartbeat keep
//! working.
//!
//! The desktop app loads the UI as an External-origin Tauri webview, so
//! the page's Content-Security-Policy is the server's to set via
//! [`csp_header`]: there is no `tauri.conf.json` CSP for a remote
//! document. The policy keeps the SPA self-contained - scripts and
//! workers from this origin only - while `connect-src` admits the two
//! IPC endpoints Tauri calls from an External origin (`ipc:` on the
//! custom-protocol platforms, `http://ipc.localhost` under WebView2) and
//! one `ws://` source naming the loopback authority the request came
//! to, for WebKit releases that do not count WebSockets under `'self'`; a
//! non-loopback or IPv6 authority gets none, so a page's sockets reach only
//! its own server and the token cookie reaches no other loopback listener.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use url::{Host, Url};

use crate::error::AppError;

const POLICY: [&str; 2] = [
    "default-src 'self'; script-src 'self'; \
     style-src 'self' 'unsafe-inline'; \
     connect-src 'self' ipc: http://ipc.localhost",
    "; img-src 'self' data: blob: https:; \
     worker-src 'self'; object-src 'none'; base-uri 'none'; \
     frame-ancestors 'none'",
];

const POLICY_FRAMEABLE: [&str; 2] = [
    "default-src 'self'; script-src 'self'; \
     style-src 'self' 'unsafe-inline'; \
     connect-src 'self' ipc: http://ipc.localhost",
    "; img-src 'self' data: blob: https:; \
     worker-src 'self'; object-src 'none'; base-uri 'none'; \
     frame-ancestors 'self'",
];

/// Middleware stamping `Content-Security-Policy` on every response,
/// including error envelopes. The proxied config SPA (`/gateway/config/`)
/// receives the self-frameable variant; everything else forbids framing.
pub(crate) async fn csp_header(request: Request, next: Next) -> Response {
    let [before, after] = if request.uri().path().starts_with("/gateway/config/") {
        POLICY_FRAMEABLE
    } else {
        POLICY
    };
    let socket = page_socket(&request).unwrap_or_default();
    let mut response = next.run(request).await;
    if let Ok(policy) = HeaderValue::from_str(&format!("{before}{socket}{after}")) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}

fn page_socket(request: &Request) -> Option<String> {
    let authority = match request.uri().authority() {
        Some(authority) => authority.as_str(),
        None => request.headers().get(header::HOST)?.to_str().ok()?,
    };
    let url = Url::parse(&format!("ws://{authority}")).ok()?;
    let host = url
        .host()
        .filter(|host| is_loopback_host(host) && !matches!(host, Host::Ipv6(_)))?;
    Some(match url.port() {
        Some(port) => format!(" ws://{host}:{port}"),
        None => format!(" ws://{host}"),
    })
}

/// The cookie that carries the workshop token.
pub const TOKEN_COOKIE: &str = "workshop-token";

/// The query parameter that carries the workshop token.
pub const TOKEN_QUERY: &str = "tkn";
/// Refuses cross-site requests, rebound hosts, and non-JSON bodies on the
/// API router.
///
/// A request with `Sec-Fetch-Site: cross-site` or naming a
/// non-loopback `Host` answers 403; a POST, PUT, or PATCH whose
/// `Content-Type` is not `application/json` answers 415. When the server
/// has a token, a request that carries neither the token cookie nor `tkn`
/// answers 401 first. Everything else passes through.
pub(crate) async fn guard(
    State(token): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(token) = &token
        && !carries(&request, token)
    {
        return AppError::Unauthorized.into_response();
    }
    if request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site.as_bytes().eq_ignore_ascii_case(b"cross-site"))
    {
        return AppError::CrossSite.into_response();
    }
    if !host_is_loopback(&request) {
        return AppError::CrossSite.into_response();
    }
    let has_body = [Method::POST, Method::PUT, Method::PATCH].contains(request.method());
    if has_body && !declares_json(request.headers()) {
        return AppError::NotJson.into_response();
    }
    next.run(request).await
}

pub(crate) async fn remember(
    State(token): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    let offered = token
        .as_deref()
        .filter(|token| query_token(&request).is_some_and(|offered| same(offered, token)))
        .and_then(|token| {
            HeaderValue::from_str(&format!(
                "{TOKEN_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/"
            ))
            .ok()
        });
    let mut response = next.run(request).await;
    if let Some(cookie) = offered {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

pub(crate) fn without_token(query: &str) -> String {
    query
        .split('&')
        .filter(|pair| offered_in(pair).is_none())
        .collect::<Vec<_>>()
        .join("&")
}

fn carries(request: &Request, token: &str) -> bool {
    query_token(request).is_some_and(|offered| same(offered, token))
        || request
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().strip_prefix(TOKEN_COOKIE)?.strip_prefix('='))
            .any(|offered| same(offered, token))
}

fn query_token(request: &Request) -> Option<&str> {
    request.uri().query()?.split('&').find_map(offered_in)
}

fn offered_in(pair: &str) -> Option<&str> {
    pair.strip_prefix(TOKEN_QUERY)?.strip_prefix('=')
}

fn same(offered: &str, token: &str) -> bool {
    offered.len() == token.len()
        && offered
            .bytes()
            .zip(token.bytes())
            .fold(0, |differs, (left, right)| differs | (left ^ right))
            == 0
}

/// Whether the request's authority is loopback, closing DNS rebinding: a
/// page on a rebound hostname reaches this server with same-origin
/// Sec-Fetch metadata and a freely chosen content type, but its `Host`
/// still holds the attacker's name. The URI authority (HTTP/2,
/// absolute-form) wins over the `Host` header. A request naming no
/// authority at all passes - browsers always send `Host`, so that is a
/// native client.
fn host_is_loopback(request: &Request) -> bool {
    let authority = match request.uri().authority() {
        Some(authority) => authority.as_str(),
        None => match request.headers().get(header::HOST) {
            Some(host) => match host.to_str() {
                Ok(host) => host,
                Err(_) => return false,
            },
            None => return true,
        },
    };
    if authority.contains('@') {
        return false;
    }
    let Ok(parsed) = authority.parse::<Authority>() else {
        return false;
    };
    if parsed.port().is_some() && parsed.port_u16().is_none() {
        return false;
    }
    let host = parsed.host();
    if let Some(ip_literal) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        ip_literal
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback())
    } else if let Ok(ip) = host.parse::<IpAddr>() {
        ip.is_loopback()
    } else {
        host.eq_ignore_ascii_case("localhost")
    }
}

/// Whether the request declares an `application/json` body, ignoring
/// parameters such as `charset`.
fn declares_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim())
        .is_some_and(|essence| essence.eq_ignore_ascii_case("application/json"))
}

/// Whether a WebSocket upgrade's `Origin` is acceptable: absent (a native
/// client), or a loopback http(s) origin - the desktop app webview and the
/// workshop's own browser-tab origin are both loopback.
pub(crate) fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    origin.to_str().is_ok_and(is_loopback_origin)
}

pub(crate) fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(address) => address.is_loopback(),
        url::Host::Ipv6(address) => address.is_loopback(),
        url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
    }
}

/// Whether `origin` parses as an http(s) URL whose host is loopback. The
/// opaque `null` origin (sandboxed iframes) does not parse and is refused.
fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = Url::parse(origin) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.host().as_ref().is_some_and(is_loopback_host)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tokio_tungstenite::tungstenite;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tower::ServiceExt;
    use workshop_gateway::ResolvedGateway;

    use super::*;
    use crate::app::test_helpers::{body_bytes, config_for, state_for};
    use crate::app::{router, state_with_gateway};

    const LOOPBACK_ORIGINS: &[&str] = &[
        "http://127.0.0.1:7910",
        "http://127.5.0.1",
        "http://localhost:7910",
        "http://LOCALHOST",
        "http://[::1]:7910",
        "https://127.0.0.1",
    ];

    const REFUSED_ORIGINS: &[&str] = &[
        "https://evil.example",
        "http://192.168.1.10:7910",
        "https://localhost.evil.example",
        "file:///etc/passwd",
        "null",
        "",
    ];

    /// Fetches `uri` against the composed router and returns the response.
    async fn get(uri: &str) -> axum::response::Response {
        let (state, _state_dir) = state_for("http://127.0.0.1:1");
        router(state)
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("static request parts are valid"),
            )
            .await
            .expect("the router is infallible")
    }

    #[test]
    fn loopback_origins_are_allowed() {
        for origin in LOOPBACK_ORIGINS {
            assert!(is_loopback_origin(origin), "{origin} must be allowed");
        }
    }

    #[test]
    fn foreign_and_malformed_origins_are_refused() {
        for origin in REFUSED_ORIGINS {
            assert!(!is_loopback_origin(origin), "{origin} must be refused");
        }
    }

    #[test]
    fn an_absent_origin_is_a_native_client_and_passes() {
        assert!(origin_allowed(&HeaderMap::new()));
    }

    /// Reads the `error.code` of a JSON error envelope.
    async fn envelope_code(response: axum::response::Response) -> String {
        let body = body_bytes(response).await;
        let json: serde_json::Value = serde_json::from_slice(&body).expect("the body is JSON");
        json["error"]["code"]
            .as_str()
            .expect("the envelope includes a code")
            .to_owned()
    }

    #[tokio::test]
    async fn cross_site_requests_are_refused_and_health_stays_exempt() {
        let (state, _state_dir) = state_for("http://127.0.0.1:1");
        let app = router(state);
        for path in ["/v1/models", "/ws", "/workspace/tree"] {
            let request = Request::builder()
                .uri(path)
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .expect("static request parts are valid");
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("the router is infallible");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "for {path}");
            assert_eq!(envelope_code(response).await, "cross_site", "for {path}");
        }
        for site in ["same-origin", "none"] {
            let request = Request::builder()
                .uri("/workspace/tree")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .expect("static request parts are valid");
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("the router is infallible");
            assert_eq!(response.status(), StatusCode::OK, "for {site}");
        }
        let request = Request::builder()
            .uri("/health")
            .header("sec-fetch-site", "cross-site")
            .body(Body::empty())
            .expect("static request parts are valid");
        let response = app
            .oneshot(request)
            .await
            .expect("the router is infallible");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "/health stays exempt for the desktop app probe and heartbeat"
        );
    }

    #[tokio::test]
    async fn a_dns_rebound_host_is_refused() {
        let (state, _state_dir) = state_for("http://127.0.0.1:1");
        let app = router(state);
        // A rebound page's fetch arrives same-origin under Sec-Fetch with
        // any content type it likes; only Host betrays it.
        let request = Request::builder()
            .uri("/workspace/tree")
            .header("host", "rebound.example:7910")
            .header("sec-fetch-site", "same-origin")
            .body(Body::empty())
            .expect("static request parts are valid");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("the router is infallible");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(envelope_code(response).await, "cross_site");
        for host in ["127.0.0.1:7910", "localhost:7910", "[::1]:7910"] {
            let request = Request::builder()
                .uri("/workspace/tree")
                .header("host", host)
                .body(Body::empty())
                .expect("static request parts are valid");
            let response = app
                .clone()
                .oneshot(request)
                .await
                .expect("the router is infallible");
            assert_eq!(response.status(), StatusCode::OK, "for {host}");
        }
    }

    #[tokio::test]
    async fn post_bodies_must_declare_json() {
        let (state, _state_dir) = state_for("http://127.0.0.1:1");
        let app = router(state);
        let dir = tempfile::TempDir::new().expect("tempdir");
        let body = serde_json::json!({ "path": dir.path() }).to_string();

        let refused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/workspace/grant")
                    .header("content-type", "text/plain")
                    .body(Body::from(body.clone()))
                    .expect("static request parts are valid"),
            )
            .await
            .expect("the router is infallible");
        assert_eq!(refused.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(envelope_code(refused).await, "not_json");

        let accepted = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/workspace/grant")
                    .header("content-type", "application/json; charset=utf-8")
                    .body(Body::from(body))
                    .expect("static request parts are valid"),
            )
            .await
            .expect("the router is infallible");
        assert_eq!(
            accepted.status(),
            StatusCode::OK,
            "a declared JSON body passes the guard, parameters and all"
        );
    }

    #[tokio::test]
    async fn a_token_admits_only_the_requests_that_carry_it_and_its_entry_sets_the_cookie() {
        let state_dir = tempfile::TempDir::new().expect("tempdir");
        let mut config = config_for("http://127.0.0.1:1", state_dir.path());
        config.server.token = Some("secret".to_owned());
        let gateway = ResolvedGateway::from_config(&config.gateway);
        let app = router(state_with_gateway(&config, &gateway).expect("state builds in tests"));
        let send = |uri: &str, cookie: Option<&str>| {
            let mut request = Request::builder().uri(uri);
            if let Some(cookie) = cookie {
                request = request.header("cookie", cookie);
            }
            app.clone().oneshot(
                request
                    .body(Body::empty())
                    .expect("static request parts are valid"),
            )
        };
        let mut statuses = Vec::new();
        for (uri, cookie) in [
            ("/workspace/tree", None),
            ("/workspace/tree", Some("workshop-token=secret")),
            ("/workspace/tree", Some("theme=dark; workshop-token=secret")),
            ("/workspace/tree", Some("workshop-token=secreT")),
            ("/workspace/tree", Some("other-workshop-token=secret")),
            ("/workspace/tree", Some("workshop-token=")),
            ("/workspace/tree?tkn=", None),
            ("/workspace/tree?tkn=secret", None),
            ("/agents/ws", None),
            ("/health", None),
        ] {
            statuses.push(
                send(uri, cookie)
                    .await
                    .expect("the router is infallible")
                    .status(),
            );
        }
        let cookie = |response: axum::response::Response| {
            response
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|value| value.to_str().ok())
                .map(ToOwned::to_owned)
        };
        let entered = cookie(
            send("/?tkn=secret", None)
                .await
                .expect("the router is infallible"),
        );
        let guessed = cookie(
            send("/?tkn=guess", None)
                .await
                .expect("the router is infallible"),
        );
        let emptied = cookie(
            send("/?tkn=", None)
                .await
                .expect("the router is infallible"),
        );

        assert_eq!(
            (statuses, entered, guessed, emptied),
            (
                Vec::from([
                    StatusCode::UNAUTHORIZED,
                    StatusCode::OK,
                    StatusCode::OK,
                    StatusCode::UNAUTHORIZED,
                    StatusCode::UNAUTHORIZED,
                    StatusCode::UNAUTHORIZED,
                    StatusCode::UNAUTHORIZED,
                    StatusCode::OK,
                    StatusCode::UNAUTHORIZED,
                    StatusCode::OK,
                ]),
                Some("workshop-token=secret; HttpOnly; SameSite=Strict; Path=/".to_owned()),
                None,
                None
            )
        );
    }

    /// Connects a WebSocket to `path` on the live server with an optional
    /// `Origin` header, returning the handshake outcome.
    async fn ws_connect(
        base: &str,
        path: &str,
        origin: Option<&str>,
    ) -> Result<(), tungstenite::Error> {
        let address = base.strip_prefix("http://").expect("the URL is http");
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .expect("the handshake request builds");
        if let Some(origin) = origin {
            request.headers_mut().insert(
                "origin",
                origin.parse().expect("the origin is a valid header value"),
            );
        }
        tokio_tungstenite::connect_async(request).await.map(|_| ())
    }

    #[tokio::test]
    async fn ws_upgrades_enforce_the_origin_allowlist() {
        let state_dir = tempfile::TempDir::new().expect("tempdir");
        let mut config = config_for("http://127.0.0.1:1", state_dir.path());
        config.server.bind = "127.0.0.1:0".to_string();
        let server = crate::serve::spawn(config).expect("server spawns");
        let url = server.url().to_string();
        for path in ["/ws"] {
            ws_connect(&url, path, None)
                .await
                .expect("a native client with no Origin upgrades");
            ws_connect(&url, path, Some(&url))
                .await
                .expect("the workshop's own loopback origin (the desktop app webview) upgrades");
            let error = ws_connect(&url, path, Some("https://evil.example"))
                .await
                .expect_err("a cross-site origin must be refused");
            match error {
                tungstenite::Error::Http(response) => assert_eq!(
                    response.status(),
                    tungstenite::http::StatusCode::FORBIDDEN,
                    "for {path}"
                ),
                other => panic!("expected an HTTP 403 refusal for {path}, got {other:?}"),
            }
        }
        server.shutdown().expect("graceful shutdown succeeds");
    }

    #[tokio::test]
    async fn every_response_is_stamped_with_the_policy() {
        // The UI document, its asset, the health probe, and an API error
        // envelope: the header is stamped at the composition root, so no
        // response class escapes it.
        for uri in ["/", "/app.js", "/health", "/workspace/tree"] {
            let response = get(uri).await;
            let value = response
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap_or_else(|| panic!("{uri} is stamped with the policy"));
            assert_eq!(
                value,
                POLICY.concat().as_str(),
                "{uri} is stamped with the exact policy"
            );
        }
    }

    #[tokio::test]
    async fn the_proxied_config_spa_allows_self_framing() {
        // The Gateway Config panel iframes `/gateway/config/` from the
        // workshop window; `frame-ancestors 'none'` there makes Chromium
        // refuse the frame ("refused to connect"). The gateway is
        // unreachable in this fixture, so the answer is a 502 - the
        // middleware stamps the header on error envelopes too, which is
        // the point: the policy must not depend on the proxy's outcome.
        let response = get("/gateway/config/").await;
        let value = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("the proxied config route is stamped with the policy");
        assert_eq!(
            value,
            POLICY_FRAMEABLE.concat().as_str(),
            "self-framing for the panel"
        );
    }

    #[tokio::test]
    async fn the_policy_admits_tauri_ipc_and_the_loopback_socket() {
        let mut found = Vec::new();
        for host in [
            "127.0.0.1:4100",
            "localhost:4100",
            "[::1]:4100",
            "127.0.0.1",
            "rebound.test:4100",
            "127.0.0.1:4100/ *",
        ] {
            found.push(connect_src(host).await);
        }

        // The break this pins: drop the IPC sources and the desktop app webview's
        // Tauri calls fail closed from the External origin.
        assert_eq!(
            found,
            [
                "connect-src 'self' ipc: http://ipc.localhost ws://127.0.0.1:4100",
                "connect-src 'self' ipc: http://ipc.localhost ws://localhost:4100",
                "connect-src 'self' ipc: http://ipc.localhost",
                "connect-src 'self' ipc: http://ipc.localhost ws://127.0.0.1",
                "connect-src 'self' ipc: http://ipc.localhost",
                "connect-src 'self' ipc: http://ipc.localhost ws://127.0.0.1:4100",
            ]
            .map(String::from)
        );
    }

    #[tokio::test]
    async fn the_policy_admits_runtime_injected_styles() {
        let response = get("/health").await;
        let policy = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .expect("the policy header is present")
            .to_str()
            .expect("the policy is ASCII");
        // The break this pins: a self-only style policy refuses the
        // `<style>` elements CodeMirror 6 mounts through style-mod and
        // the inline `style` color attributes Shiki emits (Chromium gates
        // attributes through the style-src-attr fallback), leaving the
        // editor unstyled and code blocks uncolored.
        assert!(
            policy.contains("style-src 'self' 'unsafe-inline'"),
            "style-src admits the UI's runtime-injected styles: {policy}"
        );
    }

    async fn connect_src(host: &str) -> String {
        let (state, _state_dir) = state_for("http://127.0.0.1:1");
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .expect("static request parts are valid"),
            )
            .await
            .expect("the router is infallible");
        response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|policy| policy.to_str().ok())
            .and_then(|policy| {
                policy
                    .split("; ")
                    .find(|directive| directive.starts_with("connect-src"))
            })
            .map(String::from)
            .unwrap_or_default()
    }
}
