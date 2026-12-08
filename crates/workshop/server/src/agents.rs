//! The agent-sessions subsystem of the server: the `/agents/ws`
//! agent-session socket ([`socket`]) and its frames ([`wire`]), the
//! `/v1/models` catalog relay ([`relay`]), and [`AgentSessions`], the
//! server's launcher of agent conversations. The `/ws` workshop socket
//! sits outside this subsystem; the two share only [`crate::websocket`].
//!
//! The server loads its Plugins once at startup, in the order they
//! install, and each run is built its own Host over them, with a finder
//! that reads each agent from the agents folder through `load_agent`. The
//! linked mcp Plugin is first, over the servers of the configured
//! `mcp.json`. The library Plugins in the configured Plugin directory
//! follow, the std Plugin with the file-tool Pack, the bashkit Plugin with
//! the shell Pack, and the web Plugin with the web Pack among them. Every
//! Host has the built-ins subagents and user beside their Packs. Every
//! tool call of a library Plugin is lent the server's [`resources`]: the
//! Gateway the registry holds as the call starts, which is where the web
//! Pack sends a search. Each launch opens a conversation in
//! `workshop-agents` and builds that conversation's one run its own
//! [`RunSetup`]: the conversation's recorder tee on the recorder of the
//! conversation's own journal, which names the launched agent, the
//! server's inference broker ([`broker`]), the stock tokio timer of the
//! Gateway client, a user, the conversation's operator, so the run holds
//! `runvil/user`; the operator's messages reach the run's main chain
//! through the conversation, and a streaming callback that publishes each
//! live piece of a section's own round into the conversation under the
//! round's id. The run makes its own instance of each Pack it holds and
//! drops them when it ends. The run's model rounds reach the gateway only
//! through the server's inference broker, which follows the live gateway
//! binding and sends each round to the dropdown's current pick. Each
//! run's filesystem is an in-memory root, with a read-only mount beside it
//! for each entry of `agents.mounts` and for each of two demos whose switch
//! is on: the language guide and the machine's C drive (see [`run_vfs`]).
//! Both switches are committed as off. The filesystem has no policy of its
//! own, so the default one,
//! `AllowAll`, admits every operation: the file tools and the shell change
//! the files of the in-memory root, which end with the run, and a
//! read-only mount refuses each change. A launched run binds the menu's
//! pick ([`selected_model`]), read once the menu's catalog holds a
//! chat-capable model, and a resumed run binds the model it began with.
//! Status-bar reporting stays in the server ([`spawn_reporter`]): a
//! per-conversation reporter derives it from the conversation's events,
//! deltas, and failure reports.
//!
//! Each conversation's journal is `harness/conversations/<id>.db` under
//! the state directory. A close drops the run in this process and records
//! no end of it, and so does an exit, so the run stays open there. The
//! agent list names each conversation whose journal holds an unfinished
//! run and a first message, and a `resume` frame reopens one under its id:
//! the journal replays the run's records through the conversation, so a
//! socket that attaches sees the transcript, and the run takes the
//! operator's messages once the replay has settled. A read of the list
//! removes a journal no file of which changed for 30 days, and an ended
//! journal stays, unlisted, until then; it removes a journal whose
//! unfinished run has no first message once none of its files changed
//! for 24 hours, and side files with no database at once. It never
//! removes the journal of a conversation that runs.
//!
//! **Registry carve-out.** Conversations survive socket disconnect and
//! sockets attach and detach (`socket`), so the launcher keeps the
//! conversation table the server's socket rule otherwise forbids. The rule
//! governed per-request relay work, where every held resource belonged to
//! one socket; a conversation is longer-lived than any socket on purpose.

mod broker;
mod relay;
mod socket;
mod wire;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::future::pending;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::routing::get;
use harness_gateway_client::{
    GatewayEndpoint, SecretString, TokioTimer, provide_gateway_resources,
};
use run_journal::{Journal, JournalError, Launch};
use runvil::effect::Round;
use runvil::event::Event;
use runvil::harness::{
    Delta as HarnessDelta, HostResources, PluginReport, RunId, insert_plugin_dir,
};
use runvil::ids::{ChainId, TaskId};
use runvil::model::ModelId;
use runvil::packs::PackId;
use runvil::plugin::{PackFactory, PackInfo, PackRegistry};
use runvil::vfs::{MemoryBackend, RealBackend, VfsRef, VfsRefBuilder, Writability};
use runvil::{Error, ErrorCode, ErrorFact, Harness, PromptFinder, RunSetup};
use serde::Deserialize as _;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, oneshot, watch};
use workshop_agents::{
    Conversation, ConversationId, Conversations, Delta, DeltaKind, FailureKind, LaunchError,
    SessionEvent, SessionFailure, SessionState, discover_agents, load_agent,
};
use workshop_gateway::GatewayHandles;
use workshop_menu::MenuHandles;
use workshop_protocol::Activity;
use workshop_registry::{Push, Registration, Registry, RouteRegistrarAdapter};
use workshop_support::{
    Config, LEAK_DETAIL, MountConfig, RELAY_DEADLINE, ReconnectBackoff, render_message,
    with_deadline,
};

use self::broker::WorkshopBroker;
use self::socket::Receivers;
use self::wire::ResumableConversation;
use crate::websocket::SocketState;

/// The directory under the server's state directory the Harness state
/// sits in.
const HARNESS_STATE_DIR: &str = "harness";
/// The directory under [`HARNESS_STATE_DIR`] the conversations' journals
/// sit in, one `<id>.db` each.
const CONVERSATIONS_DIR: &str = "conversations";

/// The switch: `true` mounts the guide in every run.
const LANGUAGE_GUIDE_ENABLED: bool = false;

/// The sibling `runvil-docs` directory that holds the guide's pages.
const LANGUAGE_GUIDE_SOURCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../../runvil-docs/src/language"
);

/// The virtual path a run sees the guide at.
const LANGUAGE_GUIDE_MOUNT: &str = "/_runvil/language-guide";

/// The switch: `true` mounts the whole C drive, read-only, in every run.
///
/// It is committed as `false`. While it is on, a model can read every
/// file the person who runs Workshop can, what it reads goes to the
/// model's provider, and a search that starts at `/` walks the drive.
const C_DRIVE: bool = false;

/// The root of the drive [`C_DRIVE`] mounts.
const C_DRIVE_SOURCE: &str = r"C:\";

/// The virtual path a run sees the drive at, so `C:\Users` is `/c/Users`,
/// the path Git Bash gives it.
const C_DRIVE_MOUNT: &str = "/c";

/// The label for a run that ended in error or was cut short: the agent
/// itself is gone.
const RUN_FAILED_LABEL: &str = "Agent failed";

/// The sessions subsystem's routes: the `/v1/models` catalog relay on the
/// relay deadline, and the `/agents/ws` WebSocket upgrade, which answers
/// immediately and then outlives any deadline.
fn routes(state: SocketState) -> Router {
    with_deadline(
        Router::new().route("/v1/models", get(relay::models)),
        RELAY_DEADLINE,
    )
    .route("/agents/ws", get(socket::upgrade))
    .with_state(state)
}

/// The sessions subsystem's registration guards: its routes and the
/// agent-session launcher. Dropping them deregisters the subsystem.
#[derive(Debug)]
#[must_use = "dropping the registrations deregisters the subsystem"]
pub(crate) struct SessionsRegistrations {
    /// The `/v1/models` and `/agents/ws` route registrar.
    pub(crate) routes: Registration,
    /// The agent-session launcher as a state handle.
    pub(crate) agents: Registration,
}

