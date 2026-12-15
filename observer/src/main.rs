mod access;
mod bpf;
mod capture;
mod identity;
mod ipc;
mod policy;
mod watch;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bpf::KernelEvent;
use camera_core::{CaptureOwner, ObserverAvailability, ObserverMessage, PhysicalCameraId};
use ipc::{RoutedMessage, SharedStatus};
use policy::TrustedBrokerPolicy;
use tokio::sync::{RwLock, broadcast};

const SOCKET_PATH: &str = "/run/lensguard/v4l2-observer.sock";

type ProcessFd = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

struct Candidate {
    process: Option<Arc<ProcessFd>>,
    generation: u64,
    start: KernelEvent,
    process_start_time_ticks: u64,
    device: PhysicalCameraId,
    owner: CaptureOwner,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CandidateKey {
    user_id: u32,
    thread_group_id: u32,
    file_descriptor: i32,
    session_id: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_target(false)
        .compact()
        .init();

    let listener = ipc::bind_socket(Path::new(SOCKET_PATH))?;
    let (messages, _) = broadcast::channel(1024);
    let shared = Arc::new(SharedStatus {
        active: RwLock::default(),
        availability: RwLock::new((
            ObserverAvailability::ConnectionFailed,
            String::from("observer initialization is pending"),
        )),
        messages,
        diagnostics: RwLock::new(BTreeMap::new()),
    });

    let policy = match TrustedBrokerPolicy::load() {
        Ok(policy) => Some(policy),
        Err(error) => {
            tracing::error!(%error, "trusted-broker policy unavailable; all capture is unknown");
            set_availability(
                &shared,
                ObserverAvailability::BlockedByPolicy,
                &error.to_string(),
            )
            .await;
            None
        }
    };

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let server = ipc::serve(listener, Arc::clone(&shared));
    let result = tokio::select! {
        result = server => result,
        _ = terminate.recv() => Ok(()),
        result = monitor(&shared, policy.as_ref()) => result.map_err(std::io::Error::other),
        result = tokio::signal::ctrl_c() => result,
    };
    set_availability(
        &shared,
        ObserverAvailability::BackendLost,
        "observer is shutting down",
    )
    .await;
    let _ = std::fs::remove_file(SOCKET_PATH);
    result?;
    Ok(())
}

async fn monitor(
    shared: &SharedStatus,
    policy: Option<&TrustedBrokerPolicy>,
) -> Result<(), bpf::BpfError> {
    let Some(policy) = policy else {
        return std::future::pending().await;
    };
    let requested = std::env::var("LENSGUARD_BACKEND").as_deref() == Ok("v4l2");
    let (mut attached, kernel_rx, detail) = loop {
        if requested && cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            match bpf::attach(true) {
                Ok((attached, rx)) => break (attached, rx, "experimental V4L2 probes attached"),
                Err(error) => {
                    tracing::warn!(%error, "V4L2 probes unavailable, using syscall tracepoints");
                }
            }
        }
        match bpf::attach(false) {
            Ok((attached, rx)) => break (attached, rx, "direct V4L2 syscall tracepoints attached"),
            Err(error) => {
                let detail = error.to_string();
                set_availability(shared, classify_bpf_error(&detail), &detail).await;
                tracing::warn!(%error, "retrying eBPF attachment in 30 seconds");
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        }
    };
    tracing::info!("{detail}");
    set_availability(shared, ObserverAvailability::Available, detail).await;
    capture::process_kernel_events(kernel_rx, shared, policy, &mut attached).await
}

async fn set_availability(shared: &SharedStatus, availability: ObserverAvailability, detail: &str) {
    let bounded_detail: String = detail.chars().take(512).collect();
    let mut active = shared.active.write().await;
    if !availability.is_available() {
        active.clear();
        for user in shared.diagnostics.write().await.values_mut() {
            user.unknown.clear();
            user.counters.unknown_camera_activity = false;
        }
    }
    let mut status = shared.availability.write().await;
    *status = (availability, bounded_detail.clone());
    let _ = shared.messages.send(RoutedMessage {
        user_id: None,
        message: ObserverMessage::Availability {
            availability,
            detail: bounded_detail,
        },
    });
}

fn classify_bpf_error(error: &str) -> ObserverAvailability {
    let error = error.to_ascii_lowercase();
    if error.contains("lockdown") || error.contains("security") {
        ObserverAvailability::BlockedByPolicy
    } else if error.contains("operation not permitted") || error.contains("permission denied") {
        ObserverAvailability::MissingCapability
    } else if error.contains("tracepoint") || error.contains("btf") || error.contains("not found") {
        ObserverAvailability::UnsupportedKernel
    } else {
        ObserverAvailability::ConnectionFailed
    }
}

fn process_fd(tgid: u32) -> std::io::Result<ProcessFd> {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    let pid = Pid::from_raw(i32::try_from(tgid).unwrap_or_default())
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    ProcessFd::new(pidfd_open(pid, PidfdFlags::empty())?)
}

#[cfg(test)]
mod tests {
    use camera_core::ObserverAvailability;

    use super::classify_bpf_error;

    #[test]
    fn availability_errors_are_actionable() {
        assert_eq!(
            classify_bpf_error("Operation not permitted"),
            ObserverAvailability::MissingCapability
        );
        assert_eq!(
            classify_bpf_error("tracepoint not found"),
            ObserverAvailability::UnsupportedKernel
        );
    }
}
