//! HTTP client for the Runvil gateway's OpenAI-compatible API.
//!
//! [`GatewayClient`] wraps `reqwest` with bearer authentication and returns
//! responses as raw bytes so the workshop routes can relay them to the
//! caller byte-for-byte. A non-success status from the gateway is *not* an
//! error here: it is part of the relayed response. The progress
//! subscription is decoded from SSE into a [`ProgressStream`] of decoded
//! snapshots.

use std::error::Error;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::time::Duration;

use futures_util::{Stream, stream};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::time;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::progress::Progress;

/// Default bound on a single `GET /health` probe: a gateway that accepts
/// the connection but never answers must still read as unreachable, and two
/// seconds keeps the probe well under the heartbeat interval it serves.
pub(crate) const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// TCP connect timeout applied to every request. A gateway that is down or
/// unreachable should fail fast rather than hanging for the OS default (~21 s
/// on Linux, ~75 s on Windows).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default whole-request timeout for non-streaming operations: the model
/// catalog fetch and the profile selection. Forwarded requests and the
/// progress subscription can legitimately run for minutes, so the same
/// bound covers only their header phase (see `send_bounded`) and the
/// body stays open-ended.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest single SSE event block buffered before the stream refuses
/// it, in bytes. A peer that never sends a blank-line terminator would
/// otherwise grow the reassembly buffer unbounded; sized well above any
/// realistic progress event.
const MAX_EVENT_BLOCK: usize = 1024 * 1024;

/// The largest error body kept for a subscription diagnostic, in bytes.
const MAX_ERROR_BODY: usize = 2000;

/// An authenticated WebSocket connection to the gateway's Realtime transcription.
pub type GatewayRealtimeSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A stream of decoded [`Progress`] snapshots from the gateway, in
/// arrival order.
///
/// A `data:` block that does not decode is yielded as one error item
/// without ending the stream; a read failure or an event block oversized
/// beyond `MAX_EVENT_BLOCK` is yielded as one error item that ends the
/// stream. The stream ends when the gateway closes the body; whether to
/// resubscribe is the caller's decision.
pub(crate) type ProgressStream = Pin<Box<dyn Stream<Item = Result<Progress, GatewayError>> + Send>>;

/// A gateway HTTP response captured for verbatim relay.
#[derive(Debug)]
pub struct GatewayResponse {
    /// The gateway's status code, relayed unchanged.
    pub status: StatusCode,
    /// The gateway's response body, relayed byte-for-byte.
    pub body: Vec<u8>,
}

/// A gateway response captured for the config-panel proxy: the relay
/// keeps the content type alongside the status and body, because the
/// config UI distinguishes a buffered JSON answer from an SSE stream by
/// it.
#[derive(Debug)]
pub struct ForwardedResponse {
    /// The gateway's status code, relayed unchanged.
    pub status: StatusCode,
    /// The gateway's `Content-Type`, when it sent one.
    pub content_type: Option<String>,
    /// The gateway's response body, relayed byte-for-byte.
    pub body: Vec<u8>,
}

/// The gateway's answer to a profile selection, `POST /admin/switch-profile`.
///
/// An accepted selection answers one JSON document decoding as
/// [`SwitchProfileBody`]: the gateway persisted the selection and reports
/// whether it must restart to load it. A refusal (bad auth, a malformed or
/// undefined name) is buffered rather than reported as an error, matching
/// the relay contract of the other client methods.
#[derive(Debug)]
#[non_exhaustive]
pub enum SwitchResponse {
    /// The gateway accepted and persisted the selection.
    Selected(SwitchProfileBody),

    /// A refusal, buffered: the gateway's error envelope.
    Buffered(GatewayResponse),
}

/// The body of an accepted profile selection.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SwitchProfileBody {
    /// The selection now persisted: a profile name, or `None` for no
    /// profile.
    pub profile: Option<String>,
    /// Whether the gateway must restart before the selection is served;
    /// `false` when the selection already matches the running profile.
    pub restart_required: bool,
}

