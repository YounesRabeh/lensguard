/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "common.h"

/* v4l_streamon/off receive the file and kernel-copied queue type as args 2/3.
 * v4l2_release receives the file as arg 2, including deferred final releases. */
#ifdef LG_aarch64
struct pt_regs { u64 regs[31]; } __attribute__((preserve_access_index));
#define FILE_ARG(ctx) ((ctx)->regs[1])
#define TYPE_ARG(ctx) ((ctx)->regs[2])
#define RESULT(ctx) ((ctx)->regs[0])
#else
struct pt_regs { u64 si, dx, ax; } __attribute__((preserve_access_index));
#define FILE_ARG(ctx) ((ctx)->si)
#define TYPE_ARG(ctx) ((ctx)->dx)
#define RESULT(ctx) ((ctx)->ax)
#endif
struct task_struct {
    struct task_struct *group_leader;
    u64 start_boottime;
} __attribute__((preserve_access_index));
static struct task_struct *(*current_task)(void) = (void *)35;
struct inode { u32 i_rdev; } __attribute__((preserve_access_index));
struct file { struct inode *f_inode; } __attribute__((preserve_access_index));
static long (*read_kernel)(void *, u32, const void *) = (void *)113;

struct pending { u64 file; u32 type; u32 device; };
struct bpf_map_def SEC("maps") CALLS = {
    .type = BPF_MAP_TYPE_HASH, .key_size = sizeof(u64),
    .value_size = sizeof(struct pending), .max_entries = 4096,
};
/* File addresses stay inside this map. The exported map uses opaque IDs. */
struct bpf_map_def SEC("maps") FILE_IDS = {
    .type = BPF_MAP_TYPE_HASH, .key_size = sizeof(u64),
    .value_size = sizeof(u64), .max_entries = 16384,
};

SEC("kprobe/queue_enter")
int queue_enter(struct pt_regs *ctx) {
    u64 tid = bpf_get_current_pid_tgid();
    if (bpf_map_delete_elem(&CALLS, &tid) == 0)
        record_loss(1); /* Previous return was missed. */
    struct pending call = {.file = FILE_ARG(ctx)};
    struct file *file = (void *)call.file;
    struct inode *inode = 0;
    if (read_kernel(&call.type, sizeof(call.type), (void *)TYPE_ARG(ctx))) {
        record_loss(1);
        return 0;
    }
    if (!capture_queue(call.type))
        return 0;
    if (read_kernel(&inode, sizeof(struct inode *), &file->f_inode) ||
        read_kernel(&call.device, sizeof(call.device), &inode->i_rdev) ||
        bpf_map_update_elem(&CALLS, &tid, &call, BPF_ANY))
        record_loss(1);
    return 0;
}

static __attribute__((always_inline)) void finish(void *ctx, u64 file, u32 operation, u32 type) {
    u64 *id = bpf_map_lookup_elem(&FILE_IDS, &file);
    if (!id)
        return;
    u64 key = *id;
    struct kernel_event *start = bpf_map_lookup_elem(&ACTIVE_CAPTURE, &key);
    if (!start) {
        bpf_map_delete_elem(&FILE_IDS, &file);
        return;
    }
    struct kernel_event event = *start;
    if (type && event.buffer_type != type)
        return;
    /* Preserve the initiating UID even when another process closes the file. */
    event.timestamp_ns = bpf_ktime_get_ns();
    event.operation = operation;
    bpf_map_delete_elem(&FILE_IDS, &file);
    if (!bpf_map_delete_elem(&ACTIVE_CAPTURE, &key))
        publish(ctx, &event);
}

static __attribute__((always_inline)) int returned(struct pt_regs *ctx, u32 operation) {
    u64 tid = bpf_get_current_pid_tgid();
    struct pending *pending = bpf_map_lookup_elem(&CALLS, &tid);
    if (!pending)
        return 0;
    struct pending call = *pending;
    bpf_map_delete_elem(&CALLS, &tid);
    if ((s32)RESULT(ctx) != 0)
        return 0;
    if (operation == 2) {
        finish(ctx, call.file, operation, call.type);
        return 0;
    }
    u64 id = bpf_ktime_get_ns();
    struct kernel_event event = {
        .timestamp_ns = id, .session_id = id, .pid_tgid = tid,
        .uid_gid = bpf_get_current_uid_gid(), .fd = -1, .operation = 1,
        .device = call.device, .buffer_type = call.type,
    };
    struct task_struct *leader = 0;
    if (!read_kernel(&leader, sizeof(struct task_struct *), &current_task()->group_leader))
        read_kernel(&event.leader_start_ns, sizeof(u64), &leader->start_boottime);
    if (bpf_map_lookup_elem(&FILE_IDS, &call.file))
        return 0;
    if (bpf_map_update_elem(&ACTIVE_CAPTURE, &id, &event, 1 /* NOEXIST */)) {
        record_loss(1);
        return 0;
    }
    if (bpf_map_update_elem(&FILE_IDS, &call.file, &id, 1)) {
        bpf_map_delete_elem(&ACTIVE_CAPTURE, &id);
        record_loss(1);
        return 0;
    }
    publish(ctx, &event);
    return 0;
}
SEC("kretprobe/started")
int started(struct pt_regs *ctx) { return returned(ctx, 1); }
SEC("kretprobe/stopped")
int stopped(struct pt_regs *ctx) { return returned(ctx, 2); }
SEC("kprobe/released")
int released(struct pt_regs *ctx) {
    finish(ctx, FILE_ARG(ctx), 3, 0);
    return 0;
}
