//! `workshop.toml` loading: TOML parsing, `${VAR}` environment
//! interpolation, and defaults.
//!
//! Interpolation follows the runvil convention (gateway-config CFG-007):
//! the TOML is parsed first and only string *values* are interpolated, so
//! `${VAR}` inside comments or keys is never expanded and an interpolated
//! value containing a quote, backslash, or newline cannot corrupt the
//! document. `$$` is a literal `$`. An unset variable interpolates to the
//! empty string: an empty `gateway.base_url` leaves the endpoint to
//! resolution (it attaches through the gateway discovery file or fails
//! plainly), and an empty `gateway.api_key` omits the `Authorization`
//! header. In `agents.mounts`, an unset or empty variable fails the load
//! instead.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// Address the workshop server binds to when no override is given.
pub const DEFAULT_ADDR: &str = "127.0.0.1:7910";

/// Path [`Config::load`] reads when no override is given.
pub const DEFAULT_CONFIG_PATH: &str = "workshop.toml";

/// Workshop server configuration loaded from `workshop.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Connection settings for the Runvil gateway.
    pub gateway: GatewayConfig,
    /// HTTP server settings.
    #[serde(default)]
    pub server: ServerConfig,
    /// Agent prompt discovery settings.
    #[serde(default)]
    pub agents: AgentsConfig,
}

impl Config {
    /// Loads and parses the workshop configuration from `path`.
    ///
    /// # Errors
    /// Returns [`ConfigError::NotFound`] if `path` does not exist,
    /// [`ConfigError::Read`] if `path` exists but cannot be read,
    /// [`ConfigError::Parse`] if the contents do not match the workshop
    /// schema, [`ConfigError::UnresolvedVar`] if a `${VAR}` names a variable
    /// whose value is not valid Unicode, [`ConfigError::Interpolation`] if a
    /// `${...}` is malformed, and [`ConfigError::Mount`] if an entry of
    /// `agents.mounts` has a relative source, a path that is not an absolute
    /// virtual path below the root, or a path another entry has.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = std::fs::read_to_string(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                ConfigError::NotFound {
                    path: path.to_path_buf(),
                }
            } else {
                ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
        Self::parse(&raw, Some(path))
    }

    /// Parses a workshop configuration from a TOML string.
    ///
    /// # Errors
    /// Returns [`ConfigError::Parse`] if `raw` is not valid TOML or does not
    /// match the workshop schema, [`ConfigError::UnresolvedVar`] if a
    /// `${VAR}` names a variable whose value is not valid Unicode,
    /// [`ConfigError::Interpolation`] if a `${...}` is malformed, and
    /// [`ConfigError::Mount`] if an entry of `agents.mounts` has a relative
    /// source, a path that is not an absolute virtual path below the root,
    /// or a path another entry has.
    pub fn from_toml_str(raw: &str) -> Result<Self, ConfigError> {
        Self::parse(raw, None)
    }

    fn parse(raw: &str, path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut document: toml::Value =
            toml::from_str(raw).map_err(|source| ConfigError::Parse {
                path: path.map(Path::to_path_buf),
                source: Box::new(source),
            })?;
        check_mount_variables(&document, &mut variable)?;
        interpolate_value(&mut document)?;
        let mut config: Self = document.try_into().map_err(|source| ConfigError::Parse {
            path: path.map(Path::to_path_buf),
            source: Box::new(source),
        })?;
        // An empty `gateway.base_url` is kept as-is: it is the not-explicit
        // signal endpoint resolution reads, so no default is filled here.
        // The path-shaped defaults anchor beside the config file. A config
        // parsed from a string has no file, so the anchor degrades to the
        // working directory.
        let anchor = path
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        config.anchor_path_defaults(anchor);
        check_mounts(&config.agents.mounts)?;
        Ok(config)
    }

    /// Replaces the empty path defaults with paths anchored at
    /// `anchor`: an empty `server.state_dir` becomes `anchor` itself, and
    /// an empty `agents.path` becomes `agents/` under it. Explicit
    /// (non-empty) values are kept verbatim. Parsing applies this with the
    /// config file's directory; an embedding binary that builds a [`Config`]
    /// in code applies it with its own anchor to get the same defaults.
    pub fn anchor_path_defaults(&mut self, anchor: &Path) {
        if self.server.state_dir.as_os_str().is_empty() {
            self.server.state_dir = anchor.to_path_buf();
        }
        if self.agents.path.as_os_str().is_empty() {
            self.agents.path = anchor.join("agents");
        }
    }
}

