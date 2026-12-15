// Report failures through the standard I/O error type.
use std::io;
// Inspect socket paths and set Unix permissions.
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
// Borrow paths without allocating another string.
use std::path::Path;
// Express timeout intervals with explicit units.
use std::time::Duration;
// Bound the time spent on a client handshake or write.
use tokio::time::timeout;

// Import the wire contract shared by both peers.
use camera_core::{
    // Use the common frame limit, schema number and health categories.
    MAX_OBSERVER_MESSAGE_SIZE,
    // Check the client’s schema during the handshake.
    OBSERVER_SCHEMA_VERSION,
    // Describe backend health independently of activity.
    ObserverAvailability,
    // Decode client requests and send observer messages and aggregate counts.
    ObserverClientMessage,
    // Wrap updates in the private wire protocol.
    ObserverMessage,
    // Send aggregate counters without private stream keys.
    SuppressionDiagnostics,
};
// Keep per-user state and membership checks ordered.
use std::collections::{BTreeMap, BTreeSet};
// Keep shared resources alive until the last owner releases them.
use std::sync::Arc;
// Read and write complete length-prefixed frames asynchronously.
use tokio::io::{AsyncReadExt, AsyncWriteExt};
// Keep the observer protocol on local Unix sockets.
use tokio::net::{UnixListener, UnixStream};
// Coordinate snapshots, connection limits, broadcasts and revocations.
use tokio::sync::{RwLock, Semaphore, broadcast, watch};

// Allow the broadcast channel to clone a message for each subscriber.
#[derive(Clone, Debug)]
// Carry routing metadata inside the server alongside the wire message.
pub struct RoutedMessage {
    // A missing UID marks a global status update.
    pub user_id: Option<u32>,
    // Only this payload goes over the socket.
    pub message: ObserverMessage,
}

// Start with empty collections and zeroed counters.
#[derive(Default)]
// Keep suppression information separate for each UID.
pub struct UserDiagnostics {
    // Expose only aggregate numbers and activity state.
    pub counters: SuppressionDiagnostics,
    // Track which anonymous streams are still active inside the observer.
    pub unknown: std::collections::BTreeSet<super::CandidateKey>,
}

// Combine the latest snapshot with a channel for subsequent changes.
pub struct SharedStatus {
    // Index validated direct starts by their full candidate keys.
    pub active: RwLock<BTreeMap<super::CandidateKey, camera_core::DirectCaptureEvent>>,
    // Pair the current health category with its explanation.
    pub availability: RwLock<(ObserverAvailability, String)>,
    // Fan changes out to connected server tasks.
    pub messages: broadcast::Sender<RoutedMessage>,
    // Keep anonymous activity and broker counts isolated by UID.
    pub diagnostics: RwLock<BTreeMap<u32, UserDiagnostics>>,
}

// Limit simultaneous client tasks across the machine.
const MAX_CLIENTS: usize = 32;
// Allow a replacement daemon to connect during a restart.
const MAX_PER_USER: usize = 2;

// Start with empty collections and zeroed counters.
#[derive(Default)]
// Retain one revocation sender for each admitted UID.
struct Admission(BTreeMap<u32, watch::Sender<()>>);

// Manage client lifetimes independently of the filesystem ACL.
impl Admission {
    /// End existing subscriptions when a user record disappears. Removing the last sender wakes all
    /// tasks waiting on that user’s grant.
    ///
    /// Call on the admission table after replacing the socket ACL. Pass the complete current UID
    /// set as users.
    ///
    /// Returns unit after dropping stale grants. Existing client tasks observe the closure
    /// asynchronously.
    fn revoke_missing(&mut self, users: &BTreeSet<u32>) {
        // Keep root and users still present in the new logind snapshot.
        self.0.retain(|uid, _| *uid == 0 || users.contains(uid));
    }

