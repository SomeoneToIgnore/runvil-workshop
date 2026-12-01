//! The navigation policy: the webview may load only the server's own
//! origin; every other http(s) target opens in the system browser.
//!
//! A clicked link never navigates the app away from itself, and no other
//! loopback server - same machine, different port, or a different
//! loopback spelling - gets the desktop app's Tauri API surface, folder
//! picker, or file-drop bridge. Other schemes (`about:blank`, `data:`)
//! and unparseable values are left to the webview.

use url::{Origin, Url};

/// What the app does with a URL the webview wants to navigate to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Navigation {
    /// The webview loads the URL itself.
    Allow,
    /// The URL opens in the system browser; the webview stays put.
    OpenExternally,
}

/// Classifies a navigation target against the server's origin: a
/// same-origin http(s) URL (the in-process server) loads in the webview,
/// while any other absolute http(s) URL opens in the system browser.
#[must_use]
pub(crate) fn classify_navigation(server: &Origin, target: &str) -> Navigation {
    let Ok(url) = Url::parse(target) else {
        return Navigation::Allow;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Navigation::Allow;
    }
    if url.origin() == *server {
        Navigation::Allow
    } else {
        Navigation::OpenExternally
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::Navigation::{Allow, OpenExternally};
    use super::{Navigation, classify_navigation};

    const SERVER: &str = "http://127.0.0.1:7910/";

    // `None` server uses `SERVER`.
    const CASES: &[(&str, Option<&str>, &str, Navigation)] = &[
        ("same origin root", None, SERVER, Allow),
        ("same origin path", None, "http://127.0.0.1:7910/ws", Allow),
        (
            "same origin query/hash",
            None,
            "http://127.0.0.1:7910/settings?tab=keys#top",
            Allow,
        ),
        (
            "https default port",
            Some("https://127.0.0.1/"),
            "https://127.0.0.1:443/",
            Allow,
        ),
        (
            "http default port",
            Some("http://127.0.0.1/"),
            "http://127.0.0.1:80/",
            Allow,
        ),
        (
            "loopback port",
            None,
            "http://127.0.0.1:4000/",
            OpenExternally,
        ),
        (
            "loopback scheme",
            None,
            "https://127.0.0.1:7910/",
            OpenExternally,
        ),
        (
            "loopback localhost",
            None,
            "http://localhost:7910/",
            OpenExternally,
        ),
        ("loopback ipv6", None, "http://[::1]:7910/", OpenExternally),
        (
            "external https",
            None,
            "https://example.com/",
            OpenExternally,
        ),
        (
            "external lan ip",
            None,
            "http://192.168.1.10/",
            OpenExternally,
        ),
        (
            "external lookalike",
            None,
            "https://localhost.evil.example/",
            OpenExternally,
        ),
        ("about blank", None, "about:blank", Allow),
        ("data uri", None, "data:text/html,<p>hi</p>", Allow),
        ("javascript uri", None, "javascript:void(0)", Allow),
        ("unparseable", None, "not a url", Allow),
        ("relative path", None, "/relative/path", Allow),
        ("empty target", None, "", Allow),
    ];

    #[test]
    fn navigation_classification_cases() {
        for &(label, server_url, target, expected) in CASES {
            let server = Url::parse(server_url.unwrap_or(SERVER))
                .unwrap_or_else(|e| panic!("{label}: server URL parses: {e}"))
                .origin();
            assert_eq!(classify_navigation(&server, target), expected, "{label}");
        }
    }
}
