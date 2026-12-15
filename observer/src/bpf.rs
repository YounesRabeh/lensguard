// Only the per-CPU perf transport needs this code.
#[cfg(not(feature = "ring-buffer"))]
// Use Aya’s asynchronous reader for per-CPU events.
use aya::maps::AsyncPerfEventArray;
// Access the active stream map and loss counters through typed wrappers.
use aya::maps::{Array, HashMap, MapData};
// Support function probes and syscall tracepoints.
use aya::programs::{KProbe, TracePoint};
// Only the per-CPU perf transport needs this code.
#[cfg(not(feature = "ring-buffer"))]
// Find the CPUs that need perf readers.
use aya::util::online_cpus;
// Embed aligned objects and supply kernel type information at load time.
use aya::{Btf, Ebpf, EbpfLoader, include_bytes_aligned};
// Only the per-CPU perf transport needs this code.
#[cfg(not(feature = "ring-buffer"))]
// Reuse storage for batches of perf records.
use bytes::BytesMut;
// Coordinate loss reporting between independent readers.
use std::sync::{
    // Share the flag across task boundaries.
    Arc,
    // Signal dropped events without taking a lock.
    atomic::{AtomicBool, Ordering},
};
// Derive standard error handling for this module.
use thiserror::Error;
// Merge all readers into a bounded event channel.
use tokio::sync::mpsc;
// Keep handles for health checks and shutdown.
use tokio::task::JoinHandle;

// Let readers pass this small record by value.
#[derive(Clone, Copy, Debug)]
// Represent the checked metadata from one kernel notification.
pub struct KernelEvent {
    // Compare event order across CPU buffers.
    pub timestamp_ns: u64,
    // Identify the thread that initiated the operation.
    pub process_id: u32,
    // Identify its process for lifetime checks.
    pub thread_group_id: u32,
    // Select the local user who may receive the observation.
    pub user_id: u32,
    // Resolve the descriptor when the syscall backend supplies one.
    pub file_descriptor: i32,
    // Select the appropriate capture transition.
    pub operation: KernelOperation,
    // Preserve the signed return value for validation.
    pub result: i64,
    // Carry an opaque file-based ID or zero for syscall events.
    pub session_id: u64,
    // Compare process birth time with procfs when available.
    pub leader_start_ns: u64,
    // Keep the encoded kernel device number for file-based events.
    pub device: u32,
}

// Compare these operation codes directly and pass them by value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
// Limit incoming records to operations understood by the state machine.
pub enum KernelOperation {
    // A capture queue started successfully.
    StreamStarted,
    // A capture queue stopped successfully.
    StreamStopped,
    // The tracked descriptor closed or the file reached final release.
    DeviceClosed,
}

