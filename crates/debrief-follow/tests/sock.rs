//! The socket round trip: listen, send_all, scope, stale sockets and the
//! directory checks. Socket waits are bounded; negative checks wait
//! 300 ms, far longer than a local socket write.
#![cfg(unix)]

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use debrief_follow as f;
use tempfile::TempDir;

/// A pid that has already exited and been reaped.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let _ = child.wait();
    pid
}

/// A short socket dir: Unix socket paths are capped near 104 bytes.
fn sock_dir() -> (TempDir, PathBuf) {
    let base = tempfile::Builder::new()
        .prefix("f")
        .tempdir_in("/tmp")
        .unwrap();
    let dir = base.path().join("follow-test");
    (base, dir)
}

#[test]
fn a_sent_line_reaches_the_listener_in_scope_only() {
    let (_base, dir) = sock_dir();
    let (tx, rx) = mpsc::channel();
    let listener = f::listen(&dir, "t1w2", "debrief", move |p, l| {
        let _ = tx.send((p, l));
    })
    .unwrap();
    assert!(listener.path().exists());

    // Another window's sender doesn't reach it (negative window: 300 ms
    // is far longer than a local socket write).
    f::send_all(&dir, "t1w3", 7, Path::new("/n/a.md"));
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

    f::send_all(&dir, "t1w2", 7, Path::new("/n/a b.md"));
    let got = rx.recv_timeout(Duration::from_secs(2)).expect("delivered");
    assert_eq!(got, (PathBuf::from("/n/a b.md"), 7));

    let sock = listener.path().to_path_buf();
    drop(listener);
    assert!(!sock.exists(), "dropping the listener removes the socket");
}

#[test]
fn a_dead_socket_is_removed_by_the_next_sender() {
    let (_base, dir) = sock_dir();
    f::ensure_dir(&dir).unwrap();
    let stale = dir.join(f::socket_name("any", "ramble", dead_pid()));
    // Bind and drop: the file stays, nothing listens.
    drop(UnixListener::bind(&stale).unwrap());
    assert!(stale.exists());
    f::send_all(&dir, "any", 1, Path::new("/x.md"));
    assert!(!stale.exists());
}

#[test]
fn a_socket_dir_others_can_open_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let (_base, dir) = sock_dir();
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = f::listen(&dir, "any", "debrief", |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("other users"), "{err}");
}

