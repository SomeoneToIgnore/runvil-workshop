//! In-process serving: the workshop server on a dedicated thread.
//!
//! [`spawn`] builds the shared state, binds the listener, and serves on its
//! own thread with its own tokio runtime, so an embedding binary (the
//! desktop app) keeps its main thread. The call blocks until the listener
//! is bound - that bind is the readiness signal - and the returned
//! [`ServerHandle`] holds the base URL and a graceful-shutdown switch. The
//! stop side is bounded: a watchdog gives in-flight connections a grace
//! window to drain and then tears the runtime down anyway, and a stopped
//! barrier reports [`Termination`] back through [`ServerHandle::shutdown`],
//! so a held socket can never park the embedding binary.

use std::io;
use std::net::SocketAddr;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::runtime;
use tokio::sync::oneshot;
use workshop_gateway::discovery::ValidatedConnection;
use workshop_gateway::{GatewayUpdater, ResolvedGateway};
use workshop_support::Config;

use crate::app::{StateError, router, state_with_gateway};

/// How long a signaled shutdown waits for in-flight connections to drain
/// before the watchdog abandons the graceful path. axum's drain waits on
/// every connection it still tracks - a request wedged mid-body never
/// drains - so this bound keeps one stuck client from parking the embedding
/// binary's join forever. (Held WebSockets detach from the drain at upgrade.)
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// How long either ending waits for the runtime to tear down. Canceled
/// async tasks collapse at their next yield, but a wedged blocking task
/// would otherwise hold the runtime's drop - and with it the embedding
/// binary's join - open indefinitely.
const RUNTIME_TEARDOWN: Duration = Duration::from_secs(1);

/// How a [`ServerHandle::shutdown`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Termination {
    /// Every in-flight connection drained within the grace window.
    Graceful,
    /// The grace window lapsed with connections still held open, and the
    /// runtime was torn down anyway.
    Forced,
}

