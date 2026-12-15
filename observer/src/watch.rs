//! Directory events are hints. Recheck authoritative state after overflow or watch loss.
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use std::io;
use std::os::fd::OwnedFd;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::time::Instant;

pub struct Directory<'a> {
    path: &'a str,
    fd: Option<AsyncFd<OwnedFd>>,
    deadline: Instant,
    fallback: Duration,
}

fn subscribe(path: &str) -> io::Result<AsyncFd<OwnedFd>> {
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(
        &fd,
        path,
        WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVE
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF,
    )?;
    AsyncFd::new(fd)
}

impl<'a> Directory<'a> {
    pub fn new(path: &'a str, fallback: Duration) -> Self {
        let fd = subscribe(path).ok();
        let period = if fd.is_some() {
            Duration::from_secs(30)
        } else {
            fallback
        };
        Self {
            path,
            fd,
            deadline: Instant::now() + period,
            fallback,
        }
    }

    pub async fn changed(&mut self) {
        let event = async {
            let Some(fd) = &self.fd else {
                return std::future::pending().await;
            };
            fd.async_io(tokio::io::Interest::READABLE, |fd| {
                rustix::io::read(fd, &mut [0u8; 4096][..]).map_err(io::Error::from)
            })
            .await
        };
        tokio::select! {
            result = event => if result.is_ok() {return},
            () = tokio::time::sleep_until(self.deadline) => {}
        }
        // Re-arm in case the watched directory itself was replaced.
        *self = Self::new(self.path, self.fallback);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn directory_change_wakes_before_reconciliation() {
        let dir = std::env::temp_dir().join(format!("lensguard-watch-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut watch = Directory::new(dir.to_str().unwrap(), Duration::from_secs(30));
        let file = dir.join("record");
        std::fs::write(&file, b"").unwrap();
        let created = tokio::time::timeout(Duration::from_secs(1), watch.changed()).await;
        std::fs::remove_file(file).unwrap();
        let removed = tokio::time::timeout(Duration::from_secs(1), watch.changed()).await;
        std::fs::remove_dir(dir).unwrap();
        created.unwrap();
        removed.unwrap();
    }

    #[tokio::test]
    async fn missing_directory_uses_timer() {
        let mut watch = Directory::new("/proc/self/missing-lensguard", Duration::from_millis(5));
        assert!(watch.fd.is_none());
        tokio::time::timeout(Duration::from_secs(1), watch.changed())
            .await
            .unwrap();
    }
}
