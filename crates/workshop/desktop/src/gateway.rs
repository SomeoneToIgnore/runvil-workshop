//! Attach-or-launch lifecycle and continuous supervision for the desktop
//! app's Gateway sidecar.
//!
//! The sidecar is the local `runvil-gateway` process found through its
//! gateway discovery file or launched detached beside the desktop app. An
//! explicit `workshop.toml` `[gateway]` endpoint is not a sidecar and gets
//! no supervision.

use std::env;
use std::fmt;
use std::fs::File;
use std::io::{self, Read as _};
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use workshop_server_api::discovery::{
    self, CancellationToken, GatewayDiscoveryFile, HealthError, LaunchDecision, Resolution,
    ShutdownError, SidecarError, ValidatedConnection,
};
use workshop_server_api::{Config, GatewayUpdater};

#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const WINDOWS_DETACHED_CREATION_FLAGS: u32 = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
#[cfg(windows)]
const WINDOWS_BREAKAWAY_CREATION_FLAGS: u32 =
    CREATE_BREAKAWAY_FROM_JOB | WINDOWS_DETACHED_CREATION_FLAGS;

/// The text `tools/fetch-gateway-sidecar.mjs --stub` writes, and the only
/// content a file may hold and still be called a Gateway. Checked before a
/// launch because Windows answers a text file with "This version of %1 is
/// not compatible with the version of Windows you're running" and no clue
/// which file was at fault.
const STUB_PREFIX: &str = "This is a placeholder staged by";

/// Separate bound for authenticated cleanup of an unpublished owned child.
const LATE_CHILD_SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

/// Budget for the launch-race and readiness phases.
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Delay between readiness polls.
const RECOVERY_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Longest single health probe, so a discovery file rewritten while a
/// probe is failing is read again well before the readiness budget ends.
const HEALTH_PROBE_WINDOW: Duration = Duration::from_millis(250);

/// Healthy-sidecar supervision cadence.
const SUPERVISION_INTERVAL: Duration = Duration::from_secs(5);

/// First delay after a failed re-resolution or relaunch.
const SUPERVISION_BASE_DELAY: Duration = Duration::from_millis(250);

/// Ceiling on repeated sidecar recovery attempts.
const SUPERVISION_MAX_DELAY: Duration = Duration::from_secs(30);

/// Maximum designed supervisor shutdown latency.
const SUPERVISOR_SHUTDOWN_BUDGET: Duration = Duration::from_secs(3);

/// What the boot decision concluded.
#[derive(Debug, PartialEq, Eq)]
enum GatewayPlan {
    /// A live gateway discovery file exists.
    Attach(GatewayDiscoveryFile),
    /// No live file exists and an installed Gateway can be launched.
    Launch(PathBuf),
    /// Explicit configuration is the only available endpoint.
    ConfigOnly,
    /// No attachment path exists.
    Fail,
}

/// The result of a launch election, retaining the spawned pid only for the
/// branch that actually created a child.
#[derive(Debug)]
enum RecoveryLaunch {
    /// A race winner had already published a live Gateway.
    Attached(GatewayDiscoveryFile),
    /// This process spawned a child and observed a gateway discovery file.
    Launched {
        child_pid: u32,
        file: GatewayDiscoveryFile,
    },
}

impl RecoveryLaunch {
    /// Validates the discovered file and authenticates child ownership by exact pid.
    fn authenticate(
        self,
        validate: impl FnOnce(GatewayDiscoveryFile) -> anyhow::Result<ValidatedConnection>,
    ) -> anyhow::Result<SidecarIdentity> {
        let (child_pid, file) = match self {
            Self::Attached(file) => (None, file),
            Self::Launched { child_pid, file } => (Some(child_pid), file),
        };
        let validated = validate(file)?;
        Ok(match child_pid {
            Some(child_pid) => RecoveryCandidate::authenticate(child_pid, validated),
            None => SidecarIdentity::Stable(validated),
        })
    }
}