/// Registers the sessions subsystem into the registry: its routes, merged
/// into the server's API router, and the agent-session launcher as a
/// state handle. The returned guards keep the registrations alive; the
/// composition root holds them for the process lifetime.
pub(crate) fn register(
    registry: &Registry,
    state: &SocketState,
    agents: &AgentSessions,
) -> SessionsRegistrations {
    let routes = registry.register_routes(Arc::new(RouteRegistrarAdapter::new({
        let state = state.clone();
        move || routes(state.clone())
    })));
    let agents = registry.register_state::<AgentSessions>(Arc::new(agents.clone()));
    SessionsRegistrations { routes, agents }
}

/// One gateway generation whose endpoint and key both build.
struct UsableGateway {
    /// The generation the server assigned before publishing it.
    generation: u64,
    /// The gateway's OpenAI-compatible API root: its base URL with `/v1`.
    endpoint: GatewayEndpoint,
    /// The bearer paired with the base URL.
    key: SecretString,
}

impl UsableGateway {
    /// The current generation of `handles`, or `None` when its URL or key
    /// cannot build an endpoint and a bearer.
    fn read(handles: &GatewayHandles) -> Option<Self> {
        let snapshot = handles.binding().snapshot();
        let api_root = format!("{}/v1", snapshot.base_url().trim_end_matches('/'));
        Some(Self {
            generation: snapshot.generation(),
            endpoint: GatewayEndpoint::new(&api_root).ok()?,
            key: SecretString::new(snapshot.api_key()).ok()?,
        })
    }
}

/// The gateway `registry` holds, or `None` when no gateway handles are
/// registered or the current generation's URL or key cannot build.
fn usable_gateway(registry: &Registry) -> Option<UsableGateway> {
    let handles = registry.state::<GatewayHandles>()?;
    UsableGateway::read(&handles)
}

fn selected_model(registry: &Registry) -> Option<String> {
    registry
        .state::<MenuHandles>()
        .and_then(|handles| handles.menu().latest())
        .and_then(|snapshot| snapshot.selected_model)
        .filter(|name| ModelId::gateway(name).is_ok())
}

fn run_vfs(mounts: &[MountConfig]) -> VfsRef {
    let mut builder = VfsRef::builder().mount("/", MemoryBackend::new());
    let mut seen = HashSet::new();
    if LANGUAGE_GUIDE_ENABLED {
        builder = mount_into(
            builder,
            &mut seen,
            LANGUAGE_GUIDE_MOUNT,
            Path::new(LANGUAGE_GUIDE_SOURCE),
        );
    }
    if C_DRIVE {
        builder = mount_into(builder, &mut seen, C_DRIVE_MOUNT, Path::new(C_DRIVE_SOURCE));
    }
    mount_all(builder, &mut seen, mounts).build()
}

