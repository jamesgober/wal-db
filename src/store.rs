//! Storage backends.
//!
//! A [`Wal`](crate::Wal) frames records, hands out sequence numbers, and
//! coordinates durability; the bytes themselves live behind the [`WalStore`]
//! trait. Every method takes `&self`, because the multi-writer append path
//! writes from several threads at once — the store must accept concurrent,
//! positioned writes without a lock of its own (a file does; an in-memory
//! [`MemStore`] uses a short internal lock). The default [`FileStore`] writes to
//! a file; a custom implementation could put the log on any byte-addressable,
//! appendable medium.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    disk::{File, OpenOptions},
    error::{Result, WalError},
};

/// A byte-addressable, append-only store with an explicit durability barrier.
///
/// The log treats a store as a growing array of bytes. It writes framed records
/// at reserved offsets — possibly from several threads concurrently and out of
/// order — reads from arbitrary offsets during recovery, and occasionally
/// truncates a torn tail. The one guarantee the log cannot provide itself — that
/// written bytes have reached stable storage — is delegated to
/// [`sync`](WalStore::sync).
///
/// # Implementing a backend
///
/// The contract an implementation must honour:
///
/// - [`write_at`](WalStore::write_at) writes `bytes` at `offset`, growing the
///   store if `offset` is past the current end and zero-filling any gap (so a
///   later offset written before an earlier one leaves detectable zero bytes in
///   between, exactly as a sparse file does). Concurrent calls to disjoint
///   ranges must not corrupt each other.
/// - [`read_at`](WalStore::read_at) fills `buf` starting at `offset`, returning
///   the number of bytes read. It returns fewer than `buf.len()` only when the
///   store ends first — that short read is how recovery detects a torn tail.
/// - [`sync`](WalStore::sync) returns only once every prior write is durable.
/// - [`truncate`](WalStore::truncate) discards everything at or after `len`.
/// - A store that reads through a cache (buffered files) also implements
///   [`synced_to`](WalStore::synced_to), so that a log opened over it writes
///   again, and flushes, what may be in the cache and not on the medium. The
///   default leaves the store as it was before 1.6: everything it holds is
///   taken as durable.
///
/// `Send + Sync` is required so the log can be shared across threads.
///
/// # Examples
///
/// ```
/// use wal_db::{MemStore, Wal};
///
/// # fn main() -> Result<(), wal_db::WalError> {
/// let wal = Wal::with_store(MemStore::new())?;
/// wal.append(b"record")?;
/// wal.sync()?;
/// # Ok(())
/// # }
/// ```
pub trait WalStore: Send + Sync {
    /// Write `bytes` at byte `offset`, growing the store and zero-filling any
    /// gap if `offset` is beyond the current end.
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()>;

    /// Read into `buf` starting at byte `offset`, returning the number of bytes
    /// read.
    ///
    /// A return value smaller than `buf.len()` means the store ended before
    /// `buf` could be filled.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;

    /// Discard every byte at or after `len`, shrinking the store to exactly
    /// `len` bytes.
    fn truncate(&self, len: u64) -> Result<()>;

    /// Flush every preceding [`write_at`](WalStore::write_at) to stable storage.
    ///
    /// Returns only once the data will survive a power loss. This is the
    /// durability barrier the whole log rests on.
    ///
    /// The log calls this for every sync that has records to flush. It also
    /// calls it with nothing written since the last call: once after every
    /// open, on the first [`Wal::sync`](crate::Wal::sync), and again after a
    /// [`truncate_before`](WalStore::truncate_before) that moved the head. A
    /// store over files may have names left to flush from its open, or
    /// from the files it removed.
    fn sync(&self) -> Result<()>;

    /// The current size of the store in bytes.
    fn len(&self) -> Result<u64>;

    /// Whether the store holds no bytes.
    ///
    /// The default defers to [`len`](WalStore::len); override it only if a
    /// backend can answer more cheaply.
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// The lowest offset that still holds data.
    ///
    /// Normally `0`. A backend that can drop a prefix (see
    /// [`truncate_before`](WalStore::truncate_before)) reports the offset of its
    /// first surviving byte here, so recovery knows where to begin scanning. The
    /// default backends that cannot drop a prefix leave this at `0`.
    fn head(&self) -> Result<u64> {
        Ok(0)
    }