/// A validated recovery process whose pid proves it is the child we spawned.
#[derive(Debug)]
pub(crate) struct RecoveryCandidate {
    child_pid: u32,
    validated: ValidatedConnection,
    published: bool,
}

impl RecoveryCandidate {
    /// Claims cleanup authority only when validation names the spawned pid.
    fn authenticate(child_pid: u32, validated: ValidatedConnection) -> SidecarIdentity {
        if validated.pid() != child_pid {
            return SidecarIdentity::Stable(validated);
        }
        SidecarIdentity::Candidate(Self {
            child_pid,
            validated,
            published: false,
        })
    }

    fn validated(&self) -> &ValidatedConnection {
        &self.validated
    }

    fn mark_published(&mut self) {
        self.published = true;
    }

    /// Shuts down the unpublished recovered child within the late-child
    /// budget.
    ///
    /// This is the blocking, error-reporting path; `Drop` only signals on
    /// a detached thread. The drop signal is disarmed either way: the
    /// caller receives the outcome, so a failed delivery is reported here
    /// rather than retried silently.
    fn shutdown(mut self) -> Result<(), ShutdownError> {
        if self.published {
            return Ok(());
        }
        debug_assert_eq!(self.child_pid, self.validated.pid());
        self.published = true;
        let deadline = Instant::now() + LATE_CHILD_SHUTDOWN_BUDGET;
        discovery::request_shutdown_before(&self.validated, deadline)
    }
}

impl Drop for RecoveryCandidate {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        debug_assert_eq!(self.child_pid, self.validated.pid());
        // Drop can neither block nor report: the bounded authenticated
        // request runs on a detached thread, so a missed explicit
        // `shutdown()` still signals the unpublished gateway process.
        let validated = self.validated.clone();
        let signalled = thread::Builder::new()
            .name("gateway-late-child-shutdown".to_owned())
            .spawn(move || {
                let deadline = Instant::now() + LATE_CHILD_SHUTDOWN_BUDGET;
                if let Err(error) = discovery::request_shutdown_before(&validated, deadline) {
                    // The detached signal has no error return channel, so
                    // diagnostics are the only place this cleanup failure
                    // can surface.
                    eprintln!("could not shut down an unpublished recovered gateway: {error}");
                }
            });
        if let Err(error) = signalled {
            eprintln!("could not signal an unpublished recovered gateway: {error}");
        }
    }
}

/// A validated local sidecar Gateway identity, distinguishing a child we
/// launched (which owns unpublished cleanup until disarmed) from an attached
/// sidecar.
#[derive(Debug)]
pub(crate) enum SidecarIdentity {
    /// A local sidecar Gateway this process did not launch (or no longer owns).
    Stable(ValidatedConnection),
    /// A child launched by this process that owns unpublished cleanup.
    Candidate(RecoveryCandidate),
}

impl SidecarIdentity {
    fn validated(&self) -> &ValidatedConnection {
        match self {
            Self::Stable(validated) => validated,
            Self::Candidate(candidate) => candidate.validated(),
        }
    }
}

/// One sidecar liveness observation.
enum SupervisionProbe<Identity> {
    /// Another process already published a live replacement.
    Replacement(Identity),
    /// No live local Gateway is currently discoverable.
    Missing,
}

/// A validated identity retained across supervision classifications.
trait SupervisedGatewayIdentity {
    /// Whether both values prove the same process boot.
    fn same_boot(&self, other: &Self) -> bool;

    /// Disarms cleanup after this identity becomes authoritative.
    fn publication_succeeded(&mut self) {}

    /// Shuts down an unpublished owned child through the explicit,
    /// error-reporting path. Identities that own no child do nothing.
    fn shutdown_unpublished(self)
    where
        Self: Sized,
    {
    }
}

impl SupervisedGatewayIdentity for SidecarIdentity {
    fn same_boot(&self, other: &Self) -> bool {
        self.validated().same_boot(other.validated())
    }

    fn publication_succeeded(&mut self) {
        if let Self::Candidate(candidate) = self {
            candidate.mark_published();
        }
    }

