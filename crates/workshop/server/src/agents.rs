//! The agent-sessions subsystem of the server: the `/agents/ws`
//! agent-session socket ([`socket`]) and its frames ([`wire`]), the
//! `/v1/models` catalog relay ([`relay`]), their shared route state
//! ([`state`]), and [`AgentSessions`], the server's launcher of agent
//! conversations. The `/ws` workshop socket sits outside this subsystem;
//! the two share only [`crate::websocket`].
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
//! round's id. The run makes its own instance of each Pack
//! it holds and drops them when it ends. The run's model rounds reach the
//! gateway only through the server's inference broker, which follows the
//! live gateway binding and sends each round to the dropdown's current
//! pick. Each
//! run's filesystem is an in-memory root, with a read-only mount beside it
//! for each of two demos whose switch is on: the language guide, and the
//! machine's C drive (`language_guide`). Both switches are committed as
//! off. The filesystem has no policy of its own, so the default one,
//! `AllowAll`, admits every operation: the file tools and the shell change
//! the files of the in-memory root, which end with the run, and a
//! read-only mount refuses each change. A launched run binds the menu's
//! pick ([`bindings`]), read once the menu's catalog holds a chat-capable
//! model, and a resumed run binds the model it began with.
//! Status-bar reporting stays in the server (`status`): a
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
//! operator's messages once the replay has settled. A journal no file of
//! which changed for 30 days is removed when the list is read.
//!
//! **Registry carve-out.** Conversations survive socket disconnect and
//! sockets attach and detach (`socket`), so the launcher keeps the
//! conversation table the server's socket rule otherwise forbids. The rule
//! governed per-request relay work, where every held resource belonged to
//! one socket; a conversation is longer-lived than any socket on purpose.

mod bindings;
mod broker;
mod gateway;
mod language_guide;
mod relay;
mod socket;
mod socket_frames;
mod state;
mod status;
mod wire;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use harness_gateway_client::{
    GatewayEndpoint, SecretString, TokioTimer, provide_gateway_resources,
};
use run_journal::{Journal, JournalError, Launch, Session};
use runvil::effect::Round;
use runvil::harness::{HostResources, PluginReport, RunId, insert_plugin_dir};
use runvil::ids::{ChainId, TaskId};
use runvil::packs::PackId;
use runvil::plugin::{PackFactory, PackInfo, PackRegistry};
use runvil::{Error, ErrorCode, ErrorFact, Harness, PromptFinder, RunSetup};
use serde_json::Value;
use workshop_agents::{
    Conversation, ConversationId, Conversations, DeltaKind, LaunchError, discover_agents,
    load_agent,
};
use workshop_gateway::GatewayHandles;
use workshop_registry::Registry;
use workshop_support::{Config, ReconnectBackoff};

use bindings::selected_model;
use broker::WorkshopBroker;
use gateway::{UsableGateway, usable_gateway};
use socket::Receivers;
pub(crate) use state::{SessionsState, register};
use wire::ResumableConversation;

/// The directory under the server's state directory the Harness state
/// sits in.
const HARNESS_STATE_DIR: &str = "harness";

/// The directory under [`HARNESS_STATE_DIR`] the conversations' journals
/// sit in, one `<id>.db` each.
const CONVERSATIONS_DIR: &str = "conversations";

/// How long a journal no file of which changed stays before a read of the
/// list removes it.
const JOURNAL_RETENTION: Duration = Duration::from_hours(30 * 24);

/// The most characters of a conversation's first message its title in the
/// list holds, so a long message cannot bloat every list frame.
const TITLE_CHARS: usize = 120;

/// What the list last read from each journal, under the time its files
/// last changed then: `None` for a journal that names no resumable
/// conversation, so an unchanged journal is never read twice.
type Listed = HashMap<ConversationId, (SystemTime, Option<ResumableConversation>)>;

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
    with_plugins(&resources(registry), read_mcp_servers(mcp), plugins).0
}

