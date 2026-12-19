//! Follows the engine's event stream so the container, image and volume
//! lists pick up changes made outside the app (CLI, Compose, restarts,
//! containers exiting) without a manual refresh.

use std::time::Duration;

use gpui_kit::{Context, Task};
use tokio::{sync::mpsc, task::JoinHandle};

use super::RuskerApp;

/// Bursts (Compose up/down, prune) settle into one refresh.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often a refresh held back by a running operation is retried.
const RETRY: Duration = Duration::from_millis(500);
/// Pause before resubscribing after the engine closed the stream.
const RESUBSCRIBE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct EngineEvents {
    task: Option<Task<()>>,
    /// The subscription loop is running (it ends once disconnected).
    active: bool,
}

/// Stops the engine-side stream with the app task, instead of leaving it
/// running until the next event finds the receiver gone.
struct AbortOnDrop(JoinHandle<Result<(), rusker_desktop::engine::EngineError>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl RuskerApp {
    /// Called after every successful snapshot. `reconnected` restarts the
    /// subscription, since the engine behind the connection may have changed.
    pub(super) fn ensure_engine_events(&mut self, reconnected: bool, cx: &mut Context<Self>) {
        if self.engine_events.active && !reconnected {
            return;
        }
        self.engine_events.active = true;
        // Replacing the task drops (and aborts) any earlier subscription.
        self.engine_events.task = Some(cx.spawn(async move |this, cx| {
            loop {
                // Resubscribe only while connected. A Resource Saver pause
                // keeps the stream open (dockerd is only stopped), so a new
                // subscription must not wake the engine either.
                let Ok(Some(engine)) = this.update(cx, |this, _| {
                    (this.connected && !this.resource_saver_active())
                        .then(|| this.engine.clone())
                        .flatten()
                }) else {
                    break;
                };
                let (sender, mut changes) = mpsc::unbounded_channel();
                let _stream = AbortOnDrop(engine.watch_events(sender));
                while changes.recv().await.is_some() {
                    cx.background_executor().timer(DEBOUNCE).await;
                    while changes.try_recv().is_ok() {}
                    loop {
                        let Ok(done) = this.update(cx, |this, cx| this.refresh_for_event(cx))
                        else {
                            return;
                        };
                        if done {
                            break;
                        }
                        cx.background_executor().timer(RETRY).await;
                    }
                }
                // The engine closed the stream: stopped, restarted or the
                // connection broke.
                cx.background_executor().timer(RESUBSCRIBE).await;
            }
            _ = this.update(cx, |this, _| this.engine_events.active = false);
        }));
    }

    /// Refreshes for an engine event. Returns `false` while an operation or
    /// engine transition blocks refreshing, so the caller retries; the
    /// operation's own snapshot may predate the event.
    fn refresh_for_event(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quitting {
            return true;
        }
        if self.busy.is_some() || (self.manages_engine() && self.engine_transition.is_some()) {
            return false;
        }
        self.refresh(cx);
        true
    }
}
