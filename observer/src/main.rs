mod access;
mod bpf;
mod identity;
mod ipc;
mod policy;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bpf::{KernelEvent, KernelOperation};
use camera_core::{
    CaptureConfidence, CaptureOwner, DirectCaptureEvent, DirectCaptureOperation,
    OBSERVER_SCHEMA_VERSION, ObserverAvailability, ObserverMessage, PhysicalCameraId,
};
use ipc::{RoutedMessage, SharedStatus};
use policy::TrustedBrokerPolicy;
use tokio::sync::{RwLock, broadcast, mpsc};

const SOCKET_PATH: &str = "/run/lensguard/v4l2-observer.sock";

type ProcessFd = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

struct Candidate {
    process: ProcessFd,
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
    let (kernel_tx, kernel_rx) = mpsc::channel(1024);
    let mut attached = loop {
        match bpf::attach(&kernel_tx) {
            Ok(attached) => break attached,
            Err(error) => {
                let detail = error.to_string();
                set_availability(shared, classify_bpf_error(&detail), &detail).await;
                tracing::warn!(%error, "retrying eBPF attachment in 30 seconds");
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        }
    };
    drop(kernel_tx);
    set_availability(
        shared,
        ObserverAvailability::Available,
        "direct V4L2 tracepoints attached",
    )
    .await;
    process_kernel_events(kernel_rx, shared, policy, &mut attached).await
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

async fn process_kernel_events(
    mut incoming: mpsc::Receiver<KernelEvent>,
    shared: &SharedStatus,
    policy: &TrustedBrokerPolicy,
    attached: &mut bpf::AttachedBpf,
) -> Result<(), bpf::BpfError> {
    let mut candidates = BTreeMap::<CandidateKey, Candidate>::new();
    let mut device_check = tokio::time::interval(std::time::Duration::from_secs(1));
    device_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_timestamp = 0_u64;
    loop {
        let raw = tokio::select! {
            event = incoming.recv() => event.ok_or(bpf::BpfError::TrackingFailed)?,
            exited = wait_for_exit(&candidates) => {
                let key = exited?;
                if let Some(candidate) = candidates.remove(&key) {
                    attached.discard(candidate.start);
                    publish_candidate(shared,key.user_id,&candidate,DirectCaptureOperation::ProcessExited,last_timestamp,0).await;
                }
                continue;
            }
            _ = device_check.tick() => {
                if attached.needs_replay()? {
                    restore_streams(shared, policy, attached, &mut candidates, &mut last_timestamp).await?;
                }
                if !candidates.is_empty() {
                    remove_missing_devices(shared, &mut candidates, last_timestamp,attached).await;
                }
                continue;
            }
        };
        last_timestamp = last_timestamp.max(raw.timestamp_ns);
        match raw.operation {
            KernelOperation::StreamStarted => {
                // Per-CPU buffers can deliver an old start after a close or descriptor reuse.
                if attached
                    .current_start(raw)?
                    .is_some_and(|start| start.timestamp_ns == raw.timestamp_ns)
                {
                    start_stream(shared, policy, raw, &mut candidates, attached).await?;
                }
            }
            KernelOperation::StreamStopped | KernelOperation::DeviceClosed => {
                let key = CandidateKey {
                    user_id: raw.user_id,
                    thread_group_id: raw.thread_group_id,
                    file_descriptor: raw.file_descriptor,
                };
                if candidates
                    .get(&key)
                    .is_some_and(|candidate| candidate.start.timestamp_ns > raw.timestamp_ns)
                {
                    continue;
                }
                if let Some(candidate) = candidates.remove(&key) {
                    let operation = if raw.operation == KernelOperation::StreamStopped {
                        DirectCaptureOperation::StreamStopped
                    } else {
                        DirectCaptureOperation::DeviceClosed
                    };
                    publish_candidate(
                        shared,
                        raw.user_id,
                        &candidate,
                        operation,
                        raw.timestamp_ns,
                        raw.result,
                    )
                    .await;
                }
            }
        }
    }
}

fn process_fd(tgid: u32) -> std::io::Result<ProcessFd> {
    use rustix::process::{Pid, PidfdFlags, pidfd_open};
    let pid = Pid::from_raw(i32::try_from(tgid).unwrap_or_default())
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    ProcessFd::new(pidfd_open(pid, PidfdFlags::empty())?)
}

// Only tracked streams register readiness. Dropping a candidate drops its pidfd.
async fn wait_for_exit(
    candidates: &BTreeMap<CandidateKey, Candidate>,
) -> std::io::Result<CandidateKey> {
    use std::task::Poll;
    std::future::poll_fn(|cx| {
        for (key, candidate) in candidates {
            if let Poll::Ready(result) = candidate.process.poll_read_ready(cx) {
                return Poll::Ready(result.map(|_| *key));
            }
        }
        Poll::Pending
    })
    .await
}

async fn start_stream(
    shared: &SharedStatus,
    policy: &TrustedBrokerPolicy,
    raw: KernelEvent,
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    attached: &mut bpf::AttachedBpf,
) -> Result<(), bpf::BpfError> {
    let timestamp = raw.timestamp_ns;
    let key = CandidateKey {
        user_id: raw.user_id,
        thread_group_id: raw.thread_group_id,
        file_descriptor: raw.file_descriptor,
    };
    let next = match process_fd(raw.thread_group_id) {
        Ok(process) => build_candidate(raw, policy, process),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    // The fd can be closed or reused during procfs and sysfs lookups.
    if attached
        .current_start(raw)?
        .is_none_or(|current| current.timestamp_ns != raw.timestamp_ns)
    {
        return Ok(());
    }
    // A delayed close can arrive after this descriptor has been reused.
    if let Some(previous) = candidates.get(&key) {
        if previous.start.timestamp_ns >= raw.timestamp_ns {
            return Ok(());
        }
        if next.as_ref().is_none_or(|current| {
            previous.process_start_time_ticks != current.process_start_time_ticks
                || previous.device.major != current.device.major
                || previous.device.minor != current.device.minor
                || previous.owner != current.owner
        }) {
            publish_candidate(
                shared,
                raw.user_id,
                previous,
                DirectCaptureOperation::DeviceClosed,
                timestamp,
                0,
            )
            .await;
            candidates.remove(&key);
        }
    }
    if let Some(candidate) = next {
        publish_candidate(
            shared,
            raw.user_id,
            &candidate,
            DirectCaptureOperation::StreamStarted,
            timestamp,
            raw.result,
        )
        .await;
        candidates.insert(key, candidate);
    } else {
        attached.discard(raw);
        record_suppression(shared, raw.user_id, CaptureOwner::Unknown, None).await;
    }
    Ok(())
}

async fn restore_streams(
    shared: &SharedStatus,
    policy: &TrustedBrokerPolicy,
    attached: &mut bpf::AttachedBpf,
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    timestamp: &mut u64,
) -> Result<(), bpf::BpfError> {
    tracing::warn!("lost kernel events; restoring active streams");
    set_availability(
        shared,
        ObserverAvailability::BackendLost,
        "resynchronizing kernel capture state",
    )
    .await;
    candidates.clear();
    for start in attached.snapshot()? {
        if attached
            .current_start(start)?
            .is_none_or(|current| current.timestamp_ns != start.timestamp_ns)
        {
            continue;
        }
        *timestamp = (*timestamp).max(start.timestamp_ns);
        start_stream(shared, policy, start, candidates, attached).await?;
    }
    set_availability(
        shared,
        ObserverAvailability::Available,
        "kernel capture state recovered",
    )
    .await;
    Ok(())
}

async fn remove_missing_devices(
    shared: &SharedStatus,
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    timestamp_monotonic_ns: u64,
    attached: &mut bpf::AttachedBpf,
) {
    let removed = candidates
        .iter()
        .filter(|(_, candidate)| {
            let device = &candidate.device;
            matches!(std::fs::metadata(format!("/sys/dev/char/{}:{}", device.major, device.minor)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        })
        .map(|(key, _)| *key)
        .collect::<Vec<_>>();
    for key in removed {
        if let Some(candidate) = candidates.remove(&key) {
            attached.discard(candidate.start);
            publish_candidate(
                shared,
                key.user_id,
                &candidate,
                DirectCaptureOperation::DeviceRemoved,
                timestamp_monotonic_ns,
                0,
            )
            .await;
        }
    }
}

fn build_candidate(
    raw: KernelEvent,
    policy: &TrustedBrokerPolicy,
    process: ProcessFd,
) -> Option<Candidate> {
    let snapshot =
        || identity::process_identity(raw.thread_group_id, raw.user_id, raw.file_descriptor);
    let before = snapshot()?;
    let device = identity::physical_camera(raw.thread_group_id, raw.file_descriptor).ok()?;
    let owner = if before.executable.is_some() {
        policy.classify_process(raw.thread_group_id)
    } else {
        CaptureOwner::Unknown
    };
    if snapshot()? != before {
        return None;
    }
    let process_start_time_ticks = before.ticks;
    Some(Candidate {
        process,
        start: raw,
        process_start_time_ticks,
        device,
        owner,
    })
}

async fn publish_candidate(
    shared: &SharedStatus,
    user_id: u32,
    candidate: &Candidate,
    operation: DirectCaptureOperation,
    timestamp_monotonic_ns: u64,
    result: i64,
) {
    let key = CandidateKey {
        user_id,
        thread_group_id: candidate.start.thread_group_id,
        file_descriptor: candidate.start.file_descriptor,
    };
    if candidate.owner != CaptureOwner::Direct {
        record_suppression(shared, user_id, candidate.owner, Some((key, operation))).await;
        return;
    }
    let file_descriptor = if operation == DirectCaptureOperation::ProcessExited {
        -1
    } else {
        candidate.start.file_descriptor
    };
    let event = DirectCaptureEvent {
        schema_version: OBSERVER_SCHEMA_VERSION,
        timestamp_monotonic_ns,
        process_id: candidate.start.process_id,
        thread_group_id: candidate.start.thread_group_id,
        process_start_time_ticks: candidate.process_start_time_ticks,
        file_descriptor,
        device: candidate.device.clone(),
        operation,
        result,
        confidence: CaptureConfidence::Confirmed,
        owner: CaptureOwner::Direct,
    };
    if event.validate().is_ok() {
        let mut active = shared.active.write().await;
        if operation == DirectCaptureOperation::StreamStarted {
            active.insert(key, event.clone());
        } else {
            active.remove(&key);
        }
        let _ = shared.messages.send(RoutedMessage {
            user_id: Some(user_id),
            message: ObserverMessage::Capture {
                event: Box::new(event),
            },
        });
    }
}

async fn record_suppression(
    shared: &SharedStatus,
    user_id: u32,
    owner: CaptureOwner,
    change: Option<(CandidateKey, DirectCaptureOperation)>,
) {
    let mut all = shared.diagnostics.write().await;
    let diagnostics = {
        let user = all.entry(user_id).or_default();
        let diagnostics = &mut user.counters;
        match owner {
            CaptureOwner::BrokerOwned => {
                diagnostics.suppressed_broker_events =
                    diagnostics.suppressed_broker_events.saturating_add(1);
            }
            CaptureOwner::Unknown | CaptureOwner::Direct => {
                if let Some((key, operation)) = change {
                    if operation == DirectCaptureOperation::StreamStarted {
                        user.unknown.insert(key);
                    } else {
                        user.unknown.remove(&key);
                    }
                    diagnostics.unknown_camera_activity = !user.unknown.is_empty();
                }
                diagnostics.suppressed_unknown_events =
                    diagnostics.suppressed_unknown_events.saturating_add(1);
            }
        }
        *diagnostics
    };
    let _ = shared.messages.send(RoutedMessage {
        user_id: Some(user_id),
        message: ObserverMessage::Diagnostics { diagnostics },
    });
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

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn status() -> SharedStatus {
        SharedStatus {
            active: RwLock::default(),
            availability: RwLock::new((ObserverAvailability::Available, String::new())),
            messages: broadcast::channel(4).0,
            diagnostics: RwLock::default(),
        }
    }

    async fn publish(
        shared: &SharedStatus,
        user: u32,
        fd: i32,
        time: u64,
        op: DirectCaptureOperation,
    ) {
        let candidate = candidate(fd, time);
        publish_candidate(shared, user, &candidate, op, time, 0).await;
    }

    fn candidate(fd: i32, time: u64) -> Candidate {
        Candidate {
            process: process_fd(std::process::id()).unwrap(),
            start: KernelEvent {
                timestamp_ns: time,
                process_id: 42,
                thread_group_id: 42,
                user_id: 1,
                file_descriptor: fd,
                operation: KernelOperation::StreamStarted,
                result: 0,
            },
            process_start_time_ticks: 100,
            owner: CaptureOwner::Direct,
            device: PhysicalCameraId {
                major: 81,
                minor: 0,
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn exit_notification_identifies_only_the_exited_process() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let key = CandidateKey {
            user_id: 1,
            thread_group_id: child.id(),
            file_descriptor: 3,
        };
        let mut stream = candidate(3, 10);
        stream.process = process_fd(child.id()).unwrap();
        child.wait().unwrap();
        let live = CandidateKey {
            thread_group_id: std::process::id(),
            ..key
        };
        let candidates = BTreeMap::from([(key, stream), (live, candidate(3, 5))]);
        let exited = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            wait_for_exit(&candidates),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(exited, key);
    }

    #[tokio::test]
    async fn reconnect_replays_only_own_streams_in_time_order_then_live_events() {
        let shared = status();
        let start = DirectCaptureOperation::StreamStarted;
        publish(&shared, 1, 5, 10, start).await;
        publish(&shared, 2, 4, 11, start).await;
        publish(&shared, 1, 3, 12, start).await;
        let (snapshot, mut live) = shared.subscribe(1).await;
        publish(&shared, 1, 5, 13, DirectCaptureOperation::DeviceClosed).await;
        let descriptors: Vec<_> = snapshot
            .iter()
            .filter_map(|m| match m {
                ObserverMessage::Capture { event } => Some(event.file_descriptor),
                _ => None,
            })
            .collect();
        assert_eq!(descriptors, [5, 3]);
        assert!(
            matches!(live.try_recv().unwrap().message,ObserverMessage::Capture{event} if event.operation == DirectCaptureOperation::DeviceClosed)
        );
        assert_eq!(shared.subscribe(1).await.0.len(), 3);
        set_availability(&shared, ObserverAvailability::BackendLost, "lost").await;
        assert_eq!(shared.subscribe(1).await.0.len(), 2);
    }

    #[tokio::test]
    async fn unknown_warning_tracks_only_current_streams_for_this_user() {
        let shared = status();
        let key = CandidateKey {
            user_id: 1,
            thread_group_id: 42,
            file_descriptor: 3,
        };
        let second = CandidateKey {
            file_descriptor: 4,
            ..key
        };
        for (stream, op, expected) in [
            (key, DirectCaptureOperation::StreamStarted, true),
            (key, DirectCaptureOperation::StreamStarted, true),
            (second, DirectCaptureOperation::StreamStarted, true),
            (key, DirectCaptureOperation::StreamStopped, true),
            (second, DirectCaptureOperation::ProcessExited, false),
        ] {
            record_suppression(&shared, 1, CaptureOwner::Unknown, Some((stream, op))).await;
            assert_eq!(
                shared.diagnostics.read().await[&1]
                    .counters
                    .unknown_camera_activity,
                expected
            );
            assert!(
                matches!(shared.subscribe(2).await.0[1],ObserverMessage::Diagnostics{diagnostics} if !diagnostics.unknown_camera_activity)
            );
        }
        record_suppression(&shared, 1, CaptureOwner::Unknown, None).await;
        let counters = shared.diagnostics.read().await[&1].counters;
        assert!(!counters.unknown_camera_activity);
        assert!(counters.suppressed_unknown_events > 0);
    }

    #[tokio::test]
    async fn slow_client_can_resubscribe_after_burst_and_exit() {
        let shared = status();
        let (_, mut slow) = shared.subscribe(1).await;
        for i in 1..=1000 {
            publish(&shared, 1, 3, 2 * i, DirectCaptureOperation::StreamStarted).await;
            publish(
                &shared,
                1,
                3,
                2 * i + 1,
                DirectCaptureOperation::ProcessExited,
            )
            .await;
        }
        assert!(matches!(
            slow.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        assert_eq!(shared.subscribe(1).await.0.len(), 2);
    }
}
