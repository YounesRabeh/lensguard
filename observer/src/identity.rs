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
    descriptor: (u64, u64, u64),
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
    let device = fs::metadata(dir.join(format!("fd/{fd}"))).ok()?;
    Some(ProcessIdentity {
        ticks,
        executable: exe.map(|value| (value.dev(), value.ino())),
        descriptor: (device.dev(), device.ino(), device.rdev()),
    })
}

pub fn physical_camera(process_id: u32, fd: i32) -> Result<PhysicalCameraId, IdentityError> {
    let fd_path = PathBuf::from(format!("/proc/{process_id}/fd/{fd}"));
    let metadata = fs::metadata(&fd_path).map_err(|_| IdentityError::Missing)?;
    if !metadata.file_type().is_char_device() {
        return Err(IdentityError::NotV4l2);
    }
    let major = linux_major(metadata.rdev());
    let minor = linux_minor(metadata.rdev());
    let sys_char = PathBuf::from(format!("/sys/dev/char/{major}:{minor}"));
    let uevent = fs::read_to_string(sys_char.join("uevent"))
        .or_else(|_| fs::read_to_string(sys_char.join("device/uevent")))
        .map_err(|_| IdentityError::NotV4l2)?;
    let devname = uevent
        .lines()
        .find_map(|line| line.strip_prefix("DEVNAME="))
        .ok_or(IdentityError::NotV4l2)?;
    if !devname.starts_with("video") {
        return Err(IdentityError::NotV4l2);
    }

    let class_path = PathBuf::from("/sys/class/video4linux").join(devname);
    Ok(PhysicalCameraId {
        major,
        minor,
        display_name: read_trimmed(&class_path.join("name")),
    })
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