/// The `mcpServers` object of the `mcp.json`-format file at `setting`,
/// with every other top-level key ignored. No setting or a missing file
/// gives an empty object, and so does a file that cannot be read or is
/// not an `mcpServers` object, with a warning that names the file and the
/// rule and holds no entry value. The object is handed on as it stands:
/// the mcp Pack refuses a malformed entry on its own, and the other
/// servers still connect.
fn read_mcp_servers(setting: Option<&Path>) -> Value {
    let none = || Value::Object(serde_json::Map::new());
    let Some(path) = setting else {
        return none();
    };
    let text = match std::fs::read_to_string(path) {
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
    if let Ok(runtime) = tokio::runtime::Handle::try_current()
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
/// tools, from the std Plugin, the shell, from the bashkit Plugin, and the
/// web tools, from the web Plugin.
const SHIPPED_PACKS: [&str; 3] = ["runvil/std", "runvil/bash", "runvil/web"];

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
    let _ = std::fs::read_dir(directory)?;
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
/// `load_agent` reads for each name, or its refusal as [`agent_error`].
/// It comes inside an `Arc`, as a Host's builder takes its finder.
fn agent_finder(agents_path: PathBuf) -> Arc<dyn PromptFinder> {
    Arc::new(move |name: &str| {
        load_agent(&agents_path, name)
            .map(|(_file, source)| source)
            .map_err(|refusal| agent_error(&refusal))
    })
}

/// The Host finder's failure for an agent `load_agent` refused: the
/// refusal's display text, under `NotFound` for an agent discovery does
/// not list and `Io` for one whose source cannot be read.
fn agent_error(refusal: &LaunchError) -> Error {
    let code = match refusal {
        LaunchError::UnknownAgent { .. } => ErrorCode::NotFound,
        _ => ErrorCode::Io,
    };
    Error::new(code, refusal.to_string(), code.prose())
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
    holds: Mutex<HashMap<ConversationId, usize>>,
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
        status::spawn_reporter(
            &conversation,
            self.inner.registry.push(),
            self.inner.backoff.clone(),
        );
        tokio::spawn(self.clone().drive(conversation.clone(), None));
        Ok((conversation, receivers))
    }

    /// Opens the conversation with this id again from the unfinished run
    /// of its journal and returns it with its channels, as a launch does;
    /// a conversation that runs is returned as it is, so the resume
    /// attaches to it. Each replayed record reaches the conversation as a
    /// live one does, so the socket that attaches sees the transcript from
    /// the top.
    ///
    /// # Errors
    /// Returns [`ResumeRefusal::GatewayUnusable`] as a launch does,
    /// [`ResumeRefusal::Unknown`] when the id is not one a launch mints or
    /// no journal holds an unfinished run under it, and
    /// [`ResumeRefusal::Journal`] when the journal cannot be read or
    /// refuses the resume.
    async fn reopen(&self, id: &str) -> Result<(Conversation, Receivers), ResumeRefusal> {
        if usable_gateway(&self.inner.registry).is_none() {
            return Err(ResumeRefusal::GatewayUnusable);
        }
        let id = ConversationId::parse(id).ok_or(ResumeRefusal::Unknown)?;
        if let Some(conversation) = self.inner.conversations.get(&id) {
            let receivers = Receivers::subscribe(&conversation);
            return Ok((conversation, receivers));
        }
        let path = self.journal_path(&id);
        let probe = path.clone();
        let exists = tokio::task::spawn_blocking(move || probe.try_exists())
            .await
            .map_err(|join| ResumeRefusal::Journal(join.to_string()))?
            .map_err(|error| ResumeRefusal::Journal(error.to_string()))?;
        if !exists {
            return Err(ResumeRefusal::Unknown);
        }
        let journal = Journal::open(&path).await?;
        let (run, launch) = journal.unfinished().await?.ok_or(ResumeRefusal::Unknown)?;
        let session = journal.resume(run).await?;
        let Some(conversation) = self.inner.conversations.reopen(id.clone(), launch.prompt) else {
            let conversation = self
                .inner
                .conversations
                .get(&id)
                .ok_or(ResumeRefusal::Unknown)?;
            let receivers = Receivers::subscribe(&conversation);
            return Ok((conversation, receivers));
        };
        let receivers = Receivers::subscribe(&conversation);
        status::spawn_reporter(
            &conversation,
            self.inner.registry.push(),
            self.inner.backoff.clone(),
        );
        tokio::spawn(self.clone().drive(conversation.clone(), Some(session)));
        Ok((conversation, receivers))
    }

    /// The conversations the agent list names, newest first: each one
    /// whose journal holds an unfinished run and a first message, those
    /// that run in this process included. A journal is read again only
    /// when one of its files changed since the last read. The files of a
    /// journal none of which changed for [`JOURNAL_RETENTION`] are removed
    /// first, unless its conversation runs.
    async fn resumable(&self) -> Vec<ResumableConversation> {
        let directory = self.inner.journals.clone();
        let found = tokio::task::spawn_blocking(move || journal_files(&directory))
            .await
            .unwrap_or_default();
        let (expired, kept) = found.into_iter().partition::<Vec<_>, _>(|files| {
            self.inner.conversations.get(&files.id).is_none()
                && SystemTime::now()
                    .duration_since(files.touched)
                    .is_ok_and(|age| age > JOURNAL_RETENTION)
        });
        if !expired.is_empty() {
            {
                let mut listed = lock(&self.inner.listed);
                for files in &expired {
                    listed.remove(&files.id);
                }
            }
            let _ = tokio::task::spawn_blocking(move || remove_journals(&expired)).await;
        }
        let mut resumable = Vec::new();
        for files in kept {
            let cached = lock(&self.inner.listed)
                .get(&files.id)
                .filter(|(touched, _)| *touched == files.touched)
                .map(|(_, entry)| entry.clone());
            let entry = if let Some(entry) = cached {
                entry
            } else {
                let entry = self.read_resumable(&files.id).await;
                lock(&self.inner.listed).insert(files.id, (files.touched, entry.clone()));
                entry
            };
            resumable.extend(entry);
        }
        resumable
    }

    /// What the journal of `id` names for the list; a journal that cannot
    /// be read is logged and left out.
    async fn read_resumable(&self, id: &ConversationId) -> Option<ResumableConversation> {
        match self.resumable_in(id).await {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    conversation = %id,
                    %error,
                    "a conversation's journal could not be read, so it is not listed"
                );
                None
            }
        }
    }

    /// The list entry of the journal of `id`: its agent and the first
    /// message the operator sent its main chain, or `None` when its run
    /// has ended or holds no such message yet.
    async fn resumable_in(
        &self,
        id: &ConversationId,
    ) -> Result<Option<ResumableConversation>, JournalError> {
        let journal = Journal::open(&self.journal_path(id)).await?;
        let Some((run, launch)) = journal.unfinished().await? else {
            return Ok(None);
        };
        let main = TaskId::from(ChainId::root()).to_string();
        let first = journal.first_event(run, &main, "inbox_message").await?;
        Ok(first
            .as_ref()
            .and_then(|event| event["text"].as_str())
            .map(|text| {
                ResumableConversation::new(
                    id.to_string(),
                    launch.prompt,
                    text.chars().take(TITLE_CHARS).collect(),
                )
            }))
    }

    /// Runs `conversation`'s one run of its agent: the unfinished run of
    /// its journal `resumed` holds, or a new one. A new run's selected
    /// model is read once the menu's catalog holds a chat-capable model,
    /// so a pick made while the catalog was empty is the one the run
    /// binds; a close during that wait ends the run before it begins.
    async fn drive(self, conversation: Conversation, resumed: Option<Session>) {
        conversation
            .run_harness(async {
                self.inner.broker.chat_model_ready().await;
                self.harness_for(&conversation, resumed).await
            })
            .await;
    }

    /// The Harness of `conversation`'s run over the session `resumed`, or
    /// over a new run of its journal, and the future that resolves `true`
    /// once the run may take the operator's messages: at once for a new
    /// run, and once the replay has settled for a resumed one.
    async fn harness_for(
        &self,
        conversation: &Conversation,
        resumed: Option<Session>,
    ) -> Result<(Harness, impl Future<Output = bool> + use<>), String> {
        let session = match resumed {
            Some(session) => session,
            None => self.journal_of(conversation.id()).await?.start(Launch {
                prompt: conversation.agent().to_owned(),
                args: "{}".to_owned(),
                model: selected_model(&self.inner.registry),
            }),
        };
        // The broker is a handle, and the setup owns one. The callback is
        // `'static`, and the caller still needs the conversation to run
        // the run, so the callback takes a handle to it.
        let setup = session
            .setup(Arc::new(self.inner.broker.clone()), Arc::new(TokioTimer))
            .map_err(|error| error.located_message())?;
        let setup = RunSetup {
            recorder: conversation.recorder(Arc::clone(&setup.recorder)),
            ..setup
        }
        .vfs(language_guide::run_vfs())
        .has_user(true)
        .streaming(live_pieces(conversation.clone()));
        let packs = self
            .inner
            .packs
            .registry()
            .map_err(|error| error.located_message())?;
        let prompts = agent_finder(self.inner.agents_path.clone());
        let replayed = session.clone();
        let harness = tokio::task::spawn_blocking(move || session.harness(packs, prompts, setup))
            .await
            .map_err(|join| format!("the agent could not be parsed: {join}"))?
            .map_err(|error| error.located_message())?;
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
            .map_err(|error| error.to_string())
    }

    /// Where the journal of the conversation `id` sits.
    fn journal_path(&self, id: &ConversationId) -> PathBuf {
        self.inner.journals.join(format!("{id}.db"))
    }

    /// The running conversation with this id, when one exists: how a
    /// socket reattaches after a disconnect.
    fn get(&self, id: &str) -> Option<Conversation> {
        self.inner.conversations.get(&ConversationId::new(id))
    }

    /// Ends the conversation with this id: its run is dropped unended, so
    /// it stays open in the journal, and the conversation leaves the table
    /// at once. Returns whether a conversation was ended.
    #[must_use]
    pub fn close(&self, id: &str) -> bool {
        self.inner.conversations.close(&ConversationId::new(id))
    }

    /// A socket's hold on the conversation `id`, for as long as the socket
    /// serves it.
    fn attach(&self, id: &ConversationId) -> Attachment {
        *lock(&self.inner.holds).entry(id.clone()).or_default() += 1;
        Attachment {
            sessions: self.clone(),
            id: id.clone(),
            held: true,
        }
    }

    /// Drops one hold on the conversation `id` and answers how many are
    /// left.
    fn detach(&self, id: &ConversationId) -> usize {
        let mut holds = lock(&self.inner.holds);
        let Some(count) = holds.get_mut(id) else {
            return 0;
        };
        *count = count.saturating_sub(1);
        let left = *count;
        if left == 0 {
            holds.remove(id);
        }
        left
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
fn live_pieces(
    conversation: Conversation,
) -> impl Fn(Round, runvil::harness::Delta) + Send + Sync + 'static {
    move |round, piece| {
        let (kind, content) = match piece {
            runvil::harness::Delta::Text(text) => (DeltaKind::Text, text),
            runvil::harness::Delta::Reasoning(text) => (DeltaKind::Reasoning, text),
            // The enum is non-exhaustive across the crate seam; any other
            // piece has no delta kind and stays unshown.
            _ => return,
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

/// One socket's hold on a conversation. The conversation runs on while
/// any socket holds it: a socket that goes away lets go of its hold, and
/// a socket that closes the conversation releases it, which closes the
/// conversation only when no other socket holds it, so a tab closed in one
/// client never stops the conversation another client still shows.
pub(super) struct Attachment {
    sessions: AgentSessions,
    id: ConversationId,
    held: bool,
}

impl Attachment {
    /// Releases this hold, and closes the conversation when it was the
    /// last one. Returns whether the conversation was closed.
    pub(super) fn release(mut self) -> bool {
        self.held = false;
        self.sessions.detach(&self.id) == 0 && self.sessions.close(self.id.as_str())
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        if self.held {
            self.sessions.detach(&self.id);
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
}

/// The files of one journal, its database and the side files Turso keeps
/// beside it, and the last time any of them changed.
struct JournalFiles {
    id: ConversationId,
    touched: SystemTime,
    paths: Vec<PathBuf>,
}

/// The journals in `directory`, newest first, found by the files whose
/// names are a conversation id and `.db`, with or without a `-` suffix. A
/// directory that is missing or cannot be read holds none.
fn journal_files(directory: &Path) -> Vec<JournalFiles> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut found = HashMap::<ConversationId, JournalFiles>::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.split_once(".db"))
            .filter(|(_, rest)| rest.is_empty() || rest.starts_with('-'))
            .and_then(|(id, _)| ConversationId::parse(id))
        else {
            continue;
        };
        let Ok(touched) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let files = found.entry(id.clone()).or_insert_with(|| JournalFiles {
            id,
            touched,
            paths: Vec::new(),
        });
        files.touched = files.touched.max(touched);
        files.paths.push(entry.path());
    }
    let mut found = found.into_values().collect::<Vec<_>>();
    found.sort_by_key(|files| Reverse(files.touched));
    found
}

/// Removes every file of each journal in `expired`, and logs each file
/// that cannot be removed.
fn remove_journals(expired: &[JournalFiles]) {
    for path in expired.iter().flat_map(|files| &files.paths) {
        if let Err(error) = std::fs::remove_file(path) {
            tracing::warn!(path = %path.display(), %error, "an expired journal file could not be removed");
        }
    }
}

impl From<JournalError> for ResumeRefusal {
    fn from(error: JournalError) -> Self {
        ResumeRefusal::Journal(error.to_string())
    }
}

#[cfg(test)]
mod tests;
