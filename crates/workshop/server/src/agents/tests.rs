//! Harness setup tests for agent conversations: Packs, Plugin directories,
//! `mcp.json` reading, prompt finder, VFS tools, and delta streaming.

use std::collections::HashMap;
use std::env::consts::{DLL_EXTENSION, DLL_PREFIX, DLL_SUFFIX};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use harness_gateway_client::TokioTimer;
use run_journal::{Journal, Launch};
use runvil::effect::Round;
use runvil::event::{Event, ReplyOrigin};
use runvil::harness::{
    Delta, MemoryRecorder, OfflineBroker, PluginReport, PluginSource, Record, RecordKind, RunMeta,
};
use runvil::ids::{ChainId, Provenance, RoundId, TaskId};
use runvil::vfs::{Origin, VfsError, VfsRef};
use runvil::{
    Error, ErrorCode, ErrorFact, Harness, Host, PromptFinder, RunSeed, RunSetup, Timestamp,
};
use serde_json::json;
use workshop_agents::{ConversationId, Conversations, DeltaKind, SessionState, load_agent};
use workshop_gateway::ResolvedGateway;
use workshop_registry::Registry;
use workshop_support::MountConfig;

use super::{
    AgentSessions, DiscardRefusal, Entry, JournalFiles, Listed, PluginListing, PluginPacks,
    ResumableConversation, SHIPPED_PACKS, STOP_WAIT, TITLE_CHARS, UNHELD_GRACE, agent_finder,
    conversation_title, group, journal_files, list_plugin_dir, live_pieces, lock, mounted,
    read_mcp_servers, remove_journals, resources, watch_first_live_message, with_plugins,
};
use crate::app::state_with_gateway;
use crate::app::test_helpers::config_for;

#[path = "bindings-tests.rs"]
mod bindings;
#[path = "tests-gateway.rs"]
mod gateway;
#[path = "language_guide/tests.rs"]
mod language_guide;
#[path = "status-tests.rs"]
mod status;

static PLUGIN_DIRS: AtomicUsize = AtomicUsize::new(0);
pub(super) const STD_LIBRARY: &str = "plugin_std";
pub(super) const BASHKIT_LIBRARY: &str = "plugin_bashkit";
const WEB_LIBRARY: &str = "plugin_web";
const URLS_LIBRARY: &str = "plugin_urls";

fn requiring(pack: &str) -> String {
    format!(
        "---\nname: browses\ndescription: needs {pack}\nrunvil: 0\n\
        uses:\n  - {pack}\n---\n\n\
        ## Only\n\n```lua\nreturn 'browsed'\n```\n"
    )
}

pub(super) fn serving(source: impl Into<String>) -> Arc<dyn PromptFinder> {
    let source = source.into();
    Arc::new(move |_: &str| -> Result<String, Error> { Ok(source.clone()) })
}

fn directory_report(reports: &[PluginReport]) -> &PluginReport {
    reports.last().expect("the server names a Plugin directory")
}

fn loaded(reports: &[PluginReport]) -> Vec<&str> {
    directory_report(reports)
        .plugins()
        .iter()
        .map(|plugin| plugin.name())
        .collect()
}

#[track_caller]
pub(super) fn assert_no_failures(reports: &[PluginReport]) {
    let failures = directory_report(reports).failures();
    assert!(failures.is_empty(), "{failures:?}");
}

pub(super) fn served(
    prompts: Arc<dyn PromptFinder>,
    registry: &Registry,
    mcp: Option<&Path>,
    plugins: Option<&Path>,
) -> (Arc<Host>, Vec<PluginReport>) {
    let (packs, reports) = with_plugins(&resources(registry), read_mcp_servers(mcp), plugins);
    (host_of(packs, prompts), reports)
}

pub(super) fn server_host(
    prompts: Arc<dyn PromptFinder>,
    registry: &Registry,
    mcp: Option<&Path>,
    plugins: Option<&Path>,
) -> Arc<Host> {
    served(prompts, registry, mcp, plugins).0
}

fn host_of(packs: PluginPacks, prompts: Arc<dyn PromptFinder>) -> Arc<Host> {
    Host::builder(prompts)
        .with_rust_plugin(move |registry| {
            *registry = packs.registry()?;
            Ok(())
        })
        .build()
}

fn holds(host: &Host, pack: &str) -> bool {
    host.packs().any(|info| info.fqn == pack)
}
async fn run_prompt(host: Arc<Host>) -> Result<Result<String, Error>, String> {
    run_prompt_over(host, VfsRef::default()).await
}

pub(super) async fn run_prompt_over(
    host: Arc<Host>,
    vfs: VfsRef,
) -> Result<Result<String, Error>, String> {
    run_agent_on(host, "browses", vfs).await
}

async fn run_agent_on(
    host: Arc<Host>,
    name: &str,
    vfs: VfsRef,
) -> Result<Result<String, Error>, String> {
    let recorder = Arc::new(MemoryRecorder::new());
    let conversation = Conversations::new().open(name);
    let mut errors = conversation.subscribe_errors();
    let setup = RunSetup::new(
        conversation.recorder(recorder.clone(), || false),
        OfflineBroker,
        TokioTimer,
    )
    .vfs(vfs)
    .has_user(true);
    let made = async {
        let prompt = host.parse(name).map_err(|error| error.located_message())?;
        Ok((Harness::new(host, prompt, setup), async { true }))
    };
    tokio::time::timeout(Duration::from_secs(10), conversation.run_harness(made))
        .await
        .expect("the run ends in time");
    assert_eq!(conversation.state(), SessionState::Closed);
    match conversation.run_id() {
        Some(run) => Ok(recorder.result(run).expect("the recorder ended the run")),
        None => Err(errors
            .try_recv()
            .expect("a prompt refused before its run is reported")
            .message),
    }
}

fn mcp_file(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("mcp.json");
    std::fs::write(&path, text).expect("write fixture");
    (dir, path)
}

fn library_file(library: &str) -> String {
    format!("{DLL_PREFIX}{library}{DLL_SUFFIX}")
}

fn plugin_dir_with(test: &str, libraries: &[&str]) -> tempfile::TempDir {
    let prefix = format!(
        "{test}-{}-{}-",
        std::process::id(),
        PLUGIN_DIRS.fetch_add(1, Ordering::Relaxed)
    );
    let dir = tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir()
        .expect("a temporary directory is made");
    let exe = std::env::current_exe().expect("the test executable has a path");
    let built = exe.parent().expect("the test executable has a directory");
    for library in libraries {
        let file = library_file(library);
        std::fs::copy(built.join(&file), dir.path().join(&file))
            .expect("the Plugin's library is copied");
    }
    dir
}

pub(super) fn plugin_dir_of(test: &str, library: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = plugin_dir_with(test, &[library]);
    let copy = dir.path().join(library_file(library));
    (dir, copy)
}

pub(super) fn plugin_dir(test: &str) -> (tempfile::TempDir, PathBuf) {
    plugin_dir_of(test, STD_LIBRARY)
}

#[tokio::test]
async fn every_run_holds_the_packs_the_three_plugins_add_and_the_builtins() {
    let lists = "---\nname: lists\ndescription: reads its Packs\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\n\
        local names = {}\n\
        for _, id in ipairs({ 'web', 'subagents', 'mcp', 'std', 'user' }) do\n\
          names[#names + 1] = tools.packs.get(id).name\n\
        end\n\
        return table.concat(names, ',') .. '|' .. tostring(tools.packs.get('user-input'))\n```\n";
    let dir = plugin_dir_with("every-run-holds", &[STD_LIBRARY, WEB_LIBRARY]);
    let host = server_host(serving(lists), &Registry::new(), None, Some(dir.path()));
    assert_eq!(
        run_prompt(host).await,
        Ok(Ok("web,subagents,mcp,std,user|nil".to_owned()))
    );
}

