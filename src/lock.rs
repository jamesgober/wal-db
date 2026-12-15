//! The single-writer lock a log takes at open when
//! [`WalConfig::with_lock`](crate::WalConfig::with_lock) asks for it.
//!
//! Two processes appending to one log write over each other's records: each
//! keeps its own idea of where the log ends. The lock makes the second open
//! fail with [`WalError::Locked`] instead. It lives in a file of its own next
//! to the log (`<file>.lock` for a single-file log, `LOCK` inside a segmented
//! log's directory), is taken before the open reads anything, and is held
//! until the [`Wal`](crate::Wal) is dropped. The operating system lets go of
//! it when the process ends, however it ends, so a crash leaves no stale lock
//! behind on Rust 1.89 and later. The file itself is left in place, except
//! by the Unix fallback, which removes it on drop: a stale file there could
//! name a process id the system has since given to another process.
//!
//! The lock is advisory: it stops another wal-db that asks for it, not a
//! process that opens the log's files without asking.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::error::{Result, WalError};

/// A held lock. Dropping it lets go.
#[derive(Debug)]
pub(crate) struct LogLock {
    #[cfg_attr(not(wal_file_lock), allow(dead_code))]
    file: File,
    #[cfg_attr(any(wal_file_lock, not(unix)), allow(dead_code))]
    path: PathBuf,
}

impl LogLock {
    /// Take the lock in the file at `path`, or fail with
    /// [`WalError::Locked`] when another open holds it, in this process or
    /// another.
    pub(crate) fn acquire(path: PathBuf) -> Result<Self> {
        let file = lock_file(&path)?;
        Ok(LogLock { file, path })
    }
}

/// The lock file of a single-file log at `log`: the same name with `.lock`
/// added.
pub(crate) fn file_lock_path(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The lock file of a segmented log in `dir`.
pub(crate) fn dir_lock_path(dir: &Path) -> PathBuf {
    dir.join("LOCK")
}

fn locked(path: &Path) -> WalError {
    WalError::Locked {
        path: path.to_path_buf(),
    }
}

/// Rust 1.89 and later: an advisory lock through the standard library
/// (`flock` on Unix, `LockFileEx` on Windows). A second open of the same log
/// in the same process is refused too.
#[cfg(wal_file_lock)]
#[allow(clippy::incompatible_msrv)]
fn lock_file(path: &Path) -> Result<File> {
    let mut file = open(path, false)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(locked(path)),
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(WalError::io("locking the log", e));
        }
    }
    write_pid(&mut file).map_err(|e| WalError::io("writing the lock file", e))?;
    Ok(file)
}

/// Windows before Rust 1.89: the lock file is opened with no sharing, which
/// the system refuses to every other open until this handle closes.
#[cfg(all(not(wal_file_lock), windows))]
fn lock_file(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    /// `ERROR_SHARING_VIOLATION`.
    const SHARING_VIOLATION: i32 = 32;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
        .map_err(|e| {
            if e.raw_os_error() == Some(SHARING_VIOLATION) {
                locked(path)
            } else {
                WalError::io("opening the lock file", e)
            }
        })?;
    write_pid(&mut file).map_err(|e| WalError::io("writing the lock file", e))?;
    Ok(file)
}

/// Unix before Rust 1.89: the standard library has no file lock, so the lock
/// file holds the owner's process id. A file naming a live process is held;
/// one naming a process that has ended (seen through `/proc` on Linux, `ps`
/// elsewhere) is taken over. Two processes taking over the same stale lock
/// at the same moment is not excluded; a build with Rust 1.89 or later takes
/// a real lock instead.
#[cfg(all(not(wal_file_lock), unix))]
fn lock_file(path: &Path) -> Result<File> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let pid = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if pid.is_some_and(process_is_alive) {
                return Err(locked(path));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(WalError::io("reading the lock file", e)),
    }
    let mut file = open(path, true)?;
    write_pid(&mut file).map_err(|e| WalError::io("writing the lock file", e))?;
    Ok(file)
}

#[cfg(any(wal_file_lock, unix))]
fn open(path: &Path, truncate: bool) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(truncate)
        .open(path)
        .map_err(|e| WalError::io("opening the lock file", e))
}

#[cfg(all(not(wal_file_lock), unix))]
fn process_is_alive(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        Path::new("/proc").join(pid.to_string()).exists()
    } else {
        ps_finds(pid)
    }
}

/// True when `ps` lists `pid`, or when `ps` cannot be run: not knowing leaves
/// the log locked. One process spawn, only at open, and only when a lock file
/// is already there.
#[cfg(all(not(wal_file_lock), unix))]
fn ps_finds(pid: u32) -> bool {
    std::process::Command::new("/bin/ps")
        .arg("-p")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |status| status.success())
}

#[cfg(wal_file_lock)]
impl Drop for LogLock {
    #[allow(clippy::incompatible_msrv)]
    fn drop(&mut self) {
        // Closing the file is not enough: on Unix the lock stays while any
        // copy of it is open, and a child process holds one from its fork to
        // its exec. If this fails, the close that follows still lets go.
        let _ = self.file.unlock();
    }
}

#[cfg(all(not(wal_file_lock), unix))]
impl Drop for LogLock {
    fn drop(&mut self) {
        // Only the pid-file fallback removes its file, and only while it
        // still names this process.
        if let Ok(bytes) = std::fs::read(&self.path) {
            let own = std::process::id().to_string();
            if std::str::from_utf8(&bytes).map(str::trim) == Ok(own.as_str()) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Record the owner's process id in the lock file, for diagnostics (and, in
/// the Unix fallback, as the lock itself). Not flushed: a lock does not
/// outlive its process, so nothing here has to survive a power loss.
fn write_pid(file: &mut File) -> io::Result<()> {
    use std::io::Seek;
    file.set_len(0)?;
    let _ = file.seek(io::SeekFrom::Start(0))?;
    write!(file, "{}", std::process::id())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_a_second_lock_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir_lock_path(dir.path());
        let first = LogLock::acquire(path.clone()).unwrap();
        match LogLock::acquire(path.clone()) {
            Err(WalError::Locked { path: held }) => assert_eq!(held, path),
            other => panic!("expected Locked, got {other:?}"),
        }
        drop(first);
        let _again = LogLock::acquire(path).unwrap();
    }

    /// A child process that is being started holds a copy of every open file
    /// for a moment, the lock's too. Dropping the lock lets go all the same.
    #[cfg(wal_file_lock)]
    #[test]
    fn test_a_copy_of_the_file_does_not_keep_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir_lock_path(dir.path());
        let first = LogLock::acquire(path.clone()).unwrap();
        let _copy = first.file.try_clone().unwrap();
        drop(first);
        let _again = LogLock::acquire(path).unwrap();
    }

    #[test]
    fn test_the_lock_file_names_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = file_lock_path(&dir.path().join("log.wal"));
        assert_eq!(path, dir.path().join("log.wal.lock"));
        let _lock = LogLock::acquire(path.clone()).unwrap();
        // Windows keeps a held lock file from every other handle.
        #[cfg(unix)]
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );
    }

    /// The fallback takes over a lock file whose process has ended.
    #[cfg(all(not(wal_file_lock), unix))]
    #[test]
    fn test_a_lock_left_by_an_ended_process_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir_lock_path(dir.path());
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let _ = child.wait().unwrap();
        std::fs::write(&path, pid.to_string()).unwrap();
        assert!(!process_is_alive(pid));
        let _lock = LogLock::acquire(path).unwrap();
    }
}