    /// Discard storage entirely below `offset`, if the backend can, returning the
    /// new [`head`](WalStore::head).
    ///
    /// Offsets are preserved: dropping a prefix never renumbers what remains, so
    /// a record keeps its byte position (its LSN) for life. A backend that cannot
    /// remove a prefix — a single file, where the surviving bytes would have to
    /// move — leaves the store unchanged and returns its current head. One that
    /// can (a segmented store, by deleting whole leading segment files) removes
    /// what it can at its own granularity and returns the resulting head, which
    /// may be below `offset`.
    fn truncate_before(&self, _offset: u64) -> Result<u64> {
        self.head()
    }

    /// The offset below which this store's bytes are known to be on stable
    /// storage.
    ///
    /// Opening a log reads what the store holds, and a store over buffered
    /// files reads through a cache. Bytes can be in that cache and not on the
    /// disk: a process that stopped before it synced leaves them there, and
    /// so does a failed flush, because an operating system may keep the pages
    /// it could not write, mark them clean, and go on serving them (Linux
    /// does). A later flush then has nothing to write and succeeds. So when a
    /// log opens it writes again every record at or past this offset, and
    /// flushes, before it treats what it read as durable.
    ///
    /// The default is [`len`](WalStore::len): everything the store holds is
    /// taken as durable and nothing is written again. That is right for a
    /// store with no cache between it and its medium, and it is how every
    /// store behaved before 1.6. A store over buffered files returns the mark
    /// it keeps (see [`mark_synced`](WalStore::mark_synced)), or `0` when it
    /// keeps none: [`FileStore`] returns `0`, and a
    /// [`SegmentedStore`](crate::SegmentedStore) returns its mark. A store
    /// that returns less than `len` must accept a
    /// [`write_at`](WalStore::write_at) over bytes it already holds.
    fn synced_to(&self) -> Result<u64> {
        self.len()
    }

    /// Record that every byte below `offset` is on stable storage, so the
    /// next open has less to write again.
    ///
    /// The log calls this once it has flushed at open, and then as syncs
    /// complete, each time another 8 MiB is durable. A store that keeps a
    /// mark must keep it true: it may fall behind, which only costs the next
    /// open more writes, but it must never say more than is on the disk. So
    /// it lowers the mark, and flushes it, before
    /// [`truncate`](WalStore::truncate) cuts below it. The default does
    /// nothing.
    fn mark_synced(&self, _offset: u64) -> Result<()> {
        Ok(())
    }

    /// The mark this store was opened with, and what it can be trusted for.
    ///
    /// Read once, by an open under
    /// [`OpenPolicy::CutUnsynced`](crate::OpenPolicy::CutUnsynced), which
    /// cuts damage past an [exact](SyncedMark::Exact) mark and treats the log
    /// as [`Strict`](crate::OpenPolicy::Strict) does without one. The default
    /// is [`SyncedMark::None`], so a store that keeps no exact mark loses
    /// nothing by it. Since 1.9.
    ///
    /// # Errors
    ///
    /// Any error reading the mark.
    fn synced_mark(&self) -> Result<SyncedMark> {
        Ok(SyncedMark::None)
    }

    /// Record that every byte below `offset` is on stable storage and that
    /// no record at or past it has been acknowledged.
    ///
    /// Under [`OpenPolicy::CutUnsynced`](crate::OpenPolicy::CutUnsynced) the
    /// log calls this in place of [`mark_synced`](WalStore::mark_synced): at
    /// open, before the first append, and after the flush of every sync,
    /// before that sync returns. An error fails the sync. The mark must be
    /// on stable storage when the call returns, and the store must tell it
    /// apart from one `mark_synced` left. The default calls `mark_synced`.
    /// Since 1.9.
    ///
    /// # Errors
    ///
    /// Any error writing or flushing the mark.
    fn mark_synced_exactly(&self, offset: u64) -> Result<()> {
        self.mark_synced(offset)
    }
}

/// How far a store's bytes are known to be on stable storage when it is
/// opened, from [`WalStore::synced_mark`]. Since 1.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncedMark {
    /// No mark, or one that does not verify.
    None,
    /// Every byte below the offset is on stable storage. Acknowledged records
    /// may lie past it: the mark is not moved at every sync.
    AtLeast(u64),
    /// Every byte below the offset is on stable storage, and no record at or
    /// past it was acknowledged.
    Exact(u64),
}

