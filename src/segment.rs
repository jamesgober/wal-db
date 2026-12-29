//! Segmented file storage.
//!
//! A [`SegmentedStore`] presents one continuous byte address space — the same
//! flat space the log already uses, since an [`Lsn`](crate::Lsn) is a byte offset
//! — striped across fixed-size segment files on disk. A write or read that
//! crosses a segment boundary is split across the two files; a record may span
//! boundaries freely, exactly as PostgreSQL's WAL records span its 16 MiB
//! segments. Bounded segments keep recovery time bounded and let old, fully
//! superseded segments be archived or pruned.
//!
//! Because the address space stays contiguous, the log's append, recovery, and
//! iteration logic do not change at all: a [`Wal`](crate::Wal) over a
//! `SegmentedStore` behaves identically to one over a single file, only with the
//! bytes spread across `00000000000000000000.wal`, `00000000000000000001.wal`,
//! and so on inside a directory.

use std::{
    collections::HashMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crate::{
    disk::{self as fs, File, OpenOptions},
    error::{HEAD_MARKER_DROPPED, HEAD_MARKER_WIPED, Result, WalError},
    store::{
        SyncedMark, WalStore, durable_sync, flush_dir_if_dirty, parent_dir, pread_fill, pwrite_all,
        pwrite_zeros, sync_dir,
    },
};

/// The fixed width of a segment file name, in zero-padded decimal digits — wide
/// enough for any `u64` index and lexically sortable.
const NAME_DIGITS: usize = 20;
/// The segment file extension.
const NAME_EXT: &str = "wal";
/// Name of the file that records the log's head (its lowest surviving offset)
/// after a prefix has been dropped. Absent until the first `truncate_before`.
const HEAD_FILE: &str = "head";
/// The marker is written here and flushed, so a crash leaves the old marker
/// or the new one and never a torn one.
const HEAD_TMP_FILE: &str = "head.tmp";
/// The flushed marker is renamed here, a name that is free, and then over
/// [`HEAD_FILE`] (since 1.10). Where a rename over a file is two steps (NTFS
/// and FAT remove the old file first), a crash between them leaves the new
/// marker whole under this name and no [`HEAD_FILE`]; the next open puts it
/// in place.
const HEAD_NEXT_FILE: &str = "head.next";
/// Size of the head marker: an 8-byte offset plus a 4-byte CRC32C of it.
const HEAD_FILE_LEN: usize = 12;
/// Name of the file that records how far the log is known to be on stable
/// storage (since 1.6): the same 12 bytes as the head marker. It is a lower
/// bound, written in place and flushed. Readers before 1.6 ignore it. An
/// exact mark (since 1.9) is two markers, [`NOT_AN_END`] and then the offset.
const SYNCED_FILE: &str = "synced";
/// The first marker of an exact mark, the one a build from 1.6 to 1.8 reads.
/// It is true (the log's first byte is on the disk, or is written again with
/// the block it shares with the second), and it is never where a log ends,
/// since a frame is at least 8 bytes. Such a build writes the end of the log
/// over it at every open, before it appends anything, and what it leaves is
/// then no exact mark.
const NOT_AN_END: u64 = 1;
/// The `synced` file is filled with zeros up to this length when it gets its
/// first exact mark. NTFS keeps a file of a few hundred bytes in its own file
/// table, and a flush of one took twice as long as a flush of a file with a
/// cluster of its own. Nothing reads the zeros.
const SYNCED_FILE_LEN: usize = 4096;
/// Name of the file that records the segment size the log was written with
/// (since 1.4). Readers before 1.4 ignore it.
const META_FILE: &str = "meta";
/// Written here, flushed, renamed to [`META_NEXT_FILE`], and then over
/// [`META_FILE`].
const META_TMP_FILE: &str = "meta.tmp";
/// As [`HEAD_NEXT_FILE`], for the meta file (since 1.10).
const META_NEXT_FILE: &str = "meta.next";
/// The meta file's magic.
const META_MAGIC: &[u8; 8] = b"WALSEGSZ";
/// Size of the meta file: magic, the segment size as a u64, and a CRC32C of
/// both.
const META_FILE_LEN: usize = 8 + 8 + 4;
/// Written at offset 0 when secure delete wipes the start of segment 0, so
/// that a log whose head marker is later lost is refused at open rather than
/// read from 0, where recovery would find no record and cut the whole log.
const WIPED_START: [u8; 8] = *b"\xffWIPED\xff\xff";

/// A [`WalStore`] that stripes one flat byte space across fixed-size segment
/// files in a directory.
///
/// Open one with [`SegmentedStore::open`] and hand it to
/// [`Wal::with_store`](crate::Wal::with_store), or use the
/// [`Wal::open_segmented`](crate::Wal::open_segmented) convenience constructor.
/// Segments are created lazily as the log grows, and [`sync`](WalStore::sync)
/// flushes every segment written since the last sync, not the whole history.
///
/// The segment size is recorded in a `meta` file next to the segments; opening
/// with another size is refused rather than reading the bytes at the wrong
/// offsets.
///
/// A `synced` file next to them records how far the log is known to be on
/// stable storage. A log opened over the store writes again, and flushes,
/// only what lies past that mark (see [`WalStore::synced_to`]); the log moves
/// the mark up as syncs complete, and the store lowers it before it cuts the
/// log below it. Under [`OpenPolicy::CutUnsynced`](crate::OpenPolicy::CutUnsynced)
/// the mark moves at every sync.
///
/// # Examples
///
/// ```
/// use wal_db::{SegmentedStore, Wal};
///
/// # fn main() -> Result<(), wal_db::WalError> {
/// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
/// // 1 MiB segments. Records larger than a segment simply span several.
/// let store = SegmentedStore::open(dir.path(), 1024 * 1024)?;
/// let wal = Wal::with_store(store)?;
/// wal.append(b"spans nothing yet")?;
/// wal.sync()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct SegmentedStore {
    dir: PathBuf,
    segment_size: u64,
    segments: RwLock<HashMap<u64, Arc<Segment>>>,
    /// Highest byte offset ever written: the logical length.
    max_written: AtomicU64,
    /// Lowest offset still present — the start of the lowest segment that has not
    /// been dropped by `truncate_before`. Recovery scans from here.
    head: AtomicU64,
    /// A segment file was created or removed since the directory was last
    /// flushed. Set at open too: a sync must also cover names left unflushed by
    /// a process that stopped before flushing them.
    dir_dirty: AtomicBool,
    /// The log directory's own name lives in its parent, which the next sync
    /// has to flush. Set at every open, not only by the one that made the
    /// directory: that open may have failed, or its process stopped, before
    /// any sync, and a later open cannot tell.
    parent_dirty: AtomicBool,
    /// Dropped bytes are overwritten with zeros, and flushed, before their
    /// segment is removed or cut.
    secure_delete: bool,
    /// Under secure delete, the lowest offset that may still hold bytes of
    /// records below the head: everything under it is already zeros or gone.
    /// Starts at the lowest segment at open, so bytes left by a run without
    /// secure delete (or one that stopped part-way) are wiped too.
    wipe_from: AtomicU64,
    /// The offset below which every byte is known to be on stable storage:
    /// what the `synced` file holds, or 0 without one.
    synced: AtomicU64,
    /// The mark in the `synced` file is an exact one.
    exact: AtomicBool,
    /// A write of the mark failed, so the file may hold another mark than
    /// `synced` says.
    mark_unsure: AtomicBool,
    /// The mark the store was opened with.
    opened_with: SyncedMark,
    /// The `synced` file, kept open once an exact mark was written: such a
    /// mark is written at every sync.
    mark_file: Mutex<Option<File>>,
}

/// One open segment file and whether it holds bytes written since its last
/// flush.
#[derive(Debug)]
struct Segment {
    file: File,
    /// Set after every write to the segment; cleared by the sync that flushes
    /// it. A sync flushes every segment with the flag set, so bytes written
    /// late into an older segment (a record whose writer finished after a
    /// later one) are flushed by the sync that covers them.
    dirty: AtomicBool,
}

impl Segment {
    fn new(file: File, dirty: bool) -> Arc<Segment> {
        Arc::new(Segment {
            file,
            dirty: AtomicBool::new(dirty),
        })
    }
}

impl SegmentedStore {
    /// Open the segmented log in `dir`, creating the directory if needed, with
    /// segments of `segment_size` bytes.
    ///
    /// Existing segment files are picked up so the log can be recovered. The
    /// store does not validate record contents — that is
    /// [`Wal::open`](crate::Wal::open)'s recovery scan, which runs unchanged over
    /// the flat space. Every existing segment is flushed first: a process that
    /// stopped without syncing may have left bytes only in the page cache, and
    /// recovery must not trust what a power loss could still take away.
    ///
    /// Directories missing above `dir` are created, and the name of each one
    /// made is flushed here. The name of `dir` itself is flushed by the first
    /// [`sync`](WalStore::sync) of every open, whichever open made it.
    ///
    /// # Errors
    ///
    /// - [`WalError::Io`] if `segment_size` is zero, or if the directory or a
    ///   segment cannot be created, read, or flushed.
    /// - [`WalError::Corruption`] if the log was written with another segment
    ///   size, or if its first segments were dropped and the head marker that
    ///   says where it now starts is missing or damaged. Nothing is deleted.
    ///   The second has the named reason
    ///   [`CorruptReason::HeadMarkerMissing`](crate::CorruptReason::HeadMarkerMissing)
    ///   ([`WalError::corrupt_reason`]).
    ///
    /// A crash between the two renames of a head move, where a rename over a
    /// file is two steps, leaves the new marker as `head.next` and no `head`;
    /// the open puts it in place (since 1.10), unless a `head.tmp` is beside
    /// it, which only an older version leaves there. The same goes for
    /// `meta`.
    pub fn open(dir: impl AsRef<Path>, segment_size: u64) -> Result<Self> {
        if segment_size == 0 {
            return Err(WalError::io(
                "opening the segmented log",
                io::Error::other("segment size must be non-zero"),
            ));
        }
        let dir = dir.as_ref().to_path_buf();
        make_log_dir(&dir)?;
        // A crash between the two renames of a head or meta write, where a
        // rename over a file is two steps, left the new file under its
        // `.next` name only.
        put_next_in_place(
            &dir,
            [META_TMP_FILE, META_NEXT_FILE, META_FILE],
            "putting the meta file in place",
        )?;
        put_next_in_place(
            &dir,
            [HEAD_TMP_FILE, HEAD_NEXT_FILE, HEAD_FILE],
            "putting the head marker in place",
        )?;

        // Every segment, by index, with its file length.
        let mut found: Vec<(u64, u64)> = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|e| WalError::io("reading the log directory", e))? {
            let entry = entry.map_err(|e| WalError::io("reading the log directory", e))?;
            if let Some(index) = parse_segment_name(&entry.file_name()) {
                let len = entry
                    .metadata()
                    .map_err(|e| WalError::io("reading segment metadata", e))?
                    .len();
                found.push((index, len));
            }
        }
        found.sort_unstable();

        check_segment_size(&dir, segment_size, &found)?;