    /// Issue one revocable grant for a permitted connection. Counting receivers automatically frees
    /// capacity when a client task exits.
    ///
    /// Pass the authenticated uid and the latest users set. Hold the returned receiver until the
    /// connection ends.
    ///
    /// Returns a revocation receiver or no grant when the UID is ineligible or already at its
    /// limit.
    fn admit(&mut self, uid: u32, users: &BTreeSet<u32>) -> Option<watch::Receiver<()>> {
        // Reject ordinary users missing from the current logind set.
        if uid != 0 && !users.contains(&uid) {
            // Leave the caller without a usable result.
            return None;
        }
        // Reuse the same revocation channel across a user’s clients.
        let grant = self.0.entry(uid).or_insert_with(|| watch::channel(()).0);
        // Subscribe only while that UID has spare capacity.
        (grant.receiver_count() < MAX_PER_USER).then(|| grant.subscribe())
    }
}

/// Accept clients while keeping socket permissions synchronized with logind. Check the peer before
/// handing it to a bounded task and close that task on process exit or grant revocation.
///
/// Pass the private listener from `bind_socket` and the shared state used by the monitor. Run one
/// accept loop per listener.
///
/// Returns an error if the listener or access checks fail. Individual client errors
/// do not stop the loop.
pub async fn serve(listener: UnixListener, shared: Arc<SharedStatus>) -> io::Result<()> {
    // Share one global connection budget across tasks.
    let permits = Arc::new(Semaphore::new(MAX_CLIENTS));
    // Start without any outstanding client grants.
    let mut admission = Admission::default();
    // Update the permissions of the same socket the service bound.
    let path = Path::new(super::SOCKET_PATH);
    // Watch logind records and retry every two seconds if unavailable.
    let mut refresh = super::watch::Directory::new("/run/systemd/users", Duration::from_secs(2));
    // Collect initially eligible users after registering the watch.
    let mut users = super::access::users()?;
    // Apply the initial grants before accepting clients.
    super::access::apply(path, &users)?;
    // Keep handling work until shutdown or a terminal error.
    loop {
        // Wait for a connection or a reason to refresh access.
        let (stream, _) = tokio::select! {
            // Accept a local socket and propagate listener failures.
            result = listener.accept() => result?,
            // Reconcile after a directory change or timer expiry.
            () = refresh.changed() => {
                // Rebuild the eligible set from trusted records.
                let current = super::access::users()?;
                // Avoid rewriting identical ACLs.
                if current != users {
                    // Replace the socket grants first.
                    super::access::apply(path,&current)?;
                    // Disconnect existing clients whose records disappeared.
                    admission.revoke_missing(&current);
                    // Use the new membership set for future connections.
                    users = current;
                }
                // Skip the rest of this iteration.
                continue;
            }
        };
        // Drop excess connections without blocking the accept loop.
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            // Skip the rest of this iteration.
            continue;
        };
        // Reject unauthenticated clients before reading a message.
        let Ok((user_id, process_id)) = authorize(&stream) else {
            // Skip the rest of this iteration.
            continue;
        };
        // Apply membership and per-user limits to the verified UID.
        let Some(mut grant) = admission.admit(user_id, &users) else {
            // Skip the rest of this iteration.
            continue;
        };
        // Avoid serving a process whose lifetime cannot be watched.
        let Ok(peer) = super::process_fd(process_id) else {
            // Skip the rest of this iteration.
            continue;
        };
        // Keep the snapshot alive for this connection.
        let shared = Arc::clone(&shared);
        // Give the client its own cancellable task.
        tokio::spawn(async move {
            // Hold the capacity permit until that task finishes.
            let _permit = permit;
            // Handle whichever asynchronous operation finishes first.
            tokio::select! {
                // End the connection when the grant sender disappears.
                _ = grant.changed() => {},
                // End the connection when the authenticated process exits.
                _ = peer.readable() => {},
                // Otherwise run the handshake and event stream.
                result = serve_client(stream, shared, user_id, process_id) => {
                    // Keep individual client failures local to this task.
                    if let Err(error) = result {
                        // Record disconnect details only at debug level.
                        tracing::debug!(%error, "observer IPC client disconnected");
                    }
                }
            }
        });
    }
}