#[tokio::test]
async fn prompts_declaring_available_packs_prepare_and_run() {
    const CASES: &[(&str, &str, Option<&str>, Option<&str>)] = &[
        ("library-web", "web", Some(WEB_LIBRARY), Some("web")),
        ("library-urls", "urls", Some(URLS_LIBRARY), Some("urls")),
        ("library-std", "std", Some(STD_LIBRARY), Some("std")),
        (
            "library-bash",
            "bash",
            Some(BASHKIT_LIBRARY),
            Some("bashkit"),
        ),
        ("builtin-subagents", "subagents", None, None),
        ("runtime-mcp", "mcp", None, None),
    ];

    for &(label, pack, library, expected_plugin) in CASES {
        let dir = library.map(|lib| plugin_dir_of(label, lib));
        let plugin_path = dir.as_ref().map(|(d, _)| d.path());
        let (host, reports) = served(
            serving(requiring(pack)),
            &Registry::new(),
            None,
            plugin_path,
        );
        if let Some(plugin) = expected_plugin {
            assert_no_failures(&reports);
            assert_eq!(loaded(&reports), [plugin], "{label}");
        }
        assert_eq!(
            run_prompt(host).await,
            Ok(Ok("browsed".to_owned())),
            "{label}: prompt declaring {pack} prepares and runs"
        );
    }
}

#[test]
fn the_finder_refuses_an_unknown_agent_as_not_found_and_an_unreadable_one_as_io() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join("broken.md"), [0xff, 0xfe]).expect("write fixture");
    let finder = agent_finder(dir.path().to_path_buf());

    for (name, code) in [("missing", ErrorCode::NotFound), ("broken", ErrorCode::Io)] {
        let error = finder.find(name).expect_err("the finder refuses the agent");
        let refusal = load_agent(dir.path(), name).expect_err("the launch check refuses it too");
        assert_eq!(error.code, code, "{name}");
        assert_eq!(error.message, refusal.to_string(), "{name}");
        assert_eq!(error.prose, code.prose(), "{name}");
    }
}

#[tokio::test]
async fn an_agent_executes_an_agent_of_the_folder_that_its_prompts_list_names() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let outer = "---\nname: outer\ndescription: runs inner\nrunvil: 0\n\
        prompts:\n  - inner\n---\n\n## Only\n\n```lua\n\
        return 'outer got ' .. execute('inner', {})\n```\n";
    let inner = "---\nname: inner\ndescription: answers\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nreturn 'inner ran'\n```\n";
    std::fs::write(dir.path().join("outer.md"), outer).expect("write fixture");
    std::fs::write(dir.path().join("inner.md"), inner).expect("write fixture");
    let host = server_host(
        agent_finder(dir.path().to_path_buf()),
        &Registry::new(),
        None,
        None,
    );

    assert_eq!(
        run_agent_on(host, "outer", VfsRef::default()).await,
        Ok(Ok("outer got inner ran".to_owned()))
    );
}

#[tokio::test]
async fn the_servers_of_the_configured_mcp_file_reach_the_mcp_pack() {
    let (_dir, path) = mcp_file(
        r#"{ "mcpServers": {
            "docs": { "url": "http://127.0.0.1:1/mcp" },
            "search": { "url": "http://127.0.0.1:1/mcp" }
        } }"#,
    );
    let lists = "---\nname: lists\ndescription: lists its MCP servers\nrunvil: 0\n\
        uses:\n  - mcp\n---\n\n\
        ## Only\n\n```lua\n\
        local listing = json.decode(tools.call('mcp/get_dynamic_tools', {}))\n\
        local names = {}\n\
        for _, server in ipairs(listing.namespaces) do\n\
          names[#names + 1] = server.namespace\n\
        end\n\
        return table.concat(names, ',')\n```\n";
    let host = server_host(serving(lists), &Registry::new(), Some(&path), None);
    assert_eq!(run_prompt(host).await, Ok(Ok("docs,search".to_owned())));
}

#[test]
fn a_host_built_outside_a_runtime_installs_no_mcp_pack() {
    let host = server_host(serving(requiring("mcp")), &Registry::new(), None, None);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the run is built");

    let Err(message) = runtime.block_on(run_prompt(host)) else {
        panic!("the Host refuses the prompt as it parses");
    };
    assert!(
        message.contains("- mcp is unavailable: runvil/mcp is not installed"),
        "{message}"
    );
}

