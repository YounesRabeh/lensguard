// Read filesystem metadata and text records.
use std::fs;
// Inspect Unix device types, inode numbers and ownership.
use std::os::unix::fs::{FileTypeExt, MetadataExt};
// Borrow paths for lookups and own paths that must be stored.
use std::path::{Path, PathBuf};

// Return only the camera metadata understood by the daemon.
use camera_core::PhysicalCameraId;
// Derive standard error handling for this module.
use thiserror::Error;

// Generate error formatting and conversions from the annotated variants.
#[derive(Debug, Error)]
// Distinguish disappearing objects from unsuitable devices.
pub enum IdentityError {
    // Explain why the original observation could no longer be resolved.
    #[error("capture process or file descriptor disappeared")]
    // Represent a missing process, descriptor or sysfs node.
    Missing,
    // Explain why a device was rejected during classification.
    #[error("capture file descriptor is not a V4L2 character device")]
    // Group non-video and excluded video nodes.
    NotV4l2,
}

/// Check whether a live process runs the expected installed executable. Follow the procfs link to
/// compare file identities even if the packaged path was replaced.
///
/// Supply the live pid and the trusted installed path. Use this after checking that the path is
/// allowed by policy.
///
/// Returns true only for the same trusted file. Either metadata lookup can fail closed.
pub fn matches_installed(pid: u32, installed: &Path) -> bool {
    // Read metadata from the file actually executing.
    let Ok(actual) = fs::metadata(format!("/proc/{pid}/exe")) else {
        // Reject a missing or inaccessible executable.
        return false;
    };
    // Require the installation to exist and pass every trust check.
    fs::metadata(installed).is_ok_and(|expected| same_trusted_file(&actual, &expected))
}

/// Compare the running file with the trusted installation. Device and inode identify the same file
/// while ownership and mode restrict who can modify it.
///
/// Pass metadata for the running executable as actual and the installed file as expected. Compare
/// the files after resolving their paths.
///
/// Returns true only for a regular root-owned file with safe permissions and matching filesystem
/// and inode.
fn same_trusted_file(actual: &fs::Metadata, expected: &fs::Metadata) -> bool {
    // Exclude special files and directories.
    actual.is_file()
        // Require root ownership.
        && actual.uid() == 0
        // Reject group and public writes.
        && actual.mode() & 0o022 == 0
        // Require the same underlying filesystem.
        && actual.dev() == expected.dev()
        // Check the file number on that filesystem.
        && actual.ino() == expected.ino()
}

// Compare all fields when checking two identity snapshots.
#[derive(PartialEq, Eq)]
// Capture the facts that must remain stable during attribution.
pub struct ProcessIdentity {
    // Use process start ticks to distinguish recycled PIDs.
    pub ticks: u64,
    // Keep the executable’s filesystem and inode when readable.
    pub executable: Option<(u64, u64)>,
    // Remember the descriptor’s filesystem, inode and device number when applicable.
    descriptor: Option<(u64, u64, u64)>,
}

/// Compare the real UID from procfs with the kernel observation. Missing or malformed credentials
/// cannot authorize a match.
///
/// Pass the live pid and expected real uid from the kernel or peer credentials before reading other
/// process information.
///
/// Returns true for an exact match and false for a mismatch, malformed status or unavailable
/// process.
pub fn matches_uid(pid: u32, uid: u32) -> bool {
    // Read the process status while the PID is still present.
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        // Fail closed when the status is inaccessible.
        return false;
    };
    // Search the status document for the credentials record.
    status
        // Examine one field per line.
        .lines()
        // Discard the field name and retain the UID columns.
        .find_map(|line| line.strip_prefix("Uid:"))
        // Select the real UID in the first column.
        .and_then(|value| value.split_whitespace().next())
        // Accept only a numeric user ID.
        .and_then(|value| value.parse::<u32>().ok())
        // Require the same UID as the event.
        == Some(uid)
}