/// Obtain credentials from the connected Unix socket before trusting client data. Both the UID and
/// the running executable must pass verification.
///
/// Pass the newly accepted stream before consuming any client bytes. Use the resulting credentials
/// for all later routing.
///
/// Returns the verified UID and PID in that order, or an I/O or permission error.
fn authorize(stream: &UnixStream) -> io::Result<(u32, u32)> {
    // Ask the kernel for the peer credentials.
    let credentials = stream.peer_cred()?;
    // Use the kernel-provided UID for all routing.
    let user_id = credentials.uid();
    // Require a process ID for executable verification.
    let process_id = credentials.pid().ok_or_else(|| {
        // Construct a refusal when credentials are incomplete.
        io::Error::new(
            // Treat missing identity as a permission failure.
            io::ErrorKind::PermissionDenied,
            // Identify the missing credential.
            "IPC peer PID is unavailable",
        )
        // Propagate the missing-PID error.
    })?;
    // Convert the signed kernel PID to the internal unsigned type.
    let process_id = u32::try_from(process_id)
        // Reject negative identifiers.
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "IPC peer PID is invalid"))?;
    // Verify that the peer runs the installed daemon for this user.
    if !is_authorized_daemon(process_id, user_id) {
        // Stop before a failed peer can request state.
        return Err(io::Error::new(
            // Report the authorization failure.
            io::ErrorKind::PermissionDenied,
            // Explain the expected peer without returning any camera metadata.
            "IPC peer is not the installed LensGuard user daemon",
        ));
    }
    // Return only the authenticated identifiers.
    Ok((user_id, process_id))
}

/// Negotiate the private protocol before sending camera metadata. Recheck the process after the
/// read and send the user’s snapshot before forwarding later broadcasts.
///
/// Pass the admitted stream, shared state and verified `user_id` and `process_id`. Keep the admission
/// permit and peer watch alive for the entire call.
///
/// Returns success on orderly peer closure or an error on timeout, identity failure, incompatible
/// versions or delivery failure.
async fn serve_client(
    // Own the socket for the entire subscription.
    mut stream: UnixStream,
    // Read the same state as the kernel event processor.
    shared: Arc<SharedStatus>,
    // Scope the snapshot to this authenticated user.
    user_id: u32,
    // Reuse the kernel-reported PID for the second check.
    process_id: u32,
    // Return protocol and transport failures to this client’s task.
) -> io::Result<()> {
    // Decode the first frame as a client request.
    let hello: ObserverClientMessage =
        // Limit how long a silent peer can occupy a slot.
        timeout(Duration::from_secs(2), read_message(&mut stream)).await??;
    // Check that the process still qualifies after the handshake wait.
    if !is_authorized_daemon(process_id, user_id) {
        // Close the connection if its identity changed.
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Require a compatible greeting.
    if !matches!(
        // Check the decoded message.
        hello,
        // Match the private schema exactly.
        ObserverClientMessage::Hello { schema_version: OBSERVER_SCHEMA_VERSION, ref service_version }
            // Also require the same software version.
            if service_version == camera_core::VERSION
    ) {
        // Tell an incompatible client why it cannot subscribe.
        write_message(
            // Reply on this connection only.
            &mut stream,
            // Use a health message that carries a diagnostic.
            &ObserverMessage::Availability {
                // Identify a protocol or package version mismatch.
                availability: ObserverAvailability::VersionMismatch,
                // Explain why the two services cannot exchange sessions.
                detail: String::from("observer and user daemon versions do not match"),
            },
        )
        // Complete the diagnostic before closing the socket.
        .await?;
        // End the subscription attempt.
        return Err(io::Error::new(
            // Classify the greeting as incompatible data.
            io::ErrorKind::InvalidData,
            // Return a concise reason to the client task.
            "observer version mismatch",
        ));
    }
    // Confirm the accepted handshake.
    write_message(
        // Write to the authenticated peer.
        &mut stream,
        // Build the observer side of the greeting.
        &ObserverMessage::Hello {
            // Advertise the same schema the client supplied.
            schema_version: OBSERVER_SCHEMA_VERSION,
            // Report the installed workspace version.
            observer_version: camera_core::VERSION.to_owned(),
        },
    )
    // Finish the handshake before subscribing.
    .await?;
    // Acquire the initial state together with a live receiver.
    let (snapshot, mut messages) = shared.subscribe(user_id).await;
    // Preserve snapshot ordering for the client.
    for message in snapshot {
        // Send one bounded frame at a time.
        write_message(&mut stream, &message).await?;
    }
    // Continue with events that arrived after the snapshot.
    forward_updates(&mut stream, user_id, &mut messages).await
}

/// Deliver broadcasts until the connection ends or the receiver falls behind. Watch the socket for
/// EOF even when the camera is idle and reject further client input.
///
/// Pass the negotiated stream, its authenticated `user_id` and the messages receiver paired with the
/// completed replay. Never forward before the snapshot is sent.
///
/// Returns success on EOF or an error on unexpected input, lost broadcasts or socket failure.
async fn forward_updates(
    // Borrow the authenticated connection.
    stream: &mut UnixStream,
    // Compare each message with the established UID.
    user_id: u32,
    // Read from this client’s position in the broadcast queue.
    messages: &mut broadcast::Receiver<RoutedMessage>,
    // Propagate disconnects and lag to the subscription task.
) -> io::Result<()> {
    // After hello the socket is one-way. Detect EOF even when cameras are idle.
    // One byte distinguishes unexpected input from EOF.
    let mut byte = [0];
    // Keep handling work until shutdown or a terminal error.
    loop {
        // Wait for socket input and broadcast events together.
        let routed = tokio::select! {
            // Detect peer shutdown even without new events.
            read = stream.read(&mut byte) => {
                // An orderly peer close ends forwarding successfully.
                if read? == 0 { return Ok(()); }
                // Reject additional requests after the greeting.
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected client data"));
            }
            // Stop on lag or channel closure so a reconnect can obtain fresh state.
            result = messages.recv() => result.map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe,error))?,
        };
        // Deliver global health updates and this user’s messages only.
        if routed.user_id.is_none() || routed.user_id == Some(user_id) {
            // Serialize only the payload after the routing check.
            write_message(stream, &routed.message).await?;
        }
    }
}

