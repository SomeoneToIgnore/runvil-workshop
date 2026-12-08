//! The agent-sessions subsystem of the server: the `/agents/ws`
//! agent-session socket ([`socket`]) and its frames ([`wire`]), the
//! `/v1/models` catalog relay ([`relay`]), and [`AgentSessions`], the
//! server's launcher of agent conversations. The `/ws` workshop socket
//! sits outside this subsystem; the two share only [`crate::websocket`].
//!
//! The server builds one [`Host`] at startup, through its builder: a
//! finder that reads each agent from the agents folder through
//! `load_agent`, and its Plugins in the order they install. The linked
//! mcp Plugin is first, over the servers of the configured `mcp.json`.
//! The library Plugins in the configured Plugin directory follow, the
//! std Plugin with the file-tool Pack, the bashkit Plugin with the shell
//! Pack, and the web Plugin with the web Pack among them. Every Host has
//! the built-ins subagents and user beside their Packs. Every tool call
//! of a library Plugin is lent the server's [`resources`]: the Gateway
//! the registry holds as the call starts, which is where the web Pack
//! sends a search. Each launch opens a conversation in `workshop-agents`
//! and builds that conversation's one run its own [`RunSetup`]: the
//! conversation's recorder tee on a handle of the run log's
//! [`TursoRecorder`] that names the launched agent, the server's
//! inference broker ([`broker`]), the stock tokio timer of the Gateway
//! client, a user, the conversation's operator, so the run holds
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
//! read-only mount refuses each change. The run's setup takes the Host
//! state ([`with_host_state`]): the menu's pick, read once the menu's
//! catalog holds a chat-capable model. Status-bar reporting stays in the
//! server ([`spawn_reporter`]): a per-conversation reporter derives it
//! from the conversation's events, deltas, and failure reports.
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

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use harness_gateway_client::{
    GatewayEndpoint, SecretString, TokioTimer, provide_gateway_resources,
};
use runvil::effect::Round;
use runvil::event::Event;
use runvil::harness::{Delta as HarnessDelta, HostResources, RunId, insert_plugin_dir};
use runvil::ids::{ChainId, TaskId};
use runvil::model::ModelId;
use runvil::plugin::PackRegistry;
use runvil::vfs::{MemoryBackend, RealBackend, VfsRef, VfsRefBuilder, Writability};
use runvil::{Error, ErrorCode, ErrorFact, Host, PromptFinder, RunSetup};
use serde::Deserialize as _;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use workshop_agents::{
    Conversation, ConversationId, Conversations, Delta, DeltaKind, FailureKind, LaunchError,
    SessionEvent, SessionFailure, discover_agents, load_agent,
};
use workshop_gateway::GatewayHandles;
use workshop_menu::MenuHandles;
use workshop_protocol::Activity;
use workshop_registry::{Push, Registration, Registry, RouteRegistrarAdapter};
use workshop_run_log::TursoRecorder;
use workshop_support::{Config, MountConfig, RELAY_DEADLINE, ReconnectBackoff, with_deadline};

use self::broker::WorkshopBroker;
use self::socket::Receivers;
use crate::websocket::SocketState;

/// The directory under the server's state directory the run log sits in:
/// the `runs.db` every conversation's run is recorded in.
const HARNESS_STATE_DIR: &str = "harness";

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