/// A file-backed [`WalStore`]: the default storage for [`Wal::open`](crate::Wal::open).
///
/// All reads and writes are positioned (`pread`/`pwrite` on Unix, `seek_read`/
/// `seek_write` on Windows), so concurrent appenders writing to disjoint offsets
/// never contend on a shared file cursor, and a recovery read never disturbs an
/// append. [`sync`](WalStore::sync) issues the platform's true durability
/// barrier: `fdatasync` on Linux, `FlushFileBuffers` on Windows, and
/// `fcntl(F_FULLFSYNC)` on macOS (macOS's `fsync` does not flush the drive's
/// write cache), all through [`File::sync_data`].
///
/// A single file keeps no note of how far it was synced, so a log opened over
/// one writes the whole file again and flushes it before it treats any record
/// as durable (see [`WalStore::synced_to`]). That is one more sequential
/// write of the log at every open. A [`SegmentedStore`](crate::SegmentedStore)
/// keeps a mark and writes again only what lies past it, which is the better
/// choice for a log that grows large.
#[derive(Debug)]
pub struct FileStore {
    file: File,
    path: PathBuf,
    /// The directory holding the file, flushed once per open by the first
    /// [`sync`](WalStore::sync): that is what makes a new file's name durable.
    parent: PathBuf,
    parent_dirty: AtomicBool,
    /// Bytes a truncation drops are overwritten with zeros and flushed
    /// before the file is shortened.
    secure_delete: bool,
}

impl FileStore {
    /// Open the file at `path`, creating it if it does not exist.
    ///
    /// The store does not interpret the file's contents — it does not look for a
    /// torn tail or validate records. That is [`Wal::open`](crate::Wal::open)'s
    /// job, which scans on open and truncates any incomplete trailing record.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] if the file cannot be opened (for example a
    /// missing parent directory or insufficient permissions).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| WalError::io("opening the log file", e))?;
        let parent = parent_dir(&path);
        Ok(FileStore {
            file,
            path,
            parent,
            parent_dirty: AtomicBool::new(true),
            secure_delete: false,
        })
    }

    /// Overwrite the bytes a truncation drops with zeros, and flush them,
    /// before the file is shortened, so they do not stay readable in the
    /// blocks the file system frees. Off by default.
    ///
    /// [`WalConfig::with_secure_delete`](crate::WalConfig::with_secure_delete)
    /// sets this for the store [`Wal::open_with`](crate::Wal::open_with)
    /// opens.
    ///
    /// ```
    /// use wal_db::{FileStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// let store = FileStore::open(dir.path().join("log.wal"))?.with_secure_delete(true);
    /// let wal = Wal::with_store(store)?;
    /// # let _ = wal;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_secure_delete(mut self, on: bool) -> Self {
        self.secure_delete = on;
        self
    }

    /// The path this store was opened from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl WalStore for FileStore {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        pwrite_all(&self.file, offset, bytes).map_err(|e| WalError::io("writing a record", e))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        pread_fill(&self.file, offset, buf).map_err(|e| WalError::io("reading from the log", e))
    }

    fn truncate(&self, len: u64) -> Result<()> {
        if self.secure_delete {
            let end = self.len()?;
            if end > len {
                pwrite_zeros(&self.file, len, end)
                    .map_err(|e| WalError::io("wiping the cut end of the log", e))?;
                durable_sync(&self.file)
                    .map_err(|e| WalError::io("flushing the wiped end of the log", e))?;
            }
        }
        self.file
            .set_len(len)
            .map_err(|e| WalError::io("truncating the log", e))
    }

    fn sync(&self) -> Result<()> {
        flush_dir_if_dirty(&self.parent_dirty, &self.parent)?;
        durable_sync(&self.file).map_err(|e| WalError::io("flushing to stable storage", e))
    }

    fn len(&self) -> Result<u64> {
        Ok(self
            .file
            .metadata()
            .map_err(|e| WalError::io("reading log file metadata", e))?
            .len())
    }

    /// Always `0`. A single file has nowhere to keep a mark, so nothing in
    /// it is known to be on the disk when it is opened, and the log writes
    /// all of it again and flushes it.
    fn synced_to(&self) -> Result<u64> {
        Ok(0)
    }
}