    fn shutdown_unpublished(self) {
        if let Self::Candidate(candidate) = self
            && let Err(error) = candidate.shutdown()
        {
            eprintln!("could not shut down an unpublished recovered gateway: {error}");
        }
    }
}

/// The readiness wait's only source of time.
trait WaitClock {
    /// The current instant.
    fn now(&self) -> Instant;

    /// Pauses for `delay`, returning `true` when `cancellation` fires first.
    fn pause(&self, delay: Duration, cancellation: &CancellationToken) -> bool;
}

/// The monotonic clock and the token's own timed wait.
struct SystemClock;

impl WaitClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&self, delay: Duration, cancellation: &CancellationToken) -> bool {
        cancellation.wait_timeout(delay)
    }
}

/// A one-shot latch shared between the supervisor and its stop/completion
/// waiters.
#[derive(Clone, Debug, Default)]
struct Signal {
    state: Arc<SignalState>,
}

#[derive(Debug, Default)]
struct SignalState {
    set: Mutex<bool>,
    wake: Condvar,
}

impl Signal {
    fn lock(&self) -> MutexGuard<'_, bool> {
        self.state
            .set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn signal(&self) {
        let mut set = self.lock();
        *set = true;
        self.state.wake.notify_all();
        drop(set);
    }

    fn wait(&self) {
        let set = self.lock();
        drop(
            self.state
                .wake
                .wait_while(set, |set| !*set)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    fn wait_until(&self, deadline: Instant) -> bool {
        let mut set = self.lock();
        loop {
            if *set {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (next, timeout) = self
                .state
                .wake
                .wait_timeout(set, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            set = next;
            if timeout.timed_out() && !*set {
                return false;
            }
        }
    }

    fn guard(&self) -> SignalGuard {
        SignalGuard(self.clone())
    }
}

struct SignalGuard(Signal);

impl Drop for SignalGuard {
    fn drop(&mut self) {
        self.0.signal();
    }
}

/// The running local-sidecar supervisor.
#[derive(Debug)]
pub(crate) struct GatewaySupervisor {
    stop: Signal,
    completion: Signal,
    stop_bridge_completion: Signal,
    thread: Option<JoinHandle<()>>,
    stop_bridge: Option<JoinHandle<()>>,
    publication: Option<GatewayUpdater>,
    shutdown_budget: Duration,
}

/// How bounded supervisor shutdown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SupervisorShutdown {
    /// The worker completed and joined normally.
    Joined,
    /// The worker completed but panicked.
    Panicked,
    /// The deadline elapsed, so the worker handle was detached.
    Detached,
}

impl GatewaySupervisor {
    fn spawn_with_publication(
        publication: GatewayUpdater,
        supervise: impl FnOnce(CancellationToken) + Send + 'static,
    ) -> anyhow::Result<Self> {
        Self::spawn_inner(Some(publication), SUPERVISOR_SHUTDOWN_BUDGET, supervise)
    }

    fn spawn_inner(
        publication: Option<GatewayUpdater>,
        shutdown_budget: Duration,
        supervise: impl FnOnce(CancellationToken) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let cancellation = CancellationToken::new();
        let stop = Signal::default();
        let worker_stop = stop.clone();
        let completion = Signal::default();
        let worker_completion = completion.clone();
        let stop_bridge_completion = Signal::default();
        let bridge_completion = stop_bridge_completion.clone();
        let bridge_cancellation = cancellation.clone();
        let stop_bridge = thread::Builder::new()
            .name("gateway-supervisor-stop".to_owned())
            .spawn(move || {
                let _completion = bridge_completion.guard();
                worker_stop.wait();
                bridge_cancellation.cancel();
            })
            .context("spawn the gateway supervisor stop bridge")?;
        let thread = match thread::Builder::new()
            .name("gateway-supervisor".to_owned())
            .spawn(move || {
                let _completion = worker_completion.guard();
                supervise(cancellation);
            }) {
            Ok(thread) => thread,
            Err(source) => {
                stop.signal();
                let error = anyhow::Error::new(source).context("spawn the gateway supervisor");
                return match stop_bridge.join() {
                    Ok(()) => Err(error),
                    Err(_) => Err(error.context(
                        "the gateway supervisor stop bridge panicked during spawn rollback",
                    )),
                };
            }
        };
        Ok(Self {
            stop,
            completion,
            stop_bridge_completion,
            thread: Some(thread),
            stop_bridge: Some(stop_bridge),
            publication,
            shutdown_budget,
        })
    }

    fn begin_stop(&mut self) -> (Option<JoinHandle<()>>, Option<JoinHandle<()>>) {
        if let Some(publication) = self.publication.as_ref() {
            publication.close_publication();
        }
        self.stop.signal();
        (self.thread.take(), self.stop_bridge.take())
    }

    /// Revokes publication, requests stop, and waits at most one deadline.
    ///
    /// This is the blocking, outcome-reporting path; `Drop` only signals
    /// and detaches.
    pub(crate) fn shutdown(mut self) -> SupervisorShutdown {
        let deadline = Instant::now() + self.shutdown_budget;
        let (Some(thread), Some(stop_bridge)) = self.begin_stop() else {
            return SupervisorShutdown::Joined;
        };
        if !self.completion.wait_until(deadline)
            || !self.stop_bridge_completion.wait_until(deadline)
        {
            drop(thread);
            drop(stop_bridge);
            return SupervisorShutdown::Detached;
        }
        match (thread.join(), stop_bridge.join()) {
            (Ok(()), Ok(())) => SupervisorShutdown::Joined,
            (Err(_), _) | (_, Err(_)) => SupervisorShutdown::Panicked,
        }
    }
}

impl Drop for GatewaySupervisor {
    fn drop(&mut self) {
        // `shutdown()` is the bounded, outcome-reporting path. Drop can
        // neither wait nor report, so it revokes publication, signals the
        // stop, and detaches both threads; the worker captures only owned
        // state, so a detached thread finishes on its own.
        let _ = self.begin_stop();
    }
}

/// Connects the Gateway for boot, returning `Some` for a local sidecar and
/// `None` for an explicitly configured LAN Gateway.
///
/// # Errors
/// Returns an error when no attachment path exists or launch fails.
pub(crate) fn ensure_gateway(config: &Config) -> anyhow::Result<Option<SidecarIdentity>> {
    let installed = installed_gateway()?;
    let explicit = !config.gateway.base_url.is_empty();
    let Some(run_dir) = discovery::default_run_dir() else {
        return if explicit {
            Ok(None)
        } else {
            Err(no_gateway_error())
        };
    };
    match plan_gateway(&run_dir, installed, explicit, discovery::resolve) {
        GatewayPlan::Attach(file) => ValidatedConnection::validate(file)
            .map(|validated| Some(SidecarIdentity::Stable(validated)))
            .context("validate the selected gateway process identity"),
        GatewayPlan::ConfigOnly => Ok(None),
        GatewayPlan::Fail => Err(no_gateway_error()),
        GatewayPlan::Launch(exe) => {
            if sibling_is_placeholder(&exe) {
                return Err(placeholder_gateway_error(&exe));
            }
            let recovery = launch_and_attach_cancellable(&run_dir, &exe, &CancellationToken::new())
                .context("launch the sidecar gateway")?;
            recovery
                .authenticate(|file| {
                    ValidatedConnection::validate(file)
                        .context("validate the launched gateway process identity")
                })
                .context("launch the sidecar gateway")
                .map(Some)
        }
    }
}

/// Reconciles the desktop app's boot candidate with the identity the server
/// actually published, disarming launched-child cleanup only for an exact
/// match.
pub(crate) fn reconcile_publication(
    sidecar: Option<SidecarIdentity>,
    published: Option<&ValidatedConnection>,
) -> Option<SidecarIdentity> {
    match (sidecar, published) {
        (Some(SidecarIdentity::Candidate(mut candidate)), Some(published))
            if candidate.validated().same_boot(published) =>
        {
            candidate.mark_published();
            Some(SidecarIdentity::Candidate(candidate))
        }
        (_, Some(published)) => Some(SidecarIdentity::Stable(published.clone())),
        (_, None) => None,
    }
}

/// Starts runtime supervision only for a gateway discovery file sidecar.
///
/// # Errors
/// Returns an error when the supervisor cannot locate its runtime paths or
/// spawn its owned thread.
pub(crate) fn supervise(
    sidecar: Option<&SidecarIdentity>,
    updater: GatewayUpdater,
) -> anyhow::Result<Option<GatewaySupervisor>> {
    let Some(initial) = sidecar.map(|identity| identity.validated().clone()) else {
        return Ok(None);
    };
    let run_dir = discovery::default_run_dir().context("locate the sidecar run directory")?;
    let sibling = installed_gateway()?;
    let supervisor_publication = updater.clone();
    GatewaySupervisor::spawn_with_publication(supervisor_publication, move |cancellation| {
        run_supervision(
            SidecarIdentity::Stable(initial),
            |_, cancellation| match discovery::resolve_cancellable(&run_dir, cancellation) {
                Ok(Resolution::Attach(file)) => {
                    match ValidatedConnection::validate_cancellable(file, cancellation) {
                        Ok(identity) => {
                            SupervisionProbe::Replacement(SidecarIdentity::Stable(identity))
                        }
                        Err(error) => {
                            eprintln!("could not retain the replacement gateway identity: {error}");
                            SupervisionProbe::Missing
                        }
                    }
                }
                Ok(_) | Err(SidecarError::Canceled) => SupervisionProbe::Missing,
                Err(error) => {
                    eprintln!("could not re-resolve the local gateway: {error}");
                    SupervisionProbe::Missing
                }
            },
            |cancellation| {
                let exe = sibling.as_deref().context(
                    "the local gateway disappeared and no gateway executable is installed",
                )?;
                let recovery = launch_and_attach_cancellable(&run_dir, exe, cancellation)?;
                validate_recovery(recovery, cancellation)
            },
            |identity, cancellation| {
                if cancellation.is_canceled() {
                    anyhow::bail!("gateway publication was canceled");
                }
                if updater.publication_closed() {
                    anyhow::bail!("gateway publication is closed");
                }
                if updater
                    .replace_sidecar_cancellable(identity.validated(), cancellation)
                    .context("publish the replacement gateway endpoint")?
                {
                    Ok(())
                } else {
                    anyhow::bail!("gateway publication was canceled")
                }
            },
            |delay, cancellation| cancellation.wait_timeout(delay),
            &cancellation,
        );
    })
    .map(Some)
}

/// Chooses attach, launch, configured fallback, or failure.
fn plan_gateway(
    run_dir: &Path,
    installed: Option<PathBuf>,
    explicit_config: bool,
    resolve: fn(&Path) -> Result<Resolution, SidecarError>,
) -> GatewayPlan {
    match resolve(run_dir) {
        Ok(Resolution::Attach(file)) => return GatewayPlan::Attach(file),
        Ok(_) => {}
        Err(error) => {
            eprintln!("could not resolve the gateway discovery file: {error}");
        }
    }
    match installed {
        Some(exe) => GatewayPlan::Launch(exe),
        None if explicit_config => GatewayPlan::ConfigOnly,
        None => GatewayPlan::Fail,
    }
}

/// Locates the installed Gateway for the running Workshop: beside it on
/// Windows and in development, as the sibling `Runvil Gateway.app` on
/// macOS, and beside `Runvil.AppImage` on Linux, where Workshop runs from
/// the AppImage's mount.
///
/// # Errors
/// Returns an error when the executable path cannot be read.
fn installed_gateway() -> anyhow::Result<Option<PathBuf>> {
    let exe = env::current_exe().context("locate the executable")?;
    let appimage = discovery::running_appimage(
        &exe,
        env::var_os("APPIMAGE").as_deref(),
        env::var_os("APPDIR").as_deref(),
    );
    Ok(discovery::installed_gateway(&exe, appimage.as_deref()))
}

/// Whether the installed Gateway is a compile-only stub rather than an
/// executable. A real Gateway starts with `MZ` on Windows and something
/// other than this text everywhere else, so a byte-prefix compare is the
/// whole test.
fn sibling_is_placeholder(exe: &Path) -> bool {
    let Ok(mut file) = File::open(exe) else {
        return false;
    };
    let mut prefix = [0_u8; STUB_PREFIX.len()];
    let Ok(read) = file.read(&mut prefix) else {
        return false;
    };
    &prefix[..read] == STUB_PREFIX.as_bytes()
}

/// The failure for a stub sidecar, naming the file and the one command that
/// replaces it with a runnable Gateway.
fn placeholder_gateway_error(exe: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "the gateway beside this program is a compile-only stub, not an executable: {}; \
         run `node tools/fetch-gateway-sidecar.mjs` from the repository root to stage the \
         pinned Gateway release, then rebuild",
        exe.display()
    )
}

/// Builds the loud boot failure naming both supported remedies.
fn no_gateway_error() -> anyhow::Error {
    anyhow::anyhow!(
        "no gateway configured or running; install the Gateway component, which \
         puts runvil-gateway where Workshop looks for it (in a development tree, \
         build with `cargo workshop`, which places it beside Workshop), or set \
         gateway.base_url and gateway.api_key in workshop.toml to attach to \
         a gateway over the network"
    )
}

#[cfg(windows)]
fn spawn_detached_windows_with<T, Spawn>(mut spawn: Spawn) -> io::Result<T>
where
    Spawn: FnMut(u32) -> io::Result<T>,
{
    match spawn(WINDOWS_BREAKAWAY_CREATION_FLAGS) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // Hosted runners can forbid breakaway from their job object.
            // https://github.com/actions/runner/issues/595
            spawn(WINDOWS_DETACHED_CREATION_FLAGS)
        }
        result => result,
    }
}

