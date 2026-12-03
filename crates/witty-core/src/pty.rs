//! PTY spawning, reading and writing.

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use thiserror::Error;

#[derive(Debug)]
pub enum PtyEvent {
    Data(Vec<u8>),
    Exit,
    Error(String),
}

#[derive(Debug, Error)]
pub enum PtyError {
    #[error("pty io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("pty error: {0}")]
    Other(String),
}

/// Terminal identity variables that must not reach a child of witty.
///
/// Programs such as yazi and neovim choose an image protocol and passthrough
/// behaviour from these markers. An inherited `KONSOLE_VERSION` makes yazi use
/// Konsole's kitty graphics variant against a terminal that does not speak it.
/// Rebuilding the environment from a whitelist instead would break tools that
/// read unrelated variables.
const FOREIGN_TERMINAL_MARKERS: &[&str] = &[
    "ALACRITTY_LOG",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "GNOME_TERMINAL_SCREEN",
    "GNOME_TERMINAL_SERVICE",
    "ITERM_SESSION_ID",
    "KITTY_INSTALLATION_DIR",
    "KITTY_LISTEN_ON",
    "KITTY_PID",
    "KITTY_WINDOW_ID",
    "KONSOLE_DBUS_ACTIVATION_COOKIE",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "KONSOLE_PROFILE_NAME",
    "KONSOLE_VERSION",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "REX_BIN_DIR",
    // A child is not inside tmux or screen, so it must not wrap graphics in
    // their passthrough sequences.
    "STY",
    "TABBY_CONFIG_DIRECTORY",
    "TERMINAL_EMULATOR",
    "TERMINOLOGY",
    "TERM_SESSION_ID",
    "TILIX_ID",
    "TMUX",
    "TMUX_PANE",
    "VSCODE_INJECTION",
    "VTE_VERSION",
    "WARP_HONOR_PS1",
    "WEZTERM_CONFIG_DIR",
    "WEZTERM_CONFIG_FILE",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WT_PROFILE_ID",
    "WT_SESSION",
    "WT_Session",
];

fn scrub_foreign_terminal_env(command: &mut CommandBuilder) {
    for marker in FOREIGN_TERMINAL_MARKERS {
        command.env_remove(marker);
    }
}

pub struct PtySession {
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
    rx: Option<Receiver<PtyEvent>>,
    /// Buffers handed back to the reader thread after parsing, so a flood
    /// does not allocate a fresh `Vec` for every read.
    recycle: mpsc::SyncSender<Vec<u8>>,
    wake_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PtySession {
    pub fn spawn(
        program: &str,
        args: &[String],
        cols: u16,
        rows: u16,
        pixel_width: u16,
        pixel_height: u16,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, PtyError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(|e| PtyError::Other(e.to_string()))?;

        let mut command = CommandBuilder::new(program);
        scrub_foreign_terminal_env(&mut command);
        for arg in args {
            command.arg(arg);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("WITTY", "1");
        command.env("TERM_PROGRAM", "witty");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        if let Ok(cwd) = std::env::current_dir() {
            command.cwd(cwd);
        }

        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| PtyError::Other(e.to_string()))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| PtyError::Other(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| PtyError::Other(e.to_string()))?;

        // Bound the queue so a fast producer (for example `yes`) cannot grow
        // memory without limit; the reader blocks and the PTY applies
        // backpressure to the child.
        let (tx, rx) = mpsc::sync_channel(128);
        let (recycle, spare) = mpsc::sync_channel::<Vec<u8>>(32);
        let wake_pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_wake = wake_pending.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(PtyEvent::Exit);
                        wake();
                        break;
                    }
                    Ok(n) => {
                        let mut chunk = spare.try_recv().unwrap_or_default();
                        chunk.clear();
                        chunk.extend_from_slice(&buf[..n]);
                        let _ = tx.send(PtyEvent::Data(chunk));
                        if !reader_wake.swap(true, std::sync::atomic::Ordering::AcqRel) {
                            wake();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send(PtyEvent::Error(e.to_string()));
                        wake();
                        break;
                    }
                }
            }
        });

        Ok(Self {
            master: Some(pair.master),
            writer: Some(writer),
            child,
            rx: Some(rx),
            recycle,
            wake_pending,
            thread: Some(thread),
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), PtyError> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| PtyError::Other("pty is closed".into()))?;
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    /// Process group currently allowed to read from and write to the terminal.
    ///
    /// An interactive shell hands the foreground to each job and takes it
    /// back when that job exits, so a change back to [`Self::shell_pgrp`]
    /// means the foreground program is gone.
    #[cfg(unix)]
    pub fn foreground_pgrp(&self) -> Option<u32> {
        let raw = self.master.as_ref()?.as_raw_fd()?;
        // SAFETY: the master keeps this descriptor open for as long as
        // `self` exists, and the borrow does not outlive the call.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw) };
        rustix::termios::tcgetpgrp(fd)
            .ok()
            .map(|pid| pid.as_raw_nonzero().get() as u32)
    }

    /// Process group of the shell running on the slave side.
    #[cfg(unix)]
    pub fn shell_pgrp(&self) -> Option<u32> {
        self.master
            .as_ref()?
            .process_group_leader()
            .and_then(|pid| u32::try_from(pid).ok())
    }

    /// Resize the terminal. The pixel size is what programs use to keep
    /// images at the right aspect ratio, so it has to be exact.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> Result<(), PtyError> {
        let master = self
            .master
            .as_ref()
            .ok_or_else(|| PtyError::Other("pty is closed".into()))?;
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(|e| PtyError::Other(e.to_string()))
    }

    /// Return a parsed data buffer to the reader for reuse. Dropped when the
    /// pool is full or the reader is gone.
    pub fn recycle(&self, buffer: Vec<u8>) {
        let _ = self.recycle.try_send(buffer);
    }

    pub fn try_recv(&self) -> Option<PtyEvent> {
        self.wake_pending
            .store(false, std::sync::atomic::Ordering::Release);
        self.rx.as_ref()?.try_recv().ok()
    }

    pub fn try_wait(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.exit_code() as i32)
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.writer.take();
        self.master.take();
        // Disconnect the bounded channel first: the reader may be blocked in
        // `send` when the window is closed during a flood of output.
        self.rx.take();
        // Do not join the reader. A grandchild that inherited the slave side
        // can keep `read` blocked forever, and closing the master here does
        // not close the reader's cloned descriptor. Detaching is safe: the
        // thread exits when the descriptor is closed or the process exits.
        self.thread.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubbing_removes_inherited_and_explicit_markers() {
        let mut command = CommandBuilder::new("sh");
        // The base environment may not contain any of these markers, so set
        // one explicitly to keep the assertion meaningful.
        command.env("KITTY_WINDOW_ID", "1");

        scrub_foreign_terminal_env(&mut command);

        let full: Vec<(&str, &str)> = command.iter_full_env_as_str().collect();
        for marker in FOREIGN_TERMINAL_MARKERS {
            assert!(
                !full.iter().any(|&(key, _)| key == *marker),
                "{marker} survived the scrub"
            );
        }
    }
}