/// An in-memory [`WalStore`] backed by a `Vec<u8>` behind a short lock.
///
/// Everything a [`FileStore`] does, without touching the filesystem, including
/// the sparse-file behaviour of zero-filling a gap when a higher offset is
/// written first. [`sync`](WalStore::sync) is a no-op — memory has no separate
/// durable tier — so a `MemStore` is for tests, examples, and benchmarking the
/// framing path in isolation, not for durability.
///
/// # Examples
///
/// ```
/// use wal_db::{MemStore, Wal};
///
/// # fn main() -> Result<(), wal_db::WalError> {
/// let wal = Wal::with_store(MemStore::new())?;
/// let lsn = wal.append(b"in memory")?;
/// assert_eq!(lsn.get(), 0);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct MemStore {
    data: Mutex<Vec<u8>>,
}

impl MemStore {
    /// Create an empty in-memory store.
    #[must_use]
    pub fn new() -> Self {
        MemStore {
            data: Mutex::new(Vec::new()),
        }
    }

    /// Create an empty store that has pre-allocated room for `capacity` bytes,
    /// to avoid reallocations during a known-size workload.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        MemStore {
            data: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    /// Create a store preloaded with `bytes` — for example a log image captured
    /// elsewhere, so [`Wal::with_store`](crate::Wal::with_store) can recover it.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        MemStore {
            data: Mutex::new(bytes),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A copy of the current bytes. Crate-internal, for tests that inspect or
    /// snapshot the on-disk image.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<u8> {
        self.lock().clone()
    }
}

impl Clone for MemStore {
    fn clone(&self) -> Self {
        MemStore {
            data: Mutex::new(self.lock().clone()),
        }
    }
}

impl WalStore for MemStore {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        let start = usize::try_from(offset).map_err(|_| {
            WalError::io(
                "writing to memory",
                io::Error::other("offset exceeds usize"),
            )
        })?;
        let end = start.checked_add(bytes.len()).ok_or_else(|| {
            WalError::io(
                "writing to memory",
                io::Error::other("write overflows usize"),
            )
        })?;

        let mut data = self.lock();
        if data.len() < end {
            data.resize(end, 0); // zero-fill any gap, like a sparse file
        }
        data[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let data = self.lock();
        let start = match usize::try_from(offset) {
            Ok(start) if start < data.len() => start,
            _ => return Ok(0),
        };
        let available = &data[start..];
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        Ok(n)
    }

    fn truncate(&self, len: u64) -> Result<()> {
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        self.lock().truncate(len);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.lock().len() as u64)
    }
}

// ---------------------------------------------------------------------------
// Platform-correct durability.
// ---------------------------------------------------------------------------

/// Flush every buffered write for `file` to stable storage.
///
/// [`File::sync_data`] is the platform's true durability barrier: `fdatasync`
/// on Linux, `FlushFileBuffers` on Windows, and `fcntl(F_FULLFSYNC)` on macOS
/// and the other Apple platforms, where plain `fsync` leaves data in the
/// drive's own write cache. The standard library has issued `F_FULLFSYNC`
/// there for both `sync_all` and `sync_data` since before this crate's MSRV
/// (`library/std/src/sys/pal/unix/fs.rs`, `os_datasync`, in 1.85), so the
/// direct `libc` call wal-db 1.0 and 1.1 made duplicated it.
pub(crate) fn durable_sync(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Flush a directory, so the names created, renamed, or removed in it survive a
/// power loss. Flushing a file does not do this on Unix.
///
/// A directory that cannot be opened for lack of permission, or a filesystem
/// that does not support the flush, is skipped rather than failed: the log has
/// no other way to do this, and refusing would stop logs that work today. A real
/// I/O error is returned. Plain `fsync` on macOS, where `F_FULLFSYNC` is not
/// dependable on a directory; callers flush the directory first, so the file
/// flush that follows empties the drive's write cache behind it.
#[cfg(all(unix, not(windows_path)))]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    dir_flushes::note(dir);
    let file = match File::open(dir) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
        Err(error) => return Err(error),
    };
    match file.sync_all() {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// A no-op on Windows. NTFS writes name changes to its own journal and puts
/// the journal on disk in its own time, so a file created, renamed, or removed
/// is not durable the moment the call returns. Nothing may rest on such a
/// change alone: whatever has to survive a power loss is carried by the flush
/// of a file (see `SegmentedStore::truncate`). Built on Unix too under
/// `--cfg windows_path`, so a crash test can run this path there.
#[cfg(any(not(unix), windows_path))]
pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    dir_flushes::note(_dir);
    Ok(())
}

