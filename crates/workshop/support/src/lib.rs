//! workshop-support - the workshop server's support vocabulary:
//! crash-safe atomic writes, the gateway reconnect backoff, route
//! deadline tiers, `workshop.toml` configuration, the generic retained
//! broadcast bus the status, catalog, and menu buses are thin wrappers
//! over, the shared error-message and envelope rendering, and the
//! JSON state-bucket validator the user-state and workspace buckets
//! both use.
//!
//! ## Invariants
//!
//! - Tier: vocabulary; may depend on: no internal `workshop-*` crates.
//!   `cargo test -p build-xtask` enforces the product and container
//!   boundaries.
//! - A lock poisoned by a panicking peer recovers the value rather than
//!   wedging the process.

mod atomic;
mod backoff;
mod bus;
mod config;
#[cfg(feature = "test-fixtures")]
pub mod fixtures;
mod http;
mod state_bucket;

pub use atomic::{sweep_orphaned_temps, write_atomic};
pub use backoff::ReconnectBackoff;
pub use bus::{RetainedBus, recv_or_pending};
pub use config::{
    AgentsConfig, Config, ConfigError, DEFAULT_ADDR, DEFAULT_CONFIG_PATH, GatewayConfig,
    MountConfig, ServerConfig,
};
pub use http::{
    DEADLINE_ELAPSED_CODE, DEFAULT_DEADLINE, LEAK_DETAIL, RELAY_DEADLINE, deadline_elapsed_message,
    envelope_response, render_message, with_deadline,
};
pub use state_bucket::{STATE_BUCKET_VALUE_CAP, StateBucketError, StateBucketValue};
