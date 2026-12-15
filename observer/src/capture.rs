// Translate the kernel’s operation codes into protocol transitions.
use super::bpf::KernelOperation;
// Use observer state and services from the parent module.
use super::{
    // Keep kernel observations, process watches and stream identities together.
    Candidate,
    // Match each ending to its original stream.
    CandidateKey,
    // Read the raw metadata used to verify a start.
    KernelEvent,
    // Keep process lifetime separate from stream lifetime.
    ProcessFd,
    // Address each outgoing update to its intended user.
    RoutedMessage,
    // Synchronize replay state with live subscribers.
    SharedStatus,
    // Resolve ownership and report backend health through shared helpers.
    TrustedBrokerPolicy,
    // Check tracking maps and reader health.
    bpf,
    // Resolve process and camera metadata.
    identity,
    // Register a process exit watch.
    process_fd,
    // Report interruption and recovery.
    set_availability,
};
// Use the daemon’s capture vocabulary for outgoing messages.
use camera_core::{
    // Describe confirmed activity and the owner entitled to a session.
    CaptureConfidence,
    // Decide whether a stream may carry an app label.
    CaptureOwner,
    // Represent a validated direct observation.
    DirectCaptureEvent,
    // Distinguish starts, stops and interruptions.
    DirectCaptureOperation,
    // Include the negotiated schema and health updates.
    OBSERVER_SCHEMA_VERSION,
    // Describe backend health independently of activity.
    ObserverAvailability,
    // Wrap updates in the private wire protocol.
    ObserverMessage,
};
// Keep entries sorted by key for deterministic traversal.
use std::collections::BTreeMap;
// Keep shared resources alive until the last owner releases them.
use std::sync::Arc;
// Receive observations from all kernel reader tasks.
use tokio::sync::mpsc;

/// Reconcile kernel events with process exits, device changes and recovery checks. One task owns
/// the candidate map so these transitions cannot mutate a stream concurrently.
///
/// Run once after attachment. Use incoming and attached from the same attempt, shared from the
/// server and policy from validated startup configuration.
///
/// Returns a tracking, process or reader error if the supervisor must restart observation.
pub(super) async fn process_kernel_events(
    // Drain the bounded queue for the current attachment.
    mut incoming: mpsc::Receiver<KernelEvent>,
    // Update the state used for daemon subscriptions.
    shared: &SharedStatus,
    // Classify each verified executable against the installed policy.
    policy: &TrustedBrokerPolicy,
    // Consult the live kernel maps throughout monitoring.
    attached: &mut bpf::AttachedBpf,
    // Propagate terminal tracking failures to the service supervisor.
) -> Result<(), bpf::BpfError> {
    // Keep both attributable and suppressed streams until they end.
    let mut candidates = BTreeMap::<CandidateKey, Candidate>::new();
    // Delay device monitoring until there is something to remove.
    let mut devices = None;
    // Sample loss counters and reader liveness once per second.
    let mut health = tokio::time::interval(std::time::Duration::from_secs(1));
    // Skip missed checks instead of running a burst after a delay.
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Remember the latest kernel timestamp for synthetic transitions.
    let mut last_timestamp = 0_u64;
    // Keep handling work until shutdown or a terminal error.
    loop {
        // Stop watching devices when the last stream ends.
        if candidates.is_empty() {
            // Drop the notification descriptor while idle.
            devices = None;
        // Open one watch when tracking resumes.
        } else if devices.is_none() {
            // Use local directory notifications for device changes.
            devices = Some(super::watch::Directory::new(
                // Watch the local udev database for updates.
                "/run/udev/data",
                // Recheck sysfs every second if notifications are unavailable.
                std::time::Duration::from_secs(1),
            ));
        }
        // Wait for the next event or maintenance task.
        let raw = tokio::select! {
            // Treat loss of all kernel senders as a tracking failure.
            event = incoming.recv() => event.ok_or(bpf::BpfError::TrackingFailed)?,
            // Handle process lifetime independently of kernel buffer order.
            exited = wait_for_exit(&candidates) => {
                // Propagate a pidfd error before changing state.
                let key = exited?;
                // Take ownership while deciding whether the stream survives.
                if let Some(mut candidate) = candidates.remove(&key) {
                    // A syscall stream depends on its original process descriptor table.
                    if key.session_id == 0 {
                        // Remove the saved start from the replay map.
                        attached.discard(candidate.start);
                        // End the original process’s descriptor sessions.
                        publish_candidate(shared, key.user_id, &candidate, DirectCaptureOperation::ProcessExited, last_timestamp, 0).await;
                    // Check if the file release reached the map before its notification.
                    } else if attached.current_start(candidate.start)?.is_none() {
                        // Close immediately to avoid a spurious unknown-activity warning.
                        publish_candidate(shared, key.user_id, &candidate, DirectCaptureOperation::DeviceClosed, last_timestamp, 0).await;
                    // Handle the alternative case.
                    } else {
                        // Drop the old app label while retaining anonymous activity.
                        detach_owner(shared, &mut candidate, last_timestamp).await;
                        // Keep tracking the file until its stop or release.
                        candidates.insert(key, candidate);
                    }
                }
                // Skip the rest of this iteration.
                continue;
            }
            // Check reader health even when no events arrive.
            _ = health.tick() => {
                // Distinguish a replayable gap from a terminal failure.
                if attached.needs_replay()? {
                    // Rebuild the complete candidate set from current starts.
                    restore_streams(shared, policy, attached, &mut candidates, &mut last_timestamp).await?;
                }
                // Skip the rest of this iteration.
                continue;
            }
            // Wait for device changes alongside the kernel reader.
            () = async {
                // Check whether a device watch is currently needed.
                match &mut devices {
                    // Wake on a change or periodic reconciliation.
                    Some(watch) => watch.changed().await,
                    // Keep this branch asleep while no stream exists.
                    None => std::future::pending().await,
                }
            // Reconcile after the watch completes.
            } => {
                // Remove candidates whose device disappeared or changed generation.
                remove_missing_devices(shared, &mut candidates, last_timestamp, attached).await;
                // Skip the rest of this iteration.
                continue;
            }
        };
        // Never move the synthetic event clock backwards.
        last_timestamp = last_timestamp.max(raw.timestamp_ns);
        // Dispatch by the verified operation.
        match raw.operation {
            // Confirm that a start still represents current activity.
            KernelOperation::StreamStarted => {
                // Per-CPU buffers can deliver an old start after a close or descriptor reuse.
                // Consult the attachment that delivered the event.
                if attached
                    // Look up the live start for this key.
                    .current_start(raw)?
                    // Require the same start timestamp to exclude descriptor reuse.
                    .is_some_and(|start| start.timestamp_ns == raw.timestamp_ns)
                {
                    // Verify the stream and route the resulting activity.
                    start_stream(shared, policy, raw, &mut candidates, attached).await?;
                }
            }
            // Both endings consume the tracked candidate.
            KernelOperation::StreamStopped | KernelOperation::DeviceClosed => {
                // Reconstruct the original lookup key.
                let key = CandidateKey {
                    // Keep user ownership isolated.
                    user_id: raw.user_id,
                    // Use the initiating thread group.
                    thread_group_id: raw.thread_group_id,
                    // Match the process-local descriptor for syscall events.
                    file_descriptor: raw.file_descriptor,
                    // Match the independent file ID for targeted events.
                    session_id: raw.session_id,
                };
                // Check the timestamp before consuming any state.
                if candidates
                    // Find the candidate that currently owns this slot.
                    .get(&key)
                    // A newer start makes this ending stale.
                    .is_some_and(|candidate| candidate.start.timestamp_ns > raw.timestamp_ns)
                {
                    // Skip the rest of this iteration.
                    continue;
                }
                // Ignore duplicate endings when no candidate remains.
                if let Some(candidate) = candidates.remove(&key) {
                    // Preserve the distinction between stopping and closing.
                    let operation = if raw.operation == KernelOperation::StreamStopped {
                        // The application explicitly stopped capture.
                        DirectCaptureOperation::StreamStopped
                    // Handle the alternative case.
                    } else {
                        // The tracked descriptor or open file was released.
                        DirectCaptureOperation::DeviceClosed
                    };
                    // Deliver the ending under the original ownership classification.
                    publish_candidate(
                        // Update the shared replay state.
                        shared,
                        // Route the change to the initiating user.
                        raw.user_id,
                        // Retain the original identity through the end.
                        &candidate,
                        // Use the reason derived from the hook.
                        operation,
                        // Preserve the actual kernel completion time.
                        raw.timestamp_ns,
                        // Pass the observed return value for validation.
                        raw.result,
                    )
                    // Wait for this operation before continuing.
                    .await;
                }
            }
        }
    }
}

