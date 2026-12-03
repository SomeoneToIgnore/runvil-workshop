//! The Content-Security-Policy stamped on every server response.
//!
//! The desktop app loads the UI as an External-origin Tauri webview, so
//! the page's policy is the server's to set: there is no `tauri.conf.json`
//! CSP for a remote document. The policy keeps the SPA self-contained -
//! scripts and workers from this origin only - while `connect-src` admits
//! the two IPC endpoints Tauri calls from an External origin (`ipc:` on
//! the custom-protocol platforms, `http://ipc.localhost` under WebView2)
//! and one `ws://` source naming the loopback authority the request came
//! to, for WebKit releases that do not count WebSockets under `'self'`; a
//! non-loopback or IPv6 authority gets none, so a page's sockets reach only
//! its own server and the token cookie reaches no other loopback listener.

use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::cross_site::is_loopback_host;

/// The policy's two halves, around the `ws://` source that [`header()`]
/// names for the request's own loopback authority.
///
/// `img-src` keeps `https:` so model-written markdown can still render
/// remote images. `style-src` keeps `'unsafe-inline'` because the UI's
/// styling is partly runtime-injected and cannot be nonced: CodeMirror 6
/// mounts its modules as `<style>` elements through style-mod, and Shiki
/// emits inline `style` color attributes, which Chromium gates through
/// the `style-src-attr` fallback to `style-src`. The directives that gate
/// code execution and connections stay strict.
const POLICY: [&str; 2] = [
    "default-src 'self'; script-src 'self'; \
     style-src 'self' 'unsafe-inline'; \
     connect-src 'self' ipc: http://ipc.localhost",
    "; img-src 'self' data: blob: https:; \
     worker-src 'self'; object-src 'none'; base-uri 'none'; \
     frame-ancestors 'none'",
];

/// The same policy with self-framing allowed, for the proxied config SPA
/// only: the Gateway Config panel iframes `/gateway/config/` from the
/// workshop window, and `frame-ancestors 'none'` makes Chromium refuse
/// the frame outright ("refused to connect"). `'self'` admits the
/// same-origin desktop app and still forbids every foreign framer.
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
pub(crate) async fn header(request: Request, next: Next) -> Response {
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
    let url = url::Url::parse(&format!("ws://{authority}")).ok()?;
    let host = url
        .host()
        .filter(|host| is_loopback_host(host) && !matches!(host, url::Host::Ipv6(_)))?;
    Some(match url.port() {
        Some(port) => format!(" ws://{host}:{port}"),
        None => format!(" ws://{host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::app::router;
    use crate::app::test_helpers::state_for;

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
        // Echo the raw `Host`, or name a socket for a rebound or IPv6 authority,
        // and the policy carries injected text or a source no engine parses.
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
