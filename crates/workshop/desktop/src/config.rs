//! The desktop app's workshop-server configuration: `workshop.toml` discovery,
//! the forced ephemeral loopback bind, and the installation's Plugin
//! directory.
//!
//! The desktop app runs the workshop server in-process, so the listener
//! settings are the desktop app's own: the bind is always `127.0.0.1:0` (an
//! OS-assigned port - a fixed port is a conflict class the
//! single-instance handoff cannot close). A discovered `workshop.toml` still
//! owns the `[gateway]` connection settings and the state and
//! agent prompt paths; the gateway endpoint itself resolves inside the
//! server, gateway discovery file first, explicit config second. A config
//! that names no Plugin directory gets the installation's own, `plugins`
//! where the installer lays it out: beside Workshop on Windows, and
//! inside Workshop's bundle on macOS and Linux.

use std::env;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use workshop_server_api::{AgentsConfig, Config, GatewayConfig, ServerConfig, discovery};

/// Canonical file name searched for at each candidate location.
const CONFIG_FILE_NAME: &str = "workshop.toml";

/// The desktop app's listener bind: loopback on an OS-assigned port, reported
/// back through the server handle once bound.
const DESKTOP_BIND: &str = "127.0.0.1:0";

/// Loads the desktop app's workshop-server configuration.
///
/// A `workshop.toml` found in the search order - beside the executable,
/// then the current directory, then the user profile's `.runvil`
/// directory - supplies the `[gateway]` connection and the path
/// settings; the listener settings are forced to the desktop app's own. With
/// no file, the default config anchors its state in the profile's
/// `.runvil` directory and leaves the gateway to endpoint
/// resolution, which attaches through the gateway discovery
/// file or fails plainly.
///
/// Either way, a config that names no Plugin directory gets the
/// installation's own.
///
/// # Errors
/// Returns an error when a discovered file cannot be loaded or the
/// executable or current directory cannot be determined.
pub(crate) fn load() -> anyhow::Result<Config> {
    let exe = env::current_exe().context("locate the executable")?;
    let exe_dir = exe
        .parent()
        .context("the executable has no parent directory")?;
    let cwd = env::current_dir().context("locate the current directory")?;
    let appimage = discovery::running_appimage(
        &exe,
        env::var_os("APPIMAGE").as_deref(),
        env::var_os("APPDIR").as_deref(),
    );
    let plugins = discovery::installed_plugin_dir(&exe, appimage.as_deref());
    let mut config = load_in(exe_dir, &cwd, env::home_dir().as_deref())?;
    name_plugin_dir(&mut config, plugins);
    Ok(config)
}

/// The testable core of [`load`], with the three base directories
/// injected. A missing home directory degrades to skipping the profile
/// candidate and anchoring the no-file default at the current directory,
/// matching `Config::parse`'s anchor degradation.
fn load_in(exe_dir: &Path, cwd: &Path, home: Option<&Path>) -> anyhow::Result<Config> {
    if let Some(path) = candidates_from(exe_dir, cwd, home).find(|path| path.is_file()) {
        let mut config = Config::load(&path).with_context(|| format!("load {}", path.display()))?;
        DESKTOP_BIND.clone_into(&mut config.server.bind);
        return Ok(config);
    }
    let mut config = Config {
        gateway: GatewayConfig {
            base_url: String::new(),
            api_key: String::new(),
        },
        server: ServerConfig {
            bind: DESKTOP_BIND.to_owned(),
            state_dir: PathBuf::new(),
            token: None,
        },
        agents: AgentsConfig::default(),
    };
    let anchor = home.map_or_else(|| PathBuf::from("."), profile_dir);
    config.anchor_path_defaults(&anchor);
    Ok(config)
}

/// Gives `config` the installation's Plugin directory, `installed`, unless
/// it names one of its own.
fn name_plugin_dir(config: &mut Config, installed: Option<PathBuf>) {
    if config.agents.plugins.is_none() {
        config.agents.plugins = installed;
    }
}

/// Builds the candidate list in search order from the three base
/// directories.
fn candidates_from(
    exe_dir: &Path,
    cwd: &Path,
    home: Option<&Path>,
) -> impl Iterator<Item = PathBuf> {
    [
        Some(exe_dir.join(CONFIG_FILE_NAME)),
        Some(cwd.join(CONFIG_FILE_NAME)),
        home.map(|home| profile_dir(home).join(CONFIG_FILE_NAME)),
    ]
    .into_iter()
    .flatten()
}