/// A running workshop server on its own thread.
///
/// Dropping the handle without calling [`ServerHandle::shutdown`] still
/// signals the server to stop, but does not wait for it.
#[derive(Debug)]
pub struct ServerHandle {
    url: String,
    gateway: GatewayUpdater,
    initial_gateway_identity: Option<ValidatedConnection>,
    shutdown: Option<oneshot::Sender<()>>,
    stopped: mpsc::Receiver<Termination>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl ServerHandle {
    /// Returns the base URL the server is listening on, for example
    /// `http://127.0.0.1:7910`.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns the restricted local-Gateway handle used by an embedding
    /// desktop app to replace a sidecar atomically and request shutdown from
    /// the current validated generation.
    #[must_use]
    pub fn gateway_updater(&self) -> GatewayUpdater {
        self.gateway.clone()
    }

    /// Returns the validated local Gateway identity initially published into
    /// server state, or `None` when explicit configuration won resolution.
    #[must_use]
    pub fn initial_gateway_identity(&self) -> Option<&ValidatedConnection> {
        self.initial_gateway_identity.as_ref()
    }

    /// Signals shutdown and waits for the server thread to finish,
    /// reporting how the stop ended.
    ///
    /// The wait is bounded by the server's own watchdog: in-flight
    /// connections get a grace window to drain, and when one outlasts it
    /// (a request wedged mid-body), the runtime is torn down anyway and
    /// the stop reports [`Termination::Forced`].
    ///
    /// # Errors
    /// Returns `std::io::Error` if the server stopped with an error or the
    /// server thread panicked.
    pub fn shutdown(mut self) -> io::Result<Termination> {
        self.gateway.close_publication();
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let stopped = self.stopped.recv();
        self.join_inner()?;
        // The barrier is sent on every post-readiness path, so a missing
        // report means the thread died without running its teardown.
        stopped.map_err(|_| io::Error::other("the server thread stopped without reporting"))
    }

    /// Waits for the server thread to finish on its own, without signaling
    /// shutdown.
    ///
    /// # Errors
    /// Returns `std::io::Error` if the server stopped with an error or the
    /// server thread panicked.
    pub fn join(mut self) -> io::Result<()> {
        self.join_inner()
    }

    fn join_inner(&mut self) -> io::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        match thread.join() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("workshop server thread panicked")),
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.gateway.close_publication();
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

/// A failure to start the in-process workshop server: rich, init-only, and
/// never sent over the wire, so `#[from]` conveniences are welcome here.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SpawnError {
    /// The gateway endpoint could not be resolved, or the shared state
    /// could not be built.
    #[non_exhaustive]
    #[error("build shared state")]
    State(#[from] StateError),

    /// An I/O failure: the bind address is not loopback, the listener
    /// bind failed, the bound address could not be read, or the server
    /// thread could not be spawned.
    #[non_exhaustive]
    #[error("start workshop server")]
    Io(#[from] io::Error),
}

/// Spawns the workshop server on a dedicated thread and blocks until the
/// listener is bound.
///
/// The bound listener is the readiness signal: when this returns `Ok`, the
/// server is accepting connections at [`ServerHandle::url`].
///
/// # Errors
/// Returns [`SpawnError::State`] if the gateway endpoint cannot be
/// resolved (no live gateway discovery file and no explicit `[gateway]` config)
/// or the shared state cannot be built, and [`SpawnError::Io`] if the
/// bind address is not loopback, the bind fails, or the server thread
/// cannot be spawned.
pub fn spawn(config: Config) -> Result<ServerHandle, SpawnError> {
    spawn_inner(config, None, SHUTDOWN_GRACE)
}

#[cfg(feature = "test-fixtures")]
pub(crate) fn spawn_resolved(config: Config) -> Result<ServerHandle, SpawnError> {
    let gateway = ResolvedGateway::from_config(&config.gateway);
    spawn_inner(config, Some(gateway), SHUTDOWN_GRACE)
}

fn spawn_inner(
    config: Config,
    gateway: Option<ResolvedGateway>,
    grace: Duration,
) -> Result<ServerHandle, SpawnError> {
    // Composing state sweeps the state directory and reopening follows
    // the workspace pointer, so a refused address must fail before either.
    // `loopback_address` names the address in its message already.
    loopback_address(&config.server.bind).map_err(SpawnError::Io)?;
    // Discovery runs before the server thread starts: a resolution
    // failure is the plain no-gateway error, never a bind-then-fail.
    let gateway = match gateway {
        Some(gateway) => gateway,
        None => workshop_gateway::resolve(&config.gateway).map_err(StateError::Resolution)?,
    };
    let initial_gateway_identity = gateway.identity().cloned();
    let (ready_tx, ready_rx) = mpsc::channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("workshop-server".to_string())
        .spawn(move || {
            // The server thread's body: build a runtime, build state, bind, reopen
            // the last workspace, signal readiness through `ready_tx`, then serve
            // until `shutdown_rx` resolves. Startup failures report through
            // `ready_tx`; only serving failures become the thread's return value.
            let runtime = match runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(SpawnError::Io(error)));
                    return Ok(());
                }
            };
            let (outcome, result) = runtime.block_on(async move {
                let state = match state_with_gateway(&config, &gateway) {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = ready_tx.send(Err(SpawnError::State(error)));
                        return (Termination::Graceful, Ok(()));
                    }
                };
                let listener = match reuse_bind(&config.server.bind) {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = ready_tx.send(Err(SpawnError::Io(error)));
                        return (Termination::Graceful, Ok(()));
                    }
                };
                let address = match listener.local_addr() {
                    Ok(address) => address,
                    Err(error) => return (Termination::Graceful, Err(error)),
                };
                // The last-used workspace is restored after the bind, so a failed
                // bind never opens its file, and before readiness, so readiness
                // means the grants are already in place; a pointer that cannot be
                // followed starts ephemeral and never fails boot.
                state.reopen_last_workspace().await;
                let app = router(state.clone());
                let _ = ready_tx.send(Ok((format!("http://{address}"), state.gateway_updater())));
                // The subsystems' registered background tasks start with serving
                // and stop inside the same graceful-shutdown signal, so they
                // never outlive the server.
                let tasks: Vec<_> = state
                    .registry()
                    .tasks()
                    .iter()
                    .map(|task| task.spawn())
                    .collect();
                let (draining_tx, draining_rx) = oneshot::channel();
                let serve = async {
                    axum::serve(listener, app)
                        .with_graceful_shutdown(async move {
                            let _ = shutdown_rx.await;
                            // Arm the watchdog before draining the background
                            // tasks, so the grace window bounds the whole stop.
                            let _ = draining_tx.send(());
                            for task in tasks {
                                task.shutdown().await;
                            }
                        })
                        .await
                };
                // axum's graceful shutdown waits for every connection it still
                // tracks - a request wedged mid-body parks it, while WebSockets
                // detach at upgrade (both pinned by the shutdown tests); once the
                // window lapses the watchdog wins the select and the graceful
                // wait is abandoned with the serve future.
                let watchdog = async {
                    let _ = draining_rx.await;
                    tokio::time::sleep(grace).await;
                };
                let outcome = tokio::select! {
                    result = serve => (Termination::Graceful, result),
                    () = watchdog => (Termination::Forced, Ok(())),
                };
                state.close_gateway_publication();
                outcome
            });
            // The barrier reports before teardown: the embedding binary's join is
            // bounded by RUNTIME_TEARDOWN, not by what abandoned tasks still hold.
            let _ = stopped_tx.send(outcome);
            // A graceful serve-return is not quiescence: sessions that detached at
            // upgrade can still be running, so both endings take the bounded
            // teardown - canceled tasks collapse at their next yield, and a wedged
            // blocking task is abandoned so it cannot park the embedding binary.
            // Never `process::exit` here - this crate runs inside embedding binaries.
            runtime.shutdown_timeout(RUNTIME_TEARDOWN);
            result
        })
        .map_err(|e| {
            SpawnError::Io(io::Error::new(
                e.kind(),
                format!("spawn the workshop-server thread: {e}"),
            ))
        })?;
    match ready_rx.recv() {
        Ok(Ok((url, gateway))) => Ok(ServerHandle {
            url,
            gateway,
            initial_gateway_identity,
            shutdown: Some(shutdown_tx),
            stopped: stopped_rx,
            thread: Some(thread),
        }),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            let _ = thread.join();
            Err(SpawnError::Io(io::Error::other(
                "workshop server thread exited before binding",
            )))
        }
    }
}

/// Parses `address` as a socket address and refuses any that is not
/// loopback, with [`io::ErrorKind::InvalidInput`] either way.
fn loopback_address(address: &str) -> io::Result<SocketAddr> {
    let addr: SocketAddr = address.parse().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("parse bind address {address}: {e}"),
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to bind {addr}: the workshop server binds only to loopback"),
        ));
    }
    Ok(addr)
}

/// Binds a TCP listener with `SO_REUSEADDR` so a restart doesn't fail on
/// TIME_WAIT sockets from the previous instance.
fn reuse_bind(address: &str) -> io::Result<TcpListener> {
    // A second line of defense behind `spawn_inner`'s check: the socket
    // itself never binds a non-loopback address.
    let addr = loopback_address(address)?;
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

#[cfg(test)]
#[path = "serve-tests.rs"]
mod tests;