fn mount_into(
    builder: VfsRefBuilder,
    seen: &mut HashSet<String>,
    mount: &str,
    source: &Path,
) -> VfsRefBuilder {
    if seen.contains(mount) {
        tracing::warn!(
            source = ?source,
            mount,
            "a mount shares a path with an earlier mount; runs start without it"
        );
        return builder;
    }
    match RealBackend::rooted(source) {
        Ok(backend) => {
            seen.insert(mount.to_owned());
            builder.mount(mount, backend.with_writability(Writability::ReadOnly))
        }
        Err(error) => {
            tracing::warn!(
                source = ?source,
                mount,
                %error,
                "a directory is not mounted; runs start without it"
            );
            builder
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Turns {
    tracked: Arc<Mutex<Vec<(Conversation, bool)>>>,
}

impl Turns {
    pub(crate) fn track(&self, conversation: &Conversation) {
        let mut tracked = lock(&self.tracked);
        if !tracked.iter().any(|(entry, _)| entry == conversation) {
            tracked.push((conversation.clone(), false));
        }
    }

    pub(crate) fn start(&self, conversation: &Conversation) -> bool {
        let mut tracked = lock(&self.tracked);
        if conversation.state() != SessionState::Alive {
            return false;
        }
        let Some((_, busy)) = tracked.iter_mut().find(|(entry, _)| entry == conversation) else {
            return false;
        };
        *busy = true;
        true
    }

    pub(crate) fn finish(&self, conversation: &Conversation) -> bool {
        let mut tracked = lock(&self.tracked);
        let Some((_, busy)) = tracked.iter_mut().find(|(entry, _)| entry == conversation) else {
            return false;
        };
        let was_busy = std::mem::replace(busy, false);
        was_busy && !tracked.iter().any(|(_, busy)| *busy)
    }

    pub(crate) fn untrack(&self, conversation: &Conversation) -> bool {
        let mut tracked = lock(&self.tracked);
        let Some(at) = tracked.iter().position(|(entry, _)| entry == conversation) else {
            return false;
        };
        let (_, was_busy) = tracked.swap_remove(at);
        was_busy && !tracked.iter().any(|(_, busy)| *busy)
    }
}

struct FinishBuild {
    inner: Arc<Inner>,
    id: ConversationId,
    done: watch::Sender<bool>,
}

impl Drop for FinishBuild {
    fn drop(&mut self) {
        lock(&self.inner.building).remove(&self.id);
        let _ = self.done.send(true);
    }
}

/// Spawns the status reporter for `conversation`, reporting through `push`
/// and resetting `backoff` on completed replies.
fn spawn_reporter(
    conversation: &Conversation,
    push: Push,
    backoff: ReconnectBackoff,
    turns: Turns,
) {
    let events = conversation.subscribe_events();
    let deltas = conversation.subscribe_deltas();
    let errors = conversation.subscribe_errors();
    turns.track(conversation);
    tokio::spawn(report(
        events,
        deltas,
        errors,
        push,
        backoff,
        Some((turns, conversation.clone())),
    ));
}

/// Reports until all of the conversation's channels have closed. They
/// close together as the run ends, when its last reports, its success or
/// its failure, can still be queued, so each channel is drained to its
/// close. Deltas are drained ahead of events, so a round's activity
/// pulses precede the idle the main chain's next wait or its run's
/// success pushes when both sit queued.
async fn report(
    mut events: broadcast::Receiver<SessionEvent>,
    mut deltas: broadcast::Receiver<Delta>,
    mut errors: broadcast::Receiver<SessionFailure>,
    push: Push,
    backoff: ReconnectBackoff,
    turn: Option<(Turns, Conversation)>,
) {
    let (mut deltas_open, mut events_open, mut errors_open) = (true, true, true);
    loop {
        tokio::select! {
            biased;
            received = deltas.recv(), if deltas_open => match received {
                Ok(delta) => {
                    if turn
                        .as_ref()
                        .is_none_or(|(turns, conversation)| turns.start(conversation))
                    {
                        on_delta(&delta, &push);
                    }
                }
                // Pulses are ephemeral: a lost chunk's LED state is
                // repaired by the next one or by the next wait's idle.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => deltas_open = false,
            },
            received = events.recv(), if events_open => match received {
                Ok(event) => on_event(&event, &push, &backoff, turn.as_ref()),
                // A lagged receiver missed at most a status transition the
                // next event restates; the transcript still holds every event.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => events_open = false,
            },
            received = errors.recv(), if errors_open => match received {
                Ok(failure) => {
                    on_error(&failure, &push);
                    if let Some((turns, conversation)) = &turn {
                        let _ = turns.finish(conversation);
                    }
                }
                // Reports are ephemeral like the deltas; a lagged receiver
                // missed a failure the error frame already reported.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => errors_open = false,
            },
            else => {
                if let Some((turns, conversation)) = &turn
                    && turns.untrack(conversation)
                {
                    push.push_idle();
                }
                return;
            }
        }
    }
}

/// The activity pulse that lights the status LED: Generating for answer
/// content, Thinking for the reasoning side channel.
fn on_delta(delta: &Delta, push: &Push) {
    let activity = match delta.kind {
        DeltaKind::Reasoning => Activity::Thinking,
        // `Text`, or any other kind of the conversation's
        // `#[non_exhaustive]` `DeltaKind`: the agent is producing output.
        _ => Activity::Generating,
    };
    push.push_activity("Streaming response...", "an agent response chunk", activity);
}

/// The side effects the server wires to the conversation's events: the
/// backoff reset at a completed reply (an agent reply is useful gateway
/// work), and the idle status that releases the turn-dispatch Thinking
/// push once the main chain waits on its inbox or its run succeeds. A
/// reply alone leaves the status busy, since a message that lands as it
/// does makes the loop go on. A failed run's end pushes nothing, since
/// its failure report sets the status.
fn on_event(
    event: &SessionEvent,
    push: &Push,
    backoff: &ReconnectBackoff,
    turn: Option<&(Turns, Conversation)>,
) {
    if event.replayed {
        return;
    }
    let Ok(event) = Event::deserialize(&event.event) else {
        return;
    };
    match event {
        Event::AssistantReply { .. } => {
            backoff.record_useful_work();
        }
        Event::InboxMessage { provenance, .. }
            if provenance.task == TaskId::from(ChainId::root()) =>
        {
            if let Some((turns, conversation)) = turn {
                let _ = turns.start(conversation);
            }
        }
        Event::InboxWaiting { provenance, .. } | Event::RunSucceeded { provenance, .. }
            if provenance.task == TaskId::from(ChainId::root()) =>
        {
            let idle = match turn {
                Some((turns, conversation)) => turns.finish(conversation),
                None => true,
            };
            if idle {
                push.push_idle();
            }
        }
        _ => {}
    }
}

/// The operator-facing failure status for one of the conversation's
/// failure reports. The conversation reports the kind - a failed model
/// turn or tool call the program survived, a run that ended in error, or
/// a run a close cut short - and the server labels it; the report's
/// message passes through as the description, the same text the socket's
/// error frame reports. Each kind is terminal for its turn, so this status
/// releases the turn-dispatch Thinking push at once. A run that failed or
/// was cut short waits on its inbox no more, so for it this status is the
/// one frame that does; without it the status bar's sustained amber LED
/// never returns to idle.
fn on_error(failure: &SessionFailure, push: &Push) {
    // The match is exhaustive on purpose: a new kind fails this build until
    // it is labelled here.
    let label = match failure.kind {
        FailureKind::ModelTurnFailed => "Model turn failed",
        FailureKind::ToolCallFailed => "Tool call failed",
        FailureKind::RunFailed | FailureKind::Canceled | FailureKind::Unrecorded => {
            RUN_FAILED_LABEL
        }
    };
    push.push_failure(label, &failure.message, Activity::General);
}

/// How long a journal no file of which changed stays before a read of the
/// list removes it.
const JOURNAL_RETENTION: Duration = Duration::from_hours(30 * 24);

/// The most characters of a conversation's first message its title in the
/// list holds, so a long message cannot bloat every list frame.
const TITLE_CHARS: usize = 120;

const UNHELD_GRACE: Duration = Duration::from_mins(5);

const EMPTY_RETENTION: Duration = Duration::from_hours(24);

const STOP_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Listed {
    entries: HashMap<ConversationId, ((SystemTime, u64), Entry)>,
    version: u64,
}

impl Listed {
    fn get(&self, id: &ConversationId, stamp: (SystemTime, u64)) -> (Option<Entry>, u64) {
        let entry = self
            .entries
            .get(id)
            .filter(|(listed, _)| *listed == stamp)
            .map(|(_, entry)| entry.clone());
        (entry, self.version)
    }

    fn insert(&mut self, id: ConversationId, stamp: (SystemTime, u64), entry: Entry, version: u64) {
        if self.version == version {
            self.entries.insert(id, (stamp, entry));
        }
    }

    fn invalidate(&mut self, id: &ConversationId) -> bool {
        self.version = self.version.wrapping_add(1);
        self.entries.remove(id).is_some()
    }

    fn retain(&mut self, ids: &HashSet<ConversationId>) {
        self.entries.retain(|id, _| ids.contains(id));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Listed(ResumableConversation),
    Ended,
    Empty,
    Unreadable,
}

/// Locks `mutex`. Every mutation behind these locks is one insert, remove,
/// or count step, so a poisoned lock still holds a usable map.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
/// `registry` holds the Gateway that each tool call of a library Plugin
/// is lent ([`resources`]). `mcp` is the `[agents] mcp` setting: the mcp
/// Pack is installed over the servers of the file it names. `plugins` is
/// the `[agents] plugins` setting: the directory whose library Plugins
/// are loaded.
fn server_packs(registry: &Registry, mcp: Option<&Path>, plugins: Option<&Path>) -> PluginPacks {
    let (packs, reports) = with_plugins(&resources(registry), read_mcp_servers(mcp), plugins);
    PluginPacks {
        _reports: reports,
        ..packs
    }
}

/// The `mcpServers` object of the `mcp.json`-format file at `setting`,
/// with every other top-level key ignored. No setting or a missing file
/// gives an empty object, and so does a file that cannot be read or is
/// not an `mcpServers` object, with a warning that names the file and the
/// rule and holds no entry value. The object is handed on as it stands:
/// the mcp Pack refuses a malformed entry on its own, and the other
/// servers still connect.
fn read_mcp_servers(setting: Option<&Path>) -> Value {
    let none = || Value::Object(Map::new());
    let Some(path) = setting else {
        return none();
    };
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return none(),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "the MCP file could not be read; no MCP servers are configured"
            );
            return none();
        }
    };
    let document = match serde_json::from_str::<Value>(&text) {
        Ok(document) => document,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "the MCP file is not valid JSON; no MCP servers are configured"
            );
            return none();
        }
    };
    let Value::Object(mut top) = document else {
        tracing::warn!(
            path = %path.display(),
            "the MCP file must be a JSON object; no MCP servers are configured"
        );
        return none();
    };
    match top.remove("mcpServers") {
        None => none(),
        Some(servers @ Value::Object(_)) => servers,
        Some(_) => {
            tracing::warn!(
                path = %path.display(),
                "the MCP file's `mcpServers` must be a JSON object; no MCP servers are configured"
            );
            none()
        }
    }
}

/// The linked mcp Plugin installs first, over the `servers` object, with
/// the handle of the runtime this is called on. Then every library Plugin
/// in the directory `plugins` loads, when the server is given one, and
/// every tool call of its Packs is lent `resources`.
fn with_plugins(
    resources: &HostResources,
    servers: Value,
    plugins: Option<&Path>,
) -> (PluginPacks, Vec<PluginReport>) {
    let mut registry = PackRegistry::new();
    if let Ok(runtime) = Handle::try_current()
        && let Err(error) = plugin_mcp::install(&mut registry, servers, runtime)
    {
        tracing::warn!(%error, "Plugin failed");
    }
    let mut reports = Vec::new();
    // A directory that is known to be missing is a state: a build that has
    // not placed its Plugins has none.
    if let Some(directory) = plugins.filter(|directory| directory.try_exists().unwrap_or(true)) {
        let report = insert_plugin_dir(&mut registry, directory, resources);
        log_report(&report);
        reports.push(report);
    }
    let packs = PluginPacks {
        entries: registry
            .into_entries()
            .map(|(info, _, factory)| (info, factory))
            .collect(),
        _reports: Vec::new(),
    };
    for pack in SHIPPED_PACKS {
        if !packs.holds(pack) {
            tracing::warn!(
                directory = ?plugins,
                pack,
                "no library Plugin inserted a Pack that Workshop ships; an agent that requires it is refused"
            );
        }
    }
    (packs, reports)
}

/// Logs each Plugin `report` lists as loaded, and each failure in it as a
/// warning naming the library's path.
fn log_report(report: &PluginReport) {
    for plugin in report.plugins() {
        tracing::info!(
            name = plugin.name(),
            version = plugin.version(),
            source = ?plugin.source(),
            "Plugin loaded"
        );
    }
    for error in report.failures() {
        let path = error.facts.get(&ErrorFact::Path).and_then(Value::as_str);
        tracing::warn!(path, %error, "Plugin failed");
    }
}