#[tokio::test]
async fn the_servers_value_is_the_mcp_packs_server_list() {
    const INVALID_SERVERS: &[(&str, &str)] = &[
        ("array", "[]"),
        ("string", r#""not-an-object""#),
        ("number", "42"),
        ("bool-true", "true"),
        ("bool-false", "false"),
    ];
    for &(label, raw) in INVALID_SERVERS {
        let servers: serde_json::Value =
            serde_json::from_str(raw).unwrap_or_else(|e| panic!("{label}: valid JSON: {e}"));
        let (packs, _) = with_plugins(&resources(&Registry::new()), servers, None);
        let host = host_of(packs, serving(requiring("mcp")));
        let Err(message) = run_prompt(host).await else {
            panic!("{label}: the Host refuses the prompt as it parses");
        };
        assert!(
            message.contains("- mcp is unavailable: the MCP configuration must be a JSON object"),
            "{label}: {message}"
        );
    }
}

#[test]
fn a_plugin_directory_loads_the_std_plugin_from_its_library() {
    let (dir, library) = plugin_dir("loads-std");
    let (_host, reports) = served(serving(""), &Registry::new(), None, Some(dir.path()));
    let report = directory_report(&reports);
    assert!(report.failures().is_empty(), "{:?}", report.failures());
    let [plugin] = report.plugins() else {
        panic!("one library loads one Plugin: {:?}", report.plugins());
    };
    assert_eq!(plugin.name(), "std");
    assert_eq!(plugin.version(), "0.1.0");
    assert_eq!(
        plugin.source(),
        &PluginSource::Library(std::path::absolute(&library).expect("absolute path"))
    );
}

#[test]
fn a_file_that_is_no_library_is_reported_and_the_std_plugin_still_loads() {
    let (dir, _library) = plugin_dir("reports-a-bad-file");
    let bad = dir.path().join(format!("a-text-file.{DLL_EXTENSION}"));
    std::fs::write(&bad, "not a library").expect("write fixture");
    let (_host, reports) = served(serving(""), &Registry::new(), None, Some(dir.path()));
    let report = directory_report(&reports);

    assert_eq!(report.plugins().len(), 1, "{:?}", report.plugins());
    let [failure] = report.failures() else {
        panic!("the text file is the one failure: {:?}", report.failures());
    };
    assert_eq!(failure.code, ErrorCode::PluginLoadFailed);
    assert_eq!(failure.facts.get(&ErrorFact::Reason), Some(&json!("open")));
    let expected = std::path::absolute(&bad).expect("absolute path");
    assert_eq!(
        failure.facts.get(&ErrorFact::Path),
        Some(&json!(expected.display().to_string()))
    );
}

#[test]
fn a_listing_names_each_plugin_that_loads_and_each_library_that_does_not() {
    let (dir, _library) = plugin_dir("lists-std");
    assert_eq!(
        list_plugin_dir(dir.path()).expect("directory is read"),
        PluginListing {
            loaded: vec!["std 0.1.0".to_owned()],
            failed: Vec::new()
        }
    );

    let bad = dir.path().join(format!("a-text-file.{DLL_EXTENSION}"));
    std::fs::write(&bad, "not a library").expect("write fixture");
    let listing = list_plugin_dir(dir.path()).expect("directory is read");
    assert_eq!(listing.loaded, ["std 0.1.0"]);
    let [failed] = listing.failed.as_slice() else {
        panic!("the text file is the one failure: {:?}", listing.failed);
    };
    let path = std::path::absolute(&bad).expect("absolute path");
    assert!(
        failed.starts_with(&format!("{}: ", path.display())),
        "{failed}"
    );

    let missing = list_plugin_dir(&dir.path().join("absent")).expect_err("no such directory");
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn a_plugin_directory_that_does_not_exist_loads_nothing() {
    let (dir, _library) = plugin_dir("missing-directory");
    let (_host, reports) = served(
        serving(""),
        &Registry::new(),
        None,
        Some(&dir.path().join("absent")),
    );
    assert!(reports.is_empty(), "{reports:?}");
}

#[test]
fn a_plugin_directory_that_cannot_be_read_is_a_failure_and_the_host_is_built() {
    let dir = plugin_dir_with("cannot-be-read", &[]);
    let file = dir.path().join("plugins");
    std::fs::write(&file, "not a directory").expect("write fixture");
    let (host, reports) = served(serving(""), &Registry::new(), None, Some(&file));

    let [report] = reports.as_slice() else {
        panic!("the directory is the one step: {reports:?}");
    };
    assert!(report.plugins().is_empty(), "{:?}", report.plugins());
    let [failure] = report.failures() else {
        panic!("the directory is the one failure: {:?}", report.failures());
    };
    assert_eq!(failure.code, ErrorCode::PluginLoadFailed);
    assert_eq!(
        failure.facts.get(&ErrorFact::Reason),
        Some(&json!("directory"))
    );
    assert_eq!(
        failure.facts.get(&ErrorFact::Path),
        Some(&json!(file.display().to_string()))
    );
    assert!(holds(&host, "runvil/user") && !holds(&host, "runvil/std"));
}

#[test]
fn only_a_plugin_directory_with_a_shipped_library_gives_the_host_its_pack() {
    let bare = server_host(serving(""), &Registry::new(), None, None);
    for (library, pack) in [
        (STD_LIBRARY, "runvil/std"),
        (BASHKIT_LIBRARY, "runvil/bash"),
        (WEB_LIBRARY, "runvil/web"),
        (URLS_LIBRARY, "runvil/urls"),
    ] {
        assert!(SHIPPED_PACKS.contains(&pack), "{pack}");
        let (dir, _library) = plugin_dir_of("holds-a-shipped-pack", library);
        let host = server_host(serving(""), &Registry::new(), None, Some(dir.path()));
        assert!(holds(&host, pack), "{library} inserts {pack}");
        assert!(!holds(&bare, pack), "{pack} is not among the built-ins");
    }
}

const READS_AND_CHANGES: &str = "---\nname: changes\ndescription: reads and changes files\n\
    runvil: 0\nuses:\n  - std\n---\n\n## Only\n\n```lua\n\
    local read = tools.call('std/read', { path = '/notes.md' })\n\
    local write = tools.call('std/write', { path = '/out/new.md', contents = 'x' })\n\
    local replace = tools.call('std/replace', {\n\
      path = '/notes.md', old_string = 'world', new_string = 'there',\n\
    })\n\
    local delete = tools.call('std/rm', { path = '/old.md' })\n\
    return read .. '|' .. write .. '|' .. replace .. '|' .. delete\n```\n";

#[tokio::test]
async fn a_prompt_reads_and_changes_files_of_its_run_through_the_std_library_plugin() {
    let (dir, _library) = plugin_dir("reads-and-changes");
    let (host, reports) = served(
        serving(READS_AND_CHANGES),
        &Registry::new(),
        None,
        Some(dir.path()),
    );
    assert_no_failures(&reports);

    let vfs = VfsRef::default();
    let seed = vfs.acquire(Origin::new("seed")).expect("acquire");
    seed.write("/notes.md", b"hello\nworld\n").expect("seed");
    seed.write("/old.md", b"old\n").expect("seed");

    let Ok(Ok(text)) = run_prompt_over(host, vfs.clone()).await else {
        panic!("the run ends with its text");
    };
    let mut answers = text.rsplitn(4, '|');
    let mut next = || answers.next().expect("four answers");
    let (delete, replace, write, read) = (next(), next(), next(), next());
    assert_eq!(read, "hello\nworld\n");
    assert!(!read.contains("<untrusted_input_"), "{read}");
    assert_eq!(
        (write, replace, delete),
        ("Wrote 1 byte.", "Made 1 replacement.", "Deleted the file.")
    );

    let check = vfs.acquire(Origin::new("check")).expect("acquire");
    assert_eq!(check.read_string("/out/new.md").expect("read"), "x");
    assert_eq!(
        check.read_string("/notes.md").expect("read"),
        "hello\nthere\n"
    );
    assert!(!check.exists("/old.md").expect("exists"));
}

#[tokio::test]
async fn without_a_plugin_directory_a_prompt_requiring_a_shipped_pack_is_refused() {
    for pack in ["std", "bash", "web", "urls"] {
        let (host, reports) = served(serving(requiring(pack)), &Registry::new(), None, None);
        assert!(reports.is_empty(), "{pack}: {reports:?}");

        let Err(message) = run_prompt(host).await else {
            panic!("{pack}: the Host refuses the prompt as it parses");
        };
        assert!(
            message.contains(&format!(
                "- {pack} is unavailable: runvil/{pack} is not installed"
            )),
            "{pack}: {message}"
        );
    }
}

const RUNS_A_COMMAND: &str = "---\nname: shells\ndescription: runs a command\nrunvil: 0\n\
    uses:\n  - bash\n---\n\n## Only\n\n```lua\n\
    return tools.call('bash/shell', {\n\
      command = 'cat /notes.md; mkdir /out; echo x > /out/new.md; sed -i s/world/there/ /notes.md',\n\
    })\n```\n";

#[tokio::test]
async fn a_prompt_runs_a_command_over_its_runs_files_through_the_bashkit_library_plugin() {
    let (dir, _library) = plugin_dir_of("runs-a-command", BASHKIT_LIBRARY);
    let (host, reports) = served(
        serving(RUNS_A_COMMAND),
        &Registry::new(),
        None,
        Some(dir.path()),
    );
    assert_no_failures(&reports);
    assert_eq!(loaded(&reports), ["bashkit"]);

    let vfs = VfsRef::default();
    vfs.acquire(Origin::new("seed"))
        .expect("acquire")
        .write("/notes.md", b"hello\nworld\n")
        .expect("seed");

    let Ok(Ok(text)) = run_prompt_over(host, vfs.clone()).await else {
        panic!("the run ends with its text");
    };
    assert!(!text.contains("<untrusted_input_"), "{text}");
    assert!(
        text.contains("Exit code: 0\n\nCommand output:\n\n```\nhello\nworld\n```"),
        "{text}"
    );
    let check = vfs.acquire(Origin::new("check")).expect("acquire");
    assert_eq!(check.read_string("/out/new.md").expect("read"), "x\n");
    assert_eq!(
        check.read_string("/notes.md").expect("read"),
        "hello\nthere\n"
    );
}

#[test]
fn read_mcp_servers_handles_paths_and_json_shapes() {
    const CONTENT_CASES: &[(&str, &str, &str)] = &[
        ("empty-file", "", "{}"),
        ("malformed-json", r#"{ "mcpServers": "#, "{}"),
        ("array-root", "[]", "{}"),
        ("null-root", "null", "{}"),
        ("array-mcp-servers", r#"{ "mcpServers": [] }"#, "{}"),
        ("null-mcp-servers", r#"{ "mcpServers": null }"#, "{}"),
        ("string-mcp-servers", r#"{ "mcpServers": "bad" }"#, "{}"),
        ("missing-mcp-servers-key", r#"{ "inputs": [] }"#, "{}"),
        ("empty-mcp-servers-object", r#"{ "mcpServers": {} }"#, "{}"),
        (
            "mixed-invalid-entry-preserved",
            r#"{ "mcpServers": { "a": 1, "b": { "url": "x" } } }"#,
            r#"{ "a": 1, "b": { "url": "x" } }"#,
        ),
        (
            "valid-multi-server-ignores-other-keys",
            r#"{ "inputs": [{ "id": "token" }], "mcpServers": { "wg21": { "url": "https://example.test/mcp" }, "GitHub": { "command": "x", "args": ["a"] }, "docs": { "url": "https://example.test/docs" } } }"#,
            r#"{ "wg21": { "url": "https://example.test/mcp" }, "GitHub": { "command": "x", "args": ["a"] }, "docs": { "url": "https://example.test/docs" } }"#,
        ),
    ];

    for &(label, text, expected_json) in CONTENT_CASES {
        let (_dir, path) = mcp_file(text);
        let expected: serde_json::Value = serde_json::from_str(expected_json)
            .unwrap_or_else(|e| panic!("{label}: valid expected JSON: {e}"));
        assert_eq!(read_mcp_servers(Some(&path)), expected, "{label}");
    }

    assert_eq!(read_mcp_servers(None), json!({}), "none-path");
    let dir = tempfile::TempDir::new().expect("tempdir");
    assert_eq!(
        read_mcp_servers(Some(&dir.path().join("absent.json"))),
        json!({}),
        "missing-file"
    );
    let sub = dir.path().join("mcp-dir");
    std::fs::create_dir(&sub).expect("directory in file's place");
    assert_eq!(read_mcp_servers(Some(&sub)), json!({}), "directory-path");
    let bad_utf8 = dir.path().join("bad-utf8.json");
    std::fs::write(&bad_utf8, [0xff, 0xfe]).expect("write invalid utf8");
    assert_eq!(
        read_mcp_servers(Some(&bad_utf8)),
        json!({}),
        "non-utf8-file"
    );
}

#[test]
fn the_streaming_callback_publishes_each_piece_into_its_conversation_under_the_round_id() {
    let conversation = Conversations::new().open("chat");
    let mut deltas = conversation.subscribe_deltas();
    let sink = live_pieces(conversation);
    let round = Round::new(RoundId::new(3), ReplyOrigin::Chat);

    sink(round, Delta::Text("one ".to_owned()));
    sink(round, Delta::Reasoning("hmm".to_owned()));

    let text = deltas.try_recv().expect("text piece published");
    assert_eq!(
        (text.kind, text.content.as_str(), text.reply),
        (DeltaKind::Text, "one ", 3)
    );
    let reasoning = deltas.try_recv().expect("reasoning piece published");
    assert_eq!(
        (reasoning.kind, reasoning.content.as_str(), reasoning.reply),
        (DeltaKind::Reasoning, "hmm", 3)
    );
    assert!(deltas.try_recv().is_err());
}

#[tokio::test]
async fn the_urls_plugin_native_prelude_runs_in_a_section_vm() {
    let source = "---\nname: browses\ndescription: exercises urls native prelude\nrunvil: 0\n\
        uses:\n  - urls\n---\n\n\
        ## Only\n\n```lua\n\
        local u = urls.parse('https://alice%3A1:p:ss@example.com:8443/a/b%2Fc?k+1=v%2B1&flag#sec%201')\n\
        assert(u.scheme == 'https' and u.username == 'alice:1' and u.password == 'p:ss')\n\
        assert(u.host == 'example.com' and u.port == 8443 and u.path_absolute == true)\n\
        assert(#u.segments == 2 and u.segments[1] == 'a' and u.segments[2] == 'b/c')\n\
        assert(#u.params == 2 and u.params[1].key == 'k 1' and u.params[1].value == 'v+1')\n\
        assert(u.params[2].key == 'flag' and u.params[2].value == nil)\n\
        assert(u.fragment == 'sec 1')\n\
        local rt = urls.serialize(u)\n\
        local bad, err = urls.parse('http://[::1')\n\
        assert(bad == nil and type(err) == 'string')\n\
        assert(urls.validate('/a/b?c=1') == true)\n\
        local norm = urls.normalize('HTTP://ExAmPlE.com:80/a/../b')\n\
        local res = urls.resolve('http://a/b/c/d?q#f', '../g')\n\
        return rt .. '|' .. norm .. '|' .. res\n\
        ```\n";
    let (dir, _library) = plugin_dir_of("urls-prelude", URLS_LIBRARY);
    let (packs, reports) = with_plugins(
        &resources(&Registry::new()),
        read_mcp_servers(None),
        Some(dir.path()),
    );
    assert_no_failures(&reports);
    let journal_dir = tempfile::TempDir::new().expect("tempdir");
    let journal = Journal::open(&journal_dir.path().join("urls.db"))
        .await
        .expect("journal opens");
    let session = journal.start(Launch {
        prompt: "browses".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let setup = session
        .setup(Arc::new(OfflineBroker), Arc::new(TokioTimer))
        .expect("journal setup builds")
        .vfs(VfsRef::default())
        .has_user(true);
    let harness = session
        .harness(
            packs.registry().expect("pack registry builds"),
            serving(source),
            setup,
        )
        .expect("journal harness builds");
    let report = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .expect("the run ends in time")
        .expect("journaled run completes");
    assert_eq!(
        report.result,
        Ok(
            "https://alice%3A1:p:ss@example.com:8443/a/b%2Fc?k+1=v%2B1&flag#sec%201|http://example.com:80/b|http://a/b/g"
                .to_owned()
        )
    );
}

#[test]
fn a_configured_mount_is_seen_read_only_and_a_bad_mount_point_is_left_out() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join("kept.txt"), "kept").expect("the host file is written");
    let mount = |at: &str| MountConfig {
        source: dir.path().to_path_buf(),
        at: at.to_owned(),
    };
    let vfs = mounted(&[
        mount("/~/Downloads"),
        mount("relative"),
        mount("/"),
        mount("/a/.."),
        mount("/a/../.."),
        mount("/../a"),
        mount("/a\\.."),
        MountConfig {
            source: PathBuf::from("."),
            at: "/relative".to_owned(),
        },
    ]);
    let access = vfs
        .acquire(Origin::new("mounts"))
        .expect("the filesystem is acquired");
    let names = |path: &str| {
        access
            .list(path)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| entry.name.clone())
                    .collect::<Vec<_>>()
            })
            .map_err(|error| error.to_string())
    };

    assert_eq!(
        (
            names("/"),
            names("/~/Downloads"),
            access.write("/~/Downloads/new.txt", b"x")
        ),
        (
            Ok(Vec::from(["~".to_owned()])),
            Ok(Vec::from(["kept.txt".to_owned()])),
            Err(VfsError::ReadOnly {
                path: "/~/Downloads/new.txt".to_owned()
            })
        )
    );
}

#[test]
fn configured_mounts_nest_whatever_their_order() {
    let outer = tempfile::TempDir::new().expect("tempdir");
    let inner = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(outer.path().join("outer.txt"), "outer").expect("the outer file is written");
    std::fs::write(inner.path().join("inner.txt"), "inner").expect("the inner file is written");
    let mount = |source: &Path, at: &str| MountConfig {
        source: source.to_path_buf(),
        at: at.to_owned(),
    };
    let read = |mounts: &[MountConfig]| {
        let access = mounted(mounts)
            .acquire(Origin::new("nested"))
            .expect("the filesystem is acquired");
        (access.read("/a/outer.txt"), access.read("/a/b/inner.txt"))
    };
    let expected = (Ok(b"outer".to_vec()), Ok(b"inner".to_vec()));

    assert_eq!(
        (
            read(&[mount(inner.path(), "/a/b"), mount(outer.path(), "/a")]),
            read(&[mount(outer.path(), "/a"), mount(inner.path(), "/a/b")])
        ),
        (expected.clone(), expected)
    );
}

#[test]
fn duplicate_mount_points_keep_the_first_mount() {
    let first = tempfile::TempDir::new().expect("tempdir");
    let second = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(first.path().join("only.txt"), "first").expect("the first file is written");
    std::fs::write(second.path().join("only.txt"), "second").expect("the second file is written");
    let access = mounted(&[
        MountConfig {
            source: first.path().to_path_buf(),
            at: "/dup".to_owned(),
        },
        MountConfig {
            source: second.path().to_path_buf(),
            at: "/dup/".to_owned(),
        },
    ])
    .acquire(Origin::new("duplicate"))
    .expect("the filesystem is acquired");

    assert_eq!(access.read("/dup/only.txt"), Ok(b"first".to_vec()));

    let fallback = mounted(&[
        MountConfig {
            source: first.path().join("missing"),
            at: "/dup".to_owned(),
        },
        MountConfig {
            source: second.path().to_path_buf(),
            at: "/dup/".to_owned(),
        },
    ])
    .acquire(Origin::new("duplicate-after-missing"))
    .expect("the filesystem is acquired");

    assert_eq!(fallback.read("/dup/only.txt"), Ok(b"second".to_vec()));
}

#[tokio::test(start_paused = true)]
async fn a_conversation_no_socket_holds_closes_one_grace_after_its_last_hold_went_away() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let kept = sessions.inner.conversations.open("chat");
    let dropped = sessions.inner.conversations.open("chat");

    drop(sessions.attach(&kept));
    drop(sessions.attach(&dropped));
    tokio::time::sleep(UNHELD_GRACE / 2).await;
    drop(sessions.attach(&kept));
    tokio::time::sleep(UNHELD_GRACE * 3 / 4).await;

    assert_eq!(
        (kept.state(), dropped.state()),
        (SessionState::Alive, SessionState::Closing)
    );
    tokio::time::sleep(UNHELD_GRACE / 2).await;
    assert_eq!(kept.state(), SessionState::Closing);
}

#[tokio::test(start_paused = true)]
async fn a_hold_on_an_ended_conversation_neither_keeps_nor_closes_the_one_reopened_under_its_id() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let old = sessions.inner.conversations.open("chat");
    let stale = sessions.attach(&old);
    old.run_harness(async { Err::<(Harness, std::future::Ready<bool>), _>("gone".to_owned()) })
        .await;
    let reopened = sessions
        .inner
        .conversations
        .reopen(old.id().clone(), "chat")
        .expect("the ended conversation's id opens again");
    let fresh = sessions.attach(&reopened);
    drop(stale);
    tokio::time::sleep(UNHELD_GRACE * 2).await;
    assert_eq!(
        tokio::time::timeout(
            UNHELD_GRACE,
            sessions.discard(reopened.id().as_str(), Some(&old))
        )
        .await
        .map(|discarded| discarded.map_err(|(refusal, stopped)| (refusal.to_string(), stopped))),
        Ok(Err((
            "the conversation is open in a chat tab; close that tab to delete it".to_owned(),
            false
        )))
    );
    assert_eq!(reopened.state(), SessionState::Alive);
    drop(fresh);
    tokio::time::sleep(UNHELD_GRACE * 2).await;

    assert_eq!(reopened.state(), SessionState::Closing);
}

#[tokio::test]
async fn a_discard_closes_a_running_conversation_no_socket_holds_and_removes_its_journal() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let conversation = sessions.inner.conversations.open("chat");
    let journal = sessions.journal_path(conversation.id());
    std::fs::create_dir_all(&sessions.inner.journals).expect("the journal directory is made");
    std::fs::write(&journal, b"").expect("the journal file writes");
    let running = tokio::spawn({
        let conversation = conversation.clone();
        async move {
            conversation
                .run_harness(std::future::pending::<
                    Result<(Harness, std::future::Ready<bool>), String>,
                >())
                .await;
        }
    });

    let discarded = tokio::time::timeout(
        Duration::from_secs(10),
        sessions.discard(conversation.id().as_str(), None),
    )
    .await
    .map(|discarded| discarded.map_err(|(refusal, _)| refusal.to_string()));

    assert_eq!(
        (discarded, conversation.state(), journal.exists()),
        (Ok(Ok(())), SessionState::Closed, false)
    );
    running.await.expect("the run's task joins");
}

#[tokio::test(start_paused = true)]
async fn a_discard_of_a_conversation_whose_run_never_ends_waits_without_the_gate_and_gives_up_after_its_wait()
 {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let stuck = sessions.inner.conversations.open("chat");
    let discarding = tokio::spawn({
        let sessions = sessions.clone();
        let id = stuck.id().as_str().to_owned();
        async move {
            sessions
                .discard(&id, None)
                .await
                .map_err(|(refusal, stopped)| (refusal.to_string(), stopped))
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;

    let stuck_gate = sessions.gate_for(stuck.id());
    let free_while_waiting = {
        let _gate = stuck_gate.lock().await;
        !discarding.is_finished()
    };
    let refused = discarding.await.expect("the discard task ends");

    assert_eq!(
        (free_while_waiting, refused, stuck_gate.try_lock().is_ok()),
        (
            true,
            Err((
                "the conversation did not stop within 5 s; delete it again".to_owned(),
                true
            )),
            true
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_resume_of_a_closing_conversation_whose_run_never_ends_gives_up_after_its_wait() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let stuck = sessions.inner.conversations.open("chat");
    stuck.close();

    let reopened = tokio::time::timeout(
        Duration::from_secs(10),
        sessions.reopen(stuck.id().as_str()),
    )
    .await
    .map(|reopened| reopened.map(drop).map_err(|refusal| refusal.to_string()));

    assert_eq!(
        reopened,
        Ok(Err(
            "the conversation did not stop within 5 s; open it again".to_owned()
        ))
    );
}

#[test]
fn journals_with_one_file_time_list_in_the_order_of_their_ids() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut ids = (0..8)
        .map(|_| ConversationId::fresh().as_str().to_owned())
        .collect::<Vec<_>>();
    for id in &ids {
        std::fs::File::create(dir.path().join(format!("{id}.db")))
            .and_then(|file| file.set_modified(stamp))
            .expect("the journal is made with its time");
    }
    ids.sort();

    let listed = journal_files(dir.path())
        .iter()
        .map(|files| files.id.as_str().to_owned())
        .collect::<Vec<_>>();

    assert_eq!(listed, ids);
}

#[tokio::test]
async fn a_list_read_of_a_journal_removed_since_the_scan_creates_no_file() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("the journal directory is made");
    let id = ConversationId::fresh();
    let path = sessions.journal_path(&id);
    let files = JournalFiles {
        id,
        touched: SystemTime::now(),
        size: 0,
        has_db: true,
        unreadable: false,
        paths: Vec::from([path.clone()]),
    };

    let entry = sessions.entry_of(&files).await;

    assert_eq!((entry.is_none(), path.exists()), (true, false));
}

#[test]
fn a_journal_whose_database_cannot_be_read_is_unreadable_and_lists_its_database_first() {
    let id = ConversationId::fresh();
    let found = group(
        [
            (
                OsString::from(format!("{id}.db-wal")),
                PathBuf::from("wal"),
                Ok((SystemTime::UNIX_EPOCH, 1)),
            ),
            (
                OsString::from(format!("{id}.db")),
                PathBuf::from("db"),
                Err(io::Error::other("the stat failed")),
            ),
        ]
        .into_iter(),
    );

    assert_eq!(
        found
            .iter()
            .map(|files| (files.has_db, files.unreadable, files.paths.clone()))
            .collect::<Vec<_>>(),
        [(
            true,
            true,
            Vec::from([PathBuf::from("db"), PathBuf::from("wal")])
        )]
    );
}

#[test]
fn a_journal_whose_side_file_vanished_during_listing_stays_readable() {
    let id = ConversationId::fresh();
    let found = group(
        [
            (
                OsString::from(format!("{id}.db")),
                PathBuf::from("db"),
                Ok((SystemTime::UNIX_EPOCH, 128)),
            ),
            (
                OsString::from(format!("{id}.db-wal")),
                PathBuf::from("wal"),
                Err(io::Error::new(io::ErrorKind::NotFound, "checkpointed")),
            ),
        ]
        .into_iter(),
    );

    assert_eq!(
        found
            .iter()
            .map(|files| (
                files.has_db,
                files.unreadable,
                files.size,
                files.paths.clone(),
            ))
            .collect::<Vec<_>>(),
        [(true, false, 128, Vec::from([PathBuf::from("db")]))]
    );
}

#[test]
fn a_journal_whose_database_cannot_be_removed_keeps_its_side_files() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let id = ConversationId::fresh();
    let database = dir.path().join(format!("{id}.db"));
    std::fs::create_dir(&database).expect("the database stand-in is made");
    std::fs::write(database.join("inside"), b"x").expect("the stand-in holds a file");
    let wal = dir.path().join(format!("{id}.db-wal"));
    std::fs::write(&wal, b"frames").expect("the side file writes");

    remove_journals(&journal_files(dir.path()));

    assert_eq!((database.exists(), wal.exists()), (true, true));
}

#[tokio::test]
async fn a_discard_whose_journal_cannot_be_removed_is_refused() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let id = ConversationId::fresh();
    let database = sessions.journal_path(&id);
    std::fs::create_dir_all(&database).expect("the database stand-in is made");
    std::fs::write(database.join("inside"), b"x").expect("the stand-in holds a file");

    let refused = sessions
        .discard(id.as_str(), None)
        .await
        .map_err(|(refusal, stopped)| (refusal.to_string(), stopped));

    assert_eq!(
        (refused, database.exists()),
        (
            Err((
                "the conversation's journal could not be removed".to_owned(),
                false
            )),
            true
        )
    );
}

#[tokio::test]
async fn a_retention_sweep_skips_a_journal_whose_stamp_changed_before_removal() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("the journal directory is made");
    let changed = ConversationId::fresh();
    let stale = ConversationId::fresh();
    let changed_path = sessions.journal_path(&changed);
    let stale_path = sessions.journal_path(&stale);
    std::fs::write(&changed_path, b"old").expect("changed journal writes");
    std::fs::write(&stale_path, b"old").expect("stale journal writes");
    let stamps = journal_files(&sessions.inner.journals)
        .into_iter()
        .map(|files| (files.id, (files.touched, files.size, files.has_db)))
        .collect::<HashMap<_, _>>();
    std::fs::write(&changed_path, b"newer-bytes").expect("changed journal updates");

    let removed = sessions.remove_unchanged_files(stamps).await;

    assert_eq!(
        (removed, changed_path.exists(), stale_path.exists()),
        (Vec::from([stale]), true, false)
    );
}

#[tokio::test]
async fn zero_byte_and_zero_run_journals_classify_as_empty_without_mutating_zero_byte_files() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("journals dir");

    let zero_byte = ConversationId::fresh();
    let zero_byte_path = sessions.journal_path(&zero_byte);
    std::fs::write(&zero_byte_path, b"").expect("zero byte file");
    let before = std::fs::metadata(&zero_byte_path).expect("metadata");

    let zero_run = ConversationId::fresh();
    let zero_run_path = sessions.journal_path(&zero_run);
    let _journal = run_journal::Journal::open(&zero_run_path)
        .await
        .expect("empty schema journal");

    let zero_byte_entry = sessions
        .resumable_in(&zero_byte)
        .await
        .expect("zero byte lookup");
    let zero_run_entry = sessions
        .resumable_in(&zero_run)
        .await
        .expect("zero run lookup");
    let after = std::fs::metadata(&zero_byte_path).expect("metadata after");

    assert_eq!(
        (zero_byte_entry, zero_run_entry),
        (Some(Entry::Empty), Some(Entry::Empty))
    );
    assert_eq!(
        (after.len(), after.modified().ok()),
        (0, before.modified().ok())
    );
}

#[tokio::test(start_paused = true)]
async fn discard_shares_one_stop_wait_budget_across_close_and_building() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let conversation = sessions.inner.conversations.open("chat");
    let id = conversation.id().clone();
    let (_done_tx, done_rx) = tokio::sync::watch::channel(false);
    lock(&sessions.inner.building).insert(id.clone(), done_rx);
    let finisher = conversation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(STOP_WAIT / 2).await;
        finisher
            .run_harness(async { Err::<(_, std::future::Ready<bool>), _>(String::new()) })
            .await;
    });

    let started = tokio::time::Instant::now();
    let refused = sessions
        .discard(id.as_str(), None)
        .await
        .map_err(|(refusal, stopped)| (refusal.to_string(), stopped));

    assert_eq!(refused, Err((DiscardRefusal::Running.to_string(), true)));
    assert_eq!(started.elapsed(), STOP_WAIT);
}