/// Bind a private Unix listener without deleting anything already at its path. The server applies
/// named user grants after setup.
///
/// Pass the system service socket path as path before starting the accept loop. The parent
/// directory must be under service control.
///
/// Returns the private listener or an I/O error, including when the path already exists.
pub fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    // Inspect the path itself without following a symlink.
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        // Distinguish a listener from unrelated files in the error.
        let kind = if metadata.file_type().is_socket() {
            // Report a possible duplicate observer.
            "an existing socket"
        // Handle the alternative case.
        } else {
            // Describe other entries without modifying them.
            "a non-socket file"
        };
        // Refuse to replace an occupied path.
        return Err(io::Error::new(
            // Preserve the filesystem conflict category.
            io::ErrorKind::AlreadyExists,
            // Include the detected entry type.
            format!("observer socket path is occupied by {kind}"),
        ));
    }
    // Find the runtime directory if the path has a parent.
    if let Some(parent) = path.parent() {
        // Ensure the socket has a directory to live in.
        std::fs::create_dir_all(parent)?;
    }
    // Create the local listening endpoint.
    let listener = UnixListener::bind(path)?;
    // Restrict access to the owner before applying user grants.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    // Pass the configured listener to the server.
    Ok(listener)
}

/// Verify the peer against the installed daemon paths for supported packages. A path match requires
/// a matching owner, device, inode and safe permissions as well.
///
/// Supply `process_id` and `user_id` from kernel peer credentials. Check both on accept and again after
/// reading the greeting.
///
/// Returns true only for an allowed installation with matching process identity and trusted file
/// metadata.
fn is_authorized_daemon(process_id: u32, user_id: u32) -> bool {
    // Compare the live process UID with the socket credential.
    if !super::identity::matches_uid(process_id, user_id) {
        // Deny a peer that changed users.
        return false;
    }
    // Resolve the executable of the connected process.
    let Ok(executable) = std::fs::read_link(format!("/proc/{process_id}/exe")) else {
        // Deny access if its identity cannot be read.
        return false;
    };
    // Limit accepted binaries to system package locations.
    let allowed = [
        // Accept the library directory used by Debian and Arch.
        Path::new("/usr/lib/lensguard/camera-monitor"),
        // Accept the libexec layout used by Fedora.
        Path::new("/usr/libexec/lensguard/camera-monitor"),
    ];
    // Require a complete path match.
    allowed.contains(&executable.as_path())
        // Confirm that the running executable matches the trusted installation.
        && super::identity::matches_installed(process_id, &executable)
}