/// A gateway request failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GatewayError {
    /// The HTTP client could not be built.
    #[non_exhaustive]
    #[error("build gateway http client")]
    Build(#[source] Box<dyn Error + Send + Sync>),

    /// The request could not be sent or no response arrived (connect
    /// refused, DNS, TLS, timeout).
    #[non_exhaustive]
    #[error("gateway transport error")]
    Transport(#[source] Box<dyn Error + Send + Sync>),

    /// The response body could not be read to completion.
    #[non_exhaustive]
    #[error("read gateway response body")]
    ReadBody(#[source] Box<dyn Error + Send + Sync>),

    /// The gateway answered a streaming-only request with a non-success
    /// status (for example 401 on a rejected token). The body is bounded
    /// and control-escaped.
    #[non_exhaustive]
    #[error("gateway answered status {status}: {body}")]
    Status {
        /// The gateway's status code.
        status: StatusCode,
        /// The gateway's error body, bounded and control-escaped.
        body: String,
    },

    /// A gateway event stream contained a block that could not be decoded,
    /// one that grew past its size bound without terminating, or a
    /// success answer whose body was not the documented JSON shape.
    #[non_exhaustive]
    #[error("malformed gateway answer: {message}")]
    Malformed {
        /// What was wrong with the block or body.
        message: String,
        /// The decode failure, when the block or body was undecodable.
        #[source]
        source: Option<Box<dyn Error + Send + Sync>>,
    },
}

impl GatewayError {
    /// A transport failure manufactured by a test, for the server's
    /// error-mapping fixtures.
    #[cfg(feature = "test-fixtures")]
    #[must_use]
    pub fn transport_for_test(source: Box<dyn Error + Send + Sync>) -> Self {
        Self::Transport(source)
    }
}

/// Bearer-authenticated client for the gateway's OpenAI-compatible
/// endpoints. An empty API key omits the `Authorization` header entirely,
/// for gateways running with authentication disabled.
#[derive(Clone)]
pub struct GatewayClient {
    http: Client,
    pub(crate) base_url: String,
    pub(crate) api_key: String,
    /// Whole-request bound for buffered calls; header-phase bound for
    /// streaming calls.
    request_timeout: Duration,
    /// Whole-request bound for the health probe.
    health_timeout: Duration,
}

// Manual so the bearer key is never written to logs.
impl fmt::Debug for GatewayClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayClient")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl GatewayClient {
    /// Builds a client for `base_url` authenticating with `api_key`.
    ///
    /// A trailing slash on `base_url` is trimmed so route joins stay clean.
    /// An empty `api_key` disables authentication: requests then omit the
    /// `Authorization` header.
    ///
    /// # Errors
    /// Returns [`GatewayError::Build`] if the TLS backend cannot initialize.
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, GatewayError> {
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|source| GatewayError::Build(Box::new(source)))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: api_key.to_owned(),
            request_timeout: REQUEST_TIMEOUT,
            health_timeout: HEALTH_PROBE_TIMEOUT,
        })
    }

    /// Sends `request`, bounding the wait for the response headers on the
    /// client's request timeout.
    ///
    /// The streaming calls use this instead of a whole-request timeout: a
    /// gateway that accepts the connection and then stalls must fail the
    /// call rather than hang its caller, but an accepted stream may
    /// legitimately run for minutes, so only the header phase is bounded
    /// and the body stream stays open-ended.
    async fn send_bounded(&self, request: RequestBuilder) -> Result<Response, GatewayError> {
        match time::timeout(self.request_timeout, request.send()).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(source)) => Err(GatewayError::Transport(Box::new(source))),
            Err(elapsed) => Err(GatewayError::Transport(Box::new(elapsed))),
        }
    }

    /// Applies bearer authentication to `request`, unless the client was
    /// built with an empty API key, in which case the request goes out with
    /// no `Authorization` header.
    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        if self.api_key.is_empty() {
            request
        } else {
            request.bearer_auth(&self.api_key)
        }
    }

    /// The gateway's base URL as configured, trailing slash trimmed -
    /// also the origin the config-panel iframe loads from.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Forwards one request to the gateway: `method` on
    /// `path_and_query`, with an optional JSON `body`, authenticated
    /// with the client's bearer key. Only the wait for the response
    /// headers is bounded - a forwarded cache download or config apply
    /// legitimately runs for minutes - and the whole body is buffered
    /// for relay. A non-success status is relayed in the returned
    /// [`ForwardedResponse`].
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed (the header bound elapsing included) and
    /// [`GatewayError::ReadBody`] if the response body cannot be read.
    pub async fn forward(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
    ) -> Result<ForwardedResponse, GatewayError> {
        let mut request = self.authorize(
            self.http
                .request(method, format!("{}{}", self.base_url, path_and_query)),
        );
        if let Some(bytes) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(bytes);
        }
        let response = self.send_bounded(request).await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .bytes()
            .await
            .map_err(|source| GatewayError::ReadBody(Box::new(source)))?
            .into();
        Ok(ForwardedResponse {
            status,
            content_type,
            body,
        })
    }

    /// Probes the gateway's liveness endpoint, `GET /health`.
    ///
    /// Returns `true` only when the gateway answers with a success status:
    /// a transport failure, a probe timeout, or a non-success answer all
    /// read as unreachable. The request never includes the client's API key
    /// (the endpoint is unauthenticated by design) and is capped at the
    /// probe bound (`HEALTH_PROBE_TIMEOUT` by default).
    pub async fn health(&self) -> bool {
        let probe = self
            .http
            .get(format!("{}/health", self.base_url))
            .timeout(self.health_timeout);
        match probe.send().await {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    /// Fetches the gateway's model catalog from `GET /v1/models`.
    ///
    /// A non-success status is relayed in the returned [`GatewayResponse`].
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed and [`GatewayError::ReadBody`] if the response body cannot
    /// be read.
    pub async fn list_models(&self) -> Result<GatewayResponse, GatewayError> {
        self.get_json("/v1/models").await
    }

    /// Fetches the gateway's profile list from `GET /admin/profiles`.
    ///
    /// A non-success status is relayed in the returned [`GatewayResponse`].
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed and [`GatewayError::ReadBody`] if the response body cannot
    /// be read.
    pub async fn list_profiles(&self) -> Result<GatewayResponse, GatewayError> {
        self.get_json("/admin/profiles").await
    }

    /// Fetches the gateway's live status from `GET /admin/status`, which
    /// reports the active profile's name.
    ///
    /// A non-success status is relayed in the returned [`GatewayResponse`].
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed and [`GatewayError::ReadBody`] if the response body cannot
    /// be read.
    pub async fn profile_status(&self) -> Result<GatewayResponse, GatewayError> {
        self.get_json("/admin/status").await
    }

    /// Sends an authorized `GET` for `path` under the whole-request bound
    /// and buffers the answer, non-success status included.
    async fn get_json(&self, path: &str) -> Result<GatewayResponse, GatewayError> {
        let response = self
            .authorize(self.http.get(format!("{}{path}", self.base_url)))
            .timeout(self.request_timeout)
            .send()
            .await
            .map_err(|source| GatewayError::Transport(Box::new(source)))?;
        read_response(response).await
    }

    /// Posts a profile selection to `POST /admin/switch-profile`: `name`
    /// selects a defined profile, `None` selects no profile (`null` on
    /// the wire).
    ///
    /// The gateway persists the selection and answers one JSON document,
    /// returned as [`SwitchResponse::Selected`], reporting whether it
    /// must restart to serve the selection; the caller decides how that
    /// restart happens. A non-success answer is buffered and returned.
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed, [`GatewayError::ReadBody`] if the answer's body cannot
    /// be read, and [`GatewayError::Malformed`] when a success answer is
    /// not the documented outcome shape.
    pub async fn switch_profile(&self, name: Option<&str>) -> Result<SwitchResponse, GatewayError> {
        let response = self
            .authorize(
                self.http
                    .post(format!("{}/admin/switch-profile", self.base_url)),
            )
            .timeout(self.request_timeout)
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await
            .map_err(|source| GatewayError::Transport(Box::new(source)))?;
        let answer = read_response(response).await?;
        if !answer.status.is_success() {
            return Ok(SwitchResponse::Buffered(answer));
        }
        serde_json::from_slice::<SwitchProfileBody>(&answer.body)
            .map(SwitchResponse::Selected)
            .map_err(|source| GatewayError::Malformed {
                message: "the switch-profile answer is not the outcome document".to_owned(),
                source: Some(Box::new(source)),
            })
    }

    /// Opens the gateway's authenticated Realtime transcription socket.
    ///
    /// The target is fixed to `/v1/realtime?intent=transcription`; browser
    /// query parameters and handshake policy headers never cross the relay.
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the socket cannot be
    /// connected (the header bound elapsing included).
    pub async fn connect_realtime(&self) -> Result<GatewayRealtimeSocket, GatewayError> {
        let mut request = realtime_url(&self.base_url)?
            .as_str()
            .into_client_request()
            .map_err(|source| GatewayError::Transport(Box::new(source)))?;
        if !self.api_key.is_empty() {
            let value = format!("Bearer {}", self.api_key)
                .parse()
                .map_err(|source| GatewayError::Transport(Box::new(source)))?;
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        match time::timeout(
            self.request_timeout,
            tokio_tungstenite::connect_async(request),
        )
        .await
        {
            Ok(Ok((socket, _response))) => Ok(socket),
            Ok(Err(source)) => Err(GatewayError::Transport(Box::new(source))),
            Err(elapsed) => Err(GatewayError::Transport(Box::new(elapsed))),
        }
    }

    /// Subscribes to the gateway's `GET /admin/progress` event stream.
    ///
    /// The returned stream yields every progress event the gateway
    /// sends, beginning with the snapshot replay of the operations live
    /// at connect time. Heartbeat comment lines and other non-`data:`
    /// lines are skipped. Intermediate events are lossy at the source,
    /// so the stream can drop samples; detect completion only from
    /// `Finished` events, never from a fraction reaching 1.0. Only the
    /// wait for the response headers is bounded: the subscription is
    /// long-lived by design, so the stream itself runs without a deadline.
    /// The stream ends when the gateway closes the body; whether to
    /// resubscribe is the caller's decision.
    ///
    /// The endpoint answers only an event stream on success, so a
    /// non-success status (for example 401 on a rejected token) is a
    /// [`GatewayError::Status`], not a relayed response. Decode failures
    /// surface as per-item errors instead.
    ///
    /// # Errors
    /// Returns [`GatewayError::Transport`] if the request cannot be
    /// completed (the header bound elapsing included),
    /// [`GatewayError::Status`] on a non-success status, and
    /// [`GatewayError::ReadBody`] when that answer's body cannot be
    /// read.
    pub async fn subscribe_progress(&self) -> Result<ProgressStream, GatewayError> {
        let request = self.authorize(self.http.get(format!("{}/admin/progress", self.base_url)));
        let mut response = self.send_bounded(request).await?;
        let status = response.status();
        if !status.is_success() {
            let mut buffer: Vec<u8> = Vec::new();
            while buffer.len() < MAX_ERROR_BODY {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        let take = (MAX_ERROR_BODY - buffer.len()).min(chunk.len());
                        buffer.extend_from_slice(&chunk[..take]);
                        if take < chunk.len() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(source) => return Err(GatewayError::ReadBody(Box::new(source))),
                }
            }
            let body = if buffer.is_empty() {
                "(empty body)".to_owned()
            } else {
                let lossy = String::from_utf8_lossy(&buffer);
                let mut escaped = String::with_capacity(lossy.len());
                for ch in lossy.chars() {
                    if ch.is_control() {
                        escaped.extend(ch.escape_default());
                    } else {
                        escaped.push(ch);
                    }
                }
                escaped
            };
            return Err(GatewayError::Status { status, body });
        }
        let events = stream::unfold(
            (response, Vec::new(), false),
            |(mut response, mut buffer, mut failed)| async move {
                loop {
                    if let Some(item) = next_buffered_event(&mut buffer) {
                        return Some((item, (response, buffer, failed)));
                    }
                    if failed {
                        return None;
                    }
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            if buffer.len() + chunk.len() > MAX_EVENT_BLOCK {
                                failed = true;
                                let item = Err(GatewayError::Malformed {
                                    message: format!(
                                        "progress event block exceeds the {MAX_EVENT_BLOCK}-byte limit"
                                    ),
                                    source: None,
                                });
                                return Some((item, (response, buffer, failed)));
                            }
                            buffer.extend_from_slice(&chunk);
                        }
                        // An incomplete trailing block is discarded, matching
                        // the SSE rule that only blank-line-terminated blocks
                        // dispatch.
                        Ok(None) => return None,
                        Err(source) => {
                            failed = true;
                            let item = Err(GatewayError::ReadBody(Box::new(source)));
                            return Some((item, (response, buffer, failed)));
                        }
                    }
                }
            },
        );
        Ok(Box::pin(events))
    }
}