#[test]
fn a_stale_list_read_does_not_overwrite_an_invalidation() {
    let mut listed = Listed::default();
    let id = ConversationId::fresh();
    let stamp = (SystemTime::UNIX_EPOCH, 4096);
    let (cached, version) = listed.get(&id, stamp);
    listed.invalidate(&id);
    listed.insert(
        id.clone(),
        stamp,
        Entry::Listed(ResumableConversation::new(
            id.to_string(),
            "chat".to_owned(),
            "hi".to_owned(),
        )),
        version,
    );

    assert_eq!((cached, listed.get(&id, stamp).0), (None, None));
}

#[tokio::test]
async fn reopen_refuses_a_zero_byte_journal_without_mutating_it() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let config = config_for("http://127.0.0.1:1", dir.path());
    let gateway = ResolvedGateway::from_config(&config.gateway);
    let state = state_with_gateway(&config, &gateway).expect("state builds in tests");
    let sessions = state.agents();
    std::fs::create_dir_all(&sessions.inner.journals).expect("journals dir");
    let id = ConversationId::fresh();
    let path = sessions.journal_path(&id);
    std::fs::write(&path, b"").expect("zero byte file");
    let before = std::fs::metadata(&path).expect("metadata");

    let reopened = sessions
        .reopen(id.as_str())
        .await
        .map(drop)
        .map_err(|refusal| refusal.to_string());
    let after = std::fs::metadata(&path).expect("metadata after");

    assert_eq!(
        reopened,
        Err("no unfinished conversation has this id".to_owned())
    );
    assert_eq!(
        (after.len(), after.modified().ok()),
        (0, before.modified().ok())
    );
}

