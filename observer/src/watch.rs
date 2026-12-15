//! Directory events are hints. Recheck authoritative state after overflow or watch loss.
// Use Linux directory notifications with explicit event masks.
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
// Report failures through the standard I/O error type.
use std::io;
// Close the watch automatically when its owner drops it.
use std::os::fd::OwnedFd;
// Express timeout intervals with explicit units.
use std::time::Duration;
// Let Tokio wait for a readable notification descriptor.
use tokio::io::unix::AsyncFd;
// Measure reconciliation deadlines on a monotonic clock.
use tokio::time::Instant;

// Keep enough state to recover from a missing or replaced directory.
pub struct Directory<'a> {
    // Remember the original path for each subscription attempt.
    path: &'a str,
    // Leave this empty when inotify is unavailable.
    fd: Option<AsyncFd<OwnedFd>>,
    // Keep the next reconciliation time across cancelled waits.
    deadline: Instant,
    // Use the caller’s shorter interval when polling is necessary.
    fallback: Duration,
}

/// Register a nonblocking watch for directory membership and metadata changes. A failure lets the
/// caller choose timed checks without losing the underlying service.
///
/// Pass the directory path to watch as path. Register from the runtime that will wait on this
/// descriptor.
///
/// Returns an owned asynchronous inotify descriptor or an I/O error if registration fails.
fn subscribe(path: &str) -> io::Result<AsyncFd<OwnedFd>> {
    // Keep reads nonblocking and close the descriptor on exec.
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    // Subscribe to the events that may change the authoritative state.
    inotify::add_watch(
        // Use this notification queue.
        &fd,
        // Watch the supplied directory.
        path,
        // Detect new records.
        WatchFlags::CREATE
            // Detect removed records.
            | WatchFlags::DELETE
            // Include atomic replacements and renames.
            | WatchFlags::MOVE
            // Notice ownership and permission changes.
            | WatchFlags::ATTRIB
            // Recheck when the directory disappears.
            | WatchFlags::DELETE_SELF
            // Also detect a rename of the directory itself.
            | WatchFlags::MOVE_SELF,
        // Propagate watch registration errors.
    )?;
    // Transfer ownership to the runtime.
    AsyncFd::new(fd)
}

// Borrow the directory name for the lifetime of the watcher.
impl<'a> Directory<'a> {
    /// Attempt an immediate subscription and schedule a safety check. A successful watch permits a
    /// longer interval between scans.
    ///
    /// Supply the directory path and the fallback interval to use when registration fails. Keep the
    /// returned watcher across waits.
    ///
    /// Returns a watcher immediately, including when only timed reconciliation is available.
    pub fn new(path: &'a str, fallback: Duration) -> Self {
        // Treat an unavailable watch as a reason to poll.
        let fd = subscribe(path).ok();
        // Select the interval based on actual registration success.
        let period = if fd.is_some() {
            // Check periodically even if no notification arrives.
            Duration::from_secs(30)
        // Handle the alternative case.
        } else {
            // Retry sooner while the watch is unavailable.
            fallback
        };
        // Keep the subscription and its schedule together.
        Self {
            // Remember what to open again.
            path,
            // Hold the active descriptor if one exists.
            fd,
            // Anchor the timer now so other events cannot postpone it.
            deadline: Instant::now() + period,
            // Retain the retry interval for future failures.
            fallback,
        }
    }

    /// Wait for a change or for the next reconciliation deadline. The caller rereads current state,
    /// so individual filenames and event ordering are unnecessary.
    ///
    /// Await on the existing mutable watcher alongside other events. Rescan the directory on each
    /// wakeup, including timer wakeups.
    ///
    /// Returns unit after a change, read failure or deadline. It does not identify a particular
    /// file.
    pub async fn changed(&mut self) {
        // Prepare a cancellable read alongside the timer.
        let event = async {
            // Check that a descriptor was installed.
            let Some(fd) = &self.fd else {
                // Leave only the timer active if registration failed.
                return std::future::pending().await;
            };
            // Retry on readiness until a nonblocking read completes.
            fd.async_io(tokio::io::Interest::READABLE, |fd| {
                // Drain a batch of hints without retaining filenames.
                rustix::io::read(fd, &mut [0u8; 4096][..]).map_err(io::Error::from)
            })
            // Pass the asynchronous result back to the caller.
            .await
        };
        // Handle whichever asynchronous operation finishes first.
        tokio::select! {
            // Let the caller rescan immediately after receiving a batch.
            result = event => if result.is_ok() {return},
            // Retry registration when the deadline arrives.
            () = tokio::time::sleep_until(self.deadline) => {}
        }
        // Re-arm in case the watched directory itself was replaced.
        // Replace the old descriptor and advance the deadline.
        *self = Self::new(self.path, self.fallback);
    }
}

// Keep these fixtures out of the installed binary.
#[cfg(test)]
// Exercise this module in isolation.
mod tests {
    // Use the same private helpers as the production path.
    use super::*;
    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Check that changes wake the caller before the long safety timer fires. Exercise creation and
    /// removal on the same watch.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer directory_change_wakes_before_reconciliation`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn directory_change_wakes_before_reconciliation() {
        // Use a private test directory name.
        let dir = std::env::temp_dir().join(format!("lensguard-watch-{}", std::process::id()));
        // Create the directory before registering.
        std::fs::create_dir(&dir).unwrap();
        // Keep both fallback periods longer than the test timeout.
        let mut watch = Directory::new(dir.to_str().unwrap(), Duration::from_secs(30));
        // Select a synthetic user or device record.
        let file = dir.join("record");
        // Trigger a creation event.
        std::fs::write(&file, b"").unwrap();
        // Require notification within one second.
        let created = tokio::time::timeout(Duration::from_secs(1), watch.changed()).await;
        // Trigger a removal event.
        std::fs::remove_file(file).unwrap();
        // Verify that the descriptor can wake again.
        let removed = tokio::time::timeout(Duration::from_secs(1), watch.changed()).await;
        // Clean up before checking the captured results.
        std::fs::remove_dir(dir).unwrap();
        // Fail on a missed creation.
        created.unwrap();
        // Fail on a missed removal.
        removed.unwrap();
    }

    // Give this test a Tokio runtime for asynchronous I/O.
    #[tokio::test]
    /// Check the polling path when an inotify watch cannot be installed. The short deadline must
    /// still wake the caller without any filesystem events.
    ///
    /// The Rust test harness supplies no arguments. Run this case alone with `cargo test -p
    /// lensguard-v4l2-observer missing_directory_uses_timer`.
    ///
    /// Returns unit when the assertions pass. A failed assertion fails this test.
    async fn missing_directory_uses_timer() {
        // Use a nonexistent procfs directory and a brief retry period.
        let mut watch = Directory::new("/proc/self/missing-lensguard", Duration::from_millis(5));
        // Verify that registration failed as intended.
        assert!(watch.fd.is_none());
        // Bound the wait so a stalled timer fails the test.
        tokio::time::timeout(Duration::from_secs(1), watch.changed())
            // Pass the asynchronous result back to the caller.
            .await
            // Fail the test if this operation did not succeed.
            .unwrap();
    }
}
