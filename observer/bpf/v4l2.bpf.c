/* SPDX-License-Identifier: GPL-3.0-or-later */
// Reuse the same event contract as the syscall backend.
#include "common.h"

/* v4l_streamon/off receive the file and kernel-copied queue type as args 2/3.
 * v4l2_release receives the file as arg 2, including deferred final releases. */
// Select the arm64 calling convention.
#ifdef LG_aarch64
// Relocate the register array against the kernel’s saved context.
struct pt_regs { u64 regs[31]; } __attribute__((preserve_access_index));
// Read the file from x1.
#define FILE_ARG(ctx) ((ctx)->regs[1])
// Read the queue argument pointer from x2.
#define TYPE_ARG(ctx) ((ctx)->regs[2])
// Read the integer result from x0.
#define RESULT(ctx) ((ctx)->regs[0])
// Use the x86-64 register layout for the other supported target.
#else
// Declare only the saved registers used by the probes.
struct pt_regs { u64 si, dx, ax; } __attribute__((preserve_access_index));
// Find the second argument in RSI.
#define FILE_ARG(ctx) ((ctx)->si)
// Find the third argument in RDX.
#define TYPE_ARG(ctx) ((ctx)->dx)
// Read the return value from RAX.
#define RESULT(ctx) ((ctx)->ax)
// Finish selecting the calling convention.
#endif
// Describe the process lifetime fields needed for attribution.
struct task_struct {
    // Find the process leader even when a worker started capture.
    struct task_struct *group_leader;
    // Record time since boot in nanoseconds.
    u64 start_boottime;
// Resolve both offsets against the running kernel.
} __attribute__((preserve_access_index));
// Get the task that executed the hook.
static struct task_struct *(*current_task)(void) = (void *)35;
// Locate the device number in the inode.
struct inode { u32 i_rdev; } __attribute__((preserve_access_index));
// Follow the open file to its backing inode.
struct file { struct inode *f_inode; } __attribute__((preserve_access_index));
// Use bounded reads for fields behind kernel pointers.
static long (*read_kernel)(void *, u32, const void *) = (void *)113;

// Keep the file token and queue metadata until the function returns.
struct pending { u64 file; u32 type; u32 device; };
// Match calls with their return probes.
struct bpf_map_def SEC("maps") CALLS = {
    // Index pending calls by the packed process and thread IDs.
    .type = BPF_MAP_TYPE_HASH, .key_size = sizeof(u64),
    // Bound the number of in-flight operations.
    .value_size = sizeof(struct pending), .max_entries = 4096,
};
/* File addresses stay inside this map. The exported map uses opaque IDs. */
// Associate an open file with its current stream.
struct bpf_map_def SEC("maps") FILE_IDS = {
    // Use the address only for internal lookup.
    .type = BPF_MAP_TYPE_HASH, .key_size = sizeof(u64),
    // Keep one 64-bit ID per file up to the active map limit.
    .value_size = sizeof(u64), .max_entries = 16384,
};

// Share this entry program across stream start and stop.
SEC("kprobe/queue_enter")
/// Collect the kernel copy of the queue type and device number. A return probe will decide whether
/// the driver accepted the operation.
///
/// Attach at the entry of both V4L2 stream functions. The saved registers in ctx supply the open
/// file and the kernel copy of the queue argument.
///
/// Returns zero. The matching return probe consumes any pending record for this thread.
int queue_enter(struct pt_regs *ctx) {
    // Pair each operation with its own calling thread.
    u64 tid = bpf_get_current_pid_tgid();
    // Discard a stale request before recording the next one.
    if (bpf_map_delete_elem(&CALLS, &tid) == 0)
        // A stale slot means a previous transition may be missing.
        record_loss(1); /* Previous return was missed. */
    // Keep the open file token for the matching return.
    struct pending call = {.file = FILE_ARG(ctx)};
    // Use the file layout to locate its inode.
    struct file *file = (void *)call.file;
    // Initialize the pointer before the checked read.
    struct inode *inode = 0;
    // Read the queue selector already copied by V4L2.
    if (read_kernel(&call.type, sizeof(call.type), (void *)TYPE_ARG(ctx))) {
        // Without the selector a successful transition could be missed.
        record_loss(1);
        // Return control to the kernel without changing the traced operation.
        return 0;
    }
    // Ignore output and metadata queues.
    if (!capture_queue(call.type))
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Copy only the inode pointer from the open file.
    if (read_kernel(&inode, sizeof(struct inode *), &file->f_inode) ||
        // Read the encoded device number from that inode.
        read_kernel(&call.device, sizeof(call.device), &inode->i_rdev) ||
        // Save the complete call only after both reads succeed.
        bpf_map_update_elem(&CALLS, &tid, &call, BPF_ANY))
        // Mark tracking unreliable if any required step failed.
        record_loss(1);
    // Return control to the kernel without changing the traced operation.
    return 0;
}

