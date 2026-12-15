/* SPDX-License-Identifier: GPL-3.0-or-later */
// Share event layouts, map definitions and output helpers.
#include "common.h"
// Read the queue type from the caller through a bounded kernel helper.
static long (*read_user)(void *, u32, const void *) = (void *)112;

/* These are the per-syscall tracepoint records, not raw_syscalls records.
 * Only declare fields we read. Aya relocates their offsets using kernel BTF. */
// Describe only the entry fields these probes consume.
struct syscall_trace_enter {
    // Cover the descriptor, request number and argument pointer.
    unsigned long args[3];
// Let CO-RE locate the argument array on the running kernel.
} __attribute__((preserve_access_index));

// Describe a syscall completion record.
struct syscall_trace_exit {
    // Keep the signed syscall result.
    long ret;
// Relocate the return field using kernel type information.
} __attribute__((preserve_access_index));

// Retain only what the return hook needs to classify a request.
struct pending_ioctl {
    // Remember which descriptor the caller passed.
    s32 fd;
    // Distinguish a start from a stop.
    u32 command;
    // Save the queue selector sampled at entry.
    u32 buffer_type;
};

// Scope descriptor numbers to the process that owns them.
struct capture_key {
    // Group threads that share a descriptor table.
    u32 tgid;
    // Distinguish streams opened by the same process.
    s32 fd;
};

// Pair ioctl entry with the corresponding return.
struct bpf_map_def SEC("maps") PENDING_IOCTL = {
    // Keep only requests that need a return check.
    .type = BPF_MAP_TYPE_HASH,
    // Distinguish concurrent threads within one process.
    .key_size = sizeof(u64),
    // Store the sampled request fields.
    .value_size = sizeof(struct pending_ioctl),
    // Limit memory used by in-flight requests.
    .max_entries = 4096,
};

// Remember attempts to close tracked descriptors.
struct bpf_map_def SEC("maps") PENDING_CLOSE = {
    // Allocate keyed slots for pending closes.
    .type = BPF_MAP_TYPE_HASH,
    // Match the exact calling thread.
    .key_size = sizeof(u64),
    // Carry just the descriptor through the syscall.
    .value_size = sizeof(s32),
    // Bound the number of outstanding closes.
    .max_entries = 4096,
};

/// Build a notification after a successful operation. Store starts before delivery so userspace can
/// reconstruct an active stream after an event gap.
///
/// Pass the syscall exit context as ctx, the original fd, the operation code and the saved queue
/// type. Use type zero for a descriptor close.
///
/// Returns void. Map and delivery failures are reported through the loss counters.
static __attribute__((always_inline)) void emit(void *ctx, s32 fd, u32 operation, u32 type) {
    // Zero fields that only the file-based backend supplies.
    struct kernel_event event = {
        // Timestamp the successful return.
        .timestamp_ns = bpf_ktime_get_ns(),
        // Retain both process and worker identity.
        .pid_tgid = bpf_get_current_pid_tgid(),
        // Route the event to the caller’s user.
        .uid_gid = bpf_get_current_uid_gid(),
        // Record the descriptor to resolve through procfs.
        .fd = fd,
        // Identify the kind of transition.
        .operation = operation,
        // Use zero for close events without a queue selector.
        .buffer_type = type,
    };
    // Only starts add entries to the active map.
    if (operation == 1) {
        // Use the process ID above the low thread bits.
        struct capture_key key = {.tgid = event.pid_tgid >> 32, .fd = fd};
        // Refresh the latest start for this descriptor.
        if (bpf_map_update_elem(&ACTIVE_CAPTURE, &key, &event, BPF_ANY))
            // Report that the map can no longer guarantee a complete snapshot.
            record_loss(1);
    }
    // Notify the reader after updating tracking state.
    publish(ctx, &event);
}

// Attach before the driver handles the request.
SEC("tracepoint/syscalls/sys_enter_ioctl")
/// Save the minimum data needed to recognize a stream operation. The return hook decides whether it
/// actually succeeded.
///
/// Attach to syscall entry. The ctx record supplies the descriptor, ioctl number and user pointer
/// to the queue selector. Pair with exit_ioctl.
///
/// Returns zero to the tracepoint infrastructure. The pending map carries the result of filtering
/// to the exit hook.
int enter_ioctl(struct syscall_trace_enter *ctx) {
    // Read the request number from the second argument.
    u32 command = (u32)ctx->args[1];
    // Reject unrelated ioctls before looking at user memory.
    if (command != VIDIOC_STREAMON && command != VIDIOC_STREAMOFF)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Identify the thread whose return will complete this request.
    u64 pid_tgid = bpf_get_current_pid_tgid();
    // Pair the first argument with the filtered command.
    struct pending_ioctl pending = {.fd = (s32)ctx->args[0], .command = command};
    /* Read only the queue selector, never the buffer or its contents. */
    // Copy exactly four bytes from the third argument.
    long unreadable = read_user(&pending.buffer_type, sizeof(u32), (void *)ctx->args[2]);
    // A failed read may simply precede a failed ioctl.
    if (unreadable)
        // Mark the queue unknown until the return value is available.
        pending.buffer_type = 0;
    // Ignore known non-capture queues.
    else if (!capture_queue(pending.buffer_type))
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Save the request until this thread returns.
    if (bpf_map_update_elem(&PENDING_IOCTL, &pid_tgid, &pending, BPF_ANY))
        // An unmatched return could hide a stream transition.
        record_loss(1);
    // Return control to the kernel without changing the traced operation.
    return 0;
}

