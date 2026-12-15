use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use camera_core::PhysicalCameraId;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("capture process or file descriptor disappeared")]
    Missing,
    #[error("capture file descriptor is not a V4L2 character device")]
    NotV4l2,
}

pub fn matches_installed(pid: u32, installed: &Path) -> bool {
    let Ok(actual) = fs::metadata(format!("/proc/{pid}/exe")) else {
        return false;
    };
    fs::metadata(installed).is_ok_and(|expected| same_trusted_file(&actual, &expected))
}

fn same_trusted_file(actual: &fs::Metadata, expected: &fs::Metadata) -> bool {
    actual.is_file()
        && actual.uid() == 0
        && actual.mode() & 0o022 == 0
        && actual.dev() == expected.dev()
        && actual.ino() == expected.ino()
}

#[derive(PartialEq, Eq)]
pub struct ProcessIdentity {
    pub ticks: u64,
    pub executable: Option<(u64, u64)>,
    descriptor: Option<(u64, u64, u64)>,
}

pub fn matches_uid(pid: u32, uid: u32) -> bool {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse::<u32>().ok())
        == Some(uid)
}

pub fn process_identity(pid: u32, uid: u32, fd: i32) -> Option<ProcessIdentity> {
    let dir = PathBuf::from(format!("/proc/{pid}"));
    if !matches_uid(pid, uid) {
        return None;
    }
    let ticks = camera_core::v4l2::start_ticks(&fs::read_to_string(dir.join("stat")).ok()?)?;
    let exe = fs::metadata(dir.join("exe")).ok();
    let descriptor = if fd == -1 {
        None
    } else {
        let device = fs::metadata(dir.join(format!("fd/{fd}"))).ok()?;
        Some((device.dev(), device.ino(), device.rdev()))
    };
    Some(ProcessIdentity {
        ticks,
        executable: exe.map(|value| (value.dev(), value.ino())),
        descriptor,
    })
}

pub fn physical_camera(raw: super::KernelEvent) -> Result<(PhysicalCameraId, u64), IdentityError> {
    let (major, minor) = if raw.session_id == 0 {
        descriptor_device(raw.thread_group_id, raw.file_descriptor)?
    } else {
        // Kernel dev_t has 20 minor bits, unlike the userspace stat encoding.
        (raw.device >> 20, raw.device & 0x000f_ffff)
    };
    let sys_char = PathBuf::from(format!("/sys/dev/char/{major}:{minor}"));
    let generation = fs::metadata(&sys_char)
        .map_err(|_| IdentityError::Missing)?
        .ino();
    if !fs::read_link(sys_char.join("subsystem")).is_ok_and(|path| path.ends_with("video4linux")) {
        return Err(IdentityError::NotV4l2);
    }
    let node = fs::canonicalize(&sys_char).map_err(|_| IdentityError::Missing)?;
    if !node
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("video"))
        || node.starts_with("/sys/devices/virtual/video4linux")
        || fs::read_to_string(format!("/run/udev/data/c{major}:{minor}"))
            .is_ok_and(|data| excluded_queue(&data))
    {
        return Err(IdentityError::NotV4l2);
    }
    let display_name = read_trimmed(&sys_char.join("name"));
    if fs::metadata(&sys_char)
        .map_err(|_| IdentityError::Missing)?
        .ino()
        != generation
    {
        return Err(IdentityError::Missing);
    }
    Ok((
        PhysicalCameraId {
            major,
            minor,
            display_name,
        },
        generation,
    ))
}

fn excluded_queue(data: &str) -> bool {
    data.lines()
        .filter_map(|line| line.strip_prefix("E:ID_V4L_CAPABILITIES="))
        .any(|caps| {
            let has = |value| caps.split(':').any(|cap| cap == value);
            has("video_m2m") || has("video_m2m_mplane") || (has("output") && !has("capture"))
        })
}

pub fn removed(device: &PhysicalCameraId, generation: u64) -> bool {
    match fs::metadata(format!("/sys/dev/char/{}:{}", device.major, device.minor)) {
        Ok(meta) => meta.ino() != generation,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn descriptor_device(process_id: u32, fd: i32) -> Result<(u32, u32), IdentityError> {
    let fd_path = PathBuf::from(format!("/proc/{process_id}/fd/{fd}"));
    let metadata = fs::metadata(&fd_path).map_err(|_| IdentityError::Missing)?;
    if !metadata.file_type().is_char_device() {
        return Err(IdentityError::NotV4l2);
    }
    Ok((linux_major(metadata.rdev()), linux_minor(metadata.rdev())))
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn linux_major(device: u64) -> u32 {
    let value = ((device >> 8) & 0xfff) | ((device >> 32) & 0xffff_f000);
    u32::try_from(value).unwrap_or_default()
}

fn linux_minor(device: u64) -> u32 {
    let value = (device & 0xff) | ((device >> 12) & 0xffff_ff00);
    u32::try_from(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{linux_major, linux_minor};

    #[test]
    fn exclude_known_non_camera_queues_only() {
        for (caps, excluded) in [
            (":capture:", false),
            (":output:", true),
            (":capture:video_m2m:", true),
            ("", false),
        ] {
            assert_eq!(
                super::excluded_queue(&format!("E:ID_V4L_CAPABILITIES={caps}")),
                excluded
            );
        }
    }

    #[test]
    fn identity_checks_owner_and_open_descriptor() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let pid = std::process::id();
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let device = std::fs::File::open("/dev/null").unwrap();
        let fd = device.as_raw_fd();
        let first = super::process_identity(pid, uid, fd).unwrap();
        assert!(super::process_identity(pid, uid.wrapping_add(1), fd).is_none());
        let other = std::fs::File::open("/dev/zero").unwrap();
        assert!(first != super::process_identity(pid, uid, other.as_raw_fd()).unwrap());
        assert!(first == super::process_identity(pid, uid, fd).unwrap());
    }

    #[test]
    fn different_executable_is_rejected() {
        let expected = std::fs::metadata("/usr/bin/true").unwrap();
        let other = std::fs::metadata("/proc/self/exe").unwrap();
        assert!(!super::same_trusted_file(&other, &expected));
        assert_eq!(
            super::same_trusted_file(&expected, &expected),
            super::MetadataExt::uid(&expected) == 0
                && super::MetadataExt::mode(&expected) & 0o022 == 0
        );
    }

    #[test]
    fn linux_device_number_round_trip_known_values() {
        let encoded = (81_u64 << 8) | 3;
        assert_eq!(linux_major(encoded), 81);
        assert_eq!(linux_minor(encoded), 3);
    }
}
