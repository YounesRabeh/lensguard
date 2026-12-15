use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use tokio::time::timeout;

use camera_core::{
    MAX_OBSERVER_MESSAGE_SIZE, OBSERVER_SCHEMA_VERSION, ObserverAvailability,
    ObserverClientMessage, ObserverMessage, SuppressionDiagnostics,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, Semaphore, broadcast, watch};

#[derive(Clone, Debug)]
pub struct RoutedMessage {
    pub user_id: Option<u32>,
    pub message: ObserverMessage,
}

#[derive(Default)]
pub struct UserDiagnostics {
    pub counters: SuppressionDiagnostics,
    pub unknown: std::collections::BTreeSet<super::CandidateKey>,
}

pub struct SharedStatus {
    pub active: RwLock<BTreeMap<super::CandidateKey, camera_core::DirectCaptureEvent>>,
    pub availability: RwLock<(ObserverAvailability, String)>,
    pub messages: broadcast::Sender<RoutedMessage>,
    pub diagnostics: RwLock<BTreeMap<u32, UserDiagnostics>>,
}

const MAX_CLIENTS: usize = 32;
const MAX_PER_USER: usize = 2;

#[derive(Default)]
struct Admission(BTreeMap<u32, watch::Sender<()>>);

impl Admission {
    fn revoke_missing(&mut self, users: &BTreeSet<u32>) {
        self.0.retain(|uid, _| *uid == 0 || users.contains(uid));
    }

    fn admit(&mut self, uid: u32, users: &BTreeSet<u32>) -> Option<watch::Receiver<()>> {
        if uid != 0 && !users.contains(&uid) {
            return None;
        }
        let grant = self.0.entry(uid).or_insert_with(|| watch::channel(()).0);
        (grant.receiver_count() < MAX_PER_USER).then(|| grant.subscribe())
    }
}

pub async fn serve(listener: UnixListener, shared: Arc<SharedStatus>) -> io::Result<()> {
    let permits = Arc::new(Semaphore::new(MAX_CLIENTS));
    let mut admission = Admission::default();
    let path = Path::new(super::SOCKET_PATH);
    let mut refresh = super::watch::Directory::new("/run/systemd/users", Duration::from_secs(2));
    let mut users = super::access::users()?;
    super::access::apply(path, &users)?;
    loop {
        let (stream, _) = tokio::select! {
            result = listener.accept() => result?,
            () = refresh.changed() => {
                let current = super::access::users()?;
                if current != users {
                    super::access::apply(path,&current)?;
                    admission.revoke_missing(&current);
                    users = current;
                }
                continue;
            }
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let Ok((user_id, process_id)) = authorize(&stream) else {
            continue;
        };
        let Some(mut grant) = admission.admit(user_id, &users) else {
            continue;
        };
        let Ok(peer) = super::process_fd(process_id) else {
            continue;
        };
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                _ = grant.changed() => {},
                _ = peer.readable() => {},
                result = serve_client(stream, shared, user_id, process_id) => {
                    if let Err(error) = result {
                        tracing::debug!(%error, "observer IPC client disconnected");
                    }
                }
            }
        });
    }
}

fn authorize(stream: &UnixStream) -> io::Result<(u32, u32)> {
    let credentials = stream.peer_cred()?;
    let user_id = credentials.uid();
    let process_id = credentials.pid().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC peer PID is unavailable",
        )
    })?;
    let process_id = u32::try_from(process_id)
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "IPC peer PID is invalid"))?;
    if !is_authorized_daemon(process_id, user_id) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC peer is not the installed LensGuard user daemon",
        ));
    }
    Ok((user_id, process_id))
}

async fn serve_client(
    mut stream: UnixStream,
    shared: Arc<SharedStatus>,
    user_id: u32,
    process_id: u32,
) -> io::Result<()> {
    let hello: ObserverClientMessage =
        timeout(Duration::from_secs(2), read_message(&mut stream)).await??;
    if !is_authorized_daemon(process_id, user_id) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !matches!(
        hello,
        ObserverClientMessage::Hello { schema_version: OBSERVER_SCHEMA_VERSION, ref service_version }
            if service_version == camera_core::VERSION
    ) {
        write_message(
            &mut stream,
            &ObserverMessage::Availability {
                availability: ObserverAvailability::VersionMismatch,
                detail: String::from("observer and user daemon versions do not match"),
            },
        )
        .await?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "observer version mismatch",
        ));
    }
    write_message(
        &mut stream,
        &ObserverMessage::Hello {
            schema_version: OBSERVER_SCHEMA_VERSION,
            observer_version: camera_core::VERSION.to_owned(),
        },
    )
    .await?;
    let (snapshot, mut messages) = shared.subscribe(user_id).await;
    for message in snapshot {
        write_message(&mut stream, &message).await?;
    }
    forward_updates(&mut stream, user_id, &mut messages).await
}

