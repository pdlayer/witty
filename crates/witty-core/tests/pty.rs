//! PTY wiring tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use witty_core::pty::{PtyEvent, PtySession};

#[test]
fn reads_output_and_exit() {
    let woken = Arc::new(AtomicBool::new(false));
    let flag = woken.clone();
    let pty = PtySession::spawn(
        "sh",
        &["-c".into(), "printf hello".into()],
        80,
        24,
        0,
        0,
        move || flag.store(true, Ordering::Release),
    )
    .expect("spawn a pty");

    let mut output = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match pty.try_recv() {
            Some(PtyEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(PtyEvent::Exit) => break,
            Some(PtyEvent::Error(error)) => panic!("pty error: {error}"),
            None => {
                assert!(Instant::now() < deadline, "timed out waiting for the pty");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    assert_eq!(output, b"hello");
    assert!(
        woken.load(Ordering::Acquire),
        "the wake callback was not called"
    );
}

#[test]
fn the_child_sees_witty_not_the_terminal_witty_runs_in() {
    let pty = PtySession::spawn("sh", &["-c".into(), "env".into()], 80, 24, 0, 0, || {})
        .expect("spawn a pty");

    let mut output = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match pty.try_recv() {
            Some(PtyEvent::Data(bytes)) => output.extend_from_slice(&bytes),
            Some(PtyEvent::Exit) => break,
            Some(PtyEvent::Error(error)) => panic!("pty error: {error}"),
            None => {
                assert!(Instant::now() < deadline, "timed out waiting for the pty");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    let env = String::from_utf8(output).expect("env output is utf-8");
    let has = |key: &str| env.lines().any(|line| line.starts_with(&format!("{key}=")));
    assert!(has("WITTY"), "WITTY is missing:\n{env}");
    assert!(has("TERM_PROGRAM"), "TERM_PROGRAM is missing:\n{env}");
    for marker in [
        "KONSOLE_VERSION",
        "KONSOLE_DBUS_SERVICE",
        "KITTY_WINDOW_ID",
        "VTE_VERSION",
        "WEZTERM_EXECUTABLE",
        "TMUX",
        "WT_SESSION",
    ] {
        assert!(!has(marker), "{marker} leaked into the child:\n{env}");
    }
}

#[test]
fn dropping_a_flooded_session_does_not_deadlock() {
    let pty = PtySession::spawn(
        "sh",
        &["-c".into(), "yes flood".into()],
        80,
        24,
        0,
        0,
        || {},
    )
    .expect("spawn a pty");
    // Give the reader time to fill the bounded channel and block in `send`.
    std::thread::sleep(Duration::from_millis(300));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(pty);
        let _ = done_tx.send(());
    });

    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "dropping the pty deadlocked"
    );
}

#[test]
fn dropping_a_session_with_a_grandchild_does_not_deadlock() {
    // `cat` inherits the slave and keeps it open after `sh` exits, so the
    // reader thread stays blocked in `read`; Drop must not join it.
    let pty = PtySession::spawn(
        "sh",
        &["-c".into(), "cat & echo hi".into()],
        80,
        24,
        0,
        0,
        || {},
    )
    .expect("spawn a pty");
    std::thread::sleep(Duration::from_millis(300));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(pty);
        let _ = done_tx.send(());
    });

    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "dropping the pty deadlocked on a grandchild"
    );
}