fn detached_command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Spawns the Gateway detached from the desktop app's lifetime. The reaper
/// thread records the child's exit status in `exit`, so a launch wait can
/// stop as soon as the child dies instead of running out its budget.
fn spawn_detached(exe: &Path, exit: Arc<OnceLock<ExitStatus>>) -> io::Result<u32> {
    #[cfg(windows)]
    let mut child =
        spawn_detached_windows_with(|flags| detached_command(exe).creation_flags(flags).spawn())?;
    #[cfg(unix)]
    let mut child = {
        let mut command = detached_command(exe);
        command.process_group(0);
        command.spawn()?
    };
    #[cfg(not(any(windows, unix)))]
    let mut child = detached_command(exe).spawn()?;
    let child_pid = child.id();
    if let Err(error) = thread::Builder::new().spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = exit.set(status);
        }
    }) {
        eprintln!("could not spawn the gateway reaper thread; the child goes unreaped: {error}");
    }
    Ok(child_pid)
}

/// Settles and performs a cancellable launch. Boot passes a token that is
/// never canceled.
fn launch_and_attach_cancellable(
    run_dir: &Path,
    exe: &Path,
    cancellation: &CancellationToken,
) -> anyhow::Result<RecoveryLaunch> {
    let exit = Arc::new(OnceLock::new());
    launch_and_attach_cancellable_with(
        run_dir,
        exe,
        cancellation,
        discovery::launch_or_attach_cancellable,
        |exe, _| spawn_detached(exe, Arc::clone(&exit)),
        |run_dir, timeout, cancellation| {
            wait_for_launched_file_cancellable_with(
                run_dir,
                timeout,
                cancellation,
                &SystemClock,
                discovery::wait_for_health_cancellable,
                discovery::resolve_cancellable,
                || exit.get().copied(),
            )
        },
    )
}

