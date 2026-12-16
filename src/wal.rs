//! The log itself: [`Wal`], its recovery iterator [`WalIter`], and the
//! [`Record`] iteration yields.

use std::{fmt, io, sync::atomic::Ordering};

#[cfg(not(loom))]
use std::{cell::RefCell, path::Path};

use crate::{
    commit::Commit,
    config::{OpenPolicy, RecoveryPolicy, WalConfig},
    error::{Result, WalError},
    lsn::Lsn,
    record::{self, HEADER_LEN},
    store::{FileStore, SyncedMark, WalStore},
    strict::{self, Tail},
    sync::AtomicU64,
};

/// A cache-line-aligned wrapper, used to keep the heavily-written reservation
/// counter off the same cache line as the rest of the log's fields so appenders
/// hammering it do not invalidate readers' caches (false sharing).
#[repr(align(64))]
#[derive(Debug)]
struct CacheAligned<T>(T);

/// A durable, append-only log.
///
/// `Wal` is the entry point. The four calls that cover almost every use are
/// [`open`](Wal::open), [`append`](Wal::append), [`sync`](Wal::sync), and
/// [`iter`](Wal::iter). The type parameter `S` is the storage backend and
/// defaults to [`FileStore`], so the plain name `Wal` is the file-backed log;
/// custom backends are supplied through [`with_store`](Wal::with_store).
///
/// A `Wal` is [`Send`] and [`Sync`], and the append path is built for it: many
/// threads can call [`append`](Wal::append) at once with no global lock. Share
/// one behind an [`Arc`](std::sync::Arc) and write from every thread.
///
/// # Concurrency and durability
///
/// Appends are lock-free. Each one reserves its byte range with a single atomic
/// step — the range's start offset *is* the record's [`Lsn`] — frames the record
/// into a reused thread-local buffer, and writes it, all without blocking other
/// appenders. [`sync`](Wal::sync) is the durability barrier; when several
/// threads sync at once they coalesce into a single fsync (group commit), so the
/// cost of making data durable is amortised across everyone committing together.
///
/// `append` returns once the record is in the OS page cache; `sync` returns once
/// it is on stable storage. See the [crate docs](crate) for the full contract.
///
/// # Examples
///
/// ```
/// use wal_db::Wal;
///
/// # fn main() -> Result<(), wal_db::WalError> {
/// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
/// # let path = dir.path().join("log.wal");
/// let wal = Wal::open(&path)?;
/// let first = wal.append(b"first")?;
/// let second = wal.append(b"second")?;
/// wal.sync()?;
///
/// // LSNs are byte offsets: the first record starts at 0, the second after it.
/// assert_eq!(first.get(), 0);
/// assert!(second.get() > first.get());
///
/// let read_back: Vec<Vec<u8>> = wal
///     .iter()?
///     .map(|entry| entry.map(|record| record.into_data()))
///     .collect::<Result<_, _>>()?;
/// assert_eq!(read_back, vec![b"first".to_vec(), b"second".to_vec()]);
/// # Ok(())
/// # }
/// ```
pub struct Wal<S = FileStore> {
    /// Next byte offset to reserve. Hammered by every appender, so kept on its
    /// own cache line.
    tail: CacheAligned<AtomicU64>,
    store: S,
    max_record_size: u32,
    recovery_policy: RecoveryPolicy,
    /// Lowest readable offset — `0` until a prefix is dropped by
    /// [`truncate_before`](Wal::truncate_before).
    head: AtomicU64,
    commit: Commit,
    /// Bytes the open scan cut from the end of the store.
    truncated_on_open: u64,
    /// The single-writer lock, when the open took one; let go on drop.
    _lock: Option<crate::lock::LogLock>,
}

#[cfg(not(loom))]
impl Wal<FileStore> {
    /// Open the log at `path`, creating it if it does not exist.
    ///
    /// On open the log scans its contents, stops at the first record that is
    /// incomplete or fails its checksum, and truncates that torn tail so the
    /// next append lands on a clean boundary. The common cause of a torn tail is
    /// a crash partway through an earlier append; that record was never
    /// acknowledged durable, so discarding it loses nothing the caller was
    /// promised. Damage in the middle of the log is cut the same way, with the
    /// intact records after it; to refuse that instead, open with
    /// [`OpenPolicy::Strict`] through [`open_with`](Wal::open_with).
    /// [`truncated_on_open`](Wal::truncated_on_open) reports what was cut.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] if the file cannot be opened or scanned.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::Wal;
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let wal = Wal::open(&path)?;
    /// wal.append(b"hello")?;
    /// wal.sync()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, WalConfig::new())
    }

    /// Open the log at `path` with an explicit [`WalConfig`].
    ///
    /// # Errors
    ///
    /// - [`WalError::Io`] if the file cannot be opened or scanned.
    /// - [`WalError::Corruption`] under [`OpenPolicy::Strict`], when intact data
    ///   follows a damaged record. Nothing is cut.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{Wal, WalConfig};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let config = WalConfig::new().with_max_record_size(1024);
    /// let wal = Wal::open_with(&path, config)?;
    /// # let _ = wal;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open_with(path: impl AsRef<Path>, config: WalConfig) -> Result<Self> {
        let path = path.as_ref();
        let lock = take_lock(config, || Ok(crate::lock::file_lock_path(path)))?;
        let store = FileStore::open(path)?.with_secure_delete(config.secure_delete());
        let mut wal = Self::with_store_and_config(store, config)?;
        wal._lock = lock;
        Ok(wal)
    }
}

#[cfg(not(loom))]
impl Wal<crate::segment::SegmentedStore> {
    /// Open a segmented log in directory `dir`, with segments of `segment_size`
    /// bytes, creating the directory if needed.
    ///
    /// The log is one continuous byte stream striped across fixed-size files, so
    /// it behaves exactly like a single-file log — records span segment
    /// boundaries freely — while keeping each file bounded for recovery and
    /// archival. Records larger than a segment simply occupy several.
    ///
    /// Any directory missing above `dir` is created too. The open flushes
    /// the name of each directory it makes above `dir`, and the first
    /// [`sync`](Wal::sync) of every open flushes the name of `dir` itself, so
    /// the path to an acknowledged record is as durable as the record. If a
    /// process stops between making a directory above `dir` and flushing its
    /// name, a later open cannot tell; create and flush the path yourself
    /// where that matters.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] if `segment_size` is zero or the directory cannot
    /// be created, scanned or flushed.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::Wal;
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// let wal = Wal::open_segmented(dir.path(), 16 * 1024 * 1024)?; // 16 MiB segments
    /// wal.append(b"record")?;
    /// wal.sync()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open_segmented(dir: impl AsRef<Path>, segment_size: u64) -> Result<Self> {
        Self::open_segmented_with(dir, segment_size, WalConfig::new())
    }

    /// Open a segmented log with an explicit [`WalConfig`].
    ///
    /// Like [`open_segmented`](Wal::open_segmented), but applies `config` (for
    /// example a tighter [`max_record_size`](WalConfig::max_record_size)).
    ///
    /// # Errors
    ///
    /// - [`WalError::Io`] if `segment_size` is zero or the directory cannot be
    ///   opened or scanned.
    /// - [`WalError::Corruption`] under [`OpenPolicy::Strict`], when intact data
    ///   follows a damaged record. Nothing is cut.
    pub fn open_segmented_with(
        dir: impl AsRef<Path>,
        segment_size: u64,
        config: WalConfig,
    ) -> Result<Self> {
        let dir = dir.as_ref();
        // The lock lives in the directory, so it is made first, the same way
        // the store's open makes it. A zero segment size is left to the
        // store to refuse.
        let lock = if segment_size == 0 {
            None
        } else {
            take_lock(config, || {
                crate::segment::make_log_dir(dir)?;
                Ok(crate::lock::dir_lock_path(dir))
            })?
        };
        let store = crate::segment::SegmentedStore::open(dir, segment_size)?
            .with_secure_delete(config.secure_delete());
        let mut wal = Self::with_store_and_config(store, config)?;
        wal._lock = lock;
        Ok(wal)
    }
}

/// The single-writer lock, when `config` asks for one: at the path `path`
/// gives, before anything of the log is read. None under `--cfg outage`,
/// whose simulated disk has no locks.
#[cfg(not(loom))]
fn take_lock(
    config: WalConfig,
    path: impl FnOnce() -> Result<std::path::PathBuf>,
) -> Result<Option<crate::lock::LogLock>> {
    if !config.lock() || cfg!(outage) {
        return Ok(None);
    }
    crate::lock::LogLock::acquire(path()?).map(Some)
}