/// One loaded Pack: its info, and its factory or the reason it is
/// unavailable.
type PackEntry = (PackInfo, Result<Arc<dyn PackFactory>, Error>);

/// The Packs the server loads once at startup. Each run's Host is built
/// over a copy of these entries, so no library opens twice and each MCP
/// server keeps its one connection.
struct PluginPacks {
    entries: Vec<PackEntry>,
    _reports: Vec<PluginReport>,
}

impl PluginPacks {
    /// A new registry holding a copy of every entry: the same factory
    /// behind its `Arc`, or the same reason of an unavailable Pack.
    fn registry(&self) -> Result<PackRegistry, Error> {
        let mut registry = PackRegistry::new();
        for (info, factory) in &self.entries {
            match factory {
                Ok(factory) => {
                    let factory = Arc::clone(factory);
                    registry.insert(*info, move |id: &PackId| factory.new_pack(id))?;
                }
                Err(reason) => registry.insert_unavailable(*info, reason.clone())?,
            }
        }
        Ok(registry)
    }

    /// Whether a loaded Pack has the full name `pack`.
    fn holds(&self, pack: &str) -> bool {
        self.entries.iter().any(|(info, _)| info.fqn == pack)
    }
}

/// The Packs that only a library Plugin Workshop ships inserts: the file
/// tools, from the std Plugin, the shell, from the bashkit Plugin, the web
/// tools, from the web Plugin, and the `urls` native prelude, from the urls
/// Plugin.
const SHIPPED_PACKS: [&str; 4] = ["runvil/std", "runvil/bash", "runvil/web", "runvil/urls"];

/// What the library Plugins in one directory do when they are loaded.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PluginListing {
    /// Each Plugin that loads, as its name, a space, and its version, in
    /// the order the directory loads them.
    pub loaded: Vec<String>,
    /// Each library that does not load, as its path and the reason.
    pub failed: Vec<String>,
}

/// Loads every library Plugin in `directory`, lists what each did, and
/// unloads them all again.
///
/// The desktop app prints the listing for `runvil-workshop --plugins`.
/// Workshop keeps no log, so this is how a person, or an installer test,
/// sees which Plugins an installation loads.
///
/// # Errors
/// Returns the I/O error when `directory` cannot be read, as when it does
/// not exist.
pub fn list_plugin_dir(directory: &Path) -> io::Result<PluginListing> {
    let _ = fs::read_dir(directory)?;
    let mut packs = PackRegistry::new();
    // A listing only loads and unloads the Plugins, so it offers them
    // empty resources.
    let report = insert_plugin_dir(&mut packs, directory, &HostResources::new());
    if let Some(failure) = report.failures().iter().find(|failure| {
        failure
            .facts
            .get(&ErrorFact::Reason)
            .and_then(Value::as_str)
            == Some("directory")
    }) {
        return Err(io::Error::other(failure.to_string()));
    }
    let loaded = report
        .plugins()
        .iter()
        .map(|plugin| format!("{} {}", plugin.name(), plugin.version()))
        .collect();
    let failed = report
        .failures()
        .iter()
        .map(|failure| {
            let path = failure
                .facts
                .get(&ErrorFact::Path)
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!("{path}: {failure}")
        })
        .collect();
    Ok(PluginListing { loaded, failed })
}

/// What the server offers every library Plugin it loads: the Gateway that
/// `registry` holds. The Harness asks for it as each tool call of such a
/// Plugin starts, so a replaced Gateway serves the next call, and a call
/// that starts while the heartbeat reports the Gateway down is lent
/// resources that leave it out. The web Pack sends a search to the
/// Gateway its call is lent.
fn resources(registry: &Registry) -> HostResources {
    let mut resources = HostResources::new();
    let registry = registry.clone();
    // The first offer on empty resources, so the Gateway's name is free
    // and the call cannot be refused.
    let _ = provide_gateway_resources(&mut resources, move || reachable_gateway(&registry));
    resources
}

/// The Gateway `registry` holds now, when the heartbeat says it is
/// reachable: its API root and its bearer key. `None` when no gateway
/// handles are registered, when the heartbeat reports the Gateway down,
/// and when the current generation's URL or key cannot build.
fn reachable_gateway(registry: &Registry) -> Option<(GatewayEndpoint, SecretString)> {
    let handles = registry.state::<GatewayHandles>()?;
    if !handles.health().is_reachable() {
        return None;
    }
    let gateway = UsableGateway::read(&handles)?;
    Some((gateway.endpoint, gateway.key))
}

/// The Host finder over the agents folder at `agents_path`: the source
/// `load_agent` reads for each name, or its refusal mapped to
/// [`ErrorCode::NotFound`] for unknown agents and [`ErrorCode::Io`] for
/// unreadable sources. It comes inside an `Arc`, as a Host's builder
/// takes its finder.
fn agent_finder(agents_path: PathBuf) -> Arc<dyn PromptFinder> {
    Arc::new(move |name: &str| {
        load_agent(&agents_path, name)
            .map(|(_file, source)| source)
            .map_err(|refusal| {
                let code = match refusal {
                    LaunchError::UnknownAgent { .. } => ErrorCode::NotFound,
                    _ => ErrorCode::Io,
                };
                Error::new(code, refusal.to_string(), code.prose())
            })
    })
}

/// The server's launcher of agent conversations: discovery, launch,
/// lookup, and close, plus the server-side work a launch wires up - the
/// run's setup and the status reporter.
///
/// Typed and construction-phased: the registry, the server's backoff, the
/// journal directory, and the Plugins every run's Host is built over are captured when
/// the composition root builds it, and the other subsystems are read
/// through the registry at the point of use, so this handle never holds
/// another subsystem's handle.
#[derive(Clone)]
pub struct AgentSessions {
    inner: Arc<Inner>,
}

/// The shared state behind the cloneable handle.
struct Inner {
    /// The subsystem registry: the gateway and menu handles and the push
    /// facade are read through it.
    registry: Registry,
    /// Reset on completed replies: an agent reply is useful gateway work.
    backoff: ReconnectBackoff,
    /// The folder the launchable agents are discovered in.
    agents_path: PathBuf,
    mounts: Vec<MountConfig>,
    /// The directory the conversations' journals sit in.
    journals: PathBuf,
    /// The inference broker every run's setup holds.
    broker: WorkshopBroker,
    /// The Packs the server loaded once, which each run's Host is built
    /// over.
    packs: PluginPacks,
    /// What the list last read from each journal.
    listed: Mutex<Listed>,
    /// How many sockets hold each conversation, as [`Attachment`]s.
    holds: Mutex<HashMap<ConversationId, Hold>>,
    building: Mutex<HashMap<ConversationId, watch::Receiver<bool>>>,
    turns: Turns,
    gates: Mutex<HashMap<ConversationId, Weak<tokio::sync::Mutex<()>>>>,
    lists: watch::Sender<()>,
    /// The running conversations.
    conversations: Conversations,
}

struct Hold {
    conversation: Conversation,
    sockets: usize,
    idle: u64,
}

impl fmt::Debug for AgentSessions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSessions")
            .field("conversations", &self.inner.conversations)
            .finish_non_exhaustive()
    }
}

