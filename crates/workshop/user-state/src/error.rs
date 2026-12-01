//! The user-state operation failure type and its wire mapping.
//!
//! [`UserStateError`] is the boundary between the store's refusals
//! and its caller: a put names the key it refused or the size
//! it exceeded, and a failed write surfaces the I/O cause. At the route
//! boundary each variant maps to exactly one status code and one
//! machine-readable envelope code, rendered through `workshop-protocol`'s
//! [`ErrorEnvelope`]. Internal failure detail (the source chain) reaches
//! the response body in debug builds only; production bodies stay at
//! each variant's own message.

use std::io;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use workshop_protocol::ErrorEnvelope;
use workshop_support::{LEAK_DETAIL, StateBucketError, envelope_response, render_message};

use crate::store::USER_STATE_KEYS;

/// A user-state operation failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UserStateError {
    /// A put named a key outside the allow-list. The message lists the
    /// allow-list itself so it cannot drift from the keys.
    #[non_exhaustive]
    #[error(
        "user-state key {0:?} is not allowed; one of {allowed} is required",
        allowed = USER_STATE_KEYS.join(", ")
    )]
    Key(String),

    /// A value's JSON text exceeds the size cap.
    #[non_exhaustive]
    #[error("user-state value is {actual} bytes; at most {cap} bytes are allowed")]
    TooLarge {
        /// The size of the refused value.
        actual: usize,
        /// The cap it exceeded.
        cap: usize,
    },

    /// A put body does not parse as JSON.
    #[non_exhaustive]
    #[error("user-state value is not JSON")]
    NotJson {
        /// The parse refusal.
        #[source]
        source: serde_json::Error,
    },

    /// The state file could not be written.
    #[non_exhaustive]
    #[error("user-state file cannot be written")]
    Io(#[source] io::Error),
}

impl IntoResponse for UserStateError {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            Self::Key(_) => (StatusCode::BAD_REQUEST, "user_state_key"),
            Self::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, "user_state_too_large"),
            Self::NotJson { .. } => (StatusCode::BAD_REQUEST, "user_state_not_json"),
            Self::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "user_state_io"),
        };
        let envelope = ErrorEnvelope::new(render_message(&self, LEAK_DETAIL), code);
        envelope_response(status, &envelope)
    }
}

impl From<StateBucketError> for UserStateError {
    /// Maps a shared state-bucket refusal onto this crate's wire error,
    /// preserving each refusal's own message.
    fn from(error: StateBucketError) -> Self {
        match error {
            StateBucketError::Key(key) => Self::Key(key),
            StateBucketError::TooLarge { actual, cap } => Self::TooLarge { actual, cap },
            StateBucketError::NotJson { source } => Self::NotJson { source },
        }
    }
}