impl<S: WalStore> Wal<S> {
    /// Build a log over a custom [`WalStore`], using the default configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if scanning the existing contents of the store fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append(b"record")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_store(store: S) -> Result<Self> {
        Self::with_store_and_config(store, WalConfig::new())
    }

    /// Build a log over a custom [`WalStore`] with an explicit [`WalConfig`].
    ///
    /// Before it returns, the open makes what it found durable: every record
    /// at or past [`WalStore::synced_to`] is written again, unchanged, and
    /// the store is flushed. A record can be readable and not on the disk,
    /// after a process that stopped before it synced or after a flush that
    /// failed, and a flush alone has nothing to write for it.
    ///
    /// # Errors
    ///
    /// - Any error the store returns while its existing contents are scanned,
    ///   written again, or flushed.
    /// - [`WalError::Corruption`] under [`OpenPolicy::Strict`], when intact data
    ///   follows a damaged record. Nothing is cut.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal, WalConfig};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let config = WalConfig::new().with_max_record_size(64);
    /// let wal = Wal::with_store_and_config(MemStore::new(), config)?;
    /// # let _ = wal;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_store_and_config(store: S, config: WalConfig) -> Result<Self> {
        let head = store.head()?;
        let recovered = recover(&store, &config, head)?;
        let exact = config.open_policy() == OpenPolicy::CutUnsynced;
        settle(&store, head, recovered.end, exact)?;
        Ok(Wal {
            tail: CacheAligned(AtomicU64::new(recovered.end)),
            store,
            max_record_size: config.max_record_size(),
            recovery_policy: config.recovery_policy(),
            head: AtomicU64::new(head),
            commit: Commit::opened(recovered.end, recovered.last).marking_exactly(exact),
            truncated_on_open: recovered.cut,
            _lock: None,
        })
    }

    /// How many bytes opening the log cut from its end.
    ///
    /// Zero when the log opened clean. Otherwise the open scan stopped at an
    /// incomplete or damaged record and cut it and everything after it, as the
    /// configured [`OpenPolicy`] allowed. Under
    /// [`OpenPolicy::Strict`] a non-zero value is only ever a torn tail, and
    /// under [`OpenPolicy::CutUnsynced`] appends that no sync had covered. Under
    /// the default [`OpenPolicy::TruncateTail`] it can also include intact
    /// records that followed damage in the middle of the log; a consumer that
    /// knows how much it last made durable can compare.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use wal_db::{Wal, WalError};
    ///
    /// # fn main() -> Result<(), WalError> {
    /// # let dir = tempfile::tempdir().map_err(WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let wal = Wal::open(&path)?;
    /// assert_eq!(wal.truncated_on_open(), 0); // a new log has nothing to cut
    /// wal.append_and_sync(b"kept")?;
    /// drop(wal);
    ///
    /// // Five stray bytes after the last record: a torn tail.
    /// let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
    /// file.write_all(&[0xAB; 5])?;
    /// drop(file);
    ///
    /// let wal = Wal::open(&path)?;
    /// assert_eq!(wal.truncated_on_open(), 5);
    /// assert_eq!(wal.iter()?.count(), 1);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn truncated_on_open(&self) -> u64 {
        self.truncated_on_open
    }

    /// Append `record` to the log and return the [`Lsn`] it was assigned — the
    /// byte offset where the record begins.
    ///
    /// Lock-free: the byte range is reserved with one atomic step and the record
    /// is written without blocking other appenders. Returns once the bytes are
    /// in the operating system's page cache. It does **not** flush the disk —
    /// call [`sync`](Wal::sync) for that. A crash between `append` and `sync` may
    /// lose the record.
    ///
    /// # Errors
    ///
    /// - [`WalError::RecordTooLarge`] if `record` is larger than the configured
    ///   [`max_record_size`](WalConfig::max_record_size). The log is unchanged.
    /// - [`WalError::Io`] if the write fails. The reserved range becomes a
    ///   permanent gap: the log is durable only up to that point, recovery stops
    ///   there, and later syncs covering it report the truncation.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// let lsn = wal.append(b"some bytes")?;
    /// assert_eq!(lsn.get(), 0);
    /// # Ok(())
    /// # }
    /// ```
    pub fn append(&self, record: &[u8]) -> Result<Lsn> {
        let payload_len = record.len();
        if payload_len > self.max_record_size as usize {
            return Err(WalError::RecordTooLarge {
                len: payload_len,
                max: self.max_record_size,
            });
        }
        let frame_len = record::framed_len(payload_len) as u64;

        // Reserve the byte range. The returned start offset is the LSN, and
        // because it comes from a single atomic it is unique and ordered.
        let start = self.tail.0.fetch_add(frame_len, Ordering::Relaxed);
        let end = match start.checked_add(frame_len) {
            Some(end) => end,
            None => {
                self.commit.mark_failed(start);
                return Err(WalError::io(
                    "reserving a record offset",
                    io::Error::other("log size exceeds u64"),
                ));
            }
        };

        // A write that panics poisons its range on the way out, so syncs that
        // cover it fail instead of waiting forever for the gap to fill.
        let guard = Reserved {
            commit: &self.commit,
            start,
            armed: true,
        };
        match self.frame_and_write(start, record) {
            Ok(()) => {
                guard.disarm();
                self.commit.mark_written(start, end);
                Ok(Lsn::new(start))
            }
            Err(error) => Err(error), // the guard marks the range failed
        }
    }

    /// Make every record appended before this call durable.
    ///
    /// Returns once the data is on stable storage, using the platform's true
    /// durability barrier. Concurrent calls coalesce into a single fsync, so the
    /// flush cost is shared by everyone committing at the same time.
    ///
    /// The first sync of every open reaches the store even when nothing was
    /// appended. An open leaves the names of the log's file or directories
    /// to be flushed by the first sync, so opening a log and syncing it
    /// pays for them up front, and the sync that carries the first record
    /// has only the record to flush. The same goes for the first sync after
    /// a [`truncate_before`](Wal::truncate_before) that removed files. After
    /// that, a sync with nothing new returns at once.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Io`] if the flush fails, or [`WalError::Corruption`]
    /// if an earlier append's write failed and left a gap that cannot be made
    /// durable. A failed sync means the records are not durable, and the failure
    /// is permanent for this handle: the operating system may have dropped the
    /// pages it could not write, so a retry could succeed without them. Every
    /// later sync covering anything not yet durable returns [`WalError::Io`].
    /// Stop appending and drop the handle.
    ///
    /// Opening the log again is safe, in the same process or the next one.
    /// The records from the failed sync may still be readable without being
    /// on the disk, so the open does not take what it reads on trust: it
    /// writes again every record it cannot vouch for, flushes, and only then
    /// treats the log as durable. If the device is still failing, that flush
    /// fails and so does the open. The records whose sync failed may or may
    /// not be in the log it finds; none of them was acknowledged.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::Wal;
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let wal = Wal::open(&path)?;
    /// wal.append(b"durable me")?;
    /// wal.sync()?; // now on stable storage
    /// # Ok(())
    /// # }
    /// ```
    pub fn sync(&self) -> Result<()> {
        let target = self.tail.0.load(Ordering::Acquire);
        self.commit.sync_to(&self.store, target)
    }

    /// Append `record` and make it durable in one call, returning its [`Lsn`].
    ///
    /// Equivalent to [`append`](Wal::append) followed by a [`sync`](Wal::sync)
    /// scoped to this record, but with the sync coalesced into the group commit
    /// of any other threads syncing at the same moment. Use it when every record
    /// must be durable before you proceed and you want the group-commit
    /// throughput without managing the two calls yourself.
    ///
    /// # Errors
    ///
    /// The union of [`append`](Wal::append)'s and [`sync`](Wal::sync)'s errors.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::Wal;
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let wal = Wal::open(&path)?;
    /// let lsn = wal.append_and_sync(b"committed immediately")?;
    /// # let _ = lsn;
    /// # Ok(())
    /// # }
    /// ```
    pub fn append_and_sync(&self, record: &[u8]) -> Result<Lsn> {
        let lsn = self.append(record)?;
        let end = lsn.get() + record::framed_len(record.len()) as u64;
        self.commit.sync_to(&self.store, end)?;
        Ok(lsn)
    }

    /// Serialise `value` with `pack-io` and append it, returning its [`Lsn`].
    ///
    /// The typed counterpart to [`append`](Wal::append): the value is encoded to
    /// bytes and appended as one record, which [`Record::decode`] reads back.
    /// Available with the `pack-io` feature. Like `append`, it does not sync.
    ///
    /// # Errors
    ///
    /// - [`WalError::Encoding`] if the value fails to serialise.
    /// - Otherwise the errors of [`append`](Wal::append) ([`WalError::RecordTooLarge`],
    ///   [`WalError::Io`]).
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// use wal_db::pack_io::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize, PartialEq, Debug)]
    /// struct Entry {
    ///     key: String,
    ///     value: u64,
    /// }
    ///
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append_typed(&Entry { key: "balance".into(), value: 100 })?;
    ///
    /// let entry: Entry = wal.iter()?.next().unwrap()?.decode()?;
    /// assert_eq!(entry.value, 100);
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "pack-io")]
    pub fn append_typed<T: pack_io::Serialize + ?Sized>(&self, value: &T) -> Result<Lsn> {
        let bytes = pack_io::encode(value).map_err(WalError::encoding)?;
        self.append(&bytes)
    }

    /// Serialise `value` with `pack-io` 2 and append it, returning its
    /// [`Lsn`]. [`Record::unpack`] reads it back. Available with the
    /// `pack-io-2` feature. Like `append`, it does not sync.
    ///
    /// For the values both codecs support, the bytes are the same as
    /// [`append_typed`](Wal::append_typed) writes.
    ///
    /// # Errors
    ///
    /// - [`WalError::Encoding`] if the value fails to serialise.
    /// - Otherwise the errors of [`append`](Wal::append).
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// use wal_db::pack_io2::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize, PartialEq, Debug)]
    /// #[pack_io(crate = "wal_db::pack_io2")]
    /// struct Entry {
    ///     key: String,
    ///     value: u64,
    /// }
    ///
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append_pack(&Entry { key: "balance".into(), value: 100 })?;
    ///
    /// let entry: Entry = wal.iter()?.next().unwrap()?.unpack()?;
    /// assert_eq!(entry.value, 100);
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "pack-io-2")]
    pub fn append_pack<T: pack_io2::Serialize + ?Sized>(&self, value: &T) -> Result<Lsn> {
        let bytes = pack_io2::encode(value).map_err(WalError::encoding)?;
        self.append(&bytes)
    }

    /// Iterate the log from the beginning, yielding each record in append order.
    ///
    /// The iterator walks the records that are fully written at the moment it is
    /// created — it does not see records still being written by other threads, or
    /// appended afterwards. Each item is a [`Result`]: a damaged record yields a
    /// single [`WalError::Corruption`] and then the iterator stops. In a log
    /// opened normally the torn tail has already been truncated, so iteration
    /// runs cleanly to the end.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append(b"one")?;
    /// wal.append(b"two")?;
    ///
    /// let mut seen = Vec::new();
    /// for entry in wal.iter()? {
    ///     seen.push(entry?.into_data());
    /// }
    /// assert_eq!(seen, vec![b"one".to_vec(), b"two".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn iter(&self) -> Result<WalIter<'_, S>> {
        let end = self.commit.committed();
        Ok(WalIter {
            wal: self,
            offset: self.head.load(Ordering::Acquire),
            end,
            done: false,
            policy: self.recovery_policy,
        })
    }

    /// Iterate from `from` (a record's [`Lsn`]) to the end, skipping the records
    /// before it.
    ///
    /// Because an LSN is a byte offset, seeking is O(1): iteration simply starts
    /// at `from` instead of 0. Pass an [`Lsn`] that a previous
    /// [`append`](Wal::append) or [`iter`](Wal::iter) produced — a real record
    /// boundary. An `Lsn` that does not land on a record boundary will be read as
    /// a malformed record and surface as [`WalError::Corruption`]; an `Lsn` past
    /// the end yields an empty iterator.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append(b"one")?;
    /// let second = wal.append(b"two")?;
    /// wal.append(b"three")?;
    ///
    /// let from_second: Vec<Vec<u8>> = wal
    ///     .iter_from(second)?
    ///     .map(|entry| entry.map(|r| r.into_data()))
    ///     .collect::<Result<_, _>>()?;
    /// assert_eq!(from_second, vec![b"two".to_vec(), b"three".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn iter_from(&self, from: Lsn) -> Result<WalIter<'_, S>> {
        let end = self.commit.committed();
        // Never read below the head: a dropped prefix is gone.
        let start = from.get().max(self.head.load(Ordering::Acquire)).min(end);
        Ok(WalIter {
            wal: self,
            offset: start,
            end,
            done: false,
            policy: self.recovery_policy,
        })
    }

    /// Drop every record after the one at `lsn`, keeping the log up to and
    /// including it. For compaction.
    ///
    /// The record at `lsn` becomes the new last record; the next append lands
    /// right after it, so the records appended next take the LSNs the dropped
    /// ones had. The truncation is made durable before returning. `lsn`
    /// must be a real record boundary from a previous [`append`](Wal::append) or
    /// [`iter`](Wal::iter), and the record there must be intact.
    ///
    /// # Exclusive access
    ///
    /// This mutates the log's end, so it must **not** run concurrently with
    /// [`append`](Wal::append), [`sync`](Wal::sync), or another `truncate_after`.
    /// The caller is responsible for quiescing writers first — the usual case for
    /// compaction, where the engine pauses the log, truncates, and resumes.
    ///
    /// # Errors
    ///
    /// - [`WalError::Corruption`] if `lsn` does not point at an intact record.
    /// - [`WalError::Io`] if the truncation or its sync fails. Either failure
    ///   is permanent for this handle, like a failed [`sync`](Wal::sync): the
    ///   store may hold only part of what the log expects, so every later
    ///   sync of new records returns [`WalError::Io`]. Reopen the log.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append(b"keep me")?;
    /// let last_kept = wal.append(b"and me")?;
    /// wal.append(b"drop me")?;
    ///
    /// wal.truncate_after(last_kept)?;
    ///
    /// let remaining: Vec<Vec<u8>> = wal
    ///     .iter()?
    ///     .map(|entry| entry.map(|r| r.into_data()))
    ///     .collect::<Result<_, _>>()?;
    /// assert_eq!(remaining, vec![b"keep me".to_vec(), b"and me".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn truncate_after(&self, lsn: Lsn) -> Result<()> {
        let new_end = self.record_end(lsn.get())?;
        if let Err(error) = self.store.truncate(new_end) {
            // The store may have dropped part of what lies past the cut and
            // kept the rest. The log's end is unknown until a reopen, so no
            // later sync may acknowledge anything.
            self.commit.fail();
            return Err(error);
        }
        // The log's end moves before the sync, so whatever the sync's outcome
        // the next append lands at the new end, never past a gap; and the sync
        // goes through the commit layer, so a failed one is permanent for this
        // handle like any other.
        self.tail.0.store(new_end, Ordering::Release);
        self.commit.reset(new_end, Some(lsn.get()));
        self.commit.sync_now(&self.store)
    }

    /// The last record in the log, or `None` when the log holds no record.
    ///
    /// This is the record a full [`iter`](Wal::iter) would yield last, without
    /// the walk. Opening a log already reads and checks every record, so the
    /// log knows where its last one starts, and keeps knowing as records are
    /// appended and cut. The call reads that one record back and checks it
    /// like any other read. The cost does not grow with the log.
    ///
    /// "Last" means what it means for [`iter`](Wal::iter): the last record
    /// that is fully written, with every record before it. After a torn tail
    /// was cut at open it is the last record that survived; after
    /// [`truncate_after`](Wal::truncate_after) it is the record that was kept
    /// last; after a [`truncate_before`](Wal::truncate_before) that dropped
    /// every record it is `None`. With other threads appending, it is the
    /// last record at some moment during the call.
    ///
    /// Only that one record is read. `last` is not a check of the whole log;
    /// a full [`iter`](Wal::iter) is. Damage that reaches another record of
    /// an open log is found by reading that record, not by this call.
    ///
    /// # Errors
    ///
    /// - [`WalError::Io`] if the read fails.
    /// - [`WalError::Corruption`] if the record no longer reads back intact.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// assert!(wal.last()?.is_none());
    ///
    /// wal.append(b"one")?;
    /// let two = wal.append(b"two")?;
    ///
    /// let last = wal.last()?.expect("the log has records");
    /// assert_eq!(last.lsn(), two);
    /// assert_eq!(last.data(), b"two");
    /// # Ok(())
    /// # }
    /// ```
    pub fn last(&self) -> Result<Option<Record>> {
        let Some(start) = self.commit.last() else {
            return Ok(None);
        };
        // A dropped prefix is gone, and it can take the last record with it.
        if start < self.head.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.record_at(start).map(|(record, _)| Some(record))
    }

    /// The end of the intact record at `start`.
    ///
    /// # Errors
    ///
    /// [`WalError::Corruption`] if no intact record starts at `start`.
    fn record_end(&self, start: u64) -> Result<u64> {
        self.record_at(start).map(|(_, end)| end)
    }

    /// The intact record at `start`, and where it ends.
    ///
    /// # Errors
    ///
    /// [`WalError::Corruption`] if no intact record starts at `start`.
    fn record_at(&self, start: u64) -> Result<(Record, u64)> {
        let mut header = [0u8; HEADER_LEN];
        if self.store.read_at(start, &mut header)? < HEADER_LEN {
            return Err(WalError::corruption(start, "no record at this LSN"));
        }
        let parsed = record::parse_header(&header);
        if parsed.len > self.max_record_size {
            return Err(WalError::corruption(start, "no valid record at this LSN"));
        }
        let payload_start = start
            .checked_add(HEADER_LEN as u64)
            .ok_or_else(|| WalError::corruption(start, "record offset overflow"))?;
        let end = payload_start
            .checked_add(u64::from(parsed.len))
            .ok_or_else(|| WalError::corruption(start, "record offset overflow"))?;
        if end > self.store.len()? {
            return Err(WalError::corruption(start, "incomplete record at this LSN"));
        }
        let mut payload = vec![0u8; parsed.len as usize];
        if self.store.read_at(payload_start, &mut payload)? < payload.len() {
            return Err(WalError::corruption(start, "incomplete record at this LSN"));
        }
        if !record::verify(&header, &payload, parsed.crc) {
            return Err(WalError::corruption(start, "no valid record at this LSN"));
        }
        let record = Record {
            lsn: Lsn::new(start),
            data: payload,
        };
        Ok((record, end))
    }

    /// Drop the records before the one at `lsn`, keeping the log from there on,
    /// and return the new head [`Lsn`] — the lowest record still present.
    ///
    /// This is prefix compaction: once a consumer has durably applied (and
    /// flushed elsewhere) everything up to a checkpoint, the old records can be
    /// reclaimed. Offsets are preserved — surviving records keep their LSNs — so
    /// [`iter`](Wal::iter) and [`iter_from`](Wal::iter_from) continue to work.
    ///
    /// Reading resumes at exactly `lsn` — the returned head is `lsn` itself
    /// (clamped so it never moves backward or past the end). *Reclamation*,
    /// though, is at the backend's granularity: a segmented log
    /// ([`Wal::open_segmented`](Wal::open_segmented)) deletes whole leading segment
    /// files below the one that holds `lsn`, so a little space just before `lsn` —
    /// back to its segment boundary — is kept rather than reclaimed, and the
    /// segment with the most recent records is never dropped. A single-file log
    /// cannot reclaim a prefix without moving the surviving bytes (which would
    /// change their LSNs), so it is left unchanged and the returned head is
    /// `Lsn(0)`.
    ///
    /// The head is durable when the call returns. The records at and after it
    /// are as durable as the last [`sync`](Wal::sync), no more. If a crash
    /// takes all of them, the log opens empty at its head: [`len`](Wal::len)
    /// is the head, and the next record gets that LSN, never one below it.
    ///
    /// # Exclusive access
    ///
    /// Like [`truncate_after`](Wal::truncate_after), this must **not** run
    /// concurrently with [`append`](Wal::append), [`sync`](Wal::sync),
    /// [`iter`](Wal::iter), or another truncation: it removes files a reader could
    /// be holding open. Quiesce other users first.
    ///
    /// # Errors
    ///
    /// - [`WalError::Corruption`] if no intact record starts at `lsn` (and
    ///   `lsn` is neither below the current head nor at the end of the log):
    ///   the head is a record boundary, and a wrong one would make the next
    ///   open read the log from a place that is not a record.
    /// - [`WalError::Io`] if the removal fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::Wal;
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// // 32-byte segments so a handful of records spans several files.
    /// let wal = Wal::open_segmented(dir.path(), 32)?;
    /// for i in 0..10 {
    ///     let _ = wal.append(format!("record {i}").as_bytes())?;
    /// }
    /// let checkpoint = wal.append(b"checkpoint")?;
    /// wal.sync()?;
    ///
    /// // Reclaim everything before the checkpoint's segment.
    /// let head = wal.truncate_before(checkpoint)?;
    /// assert!(head <= checkpoint);
    /// // Iteration now starts at (or before) the checkpoint, never at 0.
    /// assert!(wal.iter()?.next().unwrap()?.lsn() >= head);
    /// # Ok(())
    /// # }
    /// ```
    pub fn truncate_before(&self, lsn: Lsn) -> Result<Lsn> {
        let at = lsn.get();
        if at > self.head.load(Ordering::Acquire) && at < self.store.len()? {
            let _ = self.record_end(at)?;
        }
        let new_head = self.store.truncate_before(at)?;
        if self.head.swap(new_head, Ordering::AcqRel) != new_head {
            // Files may be gone whose removal no record is waiting to flush.
            self.commit.note_unflushed();
        }
        Ok(Lsn::new(new_head))
    }

    /// The logical size of the log in bytes, including record framing.
    ///
    /// This is the offset at which the next append will land. It counts bytes
    /// that have been reserved, which under heavy concurrency may include a
    /// record another thread is still writing.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.tail.0.load(Ordering::Acquire)
    }

    /// Whether the log holds no records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Frame `record` into a reused buffer and write it at `start`.
    fn frame_and_write(&self, start: u64, record: &[u8]) -> Result<()> {
        with_frame_buffer(|buf| {
            record::encode(buf, record);
            self.store.write_at(start, buf)
        })
    }

    /// Crate-internal access to the backing store, for tests that need to read,
    /// corrupt, or extend the on-disk image directly.
    #[cfg(test)]
    pub(crate) fn store(&self) -> &S {
        &self.store
    }
}

