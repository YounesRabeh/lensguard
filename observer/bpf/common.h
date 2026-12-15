/* SPDX-License-Identifier: GPL-3.0-or-later */
// Use 32 bits for IDs, operations and queue types.
typedef unsigned int u32;
// Allow negative descriptor sentinels.
typedef signed int s32;
// Keep packed IDs and nanosecond timestamps intact.
typedef unsigned long long u64;
// Preserve signed return values in the shared event.
typedef signed long long s64;

// Keep ELF sections that Aya locates by name.
#define SEC(name) __attribute__((section(name), used))
// Select a keyed map for tracked streams.
#define BPF_MAP_TYPE_HASH 1
// Select an array of per-CPU perf descriptors.
#define BPF_MAP_TYPE_PERF_EVENT_ARRAY 4
// Allow insertion or replacement of a pending call.
#define BPF_ANY 0
// Route perf output through the CPU running the hook.
#define BPF_F_CURRENT_CPU 0xffffffffULL
// Recognize the V4L2 request to start a queue.
#define VIDIOC_STREAMON 0x40045612U
// Recognize the matching stop request.
#define VIDIOC_STREAMOFF 0x40045613U

// Describe each map in the layout expected by the loader.
struct bpf_map_def {
    // Choose the kernel map implementation.
    u32 type;
    // Specify how many bytes identify an entry.
    u32 key_size;
    // Specify how many bytes each entry stores.
    u32 value_size;
    // Bound map capacity at load time.
    u32 max_entries;
    // Leave optional creation flags at zero unless specified.
    u32 map_flags;
};

// Match the native-endian record decoded by Rust.
struct kernel_event {
    // Order observations from different CPUs on a monotonic clock.
    u64 timestamp_ns;
    // Pack the thread group above the individual thread ID.
    u64 pid_tgid;
    // Keep the UID in the low word for per-user routing.
    u64 uid_gid;
    // Use a descriptor for syscall events and -1 for file-based tracking.
    s32 fd;
    // Distinguish start, stop and final close.
    u32 operation;
    // Successful stream operations carry zero.
    s64 result;
    // Identify an open-file session without exposing its address.
    u64 session_id; /* zero for the syscall fallback */
    // Carry the kernel device number when a file is available.
    u32 device;
    // Distinguish single-plane and multi-plane capture.
    u32 buffer_type;
    // Compare the initiating process lifetime against procfs.
    u64 leader_start_ns;
};

// Expose one transport map under the same name in both builds.
struct bpf_map_def SEC("maps") EVENTS = {
// Select the shared queue at compile time.
#ifdef USE_RING_BUFFER
    // Use the kernel ring buffer map type.
    .type = 27, /* BPF_MAP_TYPE_RINGBUF */
    // Reserve one MiB for event records.
    .max_entries = 1 << 20,
// Configure the default per-CPU transport.
#else
    // Let Aya populate a perf event array.
    .type = BPF_MAP_TYPE_PERF_EVENT_ARRAY,
    // Index the array by CPU number.
    .key_size = sizeof(u32),
    // Store one perf descriptor per slot.
    .value_size = sizeof(u32),
// Finish the transport-specific layout.
#endif
};

// Let userspace distinguish dropped notifications from lost tracking state.
struct bpf_map_def SEC("maps") LOSSES = {
    // Use an array so both counters exist from startup.
    .type = 2, /* BPF_MAP_TYPE_ARRAY */
    // Index counters by failure category.
    .key_size = sizeof(u32),
    // Keep a cumulative 64-bit count.
    .value_size = sizeof(u64),
    // Reserve slot zero for delivery and slot one for tracking.
    .max_entries = 2,
};

// Keep successful starts available for recovery after a delivery gap.
struct bpf_map_def SEC("maps") ACTIVE_CAPTURE = {
    // Allow direct lookup and deletion by stream key.
    .type = BPF_MAP_TYPE_HASH,
    // Fit a session ID or a pair of 32-bit process and descriptor fields.
    .key_size = sizeof(u64),
    // Save enough metadata to replay a start.
    .value_size = sizeof(struct kernel_event),
    // Bound the number of simultaneous captures.
    .max_entries = 16384,
};