#[test]
fn a_client_holding_its_connection_open_does_not_stall_others() {
    use std::io::Write;
    let (_base, dir) = sock_dir();
    let (tx, rx) = mpsc::channel();
    let listener = f::listen(&dir, "any", "debrief", move |p, l| {
        let _ = tx.send((p, l));
    })
    .unwrap();
    // Keeps writing well inside the per-read timeout, never closes.
    let sock = listener.path().to_path_buf();
    let hog = std::thread::spawn(move || {
        let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        for _ in 0..40 {
            if s.write_all(b"1 /hog.md\n").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    std::thread::sleep(Duration::from_millis(50));
    f::send_all(&dir, "any", 7, Path::new("/n/a.md"));
    // The hog gets at most its own deadline (500 ms); the sender must be
    // served well before the hog's 4 s of writes end.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = None;
    while let Ok(m) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if m.0 == Path::new("/n/a.md") {
            got = Some(m);
            break;
        }
    }
    assert_eq!(got, Some((PathBuf::from("/n/a.md"), 7)));
    hog.join().unwrap();
}

#[test]
fn healthy_client_delivers_quickly_behind_silent_and_trickling_clients() {
    let (_base, dir) = sock_dir();
    let (tx, rx) = mpsc::channel();
    let listener = f::listen(&dir, "any", "debrief", move |p, l| {
        let _ = tx.send((p, l));
    })
    .unwrap();
    let sock = listener.path().to_path_buf();

    // Hold 10 silent clients and 2 trickling clients open concurrently.
    let silent: Vec<_> = (0..10)
        .map(|_| UnixStream::connect(&sock).unwrap())
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let tricklers: Vec<_> = (0..2)
        .map(|_| {
            let sock = sock.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut s = UnixStream::connect(&sock).unwrap();
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) || s.write_all(b"x").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        })
        .collect();

    // Let the listener accept the slow clients first.
    std::thread::sleep(Duration::from_millis(30));

    let t0 = Instant::now();
    f::send_all(&dir, "any", 42, Path::new("/n/healthy.md"));
    let got = rx
        .recv_timeout(Duration::from_millis(500))
        .expect("healthy client delivered");
    let elapsed = t0.elapsed();
    assert_eq!(got, (PathBuf::from("/n/healthy.md"), 42));
    assert!(
        elapsed < Duration::from_millis(50),
        "healthy client took {elapsed:?} behind silent/trickling clients"
    );

    stop.store(true, Ordering::Relaxed);
    drop(silent);
    for t in tricklers {
        t.join().unwrap();
    }
}

#[test]
fn a_trickling_client_times_out_within_deadline() {
    let (_base, dir) = sock_dir();
    let (tx, rx) = mpsc::channel();
    let listener = f::listen(&dir, "any", "debrief", move |p, l| {
        let _ = tx.send((p, l));
    })
    .unwrap();
    let sock = listener.path().to_path_buf();

    let stream = UnixStream::connect(&sock).unwrap();
    let mut reader = stream.try_clone().unwrap();
    let mut writer = stream;
    let t0 = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let trickler = std::thread::spawn(move || {
        // 1 byte every 200 ms, never sending '\n': would hang indefinitely
        // if the deadline were only checked between lines.
        for _ in 0..20 {
            if stop_w.load(Ordering::Relaxed) || writer.write_all(b"x").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    // Server closes the connection once its ~500 ms total deadline expires,
    // which surfaces here as EOF (Ok(0)).
    reader
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut byte = [0u8; 1];
    let n = reader.read(&mut byte).expect("EOF from server timeout");
    let elapsed = t0.elapsed();
    assert_eq!(n, 0, "expected server to close the trickling connection");
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed <= Duration::from_millis(900),
        "trickling client timed out in {elapsed:?}, expected ~500 ms"
    );
    assert!(
        rx.try_recv().is_err(),
        "incomplete trickled line must not be emitted"
    );

    stop.store(true, Ordering::Relaxed);
    trickler.join().unwrap();
}

#[test]
fn econnrefused_keeps_live_pid_socket_and_removes_dead_pid_socket() {
    let (_base, dir) = sock_dir();
    f::ensure_dir(&dir).unwrap();

    // A socket whose encoded PID is our own live process: simulates a live
    // listener returning ECONNREFUSED (e.g. macOS listen backlog full).
    let live = dir.join(f::socket_name("any", "debrief", std::process::id()));
    drop(UnixListener::bind(&live).unwrap());

    // A stale socket whose encoded PID is dead, plus one with an unparseable PID.
    let dead = dir.join(f::socket_name("any", "ramble", dead_pid()));
    drop(UnixListener::bind(&dead).unwrap());
    let malformed = dir.join("any.ramble.notapid.sock");
    drop(UnixListener::bind(&malformed).unwrap());

    assert_eq!(
        UnixStream::connect(&live).unwrap_err().kind(),
        ErrorKind::ConnectionRefused
    );

    f::send_all(&dir, "any", 1, Path::new("/x.md"));

    assert!(
        live.exists(),
        "live PID's socket must not be deleted on ECONNREFUSED"
    );
    assert!(
        !dead.exists(),
        "dead PID's stale socket must still be cleaned up"
    );
    assert!(
        !malformed.exists(),
        "unparseable PID's stale socket must be cleaned up"
    );
}

#[test]
fn senders_skip_a_socket_dir_others_can_open_and_non_sockets() {
    use std::os::unix::fs::PermissionsExt;
    let (_base, dir) = sock_dir();
    let (tx, rx) = mpsc::channel();
    let listener = f::listen(&dir, "any", "debrief", move |p, l| {
        let _ = tx.send((p, l));
    })
    .unwrap();
    // A plain file named like a socket is never touched.
    let plain = dir.join(f::socket_name("any", "ramble", 2));
    std::fs::write(&plain, "keep").unwrap();
    // Open the dir to others: as if someone else had made it.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    f::send_all(&dir, "any", 3, Path::new("/n/a.md"));
    // Negative window: a local socket write lands in well under 300 ms.
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "sent into a dir others can open"
    );
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    f::send_all(&dir, "any", 3, Path::new("/n/a.md"));
    assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    assert!(plain.exists(), "a non-socket *.sock was removed");
    drop(listener);
}