#[tokio::test]
async fn watch_first_live_message_notifies_after_broadcast_lag() {
    let conversations = Conversations::new();
    let conversation = conversations.open("chat");
    let id = conversation.id().clone();
    let events = conversation.subscribe_events();
    let recorder = conversation.recorder(MemoryRecorder::new(), || false);
    let run = recorder
        .begin_run(RunMeta {
            seed: RunSeed::from_bytes([0; 32]),
            flags: 0,
            started_at: Timestamp::from_unix_millis(0),
        })
        .await
        .expect("run begins");
    let root = TaskId::from(ChainId::root());

    let record = |seq| Record {
        task_id: root.to_string(),
        task_seq: seq,
        kind: RecordKind::Event,
        effect_id: None,
        payload: json!({}),
    };
    let message = Event::InboxMessage {
        section: "Chat".to_owned(),
        provenance: Provenance::new(root.clone(), 0),
        text: "hello".to_owned(),
    };
    recorder
        .append_event(run, record(0), &message)
        .await
        .expect("inbox message appends");
    for seq in 1..=300_u32 {
        let waiting = Event::InboxWaiting {
            section: "Chat".to_owned(),
            provenance: Provenance::new(root.clone(), seq),
        };
        recorder
            .append_event(run, record(seq), &waiting)
            .await
            .expect("waiting event appends");
    }

    let stamp = (SystemTime::UNIX_EPOCH, 0_u64);
    let listed_cache = std::sync::Mutex::new(Listed::default());
    let (_, version) = lock(&listed_cache).get(&id, stamp);
    lock(&listed_cache).insert(id.clone(), stamp, Entry::Empty, version);
    let (lists, lists_rx) = tokio::sync::watch::channel(());

    tokio::time::timeout(
        Duration::from_secs(1),
        watch_first_live_message(conversation, events, &listed_cache, &lists),
    )
    .await
    .expect("watcher completes after lag");

    assert_eq!(
        (
            lists_rx.has_changed().unwrap(),
            lock(&listed_cache).get(&id, stamp).0
        ),
        (true, None)
    );
}