/// Take one process snapshot for comparison around device and policy lookups. File-based probes
/// supply their own device identity and therefore omit the descriptor lookup.
///
/// Pass the process pid, expected uid and observed fd. Use -1 for file-based probes and compare
/// snapshots before and after attribution.
///
/// Returns a snapshot with optional executable identity, or no value if the owner, birth time or
/// required descriptor cannot be verified.
pub fn process_identity(pid: u32, uid: u32, fd: i32) -> Option<ProcessIdentity> {
    // Use the same process directory for every lookup.
    let dir = PathBuf::from(format!("/proc/{pid}"));
    // Stop when the observed UID no longer matches.
    if !matches_uid(pid, uid) {
        // Leave the caller without a usable result.
        return None;
    }
    // Extract process birth ticks using the shared procfs parser.
    let ticks = camera_core::v4l2::start_ticks(&fs::read_to_string(dir.join("stat")).ok()?)?;
    // Keep executable identity optional for anonymous activity.
    let exe = fs::metadata(dir.join("exe")).ok();
    // Recognize the sentinel used by open-file probes.
    let descriptor = if fd == -1 {
        // No userspace descriptor is required on this path.
        None
    // Handle the alternative case.
    } else {
        // Follow the live descriptor link without opening the camera.
        let device = fs::metadata(dir.join(format!("fd/{fd}"))).ok()?;
        // Retain both the filesystem identity and represented device.
        Some((device.dev(), device.ino(), device.rdev()))
    };
    // Bundle the observations for a later equality check.
    Some(ProcessIdentity {
        // Include the process lifetime.
        ticks,
        // Reduce the executable to its device and inode.
        executable: exe.map(|value| (value.dev(), value.ino())),
        // Include the optional descriptor fingerprint.
        descriptor,
    })
}

/// Resolve a candidate from procfs or a kernel device number without opening a camera. Check the
/// sysfs generation twice to catch replacement during lookup and return it for later removal
/// checks.
///
/// Pass the validated start event as raw. Keep the returned generation together with the device for
/// subsequent removal checks.
///
/// Returns device metadata and the sysfs inode, or an identity error for a missing, changed or
/// excluded node.
pub fn physical_camera(raw: super::KernelEvent) -> Result<(PhysicalCameraId, u64), IdentityError> {
    // Choose the source of the device number by backend.
    let (major, minor) = if raw.session_id == 0 {
        // Resolve the syscall descriptor while it still belongs to this process.
        descriptor_device(raw.thread_group_id, raw.file_descriptor)?
    // Handle the alternative case.
    } else {
        // Kernel dev_t has 20 minor bits, unlike the userspace stat encoding.
        // Split the kernel encoding into major and minor numbers.
        (raw.device >> 20, raw.device & 0x000f_ffff)
    };
    // Find the character device in sysfs.
    let sys_char = PathBuf::from(format!("/sys/dev/char/{major}:{minor}"));
    // Read metadata before inspecting the node.
    let generation = fs::metadata(&sys_char)
        // Treat an unavailable node as missing.
        .map_err(|_| IdentityError::Missing)?
        // Use the sysfs inode as a generation marker.
        .ino();
    // Check subsystem membership independently of the node name.
    if !fs::read_link(sys_char.join("subsystem")).is_ok_and(|path| path.ends_with("video4linux")) {
        // Reject character devices outside video4linux.
        return Err(IdentityError::NotV4l2);
    }
    // Follow the sysfs link to inspect the actual device hierarchy.
    let node = fs::canonicalize(&sys_char).map_err(|_| IdentityError::Missing)?;
    // Reject unexpected names and known non-camera devices.
    if !node
        // Examine the final component of the canonical path.
        .file_name()
        // Require a readable node name.
        .and_then(|n| n.to_str())
        // Look for a video node within the subsystem.
        .is_some_and(|n| n.starts_with("video"))
        // Exclude the standard virtual video hierarchy.
        || node.starts_with("/sys/devices/virtual/video4linux")
        // Consult local udev properties when available.
        || fs::read_to_string(format!("/run/udev/data/c{major}:{minor}"))
            // Exclude only capabilities recognized by the filter.
            .is_ok_and(|data| excluded_queue(&data))
    {
        // Stop before creating a camera identity for an excluded node.
        return Err(IdentityError::NotV4l2);
    }
    // Read the optional label exposed by the driver.
    let display_name = read_trimmed(&sys_char.join("name"));
    // Read the same sysfs link again after classification.
    if fs::metadata(&sys_char)
        // Detect disappearance during the lookup.
        .map_err(|_| IdentityError::Missing)?
        // Compare the current inode.
        .ino()
        // Reject a different generation at the same device number.
        != generation
    {
        // Discard metadata collected across a replacement.
        return Err(IdentityError::Missing);
    }
    // Keep the public camera identity separate from the local generation.
    Ok((
        // Build the metadata shared with the daemon.
        PhysicalCameraId {
            // Identify the device class numerically.
            major,
            // Distinguish individual nodes within that class.
            minor,
            // Include the label only when available.
            display_name,
        },
        // Preserve the generation for subsequent hotplug checks.
        generation,
    ))
}