impl AgentSessions {
    /// Builds the launcher for `config` over the subsystem registry and
    /// the server's reconnect backoff. The only file this reads is the
    /// `[agents] mcp` file, when the setting names one, and the only
    /// connections it starts are the background ones to that file's MCP
    /// servers, on the server's runtime. It opens each dynamic library in
    /// the `[agents] plugins` directory, when the setting names one, and
    /// loads its Plugin, which runs that library's code. Nothing else is
    /// spawned and nothing else touches the filesystem here: a
    /// conversation's journal opens under the state directory when its run
    /// starts.
    #[must_use]
    pub fn new(config: &Config, registry: Registry, backoff: ReconnectBackoff) -> Self {
        let packs = server_packs(
            &registry,
            config.agents.mcp.as_deref(),
            config.agents.plugins.as_deref(),
        );
        Self {
            inner: Arc::new(Inner {
                agents_path: config.agents.path.clone(),
                mounts: config.agents.mounts.clone(),
                journals: config
                    .server
                    .state_dir
                    .join(HARNESS_STATE_DIR)
                    .join(CONVERSATIONS_DIR),
                broker: WorkshopBroker::new(registry.clone()),
                packs,
                conversations: Conversations::new(),
                listed: Mutex::default(),
                holds: Mutex::default(),
                building: Mutex::default(),
                turns: Turns::default(),
                gates: Mutex::default(),
                lists: watch::Sender::new(()),
                registry,
                backoff,
            }),
        }
    }

    /// The launchable agent names: the `.md` file stems under the
    /// configured agents directory plus the built-in `chat`, sorted.
    #[must_use]
    pub fn discover(&self) -> Vec<String> {
        discover_agents(&self.inner.agents_path)
    }

    /// Launches a conversation running the discovered agent `name` and
    /// returns it with its channels, subscribed before the run starts so
    /// the launching socket sees everything the run reports, a parse
    /// failure included. Its run goes until its program returns, fails,
    /// or [`close`](Self::close) drops it; a stop drops only the round in
    /// flight.
    ///
    /// A launch with no usable gateway is refused before the agent is
    /// read, since its every model round would fail.
    ///
    /// # Errors
    /// Returns [`LaunchRefusal::GatewayUnusable`] when no gateway is
    /// registered or its URL or key cannot build, and the conversation's
    /// own [`LaunchError`] otherwise: an unknown agent or an unreadable
    /// agent source.
    async fn launch(
        &self,
        name: &str,
    ) -> Result<(Conversation, Receivers, Attachment), LaunchRefusal> {
        if usable_gateway(&self.inner.registry).is_none() {
            return Err(LaunchRefusal::GatewayUnusable);
        }
        // The folder walk and the source read are filesystem work, so
        // they run on the blocking pool; a worker that cannot report is
        // the same unreadable state as an unreadable file. The run reads
        // the agent again through the Host's finder when it parses it.
        let agents_path = self.inner.agents_path.clone();
        let agent = name.to_owned();
        tokio::task::spawn_blocking(move || load_agent(&agents_path, &agent))
            .await
            .unwrap_or_else(|join| {
                Err(LaunchError::Unreadable {
                    source: io::Error::other(join),
                })
            })?;
        let conversation = self.inner.conversations.open(name);
        let receivers = Receivers::subscribe(&conversation);
        let hold = self.attach(&conversation);
        spawn_reporter(
            &conversation,
            self.inner.registry.push(),
            self.inner.backoff.clone(),
            self.inner.turns.clone(),
        );
        tokio::spawn(self.clone().drive(conversation.clone(), None));
        Ok((conversation, receivers, hold))
    }

    fn turn_started(&self, conversation: &Conversation) -> bool {
        self.inner.turns.start(conversation)
    }

    /// Opens the conversation with this id again from the unfinished run
    /// of its journal and returns it with its channels, as a launch does;
    /// a conversation that runs is returned as it is, so the resume
    /// attaches to it; one that is closing is waited for, up to
    /// `STOP_WAIT`, and reopened once it ends, else refused as `Closing`.
    /// Each replayed record reaches the conversation as a live one does,
    /// so the socket that attaches sees the transcript from the top.
    async fn reopen(
        &self,
        id: &str,
    ) -> Result<(Conversation, Receivers, Attachment), ResumeRefusal> {
        let id = ConversationId::parse(id).ok_or(ResumeRefusal::Unknown)?;
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        loop {
            if let Some(conversation) = self.inner.conversations.get(&id) {
                if let Some(hold) = self.hold(&conversation) {
                    let receivers = Receivers::subscribe(&conversation);
                    return Ok((conversation, receivers, hold));
                }
                tokio::time::timeout_at(deadline, conversation.ended())
                    .await
                    .map_err(|_| ResumeRefusal::Closing)?;
                continue;
            }
            if usable_gateway(&self.inner.registry).is_none() {
                return Err(ResumeRefusal::GatewayUnusable);
            }
            let gate = self.gate_for(&id);
            let guard = gate.lock().await;
            if self.inner.conversations.get(&id).is_some() {
                continue;
            }
            let building = lock(&self.inner.building).get(&id).cloned();
            if let Some(mut built) = building {
                drop(guard);
                let _ = tokio::time::timeout_at(deadline, built.wait_for(|done| *done))
                    .await
                    .map_err(|_| ResumeRefusal::Closing)?;
                continue;
            }
            let path = self.journal_path(&id);
            let journal = Journal::open_existing(&path)
                .await?
                .ok_or(ResumeRefusal::Unknown)?;
            let (run, launch) = journal.unfinished().await?.ok_or(ResumeRefusal::Unknown)?;
            let Some(conversation) = self.inner.conversations.reopen(id.clone(), launch.prompt)
            else {
                continue;
            };
            let receivers = Receivers::subscribe(&conversation);
            let hold = self.attach(&conversation);
            spawn_reporter(
                &conversation,
                self.inner.registry.push(),
                self.inner.backoff.clone(),
                self.inner.turns.clone(),
            );
            drop(guard);
            tokio::spawn(
                self.clone()
                    .drive(conversation.clone(), Some((journal, run))),
            );
            return Ok((conversation, receivers, hold));
        }
    }

    async fn discard(
        &self,
        id: &str,
        attached: Option<&Conversation>,
    ) -> Result<(), (DiscardRefusal, bool)> {
        let id = ConversationId::parse(id).ok_or((DiscardRefusal::Unknown, false))?;
        let gate = self.gate_for(&id);
        let running = {
            let _guard = gate.lock().await;
            let running = self.inner.conversations.get(&id);
            if let Some(conversation) = &running {
                let held_here = attached == Some(conversation);
                let holds = lock(&self.inner.holds);
                if holds.get(&id).is_some_and(|hold| {
                    hold.conversation == *conversation && hold.sockets > usize::from(held_here)
                }) {
                    return Err((DiscardRefusal::Open, false));
                }
                conversation.close();
            }
            running
        };
        let stopped = running.is_some();
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        if let Some(conversation) = running {
            tokio::time::timeout_at(deadline, conversation.ended())
                .await
                .map_err(|_| (DiscardRefusal::Running, true))?;
        }
        let building = lock(&self.inner.building).get(&id).cloned();
        if let Some(mut built) = building {
            let _ = tokio::time::timeout_at(deadline, built.wait_for(|done| *done))
                .await
                .map_err(|_| (DiscardRefusal::Running, stopped))?;
        }
        let _guard = gate.lock().await;
        if self.inner.conversations.get(&id).is_some() {
            return Err((DiscardRefusal::Open, stopped));
        }
        if lock(&self.inner.building).contains_key(&id) {
            return Err((DiscardRefusal::Running, stopped));
        }
        let cached = lock(&self.inner.listed).invalidate(&id);
        let (removed, existed) = self.remove_files(Vec::from([id])).await;
        if stopped || cached || existed {
            self.inner.lists.send_replace(());
        }
        if removed {
            Ok(())
        } else {
            Err((DiscardRefusal::Kept, stopped))
        }
    }

    fn subscribe_lists(&self) -> watch::Receiver<()> {
        self.inner.lists.subscribe()
    }