/// The directories this thread asked to have flushed, in order, so a test can
/// say which names a step made durable. Noted on every platform, Windows
/// included, where the flush itself does nothing.
#[cfg(test)]
pub(crate) mod dir_flushes {
    use std::{
        cell::RefCell,
        path::{Path, PathBuf},
    };

    thread_local! {
        static FLUSHED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(dir: &Path) {
        FLUSHED.with(|flushed| flushed.borrow_mut().push(dir.to_path_buf()));
    }

    /// The directories noted on this thread since the last call.
    pub(crate) fn take() -> Vec<PathBuf> {
        FLUSHED.with(|flushed| std::mem::take(&mut *flushed.borrow_mut()))
    }
}

/// Flush `dir` if `dirty` is set, clearing it. It stays set if the flush fails.
///
/// A store's `sync` is only ever entered by one thread at a time. A file created
/// while the flush runs sets the flag again for the next sync, and any record
/// that sync must cover was written, flag included, before the sync began.
pub(crate) fn flush_dir_if_dirty(dirty: &AtomicBool, dir: &Path) -> Result<()> {
    if dirty.load(Ordering::Acquire) && dirty.swap(false, Ordering::AcqRel) {
        if let Err(error) = sync_dir(dir) {
            dirty.store(true, Ordering::Release);
            return Err(WalError::io("flushing the log directory", error));
        }
    }
    Ok(())
}

/// The directory holding `path`; `.` for a bare file name.
pub(crate) fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

// ---------------------------------------------------------------------------
// Positioned I/O. Reads and writes carry their own offset so they never move a
// shared file cursor, which is what lets disjoint concurrent writes proceed
// without a lock.
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub(crate) fn pwrite_all(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the store accepted zero bytes mid-record",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn pwrite_all(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;

    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the store accepted zero bytes mid-record",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Overwrite `file` from byte `from` up to `to` with zeros. Nothing past `to`
/// is touched and the file is not extended beyond it.
pub(crate) fn pwrite_zeros(file: &File, from: u64, to: u64) -> io::Result<()> {
    /// Zeros written per call: enough for the overwrite to run at disk speed.
    const CHUNK: u64 = 256 * 1024;
    if from >= to {
        return Ok(());
    }
    let zeros = vec![0u8; usize::try_from((to - from).min(CHUNK)).unwrap_or(0)];
    let mut at = from;
    while at < to {
        let n = usize::try_from(to - at).map_or(zeros.len(), |left| left.min(zeros.len()));
        pwrite_all(file, at, &zeros[..n])?;
        at += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn pread_fill(file: &File, mut offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;

    let mut total = 0;
    while total < buf.len() {
        match file.read_at(&mut buf[total..], offset) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                offset += n as u64;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(windows)]
pub(crate) fn pread_fill(file: &File, mut offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;

    let mut total = 0;
    while total < buf.len() {
        match file.seek_read(&mut buf[total..], offset) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                offset += n as u64;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod dir_tests {
    use super::*;

    #[test]
    fn test_parent_dir_of_a_bare_name_is_the_current_directory() {
        assert_eq!(parent_dir(Path::new("app.wal")), PathBuf::from("."));
        assert_eq!(parent_dir(Path::new("a/app.wal")), PathBuf::from("a"));
    }

    #[test]
    fn test_sync_dir_flushes_a_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        sync_dir(dir.path()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_flush_failure_keeps_the_directory_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let dirty = AtomicBool::new(true);
        assert!(flush_dir_if_dirty(&dirty, &missing).is_err());
        assert!(dirty.load(Ordering::Acquire));
    }

    #[test]
    fn test_clean_directory_is_not_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let dirty = AtomicBool::new(false);
        // A flush would fail on Unix: the path does not exist.
        flush_dir_if_dirty(&dirty, &missing).unwrap();
    }

    #[test]
    fn test_file_store_flushes_its_directory_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::open(dir.path().join("log.wal")).unwrap();
        assert!(store.parent_dirty.load(Ordering::Acquire));
        store.sync().unwrap();
        assert!(!store.parent_dirty.load(Ordering::Acquire));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_pwrite_zeros_covers_the_range_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, vec![0xAB; 600 * 1024]).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        pwrite_zeros(&file, 10, 600 * 1024 - 10).unwrap();
        pwrite_zeros(&file, 5, 5).unwrap();
        drop(file);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 600 * 1024);
        assert_eq!(&bytes[..10], &[0xAB; 10]);
        assert!(bytes[10..600 * 1024 - 10].iter().all(|&b| b == 0));
        assert_eq!(&bytes[600 * 1024 - 10..], &[0xAB; 10]);
    }

    #[test]
    fn test_a_secure_cut_keeps_what_comes_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::open(dir.path().join("log.wal"))
            .unwrap()
            .with_secure_delete(true);
        store.write_at(0, &[0xAB; 100]).unwrap();
        store.truncate(40).unwrap();
        assert_eq!(store.len().unwrap(), 40);
        let mut buf = [0u8; 40];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 40);
        assert_eq!(buf, [0xAB; 40]);
        store.truncate(40).unwrap();
        assert_eq!(store.len().unwrap(), 40);
    }

    #[test]
    fn test_memstore_write_at_advances_len() {
        let store = MemStore::new();
        assert_eq!(store.len().unwrap(), 0);
        store.write_at(0, b"abc").unwrap();
        assert_eq!(store.len().unwrap(), 3);
        store.write_at(3, b"de").unwrap();
        assert_eq!(store.len().unwrap(), 5);
    }

    #[test]
    fn test_memstore_write_past_end_zero_fills_gap() {
        let store = MemStore::new();
        // Write at offset 4 while the store is empty: the gap [0,4) is zeros.
        store.write_at(4, b"XY").unwrap();
        assert_eq!(store.len().unwrap(), 6);
        let mut buf = [0xFFu8; 6];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 6);
        assert_eq!(&buf, &[0, 0, 0, 0, b'X', b'Y']);
    }

