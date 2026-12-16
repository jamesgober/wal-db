//! Log configuration.

/// The default maximum record size: 64 MiB.
///
/// Generous enough for any realistic single record, small enough that a
/// corrupt length prefix cannot request a wild allocation.
const DEFAULT_MAX_RECORD_SIZE: u32 = 64 * 1024 * 1024;

/// How [`Wal::iter`](crate::Wal::iter) reacts to a damaged record.
///
/// This governs *iteration*, not what [`Wal::open`](crate::Wal::open) does with
/// damage it finds while opening; that is [`OpenPolicy`]. It matters when a
/// record in the middle of an already-recovered log is damaged — bit rot, say —
/// and you are reading the log back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecoveryPolicy {
    /// Stop at the first damaged record: yield it as a single
    /// [`WalError::Corruption`](crate::WalError::Corruption), then end.
    ///
    /// The default, and the right choice for an append-only log, where a damaged
    /// record means everything after it is untrustworthy.
    StopAtFirstError,

    /// Skip past a damaged record and keep going, for forensic or partial
    /// recovery.
    ///
    /// Each damaged record is still yielded as a
    /// [`WalError::Corruption`](crate::WalError::Corruption) — the loss is never
    /// silent — but iteration then resumes at the next record. This is only
    /// possible while a damaged record's length prefix is intact enough to locate
    /// the next one; a record whose length itself is unreadable (a short read, or
    /// a length past the maximum) still stops iteration, because there is no way
    /// to know where the following record begins.
    SkipBadRecords,
}