#[tokio::test(start_paused = true)]
async fn launch_holds_its_conversation_before_returning() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let agents_dir = dir.path().join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(
        agents_dir.join("echo.md"),
        "---\nname: echo\ndescription: echoes\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn ''\n```\n",
    )
    .expect("agent file");
    let config = workshop_support::Config {
        agents: workshop_support::AgentsConfig {
            path: agents_dir,
            ..workshop_support::AgentsConfig::default()
        },
        ..config_for("http://127.0.0.1:1", dir.path())
    };
    let gateway = ResolvedGateway::from_config(&config.gateway);
    let state = state_with_gateway(&config, &gateway).expect("state builds in tests");
    let sessions = state.agents();

    let (conversation, _receivers, hold) = sessions.launch("echo").await.expect("launch succeeds");

    assert_eq!(
        sessions
            .discard(conversation.id().as_str(), None)
            .await
            .map_err(|(refusal, released)| (refusal.to_string(), released)),
        Err((DiscardRefusal::Open.to_string(), false))
    );
    drop(hold);
    tokio::time::sleep(UNHELD_GRACE + Duration::from_secs(1)).await;
    assert_eq!(conversation.state(), SessionState::Closed);
}

#[tokio::test]
async fn a_discard_when_the_journals_directory_cannot_be_read_is_refused() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(
        sessions
            .inner
            .journals
            .parent()
            .expect("journals has a parent directory"),
    )
    .expect("parent directory is made");
    std::fs::write(&sessions.inner.journals, b"not a directory").expect("stand-in file writes");
    let id = ConversationId::fresh();

    let refused = sessions
        .discard(id.as_str(), None)
        .await
        .map_err(|(refusal, released)| (refusal.to_string(), released));

    assert_eq!(refused, Err((DiscardRefusal::Kept.to_string(), false)));
}

