#![cfg(test)]
//! Shared test fixtures for `workshop-gateway` unit tests.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast};
use workshop_protocol::StatusBarUpdate;
use workshop_registry::{Push, Registration, Registry, StatusSink, StatusSinkAdapter};

/// Binds `app` on a free loopback port and returns its base URL.
pub(crate) async fn serve(app: axum::Router) -> String {
    let (addr, _handle) = workshop_support::fixtures::serve(app).await;
    format!("http://{addr}")
}

/// Binds a loopback stub that completes TCP handshakes and never answers,
/// modeling a gateway that is up but wedged. Returns its base URL and a
/// handle notified as the stub takes each connection.
pub(crate) async fn stalled_gateway() -> (String, Arc<Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled stub");
    let addr = listener.local_addr().expect("stalled stub address");
    let accepted = Arc::new(Notify::new());
    let notify = Arc::clone(&accepted);
    tokio::spawn(async move {
        // Sockets are held open and never answered until the test's
        // runtime tears the task down.
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
            notify.notify_one();
        }
    });
    (format!("http://{addr}"), accepted)
}

/// A recording status sink behind a [`Push`]: every frame pushed lands in
/// both the broadcast receiver (for pull-based tests) and the history buffer
/// (for polling tests).
pub(crate) struct StatusRecorder {
    pub(crate) push: Push,
    rx: broadcast::Receiver<StatusBarUpdate>,
    frames: Arc<Mutex<Vec<StatusBarUpdate>>>,
    _guard: Registration,
}

impl StatusRecorder {
    pub(crate) fn new() -> Self {
        let registry = Registry::new();
        let (tx, rx) = broadcast::channel(16);
        let frames: Arc<Mutex<Vec<StatusBarUpdate>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_frames = Arc::clone(&frames);
        let guard = registry.register_sink::<dyn StatusSink>(Arc::new(StatusSinkAdapter::new(
            move |update| {
                sink_frames
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(update.clone());
                let _ = tx.send(update);
            },
        )));
        Self {
            push: registry.push(),
            rx,
            frames,
            _guard: guard,
        }
    }

    pub(crate) fn try_recv(&mut self) -> Result<StatusBarUpdate, broadcast::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// The next status line within a generous deadline.
    pub(crate) async fn next_label(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
            .await
            .expect("a status update arrives within the deadline")
            .expect("the recording sink is open")
            .label
    }

    /// The `(label, busy)` of every frame pushed so far.
    pub(crate) fn pushed(&self) -> Vec<(String, bool)> {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|update| (update.label.clone(), update.busy))
            .collect()
    }

    /// Polls until `accept` holds over the pushed frames, within a
    /// generous deadline.
    pub(crate) async fn frames_where(
        &self,
        accept: impl Fn(&[(String, bool)]) -> bool,
    ) -> Vec<(String, bool)> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let pushed = self.pushed();
                if accept(&pushed) {
                    return pushed;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("matching frames arrive within the deadline")
    }
}