    /// The conversations the agent list names, newest first: each one
    /// whose journal holds an unfinished run and a first message, those
    /// that run in this process included. A journal is read again only
    /// when one of its files changed since the last read. After the reads
    /// it removes, unless the conversation runs, the files of each journal
    /// none of which changed for [`JOURNAL_RETENTION`], ended or not, of
    /// each journal whose unfinished run has no first message and none of
    /// whose files changed for [`EMPTY_RETENTION`], and side files with no
    /// database.
    async fn resumable(&self) -> Vec<ResumableConversation> {
        let directory = self.inner.journals.clone();
        let found = tokio::task::spawn_blocking(move || journal_files(&directory))
            .await
            .unwrap_or_default();
        let ids = found
            .iter()
            .map(|files| files.id.clone())
            .collect::<HashSet<_>>();
        lock(&self.inner.listed).retain(&ids);
        let now = SystemTime::now();
        let mut resumable = Vec::new();
        let mut unused = Vec::new();
        for files in found {
            if files.unreadable {
                tracing::warn!(
                    conversation = %files.id,
                    "a conversation's journal files could not be read, so it is neither listed nor removed"
                );
                continue;
            }
            let running = self.inner.conversations.get(&files.id).is_some()
                || lock(&self.inner.building).contains_key(&files.id);
            let age = now.duration_since(files.touched).unwrap_or_default();
            if !running && (!files.has_db || age > JOURNAL_RETENTION) {
                unused.push((files.id, (files.touched, files.size, files.has_db)));
                continue;
            }
            match self.entry_of(&files).await {
                Some(Entry::Listed(entry)) => resumable.push(entry),
                Some(Entry::Empty) if !running && age > EMPTY_RETENTION => {
                    unused.push((files.id, (files.touched, files.size, files.has_db)));
                }
                Some(Entry::Ended | Entry::Empty | Entry::Unreadable) | None => {}
            }
        }
        if !unused.is_empty() {
            unused.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
            let gates = unused
                .iter()
                .map(|(id, _)| self.gate_for(id))
                .collect::<Vec<_>>();
            let mut guards = Vec::with_capacity(gates.len());
            for gate in &gates {
                guards.push(gate.lock().await);
            }
            let stamps = {
                let building = lock(&self.inner.building);
                unused
                    .into_iter()
                    .filter(|(id, _)| {
                        self.inner.conversations.get(id).is_none() && !building.contains_key(id)
                    })
                    .collect::<HashMap<_, _>>()
            };
            let removed = self.remove_unchanged_files(stamps).await;
            let mut listed = lock(&self.inner.listed);
            for id in removed {
                listed.invalidate(&id);
            }
            drop(guards);
        }
        resumable
    }