/// Captures the status and raw body of a gateway response.
async fn read_response(response: Response) -> Result<GatewayResponse, GatewayError> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|source| GatewayError::ReadBody(Box::new(source)))?
        .into();
    Ok(GatewayResponse { status, body })
}

/// The Realtime transcription URL under `base_url`, upgraded to its
/// WebSocket scheme: http to ws and https to wss.
fn realtime_url(base_url: &str) -> Result<Url, GatewayError> {
    let mut url =
        Url::parse(base_url).map_err(|source| GatewayError::Transport(Box::new(source)))?;
    let scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        scheme => {
            return Err(GatewayError::Transport(Box::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("gateway URL scheme {scheme:?} cannot be upgraded to a WebSocket"),
            ))));
        }
    };
    url.set_scheme(scheme).map_err(|()| {
        GatewayError::Transport(Box::new(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gateway URL scheme cannot be converted to WebSocket",
        )))
    })?;
    let path = format!("{}/v1/realtime", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(Some("intent=transcription"));
    url.set_fragment(None);
    Ok(url)
}

/// Pops the next decodable snapshot out of `buffer`, or `None` when no
/// complete block is buffered yet. Comment-only blocks (heartbeats) are
/// consumed and skipped.
fn next_buffered_event(buffer: &mut Vec<u8>) -> Option<Result<Progress, GatewayError>> {
    loop {
        let mut start = 0;
        let end = loop {
            let (length, next) = first_line(buffer.get(start..)?)?;
            if length == 0 {
                break start + next;
            }
            start += next;
        };
        let mut single: Option<&[u8]> = None;
        let mut multi: Vec<u8> = Vec::new();
        let mut unread = &buffer[..end];
        while let Some((length, next)) = first_line(unread) {
            let line = &unread[..length];
            unread = &unread[next..];
            if let Some(rest) = line.strip_prefix(b"data:") {
                let payload = rest.strip_prefix(b" ").unwrap_or(rest);
                if !multi.is_empty() {
                    multi.push(b'\n');
                    multi.extend_from_slice(payload);
                } else if let Some(first) = single {
                    multi.reserve(first.len() + 1 + payload.len());
                    multi.extend_from_slice(first);
                    multi.push(b'\n');
                    multi.extend_from_slice(payload);
                } else if !payload.is_empty() {
                    single = Some(payload);
                }
            }
        }
        let payload = if multi.is_empty() {
            single
        } else {
            Some(multi.as_slice())
        };
        let item = payload.map(|bytes| {
            serde_json::from_slice(bytes).map_err(|source| GatewayError::Malformed {
                message: "progress snapshot was not a valid {busy, text} JSON object".to_owned(),
                source: Some(Box::new(source)),
            })
        });
        buffer.drain(..end);
        if let Some(item) = item {
            return Some(item);
        }
    }
}

/// The length of the first line in `bytes` and the offset just past its
/// CRLF, LF, or CR terminator, or `None` when no terminator is buffered.
fn first_line(bytes: &[u8]) -> Option<(usize, usize)> {
    let length = bytes
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))?;
    let terminator = if bytes[length..].starts_with(b"\r\n") {
        2
    } else {
        1
    };
    Some((length, length + terminator))
}

#[cfg(test)]
mod tests;