#[tokio::test]
async fn a_corrupt_journal_is_cached_as_unreadable_without_reacquiring_the_gate() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("the journal directory is made");
    let id = ConversationId::fresh();
    let path = sessions.journal_path(&id);
    std::fs::write(&path, b"not a sqlite database").expect("corrupt journal writes");
    let files = journal_files(&sessions.inner.journals)
        .into_iter()
        .find(|files| files.id == id)
        .expect("corrupt journal is scanned");

    let first = sessions.entry_of(&files).await;
    let id_gate = sessions.gate_for(&id);
    let _gate = id_gate.lock().await;
    let second = tokio::time::timeout(Duration::from_secs(1), sessions.entry_of(&files)).await;

    assert_eq!(
        (first, second),
        (Some(Entry::Unreadable), Ok(Some(Entry::Unreadable)))
    );
}

#[test]
fn conversation_title_normalizes_whitespace_and_truncates_cleanly() {
    assert_eq!(conversation_title("   \n\t  "), None);
    assert_eq!(
        conversation_title("\n  line one\n\t line two  \n"),
        Some(String::from("line one line two"))
    );
    let boundary = format!("{} tail", "a".repeat(TITLE_CHARS - 1));
    assert_eq!(
        conversation_title(&boundary),
        Some("a".repeat(TITLE_CHARS - 1))
    );
    let exact = format!("{} bc", "a".repeat(TITLE_CHARS - 2));
    assert_eq!(
        conversation_title(&exact),
        Some(format!("{} b", "a".repeat(TITLE_CHARS - 2)))
    );
}

#[tokio::test]
async fn whitespace_first_message_is_listed_and_upgrades_to_first_non_blank_title() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("journals dir");
    let id = ConversationId::fresh();
    let journal = Journal::open(&sessions.journal_path(&id))
        .await
        .expect("journal opens");
    let session = journal.start(Launch {
        prompt: String::from("chat"),
        args: String::from("{}"),
        model: None,
    });
    let setup = session
        .setup(Arc::new(OfflineBroker), Arc::new(TokioTimer))
        .expect("setup builds");
    let run = setup
        .recorder
        .begin_run(RunMeta {
            seed: RunSeed::from_bytes([0; 32]),
            flags: 0,
            started_at: Timestamp::from_unix_millis(0),
        })
        .await
        .expect("run begins");
    let root = TaskId::from(ChainId::root());
    let blank = Event::InboxMessage {
        section: String::from("Chat"),
        provenance: Provenance::new(root.clone(), 0),
        text: String::from("   \n\t "),
    };
    setup
        .recorder
        .append_event(
            run,
            Record {
                task_id: root.to_string(),
                task_seq: 0,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({
                    "kind": "inbox_message",
                    "text": "   \n\t ",
                }),
            },
            &blank,
        )
        .await
        .expect("blank message appends");

    let blank_only = sessions.resumable_in(&id).await.expect("blank lookup");
    assert_eq!(
        blank_only,
        Some(Entry::Listed(ResumableConversation::new(
            id.to_string(),
            String::from("chat"),
            String::from("chat"),
        )))
    );

    let real = Event::InboxMessage {
        section: String::from("Chat"),
        provenance: Provenance::new(root.clone(), 1),
        text: String::from("  follow   up  "),
    };
    setup
        .recorder
        .append_event(
            run,
            Record {
                task_id: root.to_string(),
                task_seq: 1,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({
                    "kind": "inbox_message",
                    "text": "  follow   up  ",
                }),
            },
            &real,
        )
        .await
        .expect("titled message appends");

    let upgraded = sessions.resumable_in(&id).await.expect("upgraded lookup");
    assert_eq!(
        upgraded,
        Some(Entry::Listed(ResumableConversation::new(
            id.to_string(),
            String::from("chat"),
            String::from("follow up"),
        )))
    );
}