/// What opening a log does when its scan stops before the end of the store.
///
/// Opening a log scans it from the head and stops at the first record that is
/// incomplete or fails its checksum. Nothing from that point on is part of the
/// recovered log. The policy decides whether those bytes may be cut.
///
/// The common cause is a torn tail: a crash partway through an append, leaving
/// a final record that was never acknowledged durable. Cutting it loses nothing
/// the caller was promised. The other cause is damage in the middle of the log
/// (bit rot, a bad sector, a missing segment file), where the records after the
/// damage are intact and were acknowledged. Cutting those loses committed data.
/// [`TruncateTail`](OpenPolicy::TruncateTail) cuts in both cases;
/// [`Strict`](OpenPolicy::Strict) cuts only in the first.
///
/// Set it with [`WalConfig::with_open_policy`]. Under either policy,
/// [`Wal::truncated_on_open`](crate::Wal::truncated_on_open) reports how many
/// bytes were cut.
///
/// # Examples
///
/// ```
/// use wal_db::{OpenPolicy, Wal, WalConfig, WalError};
///
/// # fn main() -> Result<(), WalError> {
/// # let dir = tempfile::tempdir().map_err(WalError::from)?;
/// # let path = dir.path().join("log.wal");
/// // Three records, then damage in the second one's payload.
/// let wal = Wal::open(&path)?;
/// wal.append(b"first")?;
/// let second = wal.append(b"second")?;
/// wal.append(b"third")?;
/// wal.sync()?;
/// drop(wal);
/// let mut bytes = std::fs::read(&path).map_err(WalError::from)?;
/// bytes[second.get() as usize + 8] ^= 0xFF;
/// std::fs::write(&path, &bytes).map_err(WalError::from)?;
///
/// // Strict open refuses, because an intact record follows the damage, and
/// // leaves the file as it was.
/// let strict = WalConfig::new().with_open_policy(OpenPolicy::Strict);
/// let refused = Wal::open_with(&path, strict);
/// assert!(matches!(refused, Err(WalError::Corruption { offset: 13, .. })));
/// assert_eq!(std::fs::read(&path).map_err(WalError::from)?, bytes);
///
/// // The default cuts the log at the damage, intact third record included.
/// let wal = Wal::open(&path)?;
/// assert_eq!(wal.truncated_on_open(), 27);
/// assert_eq!(wal.iter()?.count(), 1);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenPolicy {
    /// Cut everything from the first damaged record to the end, then open.
    ///
    /// The default, and the behaviour of every 1.0 release. A torn tail is cut
    /// and the log opens with a clean append boundary. Damage in the middle of
    /// the log is cut the same way, together with every intact record after it.
    ///
    /// # Damage at the start of a log
    ///
    /// When the first record is the one that does not verify, cutting would
    /// empty the log, so both policies refuse with
    /// [`WalError::Corruption`](crate::WalError::Corruption): what is there
    /// may be no log at all. The exception (since 1.8.1) is a record that
    /// ends exactly where the store ends. That is the last write, cut short
    /// by a power loss after the file had grown, and it is cut like any other
    /// damaged final record. So damage to the only record of a log, synced or
    /// not, is cut too, unless the store knows the record was on the disk
    /// ([`WalStore::synced_to`](crate::WalStore::synced_to)): then it is
    /// refused. A single-file log keeps no such mark. A segmented log's is
    /// brought up at every open and every 8 MiB after that.
    /// [`Wal::truncated_on_open`](crate::Wal::truncated_on_open) reports what
    /// was cut.
    ///
    /// Since 1.8.2 the same holds for several records appended before the first
    /// sync of a log and all cut short: when the length fields lead from record
    /// to record to the end of the store, and no intact record follows, all of
    /// it is cut. So a log whose every record is damaged is cut too, under the
    /// same condition about what the store knows. Two states that a power loss
    /// can leave are still refused, because a damaged log can look the same: an
    /// intact record behind the torn one, and a hole where the next record's
    /// header should be with more bytes behind it.
    TruncateTail,

    /// Cut a damaged final record, but refuse to open if intact data follows the
    /// damage.
    ///
    /// When the scan stops at a damaged record, every byte offset after it is
    /// checked for the start of an intact record: a full header, a length within
    /// [`WalConfig::max_record_size`], the whole payload present, and a matching
    /// checksum. Every offset is tried because the damage may be in the length
    /// field, which leaves the next record's position unknown. If none is found,
    /// the damage is a torn tail and is cut as under
    /// [`TruncateTail`](OpenPolicy::TruncateTail). If one is found, or the store
    /// cannot read back bytes it reports holding (a missing segment file, say),
    /// opening fails with [`WalError::Corruption`](crate::WalError::Corruption)
    /// at the damaged record's offset and the store is not modified.
    ///
    /// A record rejected only because its length is above
    /// [`WalConfig::max_record_size`] (a log written with a larger limit) is also
    /// refused when the rest of it is intact, last record or not, rather than
    /// cut as a torn tail. Checking it costs one read of that record.
    ///
    /// # When it refuses a log that was only torn
    ///
    /// The check cannot tell damage from a crash that left a later record
    /// complete behind an incomplete earlier one. That happens when several
    /// appends are in flight together and the process stops before they all
    /// finish: concurrent appenders, or several appends before one sync with
    /// write-back persisting them out of order. None of those records was
    /// acknowledged durable, but strict open refuses anyway. Group commit with
    /// several writers is what usually leads there. A segmented log flushes
    /// its files oldest first (since 1.8.2), which makes it rarer for a group
    /// that fills more than one file and does not rule it out. It is exact for a
    /// log written one record at a time, each made durable
    /// ([`append_and_sync`](crate::Wal::append_and_sync), or `append` then
    /// `sync`) before the next is appended. Two rarer cases also refuse: a torn
    /// record whose payload itself contains a framed record, and random bytes
    /// matching a checksum by chance (about one in 2^32 per offset whose length
    /// field is plausible). Every refusal fails closed: nothing is cut.
    ///
    /// To recover from such a refusal, first copy the log. Open the copy with
    /// [`TruncateTail`](OpenPolicy::TruncateTail), which cuts from the damaged
    /// record on, and compare what is left with what your program knows was
    /// acknowledged. Replace the original only when nothing is missing: if the
    /// damage was real, acknowledged records after it are cut as well.
    ///
    /// # Cost
    ///
    /// Nothing on a log that opens clean. When there is damage, one pass over
    /// the bytes after it: a few nanoseconds per byte, plus a checksum for each
    /// offset whose length field is plausible. A candidate that fits in the
    /// 64 KiB read window is checksummed from it; a longer one is checked from
    /// prefix checksums kept every 4 KiB, so its cost does not grow with its
    /// length. Memory: the window, plus 4 bytes per 4 KiB scanned.
    Strict,

    /// Cut damage only where nothing was acknowledged, and refuse it anywhere
    /// else. For a segmented log. Since 1.9.
    ///
    /// [`Strict`](OpenPolicy::Strict) refuses a log when a power loss tears a
    /// group of appends and keeps a later record of it whole, because it
    /// cannot tell that from real damage. This policy can. The log writes down
    /// how far it is synced at **every** sync, before that sync returns, so
    /// the next open knows where the acknowledged records end:
    ///
    /// - Damage at or past that mark belongs to appends no sync had covered.
    ///   It is cut, with everything after it, and the log opens.
    /// - Damage below the mark, or a log that ends below it, means a record
    ///   that had reached the disk is gone. The open fails with
    ///   [`WalError::Corruption`](crate::WalError::Corruption) and nothing is
    ///   changed. That includes a damaged last record, which `Strict` cuts.
    ///
    /// Choosing the policy is the whole setting: it decides how the log opens
    /// and turns on the mark at every sync. If the mark cannot be written or
    /// flushed, the sync fails and the handle stops, as for a failed flush of
    /// the records.
    ///
    /// # When it opens the log as `Strict` does
    ///
    /// Whenever the mark does not prove where the acknowledged records end:
    ///
    /// - The first open after another policy or an older wal-db wrote to the
    ///   log. Every build from 1.6 on leaves a trace that says so. The open
    ///   then sets its own mark, and the one after it has the full answer.
    /// - There is no mark, or it does not verify.
    /// - The store keeps none: a single file, or a custom
    ///   [`WalStore`](crate::WalStore) without
    ///   [`synced_mark`](crate::WalStore::synced_mark).
    ///
    /// So these are still possible, and none of them is a fault in the log:
    ///
    /// - A power loss that tears the mark itself, while another thread's
    ///   append is torn too, can be refused. The mark is 24 bytes in one
    ///   sector, so it takes a disk that tears inside a sector, and a thread
    ///   that appends while another one syncs.
    /// - If the mark and the last acknowledged record are both damaged, that
    ///   record is cut, as under `Strict`.
    ///
    /// # Going back to an older wal-db
    ///
    /// 1.6 to 1.8 open the log as they always did. The first such open writes
    /// the whole log to disk again, once, because the mark tells them nothing;
    /// for the same reason it cuts a log whose only record is damaged, where
    /// it might have refused it. **Never open such a log with a wal-db older
    /// than 1.6.** It ignores the mark, so a later open under this policy
    /// could cut records the older build had acknowledged.
    ///
    /// When you copy the files of a log that is in use, copy `synced` last.
    /// Copied first, it lies behind the records copied after it.
    ///
    /// # Cost
    ///
    /// One more write of 24 bytes and one more flush, of a small file, for
    /// each flush of the log. Syncs that share a flush share this one too.
    /// Nothing per append, and nothing at all under the other policies.
    /// `docs/BENCHMARKS.md` has the numbers.
    ///
    /// ```
    /// use wal_db::{OpenPolicy, Wal, WalConfig};
    /// # fn main() -> Result<(), wal_db::WalError> {
    /// # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
    /// let config = WalConfig::new().with_open_policy(OpenPolicy::CutUnsynced);
    /// let wal = Wal::open_segmented_with(dir.path(), 16 * 1024 * 1024, config)?;
    /// let _ = wal.append_and_sync(b"acknowledged")?;
    /// # Ok(())
    /// # }
    /// ```
    CutUnsynced,
}

