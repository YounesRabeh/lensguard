// Manage logind grants on the observer socket.
mod access;
// Load kernel programs and read their metadata events.
mod bpf;
// Track stream lifetimes and report transitions.
mod capture;
// Resolve process and camera metadata.
mod identity;
// Authenticate daemon connections and route updates.
mod ipc;
// Decide which processes qualify as trusted brokers.
mod policy;
// Watch for user and device record changes.
mod watch;

// Keep entries sorted by key for deterministic traversal.
use std::collections::BTreeMap;
// Borrow paths without allocating another string.
use std::path::Path;
// Keep shared resources alive until the last owner releases them.
use std::sync::Arc;

// Carry the original kernel start through the lifetime of a stream.
use bpf::KernelEvent;
// Use the same ownership, health and device types as the daemon.
use camera_core::{CaptureOwner, ObserverAvailability, ObserverMessage, PhysicalCameraId};
// Share live updates and snapshots with connected clients.
use ipc::{RoutedMessage, SharedStatus};
// Apply the package’s broker rules before publishing a session.
use policy::TrustedBrokerPolicy;
// Protect shared state and fan updates out to subscribers.
use tokio::sync::{RwLock, broadcast};

// Use a fixed path inside the systemd runtime directory.
const SOCKET_PATH: &str = "/run/lensguard/v4l2-observer.sock";

// Register a process descriptor with Tokio for exit notifications.
type ProcessFd = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

// Keep the evidence needed to end or reclassify an observed stream.
struct Candidate {
    // Share an exit watch across streams owned by one verified process.
    process: Option<Arc<ProcessFd>>,
    // Remember the sysfs inode to detect reuse of a device number.
    generation: u64,
    // Retain the start record even if the initiating process exits.
    start: KernelEvent,
    // Disambiguate processes that receive the same numeric PID.
    process_start_time_ticks: u64,
    // Keep the verified device number and optional display name.
    device: PhysicalCameraId,
    // Control whether clients see an application or only aggregate diagnostics.
    owner: CaptureOwner,
}

// Use a consistent field order for sorted maps and sets.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
// Identify a tracked stream within its initiating user’s state.
struct CandidateKey {
    // Partition activity by UID.
    user_id: u32,
    // Group worker threads under their process.
    thread_group_id: u32,
    // Identify the descriptor on the syscall backend.
    file_descriptor: i32,
    // Distinguish open files on the experimental backend.
    session_id: u64,
}

// Start the asynchronous runtime before opening sockets or pidfds.
#[tokio::main]
/// Start the privileged observer and serve authenticated local clients. Monitor shutdown signals
/// alongside the server and kernel reader so any terminal result reaches cleanup.
///
/// Run as the packaged system service. It takes no arguments and reads the backend preference from
/// the environment.
///
/// Returns success on an orderly shutdown or an error on initialization, listener or monitoring
/// failure.
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Send structured operational messages to the service log.
    tracing_subscriber::fmt()
        // Omit Rust module paths from journal output.
        .with_target(false)
        // Keep each message compact.
        .compact()
        // Install the subscriber before startup can fail.
        .init();

    // Create a private listener before granting any users access.
    let listener = ipc::bind_socket(Path::new(SOCKET_PATH))?;
    // Bound the live backlog for clients that fall behind.
    let (messages, _) = broadcast::channel(1024);
    // Give the monitor and socket server one shared view.
    let shared = Arc::new(SharedStatus {
        // Begin without any confirmed streams.
        active: RwLock::default(),
        // Keep availability and its explanation under the same lock.
        availability: RwLock::new((
            // Report monitoring as unavailable until attachment succeeds.
            ObserverAvailability::ConnectionFailed,
            // Distinguish startup from a lasting connection error.
            String::from("observer initialization is pending"),
        )),
        // Retain the sending end for future subscriptions.
        messages,
        // Keep separate counters for each user.
        diagnostics: RwLock::new(BTreeMap::new()),
    });

    // Resolve broker policy before enabling observation.
    let policy = match TrustedBrokerPolicy::load() {
        // Pass only a validated configuration to the monitor.
        Ok(policy) => Some(policy),
        // Keep the status endpoint available on configuration failure.
        Err(error) => {
            // Record why app attribution is disabled.
            tracing::error!(%error, "trusted-broker policy unavailable; all capture is unknown");
            // Publish the configuration error to clients.
            set_availability(
                // Update the same snapshot used for new connections.
                &shared,
                // Classify the problem as a policy failure.
                ObserverAvailability::BlockedByPolicy,
                // Include the parser or filesystem explanation.
                &error.to_string(),
            )
            // Wait for this operation before continuing.
            .await;
            // Prevent kernel attachment without a policy.
            None
        }
    };

    // Listen for the service manager’s termination signal.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // Prepare the client server with its own shared reference.
    let server = ipc::serve(listener, Arc::clone(&shared));
    // Wait for one terminal outcome.
    let result = tokio::select! {
        // Propagate listener and authorization infrastructure failures.
        result = server => result,
        // Treat a requested service stop as normal.
        _ = terminate.recv() => Ok(()),
        // Convert a terminal monitoring error into the common I/O result.
        result = monitor(&shared, policy.as_ref()) => result.map_err(std::io::Error::other),
        // Allow a foreground observer to stop on interrupt.
        result = tokio::signal::ctrl_c() => result,
    };
    // Clear active state before leaving the runtime.
    set_availability(
        // Update the shared observer state.
        &shared,
        // Mark previously observed activity as interrupted.
        ObserverAvailability::BackendLost,
        // Explain why new observations will stop.
        "observer is shutting down",
    )
    // Wait for this operation before continuing.
    .await;
    // Attempt to remove the socket without masking the original failure.
    let _ = std::fs::remove_file(SOCKET_PATH);
    // Return the first task error to the service manager.
    result?;
    // Report successful completion.
    Ok(())
}