// Read the current thread and process IDs together.
static u64 (*bpf_get_current_pid_tgid)(void) = (void *)14;
// Read the caller credentials at the hook.
static u64 (*bpf_get_current_uid_gid)(void) = (void *)15;
// Use kernel monotonic time for ordering.
static u64 (*bpf_ktime_get_ns)(void) = (void *)5;
// Find an existing value by key.
static void *(*bpf_map_lookup_elem)(void *map, const void *key) = (void *)1;
// Insert or replace a value according to the supplied flags.
static long (*bpf_map_update_elem)(void *map, const void *key, const void *value, u64 flags) = (void *)2;
// Remove pending calls and completed streams.
static long (*bpf_map_delete_elem)(void *map, const void *key) = (void *)3;
/// Count failures even when the event channel is full. Userspace can replay lost notifications, but
/// a broken tracking map requires a restart.
///
/// Pass index zero for dropped notifications and one for tracking failures. Use the tracking slot
/// only when a replay cannot repair the gap.
///
/// Returns void. The counter is updated in place if its map entry exists.
static inline __attribute__((always_inline)) void record_loss(u32 index) {
    // Locate the counter for this kind of failure.
    u64 *count = bpf_map_lookup_elem(&LOSSES, &index);
    // The verifier requires a null check before accessing map memory.
    if (count)
        // Increment atomically because several CPUs may report losses.
        __sync_fetch_and_add(count, 1);
}

// Select the helper matching the compiled event map.
#ifdef USE_RING_BUFFER
// Copy a record into the shared ring.
static long (*bpf_ringbuf_output)(void *, const void *, u64, u64) = (void *)130;
// Use perf delivery in the default build.
#else
// Send a record using the active trace context and CPU.
static long (*bpf_perf_event_output)(void *ctx, void *map, u64 flags, const void *data, u64 size) = (void *)25;
// Keep unused transport helpers out of the object.
#endif

/// Accept the two video capture queue types. Output and metadata queues can use the same stream
/// commands and must be filtered separately.
///
/// Pass the V4L2 buffer type as type after copying the selector. Check this before registering a
/// stream request.
///
/// Returns one for video capture or multi-plane video capture and zero for other queue types.
static inline __attribute__((always_inline)) int capture_queue(u32 type) {
    // Match the V4L2 single-plane and multi-plane constants.
    return type == 1 || type == 9; /* VIDEO_CAPTURE and VIDEO_CAPTURE_MPLANE */
}

/// Send one fixed-size metadata record to the observer. On delivery failure the active map remains
/// available for reconciliation.
///
/// Pass the current hook context as ctx and a fully initialized metadata record as event. Update
/// tracking maps before calling so a dropped notification can be replayed.
///
/// Returns void. A failed delivery increments the recoverable loss counter.
static inline __attribute__((always_inline)) void publish(void *ctx, struct kernel_event *event) {
// Use the shared ring when built in.
#ifdef USE_RING_BUFFER
    // Check the helper result after copying the entire record.
    if (bpf_ringbuf_output(&EVENTS, event, sizeof(*event), 0))
// Use CPU-local delivery otherwise.
#else
    // Ask the current CPU to publish through its own perf slot.
    if (bpf_perf_event_output(ctx, &EVENTS, BPF_F_CURRENT_CPU, event, sizeof(*event)))
// Both output helpers return a nonzero value on failure.
#endif
        // Request a replay from the active map.
        record_loss(0);
}

// Catch layout drift before Rust tries to decode a record.
_Static_assert(sizeof(struct kernel_event) == 64, "Rust event ABI mismatch");
// Declare the BPF program license to the kernel loader.
char LICENSE[] SEC("license") = "GPL";