/// `setup` with its selected model read from `registry`: `selected_model`
/// from the menu's retained workbench state. An unregistered menu reads
/// as no selection.
fn with_host_state(registry: &Registry, setup: RunSetup) -> RunSetup {
    let selected_model = registry
        .state::<MenuHandles>()
        .and_then(|handles| handles.menu().latest())
        .and_then(|snapshot| snapshot.selected_model)
        .and_then(|name| ModelId::gateway(name).ok());
    RunSetup {
        selected_model,
        ..setup
    }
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

/// Spawns the status reporter for `conversation`, reporting through `push`
/// and resetting `backoff` on completed replies.
fn spawn_reporter(conversation: &Conversation, push: Push, backoff: ReconnectBackoff) {
    let events = conversation.subscribe_events();
    let deltas = conversation.subscribe_deltas();
    let errors = conversation.subscribe_errors();
    tokio::spawn(report(events, deltas, errors, push, backoff));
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
) {
    let (mut deltas_open, mut events_open, mut errors_open) = (true, true, true);
    loop {
        tokio::select! {
            biased;
            received = deltas.recv(), if deltas_open => match received {
                Ok(delta) => on_delta(&delta, &push),
                // Pulses are ephemeral: a lost chunk's LED state is
                // repaired by the next one or by the next wait's idle.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => deltas_open = false,
            },
            received = events.recv(), if events_open => match received {
                Ok(event) => on_event(&event, &push, &backoff),
                // A lagged receiver missed at most a status transition the
                // next event restates; the transcript still holds every event.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => events_open = false,
            },
            received = errors.recv(), if errors_open => match received {
                Ok(failure) => on_error(&failure, &push),
                // Reports are ephemeral like the deltas; a lagged receiver
                // missed a failure the error frame already reported.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => errors_open = false,
            },
            else => return,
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
fn on_event(event: &SessionEvent, push: &Push, backoff: &ReconnectBackoff) {
    let Ok(event) = Event::deserialize(&event.event) else {
        // An event payload this build cannot read: the status bar has
        // nothing to say about it.
        return;
    };
    match event {
        Event::AssistantReply { .. } => backoff.record_useful_work(),
        Event::InboxWaiting { provenance, .. } | Event::RunSucceeded { provenance, .. }
            if provenance.task == TaskId::from(ChainId::root()) =>
        {
            push.push_idle();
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
        FailureKind::RunFailed | FailureKind::Canceled => RUN_FAILED_LABEL,
    };
    push.push_failure(label, &failure.message, Activity::General);
}

/// The server's Host, which finds its agents through `prompts`.
/// `registry` holds the Gateway that each tool call of a library Plugin
/// is lent ([`resources`]). `mcp` is the `[agents] mcp` setting: the mcp
/// Pack is installed over the servers of the file it names. `plugins` is
/// the `[agents] plugins` setting: the directory whose library Plugins
/// are loaded.
fn server_host(
    prompts: Arc<dyn PromptFinder>,
    registry: &Registry,
    mcp: Option<&Path>,
    plugins: Option<&Path>,
) -> Arc<Host> {
    with_plugins(prompts, resources(registry), read_mcp_servers(mcp), plugins)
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

/// The server's Host over its Plugins, which finds its agents through
/// `prompts`.
///
/// The linked mcp Plugin installs first, over the `servers` object, with
/// the handle of the runtime this is called on. It is installed only on a
/// runtime: called outside one, as a synchronous test calls it, the Host
/// is built without the mcp Pack and refuses a prompt that requires
/// `mcp`. Then every library Plugin in the directory `plugins` loads,
/// when the server is given one, and every tool call of its Packs is lent
/// `resources`. A directory that does not exist is a state, not a
/// failure: a build that has not placed its Plugins has none, so the Host
/// is built without that directory. The std Plugin, whose Pack holds the
/// file tools, the
/// bashkit Plugin, whose Pack holds the shell, and the web Plugin, whose
/// Pack holds the web tools, are three of those libraries, so a Host
/// whose Plugin directory lacks one has no `std`, no `bash`, or no `web`
/// Pack and refuses a prompt that requires it. A `tracing` warning says
/// so at startup. Every Host also has the built-ins `subagents` and
/// `user`, and each run makes its own instances of the Packs it holds.
///
/// The Host keeps one report for each Plugin step: the mcp Plugin's,
/// when it is installed, and then the Plugin directory's, which lists
/// each library Plugin that loaded and each failure. The Harness logs
/// each of them through `tracing` as it builds the Host.
fn with_plugins(
    prompts: Arc<dyn PromptFinder>,
    resources: HostResources,
    servers: Value,
    plugins: Option<&Path>,
) -> Arc<Host> {
    let mut builder = Host::builder(prompts).with_resources(resources);
    if let Ok(runtime) = Handle::try_current() {
        builder =
            builder.with_rust_plugin(move |packs| plugin_mcp::install(packs, servers, runtime));
    }
    // A directory that is known to be missing is a state: a build that has
    // not placed its Plugins has none.
    if let Some(directory) = plugins.filter(|directory| directory.try_exists().unwrap_or(true)) {
        builder = builder.with_plugin_dir(directory);
    }
    let host = builder.build();
    for pack in SHIPPED_PACKS {
        if !holds(&host, pack) {
            tracing::warn!(
                directory = ?plugins,
                pack,
                "no library Plugin inserted a Pack that Workshop ships; an agent that requires it is refused"
            );
        }
    }
    host
}

/// The Packs that only a library Plugin Workshop ships inserts: the file
/// tools, from the std Plugin, the shell, from the bashkit Plugin, the web
/// tools, from the web Plugin, and the `urls` native prelude, from the urls
/// Plugin.
const SHIPPED_PACKS: [&str; 4] = ["runvil/std", "runvil/bash", "runvil/web", "runvil/urls"];

/// Whether `host` has the Pack named `pack`, a vendor and a Pack id.
fn holds(host: &Host, pack: &str) -> bool {
    host.packs().any(|info| info.fqn == pack)
}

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
/// run log, and the Host every run shares are captured when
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
    /// The run log every run is recorded in, through a handle naming its
    /// agent behind each run's tee.
    recorder: Arc<TursoRecorder>,
    /// The inference broker every run's setup holds.
    broker: WorkshopBroker,
    /// What every run shares: the installed Packs each run makes its
    /// instances of, the built-ins among them, and the finder that reads
    /// each agent from the agents folder. It also keeps each library
    /// Plugin it loaded, so one that inserted no Pack still stays loaded
    /// for as long as the launcher lives.
    host: Arc<Host>,
    /// The running conversations.
    conversations: Conversations,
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
    /// spawned and nothing else touches the filesystem here: the run log
    /// opens under the state directory when the first run starts.
    #[must_use]
    pub fn new(config: &Config, registry: Registry, backoff: ReconnectBackoff) -> Self {
        let agents_path = config.agents.path.clone();
        let host = server_host(
            agent_finder(agents_path.clone()),
            &registry,
            config.agents.mcp.as_deref(),
            config.agents.plugins.as_deref(),
        );
        Self {
            inner: Arc::new(Inner {
                agents_path,
                mounts: config.agents.mounts.clone(),
                recorder: Arc::new(TursoRecorder::new(
                    config.server.state_dir.join(HARNESS_STATE_DIR),
                )),
                broker: WorkshopBroker::new(registry.clone()),
                host,
                conversations: Conversations::new(),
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
    /// or [`close`](Self::close) ends it; a stop drops only the round in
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
    async fn launch(&self, name: &str) -> Result<(Conversation, Receivers), LaunchRefusal> {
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
        spawn_reporter(
            &conversation,
            self.inner.registry.push(),
            self.inner.backoff.clone(),
        );
        let sessions = self.clone();
        let run_conversation = conversation.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = run_conversation.closing() => {}
                () = sessions.inner.broker.chat_model_ready() => {}
            }
            let recorder = run_conversation
                .recorder(sessions.inner.recorder.for_agent(run_conversation.agent()));
            let mounts = sessions.inner.mounts.clone();
            let vfs = tokio::task::spawn_blocking(move || run_vfs(&mounts))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        %error,
                        "mounting the run filesystem failed; starting with an empty root"
                    );
                    VfsRef::default()
                });
            let setup = RunSetup::new(recorder, sessions.inner.broker.clone(), TokioTimer)
                .vfs(vfs)
                .has_user(true)
                .streaming(live_pieces(run_conversation.clone()));
            let setup = with_host_state(&sessions.inner.registry, setup);
            run_conversation
                .run(
                    Arc::clone(&sessions.inner.host),
                    run_conversation.agent(),
                    setup,
                )
                .await;
        });
        Ok((conversation, receivers))
    }

    /// The running conversation with this id, when one exists: how a
    /// socket reattaches after a disconnect.
    fn get(&self, id: &str) -> Option<Conversation> {
        self.inner.conversations.get(&ConversationId::new(id))
    }

    /// Ends the conversation with this id: its run is canceled, and the
    /// conversation leaves the table at once. Returns whether a
    /// conversation was ended.
    #[must_use]
    pub fn close(&self, id: &str) -> bool {
        self.inner.conversations.close(&ConversationId::new(id))
    }

    /// The one run of the running conversation with this id, as the run
    /// log issued it; `None` when no such conversation is running or its
    /// run has not begun.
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

#[cfg(test)]
mod tests;