/// Gateway connection settings: where the gateway listens and how to
/// authenticate to it.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
pub struct GatewayConfig {
    /// Base URL of the gateway, for example `http://127.0.0.1:8081`. Empty
    /// leaves the endpoint to resolution: it attaches through the gateway
    /// discovery file, or fails plainly when no live file exists.
    pub base_url: String,
    /// Bearer key for the gateway API; supports `${VAR}` interpolation.
    pub api_key: String,
}

// Manual so the bearer key is never written to logs.
impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

/// HTTP server settings.
#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address the workshop server binds to.
    pub bind: String,
    /// Directory holding the server's persistent state: the journal of
    /// each agent conversation sits under `state_dir/harness/conversations`, and the
    /// per-profile model memory and boot orphan sweep anchor here.
    /// Defaults to the config file's own directory (`Config::parse`
    /// anchors the empty default there).
    pub state_dir: PathBuf,
    /// The secret every API request must carry, or `None` to admit every
    /// loopback client.
    #[serde(skip)]
    pub token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_ADDR.to_string(),
            state_dir: PathBuf::new(),
            token: None,
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("state_dir", &self.state_dir)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Agent prompt discovery settings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsConfig {
    /// Directory whose `.md` files are the launchable agent prompts,
    /// discovered by file stem. A `chat.md` in the directory shadows the
    /// embedded built-in chat agent; an existing `chat.md` that cannot
    /// be read surfaces an error rather than silently serving the
    /// built-in. Defaults to `agents/` beside the config file
    /// (`Config::parse` anchors the empty default there). A missing
    /// directory still offers the embedded `chat` built-in - a state,
    /// not an error.
    pub path: PathBuf,
    /// An `mcp.json`-format file whose `mcpServers` object Workshop hands
    /// to its one mcp Pack, which reaches each server under its name as
    /// written. Leaving it out means no MCP servers, and Workshop then
    /// reads no file. `${VAR}` interpolation applies to the path, and an
    /// unset variable expands to an empty string. The path is kept
    /// verbatim like other explicit paths, so `anchor_path_defaults`
    /// leaves it alone.
    pub mcp: Option<PathBuf>,
    /// The directory whose dynamic libraries Workshop loads as Plugins.
    /// Leaving it out loads no directory, and a directory that does not
    /// exist loads no Plugin. The path is interpolated and kept verbatim
    /// as `mcp` is. The desktop app fills a setting left out with the
    /// `plugins` directory of its own installation.
    pub plugins: Option<PathBuf>,
    /// Host directories every agent run sees, read-only, each at its `at`
    /// path; a mount nests under a shallower one whatever their order. A
    /// model that reads a mounted file sends its text to the model's
    /// provider, writes it into the conversation's journal, and can pass it
    /// to any tool the run holds, web fetch included.
    pub mounts: Vec<MountConfig>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            mcp: None,
            plugins: None,
            mounts: Vec::new(),
        }
    }
}

/// A host directory an agent run sees, read-only, at a virtual path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountConfig {
    /// The host directory: an absolute path, `${VAR}` interpolated, with no
    /// `~` expansion; one that cannot be opened when a run starts is skipped.
    pub source: PathBuf,
    /// The absolute virtual path the run sees it at; `\` counts as `/`, `.`
    /// and `..` are resolved, and the root is refused.
    pub at: String,
}

impl MountConfig {
    /// The mount point as a run's filesystem reads `at`, or `None` when it
    /// is not absolute or does not resolve to a path below the root.
    #[must_use]
    pub fn mount_point(&self) -> Option<String> {
        if !self.at.starts_with('/') {
            return None;
        }
        let mut segments = Vec::new();
        for segment in self.at.split(['/', '\\']) {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop()?;
                }
                _ => segments.push(segment),
            }
        }
        (!segments.is_empty()).then(|| format!("/{}", segments.join("/")))
    }
}