// Observe the result of the filtered ioctl.
SEC("tracepoint/syscalls/sys_exit_ioctl")
/// Consume the saved request exactly once. A failed operation leaves the active map unchanged, while
/// an unclassifiable success invalidates tracking.
///
/// Attach to syscall return alongside enter_ioctl. Use ctx for the signed syscall result and the
/// current thread for the saved arguments.
///
/// Returns zero on all paths. Only successful recognized requests can emit a transition.
int exit_ioctl(struct syscall_trace_exit *ctx) {
    // Find the same thread that entered the syscall.
    u64 pid_tgid = bpf_get_current_pid_tgid();
    // Look for a request retained by the entry filter.
    struct pending_ioctl *pending = bpf_map_lookup_elem(&PENDING_IOCTL, &pid_tgid);
    // Most ioctl returns have no matching camera request.
    if (!pending)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Copy the value before deleting its map entry.
    struct pending_ioctl copy = *pending;
    // Release the slot even when the driver rejected the request.
    bpf_map_delete_elem(&PENDING_IOCTL, &pid_tgid);
    // Only zero indicates a successful stream transition.
    if (ctx->ret != 0)
        // Return control to the kernel without changing the traced operation.
        return 0;
    /* Invalid pointers normally fail the ioctl. Only a successful but
     * unclassifiable stream operation makes our state unreliable. */
    // Check whether the queue selector was unavailable at entry.
    if (!copy.buffer_type) {
        // Signal a tracking failure because replay cannot recover the missing type.
        record_loss(1);
        // Return control to the kernel without changing the traced operation.
        return 0;
    }
    // Extract the process ID shared by all its threads.
    u32 tgid = (u32)(pid_tgid >> 32);
    // Select the process-local descriptor from the saved request.
    struct capture_key key = {.tgid = tgid, .fd = copy.fd};
    // Handle a confirmed start.
    if (copy.command == VIDIOC_STREAMON) {
        // Update the active map and deliver a start.
        emit(ctx, copy.fd, 1, copy.buffer_type);
    // Only report a stop if this descriptor was tracked.
    } else if (bpf_map_delete_elem(&ACTIVE_CAPTURE, &key) == 0) {
        // Pass the confirmed queue type to the stop notification.
        emit(ctx, copy.fd, 2, copy.buffer_type);
    }
    // Return control to the kernel without changing the traced operation.
    return 0;
}

// Inspect descriptor identity before close can release the slot.
SEC("tracepoint/syscalls/sys_enter_close")
/// Track close attempts only for descriptors with a known start. Save the number until the kernel
/// confirms success.
///
/// Attach before close with the syscall arguments in ctx. The corresponding exit_close hook must be
/// installed first.
///
/// Returns zero. Only a tracked descriptor needs a pending entry.
int enter_close(struct syscall_trace_enter *ctx) {
    // Associate the attempt with the calling thread.
    u64 pid_tgid = bpf_get_current_pid_tgid();
    // Combine the process ID and first syscall argument.
    struct capture_key key = {.tgid = (u32)(pid_tgid >> 32), .fd = (s32)ctx->args[0]};
    // Skip ordinary files before writing to the pending map.
    if (bpf_map_lookup_elem(&ACTIVE_CAPTURE, &key) &&
        // Remember the original descriptor until return.
        bpf_map_update_elem(&PENDING_CLOSE, &pid_tgid, &key.fd, BPF_ANY))
        // Flag a potentially missed close.
        record_loss(1);
    // Return control to the kernel without changing the traced operation.
    return 0;
}

// Observe the final status of close.
SEC("tracepoint/syscalls/sys_exit_close")
/// Clear the tracked descriptor after a successful close. Duplicated descriptors can still hold the
/// file open on this backend.
///
/// Attach at close return and read the kernel result from ctx. Match the pending descriptor
/// recorded by enter_close on this thread.
///
/// Returns zero. A successful removal emits one close notification.
int exit_close(struct syscall_trace_exit *ctx) {
    // Recover the entry hook’s thread key.
    u64 pid_tgid = bpf_get_current_pid_tgid();
    // Find the descriptor saved at entry.
    s32 *fd = bpf_map_lookup_elem(&PENDING_CLOSE, &pid_tgid);
    // Ignore closes that were never tracked.
    if (!fd)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Keep the number locally while releasing the pending slot.
    s32 copy = *fd;
    // Avoid matching a later close on this thread.
    bpf_map_delete_elem(&PENDING_CLOSE, &pid_tgid);
    // Leave the tracked entry alone on failure.
    if (ctx->ret != 0)
        // Return control to the kernel without changing the traced operation.
        return 0;
    // Extract the process part of the thread key.
    u32 tgid = (u32)(pid_tgid >> 32);
    // Rebuild the key used by the start hook.
    struct capture_key key = {.tgid = tgid, .fd = copy};
    // Only the first successful removal produces an event.
    if (bpf_map_delete_elem(&ACTIVE_CAPTURE, &key) == 0) {
        // Close has no associated queue type.
        emit(ctx, copy, 3, 0);
    }
    // Return control to the kernel without changing the traced operation.
    return 0;
}

