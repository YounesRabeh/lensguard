use std::error::Error;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

use camera_core::MonitorEvent;
use camera_core::ObserverAvailability;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::backoff::BackoffPolicy;
use crate::observer::{ObserverError, ObserverEventSource};

/// Wakes a blocking observer read or a reconnect delay during shutdown.
#[derive(Default)]
pub struct BackendShutdown {
    state: Mutex<ShutdownState>,
    wake: Condvar,
}

#[derive(Default)]
struct ShutdownState {
    requested: bool,
    socket: Weak<UnixStream>,
}

impl BackendShutdown {
    fn state(&self) -> std::sync::MutexGuard<'_, ShutdownState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn request(&self) {
        let mut state = self.state();
        state.requested = true;
        if let Some(stream) = state.socket.upgrade() {
            let _ = stream.shutdown(std::net::Shutdown::Read);
        }
        self.wake.notify_all();
    }

    fn register(&self, stream: &Arc<UnixStream>) {
        self.state().socket = Arc::downgrade(stream);
    }

    fn wait(&self, delay: Duration) -> bool {
        self.wake
            .wait_timeout_while(self.state(), delay, |state| !state.requested)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .requested
    }
}

const MAX_FAILURE_TEXT_CHARS: usize = 512;

/// Event source used by the blocking backend supervisor.
pub trait BackendSource: Send {
    type Error: Error + Send + Sync + 'static;

    fn register_shutdown(&self, _shutdown: &BackendShutdown) {}

    /// Wait for one message, which may produce no visible change.
    ///
    /// # Errors
    ///
    /// Returns the backend-specific observation failure.
    fn next_event(&mut self) -> Result<Option<MonitorEvent>, Self::Error>;
}

impl BackendSource for ObserverEventSource {
    type Error = ObserverError;

    fn next_event(&mut self) -> Result<Option<MonitorEvent>, Self::Error> {
        self.receive(None)
    }

    fn register_shutdown(&self, shutdown: &BackendShutdown) {
        shutdown.register(self.socket());
    }
}

/// Factory boundary that permits retryable real and fake backend connections.
pub trait BackendFactory: Send + Sync + 'static {
    type Source: BackendSource;
    type Error: Error + Send + Sync + 'static;

    /// Establishes a fresh backend observation source.
    ///
    /// # Errors
    ///
    /// Returns the backend-specific connection or initialization failure.
    fn connect(&self) -> Result<Self::Source, Self::Error>;

    #[must_use]
    fn connected_event() -> Option<MonitorEvent> {
        Some(MonitorEvent::ObserverAvailabilityChanged {
            availability: ObserverAvailability::Available,
            detail: String::new(),
        })
    }

    fn unavailable_event(error: &Self::Error) -> MonitorEvent {
        MonitorEvent::ObserverAvailabilityChanged {
            availability: ObserverAvailability::ConnectionFailed,
            detail: bounded_failure_text(&error.to_string()),
        }
    }
}

/// Production direct-V4L2 observer factory.
#[derive(Clone, Copy, Debug, Default)]
pub struct ObserverBackendFactory;

impl BackendFactory for ObserverBackendFactory {
    type Source = ObserverEventSource;
    type Error = ObserverError;

    fn connect(&self) -> Result<Self::Source, Self::Error> {
        ObserverEventSource::connect()
    }

    fn connected_event() -> Option<MonitorEvent> {
        None
    }

    fn unavailable_event(error: &Self::Error) -> MonitorEvent {
        MonitorEvent::ObserverAvailabilityChanged {
            availability: error.availability(),
            detail: bounded_failure_text(&error.to_string()),
        }
    }
}

/// Terminal reason for the blocking backend supervisor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SupervisorExit {
    Shutdown,
    ConsumerClosed,
}