// Only tracked streams register readiness. Dropping a candidate drops its pidfd.
/// Wait for the first tracked process to exit without a scheduler hook. Register interest only in
/// live pidfds and leave anonymous file sessions alone.
///
/// Pass the current candidates map to the event loop’s select operation. Recreate this wait when
/// the map changes so new watches participate.
///
/// Returns the first ready key or a readiness error. With no live watches it stays pending.
async fn wait_for_exit(
    // Borrow the current candidates for this wait.
    candidates: &BTreeMap<CandidateKey, Candidate>,
    // Return the matching key or a readiness error.
) -> std::io::Result<CandidateKey> {
    // Distinguish readiness from a registered wait.
    use std::task::Poll;
    // Use Tokio’s task waker for all watched processes.
    std::future::poll_fn(|cx| {
        // Look for a ready descriptor among current streams.
        for (key, candidate) in candidates {
            // Skip files whose original process is already gone.
            let Some(process) = &candidate.process else {
                // Skip the rest of this iteration.
                continue;
            };
            // Register the current task and check for process exit.
            if let Poll::Ready(result) = process.poll_read_ready(cx) {
                // Return the key instead of retaining a borrowed descriptor.
                return Poll::Ready(result.map(|_| *key));
            }
        }
        // Sleep until a descriptor wakes this task.
        Poll::Pending
    })
    // Pass the asynchronous result back to the caller.
    .await
}