/// Choose a backend and keep retrying while attachment is unavailable. Each attempt owns its
/// readers so a failed prototype cannot feed stale events into the fallback.
///
/// Start once alongside the server. Pass its shared status as shared and the validated
/// configuration as policy. Without a policy the task stays pending.
///
/// Returns a BPF error on a terminal monitoring failure. Attachment failures are retried
/// internally.
async fn monitor(
    // Expose backend health to the IPC server.
    shared: &SharedStatus,
    // Require a verified broker list before tracking anything.
    policy: Option<&TrustedBrokerPolicy>,
    // Return terminal reader errors for service recovery.
) -> Result<(), bpf::BpfError> {
    // Check that startup validated the policy.
    let Some(policy) = policy else {
        // Wait for shutdown while the server reports the policy failure.
        return std::future::pending().await;
    };
    // Require explicit opt-in for the experimental probes.
    let requested = std::env::var("LENSGUARD_BACKEND").as_deref() == Ok("v4l2");
    // Keep the program handles, matching receiver and status together.
    let (mut attached, kernel_rx, detail) = loop {
        // Only try probes on targets with a supported register layout.
        if requested && cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            // Attempt the file-based V4L2 programs first.
            match bpf::attach(true) {
                // Retain the working probes and their private event queue.
                Ok((attached, rx)) => break (attached, rx, "experimental V4L2 probes attached"),
                // Recover from unavailable symbols or attachment restrictions.
                Err(error) => {
                    // Log the reason for switching to syscall tracing.
                    tracing::warn!(%error, "V4L2 probes unavailable, using syscall tracepoints");
                }
            }
        }
        // Attach the default tracepoints with a fresh channel.
        match bpf::attach(false) {
            // Use the fallback handles and report the active mode.
            Ok((attached, rx)) => break (attached, rx, "direct V4L2 syscall tracepoints attached"),
            // Both usable attachment paths are unavailable.
            Err(error) => {
                // Preserve the diagnostic from the last attempt.
                let detail = error.to_string();
                // Expose an actionable health category and explanation.
                set_availability(shared, classify_bpf_error(&detail), &detail).await;
                // Report the delay before the next attempt.
                tracing::warn!(%error, "retrying eBPF attachment in 30 seconds");
                // Avoid a tight retry loop on unsupported hosts.
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        }
    };
    // Record which backend actually attached.
    tracing::info!("{detail}");
    // Allow clients to trust the incoming stream state.
    set_availability(shared, ObserverAvailability::Available, detail).await;
    // Keep the attachment alive while processing events.
    capture::process_kernel_events(kernel_rx, shared, policy, &mut attached).await
}