/// Connects, receives events, and reconnects a backend until cancellation or downstream shutdown.
///
/// This function is blocking and must run on a dedicated thread or `spawn_blocking` worker.
pub fn run_backend_supervisor<F>(
    factory: &F,
    events: &mpsc::Sender<MonitorEvent>,
    shutdown: &BackendShutdown,
    backoff: BackoffPolicy,
) -> SupervisorExit
where
    F: BackendFactory,
{
    let mut attempt = 0_u32;
    loop {
        if shutdown.state().requested {
            return SupervisorExit::Shutdown;
        }

        let mut source = match factory.connect() {
            Ok(source) => {
                source.register_shutdown(shutdown);
                info!("V4L2 observer connected");
                attempt = 0;
                if let Some(event) = F::connected_event() {
                    if !send(events, shutdown, event) {
                        return send_failure_exit(shutdown);
                    }
                }
                source
            }
            Err(error) => {
                let unavailable = F::unavailable_event(&error);
                let error = bounded_failure_text(&error.to_string());
                warn!(attempt, %error, "V4L2 observer unavailable; retrying");
                if !send(events, shutdown, unavailable) {
                    return send_failure_exit(shutdown);
                }
                let delay = backoff.delay(attempt);
                attempt = attempt.saturating_add(1);
                if shutdown.wait(delay) {
                    return SupervisorExit::Shutdown;
                }
                continue;
            }
        };

        loop {
            if shutdown.state().requested {
                return SupervisorExit::Shutdown;
            }
            match source.next_event() {
                Ok(Some(event)) => {
                    if !send(events, shutdown, event) {
                        return send_failure_exit(shutdown);
                    }
                }
                Ok(None) => {}
                Err(_) if shutdown.state().requested => return SupervisorExit::Shutdown,
                Err(error) => {
                    let error = bounded_failure_text(&error.to_string());
                    let reason = format!("V4L2 observer disconnected: {error}");
                    warn!(%error, "V4L2 observer disconnected; reconciling and retrying");
                    if !send(
                        events,
                        shutdown,
                        MonitorEvent::ObserverAvailabilityChanged {
                            availability: ObserverAvailability::BackendLost,
                            detail: reason,
                        },
                    ) {
                        return send_failure_exit(shutdown);
                    }
                    let delay = backoff.delay(attempt);
                    attempt = attempt.saturating_add(1);
                    if shutdown.wait(delay) {
                        return SupervisorExit::Shutdown;
                    }
                    break;
                }
            }
        }
    }
}

fn send_failure_exit(shutdown: &BackendShutdown) -> SupervisorExit {
    if shutdown.state().requested {
        SupervisorExit::Shutdown
    } else {
        SupervisorExit::ConsumerClosed
    }
}

fn bounded_failure_text(value: &str) -> String {
    value.chars().take(MAX_FAILURE_TEXT_CHARS).collect()
}

fn send(
    events: &mpsc::Sender<MonitorEvent>,
    shutdown: &BackendShutdown,
    event: MonitorEvent,
) -> bool {
    if shutdown.state().requested {
        return false;
    }
    if events.blocking_send(event).is_err() {
        debug!("application event consumer closed");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{MAX_FAILURE_TEXT_CHARS, bounded_failure_text};

    #[test]
    fn cancellation_interrupts_idle_socket_and_backoff() {
        use std::io::Read;
        let (reader, _writer) = super::UnixStream::pair().unwrap();
        let reader = super::Arc::new(reader);
        reader
            .set_read_timeout(Some(super::Duration::from_secs(2)))
            .unwrap();
        let shutdown = super::BackendShutdown::default();
        shutdown.register(&reader);
        let task = std::thread::spawn(move || (&*reader).read(&mut [0u8; 1]));
        shutdown.request();
        assert_eq!(task.join().unwrap().unwrap(), 0);
        assert!(shutdown.wait(super::Duration::from_secs(1)));
    }

    #[test]
    fn externally_supplied_failure_text_is_bounded_without_invalid_utf8() {
        let bounded = bounded_failure_text(&"📷".repeat(10_000));
        assert_eq!(bounded.chars().count(), MAX_FAILURE_TEXT_CHARS);
    }
}