async fn forward_updates(
    stream: &mut UnixStream,
    user_id: u32,
    messages: &mut broadcast::Receiver<RoutedMessage>,
) -> io::Result<()> {
    // After hello the socket is one-way. Detect EOF even when cameras are idle.
    let mut byte = [0];
    loop {
        let routed = tokio::select! {
            read = stream.read(&mut byte) => {
                if read? == 0 { return Ok(()); }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected client data"));
            }
            result = messages.recv() => result.map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe,error))?,
        };
        if routed.user_id.is_none() || routed.user_id == Some(user_id) {
            write_message(stream, &routed.message).await?;
        }
    }
}

pub fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        let kind = if metadata.file_type().is_socket() {
            "an existing socket"
        } else {
            "a non-socket file"
        };
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("observer socket path is occupied by {kind}"),
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn is_authorized_daemon(process_id: u32, user_id: u32) -> bool {
    if !super::identity::matches_uid(process_id, user_id) {
        return false;
    }
    let Ok(executable) = std::fs::read_link(format!("/proc/{process_id}/exe")) else {
        return false;
    };
    let allowed = [
        Path::new("/usr/lib/lensguard/camera-monitor"),
        Path::new("/usr/libexec/lensguard/camera-monitor"),
    ];
    allowed.contains(&executable.as_path())
        && super::identity::matches_installed(process_id, &executable)
}

async fn read_message<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let length = usize::try_from(stream.read_u32().await?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid message length"))?;
    if length == 0 || length > MAX_OBSERVER_MESSAGE_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized observer message",
        ));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

async fn write_message<T: serde::Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_OBSERVER_MESSAGE_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized observer message",
        ));
    }
    timeout(Duration::from_secs(2), async {
        stream
            .write_u32(u32::try_from(payload.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "oversized observer message")
            })?)
            .await?;
        stream.write_all(&payload).await?;
        stream.flush().await
    })
    .await?
}

impl SharedStatus {
    // Writers broadcast while holding the corresponding lock. No socket I/O under locks.
    pub async fn subscribe(
        &self,
        user_id: u32,
    ) -> (Vec<ObserverMessage>, broadcast::Receiver<RoutedMessage>) {
        let active = self.active.read().await;
        let status = self.availability.read().await;
        let diagnostics = self.diagnostics.read().await;
        let receiver = self.messages.subscribe();
        let mut snapshot = vec![
            ObserverMessage::Availability {
                availability: status.0,
                detail: status.1.clone(),
            },
            ObserverMessage::Diagnostics {
                diagnostics: diagnostics
                    .get(&user_id)
                    .map(|d| d.counters)
                    .unwrap_or_default(),
            },
        ];
        {
            // A subscriber may join part-way through a recovery replay.
            let mut events: Vec<_> = active
                .iter()
                .filter(|(key, _)| key.user_id == user_id)
                .map(|(_, event)| event)
                .collect();
            events.sort_by_key(|event| event.timestamp_monotonic_ns);
            snapshot.extend(events.into_iter().map(|event| ObserverMessage::Capture {
                event: Box::new(event.clone()),
            }));
        }
        (snapshot, receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn admission_bounds_connections_per_user_and_revokes_on_logout() {
        let mut admission = Admission::default();
        let users = BTreeSet::from([11, 12]);
        assert!(admission.admit(13, &users).is_none());
        let first = admission.admit(11, &users).unwrap();
        let second = admission.admit(11, &users).unwrap();
        assert!(admission.admit(11, &users).is_none());
        let other = admission.admit(12, &users).unwrap();
        drop(second);
        assert!(admission.admit(11, &users).is_some());
        admission.revoke_missing(&BTreeSet::from([12]));
        assert!(first.has_changed().is_err());
        assert!(other.has_changed().is_ok());
    }

    #[tokio::test]
    async fn untrusted_executable_is_denied_before_hello() {
        let (server, _client) = UnixStream::pair().unwrap();
        assert_eq!(
            authorize(&server).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[tokio::test]
    async fn idle_peer_disconnect_ends_subscription() {
        let (mut server, client) = UnixStream::pair().unwrap();
        let (_sender, mut messages) = broadcast::channel(1);
        drop(client);
        timeout(
            Duration::from_secs(1),
            forward_updates(&mut server, 1, &mut messages),
        )
        .await
        .unwrap()
        .unwrap();
    }
}
