//! Keep the root-owned socket writable only by users registered with logind.
// Write the access ACL as a Linux extended attribute.
use rustix::fs::{XattrFlags, setxattr};
// Keep distinct keys in sorted order.
use std::collections::BTreeSet;
// Read filesystem metadata and text records.
use std::fs;
// Report failures through the standard I/O error type.
use std::io;
// Inspect numeric ownership and permission bits.
use std::os::unix::fs::MetadataExt;
// Borrow paths without allocating another string.
use std::path::Path;

/// Collect the UIDs with trustworthy logind records. A missing directory grants no additional
/// access, while other scan failures reach the server.
///
/// Call at startup and after a logind change. It takes no arguments and reads the system user
/// directory.
///
/// Returns sorted UIDs, an empty set for an absent directory or an I/O error for a failed scan.
pub fn users() -> io::Result<BTreeSet<u32>> {
    // Read the system records maintained by logind.
    let dir = Path::new("/run/systemd/users");
    // Separate missing records from errors that prevent a reliable scan.
    let entries = match fs::read_dir(dir) {
        // Keep the directory iterator for validation.
        Ok(entries) => entries,
        // Start with no named grants when logind has no records.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        // Pass other filesystem failures to the caller.
        Err(error) => return Err(error),
    };
    // Sort UIDs in the order Linux expects for ACL entries.
    let mut users = BTreeSet::new();
    // Check each record independently.
    for entry in entries {
        // Propagate errors encountered during directory traversal.
        let entry = entry?;
        // Look for a numeric UID in the record name.
        let Some(uid) = entry
            // Ignore the directory prefix.
            .file_name()
            // Skip names that cannot represent text.
            .to_str()
            // Reject anything outside the unsigned UID range.
            .and_then(|s| s.parse::<u32>().ok())
        // An unrelated file grants no access.
        else {
            // Skip the rest of this iteration.
            continue;
        };
        // Root already owns the socket.
        if uid != 0
            // Exclude directories and symbolic links.
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            // Check the record itself before granting access.
            && entry
                // Read ownership and mode from the same metadata snapshot.
                .metadata()
                // Require root ownership and deny group or public writes.
                .is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
        {
            // Grant each eligible UID a single entry.
            users.insert(uid);
        }
    }
    // Return the complete set for ACL replacement.
    Ok(users)
}

/// Replace the socket ACL in one filesystem operation. Rebuilding the list removes stale grants
/// when logind drops a user record.
///
/// Pass the bound socket path as socket and the complete current set of eligible UIDs as users. A
/// partial set would revoke omitted users.
///
/// Returns success after the kernel accepts the ACL or the extended-attribute error.
pub fn apply(socket: &Path, users: &BTreeSet<u32>) -> io::Result<()> {
    // Linux UAPI linux/posix_acl_xattr.h. Named users must be ordered by UID.
    // Start with the little-endian Linux ACL format version.
    let mut acl = 2_u32.to_le_bytes().to_vec();
    // Encode an eight-byte access entry.
    let mut add = |tag: u16, permissions: u16, uid: u32| {
        // Identify the owner, named user, group, mask or other class.
        acl.extend(tag.to_le_bytes());
        // Write its permission bits.
        acl.extend(permissions.to_le_bytes());
        // Use the user ID for named entries and all ones otherwise.
        acl.extend(uid.to_le_bytes());
    };
    // Allow the owner to read and write.
    add(0x01, 6, u32::MAX); // owner
    // Emit named users in increasing order.
    for uid in users {
        // Allow this UID to connect.
        add(0x02, 2, *uid);
    } // connect requires write
    // Give the owning group no permissions.
    add(0x04, 0, u32::MAX); // owning group
    // Limit the effective named grants to write access.
    add(0x10, 2, u32::MAX); // named user mask
    // Deny everyone else.
    add(0x20, 0, u32::MAX); // others
    // Create or replace the access attribute and propagate failures.
    setxattr(socket, "system.posix_acl_access", &acl, XattrFlags::empty())?;
    // Report successful completion.
    Ok(())
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Use the same private helpers as the production path.
    use super::*;
    // Run this check in the Rust test harness.
    #[test]
    /// Check the socket mode and ACL size across a grant and revocation. Removing one named user
    /// should shrink the attribute by exactly eight bytes.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer socket_has_no_public_access_and_revokes_old_grants`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    fn socket_has_no_public_access_and_revokes_old_grants() {
        // Keep this process’s fixture separate from other test runs.
        let path = std::env::temp_dir().join(format!("lensguard-acl-{}.sock", std::process::id()));
        // Hold the socket open while inspecting its permissions.
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // Use a synthetic UID that needs no local account.
        let uid = 12345_u32;
        // Install exactly one named entry.
        apply(&path, &BTreeSet::from([uid])).unwrap();
        // Read the current attribute after each update.
        let read = || {
            // Ask the filesystem for the actual ACL bytes.
            rustix::fs::getxattr(
                // Inspect the temporary socket.
                &path,
                // Select its access ACL.
                "system.posix_acl_access",
                // Provide enough space for both versions.
                vec![0u8; 128].as_mut_slice(),
            )
        };
        // Verify that other users have no mode bits.
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o007, 0);
        // Expect a four-byte header and five entries.
        assert_eq!(read().unwrap(), 44);
        // Simulate removal of the last user record.
        apply(&path, &BTreeSet::new()).unwrap();
        // Only the four base entries remain.
        assert_eq!(read().unwrap(), 36);
        // Remove the temporary socket path.
        fs::remove_file(path).unwrap();
    }
}