/// Frame a record using a reused thread-local buffer, so steady-state appends do
/// not allocate. Under loom a fresh buffer is used, since the model checker does
/// not need (and does not instrument) the thread-local.
#[cfg(not(loom))]
fn with_frame_buffer<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    thread_local! {
        static FRAME: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }
    FRAME.with(|cell| f(&mut cell.borrow_mut()))
}

#[cfg(loom)]
fn with_frame_buffer<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let mut buf = Vec::new();
    f(&mut buf)
}

/// Why the open scan stopped before the end of the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The frame there is incomplete: a write cut short.
    Torn,
    /// Its length is above `max_record_size`.
    Oversized,
    /// A whole frame whose checksum does not match.
    Damaged,
}

/// A reserved byte range not yet written: poisoned when dropped unless
/// [`disarm`](Self::disarm)ed, so a panicking write cannot wedge later syncs.
struct Reserved<'a> {
    commit: &'a Commit,
    start: u64,
    armed: bool,
}

impl Reserved<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.commit.mark_failed(self.start);
        }
    }
}

/// What the open scan recovered.
#[derive(Debug, Clone, Copy)]
struct Recovered {
    /// End offset of the last intact record: where the next append lands.
    end: u64,
    /// Where that record starts, if the scan found one.
    last: Option<u64>,
    /// Bytes cut from the store past `end`.
    cut: u64,
}