#[tokio::test]
async fn watch_first_live_message_keeps_watching_after_blank_message() {
    let conversations = Conversations::new();
    let conversation = conversations.open("chat");
    let id = conversation.id().clone();
    let events = conversation.subscribe_events();
    let recorder = conversation.recorder(MemoryRecorder::new(), || false);
    let run = recorder
        .begin_run(RunMeta {
            seed: RunSeed::from_bytes([0; 32]),
            flags: 0,
            started_at: Timestamp::from_unix_millis(0),
        })
        .await
        .expect("run begins");
    let root = TaskId::from(ChainId::root());
    let stamp = (SystemTime::UNIX_EPOCH, 0_u64);
    let listed_cache = Arc::new(std::sync::Mutex::new(Listed::default()));
    let (lists, mut lists_rx) = tokio::sync::watch::channel(());

    let watcher = tokio::spawn({
        let listed_cache = Arc::clone(&listed_cache);
        let lists = lists.clone();
        async move {
            watch_first_live_message(conversation, events, &listed_cache, &lists).await;
        }
    });

    let (_, version) = lock(&listed_cache).get(&id, stamp);
    lock(&listed_cache).insert(id.clone(), stamp, Entry::Empty, version);
    let blank = Event::InboxMessage {
        section: String::from("Chat"),
        provenance: Provenance::new(root.clone(), 0),
        text: String::from("   "),
    };
    recorder
        .append_event(
            run,
            Record {
                task_id: root.to_string(),
                task_seq: 0,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({}),
            },
            &blank,
        )
        .await
        .expect("blank appends");
    tokio::time::timeout(Duration::from_secs(1), lists_rx.changed())
        .await
        .expect("first notification arrives")
        .expect("channel stays open");
    assert_eq!(lock(&listed_cache).get(&id, stamp).0, None);

    let (_, version) = lock(&listed_cache).get(&id, stamp);
    lock(&listed_cache).insert(id.clone(), stamp, Entry::Empty, version);
    let titled = Event::InboxMessage {
        section: String::from("Chat"),
        provenance: Provenance::new(root.clone(), 1),
        text: String::from("real title"),
    };
    recorder
        .append_event(
            run,
            Record {
                task_id: root.to_string(),
                task_seq: 1,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({}),
            },
            &titled,
        )
        .await
        .expect("titled appends");
    tokio::time::timeout(Duration::from_secs(1), lists_rx.changed())
        .await
        .expect("second notification arrives")
        .expect("channel stays open");
    tokio::time::timeout(Duration::from_secs(1), watcher)
        .await
        .expect("watcher finishes")
        .expect("watcher task succeeds");
    assert_eq!(lock(&listed_cache).get(&id, stamp).0, None);
}

#[test]
fn remove_journals_reports_false_when_side_file_only_entry_cannot_be_removed() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let id = ConversationId::fresh();
    let wal = dir.path().join(format!("{id}.db-wal"));
    std::fs::create_dir_all(&wal).expect("non-empty stand-in directory");
    std::fs::write(wal.join("inside"), b"x").expect("inner file writes");

    let removed = remove_journals(&journal_files(dir.path()));

    assert_eq!((removed, wal.exists()), (false, true));
}

#[tokio::test]
async fn canceling_harness_for_during_journal_setup_tracks_building_until_settled() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let conversation = sessions.inner.conversations.open("chat");
    let id = conversation.id().clone();

    let mut run =
        std::pin::pin!(conversation.run_harness(sessions.harness_for(&conversation, None)));
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert!(lock(&sessions.inner.building).contains_key(&id));

    let ((), discarded) = tokio::join!(run, sessions.discard(id.as_str(), Some(&conversation)));
    assert_eq!(
        discarded.map_err(|(refusal, stopped)| (refusal.to_string(), stopped)),
        Ok(())
    );
    assert!(!lock(&sessions.inner.building).contains_key(&id));
    assert!(journal_files(&sessions.inner.journals).is_empty());
}

#[tokio::test]
async fn non_regular_journal_entry_is_cached_as_unreadable() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let id = ConversationId::fresh();
    let database = sessions.journal_path(&id);
    std::fs::create_dir_all(&database).expect("directory stand-in creates");

    let files = journal_files(&sessions.inner.journals);
    assert_eq!(files.len(), 1);
    let stamp = (files[0].touched, files[0].size);

    let entry = sessions.entry_of(&files[0]).await;
    let (cached, _) = lock(&sessions.inner.listed).get(&id, stamp);

    assert_eq!(
        (entry, cached),
        (Some(Entry::Unreadable), Some(Entry::Unreadable))
    );
}

#[tokio::test]
async fn aged_empty_journal_without_wal_is_removed_on_resumable_scan() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("journals dir");
    let id = ConversationId::fresh();
    let database = sessions.journal_path(&id);
    let journal = Journal::open(&database).await.expect("journal opens");
    drop(journal);
    let _ = std::fs::remove_file(database.with_file_name(format!("{id}.db-wal")));
    let _ = std::fs::remove_file(database.with_file_name(format!("{id}.db-shm")));
    let aged = SystemTime::now() - Duration::from_hours(48);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&database)
        .and_then(|file| file.set_modified(aged))
        .expect("database timestamp is backdated");

    let listed = sessions.resumable().await;

    assert_eq!(listed, Vec::new());
    assert!(journal_files(&sessions.inner.journals).is_empty());
}

#[tokio::test]
async fn discarding_unknown_valid_id_does_not_broadcast_list_change() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    let lists = sessions.subscribe_lists();
    let id = ConversationId::fresh();

    let discarded = sessions.discard(id.as_str(), None).await;

    assert_eq!(
        discarded.map_err(|(refusal, stopped)| (refusal.to_string(), stopped)),
        Ok(())
    );
    assert_eq!(lists.has_changed().ok(), Some(false));
}

#[test]
fn remove_journals_keeps_sweeping_remaining_side_files_after_a_side_file_fails() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let id = ConversationId::fresh();
    let database = dir.path().join(format!("{id}.db"));
    let wal = dir.path().join(format!("{id}.db-wal"));
    let lock = dir.path().join(format!("{id}.db-lck"));
    std::fs::write(&database, b"db").expect("database writes");
    std::fs::create_dir(&wal).expect("wal stand-in directory creates");
    std::fs::write(wal.join("inside"), b"x").expect("wal inner file writes");
    std::fs::write(&lock, b"lck").expect("lock file writes");

    let removed = remove_journals(&Vec::from([JournalFiles {
        id,
        paths: Vec::from([database.clone(), wal.clone(), lock.clone()]),
        touched: SystemTime::UNIX_EPOCH,
        size: 5,
        has_db: true,
        unreadable: false,
    }]));

    assert_eq!(
        (removed, database.exists(), wal.exists(), lock.exists()),
        (true, false, true, false)
    );
}

#[tokio::test]
async fn holding_one_conversations_gate_does_not_block_another_conversation() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let sessions = sessions_in(dir.path());
    std::fs::create_dir_all(&sessions.inner.journals).expect("journals dir");
    let blocked = ConversationId::fresh();
    let other = ConversationId::fresh();
    std::fs::write(sessions.journal_path(&other), b"not a sqlite database")
        .expect("other journal writes");
    let other_files = journal_files(&sessions.inner.journals)
        .into_iter()
        .find(|files| files.id == other)
        .expect("other journal is scanned");

    let blocked_gate = sessions.gate_for(&blocked);
    let _guard = blocked_gate.lock().await;
    let entry = tokio::time::timeout(Duration::from_secs(1), sessions.entry_of(&other_files)).await;
    let discarded = tokio::time::timeout(
        Duration::from_secs(1),
        sessions.discard(other.as_str(), None),
    )
    .await;

    assert_eq!(
        (
            entry,
            discarded
                .map(|result| result.map_err(|(refusal, stopped)| (refusal.to_string(), stopped))),
        ),
        (Ok(Some(Entry::Unreadable)), Ok(Ok(())))
    );
}

fn sessions_in(dir: &Path) -> AgentSessions {
    let config = config_for("http://127.0.0.1:1", dir);
    let gateway = ResolvedGateway::from_config(&config.gateway);
    state_with_gateway(&config, &gateway)
        .expect("state builds in tests")
        .agents()
}