/// End the session associated with this file. A stop must match the queue type, while final release
/// applies to the whole file.
///
/// Pass the current ctx, internal file address, ending operation and expected queue type. Use zero
/// for type on final release because all queues on that file are ending.
///
/// Returns void. An absent session or mismatched queue produces no notification.
static __attribute__((always_inline)) void finish(void *ctx, u64 file, u32 operation, u32 type) {
    // Find the session created by the successful start.
    u64 *id = bpf_map_lookup_elem(&FILE_IDS, &file);
    // Ignore releases of files that never started capture.
    if (!id)
        // Stop here without doing any further work.
        return;
    // Preserve the ID independently of the mapping.
    u64 key = *id;
    // Recover the original attribution and device.
    struct kernel_event *start = bpf_map_lookup_elem(&ACTIVE_CAPTURE, &key);
    // Userspace may already have discarded the stream.
    if (!start) {
        // Remove the dangling association.
        bpf_map_delete_elem(&FILE_IDS, &file);
        // Stop here without doing any further work.
        return;
    }
    // Copy the saved start before removing any map entries.
    struct kernel_event event = *start;
    // Reject a stop intended for a different queue.
    if (type && event.buffer_type != type)
        // Stop here without doing any further work.
        return;
    /* Preserve the initiating UID even when another process closes the file. */
    // Timestamp the end separately from the original start.
    event.timestamp_ns = bpf_ktime_get_ns();
    // Specify whether the stream stopped or the file was released.
    event.operation = operation;
    // Free the address for a later open file.
    bpf_map_delete_elem(&FILE_IDS, &file);
    // Only the caller that removes the start should emit the end.
    if (!bpf_map_delete_elem(&ACTIVE_CAPTURE, &key))
        // Deliver the final record with its original user identity.
        publish(ctx, &event);
}

/// Commit a transition only after a successful driver return. For starts, create both map entries
/// before notifying the reader and undo partial inserts on failure.
///
/// Pass the return registers as ctx and operation one for start or two for stop. Call only from the
/// return probes paired with queue_enter.
///
/// Returns zero to the probe wrapper regardless of the driver’s own result.
static __attribute__((always_inline)) int returned(struct pt_regs *ctx, u32 operation) {
    // Match the exact thread that entered V4L2.
    u64 tid = bpf_get_current_pid_tgid();
    // Look for a capture operation retained at entry.
    struct pending *pending = bpf_map_lookup_elem(&CALLS, &tid);
    // Skip filtered queues and unmatched returns.
    if (!pending)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Preserve the entry fields before deleting the pending record.
    struct pending call = *pending;
    // Consume the slot even if the driver returned an error.
    bpf_map_delete_elem(&CALLS, &tid);
    // Interpret the return register as a signed C integer.
    if ((s32)RESULT(ctx) != 0)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Handle the stop path before allocating an ID.
    if (operation == 2) {
        // End only the matching file and queue.
        finish(ctx, call.file, operation, call.type);
        // Return control to the kernel without changing the traced operation.
        return 0;
    }
    // Use the start timestamp as the stream token and reject collisions on insert.
    u64 id = bpf_ktime_get_ns();
    // Build a record that contains no kernel addresses.
    struct kernel_event event = {
        // Keep the initiating thread and use one timestamp for both fields.
        .timestamp_ns = id, .session_id = id, .pid_tgid = tid,
        // Record the original user and mark the descriptor unavailable.
        .uid_gid = bpf_get_current_uid_gid(), .fd = -1, .operation = 1,
        // Preserve the device and queue observed at entry.
        .device = call.device, .buffer_type = call.type,
    };
    // Leave the lifetime unknown if either kernel read fails.
    struct task_struct *leader = 0;
    // Follow the worker’s pointer to the process leader.
    if (!read_kernel(&leader, sizeof(struct task_struct *), &current_task()->group_leader))
        // Record the leader’s birth time for the procfs comparison.
        read_kernel(&event.leader_start_ns, sizeof(u64), &leader->start_boottime);
    // Treat a repeated start on an active file as a duplicate.
    if (bpf_map_lookup_elem(&FILE_IDS, &call.file))
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Insert without overwriting an existing session.
    if (bpf_map_update_elem(&ACTIVE_CAPTURE, &id, &event, 1 /* NOEXIST */)) {
        // Signal a full map or an ID collision.
        record_loss(1);
        // Return control to the kernel without changing the traced operation.
        return 0;
    }
    // Bind the file only if no other start claimed it.
    if (bpf_map_update_elem(&FILE_IDS, &call.file, &id, 1)) {
        // Undo the first insert so replay cannot resurrect an orphan.
        bpf_map_delete_elem(&ACTIVE_CAPTURE, &id);
        // Report that the association could not be established.
        record_loss(1);
        // Return control to the kernel without changing the traced operation.
        return 0;
    }
    // Announce the stream only once both lookups agree.
    publish(ctx, &event);
    // Return control to the kernel without changing the traced operation.
    return 0;
}
// Install the return program for stream start.
SEC("kretprobe/started")
/// Process the result of a start request. The shared return handler records a session only on
/// success.
///
/// Attach to the return of v4l_streamon. Pass its register context ctx unchanged to the common
/// handler with the start code.
///
/// Returns the handler’s zero probe status. The driver’s return value is inspected separately.
int started(struct pt_regs *ctx) { return returned(ctx, 1); }
// Install the return program for stream stop.
SEC("kretprobe/stopped")
/// Process the result of a stop request. A failed stop leaves the file association intact.
///
/// Attach to the return of v4l_streamoff. The register context ctx supplies the driver status to
/// the shared handler.
///
/// Returns zero to the probe framework even when the driver rejected the stop.
int stopped(struct pt_regs *ctx) { return returned(ctx, 2); }
// Observe the file’s final release even if another task performs it.
SEC("kprobe/released")
/// End a file that survived descriptor duplication or owner exit. The saved start identifies the
/// original user even during deferred release.
///
/// Attach at entry to v4l2_release. Read the file argument from ctx because the task performing
/// final release may differ from the original owner.
///
/// Returns zero whether the file had an active stream or was never tracked.
int released(struct pt_regs *ctx) {
    // Use the close operation and bypass the queue-type check.
    finish(ctx, FILE_ARG(ctx), 3, 0);
    // Return control to the kernel without changing the traced operation.
    return 0;
}