/// Resolve a new start and compare it with the stream already occupying its slot. Recheck the
/// kernel map after filesystem lookups so an intervening close cannot resurrect a session.
///
/// Pass shared status, the validated policy, the raw start, the mutable candidates map and its
/// attached backend. Use for both live starts and recovery.
///
/// Returns success after handling or ignoring a stale observation, or an error when process
/// monitoring or kernel lookup fails.
async fn start_stream(
    // Publish validated updates to this shared state.
    shared: &SharedStatus,
    // Use the installed broker rules when resolving ownership.
    policy: &TrustedBrokerPolicy,
    // Inspect the metadata recorded at start.
    raw: KernelEvent,
    // Replace or retain the entry under its original key.
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    // Confirm the start against the live tracking map.
    attached: &mut bpf::AttachedBpf,
    // Return tracking failures while treating stale events as harmless.
) -> Result<(), bpf::BpfError> {
    // Use the start timestamp for any replacement transition.
    let timestamp = raw.timestamp_ns;
    // Build the same lookup key used by stop handling.
    let key = CandidateKey {
        // Keep the user boundary in the key.
        user_id: raw.user_id,
        // Distinguish descriptor tables by process.
        thread_group_id: raw.thread_group_id,
        // Select the original descriptor when available.
        file_descriptor: raw.file_descriptor,
        // Separate independent open-file sessions.
        session_id: raw.session_id,
    };
    // Pin the initiating process before collecting metadata.
    let next = match process_fd(raw.thread_group_id) {
        // Pass the live pidfd into identity resolution.
        Ok(process) => build_candidate(raw, policy, Some(process)),
        // Check for an ordinary process exit during delivery.
        Err(error)
            // Recognize a missing process reported by standard I/O.
            if error.kind() == std::io::ErrorKind::NotFound
                // Also recognize the Linux no-such-process error.
                || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            // Let file-based tracking retain activity without a process.
            build_candidate(raw, policy, None)
        }
        // Propagate other pidfd failures instead of hiding them.
        Err(error) => return Err(error.into()),
    };
    // The fd can be closed or reused during procfs and sysfs lookups.
    // Recheck kernel state after procfs and sysfs work.
    if attached
        // Find the latest start in this slot.
        .current_start(raw)?
        // Detect either removal or replacement.
        .is_none_or(|current| current.timestamp_ns != raw.timestamp_ns)
    {
        // Discard this stale delivery without touching the newer state.
        return Ok(());
    }
    // A delayed close can arrive after this descriptor has been reused.
    // Check for an older candidate with this same key.
    if let Some(previous) = candidates.get(&key) {
        // Ignore a duplicate or out-of-order start.
        if previous.start.timestamp_ns >= raw.timestamp_ns {
            // Leave the current candidate intact.
            return Ok(());
        }
        // End the previous identity if the new one is missing or different.
        if next.as_ref().is_none_or(|current| {
            // Detect process ID reuse.
            previous.process_start_time_ticks != current.process_start_time_ticks
                // Check the device class.
                || previous.device.major != current.device.major
                // Check which node within the class was selected.
                || previous.device.minor != current.device.minor
                // Detect hardware replacement at the same device number.
                || previous.generation != current.generation
                // Do not carry direct attribution across an ownership change.
                || previous.owner != current.owner
        }) {
            // End the previous observation before publishing a replacement.
            publish_candidate(
                // Remove it from the shared snapshot.
                shared,
                // Use the same user partition as the matching key.
                raw.user_id,
                // Send the identity that originally started.
                previous,
                // Represent replacement as closure of the previous stream.
                DirectCaptureOperation::DeviceClosed,
                // Order the closure at the new start boundary.
                timestamp,
                // Supply a successful synthetic completion.
                0,
            )
            // Wait for this operation before continuing.
            .await;
            // Drop the old candidate and its process reference.
            candidates.remove(&key);
        }
    }
    // Continue only with a resolved device.
    if let Some(mut candidate) = next {
        // Share only after validating the new pidfd and process lifetime.
        // Search for a suitable watch already held by another stream.
        if let Some(existing) = candidates.values().find(|other| {
            // Require the same process number.
            other.start.thread_group_id == raw.thread_group_id
                // Never share process watches across users.
                && other.start.user_id == raw.user_id
                // Check birth time to exclude a recycled PID.
                && other.process_start_time_ticks == candidate.process_start_time_ticks
                // Only reuse a watch that still exists.
                && other.process.is_some()
        }) {
            // Replace the temporary pidfd with a shared reference.
            candidate.process.clone_from(&existing.process);
        }
        // Route the verified start according to its owner.
        publish_candidate(
            // Update the same snapshot used for reconnects.
            shared,
            // Keep activity scoped to its original UID.
            raw.user_id,
            // Use the newly checked identity.
            &candidate,
            // Mark this observation as a start.
            DirectCaptureOperation::StreamStarted,
            // Preserve the kernel start time.
            timestamp,
            // Include the successful return value.
            raw.result,
        )
        // Wait for this operation before continuing.
        .await;
        // Keep the candidate for subsequent exit and release handling.
        candidates.insert(key, candidate);
    // Handle the alternative case.
    } else {
        // Exclude an unverifiable start from later replay.
        attached.discard(raw);
        // Count the unresolved observation without claiming an active device.
        record_suppression(shared, raw.user_id, CaptureOwner::Unknown, None).await;
    }
    // Report successful completion.
    Ok(())
}

/// Rebuild stream state from the active kernel map after a delivery gap. Signal interruption first
/// and reuse the normal validation path so recovery applies the same ownership checks as live
/// traffic.
///
/// Pass shared state, policy, the attached maps, mutable candidates and the mutable timestamp
/// watermark. Call after a recoverable loss while the same attachment remains active.
///
/// Returns success after announcing recovery or an error if the snapshot or a restored start cannot
/// be processed.
async fn restore_streams(
    // Publish interruption and recovery to all subscribers.
    shared: &SharedStatus,
    // Reapply the same broker rules to saved observations.
    policy: &TrustedBrokerPolicy,
    // Use the current attachment as the replay source.
    attached: &mut bpf::AttachedBpf,
    // Replace stale candidates in the monitor’s working set.
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    // Advance the synthetic clock as starts are restored.
    timestamp: &mut u64,
    // Propagate snapshot or tracking failure to the service.
) -> Result<(), bpf::BpfError> {
    // Explain why clients will see a temporary interruption.
    tracing::warn!("lost kernel events; restoring active streams");
    // Invalidate published state before building a replacement.
    set_availability(
        // Use the common availability channel.
        shared,
        // Mark observations as temporarily unreliable.
        ObserverAvailability::BackendLost,
        // Explain that the active map is being reconciled.
        "resynchronizing kernel capture state",
    )
    // Wait for this operation before continuing.
    .await;
    // Drop stale watches and identities.
    candidates.clear();
    // Visit saved starts in timestamp order.
    for start in attached.snapshot()? {
        // Account for changes that occurred during snapshot collection.
        if attached
            // Look up the same key again.
            .current_start(start)?
            // Skip records that have stopped or been replaced.
            .is_none_or(|current| current.timestamp_ns != start.timestamp_ns)
        {
            // Skip the rest of this iteration.
            continue;
        }
        // Keep synthetic endings at least as recent as restored starts.
        *timestamp = (*timestamp).max(start.timestamp_ns);
        // Verify current ownership before exposing a recovered stream.
        start_stream(shared, policy, start, candidates, attached).await?;
    }
    // Announce recovery only after every retained start was processed.
    set_availability(
        // Use the same status store as the interruption.
        shared,
        // Mark live monitoring available again.
        ObserverAvailability::Available,
        // Indicate that the snapshot was rebuilt.
        "kernel capture state recovered",
    )
    // Wait for this operation before continuing.
    .await;
    // Report successful completion.
    Ok(())
}