    fn gate_for(&self, id: &ConversationId) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = lock(&self.inner.gates);
        if let Some(gate) = gates.get(id).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        gates.insert(id.clone(), Arc::downgrade(&gate));
        gate
    }

    async fn entry_of(&self, files: &JournalFiles) -> Option<Entry> {
        let stamp = (files.touched, files.size);
        if let (Some(cached), _) = lock(&self.inner.listed).get(&files.id, stamp) {
            return Some(cached);
        }
        let gate = self.gate_for(&files.id);
        let _guard = gate.lock().await;
        let (cached, version) = lock(&self.inner.listed).get(&files.id, stamp);
        if cached.is_some() {
            return cached;
        }
        match self.resumable_in(&files.id).await {
            Ok(Some(entry)) => {
                lock(&self.inner.listed).insert(files.id.clone(), stamp, entry.clone(), version);
                Some(entry)
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    conversation = %files.id,
                    %error,
                    "a conversation's journal could not be read, so it is not listed"
                );
                if !error.is_transient() {
                    lock(&self.inner.listed).insert(
                        files.id.clone(),
                        stamp,
                        Entry::Unreadable,
                        version,
                    );
                }
                Some(Entry::Unreadable)
            }
        }
    }

    async fn remove_files(&self, ids: Vec<ConversationId>) -> (bool, bool) {
        let directory = self.inner.journals.clone();
        tokio::task::spawn_blocking(move || match read_journal_files(&directory) {
            Ok(found) => {
                let files = found
                    .into_iter()
                    .filter(|files| ids.contains(&files.id))
                    .collect::<Vec<_>>();
                let existed = !files.is_empty();
                (remove_journals(&files), existed)
            }
            Err(error) => {
                tracing::warn!(
                    directory = ?directory,
                    %error,
                    "the journals directory could not be read, so no journal was removed"
                );
                (false, false)
            }
        })
        .await
        .unwrap_or((false, false))
    }

    async fn remove_unchanged_files(
        &self,
        stamps: HashMap<ConversationId, (SystemTime, u64, bool)>,
    ) -> Vec<ConversationId> {
        let directory = self.inner.journals.clone();
        tokio::task::spawn_blocking(move || {
            let files = journal_files(&directory)
                .into_iter()
                .filter(|files| {
                    !files.unreadable
                        && stamps.get(&files.id) == Some(&(files.touched, files.size, files.has_db))
                })
                .collect::<Vec<_>>();
            let ids = files
                .iter()
                .map(|files| files.id.clone())
                .collect::<Vec<_>>();
            remove_journals(&files);
            ids
        })
        .await
        .unwrap_or_default()
    }

    async fn resumable_in(&self, id: &ConversationId) -> Result<Option<Entry>, JournalError> {
        let path = self.journal_path(id);
        let probe = path.clone();
        let meta = match tokio::task::spawn_blocking(move || fs::metadata(&probe)).await {
            Ok(Ok(meta)) => meta,
            Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Ok(Err(source)) => {
                return Err(JournalError::Io {
                    context: format!("stat {}", path.display()),
                    source,
                });
            }
            Err(join) => {
                return Err(JournalError::Io {
                    context: format!("stat {}", path.display()),
                    source: io::Error::other(join),
                });
            }
        };
        if !meta.is_file() {
            return Err(JournalError::Corrupt(format!(
                "journal path {} is not a regular file",
                path.display()
            )));
        }
        if meta.len() == 0 {
            return Ok(Some(Entry::Empty));
        }
        let Some(journal) = Journal::open_existing(&path).await? else {
            return Ok(Some(Entry::Empty));
        };
        let Some((run, launch)) = journal.unfinished().await? else {
            let entry = if journal.has_runs().await? {
                Entry::Ended
            } else {
                Entry::Empty
            };
            return Ok(Some(entry));
        };
        let main = TaskId::from(ChainId::root()).to_string();
        let mut seen = false;
        let title = journal
            .find_event(run, &main, "inbox_message", |payload| {
                seen = true;
                payload["text"].as_str().and_then(conversation_title)
            })
            .await?;
        if !seen {
            return Ok(Some(Entry::Empty));
        }
        let title = title.unwrap_or_else(|| launch.prompt.clone());
        Ok(Some(Entry::Listed(ResumableConversation::new(
            id.to_string(),
            launch.prompt,
            title,
        ))))
    }

    /// Runs `conversation`'s one run of its agent: the unfinished run of
    /// its journal `resumed` holds, or a new one. A new run's selected
    /// model is read once the menu's catalog holds a chat-capable model,
    /// so a pick made while the catalog was empty is the one the run
    /// binds; a close during that wait ends the run before it begins.
    async fn drive(self, conversation: Conversation, resumed: Option<(Journal, RunId)>) {
        let _unhold = Unhold {
            sessions: &self,
            conversation: &conversation,
        };
        let events = conversation.subscribe_events();
        let watched = conversation.clone();
        let lists = &self.inner.lists;
        let listed_cache = &self.inner.listed;
        let listed = async move {
            watch_first_live_message(watched, events, listed_cache, lists).await;
            pending::<()>().await;
        };
        tokio::select! {
            () = conversation.run_harness(async {
                if resumed.is_none() {
                    self.inner.broker.chat_model_ready().await;
                }
                self.harness_for(&conversation, resumed).await
            }) => {}
            () = listed => {}
        }
        lock(&self.inner.listed).invalidate(conversation.id());
        self.inner.lists.send_replace(());
    }

    async fn harness_for(
        &self,
        conversation: &Conversation,
        resumed: Option<(Journal, RunId)>,
    ) -> Result<(Harness, impl Future<Output = bool> + use<>), String> {
        let (tx, rx) = oneshot::channel();
        let (built_tx, built_rx) = watch::channel(false);
        let id = conversation.id().clone();
        lock(&self.inner.building).insert(id.clone(), built_rx);
        let sessions = self.clone();
        let conversation = conversation.clone();
        tokio::spawn(async move {
            let finish = FinishBuild {
                inner: Arc::clone(&sessions.inner),
                id,
                done: built_tx,
            };
            let session = match resumed {
                Some((journal, run)) => match journal.resume(run).await {
                    Ok(session) => session,
                    Err(error) => {
                        let _ = tx.send(Err(ResumeRefusal::from(error).to_string()));
                        return;
                    }
                },
                None => match sessions.journal_of(conversation.id()).await {
                    Ok(journal) => journal.start(Launch {
                        prompt: conversation.agent().to_owned(),
                        args: "{}".to_owned(),
                        model: selected_model(&sessions.inner.registry),
                    }),
                    Err(error) => {
                        let _ = tx.send(Err(error));
                        return;
                    }
                },
            };
            if tx.is_closed() {
                return;
            }
            let setup = match session.setup(
                Arc::new(sessions.inner.broker.clone()),
                Arc::new(TokioTimer),
            ) {
                Ok(setup) => setup,
                Err(error) => {
                    let _ = tx.send(Err(error.located_message()));
                    return;
                }
            };
            let replaying = session.clone();
            let setup = RunSetup {
                recorder: conversation
                    .recorder(Arc::clone(&setup.recorder), move || replaying.replaying()),
                ..setup
            }
            .has_user(true)
            .streaming(live_pieces(conversation.clone()));
            let packs = match sessions.inner.packs.registry() {
                Ok(packs) => packs,
                Err(error) => {
                    let _ = tx.send(Err(error.located_message()));
                    return;
                }
            };
            let prompts = agent_finder(sessions.inner.agents_path.clone());
            let mounts = sessions.inner.mounts.clone();
            let replayed = session.clone();
            tokio::task::spawn_blocking(move || {
                let _finish = finish;
                let session = session;
                let result = session
                    .harness(packs, prompts, setup.vfs(run_vfs(&mounts)))
                    .map(|harness| (harness, replayed))
                    .map_err(|error| error.located_message());
                let _ = tx.send(result);
            });
        });
        let (harness, replayed) = rx
            .await
            .map_err(|join| format!("the agent could not be parsed: {join}"))??;
        Ok((harness, async move { replayed.replayed().await }))
    }

    /// The journal of the conversation `id`, made with its directory when
    /// there is none yet.
    async fn journal_of(&self, id: &ConversationId) -> Result<Journal, String> {
        let directory = self.inner.journals.clone();
        let path = self.journal_path(id);
        tokio::task::spawn_blocking(move || std::fs::create_dir_all(&directory))
            .await
            .map_err(|join| join.to_string())?
            .map_err(|error| error.to_string())?;
        Journal::open(&path)
            .await
            .map_err(|error| render_message(&error, LEAK_DETAIL))
    }

    /// Where the journal of the conversation `id` sits.
    fn journal_path(&self, id: &ConversationId) -> PathBuf {
        self.inner.journals.join(format!("{id}.db"))
    }
    /// The running conversation with this id, when one exists: what an
    /// `attach` frame and `run_id` read; a reconnect reattaches through
    /// `resume`.
    fn get(&self, id: &str) -> Option<Conversation> {
        self.inner.conversations.get(&ConversationId::new(id))
    }

    /// Ends the conversation with this id: its run is dropped unended, so
    /// it stays open in the journal, and the conversation leaves the table
    /// once it is. Returns whether a conversation was ended.
    #[must_use]
    pub fn close(&self, id: &str) -> bool {
        self.inner.conversations.close(&ConversationId::new(id))
    }

    fn attach(&self, conversation: &Conversation) -> Attachment {
        self.hold(conversation).unwrap_or_else(|| Attachment {
            sessions: self.clone(),
            conversation: conversation.clone(),
            held: false,
        })
    }

    fn hold(&self, conversation: &Conversation) -> Option<Attachment> {
        let mut holds = lock(&self.inner.holds);
        if conversation.state() != SessionState::Alive {
            return None;
        }
        let entry = holds
            .entry(conversation.id().clone())
            .or_insert_with(|| Hold {
                conversation: conversation.clone(),
                sockets: 0,
                idle: 0,
            });
        if entry.conversation != *conversation {
            *entry = Hold {
                conversation: conversation.clone(),
                sockets: 0,
                idle: 0,
            };
        }
        entry.sockets += 1;
        Some(Attachment {
            sessions: self.clone(),
            conversation: conversation.clone(),
            held: true,
        })
    }

    fn detach(&self, conversation: &Conversation, close: bool) -> Option<u64> {
        let mut holds = lock(&self.inner.holds);
        let hold = holds
            .get_mut(conversation.id())
            .filter(|hold| hold.conversation == *conversation)?;
        hold.sockets = hold.sockets.saturating_sub(1);
        if hold.sockets > 0 {
            return None;
        }
        if close {
            conversation.close();
        }
        hold.idle += 1;
        Some(hold.idle)
    }

    fn close_unheld(&self, conversation: Conversation, idle: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            conversation.close();
            return;
        };
        let sessions = self.clone();
        runtime.spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(UNHELD_GRACE) => {}
                () = conversation.ended() => return,
            }
            let holds = lock(&sessions.inner.holds);
            if holds.get(conversation.id()).is_some_and(|hold| {
                hold.conversation == conversation && hold.sockets == 0 && hold.idle == idle
            }) {
                conversation.close();
            }
        });
    }

    /// The one run of the running conversation with this id, as its
    /// journal issued it; `None` when no such conversation is running or
    /// its run has not begun.
    #[must_use]
    pub fn run_id(&self, id: &str) -> Option<RunId> {
        self.get(id)?.run_id()
    }
}

/// The run's streaming callback: publishes each live piece of a section's
/// own round into `conversation`, under the round's id. It sends on the
/// conversation's own broadcast and returns, and it calls nothing of the
/// Harness.
fn live_pieces(conversation: Conversation) -> impl Fn(Round, HarnessDelta) + Send + Sync + 'static {
    move |round, piece| {
        let (kind, content) = match piece {
            HarnessDelta::Text(text) => (DeltaKind::Text, text),
            HarnessDelta::Reasoning(text) => (DeltaKind::Reasoning, text),
        };
        conversation.publish_delta(round.id, kind, content);
    }
}

/// A refused agent launch, relayed to the client as an error frame.
#[derive(Debug, thiserror::Error)]
enum LaunchRefusal {
    /// No gateway is registered, or the registered gateway's URL or key
    /// cannot build, so no agent could complete a model round.
    #[error("agent sessions need a usable gateway binding; check the gateway base URL and key")]
    GatewayUnusable,
    /// The agent was refused.
    #[error(transparent)]
    Refused(#[from] LaunchError),
}

fn mount_all(
    mut builder: VfsRefBuilder,
    seen: &mut HashSet<String>,
    mounts: &[MountConfig],
) -> VfsRefBuilder {
    for mount in mounts {
        if let Some(point) = mount.mount_point().filter(|_| mount.source.is_absolute()) {
            builder = mount_into(builder, seen, &point, &mount.source);
        } else {
            tracing::warn!(
                at = %mount.at,
                source = ?mount.source,
                "a mount's source is not an absolute path, or its path is not an absolute virtual path below the root, so runs start without it"
            );
        }
    }
    builder
}

#[cfg(test)]
fn mounted(mounts: &[MountConfig]) -> VfsRef {
    let builder = VfsRef::builder().mount("/", MemoryBackend::new());
    let mut seen = HashSet::new();
    mount_all(builder, &mut seen, mounts).build()
}

/// One socket's hold on a conversation. The conversation runs on while
/// any socket holds it: a socket that goes away lets go of its hold, and
/// a socket that closes the conversation releases it, which closes the
/// conversation only when no other socket holds it, so a tab closed in one
/// client never stops the conversation another client still shows.
pub(super) struct Attachment {
    sessions: AgentSessions,
    conversation: Conversation,
    held: bool,
}

impl Attachment {
    /// Releases this hold, and closes the conversation when it was the
    /// last one. Returns whether the conversation was closed.
    pub(super) fn release(mut self) -> bool {
        std::mem::take(&mut self.held) && self.sessions.detach(&self.conversation, true).is_some()
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if self.held
            && let Some(idle) = self.sessions.detach(&self.conversation, false)
        {
            self.sessions.close_unheld(self.conversation.clone(), idle);
        }
    }
}

struct Unhold<'a> {
    sessions: &'a AgentSessions,
    conversation: &'a Conversation,
}

