//! Keep the root-owned socket writable only by users registered with logind.
use rustix::fs::{XattrFlags, setxattr};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub fn users() -> io::Result<BTreeSet<u32>> {
    let dir = Path::new("/run/systemd/users");
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    let mut users = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        let Some(uid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if uid != 0
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && entry
                .metadata()
                .is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
        {
            users.insert(uid);
        }
    }
    Ok(users)
}

pub fn apply(socket: &Path, users: &BTreeSet<u32>) -> io::Result<()> {
    // Linux UAPI linux/posix_acl_xattr.h. Named users must be ordered by UID.
    let mut acl = 2_u32.to_le_bytes().to_vec();
    let mut add = |tag: u16, permissions: u16, uid: u32| {
        acl.extend(tag.to_le_bytes());
        acl.extend(permissions.to_le_bytes());
        acl.extend(uid.to_le_bytes());
    };
    add(0x01, 6, u32::MAX); // owner
    for uid in users {
        add(0x02, 2, *uid);
    } // connect requires write
    add(0x04, 0, u32::MAX); // owning group
    add(0x10, 2, u32::MAX); // named user mask
    add(0x20, 0, u32::MAX); // others
    setxattr(socket, "system.posix_acl_access", &acl, XattrFlags::empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn socket_has_no_public_access_and_revokes_old_grants() {
        let path = std::env::temp_dir().join(format!("lensguard-acl-{}.sock", std::process::id()));
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let uid = 12345_u32;
        apply(&path, &BTreeSet::from([uid])).unwrap();
        let read = || {
            rustix::fs::getxattr(
                &path,
                "system.posix_acl_access",
                vec![0u8; 128].as_mut_slice(),
            )
        };
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o007, 0);
        assert_eq!(read().unwrap(), 44);
        apply(&path, &BTreeSet::new()).unwrap();
        assert_eq!(read().unwrap(), 36);
        fs::remove_file(path).unwrap();
    }
}