/// Read one length-prefixed JSON frame from a client. Validate the size before allocating memory
/// and reject incomplete or malformed requests.
///
/// Pass a connected stream at a frame boundary and select the expected message type through the
/// caller’s result type. Set the handshake deadline at the call site.
///
/// Returns a decoded value or an I/O error for incomplete, invalid or oversized input.
async fn read_message<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    // Decode the four-byte big-endian prefix.
    let length = usize::try_from(stream.read_u32().await?)
        // Reject lengths the platform cannot represent.
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid message length"))?;
    // Require a nonempty payload within the protocol limit.
    if length == 0 || length > MAX_OBSERVER_MESSAGE_SIZE {
        // Stop before allocating a buffer.
        return Err(io::Error::new(
            // Treat invalid framing as a protocol error.
            io::ErrorKind::InvalidData,
            // Identify the rejected length condition.
            "oversized observer message",
        ));
    }
    // Allocate only the checked number of bytes.
    let mut payload = vec![0; length];
    // Read until the entire declared payload arrives.
    stream.read_exact(&mut payload).await?;
    // Decode into the caller’s expected message type.
    serde_json::from_slice(&payload)
        // Preserve the parser error within the I/O result.
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Encode and send one response with a bounded write deadline. Slow clients must release their
/// connection slots rather than blocking indefinitely.
///
/// Pass the writable stream and a serializable value. Await completion before sending another
/// frame on this connection.
///
/// Returns success once flushed or an error for encoding, size, timeout or transport failure.
async fn write_message<T: serde::Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    // Serialize the typed response to JSON bytes.
    let payload = serde_json::to_vec(value)
        // Expose serialization errors through the connection API.
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // Enforce the same frame limit as the receiver.
    if payload.len() > MAX_OBSERVER_MESSAGE_SIZE {
        // Abort before sending any prefix.
        return Err(io::Error::new(
            // Mark the response as invalid data.
            io::ErrorKind::InvalidData,
            // Explain why this message cannot be delivered.
            "oversized observer message",
        ));
    }
    // Share one deadline across the prefix, body and flush.
    timeout(Duration::from_secs(2), async {
        // Use the authenticated connection.
        stream
            // Convert the byte count to the protocol’s unsigned length.
            .write_u32(u32::try_from(payload.len()).map_err(|_| {
                // Handle a length outside the four-byte range.
                io::Error::new(io::ErrorKind::InvalidData, "oversized observer message")
            // Pass the validated length to the big-endian writer.
            })?)
            // Finish the prefix before writing the body.
            .await?;
        // Write all JSON bytes even if a single write is short.
        stream.write_all(&payload).await?;
        // Complete pending output before returning.
        stream.flush().await
    })
    // Pass deadline expiry or the inner write result to the caller.
    .await?
}