/// Launch with each blocking phase injected.
fn launch_and_attach_cancellable_with<Settle, Spawn, Wait>(
    run_dir: &Path,
    exe: &Path,
    cancellation: &CancellationToken,
    settle: Settle,
    spawn: Spawn,
    wait: Wait,
) -> anyhow::Result<RecoveryLaunch>
where
    Settle: FnOnce(&Path, Duration, &CancellationToken) -> Result<LaunchDecision, SidecarError>,
    Spawn: FnOnce(&Path, &CancellationToken) -> io::Result<u32>,
    Wait: FnOnce(&Path, Duration, &CancellationToken) -> anyhow::Result<GatewayDiscoveryFile>,
{
    match settle(run_dir, RECOVERY_TIMEOUT, cancellation)
        .context("settle the gateway launch race")?
    {
        LaunchDecision::Attach(file) => {
            if cancellation.is_canceled() {
                anyhow::bail!("gateway attachment was canceled");
            }
            Ok(RecoveryLaunch::Attached(file))
        }
        LaunchDecision::Launch(lock) => {
            let child_pid = cancellation
                .run_if_active(|| {
                    if cancellation.is_canceled() {
                        anyhow::bail!("gateway launch was canceled");
                    }
                    spawn(exe, cancellation).with_context(|| format!("spawn {}", exe.display()))
                })
                .ok_or_else(|| anyhow::anyhow!("gateway launch was canceled"))??;
            let file = wait(run_dir, RECOVERY_TIMEOUT, cancellation)?;
            drop(lock);
            Ok(RecoveryLaunch::Launched { child_pid, file })
        }
        decision => anyhow::bail!("an unknown launch decision: {decision:?}"),
    }
}

