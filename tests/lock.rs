//! The single-writer lock (`WalConfig::with_lock`): a second open is refused
//! before it reads or changes anything, and the lock goes when its holder is
//! dropped or its process ends.

#![cfg(not(outage))]

use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use wal_db::{Wal, WalConfig, WalError};

fn locked() -> WalConfig {
    WalConfig::new().with_lock(true)
}

fn assert_locked<T: std::fmt::Debug>(result: Result<T, WalError>, lock_file: &Path) {
    match result {
        Err(WalError::Locked { path }) => assert_eq!(path, lock_file),
        other => panic!("expected Locked at {}, got {other:?}", lock_file.display()),
    }
}

#[test]
fn test_a_file_log_is_refused_a_second_open_until_the_first_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.wal");
    let lock_file = dir.path().join("log.wal.lock");

    let wal = Wal::open_with(&path, locked()).unwrap();
    let _ = wal.append_and_sync(b"one").unwrap();
    assert_locked(Wal::open_with(&path, locked()), &lock_file);
    drop(wal);

    let wal = Wal::open_with(&path, locked()).unwrap();
    assert_eq!(wal.iter().unwrap().count(), 1);
}

#[test]
fn test_a_segmented_log_is_refused_a_second_open_until_the_first_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("deeper").join("log");
    let lock_file = log.join("LOCK");

    let wal = Wal::open_segmented_with(&log, 64, locked()).unwrap();
    for i in 0..10 {
        let _ = wal
            .append_and_sync(format!("record {i}").as_bytes())
            .unwrap();
    }
    assert_locked(Wal::open_segmented_with(&log, 64, locked()), &lock_file);
    drop(wal);

    // The lock file stays (but for the Unix fallback before Rust 1.89, which
    // removes its own), and the log opens around it, with or without the
    // lock.
    #[cfg(any(wal_file_lock, not(unix)))]
    assert!(lock_file.exists());
    let wal = Wal::open_segmented(&log, 64).unwrap();
    assert_eq!(wal.iter().unwrap().count(), 10);
    drop(wal);
    let wal = Wal::open_segmented_with(&log, 64, locked()).unwrap();
    assert_eq!(wal.iter().unwrap().count(), 10);
}

#[test]
fn test_a_refused_open_leaves_a_torn_log_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.wal");
    let holder = Wal::open_with(&path, locked()).unwrap();
    let _ = holder.append_and_sync(b"kept").unwrap();
    // Stray bytes past the last record: an open that went ahead would cut
    // them.
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&[0xAB; 5]).unwrap();
    drop(file);
    let before = fs::read(&path).unwrap();

    assert_locked(
        Wal::open_with(&path, locked()),
        &dir.path().join("log.wal.lock"),
    );
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn test_without_the_lock_an_open_is_not_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.wal");
    let _first = Wal::open_with(&path, WalConfig::new()).unwrap();
    let _second = Wal::open_with(&path, WalConfig::new()).unwrap();
}

/// The lock file the child process holds, set by the parent test.
const HOLD: &str = "WAL_DB_TEST_HOLD_LOCK";

/// What the child prints once it holds the lock.
const HELD: &str = "wal-db test: lock held";

/// Not a test of its own: run by the next test in a child process, where it
/// opens the log named by [`HOLD`] with the lock, says so, and waits for its
/// standard input to close. Without the variable it does nothing.
#[test]
fn hold_the_lock_in_a_child_process() {
    let Some(path) = std::env::var_os(HOLD) else {
        return;
    };
    let _wal = Wal::open_with(PathBuf::from(path), locked()).unwrap();
    // On a line of its own: libtest may have put the test's name before it.
    println!();
    println!("{HELD}");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

#[test]
fn test_another_process_is_refused_and_its_end_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.wal");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "hold_the_lock_in_a_child_process", "--nocapture"])
        .args(["--test-threads", "1"])
        .env(HOLD, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut held = false;
    let mut line = String::new();
    while out.read_line(&mut line).unwrap() > 0 {
        if line.trim() == HELD {
            held = true;
            break;
        }
        line.clear();
    }
    assert!(held, "the child process never took the lock");

    assert_locked(
        Wal::open_with(&path, locked()),
        &dir.path().join("log.wal.lock"),
    );

    // The holder ends without dropping anything: the system lets go.
    child.kill().unwrap();
    let _ = child.wait().unwrap();
    let _wal = Wal::open_with(&path, locked()).unwrap();
}