/// Scan a store from the head, returning the end offset of the last intact
/// record and cutting whatever follows it, as `config`'s [`OpenPolicy`] allows.
///
/// Under [`OpenPolicy::Strict`] a cut is made only when nothing intact follows
/// the damage; otherwise the store is left untouched and the damaged record's
/// offset is returned as [`WalError::Corruption`].
fn recover<S: WalStore>(store: &S, config: &WalConfig, head: u64) -> Result<Recovered> {
    let max_record_size = config.max_record_size();
    let physical = store.len()?;
    // Scan from the head: a log whose prefix was dropped no longer starts at 0.
    let mut offset: u64 = head;
    let mut last = None;
    let mut header = [0u8; HEADER_LEN];
    // One reused payload buffer for the whole scan: only the checksum needs the
    // bytes, so the buffer is refilled per record rather than reallocated.
    let mut payload = Vec::new();

    // How the scan stopped: an incomplete frame, or a last one whose bytes did
    // not all arrive, is a torn write.
    let mut stop = Stop::Torn;
    while offset < physical {
        if store.read_at(offset, &mut header)? < HEADER_LEN {
            break; // incomplete header: torn tail
        }
        // Zeros are bytes the file system never wrote (it may extend a file
        // before its data reaches the disk): a torn tail, not damage.
        if header == [0u8; HEADER_LEN] {
            break;
        }
        let parsed = record::parse_header(&header);
        if parsed.len > max_record_size {
            stop = Stop::Oversized;
            break;
        }

        let payload_start = match offset.checked_add(HEADER_LEN as u64) {
            Some(start) => start,
            None => break,
        };
        // A length the store cannot back is a torn tail: checked before any
        // buffer is sized from it.
        if payload_start.saturating_add(u64::from(parsed.len)) > physical {
            break;
        }
        let len = parsed.len as usize;
        payload.clear();
        payload.resize(len, 0);
        if store.read_at(payload_start, &mut payload)? < len {
            break; // incomplete payload: torn tail
        }
        if !record::verify(&header, &payload, parsed.crc) {
            // A frame that ends where the store ends is the last write, cut
            // short: the length of a file can reach the disk before all of
            // its bytes do. Not so below the store's mark, where everything
            // is known to have been on the disk.
            let end = payload_start.saturating_add(u64::from(parsed.len));
            if end < physical || end <= store.synced_to()? {
                stop = Stop::Damaged;
            }
            break;
        }

        let start = offset;
        offset = match payload_start.checked_add(u64::from(parsed.len)) {
            Some(end) => end,
            None => break,
        };
        last = Some(start);
    }

    // Below its mark the log was on the disk. Damage there is not a write cut
    // short, and neither is a log that ends there: acknowledged records may be
    // gone, so refuse both. Past an exact mark nothing was acknowledged, so
    // whatever the scan stopped at can go, with everything behind it. Without
    // an exact mark the log is taken as under `Strict`.
    let mut past_the_mark = false;
    if config.open_policy() == OpenPolicy::CutUnsynced {
        let mark = store.synced_mark()?;
        if let SyncedMark::AtLeast(synced) | SyncedMark::Exact(synced) = mark {
            if offset < synced {
                return Err(WalError::corruption(
                    offset,
                    if offset < physical {
                        "a record that had reached the disk is damaged"
                    } else {
                        "the log ends before records that had reached the disk"
                    },
                ));
            }
        }
        past_the_mark = matches!(mark, SyncedMark::Exact(_));
    }
    let strict = config.open_policy() != OpenPolicy::TruncateTail;

    if offset < physical {
        // An intact record longer than `max_record_size` (a log written with
        // a higher limit) is never cut as if it were damage.
        if stop == Stop::Oversized
            && (!strict || past_the_mark)
            && strict::classify(store, max_record_size, offset, physical)? == Tail::Oversized
        {
            return Err(WalError::corruption(
                offset,
                "an intact record is longer than max_record_size",
            ));
        }
        // Nothing at the head verifies, and what is there is neither a write
        // cut short nor several of them: an intact record or no record at all
        // behind it, or a frame the store knows was on the disk, or a length
        // past the limit. This is not a log, or one damaged from its first
        // record. Cutting would empty it, so refuse under every policy (after
        // the strict checks below, which say more when they apply).
        let refuse_at_head = offset == head
            && match stop {
                Stop::Torn => false,
                Stop::Oversized => true,
                Stop::Damaged => !strict::torn_group(store, max_record_size, head, physical)?,
            };
        let not_a_log = || {
            WalError::corruption(
                offset,
                "nothing at the start of the log verifies: not a log, or one damaged from its first record",
            )
        };
        if refuse_at_head && !strict {
            return Err(not_a_log());
        }
        if strict && !past_the_mark {
            match strict::classify(store, max_record_size, offset, physical)? {
                Tail::Torn => {}
                Tail::IntactAfter => {
                    return Err(WalError::corruption(
                        offset,
                        "intact data follows a damaged record",
                    ));
                }
                Tail::Unreadable => {
                    return Err(WalError::corruption(
                        offset,
                        "the log cannot be read to its end after a damaged record",
                    ));
                }
                Tail::Oversized => {
                    return Err(WalError::corruption(
                        offset,
                        "an intact record is longer than max_record_size",
                    ));
                }
            }
            if refuse_at_head {
                return Err(not_a_log());
            }
        }
        store.truncate(offset)?;
    }
    Ok(Recovered {
        end: offset,
        last,
        cut: physical.saturating_sub(offset),
    })
}

