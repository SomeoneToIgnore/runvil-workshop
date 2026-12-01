//! The workshop socket frame vocabulary: inbound frames (client to
//! server) first, outbound frames (server to client) and HTTP error
//! envelopes second.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// The inbound model selection: `{"type":"select_model","model":"..."}`.
///
/// `model` is the retained catalog id to select; the key itself is
/// required, so a frame that omits it is malformed rather than an empty
/// selection. The session routes on the envelope's `type` and
/// deserializes the body with serde, which ignores the envelope tag and
/// the optional `id` the session echoes on a refusal. Like every inbound
/// frame it takes no delivery classification, because the server pushes
/// none.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct SelectModelFrame {
    /// The catalog id to select for chat.
    pub model: String,
}

/// The inbound profile selection: `{"type":"switch_profile","name":...}`.
///
/// `name` is a profile name, or `null` to select no profile; the key
/// itself is required, so a frame that omits it is malformed rather than
/// a no-profile selection. The session routes on the envelope's `type`
/// and deserializes the body with serde, which ignores the envelope tag
/// and the optional `id` the session echoes on a refusal. Like every
/// inbound frame it takes no delivery classification, because the server
/// pushes none.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct SwitchProfileFrame {
    /// The profile to select, or `None` (`null` on the wire) for no
    /// profile.
    #[serde(deserialize_with = "required_nullable")]
    pub name: Option<String>,
}

/// Deserializes a nullable string whose key must be present: serde's
/// derive treats a missing `Option` field as `None` unless the field
/// names its own deserializer, and this field names one, so an absent
/// `name` fails instead of selecting no profile.
fn required_nullable<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

/// The operator's message, sent at any time. Wire type `input_response`.
///
/// `{"type":"input_response","text":"..."}` goes to the session's run
/// whenever the operator sends it: it answers the agent while the agent
/// waits on its inbox, and steers the turn while the agent works.
///
/// The session routes on the envelope's `type` and deserializes the body
/// with serde, which ignores the envelope tag itself. `text` is the
/// operator's input, byte-exact as typed. Like every inbound frame it
/// takes no delivery classification, because the server pushes none.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InputResponse {
    /// The operator's text, byte-exact as typed.
    pub text: String,
}

/// One status bar update: what the bar should show right now.
///
/// Every update is a complete snapshot, so a lagging receiver loses nothing
/// by skipping intermediates. `label` is the short text rendered in the
/// status bar; `description` is the longer tooltip shown on hover.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusBarUpdate {
    /// Short text rendered in the status bar.
    pub label: String,
    /// Longer text shown as the bar's tooltip.
    pub description: String,
    /// Whether work is in flight: the status bar shows its indeterminate
    /// barberpole while this is set. The text in `label` says what the
    /// work is; there is no fraction on the wire.
    pub busy: bool,
    /// How loudly the update speaks; the UI ignores `Debug` updates.
    pub severity: Severity,
    /// Which subsystem is active, driving the bar's activity indicator.
    pub activity: Activity,
}

impl StatusBarUpdate {
    /// The update as a wire frame: its own fields plus `"type": "status"`.
    #[must_use]
    pub fn frame(&self) -> StatusFrame<'_> {
        StatusFrame {
            kind: "status",
            update: self,
        }
    }
}

/// How loudly a status update speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// User-visible status text.
    Info,
    /// Internal instrumentation; the UI ignores it for display.
    Debug,
    /// A failure the user should see.
    Error,
}

/// The subsystem an update belongs to, driving the activity indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    /// No specific subsystem; the activity LED stays dark.
    General,
    /// A model turn in flight: amber on the activity LED.
    Thinking,
    /// Output tokens arriving: green on the activity LED.
    Generating,
}

/// The serialized shape of one update on the socket: the update's fields
/// flattened beside `"type": "status"`, matching the workshop protocol's frame
/// taxonomy.
///
/// Delivery: ephemeral - every update is a complete snapshot, so a
/// lagging client skips intermediates and the current status is resent
/// on reconnect.
#[derive(Debug, Serialize)]
pub struct StatusFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    update: &'a StatusBarUpdate,
}

/// One pushed model catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogPush {
    /// The chat-capable subset of the gateway's model array.
    pub models: Vec<Value>,
}

impl CatalogPush {
    /// The push as a wire frame: `"type": "models"` beside the array.
    #[must_use]
    pub fn frame(&self) -> CatalogFrame<'_> {
        CatalogFrame {
            kind: "models",
            models: &self.models,
        }
    }
}