        // Where the segment files end.
        let files_end = match found.last() {
            Some(&(index, len)) => index.saturating_mul(segment_size).saturating_add(len),
            None => 0,
        };
        // The head is the exact record boundary recorded by the last prefix
        // truncation, or 0 for a log that has never had one. It is durable, so
        // recovery resumes from the same place after a crash.
        let lowest = found.first().map_or(0, |&(index, _)| index);
        let head = match read_head_file(&dir)? {
            // The marker is the head even when the files end before it. That
            // happens after a crash: the head was recorded durably, and the
            // records at and after it had not reached the disk, or were torn
            // and cut (which can remove the last segment). Moving the head
            // back to where the files end would hand out again the offsets
            // below it, and the marker, still on disk, would then hide the
            // records written there at the next open.
            Some(head) => head,
            // No marker (or a damaged one) and segment 0 wiped at its start:
            // records were dropped, and where the log now starts is lost.
            None if lowest == 0 && !found.is_empty() && starts_wiped(&dir)? => {
                return Err(WalError::corruption(0, HEAD_MARKER_WIPED));
            }
            // No marker (or a damaged one) and segment 0 still here: the whole
            // log is present and recovery reads it from the start.
            None if lowest == 0 => 0,
            None => {
                return Err(WalError::corruption(
                    lowest.saturating_mul(segment_size),
                    HEAD_MARKER_DROPPED,
                ));
            }
        };
        if !found.is_empty() && head / segment_size < lowest {
            return Err(WalError::corruption(
                head,
                "the segment holding the log's head is missing",
            ));
        }
        // A log never ends before its head. With the files ending short of
        // it the log is empty, and the next record is written at the head.
        let total_len = files_end.max(head);
        // How far the log is known to be on the disk. Without a mark, or
        // with a damaged one, nothing is.
        let opened_with = read_synced_file(&dir)?;
        let synced = match opened_with {
            SyncedMark::AtLeast(offset) | SyncedMark::Exact(offset) => offset,
            SyncedMark::None => 0,
        };

        // Flush every segment before recovery reads it, and keep the handles.
        let mut segments = HashMap::with_capacity(found.len());
        for &(index, _) in &found {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join(segment_name(index)))
                .map_err(|e| WalError::io("opening a log segment", e))?;
            durable_sync(&file).map_err(|e| WalError::io("flushing a log segment", e))?;
            let _ = segments.insert(index, Segment::new(file, false));
        }

        Ok(SegmentedStore {
            dir,
            segment_size,
            segments: RwLock::new(segments),
            max_written: AtomicU64::new(total_len),
            head: AtomicU64::new(head),
            dir_dirty: AtomicBool::new(true),
            parent_dirty: AtomicBool::new(true),
            secure_delete: false,
            wipe_from: AtomicU64::new(lowest.saturating_mul(segment_size)),
            synced: AtomicU64::new(synced),
            exact: AtomicBool::new(matches!(opened_with, SyncedMark::Exact(_))),
            mark_unsure: AtomicBool::new(false),
            opened_with,
            mark_file: Mutex::new(None),
        })
    }

    /// Overwrite dropped bytes with zeros, and flush them, before they are
    /// freed, so a removed or cut record does not stay readable in the
    /// blocks the file system frees. Off by default.
    ///
    /// Under it, [`truncate_before`](WalStore::truncate_before) zeros every
    /// byte below the new head: the segments it removes, and the start of
    /// the segment that holds the head. [`truncate`](WalStore::truncate),
    /// including the cut of a torn tail at open, zeros what it cuts. Each
    /// dropped byte is written once more and flushed, so the cost is about
    /// one extra write of the log's volume, paid by the call that drops it.
    /// An iterator still reading below the new head while the drop runs
    /// meets the zeros and returns [`WalError::Corruption`] there.
    ///
    /// On a file system that writes in place the old bytes are gone once the
    /// zeros are flushed. A copy-on-write file system, a disk that remaps
    /// blocks (SSD wear levelling), or a snapshot may still keep them.
    ///
    /// [`WalConfig::with_secure_delete`](crate::WalConfig::with_secure_delete)
    /// sets this for the store
    /// [`Wal::open_segmented_with`](crate::Wal::open_segmented_with) opens.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{SegmentedStore, Wal};
    ///
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// let store = SegmentedStore::open(dir.path(), 1024 * 1024)?.with_secure_delete(true);
    /// let wal = Wal::with_store(store)?;
    /// let _ = wal.append(b"dropped")?;
    /// let kept = wal.append(b"kept")?;
    /// wal.sync()?;
    /// // The bytes of the first record are zeros on disk after this.
    /// let _ = wal.truncate_before(kept)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_secure_delete(mut self, on: bool) -> Self {
        self.secure_delete = on;
        self
    }

    /// Overwrite bytes `from..to` of segment `index` (offsets within it)
    /// with zeros, never past the file's end, and flush them. A segment that
    /// is not there has nothing to wipe. With `mark`, a wipe of the start of
    /// segment 0 leaves [`WIPED_START`] there: records below the head were
    /// dropped, so the log must not be read from 0 if its marker is lost. A
    /// cut ([`truncate`](WalStore::truncate)) does not mark: a log cut back
    /// to 0 is empty, which recovery finds from the zeros.
    fn wipe_segment(&self, index: u64, from: u64, to: u64, mark: bool) -> Result<()> {
        let Some(segment) = self.segment_for_read(index)? else {
            return Ok(());
        };
        let end = segment
            .file
            .metadata()
            .map_err(|e| WalError::io("reading segment metadata", e))?
            .len()
            .min(to);
        if from >= end {
            return Ok(());
        }
        pwrite_zeros(&segment.file, from, end)
            .map_err(|e| WalError::io("wiping dropped log bytes", e))?;
        if mark && index == 0 && from == 0 && end >= WIPED_START.len() as u64 {
            pwrite_all(&segment.file, 0, &WIPED_START)
                .map_err(|e| WalError::io("wiping dropped log bytes", e))?;
        }
        durable_sync(&segment.file).map_err(|e| WalError::io("flushing wiped log bytes", e))?;
        #[cfg(test)]
        steps::note(steps::Step::Wiped(index, from, end));
        Ok(())
    }

    /// The directory holding the segment files.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The configured segment size in bytes.
    #[must_use]
    pub fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// Every segment written since its last flush, oldest first, whichever it
    /// is: a record whose writer finished late may have landed in an older one.
    fn unflushed(&self) -> Vec<(u64, Arc<Segment>)> {
        let mut segments: Vec<_> = self
            .read_map()
            .iter()
            .filter(|(_, segment)| segment.dirty.load(Ordering::Acquire))
            .map(|(&index, segment)| (index, Arc::clone(segment)))
            .collect();
        segments.sort_unstable_by_key(|&(index, _)| index);
        segments
    }

    fn read_map(&self) -> RwLockReadGuard<'_, HashMap<u64, Arc<Segment>>> {
        self.segments.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_map(&self) -> RwLockWriteGuard<'_, HashMap<u64, Arc<Segment>>> {
        self.segments
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Get segment `index`, creating the file if it does not exist yet.
    fn segment_for_write(&self, index: u64) -> Result<Arc<Segment>> {
        if let Some(segment) = self.read_map().get(&index) {
            return Ok(Arc::clone(segment));
        }
        let mut map = self.write_map();
        if let Some(segment) = map.get(&index) {
            return Ok(Arc::clone(segment));
        }
        let path = self.dir.join(segment_name(index));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| WalError::io("creating a log segment", e))?;
        // Set before the write that follows completes, so the sync covering it
        // flushes the new name. The append path pays one atomic store per
        // segment; the directory flush itself happens in `sync`.
        self.dir_dirty.store(true, Ordering::Release);
        let segment = Segment::new(file, false);
        let _ = map.insert(index, Arc::clone(&segment));
        Ok(segment)
    }

    /// Get segment `index` only if it already exists, without creating it.
    /// `None` means the log ends before this segment.
    fn segment_for_read(&self, index: u64) -> Result<Option<Arc<Segment>>> {
        if let Some(segment) = self.read_map().get(&index) {
            return Ok(Some(Arc::clone(segment)));
        }
        let path = self.dir.join(segment_name(index));
        match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => {
                let mut map = self.write_map();
                if let Some(existing) = map.get(&index) {
                    return Ok(Some(Arc::clone(existing)));
                }
                let segment = Segment::new(file, false);
                let _ = map.insert(index, Arc::clone(&segment));
                Ok(Some(segment))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(WalError::io("opening a log segment", error)),
        }
    }

    /// Remove segment `index`'s file and mark the directory for a flush.
    fn remove_segment(&self, index: u64) -> Result<()> {
        // Drop our handle before unlinking — Windows refuses to remove a
        // file that still has an open handle.
        let _ = self.write_map().remove(&index);
        fs::remove_file(self.dir.join(segment_name(index)))
            .map_err(|e| WalError::io("removing a truncated segment", e))?;
        self.dir_dirty.store(true, Ordering::Release);
        #[cfg(test)]
        steps::note(steps::Step::Removed(index));
        Ok(())
    }

    /// Durably record `head` so a later open resumes from the same boundary.
    ///
    /// The marker is checksummed (see [`marker`]): a corrupt marker must
    /// never make recovery skip live records.
    fn write_head_file(&self, head: u64) -> Result<()> {
        write_small_file(
            &self.dir,
            [HEAD_TMP_FILE, HEAD_NEXT_FILE, HEAD_FILE],
            &marker(head),
            "the head marker",
        )
    }

    /// Set the mark to `offset`, durably, unless the file is known to hold
    /// that mark already. An exact mark is always written: one found at open
    /// may have reached the cache and not the disk.
    fn set_mark(&self, offset: u64, exact: bool) -> Result<()> {
        if !exact
            && !self.exact.load(Ordering::Acquire)
            && !self.mark_unsure.load(Ordering::Acquire)
            && self.synced.load(Ordering::Acquire) == offset
        {
            return Ok(());
        }
        self.mark_unsure.store(true, Ordering::Release);
        self.write_synced_file(offset, exact)?;
        self.synced.store(offset, Ordering::Release);
        self.exact.store(exact, Ordering::Release);
        self.mark_unsure.store(false, Ordering::Release);
        Ok(())
    }

    /// Record, durably, that every byte below `offset` is on stable storage.
    ///
    /// Written in place and flushed, not through a rename: a mark that is
    /// lowered has to be on the disk before the cut it makes room for, and a
    /// rename is not durable on every platform when it returns. A write torn
    /// by a power loss fails the checksum and reads as no mark at all, which
    /// only makes the next open write the whole log again.
    ///
    /// An exact mark is written as one piece of 24 bytes at the start of the
    /// file, so inside one sector of the disk. The first one of an open brings
    /// the zeros up to [`SYNCED_FILE_LEN`] with it if they are not there.
    fn write_synced_file(&self, offset: u64, exact: bool) -> Result<()> {
        let what = "writing the synced mark";
        if exact {
            let mut bytes = [0u8; SYNCED_FILE_LEN];
            let mut len = 2 * HEAD_FILE_LEN;
            bytes[..HEAD_FILE_LEN].copy_from_slice(&marker(NOT_AN_END));
            bytes[HEAD_FILE_LEN..len].copy_from_slice(&marker(offset));
            let mut kept = self
                .mark_file
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let file = match kept.take() {
                Some(file) => file,
                None => {
                    let file = self.open_synced_file().map_err(|e| WalError::io(what, e))?;
                    let found = file.metadata().map_err(|e| WalError::io(what, e))?.len();
                    if found < SYNCED_FILE_LEN as u64 {
                        len = SYNCED_FILE_LEN;
                    }
                    file
                }
            };
            pwrite_all(&file, 0, &bytes[..len]).map_err(|e| WalError::io(what, e))?;
            #[cfg(test)]
            steps::fail_if_asked().map_err(|e| WalError::io(what, e))?;
            durable_sync(&file).map_err(|e| WalError::io(what, e))?;
            *kept = Some(file);
            return Ok(());
        }
        let file = self.open_synced_file().map_err(|e| WalError::io(what, e))?;
        pwrite_all(&file, 0, &marker(offset)).map_err(|e| WalError::io(what, e))?;
        #[cfg(test)]
        steps::fail_if_asked().map_err(|e| WalError::io(what, e))?;
        durable_sync(&file).map_err(|e| WalError::io(what, e))
    }

    /// Open the `synced` file, making it if it is not there. A new name is
    /// left to the next sync, which flushes the directory.
    fn open_synced_file(&self) -> io::Result<File> {
        let path = self.dir.join(SYNCED_FILE);
        if fs::metadata(&path).is_err() {
            self.dir_dirty.store(true, Ordering::Release);
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
    }
}