/// Make what the open scan found durable before the log says it is.
///
/// The scan read the store, and a store over buffered files reads through a
/// cache. A record can be in the cache and not on the disk: appended by a
/// process that stopped before it synced, or left behind by a flush that
/// failed, after which the operating system may mark the pages clean and
/// keep serving them. A flush alone does not help in that second case, since
/// it has nothing to write. So every record the store cannot vouch for
/// ([`WalStore::synced_to`]) is written again, as it was read, and then
/// flushed. Either the bytes reach the disk, or the flush fails and so does
/// the open.
///
/// With `exact` the mark is written whatever the store believes it holds, and
/// its name is flushed, before anything can be appended past it: a log cut
/// short in its very first group has a mark to be cut by.
fn settle<S: WalStore>(store: &S, head: u64, end: u64, exact: bool) -> Result<()> {
    let from = store.synced_to()?.max(head);
    if from < end {
        write_again(store, from, end)?;
        store.sync()?;
    }
    // Everything up to `end` is durable now. This also brings down a mark
    // left above the end of the log.
    if exact {
        store.mark_synced_exactly(end)?;
        return store.sync();
    }
    store.mark_synced(end)
}

/// Write the bytes in `from..to` again, unchanged.
fn write_again<S: WalStore>(store: &S, from: u64, to: u64) -> Result<()> {
    const CHUNK: u64 = 1024 * 1024;
    let mut buf = vec![0u8; (to - from).min(CHUNK) as usize];
    let mut at = from;
    while at < to {
        let want = (to - at).min(CHUNK) as usize;
        if store.read_at(at, &mut buf[..want])? < want {
            return Err(WalError::io(
                "reading the log back at open",
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the log ended before its last record",
                ),
            ));
        }
        store.write_at(at, &buf[..want])?;
        at += want as u64;
    }
    #[cfg(all(test, not(loom)))]
    rewrites::note(from, to);
    Ok(())
}

/// The ranges an open wrote again on this thread, for the tests.
#[cfg(all(test, not(loom)))]
pub(crate) mod rewrites {
    use std::cell::RefCell;

    thread_local! {
        static RANGES: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(from: u64, to: u64) {
        RANGES.with(|ranges| ranges.borrow_mut().push((from, to)));
    }

    /// The ranges noted on this thread since the last call.
    pub(crate) fn take() -> Vec<(u64, u64)> {
        RANGES.with(|ranges| std::mem::take(&mut *ranges.borrow_mut()))
    }
}

impl<S: WalStore> fmt::Debug for Wal<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wal")
            .field("len", &self.tail.0.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// One record read back during iteration: its [`Lsn`] and its payload bytes.
///
/// Yielded by [`Wal::iter`]. The payload is owned (a fresh `Vec` per record);
/// take it without copying via [`into_data`](Record::into_data), or borrow it
/// via [`data`](Record::data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    lsn: Lsn,
    data: Vec<u8>,
}

impl Record {
    /// The sequence number this record was assigned — its byte offset in the log.
    pub fn lsn(&self) -> Lsn {
        self.lsn
    }

    /// The record's payload bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// The payload length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the record's payload is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Consume the record and take ownership of its payload without copying.
    #[must_use]
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Decode the record's payload into a typed value via `pack-io`.
    ///
    /// The mirror of [`Wal::append_typed`]. Available with the `pack-io` feature.
    ///
    /// # Untrusted bytes
    ///
    /// `pack-io` 1.0's decoder is not bounded on hostile input: a five-byte
    /// record can make it allocate 1 GiB. A record's CRC32C catches
    /// damage, not a log written by someone else. Decode only logs this
    /// program wrote; for any other, use [`unpack`](Record::unpack) (feature
    /// `pack-io-2`), which reads the same records with bounded allocation and
    /// nesting.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Encoding`] if the bytes do not deserialise into `T` —
    /// for example reading a record written as a different type.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// use wal_db::pack_io::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize, PartialEq, Debug)]
    /// struct Event {
    ///     id: u64,
    ///     name: String,
    /// }
    ///
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append_typed(&Event { id: 7, name: "boot".into() })?;
    ///
    /// let record = wal.iter()?.next().unwrap()?;
    /// let event: Event = record.decode()?;
    /// assert_eq!(event, Event { id: 7, name: "boot".into() });
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "pack-io")]
    pub fn decode<T: pack_io::Deserialize>(&self) -> Result<T> {
        pack_io::decode(&self.data).map_err(WalError::encoding)
    }

    /// Decode the record's payload with `pack-io` 2, under its default
    /// limits: no allocation the input cannot back, at most 1 GiB for one
    /// value, and at most 128 levels of nested types.
    ///
    /// The mirror of [`Wal::append_pack`]. It also reads records written by
    /// [`Wal::append_typed`]: the same values decode from the same bytes. A
    /// record nested deeper than 128 levels is refused; read it with
    /// [`unpack_with`](Record::unpack_with) and a higher
    /// [`max_depth`](pack_io2::Config::max_depth). Available with the
    /// `pack-io-2` feature.
    ///
    /// # Errors
    ///
    /// [`WalError::Encoding`] if the bytes do not decode into `T` within the
    /// limits.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{MemStore, Wal};
    /// use wal_db::pack_io2::{Deserialize, Serialize};
    ///
    /// #[derive(Serialize, Deserialize, PartialEq, Debug)]
    /// #[pack_io(crate = "wal_db::pack_io2")]
    /// struct Event {
    ///     id: u64,
    ///     name: String,
    /// }
    ///
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// let wal = Wal::with_store(MemStore::new())?;
    /// wal.append_pack(&Event { id: 7, name: "boot".into() })?;
    /// let event: Event = wal.iter()?.next().unwrap()?.unpack()?;
    /// assert_eq!(event, Event { id: 7, name: "boot".into() });
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "pack-io-2")]
    pub fn unpack<T: pack_io2::Deserialize>(&self) -> Result<T> {
        pack_io2::decode(&self.data).map_err(WalError::encoding)
    }

    /// [`unpack`](Record::unpack) under the limits of `config`: raise
    /// [`max_depth`](pack_io2::Config::max_depth) to read an old record
    /// nested more than 128 levels deep, or lower the limits for bytes from
    /// a less trusted source. Available with the `pack-io-2` feature.
    ///
    /// # Errors
    ///
    /// [`WalError::Encoding`] if `config` is invalid or the bytes do not
    /// decode into `T` within its limits.
    #[cfg(feature = "pack-io-2")]
    pub fn unpack_with<T: pack_io2::Deserialize>(&self, config: pack_io2::Config) -> Result<T> {
        pack_io2::decode_with_config(&self.data, config).map_err(WalError::encoding)
    }
}