/// A workshop configuration load or parse failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The configuration file does not exist.
    #[non_exhaustive]
    #[error("config file not found: {}", path.display())]
    NotFound {
        /// The path that was expected.
        path: PathBuf,
    },

    /// The configuration file could not be read.
    #[non_exhaustive]
    #[error("read config {}", path.display())]
    Read {
        /// The path that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The configuration was not valid TOML or did not match the schema.
    #[non_exhaustive]
    #[error("parse config{}", parse_location(path.as_deref()))]
    Parse {
        /// The file the parse failure came from, when known.
        path: Option<PathBuf>,
        /// The underlying TOML error, boxed to hide the dependency type.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// A `${VAR}` named an environment variable whose value is not valid
    /// Unicode. An unset variable is not an error (outside `agents.mounts`);
    /// it interpolates to the empty string.
    #[non_exhaustive]
    #[error("environment variable {0} is not valid Unicode")]
    UnresolvedVar(String),

    /// A `${...}` interpolation was malformed (for example, unclosed).
    #[non_exhaustive]
    #[error("interpolation: {0}")]
    Interpolation(String),

    /// An entry of `agents.mounts` cannot be mounted.
    #[non_exhaustive]
    #[error("agents.mounts: {0}")]
    Mount(String),
}

fn check_mounts(mounts: &[MountConfig]) -> Result<(), ConfigError> {
    let mut points = HashSet::new();
    for mount in mounts {
        let source = &mount.source;
        if !source.is_absolute() {
            return Err(ConfigError::Mount(format!(
                "the source \"{}\" is not an absolute path",
                source.display()
            )));
        }
        let at = &mount.at;
        let Some(point) = mount.mount_point() else {
            return Err(ConfigError::Mount(format!(
                "the path \"{at}\" is not an absolute virtual path below the root"
            )));
        };
        if !points.insert(point.clone()) {
            return Err(ConfigError::Mount(format!(
                "two mounts share the path {point:?}"
            )));
        }
    }
    Ok(())
}

/// Renders the optional parse-failure path as a ` (path)` suffix or empty.
fn parse_location(path: Option<&Path>) -> String {
    path.map(|p| format!(" ({})", p.display()))
        .unwrap_or_default()
}

/// Expands `${VAR}` from the environment; `$$` is a literal `$`. An unset
/// variable expands to the empty string; a variable whose value is not
/// valid Unicode is an error.
fn interpolate(input: &str) -> Result<String, ConfigError> {
    expand(input, &mut variable)
}

fn expand(
    input: &str,
    lookup: &mut impl FnMut(&str) -> Result<Option<String>, ConfigError>,
) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('{') => {
                chars.next();
                let mut name = String::new();
                let mut closed = false;
                for nc in chars.by_ref() {
                    if nc == '}' {
                        closed = true;
                        break;
                    }
                    name.push(nc);
                }
                if !closed {
                    return Err(ConfigError::Interpolation(
                        "unclosed ${...} interpolation".to_string(),
                    ));
                }
                if let Some(value) = lookup(&name)? {
                    out.push_str(&value);
                }
            }
            _ => out.push('$'),
        }
    }
    Ok(out)
}

fn variable(name: &str) -> Result<Option<String>, ConfigError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::UnresolvedVar(name.to_owned())),
    }
}

fn check_mount_variables(
    document: &toml::Value,
    lookup: &mut impl FnMut(&str) -> Result<Option<String>, ConfigError>,
) -> Result<(), ConfigError> {
    let mounts = document
        .get("agents")
        .and_then(|agents| agents.get("mounts"))
        .and_then(toml::Value::as_array);
    for mount in mounts.into_iter().flatten() {
        for (field, value) in mount.as_table().into_iter().flatten() {
            let Some(text) = value.as_str() else {
                continue;
            };
            let mut unset = None;
            expand(text, &mut |name| {
                let value = lookup(name)?;
                if value.as_deref().is_none_or(str::is_empty) {
                    unset.get_or_insert_with(|| name.to_owned());
                }
                Ok(value)
            })?;
            if let Some(name) = unset {
                return Err(ConfigError::Mount(format!(
                    "the variable {name} in `{field}` is not set or is empty"
                )));
            }
        }
    }
    Ok(())
}

/// Recursively interpolates `${VAR}` in every string leaf of a TOML value,
/// leaving keys and non-string scalars untouched.
fn interpolate_value(value: &mut toml::Value) -> Result<(), ConfigError> {
    match value {
        toml::Value::String(text) => {
            *text = interpolate(text)?;
        }
        toml::Value::Array(items) => {
            for item in items {
                interpolate_value(item)?;
            }
        }
        toml::Value::Table(table) => {
            for (_, entry) in table.iter_mut() {
                interpolate_value(entry)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
#[path = "config-tests.rs"]
mod tests;