/// Tunable parameters for a [`Wal`](crate::Wal).
///
/// `WalConfig` is a builder. Construct it with [`WalConfig::new`] (or
/// [`Default`]), set the parameters you care about with the `with_*` methods,
/// and pass it to [`Wal::open_with`](crate::Wal::open_with) or
/// [`Wal::with_store_and_config`](crate::Wal::with_store_and_config). The
/// builder methods take and return `self`, so they chain.
///
/// New parameters are added here as later milestones land (segment size, sync
/// policy, group-commit window). The builder shape means those additions do not
/// break existing call sites.
///
/// # Examples
///
/// ```
/// use wal_db::WalConfig;
///
/// // Cap records at 1 MiB instead of the 64 MiB default.
/// let config = WalConfig::new().with_max_record_size(1024 * 1024);
/// assert_eq!(config.max_record_size(), 1024 * 1024);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalConfig {
    max_record_size: u32,
    recovery_policy: RecoveryPolicy,
    open_policy: OpenPolicy,
    secure_delete: bool,
    lock: bool,
}

impl WalConfig {
    /// Start from the defaults.
    ///
    /// The only default that matters today is a 64 MiB maximum record size.
    ///
    /// ```
    /// use wal_db::WalConfig;
    /// let config = WalConfig::new();
    /// assert_eq!(config.max_record_size(), 64 * 1024 * 1024);
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        WalConfig {
            max_record_size: DEFAULT_MAX_RECORD_SIZE,
            recovery_policy: RecoveryPolicy::StopAtFirstError,
            open_policy: OpenPolicy::TruncateTail,
            secure_delete: false,
            lock: false,
        }
    }

    /// Set the largest record the log will accept, in bytes.
    ///
    /// [`Wal::append`](crate::Wal::append) rejects any record larger than this
    /// with [`WalError::RecordTooLarge`](crate::WalError::RecordTooLarge), and
    /// recovery rejects any on-disk length prefix that claims to be larger
    /// before reading the payload. That second use is the security-relevant one:
    /// it bounds the allocation a corrupt or hostile log can request.
    ///
    /// ```
    /// use wal_db::WalConfig;
    /// let config = WalConfig::new().with_max_record_size(4096);
    /// assert_eq!(config.max_record_size(), 4096);
    /// ```
    #[must_use]
    pub const fn with_max_record_size(mut self, bytes: u32) -> Self {
        self.max_record_size = bytes;
        self
    }

    /// The configured maximum record size, in bytes.
    #[must_use]
    pub const fn max_record_size(self) -> u32 {
        self.max_record_size
    }

    /// Set how iteration reacts to a damaged record.
    ///
    /// Defaults to [`RecoveryPolicy::StopAtFirstError`].
    ///
    /// ```
    /// use wal_db::{RecoveryPolicy, WalConfig};
    /// let config = WalConfig::new().with_recovery_policy(RecoveryPolicy::SkipBadRecords);
    /// assert_eq!(config.recovery_policy(), RecoveryPolicy::SkipBadRecords);
    /// ```
    #[must_use]
    pub const fn with_recovery_policy(mut self, policy: RecoveryPolicy) -> Self {
        self.recovery_policy = policy;
        self
    }

    /// The configured recovery policy.
    #[must_use]
    pub const fn recovery_policy(self) -> RecoveryPolicy {
        self.recovery_policy
    }

    /// Set what opening the log does with damage it finds.
    ///
    /// Defaults to [`OpenPolicy::TruncateTail`]. Use [`OpenPolicy::Strict`]
    /// when a damaged record in the middle of the log must stop the open
    /// instead of cutting the intact records after it, and
    /// [`OpenPolicy::CutUnsynced`] when, besides that, a group of appends torn
    /// by a power loss must not stop it. That one also makes every sync write
    /// and flush a mark.
    ///
    /// ```
    /// use wal_db::{OpenPolicy, WalConfig};
    /// let config = WalConfig::new().with_open_policy(OpenPolicy::Strict);
    /// assert_eq!(config.open_policy(), OpenPolicy::Strict);
    /// ```
    #[must_use]
    pub const fn with_open_policy(mut self, policy: OpenPolicy) -> Self {
        self.open_policy = policy;
        self
    }

    /// The configured open policy.
    #[must_use]
    pub const fn open_policy(self) -> OpenPolicy {
        self.open_policy
    }

    /// Overwrite the bytes the log drops with zeros, and flush them, before
    /// they are freed: the records below the head that
    /// [`Wal::truncate_before`](crate::Wal::truncate_before) drops, and the
    /// bytes a cut removes ([`Wal::truncate_after`](crate::Wal::truncate_after),
    /// and a torn tail cut at open). Off by default.
    ///
    /// It applies to the store [`Wal::open_with`](crate::Wal::open_with) or
    /// [`Wal::open_segmented_with`](crate::Wal::open_segmented_with) opens.
    /// A store handed to
    /// [`Wal::with_store_and_config`](crate::Wal::with_store_and_config)
    /// keeps its own setting
    /// ([`SegmentedStore::with_secure_delete`](crate::SegmentedStore::with_secure_delete),
    /// [`FileStore::with_secure_delete`](crate::FileStore::with_secure_delete)).
    ///
    /// An iterator still reading below the new head while `truncate_before`
    /// runs meets the zeros and returns
    /// [`WalError::Corruption`](crate::WalError::Corruption) there: run
    /// prefix drops and such reads one at a time.
    ///
    /// The cost is about one more write of every byte the log drops, flushed,
    /// paid by the call that drops it; appends and reads are unchanged. On a
    /// file system that writes in place the old bytes are gone once the zeros
    /// are flushed. A copy-on-write file system, a disk that remaps blocks
    /// (SSD wear levelling), or a snapshot may still keep them.
    ///
    /// ```
    /// use wal_db::WalConfig;
    /// let config = WalConfig::new().with_secure_delete(true);
    /// assert!(config.secure_delete());
    /// ```
    #[must_use]
    pub const fn with_secure_delete(mut self, on: bool) -> Self {
        self.secure_delete = on;
        self
    }

    /// Whether dropped bytes are overwritten before they are freed.
    #[must_use]
    pub const fn secure_delete(self) -> bool {
        self.secure_delete
    }

    /// Take a single-writer lock at open, so a second open of the same log
    /// fails with [`WalError::Locked`](crate::WalError::Locked) while this one
    /// is open. Off by default.
    ///
    /// Two handles appending to one log write over each other's records,
    /// because each keeps its own idea of where the log ends. Nothing in the
    /// files can catch that afterwards. With the lock, the second
    /// [`Wal::open_with`](crate::Wal::open_with) or
    /// [`Wal::open_segmented_with`](crate::Wal::open_segmented_with) is
    /// refused before it reads or changes anything, whether it runs in
    /// another process or this one.
    ///
    /// The lock is a file next to the log: `<file>.lock` (the log's name with
    /// `.lock` added) for a single-file log, `LOCK` in a segmented log's
    /// directory. It is taken before recovery and held until the
    /// [`Wal`](crate::Wal) is dropped. The file stays, except with the Unix
    /// fallback described below, which removes it. It is advisory: only
    /// opens that ask for it are stopped. The operating system lets go of it
    /// when the process ends, however it ends.
    ///
    /// Built with Rust 1.89 or later it is the standard library's file lock
    /// (`flock` on Unix, `LockFileEx` on Windows). Older compilers, down to
    /// the 1.85 MSRV, get a fallback: on Windows the lock file is opened with
    /// no sharing, which holds the same way; on Unix the lock file names the
    /// owner's process id, a lock left by a process that has ended is taken
    /// over, and two processes taking over the same stale lock at once are
    /// not kept apart.
    ///
    /// A store handed to
    /// [`Wal::with_store_and_config`](crate::Wal::with_store_and_config) is
    /// not locked: the caller opened it. Builds with `--cfg outage` (crash
    /// tests on a simulated disk) take no lock.
    ///
    /// The cost is one file opened, locked and written at open, and one file
    /// handle held while the log is open. Appends, syncs and reads are
    /// unchanged.
    ///
    /// ```
    /// use wal_db::{Wal, WalConfig, WalError};
    /// # fn main() -> Result<(), WalError> {
    /// # let dir = tempfile::tempdir().map_err(WalError::from)?;
    /// # let path = dir.path().join("log.wal");
    /// let config = WalConfig::new().with_lock(true);
    /// let wal = Wal::open_with(&path, config)?;
    /// assert!(matches!(
    ///     Wal::open_with(&path, config),
    ///     Err(WalError::Locked { .. })
    /// ));
    /// drop(wal);
    /// let _again = Wal::open_with(&path, config)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub const fn with_lock(mut self, on: bool) -> Self {
        self.lock = on;
        self
    }

    /// Whether an open takes the single-writer lock.
    #[must_use]
    pub const fn lock(self) -> bool {
        self.lock
    }
}