/// The outcome of reading one record-sized chunk at the iterator's cursor.
enum Step {
    /// A valid record, plus the offset just past it.
    Record(Record, u64),
    /// A damaged record. `skip_to` is the offset of the next record if its
    /// extent is known (length and payload present, only the checksum failed),
    /// or `None` if the damage makes the next record's position unknowable.
    Damaged(WalError, Option<u64>),
    /// A clean end: a short read, meaning the log stops here (a torn tail).
    End,
}

/// The iterator returned by [`Wal::iter`].
///
/// Walks the records fully written when it was created, yielding
/// `Result<`[`Record`]`>`. Behaviour at a damaged record follows the configured
/// [`RecoveryPolicy`]: by default the iterator yields the damage once and stops;
/// under [`RecoveryPolicy::SkipBadRecords`] it yields the damage and continues
/// past it when the next record's position is still recoverable.
pub struct WalIter<'a, S: WalStore = FileStore> {
    wal: &'a Wal<S>,
    offset: u64,
    end: u64,
    done: bool,
    policy: RecoveryPolicy,
}

impl<S: WalStore> WalIter<'_, S> {
    /// Read and classify the record at the current offset, without advancing.
    fn step(&self) -> Result<Step> {
        let mut header = [0u8; HEADER_LEN];
        if self.wal.store.read_at(self.offset, &mut header)? < HEADER_LEN {
            return Ok(Step::End);
        }
        let parsed = record::parse_header(&header);
        if parsed.len > self.wal.max_record_size {
            // The length is implausible, so the next record's position is
            // unknowable — there is nothing to skip to.
            return Ok(Step::Damaged(
                WalError::corruption(self.offset, "record length exceeds the maximum"),
                None,
            ));
        }

        let payload_start = self
            .offset
            .checked_add(HEADER_LEN as u64)
            .ok_or_else(|| WalError::corruption(self.offset, "record offset overflow"))?;
        let mut payload = vec![0u8; parsed.len as usize];
        if self.wal.store.read_at(payload_start, &mut payload)? < payload.len() {
            return Ok(Step::End);
        }
        let next = payload_start
            .checked_add(u64::from(parsed.len))
            .ok_or_else(|| WalError::corruption(self.offset, "record offset overflow"))?;

        if !record::verify(&header, &payload, parsed.crc) {
            // The length and payload are present, so we know where the next
            // record starts even though this one is corrupt.
            return Ok(Step::Damaged(
                WalError::corruption(self.offset, "checksum mismatch"),
                Some(next),
            ));
        }

        Ok(Step::Record(
            Record {
                lsn: Lsn::new(self.offset),
                data: payload,
            },
            next,
        ))
    }
}

impl<S: WalStore> Iterator for WalIter<'_, S> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.offset >= self.end {
            return None;
        }
        match self.step() {
            Ok(Step::Record(record, next)) => {
                self.offset = next;
                Some(Ok(record))
            }
            // Skip-bad-records, and the next record is locatable: surface the
            // damage but continue from past it on the next call.
            Ok(Step::Damaged(error, Some(next)))
                if self.policy == RecoveryPolicy::SkipBadRecords =>
            {
                self.offset = next;
                Some(Err(error))
            }
            // Stop-at-first-error, or damage that makes the next position
            // unknowable: surface the damage and end.
            Ok(Step::Damaged(error, _)) => {
                self.done = true;
                Some(Err(error))
            }
            Ok(Step::End) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl<S: WalStore> fmt::Debug for WalIter<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalIter")
            .field("offset", &self.offset)
            .field("end", &self.end)
            .field("done", &self.done)
            .finish()
    }
}