// Generate error formatting and conversions from the annotated variants.
#[derive(Debug, Error)]
// Distinguish kernel compatibility, attachment and runtime failures.
pub enum BpfError {
    // Point operators to the required type information.
    #[error("kernel BTF required for CO-RE at /sys/kernel/btf/vmlinux: {0}")]
    // Preserve the reason kernel metadata could not be loaded.
    KernelBtf(String),
    // Identify a failure to observe process lifetime.
    #[error("process exit monitoring failed: {0}")]
    // Convert pidfd and readiness failures into observer errors.
    Process(#[from] std::io::Error),
    // Report that the active snapshot can no longer be trusted.
    #[error("kernel tracking map or event reader failed")]
    // Request service recovery when replay alone cannot repair state.
    TrackingFailed,
    // Distinguish object loading from hook registration.
    #[error("failed to load eBPF object: {0}")]
    // Keep the original Aya loader error.
    Load(#[from] aya::EbpfError),
    // Show the missing symbol by name.
    #[error("eBPF program or map '{0}' is missing")]
    // Remember which embedded object entry was absent.
    Missing(&'static str),
    // Explain that a hook failed to load or attach.
    #[error("failed to load or attach eBPF program: {0}")]
    // Keep verifier or attachment diagnostics.
    Program(#[from] aya::programs::ProgramError),
    // Identify a map initialization or access failure.
    #[error("failed to open eBPF event map: {0}")]
    // Preserve typed map errors for callers.
    Map(#[from] aya::maps::MapError),
    // Only the per-CPU perf transport needs this code.
    #[cfg(not(feature = "ring-buffer"))]
    // Report a perf-specific setup failure.
    #[error("failed to open eBPF perf buffer: {0}")]
    // Preserve the underlying buffer error.
    Perf(#[from] aya::maps::perf::PerfBufferError),
    // Identify failures while preparing readers.
    #[error("failed to initialize event reader: {0}")]
    // Carry CPU enumeration or readiness registration errors.
    Cpu(std::io::Error),
}

// Own the program links, recovery maps and readers as one lifetime.
pub struct AttachedBpf {
    // Keep attached hooks alive while the monitor runs.
    ebpf: Ebpf,
    // Map eight-byte keys to complete fixed-size start records.
    active: HashMap<MapData, [u32; 2], [u8; 64]>,
    // Read the delivery and tracking loss counters.
    losses: Array<MapData, u64>,
    // Remember the last delivery count already reconciled.
    last_loss: u64,
    // Collect loss signals from every reader.
    lost: Arc<AtomicBool>,
    // Monitor reader termination and cancel tasks on teardown.
    readers: Vec<JoinHandle<()>>,
}

// Release readers along with their associated hooks.
impl Drop for AttachedBpf {
    /// Stop all readers when this attachment is discarded. This also cleans up tasks launched
    /// before a later hook failed to attach.
    ///
    /// Rust invokes this on the attachment when its owner leaves scope, including during failed
    /// setup. There are no additional arguments.
    ///
    /// Returns unit after requesting task cancellation. The owned maps and links then drop
    /// normally.
    fn drop(&mut self) {
        // Visit every task created for the selected transport.
        for reader in &self.readers {
            // Cancel pending reads and channel sends.
            reader.abort();
        }
    }
}

// Embed the default syscall object with Aya’s alignment requirements.
const PROGRAM: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/syscall.bpf.o"));
// Embed the experimental file-based probes separately.
const TARGETED: &[u8] = include_bytes_aligned!(concat!(env!("OUT_DIR"), "/v4l2.bpf.o"));

/// Attach exactly one backend and return its event receiver. Install completion hooks before
/// accepting new entries so the first tracked requests have a return path.
///
/// Set targeted to true for V4L2 probes or false for syscall tracepoints. Call inside the observer
/// runtime and retain the handle while reading events.
///
/// Returns the attachment and its receiver together or an error if loading or registration fails.
pub fn attach(targeted: bool) -> Result<(AttachedBpf, mpsc::Receiver<KernelEvent>), BpfError> {
    // Give each attachment attempt a private bounded channel.
    let (sender, receiver) = mpsc::channel(1024);
    // Prepare recovery maps and readers before events can arrive.
    let mut attached = load(&sender, targeted)?;
    // Use the V4L2 function probes when requested.
    if targeted {
        // Pair each embedded program with its kernel symbols.
        for (name, symbols) in [
            // Watch for final release first.
            ("released", &["v4l2_release"][..]),
            // Observe the return value of stream start.
            ("started", &["v4l_streamon"]),
            // Observe the return value of stream stop.
            ("stopped", &["v4l_streamoff"]),
            // Share entry processing and enable starts last.
            ("queue_enter", &["v4l_streamoff", "v4l_streamon"]),
        ] {
            // Require a probe program of the expected kind.
            let program: &mut KProbe = attached
                // Look in the loaded object for this attempt.
                .ebpf
                // Borrow the named program for registration.
                .program_mut(name)
                // Stop if the build omitted this program.
                .ok_or(BpfError::Missing(name))?
                // Check the program kind before loading.
                .try_into()?;
            // Ask the kernel to verify the program once.
            program.load()?;
            // Reuse that loaded program for each matching symbol.
            for symbol in symbols {
                // Attach at the beginning of the symbol.
                program.attach(*symbol, 0)?;
            }
        }
    // Handle the alternative case.
    } else {
        // Install syscall return hooks before the entry filters.
        for name in ["exit_ioctl", "exit_close", "enter_close", "enter_ioctl"] {
            // Translate each short program name to its kernel tracepoint.
            attach_tracepoint(&mut attached.ebpf, name, "syscalls", &format!("sys_{name}"))?;
        }
    }
    // Keep all links alive alongside the matching receiver.
    Ok((attached, receiver))
}

/// Prepare the chosen object using the running kernel’s type information. Open the recovery maps
/// and start either one shared ring reader or one perf reader per online CPU.
///
/// Pass a sender for the current attempt and the targeted selector used by attach. Register hooks
/// only after this setup succeeds.
///
/// Returns the prepared maps, program object and readers or a setup error. No hooks are attached
/// here.
fn load(sender: &mpsc::Sender<KernelEvent>, targeted: bool) -> Result<AttachedBpf, BpfError> {
    // Aya otherwise permits loading without relocations when BTF is missing.
    // Refuse to proceed without the data needed for relocation.
    let btf = Btf::from_sys_fs().map_err(|error| BpfError::KernelBtf(error.to_string()))?;
    // Build a mutable object so map ownership can move into readers.
    let mut ebpf =
        // Start with a fresh loader for this attempt.
        EbpfLoader::new()
            // Provide the kernel types explicitly.
            .btf(Some(&btf))
            // Relocate only the selected object.
            .load(if targeted { TARGETED } else { PROGRAM })?;
    // Check the active map’s key and value layout.
    let active = HashMap::try_from(
        // Take ownership of the kernel’s stream snapshot.
        ebpf.take_map("ACTIVE_CAPTURE")
            // Treat a missing snapshot map as a build mismatch.
            .ok_or(BpfError::Missing("ACTIVE_CAPTURE"))?,
        // Propagate incompatible map definitions.
    )?;
    // Open both cumulative counters through one typed array.
    let losses = Array::try_from(ebpf.take_map("LOSSES").ok_or(BpfError::Missing("LOSSES"))?)?;
    // Start without any reader-reported gaps.
    let lost = Arc::new(AtomicBool::new(false));
    // Transfer the output map to the transport-specific setup.
    let map = ebpf.take_map("EVENTS").ok_or(BpfError::Missing("EVENTS"))?;
    // Group all resources under a single cleanup path.
    let mut attached = AttachedBpf {
        // Retain the programs for subsequent attachment.
        ebpf,
        // Keep the replay source available.
        active,
        // Retain access to loss counters.
        losses,
        // Share the flag with the reader tasks.
        lost: lost.clone(),
        // Compare the first sample against zero.
        last_loss: 0,
        // Register each reader as it starts.
        readers: Vec::new(),
    };
    // Only the per-CPU perf transport needs this code.
    #[cfg(not(feature = "ring-buffer"))]
    {
        // Open the shared map as a collection of asynchronous perf buffers.
        let mut events = AsyncPerfEventArray::try_from(map)?;
        // Determine which CPUs need an event buffer.
        let cpus = online_cpus().map_err(|(_, error)| BpfError::Cpu(error))?;

        // Give each currently online CPU its own reader.
        for cpu in cpus {
            // Use the default number of perf pages.
            let mut buffer = events.open(cpu, None)?;
            // Keep a channel sender for this CPU.
            let sender = sender.clone();
            // Let this task flag delivery gaps.
            let lost = lost.clone();
            // Retain the task handle for health checks.
            attached.readers.push(tokio::spawn(async move {
                // Read up to sixteen records per batch.
                let mut buffers = (0..16)
                    // Reserve one complete kernel record in each buffer.
                    .map(|_| BytesMut::with_capacity(64))
                    // Reuse the batch allocation across reads.
                    .collect::<Vec<_>>();
                // Keep handling work until shutdown or a terminal error.
                loop {
                    // Sleep until this CPU has events or a read failure.
                    match buffer.read_events(&mut buffers).await {
                        // Inspect both delivery and loss counts.
                        Ok(read) => {
                            // Perf can report dropped records alongside valid ones.
                            if read.lost > 0 {
                                // Request reconciliation without discarding the surviving records.
                                lost.store(true, Ordering::Release);
                            }
                            // Process only the filled portion of this batch.
                            for payload in buffers.iter().take(read.read) {
                                // Validate the event layout before handing it to the monitor.
                                if let Some(event) = parse_kernel_event(payload) {
                                    // Stop if the receiving monitor has gone away.
                                    if sender.send(event).await.is_err() {
                                        // Stop here without doing any further work.
                                        return;
                                    }
                                // Handle the alternative case.
                                } else {
                                    // A malformed record also leaves a gap in the stream.
                                    lost.store(true, Ordering::Release);
                                }
                            }
                        }
                        // Treat a failed buffer read as terminal for this task.
                        Err(error) => {
                            // Record the affected CPU for diagnosis.
                            tracing::error!(%error, cpu, "eBPF event reader stopped");
                            // Stop here without doing any further work.
                            return;
                        }
                    }
                }
            }));
        }
    }
    // Build this path for the shared ring buffer.
    #[cfg(feature = "ring-buffer")]
    {
        // Interpret the output map as one shared ring.
        let ring = aya::maps::RingBuf::try_from(map)?;
        // Register its descriptor for asynchronous readiness.
        let mut fd = tokio::io::unix::AsyncFd::new(ring).map_err(BpfError::Cpu)?;
        // Keep the receiver connected while the task is alive.
        let sender = sender.clone();
        // Track the single ring reader for shutdown.
        attached.readers.push(tokio::spawn(async move {
            // Wait without polling until the ring is readable.
            while let Ok(mut ready) = fd.readable_mut().await {
                // Acknowledge this wakeup before draining available records.
                ready.clear_ready();
                // Consume records until the ring is empty.
                while let Some(payload) = ready.get_inner_mut().next() {
                    // Copy the validated metadata out of the ring slot.
                    let event = parse_kernel_event(&payload);
                    // Release the slot before a channel send can suspend.
                    drop(payload);
                    // Forward only well-formed observations.
                    if let Some(event) = event {
                        // Exit when the monitor drops its receiver.
                        if sender.send(event).await.is_err() {
                            // Stop here without doing any further work.
                            return;
                        }
                    // Handle the alternative case.
                    } else {
                        // Ask for a snapshot if any record could not be decoded.
                        lost.store(true, Ordering::Release);
                    }
                }
            }
        }));
    }
    // Return the prepared resources for hook registration.
    Ok(attached)
}

/// Combine kernel delivery losses with reader-side gaps. Consume the pending flag and advance the
/// counter baseline together so one burst triggers a single replay.
///
/// Pass the mutable previous counter, latest kernel count and the shared `reader_loss` flag. Use one
/// consumer because this call acknowledges pending losses.
///
/// Returns true once for any new counter change or pending reader gap.
fn replay_required(previous: &mut u64, count: u64, reader_loss: &AtomicBool) -> bool {
    // Check for new losses since the last sample.
    let changed = *previous != count;
    // Remember the observed total for the next check.
    *previous = count;
    // Clear the reader flag atomically even if the kernel count changed.
    reader_loss.swap(false, Ordering::AcqRel) || changed
}

// Reconcile the live event stream against the attached maps.
impl AttachedBpf {
    /// Decide whether a fresh snapshot can repair missed events. A dead reader or a failed tracking
    /// update makes even a replay insufficient.
    ///
    /// Call on the active attachment at each health tick. Rebuild the snapshot only when the
    /// successful result is true.
    ///
    /// Returns whether replay is needed or an error when map access or reliable tracking has
    /// failed.
    pub fn needs_replay(&mut self) -> Result<bool, BpfError> {
        // Check reader liveness and the unrecoverable tracking counter.
        if self.readers.iter().any(JoinHandle::is_finished) || self.losses.get(&1, 0)? != 0 {
            // Stop the monitor so the service can restart it.
            return Err(BpfError::TrackingFailed);
        }
        // Read the recoverable delivery counter.
        let count = self.losses.get(&0, 0)?;
        // Combine it with any gaps detected during decoding.
        Ok(replay_required(&mut self.last_loss, count, &self.lost))
    }

    /// Copy all currently tracked starts for recovery. Sort by kernel time because hash iteration
    /// has no temporal ordering and callers recheck each entry before use.
    ///
    /// Call on the active attachment after a delivery gap. Recheck each record against
    /// `current_start` before publishing it.
    ///
    /// Returns starts ordered by kernel time or an error if a map entry cannot be read or decoded.
    pub fn snapshot(&self) -> Result<Vec<KernelEvent>, BpfError> {
        // Accumulate owned events independently of the map iterator.
        let mut events = Vec::new();
        // Visit the active map while kernel updates may continue.
        for entry in self.active.iter() {
            // Propagate a map read error instead of returning a partial snapshot.
            let (_, payload) = entry?;
            // Reject the entire snapshot if a record violates the ABI.
            events.push(parse_kernel_event(&payload).ok_or(BpfError::TrackingFailed)?);
        }
        // Restore older observations before newer ones.
        events.sort_by_key(|event| event.timestamp_ns);
        // Return the ordered replay list.
        Ok(events)
    }

    /// Look up the latest start for an incoming observation. A missing key normally means a close
    /// or stop already won the race with delivery.
    ///
    /// Pass the event whose tracking slot needs verification. Compare the returned timestamp with
    /// the original start when checking for reuse.
    ///
    /// Returns the latest start, an empty result for an absent key or an error for failed access or
    /// malformed data.
    pub fn current_start(&self, event: KernelEvent) -> Result<Option<KernelEvent>, BpfError> {
        // Use the key format of the originating backend.
        let key = event.map_key();
        // Read the current value without special flags.
        match self.active.get(&key, 0) {
            // Decode the full saved start.
            Ok(payload) => parse_kernel_event(&payload)
                // Represent a valid active record as present.
                .map(Some)
                // Fail when the map contains malformed metadata.
                .ok_or(BpfError::TrackingFailed),
            // Distinguish a normal absence from a broken map.
            Err(aya::maps::MapError::KeyNotFound) => Ok(None),
            // Preserve other kernel lookup errors.
            Err(error) => Err(error.into()),
        }
    }

    /// Drop a stream that userspace can no longer verify. Check its current timestamp first to
    /// reduce the risk of deleting a newer start on a reused descriptor.
    ///
    /// Pass the original start event after rejecting a device or ending descriptor tracking. Do not
    /// discard an active open file solely because its initiator exited.
    ///
    /// Returns unit. Cleanup is best effort because the kernel can remove the same entry
    /// concurrently.
    pub fn discard(&mut self, event: KernelEvent) {
        // Identify the original tracking slot.
        let key = event.map_key();
        // Only attempt removal when a record is still present.
        if let Ok(payload) = self.active.get(&key, 0) {
            // Require a decodable start record.
            if parse_kernel_event(&payload)
                // Skip a start observed later than the one being discarded.
                .is_some_and(|start| start.timestamp_ns <= event.timestamp_ns)
            {
                // Tolerate a concurrent kernel cleanup of this key.
                let _ = self.active.remove(&key);
            }
        }
    }
}

/// Load a named syscall program and bind it to a tracepoint. Propagate missing symbols, type
/// mismatches and kernel attachment errors to backend selection.
///
/// Pass the loaded ebpf object, embedded `program_name` and the kernel category and tracepoint names.
/// Register return hooks before entry hooks.
///
/// Returns success after linking or an error if lookup, conversion, loading or attachment fails.
fn attach_tracepoint(
    // Borrow the object that will own the link.
    ebpf: &mut Ebpf,
    // Identify the compiled program by its ELF name.
    program_name: &'static str,
    // Select the kernel tracepoint group.
    category: &str,
    // Supply the exact event name within that group.
    tracepoint: &str,
    // Report failure to the attachment loop.
) -> Result<(), BpfError> {
    // Require a tracepoint rather than a function probe.
    let program: &mut TracePoint = ebpf
        // Look up the requested program.
        .program_mut(program_name)
        // Include its name if it is missing.
        .ok_or(BpfError::Missing(program_name))?
        // Convert the generic program handle.
        .try_into()
        // Preserve the reason for a kind mismatch.
        .map_err(BpfError::Program)?;
    // Let the kernel verify this program.
    program.load()?;
    // Register the hook against the chosen event.
    program.attach(category, tracepoint)?;
    // Report successful completion.
    Ok(())
}

// Derive kernel lookup keys from decoded event fields.
impl KernelEvent {
    /// Reproduce the exact eight bytes used by the originating kernel map. Native byte order keeps
    /// file IDs compatible with the two-word descriptor key type.
    ///
    /// Call on a decoded kernel event before a lookup or deletion in the active map. No extra
    /// arguments are required.
    ///
    /// Returns two native-endian words matching the backend’s eight-byte key.
    fn map_key(self) -> [u32; 2] {
        // Zero identifies a syscall record.
        if self.session_id == 0 {
            [
                // Start with the process that owns the descriptor.
                self.thread_group_id,
                // Keep the descriptor’s original bit pattern.
                u32::from_ne_bytes(self.file_descriptor.to_ne_bytes()),
            ]
        // Handle the alternative case.
        } else {
            // Preserve the native byte representation of the session ID.
            let bytes = self.session_id.to_ne_bytes();
            [
                // Copy the first four bytes into the first key word.
                u32::from_ne_bytes(bytes[..4].try_into().unwrap()),
                // Copy the remaining bytes into the second key word.
                u32::from_ne_bytes(bytes[4..].try_into().unwrap()),
            ]
        }
    }
}

/// Decode the fixed C record using explicit byte ranges. Validate the operation, queue and
/// backend-specific identity before exposing metadata to stream tracking.
///
/// Pass exactly one record as payload from a perf buffer, ring slot or active map. Never combine
/// several records into one slice.
///
/// Returns a checked event or no value when the layout, operation, queue or identity fields are
/// inconsistent.
fn parse_kernel_event(payload: &[u8]) -> Option<KernelEvent> {
    // Reject both truncated records and incompatible larger layouts.
    if payload.len() != 64 {
        // Leave the caller without a usable result.
        return None;
    }
    // Decode the kernel monotonic timestamp.
    let timestamp_ns = u64::from_ne_bytes(payload[0..8].try_into().ok()?);
    // Read both thread identifiers as one packed word.
    let pid_tgid = u64::from_ne_bytes(payload[8..16].try_into().ok()?);
    // Read caller credentials in the same native order.
    let uid_gid = u64::from_ne_bytes(payload[16..24].try_into().ok()?);
    // Preserve the negative file-based sentinel.
    let file_descriptor = i32::from_ne_bytes(payload[24..28].try_into().ok()?);
    // Decode the operation code from the C layout.
    let operation = match u32::from_ne_bytes(payload[28..32].try_into().ok()?) {
        // Map a successful start.
        1 => KernelOperation::StreamStarted,
        // Map a successful stop.
        2 => KernelOperation::StreamStopped,
        // Map descriptor close or final release.
        3 => KernelOperation::DeviceClosed,
        // Reject unknown operations before updating any state.
        _ => return None,
    };
    // Read the open-file token or syscall sentinel.
    let session_id = u64::from_ne_bytes(payload[40..48].try_into().ok()?);
    // Read the kernel device number.
    let device = u32::from_ne_bytes(payload[48..52].try_into().ok()?);
    // Inspect the captured V4L2 queue type.
    let queue = u32::from_ne_bytes(payload[52..56].try_into().ok()?);
    // Allow a missing queue only for close events.
    if !(matches!(queue, 1 | 9) || queue == 0 && operation == KernelOperation::DeviceClosed) {
        // Leave the caller without a usable result.
        return None;
    }
    // Require a valid descriptor and no embedded device on syscall records.
    if (session_id == 0 && (file_descriptor < 0 || device != 0))
        // Require a kernel device and no descriptor for file-based events.
        || (session_id != 0 && (file_descriptor != -1 || device == 0))
    {
        // Leave the caller without a usable result.
        return None;
    }
    // Construct the event after all layout checks succeed.
    Some(KernelEvent {
        // Retain the session discriminator.
        session_id,
        // Pass the encoded device to identity resolution.
        device,
        // Read process birth time from the final eight bytes.
        leader_start_ns: u64::from_ne_bytes(payload[56..64].try_into().ok()?),
        // Preserve kernel order independently of delivery order.
        timestamp_ns,
        // Extract the worker thread from the low half.
        process_id: u32::try_from(pid_tgid & u64::from(u32::MAX)).ok()?,
        // Extract the process ID from the high half.
        thread_group_id: u32::try_from(pid_tgid >> 32).ok()?,
        // Keep the UID and discard the group component.
        user_id: u32::try_from(uid_gid & u64::from(u32::MAX)).ok()?,
        // Retain the validated descriptor or sentinel.
        file_descriptor,
        // Pass the typed transition to the monitor.
        operation,
        // Read the signed operation result from its fixed offset.
        result: i64::from_ne_bytes(payload[32..40].try_into().ok()?),
    })
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Exercise the actual decoder and operation mapping.
    use super::{KernelOperation, parse_kernel_event};

    // Run this check in the Rust test harness.
    #[test]
    /// Verify that a burst of dropped events causes only one recovery. A later reader loss must
    /// still trigger a replay without a change in the kernel counter.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer loss_bursts_request_one_replay_until_another_loss`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn loss_bursts_request_one_replay_until_another_loss() {
        // Start with no pending reader loss.
        let signal = super::AtomicBool::new(false);
        // Use the initial kernel counter value.
        let mut previous = 0;
        // A clean sample needs no replay.
        assert!(!super::replay_required(&mut previous, 0, &signal));
        // A large counter jump requires one replay.
        assert!(super::replay_required(&mut previous, 10_000, &signal));
        // An unchanged total must not cause another.
        assert!(!super::replay_required(&mut previous, 10_000, &signal));
        // Simulate a reader detecting a malformed event.
        signal.store(true, super::Ordering::Release);
        // Consume the independent reader signal.
        assert!(super::replay_required(&mut previous, 10_000, &signal));
        // Check that the flag cleared after consumption.
        assert!(!super::replay_required(&mut previous, 10_000, &signal));
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Reject incompatible kernel records before they reach tracking. Exercise a short payload and
    /// an unknown operation in a full record.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer rejects_short_and_unknown_kernel_events`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn rejects_short_and_unknown_kernel_events() {
        // Supply fewer bytes than the ABI requires.
        assert!(parse_kernel_event(&[0; 39]).is_none());
        // Allocate a complete synthetic record.
        let mut unknown = [0_u8; 64];
        // Set the operation to an unrecognized value.
        unknown[28..32].copy_from_slice(&99_u32.to_ne_bytes());
        // Verify rejection without constructing a session.
        assert!(parse_kernel_event(&unknown).is_none());
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Build both event shapes directly from metadata bytes. Check queue filtering and verify that
    /// the decoder distinguishes descriptors from open-file identifiers.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer parses_metadata_without_payload_data`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn parses_metadata_without_payload_data() {
        // Use the exact record size shared with C.
        let mut raw = [0_u8; 64];
        // Supply a monotonic timestamp.
        raw[0..8].copy_from_slice(&42_u64.to_ne_bytes());
        // Pack process 7 and thread 9 into one field.
        raw[8..16].copy_from_slice(&((7_u64 << 32) | 9).to_ne_bytes());
        // Simulate UID 1000.
        raw[16..24].copy_from_slice(&1000_u64.to_ne_bytes());
        // Use descriptor 3 for the syscall case.
        raw[24..28].copy_from_slice(&3_i32.to_ne_bytes());
        // Encode a stream start.
        raw[28..32].copy_from_slice(&1_u32.to_ne_bytes());
        // Try missing, output and metadata queues.
        for queue in [0_u32, 2, 10, 13] {
            // Change only the queue field.
            raw[52..56].copy_from_slice(&queue.to_ne_bytes());
            // Reject these queue types for a start.
            assert!(parse_kernel_event(&raw).is_none());
        }
        // Select single-plane video capture.
        raw[52..56].copy_from_slice(&1_u32.to_ne_bytes());
        // Decode the now-valid syscall record.
        let event = parse_kernel_event(&raw).unwrap();
        // Check the process portion of the packed ID.
        assert_eq!(event.thread_group_id, 7);
        // Check the worker portion independently.
        assert_eq!(event.process_id, 9);
        // Verify the start operation mapping.
        assert_eq!(event.operation, KernelOperation::StreamStarted);
        // Check the descriptor key used for replay.
        assert_eq!(event.map_key(), [7, 3]);
        // Switch to the file-based descriptor sentinel.
        raw[24..28].copy_from_slice(&(-1_i32).to_ne_bytes());
        // Assign a synthetic file session.
        raw[40..48].copy_from_slice(&123_u64.to_ne_bytes());
        // Encode a video device using the kernel layout.
        raw[48..52].copy_from_slice(&(81_u32 << 20).to_ne_bytes());
        // Select multi-plane capture.
        raw[52..56].copy_from_slice(&9_u32.to_ne_bytes());
        // Verify that the alternate identifier survives decoding.
        assert_eq!(parse_kernel_event(&raw).unwrap().session_id, 123);
    }
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Check relocation without requiring permission to load BPF.
mod portability {
    // Reuse the production kernel type reader and syscall bytes.
    use super::{Btf, PROGRAM};
    // Inspect object instructions before and after relocation.
    use aya_obj::Object;

    // Run this check in the Rust test harness.
    #[test]
    /// Relocate the compiled objects against host or supplied kernel types. This tests field
    /// compatibility offline and leaves live attachment to integration tests.
    ///
    /// Run this parameterless test with the host BTF or set `LENSGUARD_TEST_BTF` to a raw kernel
    /// BTF file.
    ///
    /// Returns unit on success or when the default host BTF is missing. A bad explicit fixture
    /// fails the test.
    fn relocate_syscall_fields() {
        // Accept an explicit target kernel fixture.
        let path = std::env::var_os("LENSGUARD_TEST_BTF").map_or_else(
            // Otherwise use the running kernel’s type data.
            || std::path::PathBuf::from("/sys/kernel/btf/vmlinux"),
            // Convert the supplied filename without requiring UTF-8.
            std::path::PathBuf::from,
        );
        // Skip only if the default host data is absent.
        if !path.exists() && std::env::var_os("LENSGUARD_TEST_BTF").is_none() {
            // Explain how to provide an offline fixture.
            eprintln!("No host BTF. Set LENSGUARD_TEST_BTF to a raw kernel BTF file.");
            // Stop here without doing any further work.
            return;
        }
        // Parse the target with the expected byte order.
        let target = Btf::parse_file(path, aya::Endianness::default()).unwrap();
        // Check the syscall backend first.
        check(
            // Use the selected kernel layout.
            &target,
            // Inspect the default object.
            PROGRAM,
            [
                // Require offsets for multiple ioctl arguments.
                ("enter_ioctl", 2),
                // Check the ioctl return field.
                ("exit_ioctl", 1),
                // Check the descriptor argument.
                ("enter_close", 1),
                // Check the close return field.
                ("exit_close", 1),
            ],
        );
        // Restrict register checks to supported probe architectures.
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            // The arm64 register array can already start at the expected offset.
            let register = usize::from(cfg!(target_arch = "x86_64"));
            // Check the file-based probes separately.
            check(
                // Use the same kernel type set.
                &target,
                // Inspect the embedded experimental object.
                super::TARGETED,
                [
                    // Require relocations for the queue entry fields.
                    ("queue_enter", 2),
                    // Check the start return register.
                    ("started", register),
                    // Check the stop return register.
                    ("stopped", register),
                    // Check the release file argument.
                    ("released", register),
                ],
            );
        }
    }

    /// Compare each relocated function with its original instructions. Verify the expected number
    /// of field changes and reject the poison value used for unresolved fields.
    ///
    /// Pass the target kernel types, embedded program bytes and four functions with minimum
    /// relocation counts. Use this only in offline compatibility tests.
    ///
    /// Returns unit on success and fails the test on parsing errors, missing functions or bad
    /// relocations.
    fn check(target: &Btf, program: &[u8], functions: [(&str, usize); 4]) {
        // Keep an untouched copy of the object.
        let original = Object::parse(program).unwrap();
        // Parse an independent copy to modify.
        let mut relocated = Object::parse(program).unwrap();
        // Apply the selected kernel layout.
        relocated.relocate_btf(target).unwrap();
        // Check each program against its minimum relocation count.
        for (name, count) in functions {
            // Find the relocated function and its stable key.
            let (key, function) = relocated
                // Search compiled functions rather than map symbols.
                .functions
                // Borrow the function table.
                .iter()
                // Locate the expected program by name.
                .find(|(_, f)| f.name == name)
                // Fail the test if this operation did not succeed.
                .unwrap();
            // Count instructions affected by relocation.
            let changed = function
                // Select the relocated instruction sequence.
                .instructions
                // Compare the instructions in order.
                .iter()
                // Pair each instruction with its original counterpart.
                .zip(&original.functions[key].instructions)
                // Check both memory offsets and immediate operands.
                .filter(|(new, old)| new.off != old.off || new.imm != old.imm)
                // Count each modified instruction once.
                .count();
            // Require the following condition to hold.
            assert!(
                // Require the architecture-specific minimum.
                changed >= count,
                // Identify the program and observed count on failure.
                "missing field relocation in {name}: {changed}"
            );
            // Unresolved fields can be replaced with a deliberately invalid helper call.
            // Require the following condition to hold.
            assert!(
                // Reject the unresolved-field marker in any instruction.
                function.instructions.iter().all(|i| i.imm != 0x0bad_2310),
                // Name the function whose field could not be resolved.
                "unresolved field in {name}"
            );
        }
    }
}