impl Default for WalConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_max_record_size_is_64_mib() {
        assert_eq!(WalConfig::new().max_record_size(), 64 * 1024 * 1024);
        assert_eq!(WalConfig::default().max_record_size(), 64 * 1024 * 1024);
    }

    #[test]
    fn test_with_max_record_size_overrides_default() {
        let config = WalConfig::new().with_max_record_size(123);
        assert_eq!(config.max_record_size(), 123);
    }

    #[test]
    fn test_default_open_policy_truncates_the_tail() {
        assert_eq!(WalConfig::new().open_policy(), OpenPolicy::TruncateTail);
        assert_eq!(WalConfig::default().open_policy(), OpenPolicy::TruncateTail);
    }

    #[test]
    fn test_with_open_policy_leaves_other_settings_alone() {
        let config = WalConfig::new().with_open_policy(OpenPolicy::Strict);
        assert_eq!(config.open_policy(), OpenPolicy::Strict);
        assert_eq!(config.recovery_policy(), RecoveryPolicy::StopAtFirstError);
        assert_eq!(config.max_record_size(), 64 * 1024 * 1024);
    }

    #[test]
    fn test_config_is_copy_and_eq() {
        let a = WalConfig::new().with_max_record_size(10);
        let b = a;
        assert_eq!(a, b);
    }
}