impl Drop for Unhold<'_> {
    fn drop(&mut self) {
        let mut holds = lock(&self.sessions.inner.holds);
        if holds
            .get(self.conversation.id())
            .is_some_and(|hold| hold.conversation == *self.conversation)
        {
            holds.remove(self.conversation.id());
        }
    }
}
/// A refused resume, relayed to the client as an error frame.
#[derive(Debug, thiserror::Error)]
enum ResumeRefusal {
    /// As a launch: no gateway is registered, or the registered gateway's
    /// URL or key cannot build.
    #[error("agent sessions need a usable gateway binding; check the gateway base URL and key")]
    GatewayUnusable,
    /// The id is not one a launch mints, or no journal holds an unfinished
    /// run under it.
    #[error("no unfinished conversation has this id")]
    Unknown,
    /// The journal could not be read, or it refused the resume.
    #[error("the conversation's journal could not be resumed: {0}")]
    Journal(String),
    #[error("the conversation did not stop within 5 s; open it again")]
    Closing,
}

#[derive(Debug, thiserror::Error)]
enum DiscardRefusal {
    #[error("no conversation has this id")]
    Unknown,
    #[error("the conversation is open in a chat tab; close that tab to delete it")]
    Open,
    #[error("the conversation did not stop within 5 s; delete it again")]
    Running,
    #[error("the conversation's journal could not be removed")]
    Kept,
}

/// The files of one journal, its database and the side files Turso keeps
/// beside it, and the last time any of them changed.
struct JournalFiles {
    id: ConversationId,
    touched: SystemTime,
    size: u64,
    has_db: bool,
    unreadable: bool,
    paths: Vec<PathBuf>,
}

/// The journals in `directory`, newest first, found by the files whose
/// names are a conversation id and `.db`, with or without a `-` suffix. A
/// directory that is missing or cannot be read holds none.
fn journal_files(directory: &Path) -> Vec<JournalFiles> {
    read_journal_files(directory).unwrap_or_default()
}

fn read_journal_files(directory: &Path) -> io::Result<Vec<JournalFiles>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(group(entries.flatten().map(|entry| {
        let stamp = entry
            .metadata()
            .and_then(|metadata| Ok((metadata.modified()?, metadata.len())));
        (entry.file_name(), entry.path(), stamp)
    })))
}

fn group(
    entries: impl Iterator<Item = (OsString, PathBuf, io::Result<(SystemTime, u64)>)>,
) -> Vec<JournalFiles> {
    let mut found = HashMap::<ConversationId, JournalFiles>::new();
    for (name, path, stamp) in entries {
        let Some((id, is_db)) = name
            .to_str()
            .and_then(|name| name.split_once(".db"))
            .filter(|(_, rest)| rest.is_empty() || rest.starts_with('-'))
            .and_then(|(id, rest)| Some((ConversationId::parse(id)?, rest.is_empty())))
        else {
            continue;
        };
        if stamp
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            continue;
        }
        let files = found.entry(id.clone()).or_insert_with(|| JournalFiles {
            id,
            touched: SystemTime::UNIX_EPOCH,
            size: 0,
            has_db: false,
            unreadable: false,
            paths: Vec::new(),
        });
        match stamp {
            Ok((touched, size)) => {
                if is_db || size > 0 {
                    files.touched = files.touched.max(touched);
                }
                files.size += size;
            }
            Err(_) => files.unreadable = true,
        }
        files.has_db |= is_db;
        if is_db {
            files.paths.insert(0, path);
        } else {
            files.paths.push(path);
        }
    }
    let mut found = found.into_values().collect::<Vec<_>>();
    found.sort_by(|a, b| {
        b.touched
            .cmp(&a.touched)
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    found
}

fn remove_journals(unused: &[JournalFiles]) -> bool {
    let mut databases_removed = true;
    for files in unused {
        for (index, path) in files.paths.iter().enumerate() {
            match std::fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    if files.has_db && index == 0 {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "a journal file could not be removed, so the journal's other files are kept"
                        );
                        databases_removed = false;
                        break;
                    }
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "a journal side file could not be removed"
                    );
                    if !files.has_db {
                        databases_removed = false;
                    }
                }
                _ => {}
            }
        }
    }
    databases_removed
}

async fn watch_first_live_message(
    conversation: Conversation,
    mut events: broadcast::Receiver<SessionEvent>,
    listed_cache: &Mutex<Listed>,
    lists: &watch::Sender<()>,
) {
    let id = conversation.id().clone();
    let main = TaskId::from(ChainId::root()).to_string();
    let is_live_inbox = |entry: &SessionEvent| {
        !entry.replayed
            && entry.event["kind"] == "inbox_message"
            && entry.event["provenance"]["task"] == main
    };
    let has_title = |entry: &SessionEvent| {
        entry.event["text"]
            .as_str()
            .and_then(conversation_title)
            .is_some()
    };
    let mut cursor = 0_u64;
    let mut notified_blank = false;
    loop {
        match events.recv().await {
            Ok(entry) => {
                cursor = cursor.max(entry.index + 1);
                if !is_live_inbox(&entry) {
                    continue;
                }
                if has_title(&entry) {
                    lock(listed_cache).invalidate(&id);
                    lists.send_replace(());
                    break;
                }
                if !notified_blank {
                    notified_blank = true;
                    lock(listed_cache).invalidate(&id);
                    lists.send_replace(());
                }
            }
            Err(RecvError::Lagged(_)) => {
                let entries = conversation.transcript(cursor);
                if let Some(last) = entries.last() {
                    cursor = cursor.max(last.index + 1);
                }
                let mut saw_blank = false;
                let mut saw_titled = false;
                for entry in entries.iter().filter(|entry| is_live_inbox(entry)) {
                    if has_title(entry) {
                        saw_titled = true;
                        break;
                    }
                    saw_blank = true;
                }
                if saw_titled {
                    lock(listed_cache).invalidate(&id);
                    lists.send_replace(());
                    break;
                }
                if saw_blank && !notified_blank {
                    notified_blank = true;
                    lock(listed_cache).invalidate(&id);
                    lists.send_replace(());
                }
            }
            Err(RecvError::Closed) => break,
        }
    }
}

fn conversation_title(text: &str) -> Option<String> {
    let mut title = String::new();
    let mut count = 0_usize;
    for word in text.split_whitespace() {
        if count > 0 {
            if count + 1 >= TITLE_CHARS {
                break;
            }
            title.push(' ');
            count += 1;
        }
        for ch in word.chars() {
            if count >= TITLE_CHARS {
                break;
            }
            title.push(ch);
            count += 1;
        }
        if count >= TITLE_CHARS {
            break;
        }
    }
    (!title.is_empty()).then_some(title)
}

impl From<JournalError> for ResumeRefusal {
    fn from(error: JournalError) -> Self {
        ResumeRefusal::Journal(render_message(&error, LEAK_DETAIL))
    }
}
#[cfg(test)]
mod tests;