#[cfg(all(test, not(loom)))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_must_use,
    unused_results
)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;
    use crate::store::{MemStore, dir_flushes};

    fn drain(wal: &Wal<MemStore>) -> Vec<Vec<u8>> {
        wal.iter()
            .unwrap()
            .map(|r| r.unwrap().into_data())
            .collect()
    }

    fn corrupt_byte(store: &MemStore, offset: u64) {
        let mut byte = [0u8; 1];
        store.read_at(offset, &mut byte).unwrap();
        byte[0] ^= 0xFF;
        store.write_at(offset, &byte).unwrap();
    }

    #[test]
    fn test_stop_at_first_error_stops_at_corruption() {
        let wal = Wal::with_store(MemStore::new()).unwrap(); // default policy
        wal.append(b"first").unwrap();
        let second = wal.append(b"second").unwrap();
        wal.append(b"third").unwrap();
        corrupt_byte(wal.store(), second.get() + HEADER_LEN as u64);

        let items: Vec<_> = wal.iter().unwrap().collect();
        assert_eq!(items.len(), 2); // first ok, second damaged, then stop
        assert_eq!(items[0].as_ref().unwrap().data(), b"first");
        assert!(matches!(items[1], Err(WalError::Corruption { .. })));
    }

    #[test]
    fn test_skip_bad_records_continues_past_corruption() {
        let config = WalConfig::new().with_recovery_policy(RecoveryPolicy::SkipBadRecords);
        let wal = Wal::with_store_and_config(MemStore::new(), config).unwrap();
        wal.append(b"first").unwrap();
        let second = wal.append(b"second").unwrap();
        wal.append(b"third").unwrap();
        // Corrupt the payload only; the length prefix stays intact, so the
        // record is skippable.
        corrupt_byte(wal.store(), second.get() + HEADER_LEN as u64);

        let items: Vec<_> = wal.iter().unwrap().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].as_ref().unwrap().data(), b"first");
        assert!(matches!(items[1], Err(WalError::Corruption { .. })));
        assert_eq!(items[2].as_ref().unwrap().data(), b"third");
    }

    #[test]
    fn test_skip_bad_records_still_stops_on_unreadable_length() {
        let config = WalConfig::new()
            .with_max_record_size(16)
            .with_recovery_policy(RecoveryPolicy::SkipBadRecords);
        let wal = Wal::with_store_and_config(MemStore::new(), config).unwrap();
        wal.append(b"ok").unwrap();
        let second = wal.append(b"victim").unwrap();
        // Corrupt the length field to an implausible value: the next record's
        // position becomes unknowable, so even skip-mode must stop.
        corrupt_byte(wal.store(), second.get() + 4); // LEN_OFFSET within the header

        let items: Vec<_> = wal.iter().unwrap().collect();
        assert_eq!(items.len(), 2); // first ok, then a damaged stop
        assert_eq!(items[0].as_ref().unwrap().data(), b"ok");
        assert!(matches!(items[1], Err(WalError::Corruption { .. })));
    }

    #[cfg(feature = "pack-io")]
    #[test]
    fn test_typed_record_roundtrip() {
        use pack_io::{Deserialize, Serialize};

        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Entry {
            id: u64,
            label: String,
        }

        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append_typed(&Entry {
            id: 9,
            label: "nine".into(),
        })
        .unwrap();
        wal.append_typed(&Entry {
            id: 10,
            label: "ten".into(),
        })
        .unwrap();

        let decoded: Vec<Entry> = wal
            .iter()
            .unwrap()
            .map(|r| r.unwrap().decode().unwrap())
            .collect();
        assert_eq!(
            decoded[0],
            Entry {
                id: 9,
                label: "nine".into()
            }
        );
        assert_eq!(
            decoded[1],
            Entry {
                id: 10,
                label: "ten".into()
            }
        );
    }

    #[cfg(feature = "pack-io")]
    #[test]
    fn test_typed_decode_wrong_type_errors() {
        use pack_io::{Deserialize, Serialize};

        #[derive(Serialize)]
        struct Big {
            a: u64,
            b: u64,
            c: u64,
        }
        #[derive(Deserialize)]
        struct Small {
            _a: u8,
        }

        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append_typed(&Big { a: 1, b: 2, c: 3 }).unwrap();
        let record = wal.iter().unwrap().next().unwrap().unwrap();
        // Decoding 24 bytes as a 1-byte type leaves trailing bytes -> error.
        let result: Result<Small> = record.decode();
        assert!(matches!(result, Err(WalError::Encoding { .. })));
    }

    #[test]
    fn test_append_assigns_byte_offset_lsns() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        let a = wal.append(b"abc").unwrap(); // 8 header + 3 = 11 bytes
        let b = wal.append(b"de").unwrap();
        assert_eq!(a.get(), 0);
        assert_eq!(b.get(), 11);
    }

    #[test]
    fn test_iter_reads_back_all_records_in_order() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"one").unwrap();
        wal.append(b"two").unwrap();
        wal.append(b"three").unwrap();
        assert_eq!(
            drain(&wal),
            vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
        );
    }

    #[test]
    fn test_empty_log_iterates_to_nothing() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        assert!(wal.is_empty());
        assert_eq!(drain(&wal).len(), 0);
    }

    #[test]
    fn test_empty_record_roundtrips() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"").unwrap();
        assert_eq!(drain(&wal), vec![Vec::<u8>::new()]);
    }

    #[test]
    fn test_record_too_large_is_rejected() {
        let config = WalConfig::new().with_max_record_size(4);
        let wal = Wal::with_store_and_config(MemStore::new(), config).unwrap();
        wal.append(b"ok").unwrap();
        let err = wal.append(b"too long").unwrap_err();
        assert!(matches!(err, WalError::RecordTooLarge { len: 8, max: 4 }));
        // The rejected append did not advance the log.
        assert_eq!(drain(&wal), vec![b"ok".to_vec()]);
    }

    #[test]
    fn test_reopen_recovers_records() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"first").unwrap();
        wal.append(b"second").unwrap();
        wal.sync().unwrap();
        let image = wal.store().snapshot();

        let reopened = Wal::with_store(MemStore::from_bytes(image)).unwrap();
        assert_eq!(
            drain(&reopened),
            vec![b"first".to_vec(), b"second".to_vec()]
        );
        // The next append continues at the recovered end: two records of
        // (8 + 5) and (8 + 6) bytes leave the tail at 27.
        assert_eq!(reopened.append(b"third").unwrap().get(), 27);
    }

    #[test]
    fn test_recovery_truncates_torn_tail() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"good record").unwrap();
        let clean_len = wal.len();
        // Append raw garbage directly to the store: a torn tail.
        wal.store().write_at(clean_len, &[0xAB; 5]).unwrap();

        let reopened = Wal::with_store(MemStore::from_bytes(wal.store().snapshot())).unwrap();
        assert_eq!(drain(&reopened), vec![b"good record".to_vec()]);
        assert_eq!(reopened.len(), clean_len);
    }

    #[test]
    fn test_corrupt_record_surfaces_error_then_stops() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"intact").unwrap();
        let second = wal.append(b"victim").unwrap();
        // Flip a byte inside the second record's payload (offset + header).
        let payload_offset = second.get() + HEADER_LEN as u64;
        let mut byte = [0u8; 1];
        wal.store().read_at(payload_offset, &mut byte).unwrap();
        byte[0] ^= 0xFF;
        wal.store().write_at(payload_offset, &byte).unwrap();

        let mut iter = wal.iter().unwrap();
        assert_eq!(iter.next().unwrap().unwrap().data(), b"intact");
        assert!(matches!(
            iter.next().unwrap(),
            Err(WalError::Corruption { .. })
        ));
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_append_and_sync_is_durable() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append_and_sync(b"committed").unwrap();
        assert_eq!(drain(&wal), vec![b"committed".to_vec()]);
    }

    #[test]
    fn test_iter_from_seeks_to_lsn() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"a").unwrap();
        let b = wal.append(b"b").unwrap();
        wal.append(b"c").unwrap();

        let got: Vec<Vec<u8>> = wal
            .iter_from(b)
            .unwrap()
            .map(|r| r.unwrap().into_data())
            .collect();
        assert_eq!(got, vec![b"b".to_vec(), b"c".to_vec()]);
    }

    #[test]
    fn test_iter_from_past_end_is_empty() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"a").unwrap();
        assert_eq!(wal.iter_from(Lsn::new(9_999)).unwrap().count(), 0);
    }

    #[test]
    fn test_truncate_after_drops_later_records() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"first").unwrap(); // [0, 13)
        let keep = wal.append(b"second").unwrap(); // [13, 27)
        wal.append(b"third").unwrap();
        wal.append(b"fourth").unwrap();

        wal.truncate_after(keep).unwrap();
        assert_eq!(drain(&wal), vec![b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(wal.len(), 27);

        // Appends resume immediately after the kept record.
        assert_eq!(wal.append(b"new").unwrap().get(), 27);
        assert_eq!(
            drain(&wal),
            vec![b"first".to_vec(), b"second".to_vec(), b"new".to_vec()]
        );
    }

    #[test]
    fn test_truncate_after_keeping_last_record_is_a_no_op() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"first").unwrap();
        let last = wal.append(b"second").unwrap();
        let before = wal.len();

        wal.truncate_after(last).unwrap();
        assert_eq!(wal.len(), before);
        assert_eq!(drain(&wal), vec![b"first".to_vec(), b"second".to_vec()]);
    }

    #[test]
    fn test_truncate_after_invalid_lsn_errors() {
        let config = WalConfig::new().with_max_record_size(64);
        let wal = Wal::with_store_and_config(MemStore::new(), config).unwrap();
        wal.append(b"only record").unwrap();
        // An LSN that does not land on a record boundary is rejected.
        let err = wal.truncate_after(Lsn::new(3)).unwrap_err();
        assert!(matches!(err, WalError::Corruption { .. }));
    }

    #[test]
    fn test_concurrent_appends_no_overlap_all_recovered() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 200;

        let wal = Arc::new(Wal::with_store(MemStore::new()).unwrap());
        let mut handles = Vec::new();
        for t in 0..THREADS {
            let wal = Arc::clone(&wal);
            handles.push(thread::spawn(move || {
                let mut lsns = Vec::with_capacity(PER_THREAD);
                for i in 0..PER_THREAD {
                    let payload = format!("t{t}-r{i}").into_bytes();
                    lsns.push(wal.append(&payload).unwrap().get());
                }
                lsns
            }));
        }
        let mut all_lsns = Vec::new();
        for h in handles {
            all_lsns.extend(h.join().unwrap());
        }
        wal.sync().unwrap();

        // Every LSN is distinct (no two records shared a byte range).
        let mut sorted = all_lsns.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), THREADS * PER_THREAD);

        // Recovery reads back exactly the records that were appended, in offset
        // order, with no gaps or corruption.
        let records = drain(&wal);
        assert_eq!(records.len(), THREADS * PER_THREAD);

        // Reopening from the raw image recovers the same set.
        let reopened = Wal::with_store(MemStore::from_bytes(wal.store().snapshot())).unwrap();
        assert_eq!(reopened.iter().unwrap().count(), THREADS * PER_THREAD);
    }

    #[test]
    fn test_concurrent_append_and_sync_all_durable() {
        const THREADS: usize = 8;

        let wal = Arc::new(Wal::with_store(MemStore::new()).unwrap());
        let mut handles = Vec::new();
        for t in 0..THREADS {
            let wal = Arc::clone(&wal);
            handles.push(thread::spawn(move || {
                for i in 0..50 {
                    wal.append_and_sync(format!("{t}:{i}").as_bytes()).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(drain(&wal).len(), THREADS * 50);
    }

    /// A store that vouches for its bytes up to a mark, as a store over
    /// buffered files does, and counts its flushes.
    #[derive(Default)]
    struct Buffered {
        inner: MemStore,
        mark: std::sync::atomic::AtomicU64,
        syncs: std::sync::atomic::AtomicU64,
        fail_sync: std::sync::atomic::AtomicBool,
    }

    impl WalStore for &Buffered {
        fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
            self.inner.write_at(offset, bytes)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn truncate(&self, len: u64) -> Result<()> {
            self.inner.truncate(len)
        }
        fn sync(&self) -> Result<()> {
            let _ = self.syncs.fetch_add(1, Ordering::SeqCst);
            if self.fail_sync.load(Ordering::SeqCst) {
                Err(WalError::io("flush", io::Error::other("injected")))
            } else {
                Ok(())
            }
        }
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
        fn synced_to(&self) -> Result<u64> {
            Ok(self.mark.load(Ordering::SeqCst))
        }
        fn mark_synced(&self, offset: u64) -> Result<()> {
            self.mark.store(offset, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Three records in `store`, appended and never synced. Returns their
    /// LSNs and the end of the log.
    fn three_unsynced(store: &Buffered) -> (Vec<u64>, u64) {
        let wal = Wal::with_store(store).unwrap();
        let lsns = [b"one".as_slice(), b"two", b"three"]
            .iter()
            .map(|record| wal.append(record).unwrap().get())
            .collect();
        let end = wal.len();
        drop(wal);
        store.mark.store(0, Ordering::SeqCst);
        store.syncs.store(0, Ordering::SeqCst);
        let _ = rewrites::take();
        (lsns, end)
    }

    #[test]
    fn test_an_open_writes_again_what_the_store_cannot_vouch_for() {
        let store = Buffered::default();
        let (lsns, end) = three_unsynced(&store);
        store.mark.store(lsns[1], Ordering::SeqCst);

        let wal = Wal::with_store(&store).unwrap();
        assert_eq!(rewrites::take(), [(lsns[1], end)]);
        assert_eq!(
            store.syncs.load(Ordering::SeqCst),
            1,
            "written, then flushed"
        );
        assert_eq!(store.mark.load(Ordering::SeqCst), end);
        assert_eq!(wal.iter().unwrap().count(), 3);

        // Nothing has changed since: the next open has nothing to do.
        drop(wal);
        let _ = Wal::with_store(&store).unwrap();
        assert!(rewrites::take().is_empty());
        assert_eq!(store.syncs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_an_open_with_no_mark_writes_the_whole_log_again() {
        let store = Buffered::default();
        let (_, end) = three_unsynced(&store);

        let _ = Wal::with_store(&store).unwrap();
        assert_eq!(rewrites::take(), [(0, end)]);
    }

    #[test]
    fn test_an_open_is_refused_when_its_flush_fails() {
        let store = Buffered::default();
        let (_, _) = three_unsynced(&store);
        store.fail_sync.store(true, Ordering::SeqCst);

        assert!(matches!(Wal::with_store(&store), Err(WalError::Io { .. })));
        assert_eq!(store.mark.load(Ordering::SeqCst), 0, "nothing was marked");
    }

    #[test]
    fn test_a_torn_tail_is_cut_and_not_written_again() {
        let store = Buffered::default();
        let (_, end) = three_unsynced(&store);
        store.inner.write_at(end, &[0xAB; 5]).unwrap();

        let wal = Wal::with_store(&store).unwrap();
        assert_eq!(wal.truncated_on_open(), 5);
        assert_eq!(rewrites::take(), [(0, end)]);
    }

    #[test]
    fn test_a_mark_past_the_end_of_the_log_is_brought_down() {
        let store = Buffered::default();
        let (_, end) = three_unsynced(&store);
        store.mark.store(end + 1000, Ordering::SeqCst);

        let _ = Wal::with_store(&store).unwrap();
        assert!(rewrites::take().is_empty());
        assert_eq!(store.mark.load(Ordering::SeqCst), end);
    }

    #[test]
    fn test_a_store_that_vouches_for_everything_is_left_alone() {
        let wal = Wal::with_store(MemStore::new()).unwrap();
        wal.append(b"record").unwrap();
        let image = wal.store().snapshot();
        let _ = rewrites::take();

        let _ = Wal::with_store(MemStore::from_bytes(image)).unwrap();
        assert!(rewrites::take().is_empty());
    }

    /// A store that counts the flushes it is asked for.
    #[derive(Default)]
    struct Counting {
        inner: MemStore,
        syncs: std::sync::atomic::AtomicUsize,
    }

    impl WalStore for Counting {
        fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
            self.inner.write_at(offset, bytes)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn truncate(&self, len: u64) -> Result<()> {
            self.inner.truncate(len)
        }
        fn sync(&self) -> Result<()> {
            let _ = self.syncs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
    }

    fn syncs(wal: &Wal<Counting>) -> usize {
        wal.store.syncs.load(Ordering::SeqCst)
    }

    /// The first sync of an open reaches the store even with nothing
    /// appended, an empty log included: the store may have left work for
    /// it. Once. After that a sync with nothing new does not reach the store.
    #[test]
    fn test_the_first_sync_of_an_open_reaches_the_store_with_nothing_appended() {
        let wal = Wal::with_store(Counting::default()).unwrap();
        assert_eq!(syncs(&wal), 0);
        wal.sync().unwrap();
        assert_eq!(syncs(&wal), 1);
        wal.sync().unwrap();
        wal.sync().unwrap();
        assert_eq!(syncs(&wal), 1, "nothing is left, so the store is not asked");

        let _ = wal.append(b"record").unwrap();
        wal.sync().unwrap();
        assert_eq!(syncs(&wal), 2);
        wal.sync().unwrap();
        assert_eq!(syncs(&wal), 2);
    }

    /// A sync that carried a record did the open's work too.
    #[test]
    fn test_a_sync_that_carried_a_record_leaves_nothing_for_one_that_does_not() {
        let wal = Wal::with_store(Counting::default()).unwrap();
        let _ = wal.append_and_sync(b"record").unwrap();
        assert_eq!(syncs(&wal), 1);
        wal.sync().unwrap();
        assert_eq!(syncs(&wal), 1);
    }

    /// Leave a segmented log at `path` that holds a record and whose next
    /// open has nothing to write again. Such an open flushes nothing but
    /// what it writes itself, and leaves both directory names to the first
    /// sync. (An open that does write records again flushes them, and the
    /// names with them, before it returns.)
    fn a_log_with_nothing_to_write_again(path: &Path) {
        {
            let wal = Wal::open_segmented(path, 1 << 16).unwrap();
            let _ = wal.append_and_sync(b"first").unwrap();
        }
        // This open writes the record again and marks the log synced to
        // its end.
        drop(Wal::open_segmented(path, 1 << 16).unwrap());
    }

    /// The directory names an open leaves to the first sync can be paid for
    /// before the first record: a sync with nothing appended flushes them,
    /// and the sync that carries the record then flushes no directory.
    #[test]
    fn test_a_sync_with_nothing_appended_flushes_the_names_the_open_left() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        a_log_with_nothing_to_write_again(&path);

        let wal = Wal::open_segmented(&path, 1 << 16).unwrap();
        drop(dir_flushes::take());
        wal.sync().unwrap();
        assert_eq!(
            dir_flushes::take(),
            [path.clone(), root.path().to_path_buf()]
        );
        wal.sync().unwrap();
        assert!(dir_flushes::take().is_empty(), "once");

        let _ = wal.append(b"second").unwrap();
        wal.sync().unwrap();
        assert!(dir_flushes::take().is_empty(), "paid for already");
    }

    /// The same for a log that is new: its directory's name is flushed by a
    /// sync with nothing appended. The first record then makes the first
    /// segment, whose name is the only one left to flush.
    #[test]
    fn test_a_new_segmented_log_can_be_synced_before_its_first_record() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        let wal = Wal::open_segmented(&path, 1 << 16).unwrap();
        drop(dir_flushes::take());

        wal.sync().unwrap();
        assert_eq!(
            dir_flushes::take(),
            [path.clone(), root.path().to_path_buf()]
        );

        let _ = wal.append_and_sync(b"first").unwrap();
        assert_eq!(dir_flushes::take(), [path]);
    }

    /// What 1.6.1 promised stays: without the early sync, the one that
    /// carries the first record of an open flushes both names itself.
    #[test]
    fn test_a_sync_that_carries_a_record_still_flushes_the_names() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        a_log_with_nothing_to_write_again(&path);

        let wal = Wal::open_segmented(&path, 1 << 16).unwrap();
        drop(dir_flushes::take());
        let _ = wal.append_and_sync(b"second").unwrap();
        assert_eq!(dir_flushes::take(), [path, root.path().to_path_buf()]);
    }

    /// A new single-file log: the file's name is flushed by a sync with
    /// nothing appended.
    #[test]
    fn test_a_new_single_file_log_can_be_synced_before_its_first_record() {
        let root = tempfile::tempdir().unwrap();
        let wal = Wal::open(root.path().join("log.wal")).unwrap();
        drop(dir_flushes::take());

        wal.sync().unwrap();
        assert_eq!(dir_flushes::take(), [root.path().to_path_buf()]);

        let _ = wal.append_and_sync(b"first").unwrap();
        assert!(dir_flushes::take().is_empty());
    }

    /// Dropping a prefix removes segment files. A sync with nothing
    /// appended flushes the removals; it does not wait for the next record.
    #[test]
    fn test_a_sync_after_a_dropped_prefix_flushes_the_removals() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        let wal = Wal::open_segmented(&path, 32).unwrap();
        for i in 0..10 {
            let _ = wal.append(format!("record {i}").as_bytes()).unwrap();
        }
        let checkpoint = wal.append(b"checkpoint").unwrap();
        wal.sync().unwrap();

        let head = wal.truncate_before(checkpoint).unwrap();
        assert!(head.get() > 0);
        drop(dir_flushes::take());

        wal.sync().unwrap();
        assert_eq!(dir_flushes::take(), [path]);
        wal.sync().unwrap();
        assert!(dir_flushes::take().is_empty(), "once");

        // A drop that moves nothing leaves nothing to flush.
        let _ = wal.truncate_before(checkpoint).unwrap();
        drop(dir_flushes::take());
        wal.sync().unwrap();
        assert!(dir_flushes::take().is_empty());
    }
}