/// Recheck the sysfs generation of active devices after a notification or deadline. Collect keys
/// before mutation so several streams on a removed device can be ended safely.
///
/// Pass shared state, mutable candidates, the latest `timestamp_monotonic_ns` and the attached
/// backend. Run after a device notification or reconciliation deadline.
///
/// Returns unit after processing each missing generation and attempting to clear its kernel entry.
async fn remove_missing_devices(
    // Send removal events to existing and future clients.
    shared: &SharedStatus,
    // Inspect only the currently tracked devices.
    candidates: &mut BTreeMap<CandidateKey, Candidate>,
    // Time removals against the latest kernel observation.
    timestamp_monotonic_ns: u64,
    // Forget removed starts in the replay map.
    attached: &mut bpf::AttachedBpf,
) {
    // Build a list of streams that have lost their device.
    let removed = candidates
        // Read each candidate without modifying the map.
        .iter()
        // Match missing nodes and replacements at the same number.
        .filter(|(_, candidate)| identity::removed(&candidate.device, candidate.generation))
        // Copy the key so the lookup borrow can end.
        .map(|(key, _)| *key)
        // Finish scanning before publishing any changes.
        .collect::<Vec<_>>();
    // Handle each affected stream separately.
    for key in removed {
        // Take the original device and process information.
        if let Some(candidate) = candidates.remove(&key) {
            // Prevent an unplugged stream from returning on replay.
            attached.discard(candidate.start);
            // Notify the owning user or clear anonymous activity.
            publish_candidate(
                // Update shared stream state.
                shared,
                // Select the original UID.
                key.user_id,
                // Preserve the identity of the removed device.
                &candidate,
                // Distinguish interruption from an ordinary stop.
                DirectCaptureOperation::DeviceRemoved,
                // Use the supplied observation time.
                timestamp_monotonic_ns,
                // Removal has no failing syscall result.
                0,
            )
            // Wait for this operation before continuing.
            .await;
        }
    }
}

/// Resolve a device and attribute it only when two process snapshots agree. A file-based stream may
/// outlive its initiator, so preserve verified device activity when the process can no longer be
/// identified.
///
/// Pass the raw start, active policy and an optional process descriptor. Use a missing process only
/// when the initiator disappeared during delivery.
///
/// Returns a verified device candidate, possibly anonymous, or no value when tracking cannot be
/// justified.
fn build_candidate(
    // Use the kernel observation as the source of IDs.
    raw: KernelEvent,
    // Consult the broker policy after resolving executable identity.
    policy: &TrustedBrokerPolicy,
    // Allow the initiating process to have disappeared.
    process: Option<ProcessFd>,
    // Return no candidate if device or required descriptor identity is unavailable.
) -> Option<Candidate> {
    // Define the same lookup for the before and after checks.
    let snapshot =
        // Check the thread group, real UID and optional descriptor together.
        || identity::process_identity(raw.thread_group_id, raw.user_id, raw.file_descriptor);
    // Only inspect the process when a pidfd was obtained.
    let before = process.as_ref().and_then(|_| snapshot());
    // Require a verified camera node and remember its generation.
    let (device, generation) = identity::physical_camera(raw).ok()?;
    // Begin with a device whose owner is unverified.
    let mut candidate = Candidate {
        // Defer attaching an exit watch until identity is stable.
        process: None,
        // Retain the original kernel observation.
        start: raw,
        // Reserve zero for missing process identity.
        process_start_time_ticks: 0,
        // Keep the resolved device metadata.
        device,
        // Remember which sysfs object was observed.
        generation,
        // Avoid a direct label until verification succeeds.
        owner: CaptureOwner::Unknown,
    };
    // Attempt attribution only with an initial process snapshot.
    if let Some(before) = before {
        // Check whether the executable could be identified.
        let owner = if before.executable.is_some() {
            // Apply trusted-path and file identity rules.
            policy.classify_process(raw.thread_group_id)
        // Handle the alternative case.
        } else {
            // Leave activity anonymous without an executable.
            CaptureOwner::Unknown
        };
        // Syscall starts rely on the descriptor and process snapshots.
        let same_process = raw.session_id == 0
            // For targeted starts widen the kernel birth time before multiplying.
            || u128::from(raw.leader_start_ns)
                // Scale by the host clock tick rate.
                * u128::from(rustix::param::clock_ticks_per_second())
                // Convert nanoseconds to whole process ticks.
                / 1_000_000_000
                // Compare with the start time read from procfs.
                == u128::from(before.ticks);
        // Confirm that the process and descriptor stayed stable through lookup.
        if same_process && snapshot().as_ref() == Some(&before) {
            // Share the verified lifetime watch with other matching streams.
            candidate.process = process.map(Arc::new);
            // Keep the confirmed start time for daemon validation.
            candidate.process_start_time_ticks = before.ticks;
            // Commit the verified ownership decision.
            candidate.owner = owner;
            // Return the attributed or explicitly unknown stream.
            return Some(candidate);
        }
    }
    // A surviving open file can outlive the process that started capture.
    // Only an independent file observation can survive loss of process identity.
    (raw.session_id != 0).then_some(candidate)
}