/// Publish a health transition and update the snapshot together. Losing observation invalidates
/// both attributed sessions and anonymous activity, but cumulative counters survive.
///
/// Pass shared from the running server, the new availability category and a short detail string.
/// Call before accepting observations and whenever tracking becomes unreliable.
///
/// Returns unit after updating the snapshot and attempting a broadcast. No subscriber is required.
async fn set_availability(shared: &SharedStatus, availability: ObserverAvailability, detail: &str) {
    // Bound diagnostic text without splitting UTF-8 characters.
    let bounded_detail: String = detail.chars().take(512).collect();
    // Serialize the change with client snapshots.
    let mut active = shared.active.write().await;
    // Invalidate stale observations when monitoring fails.
    if !availability.is_available() {
        // Discard sessions that can no longer be confirmed.
        active.clear();
        // Clear anonymous activity separately for each user.
        for user in shared.diagnostics.write().await.values_mut() {
            // Forget outstanding unknown streams.
            user.unknown.clear();
            // Remove the current activity warning.
            user.counters.unknown_camera_activity = false;
        }
    }
    // Acquire the health lock after the active map.
    let mut status = shared.availability.write().await;
    // Retain the latest reason for reconnecting clients.
    *status = (availability, bounded_detail.clone());
    // Broadcast the transition even when there are no active streams.
    let _ = shared.messages.send(RoutedMessage {
        // Health changes apply to all connected users.
        user_id: None,
        // Build the versioned availability message.
        message: ObserverMessage::Availability {
            // Include the machine-readable status.
            availability,
            // Attach the bounded human-readable reason.
            detail: bounded_detail,
        },
    });
}

/// Translate loader errors into the health categories understood by the daemon. Match specific
/// policy failures first and keep a general fallback for unfamiliar messages.
///
/// Pass the formatted loader error as error when exposing an attachment failure to the daemon.
///
/// Returns the closest availability category. Preserve the original text separately for diagnosis.
fn classify_bpf_error(error: &str) -> ObserverAvailability {
    // Ignore capitalization in kernel and loader messages.
    let error = error.to_ascii_lowercase();
    // Recognize explicit security restrictions.
    if error.contains("lockdown") || error.contains("security") {
        // Report an administrative restriction.
        ObserverAvailability::BlockedByPolicy
    // Look for permission-related failures.
    } else if error.contains("operation not permitted") || error.contains("permission denied") {
        // Suggest checking service capabilities.
        ObserverAvailability::MissingCapability
    // Recognize missing tracing facilities or type information.
    } else if error.contains("tracepoint") || error.contains("btf") || error.contains("not found") {
        // Report that the expected kernel interface is unavailable.
        ObserverAvailability::UnsupportedKernel
    // Handle the alternative case.
    } else {
        // Keep unexpected errors visible as a connection failure.
        ObserverAvailability::ConnectionFailed
    }
}

/// Open a process descriptor for the whole thread group. Readiness follows this process lifetime
/// even if Linux later reuses the numeric PID.
///
/// Pass the thread group ID as tgid while the process is alive. Call from a Tokio runtime with I/O
/// enabled.
///
/// Returns an owned async pidfd or an error for an invalid PID, vanished process or failed
/// registration.
fn process_fd(tgid: u32) -> std::io::Result<ProcessFd> {
    // Use the typed Linux pidfd interface.
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    // Reject IDs outside the signed process ID range.
    let pid = Pid::from_raw(i32::try_from(tgid).unwrap_or_default())
        // Report a zero or invalid PID before calling the kernel.
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    // Watch the process with default pidfd flags and transfer ownership to Tokio.
    ProcessFd::new(pidfd_open(pid, PidfdFlags::empty())?)
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Compare the categories clients actually receive.
    use camera_core::ObserverAvailability;

    // Exercise the production loader error mapping.
    use super::classify_bpf_error;

    // Run this check in the Rust test harness.
    #[test]
    /// Check that permission failures and missing hooks stay distinguishable. They require
    /// different troubleshooting steps.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer availability_errors_are_actionable`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn availability_errors_are_actionable() {
        // Compare the observed value with the expected result.
        assert_eq!(
            // Simulate a denied attachment.
            classify_bpf_error("Operation not permitted"),
            // Expect a capability-related diagnosis.
            ObserverAvailability::MissingCapability
        );
        // Compare the observed value with the expected result.
        assert_eq!(
            // Simulate an absent tracepoint.
            classify_bpf_error("tracepoint not found"),
            // Expect the kernel compatibility diagnosis.
            ObserverAvailability::UnsupportedKernel
        );
    }
}
