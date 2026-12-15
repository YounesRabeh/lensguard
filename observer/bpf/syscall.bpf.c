/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "common.h"
static long (*read_user)(void *, u32, const void *) = (void *)112;

/* These are the per-syscall tracepoint records, not raw_syscalls records.
 * Only declare fields we read. Aya relocates their offsets using kernel BTF. */
struct syscall_trace_enter {
    unsigned long args[3];
} __attribute__((preserve_access_index));

struct syscall_trace_exit {
    long ret;
} __attribute__((preserve_access_index));

struct pending_ioctl {
    s32 fd;
    u32 command;
    u32 buffer_type;
};

struct capture_key {
    u32 tgid;
    s32 fd;
};

struct bpf_map_def SEC("maps") PENDING_IOCTL = {
    .type = BPF_MAP_TYPE_HASH,
    .key_size = sizeof(u64),
    .value_size = sizeof(struct pending_ioctl),
    .max_entries = 4096,
};

struct bpf_map_def SEC("maps") PENDING_CLOSE = {
    .type = BPF_MAP_TYPE_HASH,
    .key_size = sizeof(u64),
    .value_size = sizeof(s32),
    .max_entries = 4096,
};

static __attribute__((always_inline)) void emit(void *ctx, s32 fd, u32 operation, u32 type) {
    struct kernel_event event = {
        .timestamp_ns = bpf_ktime_get_ns(),
        .pid_tgid = bpf_get_current_pid_tgid(),
        .uid_gid = bpf_get_current_uid_gid(),
        .fd = fd,
        .operation = operation,
        .buffer_type = type,
    };
    if (operation == 1) {
        struct capture_key key = {.tgid = event.pid_tgid >> 32, .fd = fd};
        if (bpf_map_update_elem(&ACTIVE_CAPTURE, &key, &event, BPF_ANY))
            record_loss(1);
    }
    publish(ctx, &event);
}

SEC("tracepoint/syscalls/sys_enter_ioctl")
int enter_ioctl(struct syscall_trace_enter *ctx) {
    u32 command = (u32)ctx->args[1];
    if (command != VIDIOC_STREAMON && command != VIDIOC_STREAMOFF)
        return 0;
    u64 pid_tgid = bpf_get_current_pid_tgid();
    struct pending_ioctl pending = {.fd = (s32)ctx->args[0], .command = command};
    /* Read only the queue selector, never the buffer or its contents. */
    long unreadable = read_user(&pending.buffer_type, sizeof(u32), (void *)ctx->args[2]);
    if (unreadable)
        pending.buffer_type = 0;
    else if (!capture_queue(pending.buffer_type))
        return 0;
    if (bpf_map_update_elem(&PENDING_IOCTL, &pid_tgid, &pending, BPF_ANY))
        record_loss(1);
    return 0;
}

SEC("tracepoint/syscalls/sys_exit_ioctl")
int exit_ioctl(struct syscall_trace_exit *ctx) {
    u64 pid_tgid = bpf_get_current_pid_tgid();
    struct pending_ioctl *pending = bpf_map_lookup_elem(&PENDING_IOCTL, &pid_tgid);
    if (!pending)
        return 0;
    struct pending_ioctl copy = *pending;
    bpf_map_delete_elem(&PENDING_IOCTL, &pid_tgid);
    if (ctx->ret != 0)
        return 0;
    /* Invalid pointers normally fail the ioctl. Only a successful but
     * unclassifiable stream operation makes our state unreliable. */
    if (!copy.buffer_type) {
        record_loss(1);
        return 0;
    }
    u32 tgid = (u32)(pid_tgid >> 32);
    struct capture_key key = {.tgid = tgid, .fd = copy.fd};
    if (copy.command == VIDIOC_STREAMON) {
        emit(ctx, copy.fd, 1, copy.buffer_type);
    } else if (bpf_map_delete_elem(&ACTIVE_CAPTURE, &key) == 0) {
        emit(ctx, copy.fd, 2, copy.buffer_type);
    }
    return 0;
}

SEC("tracepoint/syscalls/sys_enter_close")
int enter_close(struct syscall_trace_enter *ctx) {
    u64 pid_tgid = bpf_get_current_pid_tgid();
    struct capture_key key = {.tgid = (u32)(pid_tgid >> 32), .fd = (s32)ctx->args[0]};
    if (bpf_map_lookup_elem(&ACTIVE_CAPTURE, &key) &&
        bpf_map_update_elem(&PENDING_CLOSE, &pid_tgid, &key.fd, BPF_ANY))
        record_loss(1);
    return 0;
}

SEC("tracepoint/syscalls/sys_exit_close")
int exit_close(struct syscall_trace_exit *ctx) {
    u64 pid_tgid = bpf_get_current_pid_tgid();
    s32 *fd = bpf_map_lookup_elem(&PENDING_CLOSE, &pid_tgid);
    if (!fd)
        return 0;
    s32 copy = *fd;
    bpf_map_delete_elem(&PENDING_CLOSE, &pid_tgid);
    if (ctx->ret != 0)
        return 0;
    u32 tgid = (u32)(pid_tgid >> 32);
    struct capture_key key = {.tgid = tgid, .fd = copy};
    if (bpf_map_delete_elem(&ACTIVE_CAPTURE, &key) == 0) {
        emit(ctx, copy, 3, 0);
    }
    return 0;
}