/// Make the log directory `dir` and any directory missing above it.
///
/// The names of the directories made on the way are flushed here, before
/// anything else can fail: the next open would find them in place and could
/// not tell that they were never flushed. The log directory's own name is
/// left to the first sync, at every open. Called by the open, and before it
/// by an open that takes the lock (which lives in the directory), so the
/// directories above are flushed by whichever call makes them.
pub(crate) fn make_log_dir(dir: &Path) -> Result<()> {
    let made_above = missing_above(dir);
    fs::create_dir_all(dir).map_err(|e| WalError::io("creating the log directory", e))?;
    for made in &made_above {
        sync_dir(&parent_dir(made))
            .map_err(|e| WalError::io("flushing a directory above the log", e))?;
    }
    Ok(())
}

/// The directories above `dir` that do not exist yet, outermost first: the
/// ones `create_dir_all(dir)` will make besides `dir` itself.
fn missing_above(dir: &Path) -> Vec<PathBuf> {
    let mut missing: Vec<PathBuf> = dir
        .ancestors()
        .skip(1)
        .take_while(|above| {
            !above.as_os_str().is_empty() && !fs::metadata(above).is_ok_and(|m| m.is_dir())
        })
        .map(Path::to_path_buf)
        .collect();
    missing.reverse();
    missing
}

/// A marker file's bytes: `[offset: u64][crc32c(offset): u32]`, checksummed
/// so that a torn write of the marker is detected rather than trusted.
fn marker(offset: u64) -> [u8; HEAD_FILE_LEN] {
    let mut buf = [0u8; HEAD_FILE_LEN];
    buf[..8].copy_from_slice(&offset.to_le_bytes());
    let crc = crate::crc::crc32c(&buf[..8]);
    buf[8..].copy_from_slice(&crc.to_le_bytes());
    buf
}

/// Write `bytes` to `dir/name` atomically and durably: through `tmp`,
/// flushed, renamed to `next`, then over `name`, and the directory flushed.
///
/// The file under `next` is always whole, so where the rename over `name` is
/// two steps (NTFS and FAT remove the old file first) and a crash comes
/// between them, the next open finds the new file under `next` and puts it
/// in place ([`put_next_in_place`]). Before 1.10 the file was renamed from
/// `tmp` straight over `name`: such a crash left no `name`, and an open that
/// needed it refused.
///
/// A lone `next` (no `name`) is put in place first, as an open does: a
/// failed rename of an earlier write in this process can leave one, and it
/// is then the only copy, which must not be removed. That step runs before
/// `tmp` is created, and an error there returns before anything is written,
/// so this function never leaves `tmp`, `next` and no `name` together; keep
/// that order. A `next` beside `name`, or beside a `tmp` with no `name` (left
/// by a version before 1.10, see [`put_next_in_place`]), is older than
/// `bytes`; it is removed, which keeps the rename to `next` a rename to a
/// free name.
///
/// Cost: one more rename per file written, and one failed removal; both are
/// on this path only (a head move, and once when a log is made).
fn write_small_file(
    dir: &Path,
    [tmp, next, name]: [&str; 3],
    bytes: &[u8],
    what: &'static str,
) -> Result<()> {
    // Must stay before `tmp` is created: that order is what lets
    // `put_next_in_place` take `next` only when no `tmp` is beside it.
    put_next_in_place(dir, [tmp, next, name], what)?;
    let tmp = dir.join(tmp);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|e| WalError::io(what, e))?;
    pwrite_all(&file, 0, bytes).map_err(|e| WalError::io(what, e))?;
    #[cfg(test)]
    steps::fail_if_asked().map_err(|e| WalError::io(what, e))?;
    durable_sync(&file).map_err(|e| WalError::io(what, e))?;
    // Windows refuses to rename a file that still has an open handle.
    drop(file);
    let next = dir.join(next);
    match fs::remove_file(&next) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(WalError::io(what, error)),
    }
    #[cfg(test)]
    if steps::stop_after_removing_next_if_asked() {
        return Err(WalError::io(
            what,
            io::Error::other("stopped before the first rename"),
        ));
    }
    fs::rename(&tmp, &next).map_err(|e| WalError::io(what, e))?;
    #[cfg(test)]
    if steps::stop_if_asked() {
        return Err(WalError::io(
            what,
            io::Error::other("stopped between the renames"),
        ));
    }
    let path = dir.join(name);
    fs::rename(&next, &path).map_err(|e| WalError::io(what, e))?;
    sync_dir(dir).map_err(|e| WalError::io("flushing the log directory", e))?;
    flush_renamed(&path).map_err(|e| WalError::io(what, e))
}

/// Put `dir/next` in place as `dir/name` when `name` is missing: what a
/// crash between the two renames of [`write_small_file`] leaves where a
/// rename over a file is two steps. The file under `next` was flushed whole
/// before it got that name; its contents are checked by whoever reads
/// `name`, as for any other. Nothing is deleted.
///
/// Nothing is done when `name` is there (a `next` beside it is from a write
/// that did not finish, and the next write removes it), when there is no
/// `next`, or when a `tmp` is there too. 1.10 never leaves `tmp`, `next` and
/// no `name` together: it renames `tmp` to `next` before `name` can go, and
/// runs this before it creates `tmp`. That state comes from a version before
/// 1.10 run on the log after a 1.10 write stopped between its renames: the
/// older version ignores `next`, writes a newer file through `tmp` straight
/// over `name`, and a crash in that rename leaves the newer file in `tmp`
/// and the stale one in `next`. Taking `next` there would put an old head in
/// place: records dropped since would come back, and after secure delete the
/// old head points into zeros, where recovery would find the end of the log
/// and cut the records after it. The open then goes on as the older version
/// did, refusing a log that had a prefix dropped and reading one whose
/// segment 0 is there from its start.
fn put_next_in_place(dir: &Path, [tmp, next, name]: [&str; 3], what: &'static str) -> Result<()> {
    let path = dir.join(name);
    if present(&path).map_err(|e| WalError::io(what, e))? {
        return Ok(());
    }
    let next = dir.join(next);
    if !present(&next).map_err(|e| WalError::io(what, e))?
        || present(&dir.join(tmp)).map_err(|e| WalError::io(what, e))?
    {
        return Ok(());
    }
    fs::rename(&next, &path).map_err(|e| WalError::io(what, e))?;
    sync_dir(dir).map_err(|e| WalError::io("flushing the log directory", e))?;
    flush_renamed(&path).map_err(|e| WalError::io(what, e))
}

/// Whether `path` names anything. Any error but "not found" is returned, so
/// an unreadable directory is never taken for a missing file.
fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Make a rename durable where no directory can be flushed: flush the file
/// under its new name. The name is part of the file's own record, which the
/// flush writes, and outage's ordered rule for names (a name change is
/// durable at the next flush of a file) says the same. Before 1.8 the head
/// marker's rename was flushed by nothing on Windows, so a power loss just
/// after `truncate_before` returned could bring back the records it dropped,
/// against its docs. Costs one open and one flush per marker written, on
/// this path only: at a head move, and once when a log is made.
#[cfg(any(not(unix), windows_path))]
fn flush_renamed(path: &Path) -> io::Result<()> {
    // Write access: Windows flushes only a handle that can write.
    let file = OpenOptions::new().write(true).open(path)?;
    file.sync_all()
}