/// Remove an exited app’s label from a file that is still active. Close the direct session first
/// and then mark the same file as anonymous until the kernel reports its final release.
///
/// Pass shared status, the mutable file candidate and the transition time. Call only when the
/// original process has exited but the kernel still tracks the file.
///
/// Returns unit after releasing the pidfd and updating attribution. The caller must retain the
/// candidate for final release.
async fn detach_owner(shared: &SharedStatus, candidate: &mut Candidate, time: u64) {
    // Release the process watch without releasing the file candidate.
    candidate.process = None;
    // Only a directly attributed stream needs a label transition.
    if candidate.owner == CaptureOwner::Direct {
        // Preserve routing to the initiating user.
        let uid = candidate.start.user_id;
        // End the attributed view of this stream.
        publish_candidate(
            // Remove the old snapshot entry.
            shared,
            // Send to the original user.
            uid,
            // Use the still-attributed identity for the ending.
            candidate,
            // Close only this application session.
            DirectCaptureOperation::DeviceClosed,
            // Use the last observed kernel time.
            time,
            // Mark the synthetic transition successful.
            0,
        )
        // Wait for this operation before continuing.
        .await;
        // Prevent further events from exposing a stale app name.
        candidate.owner = CaptureOwner::Unknown;
        // Register anonymous activity for the surviving file.
        publish_candidate(
            // Update the suppression counters.
            shared,
            // Keep anonymous activity scoped to this UID.
            uid,
            // Use the same open-file key.
            candidate,
            // Insert the key into the current unknown set.
            DirectCaptureOperation::StreamStarted,
            // Keep both parts of the transition together in time.
            time,
            // No additional syscall took place.
            0,
        )
        // Wait for this operation before continuing.
        .await;
    }
}

/// Route one transition to the appropriate user. Direct streams update the replay map and broadcast
/// a validated event, while other streams only affect anonymous diagnostics.
///
/// Pass shared state, the routing `user_id`, original candidate, operation, `timestamp_monotonic_ns`
/// and result. Keep the candidate’s original identity for ending events.
///
/// Returns unit after routing or suppression. Invalid direct records never enter the replay map.
async fn publish_candidate(
    // Keep replay state and live subscriptions synchronized.
    shared: &SharedStatus,
    // Use the UID established at the start of capture.
    user_id: u32,
    // Read the original identity and ownership decision.
    candidate: &Candidate,
    // Describe the new state transition.
    operation: DirectCaptureOperation,
    // Specify when this particular transition occurred.
    timestamp_monotonic_ns: u64,
    // Preserve the operation result for protocol checks.
    result: i64,
) {
    // Build a stable key even when the outgoing event omits its descriptor.
    let key = CandidateKey {
        // Use the authenticated routing partition.
        user_id,
        // Keep the original process ID.
        thread_group_id: candidate.start.thread_group_id,
        // Retain the original descriptor for internal removal.
        file_descriptor: candidate.start.file_descriptor,
        // Preserve the open-file token when available.
        session_id: candidate.start.session_id,
    };
    // Separate anonymous and broker activity from attributed sessions.
    if candidate.owner != CaptureOwner::Direct {
        // Report the change through aggregate diagnostics only.
        record_suppression(shared, user_id, candidate.owner, Some((key, operation))).await;
        // Stop here without doing any further work.
        return;
    }
    // A process exit applies to the whole process.
    let file_descriptor = if operation == DirectCaptureOperation::ProcessExited {
        // Mark the descriptor as inapplicable for that event.
        -1
    // Handle the alternative case.
    } else {
        // Preserve the descriptor or file-based sentinel for other operations.
        candidate.start.file_descriptor
    };
    // Construct the record shared with the user daemon.
    let event = DirectCaptureEvent {
        // Identify the exact private protocol format.
        schema_version: OBSERVER_SCHEMA_VERSION,
        // Use the transition timestamp supplied by the caller.
        timestamp_monotonic_ns,
        // Remember the thread that started the stream.
        process_id: candidate.start.process_id,
        // Use the process leader for app lookup.
        thread_group_id: candidate.start.thread_group_id,
        // Let the daemon detect PID reuse.
        process_start_time_ticks: candidate.process_start_time_ticks,
        // Include the operation-specific descriptor.
        file_descriptor,
        // Retain the opaque ID across every file transition.
        session_id: candidate.start.session_id,
        // Copy only the verified device metadata.
        device: candidate.device.clone(),
        // Tell the daemon which transition to apply.
        operation,
        // Allow the receiver to verify the result.
        result,
        // Distinguish confirmed capture from merely opening a device.
        confidence: CaptureConfidence::Confirmed,
        // Only verified direct events reach this branch.
        owner: CaptureOwner::Direct,
    };
    // Check the same contract enforced by the receiver.
    if event.validate().is_ok() {
        // Keep the snapshot stable until the broadcast is queued.
        let mut active = shared.active.write().await;
        // Only a start creates or refreshes a replay entry.
        if operation == DirectCaptureOperation::StreamStarted {
            // Retain a copy for clients that reconnect.
            active.insert(key, event.clone());
        // Handle the alternative case.
        } else {
            // End the matching replay entry.
            active.remove(&key);
        }
        // Notify current subscribers even when the state was already known.
        let _ = shared.messages.send(RoutedMessage {
            // Restrict delivery to the UID that owns the observation.
            user_id: Some(user_id),
            // Wrap the validated event in the capture variant.
            message: ObserverMessage::Capture {
                // Store the larger event behind a pointer.
                event: Box::new(event),
            },
        });
    }
}