/// Inspect the optional V4L2 capability property in the udev database. Missing tags alone cannot
/// establish that a node is unsuitable.
///
/// Pass the complete udev record as data after resolving the device. Use this as a negative filter
/// only.
///
/// Returns true on an explicit exclusion. False also covers missing capability information.
fn excluded_queue(data: &str) -> bool {
    // Process the database one property at a time.
    data.lines()
        // Ignore properties unrelated to video capabilities.
        .filter_map(|line| line.strip_prefix("E:ID_V4L_CAPABILITIES="))
        // A known exclusion on any capability line is sufficient.
        .any(|caps| {
            // Match whole colon-separated tags.
            let has = |value| caps.split(':').any(|cap| cap == value);
            // Exclude memory-to-memory processing and output-only devices.
            has("video_m2m") || has("video_m2m_mplane") || (has("output") && !has("capture"))
        })
}

/// Check whether a tracked sysfs node disappeared or was replaced. Temporary permission and I/O
/// errors alone do not prove removal.
///
/// Pass the original device and its generation from the same lookup. Call on a device notification
/// or safety check.
///
/// Returns true on disappearance or replacement. Other lookup failures leave the candidate in
/// place.
pub fn removed(device: &PhysicalCameraId, generation: u64) -> bool {
    // Look up the current node by the previously recorded numbers.
    match fs::metadata(format!("/sys/dev/char/{}:{}", device.major, device.minor)) {
        // A different inode indicates a replacement.
        Ok(meta) => meta.ino() != generation,
        // Only a missing path confirms disappearance on error.
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Resolve a descriptor into Linux device numbers using metadata alone. Reject ordinary files
/// before interpreting their device fields.
///
/// Pass the owning `process_id` and a nonnegative fd from a syscall event. Check descriptor identity
/// around this lookup.
///
/// Returns the major and minor numbers or an error for a vanished descriptor or non-character file.
fn descriptor_device(process_id: u32, fd: i32) -> Result<(u32, u32), IdentityError> {
    // Locate the descriptor in the owning process.
    let fd_path = PathBuf::from(format!("/proc/{process_id}/fd/{fd}"));
    // Follow its link without reading any device data.
    let metadata = fs::metadata(&fd_path).map_err(|_| IdentityError::Missing)?;
    // Verify that the target is a character device.
    if !metadata.file_type().is_char_device() {
        // Reject files that have no usable character device number.
        return Err(IdentityError::NotV4l2);
    }
    // Decode the userspace stat representation of the device.
    Ok((linux_major(metadata.rdev()), linux_minor(metadata.rdev())))
}

/// Read an optional sysfs label for display. Empty values and unavailable files leave the name
/// unspecified.
///
/// Pass the path of a small text attribute such as the sysfs device name. Use only for optional
/// labels.
///
/// Returns nonempty trimmed text or no value on read failure or blank content.
fn read_trimmed(path: &Path) -> Option<String> {
    // Read the text attribute.
    fs::read_to_string(path)
        // Allow the camera to work without a label.
        .ok()
        // Remove surrounding whitespace and the sysfs newline.
        .map(|value| value.trim().to_owned())
        // Treat whitespace-only labels as missing.
        .filter(|value| !value.is_empty())
}

/// Extract the major number from a Linux stat device value. Its low and high bits occupy separate
/// ranges in the userspace representation.
///
/// Pass the device value from userspace stat metadata. Kernel event device numbers use a different
/// encoding.
///
/// Returns the reconstructed major number as an unsigned 32-bit value.
fn linux_major(device: u64) -> u32 {
    // Combine the low twelve bits with the extended major field.
    let value = ((device >> 8) & 0xfff) | ((device >> 32) & 0xffff_f000);
    // Return the reconstructed 32-bit number.
    u32::try_from(value).unwrap_or_default()
}

/// Extract the minor number from the userspace device encoding. Preserve extended device numbers
/// above the low byte.
///
/// Pass the same userspace device value used for the major lookup. Pair both results when resolving
/// the sysfs path.
///
/// Returns the reconstructed minor number as an unsigned 32-bit value.
fn linux_minor(device: u64) -> u32 {
    // Reassemble the low byte and shifted high bits.
    let value = (device & 0xff) | ((device >> 12) & 0xffff_ff00);
    // Return the minor number in the shared representation.
    u32::try_from(value).unwrap_or_default()
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Exercise both halves of userspace device decoding.
    use super::{linux_major, linux_minor};

    // Run this check in the Rust test harness.
    #[test]
    /// Check that the capability filter only rejects known exclusions. Incomplete udev data must
    /// still permit further classification.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer exclude_known_non_camera_queues_only`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn exclude_known_non_camera_queues_only() {
        // Pair each capability list with the expected exclusion decision.
        for (caps, excluded) in [
            // Keep a capture node.
            (":capture:", false),
            // Reject a pure output node.
            (":output:", true),
            // Exclude processing nodes even with a capture queue.
            (":capture:video_m2m:", true),
            // Do not infer exclusion from an empty list.
            ("", false),
        ] {
            // Compare the observed value with the expected result.
            assert_eq!(
                // Wrap the test tags in a udev property line.
                super::excluded_queue(&format!("E:ID_V4L_CAPABILITIES={caps}")),
                // Compare against this case’s expected decision.
                excluded
            );
        }
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Check process ownership and descriptor stability with harmless devices. Two descriptors for
    /// different nodes must produce different fingerprints even in the same process.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer identity_checks_owner_and_open_descriptor`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn identity_checks_owner_and_open_descriptor() {
        // Borrow numeric descriptors from open files.
        use std::os::fd::AsRawFd;
        // Read the test process’s UID.
        use std::os::unix::fs::MetadataExt;
        // Inspect the current test process.
        let pid = std::process::id();
        // Use its real filesystem owner for the positive case.
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        // Choose a character device that exposes no camera data.
        let device = std::fs::File::open("/dev/null").unwrap();
        // Keep the file alive while borrowing its descriptor.
        let fd = device.as_raw_fd();
        // Take a reference snapshot.
        let first = super::process_identity(pid, uid, fd).unwrap();
        // A different claimed owner must fail validation.
        assert!(super::process_identity(pid, uid.wrapping_add(1), fd).is_none());
        // Open a different character device under the same UID.
        let other = std::fs::File::open("/dev/zero").unwrap();
        // Detect the changed descriptor identity.
        assert!(first != super::process_identity(pid, uid, other.as_raw_fd()).unwrap());
        // Repeated observations of the original file should agree.
        assert!(first == super::process_identity(pid, uid, fd).unwrap());
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Verify that unrelated executables cannot share trusted status. The positive case also checks
    /// owner and write permissions on the installed fixture.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer different_executable_is_rejected`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn different_executable_is_rejected() {
        // Use a standard installed executable as the reference.
        let expected = std::fs::metadata("/usr/bin/true").unwrap();
        // Compare it with the running test binary.
        let other = std::fs::metadata("/proc/self/exe").unwrap();
        // Reject a different file even when both are root-owned.
        assert!(!super::same_trusted_file(&other, &expected));
        // Compare the observed value with the expected result.
        assert_eq!(
            // Compare the reference file with itself.
            super::same_trusted_file(&expected, &expected),
            // Compute the expected ownership condition.
            super::MetadataExt::uid(&expected) == 0
                // Also require safe write permissions.
                && super::MetadataExt::mode(&expected) & 0o022 == 0
        );
    }

    // Run this check in the Rust test harness.
    #[test]
    /// Check a familiar video device encoding. Both numbers must survive extraction from one stat
    /// value.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer linux_device_number_round_trip_known_values`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn linux_device_number_round_trip_known_values() {
        // Encode major 81 and minor 3.
        let encoded = (81_u64 << 8) | 3;
        // Recover the video major.
        assert_eq!(linux_major(encoded), 81);
        // Recover the node number.
        assert_eq!(linux_minor(encoded), 3);
    }
}