    #[test]
    fn test_memstore_read_past_end_is_short() {
        let store = MemStore::new();
        store.write_at(0, b"abc").unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(store.read_at(1, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"bc");
    }

    #[test]
    fn test_memstore_truncate_shrinks() {
        let store = MemStore::new();
        store.write_at(0, b"0123456789").unwrap();
        store.truncate(4).unwrap();
        assert_eq!(store.len().unwrap(), 4);
    }

    #[test]
    fn test_filestore_roundtrip_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.bin");

        {
            let store = FileStore::open(&path).unwrap();
            store.write_at(0, b"hello world").unwrap();
            store.sync().unwrap();
            assert_eq!(store.len().unwrap(), 11);
        }

        let store = FileStore::open(&path).unwrap();
        assert_eq!(store.len().unwrap(), 11);
        let mut buf = [0u8; 5];
        assert_eq!(store.read_at(6, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"world");
    }

    #[test]
    fn test_filestore_concurrent_disjoint_writes() {
        use std::sync::Arc;
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.bin");
        let store = Arc::new(FileStore::open(&path).unwrap());

        let mut handles = Vec::new();
        for i in 0..8u64 {
            let store = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                let byte = b'A' + i as u8;
                store.write_at(i * 4, &[byte; 4]).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        store.sync().unwrap();

        let mut buf = [0u8; 32];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 32);
        for i in 0..8 {
            let expected = b'A' + i as u8;
            assert_eq!(&buf[i * 4..i * 4 + 4], &[expected; 4]);
        }
    }

    #[test]
    fn test_filestore_sync_durable_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("durable.bin");
        {
            let store = FileStore::open(&path).unwrap();
            store.write_at(0, b"persisted").unwrap();
            store.sync().unwrap();
        }
        let store = FileStore::open(&path).unwrap();
        let mut buf = [0u8; 9];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 9);
        assert_eq!(&buf, b"persisted");
    }
}