/// The serialized shape of a catalog push on the socket, matching the
/// workshop protocol's frame taxonomy.
///
/// Delivery: ephemeral - the newest push holds the whole catalog and
/// supersedes every older one; the catalog is resent on reconnect.
#[derive(Debug, Serialize)]
pub struct CatalogFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    models: &'a [Value],
}

/// Whether one gateway catalog row can back a chat model binding.
///
/// This is wire semantics - it interprets the gateway's catalog shape -
/// so it sits here rather than in any one subsystem: the menu filters
/// its picker by it, and the gateway subsystem's catalog refresh reads
/// readiness from it.
#[must_use]
pub fn is_chat_capable(model: &Value) -> bool {
    let has_id = model
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let chat_kind = match model.get("kind") {
        None => true,
        Some(Value::String(kind)) => kind == "chat",
        Some(_) => false,
    };
    has_id && chat_kind
}

/// One pushed workbench snapshot: the server-owned Model-menu state.
///
/// The server computes `chat_ready` - a chat-capable model available, one
/// selected, no switch in flight, gateway reachable - and the UI never
/// derives it.
///
/// `switching` names the target when it is a profile; `switch_in_flight`
/// is true for any in-flight target, including no profile.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchSnapshot {
    /// Every gateway profile name, in gateway order.
    pub profiles: Vec<String>,
    /// The profile the gateway is serving, once known.
    pub active: Option<String>,
    /// The profile a switch is loading, while one is in flight. `None`
    /// when no switch runs and when the in-flight switch selects no
    /// profile.
    pub switching: Option<String>,
    /// Whether a switch is in flight, whatever its target.
    pub switch_in_flight: bool,
    /// The model chat requests go to, once one is selected.
    pub selected_model: Option<String>,
    /// Whether a chat can be submitted right now.
    pub chat_ready: bool,
}

impl WorkbenchSnapshot {
    /// The snapshot as a wire frame: `"type": "workbench"` beside the
    /// fields, with `selected_model` shortened to `selected` on the wire.
    #[must_use]
    pub fn frame(&self) -> WorkbenchFrame<'_> {
        WorkbenchFrame {
            kind: "workbench",
            profiles: &self.profiles,
            active: self.active.as_deref(),
            switching: self.switching.as_deref(),
            switch_in_flight: self.switch_in_flight,
            selected: self.selected_model.as_deref(),
            chat_ready: self.chat_ready,
        }
    }
}

/// The serialized shape of a workbench push on the socket, matching the
/// workshop protocol's frame taxonomy. Absent options serialize as `null`,
/// never as omitted keys: every push is the complete menu state.
///
/// Delivery: ephemeral - every push is a complete snapshot of the menu
/// state, retained and resent on reconnect, like the catalog frame.
#[derive(Debug, Serialize)]
pub struct WorkbenchFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    profiles: &'a [String],
    active: Option<&'a str>,
    switching: Option<&'a str>,
    switch_in_flight: bool,
    selected: Option<&'a str>,
    chat_ready: bool,
}

/// A failure report answered to one inbound frame - a malformed frame, a
/// refused menu event, or an agent-session failure:
/// `{"type":"error","message":"..."}` plus the echoed request `id`.
///
/// Delivery: durable on the workshop socket - a direct per-request reply
/// sent by the loop that owns the socket. The agent-session socket
/// additionally pushes id-less error frames for session-level failures;
/// that delivery is ephemeral and documented in `workshop-server`'s
/// `agents::wire` module.
#[derive(Debug, Serialize)]
pub struct ErrorFrame {
    #[serde(rename = "type")]
    kind: &'static str,
    message: String,
    /// The request's `id`, echoed verbatim when the request had one and
    /// omitted from the wire when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
}

impl ErrorFrame {
    /// Builds an error frame holding `message`, echoing `id` when present.
    #[must_use]
    pub fn new(message: String, id: Option<&Value>) -> Self {
        Self {
            kind: "error",
            message,
            id: id.cloned(),
        }
    }
}

/// The opaque wire error envelope every HTTP failure answers with:
/// `{"error":{"message":"...","code":"..."}}`.
///
/// The server maps its per-crate error types onto status codes and renders
/// this envelope; the shape is pinned here so the wire contract sits in
/// one place. Failures rendered as plain text (the asset 404) never take
/// this shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorEnvelope {
    error: EnvelopeBody,
}

/// The envelope payload: the user-visible message and the
/// machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EnvelopeBody {
    message: String,
    code: String,
}

impl ErrorEnvelope {
    /// Builds the envelope holding `message` under the machine-readable
    /// `code`.
    #[must_use]
    pub fn new(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            error: EnvelopeBody {
                message: message.into(),
                code: code.into(),
            },
        }
    }
}