// Keep subscription ordering alongside the state it protects.
impl SharedStatus {
    // Writers broadcast while holding the corresponding lock. No socket I/O under locks.
    /// Subscribe while holding the snapshot locks so no transition slips between replay and live
    /// delivery. Copy only the requesting user’s sessions and sort them by start time.
    ///
    /// Call on the shared store with the authenticated `user_id`. Send the snapshot first, then
    /// filter live messages by the same UID.
    ///
    /// Returns the ordered snapshot and a live broadcast receiver. The caller owns both after the
    /// locks are released.
    pub async fn subscribe(
        // Borrow the shared store for the duration of the snapshot.
        &self,
        // Filter all user-specific records by the verified UID.
        user_id: u32,
        // Return owned replay messages and a cursor into live updates.
    ) -> (Vec<ObserverMessage>, broadcast::Receiver<RoutedMessage>) {
        // Prevent active starts and stops from changing during the copy.
        let active = self.active.read().await;
        // Read the current monitoring health.
        let status = self.availability.read().await;
        // Hold the per-user counters stable as well.
        let diagnostics = self.diagnostics.read().await;
        // Register for later updates before releasing any locks.
        let receiver = self.messages.subscribe();
        // Start the replay with health and diagnostics.
        let mut snapshot = vec![
            // Send the monitoring state first.
            ObserverMessage::Availability {
                // Use the current availability category.
                availability: status.0,
                // Copy its explanation out of the lock.
                detail: status.1.clone(),
            },
            // Follow with the user’s suppression totals.
            ObserverMessage::Diagnostics {
                // Select counters from the per-user map.
                diagnostics: diagnostics
                    // Look up only the authenticated user.
                    .get(&user_id)
                    // Copy the aggregate fields without private stream keys.
                    .map(|d| d.counters)
                    // Supply zero counts for users without observations.
                    .unwrap_or_default(),
            },
        ];
        {
            // A subscriber may join part-way through a recovery replay.
            // Collect references while the active map remains locked.
            let mut events: Vec<_> = active
                // Visit each stream with its routing key.
                .iter()
                // Exclude all other users before cloning any payload.
                .filter(|(key, _)| key.user_id == user_id)
                // Keep only the verified event.
                .map(|(_, event)| event)
                // Gather events into a sortable list.
                .collect();
            // Replay the earliest start first.
            events.sort_by_key(|event| event.timestamp_monotonic_ns);
            // Append a capture message for each active stream.
            snapshot.extend(events.into_iter().map(|event| ObserverMessage::Capture {
                // Own a copy so socket writes need no shared lock.
                event: Box::new(event.clone()),
            }));
        }
        // Return the replay and its matching live subscription.
        (snapshot, receiver)
    }
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Use the same private helpers as the production path.
    use super::*;
    // Run this check in the Rust test harness.
    #[test]
    /// Exercise connection limits and selective logout. Closing a receiver frees one slot and
    /// removing a UID revokes only that user’s remaining grants.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer admission_bounds_connections_per_user_and_revokes_on_logout`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn admission_bounds_connections_per_user_and_revokes_on_logout() {
        // Start with no connected clients.
        let mut admission = Admission::default();
        // Allow two synthetic users.
        let users = BTreeSet::from([11, 12]);
        // Deny an unregistered UID.
        assert!(admission.admit(13, &users).is_none());
        // Open one subscription for the first user.
        let first = admission.admit(11, &users).unwrap();
        // Allow a replacement connection for that user.
        let second = admission.admit(11, &users).unwrap();
        // Reject a third connection for the same UID.
        assert!(admission.admit(11, &users).is_none());
        // Check that the second user has an independent limit.
        let other = admission.admit(12, &users).unwrap();
        // Release one slot.
        drop(second);
        // Confirm that released capacity is reusable.
        assert!(admission.admit(11, &users).is_some());
        // Simulate logout of the first user.
        admission.revoke_missing(&BTreeSet::from([12]));
        // The removed sender must wake the original receiver.
        assert!(first.has_changed().is_err());
        // The remaining user’s grant must stay valid.
        assert!(other.has_changed().is_ok());
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Verify that possessing a local socket does not establish trust. The test binary must be
    /// refused without sending a greeting.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer untrusted_executable_is_denied_before_hello`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn untrusted_executable_is_denied_before_hello() {
        // Create a connected pair owned by the test process.
        let (server, _client) = UnixStream::pair().unwrap();
        // Compare the observed value with the expected result.
        assert_eq!(
            // Inspect the refusal from the real credential check.
            authorize(&server).unwrap_err().kind(),
            // Expect authorization failure before any protocol read.
            io::ErrorKind::PermissionDenied
        );
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Check that an idle client can disconnect without waiting for a broadcast. Keep the sender
    /// alive so only socket closure can end forwarding.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer idle_peer_disconnect_ends_subscription`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn idle_peer_disconnect_ends_subscription() {
        // Create both ends of a local connection.
        let (mut server, client) = UnixStream::pair().unwrap();
        // Keep an empty broadcast queue open.
        let (_sender, mut messages) = broadcast::channel(1);
        // Simulate an idle peer exiting.
        drop(client);
        // Bound the test to detect a stalled reader.
        timeout(
            // Allow one second for EOF handling.
            Duration::from_secs(1),
            // Run forwarding with no messages available.
            forward_updates(&mut server, 1, &mut messages),
        )
        // Pass the asynchronous result back to the caller.
        .await
        // Require completion before the deadline.
        .unwrap()
        // Fail the test if this operation did not succeed.
        .unwrap();
    }
}
