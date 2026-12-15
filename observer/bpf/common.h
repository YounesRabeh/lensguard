/* SPDX-License-Identifier: GPL-3.0-or-later */
typedef unsigned int u32;
typedef signed int s32;
typedef unsigned long long u64;
typedef signed long long s64;

#define SEC(name) __attribute__((section(name), used))
#define BPF_MAP_TYPE_HASH 1
#define BPF_MAP_TYPE_PERF_EVENT_ARRAY 4
#define BPF_ANY 0
#define BPF_F_CURRENT_CPU 0xffffffffULL
#define VIDIOC_STREAMON 0x40045612U
#define VIDIOC_STREAMOFF 0x40045613U

struct bpf_map_def {
    u32 type;
    u32 key_size;
    u32 value_size;
    u32 max_entries;
    u32 map_flags;
};

struct kernel_event {
    u64 timestamp_ns;
    u64 pid_tgid;
    u64 uid_gid;
    s32 fd;
    u32 operation;
    s64 result;
    u64 session_id; /* zero for the syscall fallback */
    u32 device;
    u32 buffer_type;
    u64 leader_start_ns;
};

struct bpf_map_def SEC("maps") EVENTS = {
#ifdef USE_RING_BUFFER
    .type = 27, /* BPF_MAP_TYPE_RINGBUF */
    .max_entries = 1 << 20,
#else
    .type = BPF_MAP_TYPE_PERF_EVENT_ARRAY,
    .key_size = sizeof(u32),
    .value_size = sizeof(u32),
#endif
};

struct bpf_map_def SEC("maps") LOSSES = {
    .type = 2, /* BPF_MAP_TYPE_ARRAY */
    .key_size = sizeof(u32),
    .value_size = sizeof(u64),
    .max_entries = 2,
};

struct bpf_map_def SEC("maps") ACTIVE_CAPTURE = {
    .type = BPF_MAP_TYPE_HASH,
    .key_size = sizeof(u64),
    .value_size = sizeof(struct kernel_event),
    .max_entries = 16384,
};

static u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
static u64 (*bpf_get_current_uid_gid)(void) = (void *)15;
static u64 (*bpf_ktime_get_ns)(void) = (void *)5;
static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
static long (*bpf_map_update_elem)(void *map, const void *key, const void *value, u64 flags) = (void *)2;
static long (*bpf_map_delete_elem)(void *map, const void *key) = (void *)3;
static inline __attribute__((always_inline)) void record_loss(u32 index) {
    u64 *count = bpf_map_lookup_elem(&LOSSES, &index);
    if (count)
        __sync_fetch_and_add(count, 1);
}

#ifdef USE_RING_BUFFER
static long (*bpf_ringbuf_output)(void *, const void *, u64, u64) = (void *)130;
#else
static long (*bpf_perf_event_output)(void *ctx, void *map, u64 flags, const void *data, u64 size) = (void *)25;
#endif

static inline __attribute__((always_inline)) int capture_queue(u32 type) {
    return type == 1 || type == 9; /* VIDEO_CAPTURE and VIDEO_CAPTURE_MPLANE */
}

static inline __attribute__((always_inline)) void publish(void *ctx, struct kernel_event *event) {
#ifdef USE_RING_BUFFER
    if (bpf_ringbuf_output(&EVENTS, event, sizeof(*event), 0))
#else
    if (bpf_perf_event_output(ctx, &EVENTS, BPF_F_CURRENT_CPU, event, sizeof(*event)))
#endif
        record_loss(0);
}

_Static_assert(sizeof(struct kernel_event) == 64, "Rust event ABI mismatch");
char LICENSE[] SEC("license") = "GPL";