/// Readiness wait with time, health, validation, and the launched child's
/// exit status injected. A failed probe does not end the wait; the budget
/// does, reporting the last probe error. A child that has exited ends the
/// wait at once when no discovery file exists, naming the gateway log.
fn wait_for_launched_file_cancellable_with<Clock, Health, Resolve, Exited>(
    run_dir: &Path,
    timeout: Duration,
    cancellation: &CancellationToken,
    clock: &Clock,
    mut health: Health,
    mut resolve: Resolve,
    mut exited: Exited,
) -> anyhow::Result<GatewayDiscoveryFile>
where
    Clock: WaitClock,
    Health: FnMut(&str, Duration, &CancellationToken) -> Result<(), HealthError>,
    Resolve: FnMut(&Path, &CancellationToken) -> Result<Resolution, SidecarError>,
    Exited: FnMut() -> Option<ExitStatus>,
{
    let canceled = || anyhow::anyhow!("the launched gateway wait was canceled");
    let ensure_active = || {
        if cancellation.is_canceled() {
            Err(canceled())
        } else {
            Ok(())
        }
    };
    let deadline = clock.now() + timeout;
    let mut last_probe_error = None;
    loop {
        ensure_active()?;
        // Sampled before the read: a launched gateway that hands off to a
        // running owner exits only after the owner publishes, so the read
        // below sees the owner's file.
        let exit = exited();
        if let Ok(Some(file)) = GatewayDiscoveryFile::read(run_dir) {
            let remaining = deadline.saturating_duration_since(clock.now());
            let url = format!("http://127.0.0.1:{}", file.port);
            match health(&url, remaining.min(HEALTH_PROBE_WINDOW), cancellation) {
                Ok(()) => {
                    ensure_active()?;
                    match resolve(run_dir, cancellation) {
                        Ok(Resolution::Attach(validated)) => {
                            ensure_active()?;
                            return Ok(validated);
                        }
                        Err(SidecarError::Canceled) => return Err(canceled()),
                        Ok(Resolution::Stale(reason)) => {
                            last_probe_error =
                                Some(anyhow::Error::new(reason).context(
                                    "the launched gateway discovery file failed validation",
                                ));
                        }
                        Err(error) => {
                            last_probe_error = Some(
                                anyhow::Error::new(error)
                                    .context("resolve the launched gateway discovery file"),
                            );
                        }
                        Ok(_) => {}
                    }
                }
                Err(HealthError::Canceled) => {
                    return Err(canceled());
                }
                Err(error) => {
                    last_probe_error = Some(
                        anyhow::Error::new(error)
                            .context("the launched gateway did not answer its health probe"),
                    );
                }
            }
        } else if let Some(status) = exit {
            let state_dir = run_dir.parent().unwrap_or(run_dir);
            anyhow::bail!(
                "the launched gateway exited ({status}) without writing a gateway discovery \
                 file; see the gateway log at {}",
                discovery::gateway_log_path(state_dir).display()
            );
        }
        ensure_active()?;
        if clock.now() >= deadline {
            let failure = format!(
                "the launched gateway wrote no validated gateway discovery file within {timeout:?}"
            );
            return Err(match last_probe_error {
                Some(error) => error.context(failure),
                None => anyhow::anyhow!(failure),
            });
        }
        if clock.pause(RECOVERY_POLL_INTERVAL, cancellation) {
            return Err(canceled());
        }
    }
}

