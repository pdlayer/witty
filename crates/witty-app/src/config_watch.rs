//! Watches `config.jsonc` for changes and notifies the event loop.
//!
//! Uses Linux `inotify` on the config's parent directory rather than the file's
//! inode directly, so atomic saves (`write` to temp file + `rename`) keep
//! firing after the first edit.

use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};
use rustix::io::{Errno, write};
use rustix::pipe::{PipeFlags, pipe_with};
use tracing::{debug, warn};

/// Coalesce bursts of filesystem events (e.g. truncate + write + close) into a
/// single reload.
const DEBOUNCE: Duration = Duration::from_millis(60);
/// How often to check whether a missing config directory has been created.
const DIR_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Background watcher for the configuration file.
pub struct ConfigWatcher {
    shutdown: Arc<AtomicBool>,
    wake_write: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl ConfigWatcher {
    /// Start watching `path` and invoke `on_change` (debounced) whenever the
    /// file is created, modified, replaced or removed.
    pub fn start<F>(path: PathBuf, on_change: F) -> Option<Self>
    where
        F: Fn() + Send + 'static,
    {
        let (wake_read, wake_write) = match pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK) {
            Ok(pair) => pair,
            Err(error) => {
                warn!(%error, "failed to create wake pipe for config watcher");
                return None;
            }
        };

        let inotify_fd = match inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC) {
            Ok(fd) => fd,
            Err(error) => {
                warn!(%error, "failed to initialize inotify for config watcher");
                return None;
            }
        };

        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);

        let thread = match std::thread::Builder::new()
            .name("witty-config-watch".into())
            .spawn(move || {
                watch_loop(inotify_fd, wake_read, path, thread_shutdown, on_change);
            }) {
            Ok(handle) => handle,
            Err(error) => {
                warn!(%error, "failed to spawn config watcher thread");
                return None;
            }
        };

        Some(Self {
            shutdown,
            wake_write,
            thread: Some(thread),
        })
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = write(&self.wake_write, &[1u8]);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn watch_loop<F>(
    inotify_fd: OwnedFd,
    wake_read: OwnedFd,
    path: PathBuf,
    shutdown: Arc<AtomicBool>,
    on_change: F,
) where
    F: Fn(),
{
    let Some(file_name) = path.file_name().map(OsStr::to_os_string) else {
        warn!(path = %path.display(), "config path has no file name; hot-reload disabled");
        return;
    };
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let target_bytes = file_name.as_bytes();

    let mut watch_id: Option<i32> = try_add_watch(&inotify_fd, &parent);
    let mut pending_since: Option<Instant> = None;
    let mut buf = [MaybeUninit::<u8>::uninit(); 4096];

    while !shutdown.load(Ordering::Relaxed) {
        // If the parent directory did not exist yet, try attaching now.
        if watch_id.is_none() && parent.is_dir() {
            watch_id = try_add_watch(&inotify_fd, &parent);
            if watch_id.is_some() && path.exists() {
                pending_since = Some(Instant::now());
            }
        }

        let timeout = if let Some(since) = pending_since {
            let remaining = DEBOUNCE.saturating_sub(since.elapsed());
            Some(duration_to_timespec(remaining))
        } else if watch_id.is_none() {
            Some(duration_to_timespec(DIR_POLL_INTERVAL))
        } else {
            None
        };

        let mut poll_fds = [
            PollFd::new(&inotify_fd, PollFlags::IN),
            PollFd::new(&wake_read, PollFlags::IN),
        ];

        match poll(&mut poll_fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(error) => {
                warn!(%error, "config watcher poll failed");
                break;
            }
        }

        if shutdown.load(Ordering::Relaxed) || poll_fds[1].revents().contains(PollFlags::IN) {
            break;
        }

        if poll_fds[0].revents().contains(PollFlags::IN) {
            let mut reader = Reader::new(&inotify_fd, &mut buf);
            loop {
                match reader.next() {
                    Ok(event) => {
                        let events = event.events();
                        if events.intersects(
                            inotify::ReadFlags::DELETE_SELF
                                | inotify::ReadFlags::MOVE_SELF
                                | inotify::ReadFlags::IGNORED,
                        ) {
                            watch_id = None;
                            continue;
                        }
                        if events.contains(inotify::ReadFlags::QUEUE_OVERFLOW) {
                            pending_since = Some(Instant::now());
                            continue;
                        }
                        let matches_target = event
                            .file_name()
                            .is_some_and(|name| name.to_bytes() == target_bytes);
                        if matches_target {
                            debug!(?events, path = %path.display(), "config file event");
                            pending_since = Some(Instant::now());
                        }
                    }
                    Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Err(error) => {
                        warn!(%error, "failed reading inotify events");
                        return;
                    }
                }
            }
        }

        if let Some(since) = pending_since
            && since.elapsed() >= DEBOUNCE
        {
            pending_since = None;
            on_change();
        }
    }
}

fn try_add_watch(inotify_fd: &OwnedFd, dir: &Path) -> Option<i32> {
    let flags = WatchFlags::CLOSE_WRITE
        | WatchFlags::MOVED_TO
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF;
    match inotify::add_watch(inotify_fd, dir, flags) {
        Ok(wd) => {
            debug!(dir = %dir.display(), "watching config directory");
            Some(wd)
        }
        Err(Errno::NOENT) => None,
        Err(error) => {
            warn!(%error, dir = %dir.display(), "failed to watch config directory");
            None
        }
    }
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs() as _,
        tv_nsec: duration.subsec_nanos() as _,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "witty-config-watch-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn notifies_on_atomic_replace_and_ignores_other_files() {
        let dir = temp_dir("atomic");
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.jsonc");
        std::fs::write(&config_path, "{}\n").unwrap();

        let (tx, rx) = mpsc::channel();
        let _watcher = ConfigWatcher::start(config_path.clone(), move || {
            let _ = tx.send(());
        })
        .expect("watcher should start");

        // Writing an unrelated file must not trigger a reload.
        std::fs::write(dir.join("other.txt"), "hello").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(180)).is_err());

        // Atomic replace (write temp + rename) must trigger a reload.
        let tmp = dir.join(".config.jsonc.tmp");
        std::fs::write(&tmp, "{ font: { size: 16 } }\n").unwrap();
        std::fs::rename(&tmp, &config_path).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notifies_when_parent_directory_is_created_later() {
        let dir = temp_dir("late-dir");
        let config_path = dir.join("config.jsonc");

        let (tx, rx) = mpsc::channel();
        let _watcher = ConfigWatcher::start(config_path.clone(), move || {
            let _ = tx.send(());
        })
        .expect("watcher should start");

        std::thread::sleep(Duration::from_millis(80));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&config_path, "{ font: { size: 15 } }\n").unwrap();

        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