/// On Unix the directory flush made the rename durable.
#[cfg(all(unix, not(windows_path)))]
#[allow(clippy::unnecessary_wraps)]
fn flush_renamed(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Check `segment_size` against the size the log in `dir` was written with,
/// and record it for a log that has no record of it yet.
///
/// A log from 1.4 on records its size in the `meta` file. For an older log
/// the segments' lengths tell: every segment before the last one is full, so
/// one that is longer than `segment_size`, or a set of them none of which is
/// exactly `segment_size` long, means another size. (A segment before the
/// last may be short only if a crash cut writes that were still in flight.)
fn check_segment_size(dir: &Path, segment_size: u64, found: &[(u64, u64)]) -> Result<()> {
    let mismatch = || {
        WalError::corruption(
            0,
            "the log was written with another segment size: open it with that size",
        )
    };
    if let Some(recorded) = read_meta_file(dir)? {
        return if recorded == segment_size {
            Ok(())
        } else {
            Err(mismatch())
        };
    }
    let before_last = found.len().saturating_sub(1);
    let full = &found[..before_last];
    if found.iter().any(|&(_, len)| len > segment_size)
        || (!full.is_empty() && !full.iter().any(|&(_, len)| len == segment_size))
    {
        return Err(mismatch());
    }
    let mut buf = [0u8; META_FILE_LEN];
    buf[..8].copy_from_slice(META_MAGIC);
    buf[8..16].copy_from_slice(&segment_size.to_le_bytes());
    let crc = crate::crc::crc32c(&buf[..16]);
    buf[16..].copy_from_slice(&crc.to_le_bytes());
    write_small_file(
        dir,
        [META_TMP_FILE, META_NEXT_FILE, META_FILE],
        &buf,
        "the log's meta file",
    )
}

/// The segment size recorded in the meta file, or `None` when there is none.
fn read_meta_file(dir: &Path) -> Result<Option<u64>> {
    match fs::read(dir.join(META_FILE)) {
        Ok(bytes) => {
            if bytes.len() != META_FILE_LEN
                || &bytes[..8] != META_MAGIC
                || crate::crc::crc32c(&bytes[..16])
                    != u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]])
            {
                return Err(WalError::corruption(0, "the log's meta file is damaged"));
            }
            let mut size = [0u8; 8];
            size.copy_from_slice(&bytes[8..16]);
            Ok(Some(u64::from_le_bytes(size)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(WalError::io("reading the log's meta file", error)),
    }
}

/// Read the durably recorded head, or `None` if no prefix has been dropped
/// or the marker is unreadable.
///
/// A marker that is absent, too short, or whose checksum does not match is
/// `None`. The caller then reads the log from 0 only if segment 0 is still
/// there; once a prefix has been dropped it refuses to open instead, since
/// recovery from 0 would find nothing and cut the log.
fn read_head_file(dir: &Path) -> Result<Option<u64>> {
    read_marker(dir, HEAD_FILE, "reading the head marker")
}

/// The offset in the marker file `dir/name`, or `None` when the file is
/// absent, too short, or fails its checksum.
fn read_marker(dir: &Path, name: &str, what: &'static str) -> Result<Option<u64>> {
    match fs::read(dir.join(name)) {
        Ok(bytes) => Ok(parse_marker(&bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(WalError::io(what, error)),
    }
}

/// The offset in the [`marker`] at the start of `bytes`, if one is there and
/// its checksum matches.
fn parse_marker(bytes: &[u8]) -> Option<u64> {
    let (offset, rest) = bytes.split_first_chunk::<8>()?;
    let (stored, _) = rest.split_first_chunk::<4>()?;
    (crate::crc::crc32c(offset) == u32::from_le_bytes(*stored))
        .then_some(u64::from_le_bytes(*offset))
}

/// The mark in the `synced` file of `dir`.
fn read_synced_file(dir: &Path) -> Result<SyncedMark> {
    let bytes = match fs::read(dir.join(SYNCED_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SyncedMark::None),
        Err(error) => return Err(WalError::io("reading the synced mark", error)),
    };
    Ok(match parse_marker(&bytes) {
        None => SyncedMark::None,
        Some(NOT_AN_END) => bytes
            .get(HEAD_FILE_LEN..)
            .and_then(parse_marker)
            .map_or(SyncedMark::None, SyncedMark::Exact),
        // Whatever follows is what an exact mark left behind: the build that
        // wrote this one does not move it at every sync.
        Some(offset) => SyncedMark::AtLeast(offset),
    })
}

impl WalStore for SegmentedStore {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        let mut pos = offset;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let index = pos / self.segment_size;
            let local = pos % self.segment_size;
            let room = (self.segment_size - local) as usize;
            let take = remaining.len().min(room);

            let segment = self.segment_for_write(index)?;
            pwrite_all(&segment.file, local, &remaining[..take])
                .map_err(|e| WalError::io("writing a record", e))?;
            // After the bytes are in the file: a sync that reads the flag as set
            // flushes them; one that cleared it just before has flushed them too.
            segment.dirty.store(true, Ordering::Release);

            pos += take as u64;
            remaining = &remaining[take..];
        }
        let end = offset.saturating_add(bytes.len() as u64);
        let _ = self.max_written.fetch_max(end, Ordering::Relaxed);
        Ok(())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let mut pos = offset;
        let mut filled = 0;
        while filled < buf.len() {
            let index = pos / self.segment_size;
            let local = pos % self.segment_size;
            let room = (self.segment_size - local) as usize;
            let want = (buf.len() - filled).min(room);

            let Some(segment) = self.segment_for_read(index)? else {
                break; // no such segment: the log ends here
            };
            let got = pread_fill(&segment.file, local, &mut buf[filled..filled + want])
                .map_err(|e| WalError::io("reading from the log", e))?;
            filled += got;
            pos += got as u64;
            if got < want {
                // A segment shorter than its full size while the log goes on
                // past it: a power cut lost the bytes at the end of this
                // segment, though a later write to the next one reached the
                // disk. Nothing past a sync is lost that way, so none of it was
                // acknowledged. Those bytes read as zeros, as a gap in a single
                // file does (see `WalStore::write_at`), so the open scan and the
                // strict check see what lies beyond them. Before 1.8 the read
                // stopped here, and a strict open refused the log as unreadable.
                // A missing segment file still ends the read.
                let segment_end = (index + 1).saturating_mul(self.segment_size);
                if segment_end <= self.max_written.load(Ordering::Acquire) {
                    let gap = want - got;
                    buf[filled..filled + gap].fill(0);
                    filled += gap;
                    pos += gap as u64;
                    continue;
                }
                break; // short read within the last segment: the log ends here
            }
        }
        Ok(filled)
    }

    fn truncate(&self, len: u64) -> Result<()> {
        // The mark comes down first, and is on the disk before anything is
        // cut: whatever is written past the cut afterwards is not durable
        // until a sync says so, and the mark must not say it is. An exact mark
        // stays one, and no mark goes up here: if the power goes before the
        // cut is made, the next open has to come to the same answer.
        let synced = self.synced.load(Ordering::Acquire);
        if len < synced || self.mark_unsure.load(Ordering::Acquire) {
            self.set_mark(len.min(synced), self.exact.load(Ordering::Acquire))?;
            #[cfg(test)]
            steps::note(steps::Step::MarkLowered(len));
        }

        let last_index = len / self.segment_size;
        let last_local = len % self.segment_size;

        // Walk the directory so segments not currently open are handled too.
        let mut later: Vec<u64> = Vec::new();
        let mut at_cut = false;
        let entries =
            fs::read_dir(&self.dir).map_err(|e| WalError::io("reading the log directory", e))?;
        for entry in entries {
            let entry = entry.map_err(|e| WalError::io("reading the log directory", e))?;
            match parse_segment_name(&entry.file_name()) {
                Some(index) if index > last_index => later.push(index),
                Some(index) if index == last_index => at_cut = true,
                _ => {}
            }
        }

        // Segments wholly past the cut go first, the highest first, and their
        // removal is flushed before the cut is made. A crash part-way leaves
        // a log that ends on a whole segment somewhere between its old end
        // and the cut; it never leaves the cut made with records still in a
        // file after it.
        later.sort_unstable_by(|a, b| b.cmp(a));
        let removed_later = !later.is_empty();
        for index in later {
            if self.secure_delete {
                self.wipe_segment(index, 0, self.segment_size, false)?;
            }
            self.remove_segment(index)?;
        }
        if removed_later {
            flush_dir_if_dirty(&self.dir_dirty, &self.dir)?;
            #[cfg(test)]
            steps::note(steps::Step::DirectoryFlushed);
        }

        // The cut itself is a change of length in the segment it lands in,
        // flushed at once. That holds when the cut is on a segment boundary
        // too: the segment that starts there is emptied and flushed before it
        // is removed. Removing a file is a change to the directory, which not
        // every platform lets us flush (`sync_dir`), so the removal alone
        // would leave the dropped records one power loss away from coming
        // back at the very offsets they had. An empty file that comes back
        // is harmless: the log ends where it starts.
        if at_cut {
            if self.secure_delete {
                self.wipe_segment(last_index, last_local, self.segment_size, false)?;
            }
            let segment = self.segment_for_write(last_index)?;
            segment
                .file
                .set_len(last_local)
                .map_err(|e| WalError::io("truncating a log segment", e))?;
            durable_sync(&segment.file)
                .map_err(|e| WalError::io("flushing a truncated segment", e))?;
            #[cfg(test)]
            steps::note(steps::Step::CutFlushed(last_index, last_local));
            drop(segment);
            if last_local == 0 {
                self.remove_segment(last_index)?;
            }
        }

        self.max_written.store(len, Ordering::Relaxed);
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        // Directory first: on macOS only the file flush below empties the
        // drive's write cache.
        flush_dir_if_dirty(&self.dir_dirty, &self.dir)?;
        flush_dir_if_dirty(&self.parent_dirty, &parent_dir(&self.dir))?;

        // Oldest first: if the power goes in between, what is missing is at
        // the end of the log, and not in front of records that did arrive.
        for (_, segment) in self.unflushed() {
            if segment.dirty.swap(false, Ordering::AcqRel) {
                if let Err(e) = durable_sync(&segment.file) {
                    segment.dirty.store(true, Ordering::Release);
                    return Err(WalError::io("flushing to stable storage", e));
                }
            }
        }
        Ok(())
    }

    fn len(&self) -> Result<u64> {
        Ok(self.max_written.load(Ordering::Acquire))
    }

    fn head(&self) -> Result<u64> {
        Ok(self.head.load(Ordering::Acquire))
    }

    fn truncate_before(&self, offset: u64) -> Result<u64> {
        let written = self.max_written.load(Ordering::Acquire);
        // The new head is the caller's record boundary, clamped so it never moves
        // backwards and never past the end. It is a *record* boundary, not a
        // segment boundary: because records span segments, the lowest surviving
        // segment may start mid-record, so the head — and where recovery begins —
        // must be the exact offset the caller gave.
        let prev = self.head.load(Ordering::Acquire);
        let new_head = offset.clamp(prev, written);

        // Persist the head durably *before* deleting anything: a crash mid-delete
        // then recovers from the right boundary, and the leftover segments below it
        // are harmless dead space.
        self.write_head_file(new_head)?;

        // Delete every segment entirely below the one that holds the new head; that
        // segment, and the one holding the most recent records, are always kept.
        let last_segment = written.saturating_sub(1) / self.segment_size;
        let keep_from = (new_head / self.segment_size).min(last_segment);

        // Under secure delete, zero what stays of the dropped records in the
        // segments that are kept (the start of the one holding the head),
        // after the marker and before anything is removed.
        if self.secure_delete {
            let from = self.wipe_from.load(Ordering::Acquire);
            let size = self.segment_size;
            let mut index = from.max(keep_from.saturating_mul(size)) / size;
            while index.saturating_mul(size) < new_head {
                let start = index * size;
                let lo = from.max(start) - start;
                let hi = (new_head - start).min(size);
                self.wipe_segment(index, lo, hi, true)?;
                index += 1;
            }
        }

        let entries =
            fs::read_dir(&self.dir).map_err(|e| WalError::io("reading the log directory", e))?;
        for entry in entries {
            let entry = entry.map_err(|e| WalError::io("reading the log directory", e))?;
            let Some(index) = parse_segment_name(&entry.file_name()) else {
                continue;
            };
            if index < keep_from {
                if self.secure_delete {
                    let start = index.saturating_mul(self.segment_size);
                    let from = self.wipe_from.load(Ordering::Acquire).max(start) - start;
                    self.wipe_segment(index, from, self.segment_size, true)?;
                }
                // Drop our handle before unlinking — Windows refuses to remove a
                // file that still has an open handle.
                let _ = self.write_map().remove(&index);
                fs::remove_file(entry.path())
                    .map_err(|e| WalError::io("removing a dropped segment", e))?;
                self.dir_dirty.store(true, Ordering::Release);
            }
        }

        if self.secure_delete {
            let _ = self.wipe_from.fetch_max(new_head, Ordering::AcqRel);
        }
        self.head.store(new_head, Ordering::Release);
        Ok(new_head)
    }

    fn synced_to(&self) -> Result<u64> {
        Ok(self.synced.load(Ordering::Acquire))
    }

    fn mark_synced(&self, offset: u64) -> Result<()> {
        self.set_mark(offset, false)
    }

    fn synced_mark(&self) -> Result<SyncedMark> {
        Ok(self.opened_with)
    }

    fn mark_synced_exactly(&self, offset: u64) -> Result<()> {
        self.set_mark(offset, true)
    }
}

/// True when segment 0 in `dir` starts with the mark secure delete leaves.
fn starts_wiped(dir: &Path) -> Result<bool> {
    let file = match File::open(dir.join(segment_name(0))) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(WalError::io("opening a log segment", error)),
    };
    let mut start = [0u8; WIPED_START.len()];
    let got =
        pread_fill(&file, 0, &mut start).map_err(|e| WalError::io("reading a log segment", e))?;
    Ok(got == start.len() && start == WIPED_START)
}

/// The file name for segment `index`: zero-padded decimal, then `.wal`.
fn segment_name(index: u64) -> String {
    format!("{index:0NAME_DIGITS$}.{NAME_EXT}")
}