/// Count observations that cannot be published as direct app sessions. Keep anonymous activity set
/// until its last known stream ends and broadcast only the user’s aggregate values.
///
/// Pass shared state, the affected `user_id`, the owner category and an optional change containing
/// the stream key and operation. Omit change for a count-only observation.
///
/// Returns unit after updating the user’s totals and attempting a diagnostics broadcast.
async fn record_suppression(
    // Update the shared per-user diagnostics.
    shared: &SharedStatus,
    // Select the affected user’s counters.
    user_id: u32,
    // Choose the broker or unknown accounting path.
    owner: CaptureOwner,
    // Supply a key and transition only when a stream can be tracked.
    change: Option<(CandidateKey, DirectCaptureOperation)>,
) {
    // Serialize counter and unknown-set changes with subscription snapshots.
    let mut all = shared.diagnostics.write().await;
    // Copy the outgoing counters after finishing the mutation.
    let diagnostics = {
        // Create a user record on its first observation.
        let user = all.entry(user_id).or_default();
        // Borrow the counters separately from the set of open files.
        let diagnostics = &mut user.counters;
        // Distinguish trusted broker events from unattributed activity.
        match owner {
            // Keep broker use out of the unknown-activity warning.
            CaptureOwner::BrokerOwned => {
                // Update the cumulative broker total.
                diagnostics.suppressed_broker_events =
                    // Saturate rather than wrapping after a long service lifetime.
                    diagnostics.suppressed_broker_events.saturating_add(1);
            }
            // Count other suppressed observations conservatively.
            CaptureOwner::Unknown | CaptureOwner::Direct => {
                // Only a known key can affect the active warning.
                if let Some((key, operation)) = change {
                    // Treat a start as evidence of current activity.
                    if operation == DirectCaptureOperation::StreamStarted {
                        // Use a set so duplicate starts remain idempotent.
                        user.unknown.insert(key);
                    // Handle the alternative case.
                    } else {
                        // Clear only the stream that actually ended.
                        user.unknown.remove(&key);
                    }
                    // Keep the warning visible if another unknown stream remains.
                    diagnostics.unknown_camera_activity = !user.unknown.is_empty();
                }
                // Update the cumulative unknown-event total.
                diagnostics.suppressed_unknown_events =
                    // Preserve the maximum count on overflow.
                    diagnostics.suppressed_unknown_events.saturating_add(1);
            }
        }
        // Copy the public fields without any private stream keys.
        *diagnostics
    };
    // Send the latest counters to connected clients.
    let _ = shared.messages.send(RoutedMessage {
        // Limit the update to the affected UID.
        user_id: Some(user_id),
        // Expose aggregate information without executable or device identity.
        message: ObserverMessage::Diagnostics { diagnostics },
    });
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Test recovery and routing with synthetic camera records.
mod recovery_tests {
    // Use the same private helpers as the production path.
    use super::*;
    // Build test device identities without opening camera hardware.
    use camera_core::PhysicalCameraId;
    // Use the production locking and broadcast semantics in fixtures.
    use tokio::sync::{RwLock, broadcast};

    /// Create an empty, healthy observer for recovery tests. The small channel makes it easy to
    /// simulate a client falling behind.
    ///
    /// Call without arguments inside a test before publishing events. Use a separate fixture for
    /// each independent scenario.
    ///
    /// Returns an empty shared store with available status and a four-message channel.
    fn status() -> SharedStatus {
        // Construct the same shared store the server reads.
        SharedStatus {
            // Start with no replayable sessions.
            active: RwLock::default(),
            // Allow subscriptions to see active streams immediately.
            availability: RwLock::new((ObserverAvailability::Available, String::new())),
            // Keep only four updates to make lag deterministic.
            messages: broadcast::channel(4).0,
            // Start each test with fresh per-user counters.
            diagnostics: RwLock::default(),
        }
    }

    /// Inject a synthetic direct transition through the normal publisher. Tests can vary routing,
    /// ordering and the ending operation without attaching BPF.
    ///
    /// Pass the test’s shared store, target user, synthetic fd, observation time and transition op.
    /// Await each call to preserve fixture order.
    ///
    /// Returns unit after the production publisher handles the synthetic event.
    async fn publish(
        // Reuse the current test’s snapshot.
        shared: &SharedStatus,
        // Select the user whose client should receive the event.
        user: u32,
        // Identify the synthetic descriptor.
        fd: i32,
        // Provide an explicit ordering timestamp.
        time: u64,
        // Choose the operation under test.
        op: DirectCaptureOperation,
    ) {
        // Create the matching synthetic stream.
        let candidate = candidate(fd, time);
        // Pass a successful result through production validation.
        publish_candidate(shared, user, &candidate, op, time, 0).await;
    }

    /// Build a direct stream fixture with a real process watch and synthetic device metadata. The
    /// test process keeps the descriptor readable only on exit and no camera access is needed.
    ///
    /// Pass the synthetic fd and kernel start time inside a Tokio test. Replace the default process
    /// watch when testing child exit.
    ///
    /// Returns an owned candidate with a live pidfd and synthetic camera identity. Fixture setup
    /// fails if the pidfd cannot be opened.
    fn candidate(fd: i32, time: u64) -> Candidate {
        // Construct an independently owned candidate.
        Candidate {
            // Use the test process for a live pidfd.
            process: Some(Arc::new(process_fd(std::process::id()).unwrap())),
            // Choose an initial device generation.
            generation: 1,
            // Create a successful kernel start.
            start: KernelEvent {
                // Use the caller’s deterministic timestamp.
                timestamp_ns: time,
                // Select the descriptor backend by default.
                session_id: 0,
                // Leave device lookup to the fixture’s resolved metadata.
                device: 0,
                // The syscall backend supplies no kernel birth time.
                leader_start_ns: 0,
                // Choose a synthetic capture thread.
                process_id: 42,
                // Use the same value for its process.
                thread_group_id: 42,
                // Use the first test user by default.
                user_id: 1,
                // Distinguish streams by the supplied descriptor.
                file_descriptor: fd,
                // Begin with a confirmed capture.
                operation: KernelOperation::StreamStarted,
                // Represent successful completion.
                result: 0,
            },
            // Use a nonzero process lifetime for event validation.
            process_start_time_ticks: 100,
            // Exercise the attributed event path.
            owner: CaptureOwner::Direct,
            // Describe a synthetic video node.
            device: PhysicalCameraId {
                // Use the video device major.
                major: 81,
                // Select the first node.
                minor: 0,
                // Leave optional device information unset.
                ..Default::default()
            },
        }
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Verify that an open file can remain active after its owner exits. The application session
    /// must disappear immediately and the anonymous warning must last until final release.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer open_file_survives_owner_exit_until_release`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn open_file_survives_owner_exit_until_release() {
        // Start with a clean observer snapshot.
        let shared = status();
        // Use the file-based descriptor sentinel.
        let mut stream = candidate(-1, 10);
        // Assign an independent open-file token.
        stream.start.session_id = 11;
        // Register the original direct session.
        publish_candidate(
            // Update the test snapshot.
            &shared,
            // Route to the first user.
            1,
            // Use the file-based fixture.
            &stream,
            // Simulate a successful stream start.
            DirectCaptureOperation::StreamStarted,
            // Start at the first fixture timestamp.
            10,
            // Use a zero return value.
            0,
        )
        // Wait for this operation before continuing.
        .await;
        // Verify that the application session was published.
        assert_eq!(shared.active.read().await.len(), 1);
        // Simulate exit while a duplicated file remains open.
        detach_owner(&shared, &mut stream, 20).await;
        // Release the old process watch.
        assert!(stream.process.is_none());
        // Remove the attributed replay entry.
        assert!(shared.active.read().await.is_empty());
        // Require the following condition to hold.
        assert!(
            // Read the initiating user’s diagnostics.
            shared.diagnostics.read().await[&1]
                // Inspect only the public counters.
                .counters
                // Require an anonymous activity warning.
                .unknown_camera_activity
        );
        // Simulate the final release.
        publish_candidate(
            // Reuse the same snapshot.
            &shared,
            // Keep the original UID.
            1,
            // End the now-anonymous stream.
            &stream,
            // Report final close.
            DirectCaptureOperation::DeviceClosed,
            // Order the release after owner exit.
            30,
            // Represent successful closure.
            0,
        )
        // Wait for this operation before continuing.
        .await;
        // Require the following condition to hold.
        assert!(
            // Check that the warning cleared for this user.
            !shared.diagnostics.read().await[&1]
                // Read the public activity fields.
                .counters
                // No anonymous stream should remain.
                .unknown_camera_activity
        );
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Verify that exit readiness identifies the correct candidate. Keep one process alive while
    /// another finishes and check the returned key.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer exit_notification_identifies_only_the_exited_process`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn exit_notification_identifies_only_the_exited_process() {
        // Start a short-lived child.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        // Describe the stream associated with the child.
        let key = CandidateKey {
            // Use the first test user.
            user_id: 1,
            // Match the child’s real PID.
            thread_group_id: child.id(),
            // Select the first synthetic descriptor.
            file_descriptor: 3,
            // Use descriptor-based tracking.
            session_id: 0,
        };
        // Build the child’s stream fixture.
        let mut stream = candidate(3, 10);
        // Replace the default process watch with the child’s pidfd.
        stream.process = Some(Arc::new(process_fd(child.id()).unwrap()));
        // Ensure the child has exited before polling.
        child.wait().unwrap();
        // Build a second key for a process that stays alive.
        let live = CandidateKey {
            // Use the current test process.
            thread_group_id: std::process::id(),
            // Keep all other key fields identical.
            ..key
        };
        // Watch the exited and live processes together.
        let candidates = BTreeMap::from([(key, stream), (live, candidate(3, 5))]);
        // Bound the wait for exit readiness.
        let exited = tokio::time::timeout(
            // Allow two seconds for the readiness notification.
            std::time::Duration::from_secs(2),
            // Poll the real pidfd implementation.
            wait_for_exit(&candidates),
        )
        // Pass the asynchronous result back to the caller.
        .await
        // Require notification before the timeout.
        .unwrap()
        // Fail the test if this operation did not succeed.
        .unwrap();
        // Verify that only the child’s key was returned.
        assert_eq!(exited, key);
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Verify the boundary between replay and live delivery for one user. Interleave a different
    /// user’s activity and ensure a later close appears only on the live channel.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer reconnect_replays_only_own_streams_in_time_order_then_live_events`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn reconnect_replays_only_own_streams_in_time_order_then_live_events() {
        // Create a clean subscription store.
        let shared = status();
        // Use the start operation for all three initial records.
        let start = DirectCaptureOperation::StreamStarted;
        // Start the first user’s higher descriptor earlier.
        publish(&shared, 1, 5, 10, start).await;
        // Interleave an unrelated user’s capture.
        publish(&shared, 2, 4, 11, start).await;
        // Start the lower descriptor later.
        publish(&shared, 1, 3, 12, start).await;
        // Take the first user’s snapshot and subscribe to changes.
        let (snapshot, mut live) = shared.subscribe(1).await;
        // End the earlier stream after subscription.
        publish(&shared, 1, 5, 13, DirectCaptureOperation::DeviceClosed).await;
        // Extract only replayed descriptor numbers.
        let descriptors: Vec<_> = snapshot
            // Borrow each message from the snapshot.
            .iter()
            // Select capture records from the mixed message list.
            .filter_map(|m| match m {
                // Keep their descriptor values.
                ObserverMessage::Capture { event } => Some(event.file_descriptor),
                // Skip health and diagnostic messages.
                _ => None,
            })
            // Preserve the order supplied by replay.
            .collect();
        // Check time order and exclusion of the second user.
        assert_eq!(descriptors, [5, 3]);
        // Require the following condition to hold.
        assert!(
            // Require the next live message to be the close.
            matches!(live.try_recv().unwrap().message,ObserverMessage::Capture{event} if event.operation == DirectCaptureOperation::DeviceClosed)
        );
        // Expect health, diagnostics and the one surviving stream.
        assert_eq!(shared.subscribe(1).await.0.len(), 3);
        // Simulate loss of all kernel state.
        set_availability(&shared, ObserverAvailability::BackendLost, "lost").await;
        // Only health and diagnostics should remain.
        assert_eq!(shared.subscribe(1).await.0.len(), 2);
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Check that anonymous warnings follow the current set of streams for one UID. Duplicate
    /// starts and unrelated users must not keep the warning alive.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer unknown_warning_tracks_only_current_streams_for_this_user`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn unknown_warning_tracks_only_current_streams_for_this_user() {
        // Initialize independent diagnostics.
        let shared = status();
        // Create the first anonymous stream key.
        let key = CandidateKey {
            // Associate it with the first user.
            user_id: 1,
            // Choose a fixed synthetic process ID.
            thread_group_id: 42,
            // Select the first descriptor.
            file_descriptor: 3,
            // Use syscall-style identity.
            session_id: 0,
        };
        // Derive a second stream from the first.
        let second = CandidateKey {
            // Use a different descriptor.
            file_descriptor: 4,
            // Keep the owner and process identical.
            ..key
        };
        // Pair each transition with the expected warning state.
        for (stream, op, expected) in [
            // The first anonymous start enables the warning.
            (key, DirectCaptureOperation::StreamStarted, true),
            // Repeating that start must not double-count the key.
            (key, DirectCaptureOperation::StreamStarted, true),
            // Track another anonymous stream at the same time.
            (second, DirectCaptureOperation::StreamStarted, true),
            // Keep the warning while the second stream remains.
            (key, DirectCaptureOperation::StreamStopped, true),
            // Clear it after the last stream ends.
            (second, DirectCaptureOperation::ProcessExited, false),
        ] {
            // Apply each transition through normal suppression accounting.
            record_suppression(&shared, 1, CaptureOwner::Unknown, Some((stream, op))).await;
            // Compare the observed value with the expected result.
            assert_eq!(
                // Inspect the first user’s latest record.
                shared.diagnostics.read().await[&1]
                    // Read the aggregate values exposed to clients.
                    .counters
                    // Select the current anonymous activity flag.
                    .unknown_camera_activity,
                // Compare against the expected state for this step.
                expected
            );
            // Require the following condition to hold.
            assert!(
                // Ensure another user’s subscription stays clear.
                matches!(shared.subscribe(2).await.0[1],ObserverMessage::Diagnostics{diagnostics} if !diagnostics.unknown_camera_activity)
            );
        }
        // Count an unresolved observation without a stream key.
        record_suppression(&shared, 1, CaptureOwner::Unknown, None).await;
        // Read the resulting aggregate values.
        let counters = shared.diagnostics.read().await[&1].counters;
        // A counter increment alone must not trigger the warning.
        assert!(!counters.unknown_camera_activity);
        // Confirm the suppressed observation was still counted.
        assert!(counters.suppressed_unknown_events > 0);
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Simulate a client that stops reading during rapid start and exit cycles. After its receiver
    /// falls behind, a fresh snapshot must contain no stale streams.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer slow_client_can_resubscribe_after_burst_and_exit`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn slow_client_can_resubscribe_after_burst_and_exit() {
        // Use a short broadcast backlog.
        let shared = status();
        // Subscribe without draining any live messages.
        let (_, mut slow) = shared.subscribe(1).await;
        // Generate enough transitions to overflow the backlog.
        for i in 1..=1000 {
            // Start a new session at each even timestamp.
            publish(&shared, 1, 3, 2 * i, DirectCaptureOperation::StreamStarted).await;
            // Simulate a process exit immediately afterward.
            publish(
                // Update the same state store.
                &shared,
                // Use the same user as the start.
                1,
                // Match the stream’s descriptor.
                3,
                // Place the exit at the next odd timestamp.
                2 * i + 1,
                // End this process’s session.
                DirectCaptureOperation::ProcessExited,
            )
            // Wait for this operation before continuing.
            .await;
        }
        // Check the returned variant and its contents.
        assert!(matches!(
            // Try to consume the oldest queued update.
            slow.try_recv(),
            // Require an explicit lag indication.
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        // Reconnect and verify that only health and diagnostics remain.
        assert_eq!(shared.subscribe(1).await.0.len(), 2);
    }
}
