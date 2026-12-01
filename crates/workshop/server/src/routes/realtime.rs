//! Same-origin, payload-opaque relay for Gateway Realtime transcription.
//!
//! The one route a browser page reaches with credentials gets a stricter
//! Origin rule than the cross-site guard applies to the rest of the socket:
//! a browser `Origin` must match the request's own authority - same host
//! (IP compared by value, domain compared ASCII case-insensitively) and the
//! same explicit port. An absent `Origin` denotes a native client, which is
//! admitted as long as the request authority is present and valid. Missing
//! or malformed values fail closed.

use std::future::Future;
use std::net::IpAddr;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{
    CloseFrame as BrowserCloseFrame, Message as BrowserMessage, Utf8Bytes as BrowserUtf8Bytes,
    WebSocket, WebSocketUpgrade,
};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderName, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message as GatewayMessage;
use tokio_tungstenite::tungstenite::Utf8Bytes as GatewayUtf8Bytes;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as GatewayCloseFrame;
use workshop_gateway::GatewayRealtimeSocket;

use crate::app::AppState;

const RELAY_IO_DEADLINE: Duration = Duration::from_millis(500);

/// The Workshop endpoint mirroring Gateway Realtime transcription.
pub(crate) fn routes(state: AppState) -> Router {
    Router::new()
        .route("/v1/realtime", get(upgrade))
        .with_state(state)
}

async fn upgrade(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(origin) = single_header(&headers, header::ORIGIN) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let authority = match uri.authority() {
        Some(authority) => Some(authority.as_str()),
        None => match single_header(&headers, header::HOST) {
            Ok(authority) => authority,
            Err(()) => return StatusCode::FORBIDDEN.into_response(),
        },
    };
    if !same_origin_authority_allowed(origin, authority) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if ws.requested_protocols().next().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let gateway = state.gateway_snapshot();
    match gateway.client().connect_realtime().await {
        Ok(gateway) => ws.on_upgrade(move |browser| relay(browser, gateway)),
        Err(error) => {
            tracing::warn!(%error, "could not connect the Workshop Realtime relay to the gateway");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

/// Whether a Workshop WebSocket `Origin` matches its request authority.
///
/// An absent `Origin` denotes a native client, but the request authority
/// must still be present and valid. A browser `Origin` must be an exact
/// HTTP origin whose normalized authority equals the validated request
/// authority. Missing or malformed values and host or port mismatches fail
/// closed.
fn same_origin_authority_allowed(origin: Option<&str>, request_authority: Option<&str>) -> bool {
    let Some(request) = request_authority.and_then(parse_authority) else {
        return false;
    };
    origin.is_none_or(|origin| {
        let Some((scheme, authority)) = origin.split_once("://") else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("http") {
            return false;
        }
        let Some(origin) = parse_authority(authority) else {
            return false;
        };
        if origin.port_u16() != request.port_u16() {
            return false;
        }
        let parse_ip = |host: &str| {
            host.strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host)
                .parse::<IpAddr>()
                .ok()
        };
        match (parse_ip(origin.host()), parse_ip(request.host())) {
            (Some(left), Some(right)) => left == right,
            (None, None) => origin.host().eq_ignore_ascii_case(request.host()),
            _ => false,
        }
    })
}

/// Parses an authority and rejects ports outside the `u16` range.
fn parse_authority(authority: &str) -> Option<Authority> {
    let port = if let Some(bracketed) = authority.strip_prefix('[') {
        let close = bracketed.find(']')?;
        match &bracketed[close + 1..] {
            "" => None,
            suffix => Some(suffix.strip_prefix(':')?),
        }
    } else {
        match authority.split_once(':') {
            Some((host, port)) if !host.is_empty() && !port.contains(':') => Some(port),
            Some(_) => return None,
            None => None,
        }
    };
    if authority.contains('@')
        || port.is_some_and(|port| port.is_empty() || port.parse::<u16>().is_err())
    {
        return None;
    }
    let authority = authority.parse::<Authority>().ok()?;
    if authority.host().is_empty() {
        return None;
    }
    Some(authority)
}

async fn relay(mut browser: WebSocket, mut gateway: GatewayRealtimeSocket) {
    loop {
        tokio::select! {
            gateway_frame = gateway.next() => {
                let Some(Ok(frame)) = gateway_frame else {
                    let _ = bounded(browser.close()).await;
                    return;
                };
                match frame {
                    GatewayMessage::Text(text) => {
                        let Ok(text) = BrowserUtf8Bytes::try_from(Bytes::from(text)) else {
                            return;
                        };
                        if !bounded(browser.send(BrowserMessage::Text(text))).await {
                            return;
                        }
                    }
                    GatewayMessage::Binary(bytes) => {
                        if !bounded(browser.send(BrowserMessage::Binary(bytes))).await {
                            return;
                        }
                    }
                    GatewayMessage::Ping(_) => {
                        if !bounded(gateway.flush()).await {
                            return;
                        }
                    }
                    GatewayMessage::Pong(_) | GatewayMessage::Frame(_) => {}
                    GatewayMessage::Close(frame) => {
                        let outgoing = BrowserMessage::Close(frame.map(|frame| BrowserCloseFrame {
                            code: frame.code.into(),
                            reason: BrowserUtf8Bytes::try_from(Bytes::from(frame.reason))
                                .unwrap_or_default(),
                        }));
                        let _ = bounded(browser.send(outgoing)).await;
                        let _ = bounded(gateway.flush()).await;
                        return;
                    }
                }
            }
            browser_frame = browser.recv() => {
                let Some(Ok(frame)) = browser_frame else {
                    let _ = bounded(gateway.close(None)).await;
                    return;
                };
                match frame {
                    BrowserMessage::Text(text) => {
                        let Ok(text) = GatewayUtf8Bytes::try_from(Bytes::from(text)) else {
                            return;
                        };
                        if !bounded(gateway.send(GatewayMessage::Text(text))).await {
                            return;
                        }
                    }
                    BrowserMessage::Binary(bytes) => {
                        if !bounded(gateway.send(GatewayMessage::Binary(bytes))).await {
                            return;
                        }
                    }
                    BrowserMessage::Ping(_) => {
                        if !bounded(browser.flush()).await {
                            return;
                        }
                    }
                    BrowserMessage::Pong(_) => {}
                    BrowserMessage::Close(frame) => {
                        let outgoing = GatewayMessage::Close(frame.map(|frame| GatewayCloseFrame {
                            code: frame.code.into(),
                            reason: GatewayUtf8Bytes::try_from(Bytes::from(frame.reason))
                                .unwrap_or_default(),
                        }));
                        let _ = bounded(gateway.send(outgoing)).await;
                        let _ = bounded(browser.flush()).await;
                        return;
                    }
                }
            }
        }
    }
}

/// Runs one relay socket I/O operation under [`RELAY_IO_DEADLINE`].
async fn bounded<T, E>(future: impl Future<Output = Result<T, E>>) -> bool {
    matches!(
        tokio::time::timeout(RELAY_IO_DEADLINE, future).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
#[path = "realtime-tests.rs"]
mod tests;