/// Parse a segment index out of a file name, or `None` if it is not a segment
/// file. Only names of exactly the expected shape are accepted, so unrelated
/// files in the directory are ignored.
fn parse_segment_name(name: &OsStr) -> Option<u64> {
    let name = name.to_str()?;
    let stem = name.strip_suffix(&format!(".{NAME_EXT}"))?;
    if stem.len() != NAME_DIGITS || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// What a truncation did to the disk, in order, for the tests: the order is
/// what a crash part-way through depends on.
#[cfg(test)]
mod steps {
    use std::cell::RefCell;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Step {
        /// A segment file was removed.
        Removed(u64),
        /// The log directory was flushed.
        DirectoryFlushed,
        /// A segment was set to a length and flushed.
        CutFlushed(u64, u64),
        /// Bytes of a segment (from, to) were zeroed and flushed.
        Wiped(u64, u64, u64),
        /// The synced mark was lowered to an offset and flushed.
        MarkLowered(u64),
    }

    thread_local! {
        static STEPS: RefCell<Vec<Step>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn note(step: Step) {
        STEPS.with(|steps| steps.borrow_mut().push(step));
    }

    /// The steps noted on this thread since the last call.
    pub(super) fn take() -> Vec<Step> {
        STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
    }

    thread_local! {
        static FAIL_NEXT_FLUSH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Make the next flush of a small file (`meta`, `head`, `synced`) on this thread
    /// fail, once. A new log's open writes `meta` after it has made the
    /// directory, so this is an open that fails with the directory in place.
    pub(super) fn fail_the_next_small_file_flush() {
        FAIL_NEXT_FLUSH.with(|fail| fail.set(true));
    }

    pub(super) fn fail_if_asked() -> std::io::Result<()> {
        if FAIL_NEXT_FLUSH.with(|fail| fail.replace(false)) {
            return Err(std::io::Error::other("the device failed"));
        }
        Ok(())
    }

    thread_local! {
        static STOP_NEXT_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Make the next small file write (`meta`, `head`) on this thread stop
    /// between its two renames, once: the new file is left under its
    /// `.next` name, as a crash there leaves it.
    pub(super) fn stop_the_next_small_file_write() {
        STOP_NEXT_WRITE.with(|stop| stop.set(true));
    }

    pub(super) fn stop_if_asked() -> bool {
        STOP_NEXT_WRITE.with(|stop| stop.replace(false))
    }

    thread_local! {
        static STOP_AFTER_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Make the next small file write on this thread stop after it removed
    /// a leftover `.next` and before its first rename, once: the new file is
    /// left under its `.tmp` name.
    pub(super) fn stop_the_next_small_file_write_before_its_renames() {
        STOP_AFTER_REMOVE.with(|stop| stop.set(true));
    }

    pub(super) fn stop_after_removing_next_if_asked() -> bool {
        STOP_AFTER_REMOVE.with(|stop| stop.replace(false))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::steps::Step;
    use super::*;
    use crate::store::dir_flushes;

    /// A cut on a segment boundary shrinks nothing that stays, so the segment
    /// that starts at the cut is what carries it: emptied and flushed, and
    /// only then removed. Later segments are already gone by then, the
    /// highest first.
    #[test]
    fn test_a_cut_on_a_boundary_empties_and_flushes_before_it_removes() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 64]).unwrap(); // segments 0..=3
        store.sync().unwrap();
        let _ = steps::take();

        store.truncate(32).unwrap();
        assert_eq!(
            steps::take(),
            [
                Step::Removed(3),
                Step::DirectoryFlushed,
                Step::CutFlushed(2, 0),
                Step::Removed(2),
            ]
        );
        assert_eq!(store.len().unwrap(), 32);
        assert!(!dir.path().join(segment_name(2)).exists());
    }

    /// A cut inside a segment: every later segment is removed, the highest
    /// first, and the directory flushed, before the shrink that makes the
    /// cut. A crash in between leaves no shrunk segment with a full one
    /// after it, which a strict open would refuse.
    #[test]
    fn test_later_segments_are_removed_before_the_cut_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 64]).unwrap();
        store.sync().unwrap();
        let _ = steps::take();

        store.truncate(20).unwrap();
        assert_eq!(
            steps::take(),
            [
                Step::Removed(3),
                Step::Removed(2),
                Step::DirectoryFlushed,
                Step::CutFlushed(1, 4),
            ]
        );
        assert_eq!(store.len().unwrap(), 20);
    }

    /// An empty last segment, as a power loss can leave after a cut on a
    /// boundary, opens as a log that ends at that boundary, and is written
    /// again from there.
    #[test]
    fn test_an_empty_last_segment_is_the_end_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 16).unwrap();
            store.write_at(0, &[1; 32]).unwrap();
            store.sync().unwrap();
        }
        fs::write(dir.path().join(segment_name(2)), []).unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.len().unwrap(), 32);
        store.write_at(32, &[2; 8]).unwrap();
        store.sync().unwrap();
        let mut buf = [0u8; 40];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 40);
        assert_eq!(&buf[32..], &[2; 8]);
    }

    fn secure(dir: &Path, segment_size: u64) -> SegmentedStore {
        SegmentedStore::open(dir, segment_size)
            .unwrap()
            .with_secure_delete(true)
    }

    /// A second name, in `links`, for segment `index`'s bytes: it shows what
    /// removing the segment left in the blocks it pointed at.
    fn link(dir: &Path, links: &Path, index: u64) -> PathBuf {
        let to = links.join(format!("link-{index}"));
        fs::hard_link(dir.join(segment_name(index)), &to).unwrap();
        to
    }

    fn segment_bytes(dir: &Path, index: u64) -> Vec<u8> {
        fs::read(dir.join(segment_name(index))).unwrap()
    }

    /// Dropping a prefix zeros the start of the segment that holds the new
    /// head, then the segments it removes, whole; what follows the head
    /// stays.
    #[test]
    fn test_secure_delete_zeros_the_dropped_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let store = secure(dir.path(), 16);
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        let removed = [
            link(dir.path(), links.path(), 0),
            link(dir.path(), links.path(), 1),
        ];
        let _ = steps::take();

        assert_eq!(store.truncate_before(40).unwrap(), 40);
        let mut taken = steps::take();
        assert_eq!(taken.remove(0), Step::Wiped(2, 0, 8));
        taken.sort_unstable_by_key(|step| match *step {
            Step::Wiped(index, ..) | Step::Removed(index) | Step::CutFlushed(index, _) => index,
            Step::DirectoryFlushed | Step::MarkLowered(_) => u64::MAX,
        });
        assert_eq!(taken, [Step::Wiped(0, 0, 16), Step::Wiped(1, 0, 16)]);

        // Segment 0 keeps the mark, in case a crash stops the drop before
        // the file is removed; nothing else of the records is left.
        let mut first = fs::read(&removed[0]).unwrap();
        assert_eq!(&first[..8], &WIPED_START);
        first[..8].fill(0);
        for left in [first, fs::read(&removed[1]).unwrap()] {
            assert_eq!(left, [0; 16]);
        }
        let head = segment_bytes(dir.path(), 2);
        assert_eq!(&head[..8], &[0; 8]);
        assert_eq!(&head[8..], &[0xAB; 8]);
        assert_eq!(segment_bytes(dir.path(), 3), [0xAB; 16]);

        // A second drop wipes only what lies between the two heads.
        let _ = steps::take();
        assert_eq!(store.truncate_before(44).unwrap(), 44);
        assert_eq!(steps::take(), [Step::Wiped(2, 8, 12)]);
    }

    /// A drop inside segment 0 marks its start, so that losing the head
    /// marker afterwards stops the open instead of reading the log from 0.
    #[test]
    fn test_a_wiped_start_without_a_head_marker_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = secure(dir.path(), 64);
            store.write_at(0, &[0xAB; 48]).unwrap();
            store.sync().unwrap();
            assert_eq!(store.truncate_before(24).unwrap(), 24);
        }
        let bytes = segment_bytes(dir.path(), 0);
        assert_eq!(&bytes[..8], &WIPED_START);
        assert_eq!(&bytes[8..24], &[0; 16]);
        assert_eq!(&bytes[24..], &[0xAB; 24]);
        assert_eq!(
            SegmentedStore::open(dir.path(), 64)
                .unwrap()
                .head()
                .unwrap(),
            24
        );

        fs::remove_file(dir.path().join(HEAD_FILE)).unwrap();
        // The variant, offset and text are those of 1.9; the reason is named.
        let error = SegmentedStore::open(dir.path(), 64).err().unwrap();
        assert_eq!(
            error.corrupt_reason(),
            Some(crate::CorruptReason::HeadMarkerMissing)
        );
        assert!(matches!(
            error,
            WalError::Corruption {
                offset: 0,
                reason: "the log's start was wiped and its head marker is missing or damaged",
            }
        ));
    }

    /// Bytes dropped while secure delete was off, below a head an earlier
    /// run recorded, are wiped by the first drop after it is turned on.
    #[test]
    fn test_secure_delete_wipes_what_an_earlier_run_left() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 64).unwrap();
            store.write_at(0, &[0xAB; 48]).unwrap();
            store.sync().unwrap();
            assert_eq!(store.truncate_before(16).unwrap(), 16);
        }
        assert_eq!(segment_bytes(dir.path(), 0), [0xAB; 48]);
        let store = secure(dir.path(), 64);
        let _ = steps::take();
        assert_eq!(store.truncate_before(32).unwrap(), 32);
        assert_eq!(steps::take(), [Step::Wiped(0, 0, 32)]);
        let bytes = segment_bytes(dir.path(), 0);
        assert_eq!(&bytes[..8], &WIPED_START);
        assert_eq!(&bytes[8..32], &[0; 24]);
        assert_eq!(&bytes[32..], &[0xAB; 16]);
    }

    /// A cut zeros the segments it removes and the end of the one it lands
    /// in, each flushed before the removal or shrink that frees it. A cut
    /// leaves no mark: a log cut back to 0 is empty.
    #[test]
    fn test_secure_delete_zeros_what_a_cut_drops() {
        let dir = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let store = secure(dir.path(), 16);
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        let later = link(dir.path(), links.path(), 3);
        let _ = steps::take();

        store.truncate(36).unwrap();
        assert_eq!(
            steps::take(),
            [
                Step::Wiped(3, 0, 16),
                Step::Removed(3),
                Step::DirectoryFlushed,
                Step::Wiped(2, 4, 16),
                Step::CutFlushed(2, 4),
            ]
        );
        assert_eq!(fs::read(&later).unwrap(), [0; 16]);
        assert_eq!(segment_bytes(dir.path(), 2), [0xAB; 4]);

        store.truncate(0).unwrap();
        assert!(!dir.path().join(segment_name(0)).exists());
    }

    /// Without secure delete a removed segment's bytes are left as they were.
    #[test]
    fn test_without_secure_delete_a_drop_only_unlinks() {
        let dir = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        let removed = link(dir.path(), links.path(), 0);
        assert_eq!(store.truncate_before(40).unwrap(), 40);
        assert_eq!(fs::read(&removed).unwrap(), [0xAB; 16]);
        assert_eq!(segment_bytes(dir.path(), 2), [0xAB; 16]);
    }

    /// Through the log: once the records holding a value are dropped, no
    /// segment file holds its bytes.
    #[test]
    fn test_a_dropped_record_is_in_no_segment() {
        const SECRET: &[u8] = b"secret-value-0123456789";
        let dir = tempfile::tempdir().unwrap();
        let config = crate::WalConfig::new().with_secure_delete(true);
        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        for _ in 0..10 {
            let _ = wal.append(SECRET).unwrap();
        }
        let kept = wal.append(b"kept").unwrap();
        wal.sync().unwrap();
        let _ = wal.truncate_before(kept).unwrap();
        for entry in fs::read_dir(dir.path()).unwrap() {
            let bytes = fs::read(entry.unwrap().path()).unwrap();
            assert!(!bytes.windows(SECRET.len()).any(|w| w == SECRET));
        }
        let records: Vec<Vec<u8>> = wal
            .iter()
            .unwrap()
            .map(|r| r.unwrap().into_data())
            .collect();
        assert_eq!(records, [b"kept".to_vec()]);
    }

    fn dir_dirty(store: &SegmentedStore) -> bool {
        store.dir_dirty.load(Ordering::Acquire)
    }

    fn segment_dirty(store: &SegmentedStore, index: u64) -> bool {
        store.read_map()[&index].dirty.load(Ordering::Acquire)
    }

    /// The order the commit layer produces when a record that straddles a
    /// segment boundary is reserved first but written last: a later record
    /// completes, a sync runs, then the late bytes land in the older segment.
    /// The sync that covers them must flush that older segment (before 1.4
    /// it flushed only from the segment of the highest write on).
    #[test]
    fn test_a_late_write_into_an_older_segment_is_flushed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        store.write_at(0, &[1u8; 54]).unwrap();
        store.sync().unwrap();
        store.write_at(74, &[2u8; 30]).unwrap(); // the later record, segment 1
        store.sync().unwrap();
        assert!(!segment_dirty(&store, 0) && !segment_dirty(&store, 1));
        store.write_at(54, &[3u8; 20]).unwrap(); // the late one, segments 0 and 1
        assert!(segment_dirty(&store, 0) && segment_dirty(&store, 1));
        store.sync().unwrap();
        assert!(!segment_dirty(&store, 0) && !segment_dirty(&store, 1));
    }

    #[test]
    fn test_segments_are_flushed_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        store.write_at(0, &[1u8; 64 * 20]).unwrap();
        let order: Vec<u64> = store.unflushed().iter().map(|&(index, _)| index).collect();
        assert_eq!(order, (0..20).collect::<Vec<_>>());
    }

    /// A reopened log flushes every segment before recovery trusts it: a
    /// process that stopped without syncing may have left bytes only in the
    /// page cache.
    #[test]
    fn test_open_flushes_every_existing_segment() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 64).unwrap();
            store.write_at(0, &[1u8; 200]).unwrap(); // four segments, never synced
        }
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        for index in 0..4 {
            assert!(!segment_dirty(&store, index), "segment {index}");
        }
        assert_eq!(store.len().unwrap(), 200);
    }

    #[test]
    fn test_new_segment_marks_the_directory_until_the_next_sync() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert!(dir_dirty(&store), "a fresh open has names to flush");

        store.write_at(0, &[1; 8]).unwrap();
        store.sync().unwrap();
        assert!(!dir_dirty(&store));

        // Same segment: no new name, so no directory flush.
        store.write_at(8, &[1; 4]).unwrap();
        assert!(!dir_dirty(&store));

        // Crossing into a new segment creates a name.
        store.write_at(12, &[1; 8]).unwrap();
        assert!(dir_dirty(&store));
        store.sync().unwrap();
        assert!(!dir_dirty(&store));
    }

    #[test]
    fn test_removing_a_segment_marks_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 40]).unwrap();
        store.sync().unwrap();

        // On a boundary the last thing removed is the emptied segment at
        // the cut: its name is left for the next sync.
        store.truncate(16).unwrap();
        assert!(dir_dirty(&store));
        store.sync().unwrap();
        assert!(!dir_dirty(&store));

        // Inside a segment the removals are flushed before the cut is made.
        store.write_at(16, &[1; 24]).unwrap();
        store.sync().unwrap();
        store.truncate(8).unwrap();
        assert!(!dir_dirty(&store));
    }

    /// The log directory's own name lives in the directory above it. The
    /// first sync of every open flushes that directory, once: the open that
    /// made the log directory is not the only one that may have to.
    #[test]
    fn test_every_open_flushes_the_name_of_the_log_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");

        let store = SegmentedStore::open(&path, 16).unwrap();
        drop(dir_flushes::take());
        store.sync().unwrap();
        assert_eq!(
            dir_flushes::take(),
            [path.clone(), root.path().to_path_buf()]
        );
        store.sync().unwrap();
        assert!(dir_flushes::take().is_empty(), "once per open");
        drop(store);

        let store = SegmentedStore::open(&path, 16).unwrap();
        drop(dir_flushes::take());
        store.sync().unwrap();
        assert_eq!(dir_flushes::take(), [path, root.path().to_path_buf()]);
    }

    /// A process made the directory and stopped before its first sync. The
    /// next one finds the directory in place and still has to flush its name.
    #[test]
    fn test_a_directory_left_by_a_stopped_process_gets_its_name_flushed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        fs::create_dir(&path).unwrap();

        let store = SegmentedStore::open(&path, 16).unwrap();
        store.write_at(0, &[1; 8]).unwrap();
        drop(dir_flushes::take());
        store.sync().unwrap();
        assert!(
            dir_flushes::take().contains(&root.path().to_path_buf()),
            "the sync that acknowledges the first record flushes the directory's name"
        );
    }

    /// The open that makes the directory fails after it. The caller opens
    /// again, and that open has the directory's name to flush.
    #[test]
    fn test_after_an_open_that_failed_the_next_one_flushes_the_directory_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");

        steps::fail_the_next_small_file_flush();
        assert!(SegmentedStore::open(&path, 16).is_err());
        assert!(path.is_dir(), "the failed open left the directory");

        let store = SegmentedStore::open(&path, 16).unwrap();
        store.write_at(0, &[1; 8]).unwrap();
        drop(dir_flushes::take());
        store.sync().unwrap();
        assert!(
            dir_flushes::take().contains(&root.path().to_path_buf()),
            "the sync that acknowledges the first record flushes the directory's name"
        );
    }

    /// `open` makes every directory on the way to the log's own. Each of
    /// those names is flushed by the open that made it, outermost first,
    /// and before anything else in the open can fail.
    #[test]
    fn test_directories_made_above_the_log_are_flushed_by_the_open_that_made_them() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let wal = data.join("wal");
        let path = wal.join("log");

        drop(dir_flushes::take());
        steps::fail_the_next_small_file_flush();
        assert!(SegmentedStore::open(&path, 16).is_err());
        assert_eq!(
            dir_flushes::take(),
            [root.path().to_path_buf(), data.clone()],
            "`data` in the root and `wal` in `data`, though the open failed after"
        );

        // The next open finds them all in place and flushes nothing above
        // the log directory until its first sync, which flushes `wal`.
        let store = SegmentedStore::open(&path, 16).unwrap();
        let at_open = dir_flushes::take();
        assert!(!at_open.contains(&root.path().to_path_buf()), "{at_open:?}");
        assert!(!at_open.contains(&data), "{at_open:?}");
        store.sync().unwrap();
        assert_eq!(dir_flushes::take(), [path, wal]);
    }

    /// A log directory that only needs itself made flushes nothing at open
    /// but what it wrote inside.
    #[test]
    fn test_an_open_with_nothing_to_make_above_flushes_nothing_above() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("log");
        drop(dir_flushes::take());
        let _store = SegmentedStore::open(&path, 16).unwrap();
        assert!(dir_flushes::take().iter().all(|dir| dir == &path));
    }

    #[test]
    fn test_head_marker_replacement_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_head_file(1).unwrap();
        store.write_head_file(2).unwrap();
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(2));
        assert!(!dir.path().join(HEAD_TMP_FILE).exists());
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
    }

    #[test]
    fn test_torn_temporary_marker_never_touches_the_live_one() {
        // A crash while writing the replacement: the live marker is what counts.
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_head_file(7).unwrap();
        fs::write(dir.path().join(HEAD_TMP_FILE), [0xAB; 3]).unwrap();
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(7));

        // The next replacement overwrites the leftover.
        store.write_head_file(9).unwrap();
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(9));
    }

    /// A store over 16-byte segments with 64 bytes written and the first
    /// two segments dropped (head 40), then a head move to `to` stopped
    /// between its two renames, and `head` removed: what a crash in the
    /// rename over `head` leaves where that rename is two steps.
    fn head_name_lost(dir: &Path, to: u64) {
        let store = SegmentedStore::open(dir, 16).unwrap();
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        assert_eq!(store.truncate_before(40).unwrap(), 40);
        steps::stop_the_next_small_file_write();
        assert!(store.truncate_before(to).is_err());
        drop(store);
        assert!(dir.join(segment_name(2)).exists());
        fs::remove_file(dir.join(HEAD_FILE)).unwrap();
        assert!(dir.join(HEAD_NEXT_FILE).exists());
    }

    #[test]
    fn test_a_lost_head_name_is_taken_from_head_next() {
        let dir = tempfile::tempdir().unwrap();
        head_name_lost(dir.path(), 56);

        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.head().unwrap(), 56);
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(56));
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
        assert!(!dir.path().join(HEAD_TMP_FILE).exists());
    }

    /// Before 1.10 the marker was renamed from `head.tmp` straight over
    /// `head`, so a crash there left `head.tmp` alone. It is not taken: the
    /// open refuses as before, and nothing is deleted.
    #[test]
    fn test_a_lost_head_name_beside_head_tmp_alone_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        head_name_lost(dir.path(), 56);
        fs::rename(
            dir.path().join(HEAD_NEXT_FILE),
            dir.path().join(HEAD_TMP_FILE),
        )
        .unwrap();

        assert!(matches!(
            SegmentedStore::open(dir.path(), 16),
            Err(WalError::Corruption { offset: 32, .. })
        ));
        assert_eq!(
            fs::read(dir.path().join(HEAD_TMP_FILE)).unwrap(),
            marker(56)
        );
        assert!(!dir.path().join(HEAD_FILE).exists());
    }

    /// Stopped between the renames with `head` still there: the old marker
    /// is the head (the move never returned, and nothing below the new head
    /// was removed), and the next move replaces the leftover.
    #[test]
    fn test_a_head_next_beside_head_is_from_an_unfinished_move() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 16).unwrap();
            store.write_at(0, &[0xAB; 64]).unwrap();
            store.sync().unwrap();
            assert_eq!(store.truncate_before(40).unwrap(), 40);
            steps::stop_the_next_small_file_write();
            assert!(store.truncate_before(56).is_err());
        }
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.head().unwrap(), 40);
        assert!(dir.path().join(segment_name(2)).exists());
        assert!(dir.path().join(HEAD_NEXT_FILE).exists());

        assert_eq!(store.truncate_before(48).unwrap(), 48);
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(48));
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
        assert!(!dir.path().join(HEAD_TMP_FILE).exists());
    }

    /// A store over 16-byte segments with 64 bytes written and the first
    /// two segments dropped (head 40).
    fn prefix_dropped(dir: &Path) {
        let store = SegmentedStore::open(dir, 16).unwrap();
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        assert_eq!(store.truncate_before(40).unwrap(), 40);
        assert!(!dir.join(segment_name(1)).exists());
    }

    /// The refusal for a lost head marker keeps the variant, offset and text
    /// it had in 1.9, and has the named reason.
    #[test]
    fn test_a_lost_head_marker_is_refused_as_in_1_9_with_a_named_reason() {
        let dir = tempfile::tempdir().unwrap();
        prefix_dropped(dir.path());
        fs::remove_file(dir.path().join(HEAD_FILE)).unwrap();

        let error = SegmentedStore::open(dir.path(), 16).err().unwrap();
        assert_eq!(
            error.corrupt_reason(),
            Some(crate::CorruptReason::HeadMarkerMissing)
        );
        assert!(matches!(
            error,
            WalError::Corruption {
                offset: 32,
                reason: "the log's first segments were dropped and its head marker is missing or damaged",
            }
        ));
        assert_eq!(
            error.to_string(),
            "log corruption at byte offset 32: the log's first segments were dropped and its head marker is missing or damaged"
        );
        assert!(dir.path().join(segment_name(2)).exists());
    }

    /// A damaged marker is the same case once a prefix was dropped (the open
    /// cannot tell where the log starts), and no case at all while segment 0
    /// is there: the log is read from its start.
    #[test]
    fn test_a_damaged_head_marker_has_the_reason_only_once_a_prefix_was_dropped() {
        let dir = tempfile::tempdir().unwrap();
        prefix_dropped(dir.path());
        fs::write(dir.path().join(HEAD_FILE), [0xAB; HEAD_FILE_LEN]).unwrap();
        assert_eq!(
            SegmentedStore::open(dir.path(), 16)
                .err()
                .unwrap()
                .corrupt_reason(),
            Some(crate::CorruptReason::HeadMarkerMissing)
        );

        let whole = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(whole.path(), 16).unwrap();
            store.write_at(0, &[0xAB; 64]).unwrap();
            store.sync().unwrap();
        }
        fs::write(whole.path().join(HEAD_FILE), [0xAB; HEAD_FILE_LEN]).unwrap();
        assert_eq!(
            SegmentedStore::open(whole.path(), 16)
                .unwrap()
                .head()
                .unwrap(),
            0
        );
    }

    /// A directory that does not exist, an empty one, and one whose head
    /// marker was never written open as new or whole logs, with no error.
    #[test]
    fn test_a_missing_or_empty_log_is_no_lost_head_marker() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not-there");
        assert_eq!(
            SegmentedStore::open(&missing, 16).unwrap().head().unwrap(),
            0
        );

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            SegmentedStore::open(empty.path(), 16)
                .unwrap()
                .head()
                .unwrap(),
            0
        );
        assert!(!empty.path().join(HEAD_FILE).exists());
    }

    /// Other refusals have no named reason, and no other variant has one.
    #[test]
    fn test_other_errors_have_no_named_reason() {
        let dir = tempfile::tempdir().unwrap();
        prefix_dropped(dir.path());
        let size = SegmentedStore::open(dir.path(), 32).err().unwrap();
        assert!(matches!(size, WalError::Corruption { .. }));
        assert_eq!(size.corrupt_reason(), None);

        let gone = tempfile::tempdir().unwrap();
        prefix_dropped(gone.path());
        fs::remove_file(gone.path().join(segment_name(2))).unwrap();
        let head = SegmentedStore::open(gone.path(), 16).err().unwrap();
        assert!(matches!(head, WalError::Corruption { offset: 40, .. }));
        assert_eq!(head.corrupt_reason(), None);

        let other = WalError::Corruption {
            offset: 0,
            reason: "head marker",
        };
        assert_eq!(other.corrupt_reason(), None);
        assert_eq!(
            WalError::io("x", io::Error::other("y")).corrupt_reason(),
            None
        );
        assert_eq!(
            WalError::RecordTooLarge { len: 9, max: 8 }.corrupt_reason(),
            None
        );
    }

    /// A head move whose second rename failed in a running store, leaving
    /// `head.next` and no `head`: the next move puts the leftover in place
    /// before it writes, so the marker is never left with no copy, and ends
    /// with only `head`.
    #[test]
    fn test_a_lone_head_next_in_a_running_store_is_put_in_place_before_the_next_move() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[0xAB; 64]).unwrap();
        store.sync().unwrap();
        assert_eq!(store.truncate_before(40).unwrap(), 40);
        steps::stop_the_next_small_file_write();
        assert!(store.truncate_before(48).is_err());
        // Stopped between the renames: `.next`, and no `.tmp` beside it.
        assert!(dir.path().join(HEAD_NEXT_FILE).exists());
        assert!(!dir.path().join(HEAD_TMP_FILE).exists());
        fs::remove_file(dir.path().join(HEAD_FILE)).unwrap();

        steps::fail_the_next_small_file_flush();
        assert!(store.truncate_before(56).is_err());
        // The failed write stopped before its renames; the leftover is now
        // the marker, under its own name.
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(48));
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());

        assert_eq!(store.truncate_before(56).unwrap(), 56);
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(56));
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
    }

    /// A 1.10 head move stopped between its renames (`head` and a
    /// `head.next` of 80), then a version before 1.10, which ignores
    /// `head.next`, moved the head to 112 and was cut inside its rename over
    /// `head`, leaving a newer marker (128) in `head.tmp` and no `head`.
    /// Segments of 64 bytes, twelve 16-byte records; `head_at` is where the
    /// log really starts.
    fn stale_head_next(dir: &Path, secure: bool, head_at: u64) -> crate::WalConfig {
        let config = crate::WalConfig::new().with_secure_delete(secure);
        let wal = crate::Wal::open_segmented_with(dir, 64, config).unwrap();
        for i in 0..12u64 {
            let _ = wal.append(&i.to_le_bytes()).unwrap();
        }
        wal.sync().unwrap();
        if head_at > 0 {
            let _ = wal.truncate_before(crate::Lsn::new(head_at)).unwrap();
        }
        drop(wal);
        fs::write(dir.join(HEAD_NEXT_FILE), marker(head_at.saturating_sub(32))).unwrap();
        let _ = fs::remove_file(dir.join(HEAD_FILE));
        fs::write(dir.join(HEAD_TMP_FILE), marker(head_at + 16)).unwrap();
        config
    }

    fn all_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// With the first segments dropped the stale `head.next` is not taken:
    /// the open refuses as the older version did, and every file is kept.
    /// Before the rule it was taken, and with secure delete the open cut
    /// every acknowledged record past the head it pointed below.
    #[test]
    fn test_a_stale_head_next_beside_head_tmp_is_not_taken_once_a_prefix_was_dropped() {
        for secure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let config = stale_head_next(dir.path(), secure, 112);
            let before = all_names(dir.path());
            let error = crate::Wal::open_segmented_with(dir.path(), 64, config)
                .err()
                .unwrap();
            assert_eq!(
                error.corrupt_reason(),
                Some(crate::CorruptReason::HeadMarkerMissing),
                "secure {secure}"
            );
            assert_eq!(all_names(dir.path()), before, "secure {secure}");
            assert_eq!(
                fs::read(dir.path().join(HEAD_NEXT_FILE)).unwrap(),
                marker(80)
            );
        }
    }

    /// The start of segment 0 wiped by secure delete: refused as before,
    /// with every file kept.
    #[test]
    fn test_a_stale_head_next_beside_head_tmp_after_a_wiped_start_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_head_next(dir.path(), true, 48);
        assert!(dir.path().join(segment_name(0)).exists());
        let before = all_names(dir.path());
        let error = crate::Wal::open_segmented_with(dir.path(), 64, config)
            .err()
            .unwrap();
        assert!(matches!(error, WalError::Corruption { offset: 0, .. }));
        assert_eq!(
            error.corrupt_reason(),
            Some(crate::CorruptReason::HeadMarkerMissing)
        );
        assert_eq!(all_names(dir.path()), before);
    }

    /// Segment 0 still whole: the log is read from its start, as the older
    /// version read it, and nothing is deleted at the open. The next head
    /// move ends with only `head`, also when it is first cut after removing
    /// the stale `head.next`.
    #[test]
    fn test_a_stale_head_next_beside_head_tmp_with_segment_0_reads_from_0() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::WalConfig::new();
        {
            let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
            for i in 0..12u64 {
                let _ = wal.append(&i.to_le_bytes()).unwrap();
            }
            wal.sync().unwrap();
        }
        fs::write(dir.path().join(HEAD_NEXT_FILE), marker(32)).unwrap();
        fs::write(dir.path().join(HEAD_TMP_FILE), marker(48)).unwrap();

        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        assert_eq!(wal.iter().unwrap().count(), 12);
        // Nothing taken or deleted (the open writes only its synced mark).
        assert!(!dir.path().join(HEAD_FILE).exists());
        assert_eq!(
            fs::read(dir.path().join(HEAD_NEXT_FILE)).unwrap(),
            marker(32)
        );
        assert_eq!(
            fs::read(dir.path().join(HEAD_TMP_FILE)).unwrap(),
            marker(48)
        );
        assert!(dir.path().join(segment_name(0)).exists());

        steps::stop_the_next_small_file_write_before_its_renames();
        assert!(wal.truncate_before(crate::Lsn::new(16)).is_err());
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
        assert!(!dir.path().join(HEAD_FILE).exists());
        drop(wal);

        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        assert_eq!(wal.iter().unwrap().count(), 12);
        let _ = wal.truncate_before(crate::Lsn::new(16)).unwrap();
        drop(wal);
        assert_eq!(read_head_file(dir.path()).unwrap(), Some(16));
        assert!(!dir.path().join(HEAD_NEXT_FILE).exists());
        assert!(!dir.path().join(HEAD_TMP_FILE).exists());
        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        assert_eq!(wal.iter().unwrap().count(), 11);
    }

    /// The same rule for `meta`: a `meta.next` beside a `meta.tmp` with no
    /// `meta` is not taken, and the size is checked from the segments as an
    /// older version checked it.
    #[test]
    fn test_a_stale_meta_next_beside_meta_tmp_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        drop(SegmentedStore::open(dir.path(), 16).unwrap());
        fs::rename(dir.path().join(META_FILE), dir.path().join(META_NEXT_FILE)).unwrap();
        fs::write(dir.path().join(META_TMP_FILE), [0xAB; 3]).unwrap();
        // Without the rule the recorded 16 would refuse 32.
        drop(SegmentedStore::open(dir.path(), 32).unwrap());
        assert_eq!(read_meta_file(dir.path()).unwrap(), Some(32));
        assert!(!dir.path().join(META_NEXT_FILE).exists());
        assert!(!dir.path().join(META_TMP_FILE).exists());
    }

    /// The meta file of a new log stopped between its renames, with no
    /// `meta` (a crash in the rename over it, or before the first one ever
    /// landed): the next open takes `meta.next`, so another segment size is
    /// still refused.
    #[test]
    fn test_a_lost_meta_name_is_taken_from_meta_next() {
        let dir = tempfile::tempdir().unwrap();
        steps::stop_the_next_small_file_write();
        assert!(SegmentedStore::open(dir.path(), 16).is_err());
        assert!(!dir.path().join(META_FILE).exists());
        assert!(dir.path().join(META_NEXT_FILE).exists());

        assert!(matches!(
            SegmentedStore::open(dir.path(), 32),
            Err(WalError::Corruption { offset: 0, .. })
        ));
        assert_eq!(read_meta_file(dir.path()).unwrap(), Some(16));
        assert!(!dir.path().join(META_NEXT_FILE).exists());
        drop(SegmentedStore::open(dir.path(), 16).unwrap());
    }

    #[test]
    fn test_segment_name_roundtrips() {
        assert_eq!(segment_name(0), "00000000000000000000.wal");
        assert_eq!(segment_name(42), "00000000000000000042.wal");
        assert_eq!(
            parse_segment_name(OsStr::new("00000000000000000042.wal")),
            Some(42)
        );
        assert_eq!(parse_segment_name(OsStr::new("README.md")), None);
        assert_eq!(parse_segment_name(OsStr::new("42.wal")), None);
        assert_eq!(
            parse_segment_name(OsStr::new("0000000000000000004x.wal")),
            None
        );
    }

    #[test]
    fn test_write_read_within_one_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        store.write_at(0, b"hello").unwrap();
        store.sync().unwrap();

        let mut buf = [0u8; 5];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        assert_eq!(store.len().unwrap(), 5);
    }

    #[test]
    fn test_write_spans_segment_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // 8-byte segments force a 12-byte write to span two segments.
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        store.write_at(0, b"ABCDEFGHIJKL").unwrap(); // 12 bytes -> segments 0 and 1
        store.sync().unwrap();

        // Two segment files exist.
        assert!(dir.path().join("00000000000000000000.wal").exists());
        assert!(dir.path().join("00000000000000000001.wal").exists());

        let mut buf = [0u8; 12];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 12);
        assert_eq!(&buf, b"ABCDEFGHIJKL");
    }

    #[test]
    fn test_read_at_arbitrary_offset_across_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 4).unwrap();
        store.write_at(0, b"0123456789").unwrap();
        let mut buf = [0u8; 5];
        let n = store.read_at(3, &mut buf).unwrap(); // spans segments 0,1,2
        assert_eq!(n, 5);
        assert_eq!(&buf, b"34567");
    }

    #[test]
    fn test_reopen_reports_correct_length() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 8).unwrap();
            store.write_at(0, b"ABCDEFGHIJKLM").unwrap(); // 13 bytes -> segs 0(full),1(partial)
            store.sync().unwrap();
            assert_eq!(store.len().unwrap(), 13);
        }
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        assert_eq!(store.len().unwrap(), 13);
        let mut buf = [0u8; 13];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 13);
        assert_eq!(&buf, b"ABCDEFGHIJKLM");
    }

    #[test]
    fn test_truncate_removes_later_segments() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        store.write_at(0, &[0xAB; 30]).unwrap(); // segments 0..=3
        store.sync().unwrap();
        assert!(dir.path().join("00000000000000000003.wal").exists());

        store.truncate(10).unwrap(); // keep segment 0 (full) + 2 bytes of segment 1
        assert_eq!(store.len().unwrap(), 10);
        assert!(dir.path().join("00000000000000000001.wal").exists());
        assert!(!dir.path().join("00000000000000000002.wal").exists());
        assert!(!dir.path().join("00000000000000000003.wal").exists());

        let mut buf = [0u8; 16];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 10);
    }

    #[test]
    fn test_a_short_segment_before_the_last_reads_as_zeros() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SegmentedStore::open(dir.path(), 8).unwrap();
            store.write_at(0, b"abcdefghijklmnopqrst").unwrap();
            store.sync().unwrap();
        }
        // A power cut took the last two bytes of segment 1 (`op`), while
        // segment 2 reached the disk.
        let middle = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(segment_name(1)))
            .unwrap();
        middle.set_len(6).unwrap();
        drop(middle);
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        assert_eq!(store.len().unwrap(), 20);
        let mut buf = [0xFFu8; 20];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 20);
        assert_eq!(&buf, b"abcdefghijklmn\0\0qrst");

        // A missing segment file still ends the read.
        std::fs::remove_file(dir.path().join(segment_name(1))).unwrap();
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 8);
    }

    #[test]
    fn test_read_past_end_is_short() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 8).unwrap();
        store.write_at(0, b"abc").unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(store.read_at(0, &mut buf).unwrap(), 3);
        assert_eq!(store.read_at(100, &mut buf).unwrap(), 0);
    }

    #[test]
    fn test_the_synced_mark_is_kept_across_opens() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.synced_to().unwrap(), 0, "no mark yet");
        assert!(!dir.path().join(SYNCED_FILE).exists());

        store.write_at(0, &[1; 40]).unwrap();
        store.sync().unwrap();
        store.mark_synced(40).unwrap();
        assert_eq!(store.synced_to().unwrap(), 40);
        drop(store);
        assert_eq!(
            fs::metadata(dir.path().join(SYNCED_FILE)).unwrap().len(),
            HEAD_FILE_LEN as u64
        );

        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.synced_to().unwrap(), 40);
        assert_eq!(store.len().unwrap(), 40, "the mark is not a segment");
    }

    #[test]
    fn test_a_damaged_synced_mark_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 40]).unwrap();
        store.sync().unwrap();
        store.mark_synced(40).unwrap();
        drop(store);

        // One byte of the offset flipped: the checksum no longer matches.
        let path = dir.path().join(SYNCED_FILE);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 0xFF;
        fs::write(&path, &bytes).unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.synced_to().unwrap(), 0);
        drop(store);

        // Cut short, as a torn write would leave it.
        fs::write(&path, &bytes[..5]).unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.synced_to().unwrap(), 0);
    }

    /// The mark is lowered, and flushed, before anything is cut: what is
    /// written past the cut afterwards must not be covered by it.
    #[test]
    fn test_a_cut_below_the_mark_lowers_it_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 64]).unwrap();
        store.sync().unwrap();
        store.mark_synced(64).unwrap();
        let _ = steps::take();

        store.truncate(20).unwrap();
        assert_eq!(
            steps::take(),
            [
                Step::MarkLowered(20),
                Step::Removed(3),
                Step::Removed(2),
                Step::DirectoryFlushed,
                Step::CutFlushed(1, 4),
            ]
        );
        assert_eq!(store.synced_to().unwrap(), 20);
        drop(store);
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        assert_eq!(store.synced_to().unwrap(), 20);
    }

    #[test]
    fn test_a_cut_at_or_above_the_mark_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 16).unwrap();
        store.write_at(0, &[1; 64]).unwrap();
        store.sync().unwrap();
        store.mark_synced(20).unwrap();
        let _ = steps::take();

        store.truncate(40).unwrap();
        assert!(!steps::take().contains(&Step::MarkLowered(40)));
        assert_eq!(store.synced_to().unwrap(), 20);
    }

    /// The raw `synced` file of `dir`.
    fn synced_bytes(dir: &Path) -> Vec<u8> {
        std::fs::read(dir.join(SYNCED_FILE)).unwrap()
    }

    #[test]
    fn test_an_exact_mark_reads_back_and_shows_older_builds_a_mark_of_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        assert_eq!(store.synced_mark().unwrap(), SyncedMark::None);
        store.write_at(0, &[7; 40]).unwrap();
        store.sync().unwrap();
        store.mark_synced_exactly(40).unwrap();
        let bytes = synced_bytes(dir.path());
        assert_eq!(bytes[..12], marker(1));
        assert_eq!(bytes[12..24], marker(40));
        assert_eq!(bytes[24..], [0; SYNCED_FILE_LEN - 24]);
        drop(store);
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        assert_eq!(store.synced_mark().unwrap(), SyncedMark::Exact(40));
        assert_eq!(store.synced_to().unwrap(), 40);
    }

    /// What 1.6 to 1.8 write over an exact mark, and a mark torn at any byte.
    #[test]
    fn test_only_a_whole_exact_mark_is_taken_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SYNCED_FILE);
        let exact = [marker(1), marker(40)].concat();
        for end in [0u64, 8, 40, 41] {
            let mut bytes = exact.clone();
            bytes[..12].copy_from_slice(&marker(end));
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(
                read_synced_file(dir.path()).unwrap(),
                SyncedMark::AtLeast(end)
            );
        }
        let next = [marker(1), marker(1_000_000_007)].concat();
        for torn in 1..24 {
            let mut bytes = exact.clone();
            bytes[..torn].copy_from_slice(&next[..torn]);
            std::fs::write(&path, &bytes).unwrap();
            let want = match torn {
                // The first twelve bytes are the same in both.
                1..=12 => SyncedMark::Exact(40),
                _ => SyncedMark::None,
            };
            assert_eq!(read_synced_file(dir.path()).unwrap(), want, "{torn} bytes");
            std::fs::write(&path, &exact[..torn]).unwrap();
            assert_eq!(
                read_synced_file(dir.path()).unwrap(),
                SyncedMark::None,
                "{torn} bytes and no more"
            );
        }
    }

    /// The file can hold the new mark and the store not know: the write went
    /// through and its flush failed. A cut then lowers it all the same.
    #[test]
    fn test_a_cut_lowers_a_mark_whose_flush_had_failed() {
        for exact in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = SegmentedStore::open(dir.path(), 64).unwrap();
            let mark = |offset| {
                if exact {
                    store.mark_synced_exactly(offset)
                } else {
                    store.mark_synced(offset)
                }
            };
            store.write_at(0, &[7; 100]).unwrap();
            store.sync().unwrap();
            mark(20).unwrap();
            steps::fail_the_next_small_file_flush();
            assert!(mark(100).is_err());
            store.truncate(40).unwrap();
            // Down to what was known before, never up to the cut.
            let want = if exact {
                SyncedMark::Exact(20)
            } else {
                SyncedMark::AtLeast(20)
            };
            assert_eq!(read_synced_file(dir.path()).unwrap(), want);
        }
    }

    /// If the power goes between the mark and the cut, the next open has to
    /// come to the same answer, so an exact mark stays one.
    #[test]
    fn test_a_cut_below_an_exact_mark_leaves_an_exact_mark() {
        let dir = tempfile::tempdir().unwrap();
        let store = SegmentedStore::open(dir.path(), 64).unwrap();
        store.write_at(0, &[7; 100]).unwrap();
        store.sync().unwrap();
        store.mark_synced_exactly(100).unwrap();
        store.truncate(40).unwrap();
        assert_eq!(read_synced_file(dir.path()).unwrap(), SyncedMark::Exact(40));
    }

    /// The mark an open finds may have reached the cache and not the disk: a
    /// process can end between its write and its flush.
    #[test]
    fn test_an_exact_mark_is_written_again_when_it_is_the_one_found() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let store = SegmentedStore::open(dir.path(), 64).unwrap();
            steps::fail_the_next_small_file_flush();
            assert!(store.mark_synced_exactly(0).is_err());
            store.mark_synced_exactly(0).unwrap();
        }
    }

    /// The name of the mark's file is flushed at open, before anything can be
    /// appended: the first sync finds no name left to flush.
    #[test]
    fn test_an_open_flushes_the_name_of_the_mark_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::WalConfig::new().with_open_policy(crate::OpenPolicy::CutUnsynced);
        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        assert!(dir_flushes::take().contains(&dir.path().to_path_buf()));
        wal.sync().unwrap();
        assert_eq!(dir_flushes::take(), Vec::<PathBuf>::new());
    }

    /// A mark that fails fails the sync, and nothing is acknowledged after it.
    #[test]
    fn test_a_sync_whose_mark_fails_fails_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::WalConfig::new().with_open_policy(crate::OpenPolicy::CutUnsynced);
        let wal = crate::Wal::open_segmented_with(dir.path(), 64, config).unwrap();
        let _ = wal.append_and_sync(b"one").unwrap();
        let _ = wal.append(b"two").unwrap();
        steps::fail_the_next_small_file_flush();
        assert!(wal.sync().is_err());
        assert!(wal.sync().is_err(), "a retry must not acknowledge it");
        assert!(wal.append_and_sync(b"three").is_err());
    }
}