/// Validates a recovery result and authenticates child ownership by exact pid.
fn validate_recovery(
    recovery: RecoveryLaunch,
    cancellation: &CancellationToken,
) -> anyhow::Result<SidecarIdentity> {
    recovery.authenticate(|file| {
        ValidatedConnection::validate_cancellable(file, cancellation)
            .context("retain the recovered gateway identity")
    })
}

/// Runs the supervision state machine with I/O injected for tests.
fn run_supervision<Identity, Probe, Recover, Publish, Wait, Error>(
    mut current: Identity,
    mut probe: Probe,
    mut recover: Recover,
    mut publish: Publish,
    mut wait: Wait,
    cancellation: &CancellationToken,
) where
    Identity: SupervisedGatewayIdentity,
    Probe: FnMut(&Identity, &CancellationToken) -> SupervisionProbe<Identity>,
    Recover: FnMut(&CancellationToken) -> Result<Identity, Error>,
    Publish: FnMut(&Identity, &CancellationToken) -> Result<(), Error>,
    Wait: FnMut(Duration, &CancellationToken) -> bool,
    Error: fmt::Display,
{
    let mut retry_delay = SUPERVISION_BASE_DELAY;
    loop {
        if cancellation.is_canceled() {
            return;
        }
        let observation = probe(&current, cancellation);
        if cancellation.is_canceled() {
            return;
        }
        let candidate = match observation {
            SupervisionProbe::Replacement(identity) if identity.same_boot(&current) => {
                retry_delay = SUPERVISION_BASE_DELAY;
                if wait(SUPERVISION_INTERVAL, cancellation) {
                    return;
                }
                continue;
            }
            SupervisionProbe::Replacement(identity) => Some(identity),
            SupervisionProbe::Missing => match recover(cancellation) {
                Ok(_) if cancellation.is_canceled() => return,
                Ok(identity) => Some(identity),
                Err(error) => {
                    eprintln!("could not recover the local gateway: {error}");
                    None
                }
            },
        };
        if let Some(mut identity) = candidate {
            match publish(&identity, cancellation) {
                Ok(()) => {
                    identity.publication_succeeded();
                    if cancellation.is_canceled() {
                        return;
                    }
                    current = identity;
                    retry_delay = SUPERVISION_BASE_DELAY;
                    continue;
                }
                Err(error) => {
                    eprintln!("could not publish a replacement local gateway: {error}");
                    // A recovered child this process launched stays
                    // unpublished, so it is shut down through the
                    // explicit, error-reporting path.
                    identity.shutdown_unpublished();
                }
            }
        }
        if cancellation.is_canceled() || wait(retry_delay, cancellation) {
            return;
        }
        retry_delay = retry_delay.saturating_mul(2).min(SUPERVISION_MAX_DELAY);
    }
}

#[cfg(test)]
mod tests;