/// The profile directory: `<home>/.runvil`.
fn profile_dir(home: &Path) -> PathBuf {
    home.join(".runvil")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three empty candidate roots under one tempdir.
    fn roots() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let exe = temp.path().join("exe");
        let cwd = temp.path().join("cwd");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&exe).expect("exe dir");
        std::fs::create_dir_all(&cwd).expect("cwd dir");
        std::fs::create_dir_all(profile_dir(&home)).expect("profile dir");
        (temp, exe, cwd, home)
    }

    fn write(path: &Path, gateway_url: &str) {
        std::fs::write(
            path,
            format!("[gateway]\nbase_url = \"{gateway_url}\"\napi_key = \"k\"\n"),
        )
        .expect("write fixture");
    }

    #[test]
    fn candidates_are_ordered_exe_then_cwd_then_profile() {
        let candidates: Vec<_> = candidates_from(
            Path::new("exe-dir"),
            Path::new("cwd-dir"),
            Some(Path::new("home-dir")),
        )
        .collect();
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("exe-dir/workshop.toml"),
                PathBuf::from("cwd-dir/workshop.toml"),
                PathBuf::from("home-dir/.runvil/workshop.toml"),
            ]
        );
    }

    #[test]
    fn a_missing_home_skips_the_profile_candidate() {
        let candidates = candidates_from(Path::new("exe-dir"), Path::new("cwd-dir"), None).count();
        assert_eq!(candidates, 2, "no profile candidate without a home");
    }

    #[test]
    fn the_first_existing_candidate_wins() {
        let (_temp, exe, cwd, home) = roots();
        let in_cwd = cwd.join(CONFIG_FILE_NAME);
        let in_home = profile_dir(&home).join(CONFIG_FILE_NAME);
        write(&in_cwd, "http://cwd:1");
        write(&in_home, "http://home:1");
        let config = load_in(&exe, &cwd, Some(&home)).expect("loads");
        assert_eq!(
            config.gateway.base_url, "http://cwd:1",
            "cwd beats the profile"
        );

        let in_exe = exe.join(CONFIG_FILE_NAME);
        write(&in_exe, "http://exe:1");
        let config = load_in(&exe, &cwd, Some(&home)).expect("loads");
        assert_eq!(
            config.gateway.base_url, "http://exe:1",
            "beside the executable beats everything"
        );
    }

    #[test]
    fn a_discovered_file_keeps_its_gateway_and_paths_but_not_the_listener() {
        let (_temp, exe, cwd, home) = roots();
        let path = profile_dir(&home).join(CONFIG_FILE_NAME);
        std::fs::write(
            &path,
            "[gateway]\nbase_url = \"http://gateway.lan:9999\"\napi_key = \"k\"\n\n\
             [server]\nbind = \"127.0.0.1:7910\"\n",
        )
        .expect("write fixture");
        let config = load_in(&exe, &cwd, Some(&home)).expect("the discovered file loads");
        assert_eq!(config.gateway.base_url, "http://gateway.lan:9999");
        assert_eq!(
            config.server.bind, DESKTOP_BIND,
            "the desktop app owns the listener: an OS-assigned loopback port"
        );
        assert_eq!(
            config.server.state_dir,
            profile_dir(&home),
            "state anchors beside the discovered file"
        );
    }

    #[test]
    fn no_file_defaults_to_discovery_with_profile_anchored_state() {
        let (_temp, exe, cwd, home) = roots();
        let config = load_in(&exe, &cwd, Some(&home)).expect("the default config");
        assert_eq!(
            config.gateway.base_url, "",
            "an empty base_url is the not-explicit signal resolution reads"
        );
        assert_eq!(config.server.bind, DESKTOP_BIND);
        assert_eq!(config.server.state_dir, profile_dir(&home));
        assert_eq!(config.agents.path, profile_dir(&home).join("agents"));
    }

    #[test]
    fn a_config_that_names_no_plugin_directory_gets_the_installations() {
        let (_temp, exe, cwd, home) = roots();
        let installed = exe.join("plugins");
        let mut config = load_in(&exe, &cwd, Some(&home)).expect("the default config");
        assert_eq!(config.agents.plugins, None);
        name_plugin_dir(&mut config, Some(installed.clone()));
        assert_eq!(config.agents.plugins, Some(installed.clone()));

        std::fs::write(
            exe.join(CONFIG_FILE_NAME),
            "[gateway]\nbase_url = \"http://x\"\napi_key = \"k\"\n\n[agents]\nplugins = \"mine\"\n",
        )
        .expect("write fixture");
        let mut config = load_in(&exe, &cwd, Some(&home)).expect("the discovered file loads");
        name_plugin_dir(&mut config, Some(installed));
        assert_eq!(
            config.agents.plugins,
            Some(PathBuf::from("mine")),
            "a Plugin directory the file names is kept"
        );
    }

    #[test]
    fn no_file_and_no_home_anchors_at_the_working_directory() {
        let (_temp, exe, cwd, _home) = roots();
        let config = load_in(&exe, &cwd, None).expect("the default config");
        assert_eq!(config.server.state_dir, Path::new("."));
    }

    #[test]
    fn a_malformed_discovered_file_is_an_error() {
        let (_temp, exe, cwd, home) = roots();
        std::fs::write(exe.join(CONFIG_FILE_NAME), "[gateway\n").expect("write fixture");
        let error = load_in(&exe, &cwd, Some(&home)).expect_err("malformed TOML must fail");
        assert!(
            error.to_string().contains(CONFIG_FILE_NAME),
            "the error names the file: {error}"
        );
    }
}
