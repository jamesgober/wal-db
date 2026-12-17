//! Group-commit coordination.
//!
//! The append path is lock-free: a writer reserves a byte range with one atomic
//! step and writes its record into that range, concurrently with other writers.
//! That leaves two jobs this module owns:
//!
//! 1. **The contiguous-written watermark.** Writers finish out of order — a
//!    writer that reserved a later range can complete before one that reserved an
//!    earlier range. A record is only *recoverable* once every byte before it is
//!    written, because recovery stops at the first gap. So durability is defined
//!    against the highest offset below which there are no gaps, not against the
//!    reservation tail.
//!
//! 2. **Group commit.** When several threads call `sync` at once, only one of
//!    them should issue the fsync; the rest wait for it and return. This is the
//!    throughput multiplier that makes a WAL viable: N commits, one flush.
//!
//! Both are handled by a single short critical section. The expensive work —
//! framing, the write syscall, the fsync itself — happens outside the lock; the
//! lock only orders the watermark update and elects the fsync leader.

use std::{collections::BTreeMap, io};

use crate::{
    error::{Result, WalError},
    store::WalStore,
    sync::{Condvar, Mutex, MutexGuard},
};

/// How much more of the log has to be durable before the store is told
/// again how far it is synced. The next open writes again whatever lies past
/// the last mark, so this bounds that work; the price is one small write and
/// flush each time the mark moves.
pub(crate) const MARK_EVERY: u64 = 8 * 1024 * 1024;

/// Coordinates the durable watermark and group commit for one log.
#[derive(Debug)]
pub(crate) struct Commit {
    state: Mutex<State>,
    cond: Condvar,
    /// See [`MARK_EVERY`]; smaller in tests.
    mark_every: u64,
    /// The mark is moved at every sync, and a sync whose mark cannot be
    /// written fails: no acknowledged record ever lies past the mark.
    exact: bool,
}

#[derive(Debug)]
struct State {
    /// Highest offset below which every byte is written (no gaps).
    committed: u64,
    /// Where the last record below `committed` starts, if there is one. The
    /// open scan knows it, and every completed write is one record, so it is
    /// kept here for free and the last record can be read without a scan.
    last: Option<u64>,
    /// Highest offset below which every byte is on stable storage.
    durable: u64,
    /// Completed writes that are not yet contiguous with `committed`, keyed by
    /// start offset. Drained into `committed` as the gaps before them fill.
    pending: BTreeMap<u64, u64>,
    /// Whether a thread is currently inside the fsync syscall as the leader.
    syncing: bool,
    /// Number of threads waiting on `cond`, so appenders can skip the notify
    /// when nobody is listening — the common case during a burst of appends.
    waiters: usize,
    /// Offset of the first failed write, if any. Nothing at or beyond it can be
    /// made durable: the log is effectively truncated here.
    poison: Option<u64>,
    /// A flush failed. The kernel may already have dropped the pages it could
    /// not write and marked them clean, so a later flush can succeed without
    /// them reaching the disk. Nothing past `durable` can be promised again
    /// until the log is reopened. Also set when a truncation fails part-way
    /// (see [`Commit::fail`]), for the same reason: the store no longer holds
    /// what this handle believes it does.
    flush_failed: bool,
    /// The offset last given to [`WalStore::mark_synced`]: never above
    /// `durable`.
    marked: u64,
    /// How many times the store has changed in a way no record's sync is
    /// waiting for: once for the open, which leaves directory names to the
    /// first sync, and once for each dropped prefix that removed files.
    changes: u64,
    /// What `changes` was when the last flush that succeeded began. While it
    /// is behind `changes`, a sync reaches the store even when every record
    /// is already durable. A count and not a flag, so a change made while a
    /// flush runs is left for the next one, and a caller that needs the
    /// flush in flight waits for it.
    flushed: u64,
}

impl Commit {
    /// Create a coordinator whose watermarks start at `recovered` — the end of
    /// the last intact record found on open.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn new(recovered: u64) -> Self {
        Commit::opened(recovered, None)
    }

    /// The same, for a log whose open scan found its last intact record
    /// starting at `last`.
    pub(crate) fn opened(recovered: u64, last: Option<u64>) -> Self {
        Commit {
            state: Mutex::new(State {
                committed: recovered,
                last,
                durable: recovered,
                pending: BTreeMap::new(),
                syncing: false,
                waiters: 0,
                poison: None,
                flush_failed: false,
                marked: recovered,
                changes: 1,
                flushed: 0,
            }),
            cond: Condvar::new(),
            mark_every: MARK_EVERY,
            exact: false,
        }
    }

    /// With `exact`, the same with the store's mark moved at every sync.
    pub(crate) fn marking_exactly(self, exact: bool) -> Self {
        Commit { exact, ..self }
    }

    /// Flush the store and, when the mark is kept exact, move it from
    /// `marked` to `end`.
    fn flush<S: WalStore>(&self, store: &S, marked: u64, end: u64) -> Result<()> {
        store.sync()?;
        if self.exact && end != marked {
            store.mark_synced_exactly(end)?;
        }
        Ok(())
    }

    /// The same, telling the store how far it is synced every `mark_every`
    /// bytes.
    #[cfg(all(test, not(loom)))]
    fn with_mark_every(recovered: u64, mark_every: u64) -> Self {
        Commit {
            mark_every,
            ..Commit::opened(recovered, None)
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Record that the write covering `[start, end)` completed successfully.
    pub(crate) fn mark_written(&self, start: u64, end: u64) {
        let mut state = self.lock();
        state.insert_region(start, end);
        if state.waiters > 0 {
            self.cond.notify_all();
        }
    }

    /// Record that the write reserved at `start` failed. The log is poisoned
    /// from there on: recovery will stop at the gap, and syncs covering it error.
    pub(crate) fn mark_failed(&self, start: u64) {
        let mut state = self.lock();
        state.poison = Some(state.poison.map_or(start, |p| p.min(start)));
        if state.waiters > 0 {
            self.cond.notify_all();
        }
    }

    /// The contiguous-written watermark — the end of the readable prefix.
    pub(crate) fn committed(&self) -> u64 {
        self.lock().committed
    }

    /// Where the last record of the readable prefix starts, if it has one.
    pub(crate) fn last(&self) -> Option<u64> {
        self.lock().last
    }

    /// Reset both watermarks to `offset`, discarding any pending out-of-order
    /// completions and clearing a poison. `last` is where the record that
    /// now ends the log starts.
    ///
    /// A failed flush is not cleared: only a reopen does that. The durable
    /// watermark moves down here and never up.
    ///
    /// Used by truncation, which requires exclusive access: no append or sync may
    /// be in flight, so there is nothing to race with and no waiter to strand.
    pub(crate) fn reset(&self, offset: u64, last: Option<u64>) {
        let mut state = self.lock();
        state.committed = offset;
        state.last = last;
        // Not up, either: the kept records may never have been flushed, and
        // `sync_now` says so once they are.
        state.durable = state.durable.min(offset);
        state.pending.clear();
        state.poison = None;
        // The store lowers its own mark before it cuts below it.
        state.marked = state.marked.min(offset);
        self.cond.notify_all();
    }

    /// Record that a truncation failed part-way. The store may have dropped
    /// some of what lay past the cut and kept the rest, so where the log ends
    /// is no longer known to this handle: a record appended now could land
    /// past a hole, and the next open would cut it. Nothing more is promised
    /// until the log is reopened, exactly as after a failed flush.
    pub(crate) fn fail(&self) {
        let mut state = self.lock();
        state.flush_failed = true;
        self.cond.notify_all();
    }

    /// Record that the store changed in a way no record's sync is waiting
    /// for (a dropped prefix removed files), so the next sync reaches the
    /// store even with nothing appended.
    pub(crate) fn note_unflushed(&self) {
        self.lock().changes += 1;
    }

    /// Flush the store now, outside the group-commit protocol (for a
    /// truncation, with writers quiesced). A failure is permanent for this
    /// handle, as in [`sync_to`](Self::sync_to); after an earlier failure it
    /// fails at once.
    pub(crate) fn sync_now<S: WalStore>(&self, store: &S) -> Result<()> {
        let (changes, marked, end) = {
            let state = self.lock();
            if state.flush_failed {
                return Err(failed());
            }
            (state.changes, state.marked, state.committed)
        };
        let result = self.flush(store, marked, end);
        let mut state = self.lock();
        match result {
            Ok(()) => {
                state.flushed = state.flushed.max(changes);
                state.durable = state.durable.max(end);
                if self.exact {
                    state.marked = end;
                }
            }
            Err(_) => state.flush_failed = true,
        }
        result
    }

    /// Make every byte below `target` durable, coalescing concurrent callers
    /// into a single fsync.
    ///
    /// Returns once `target` is on stable storage. If a write below `target`
    /// failed, returns [`WalError::Corruption`] instead — that data cannot be
    /// made durable. After a failed flush or truncation, every target past
    /// the durable watermark returns [`WalError::Io`] until the log is
    /// reopened; waiters must not retry the flush, because a retry can
    /// succeed without the data.
    ///
    /// A target that is already durable returns at once, with one exception:
    /// while the store has something left to flush that no record is waiting
    /// for (see `State::changes`), the call flushes the store first, through
    /// the same leader election, so the store still has one syncer at a time.
    pub(crate) fn sync_to<S: WalStore>(&self, store: &S, target: u64) -> Result<()> {
        let mut state = self.lock();
        loop {
            if let Some(poison) = state.poison {
                if target > poison {
                    return Err(WalError::corruption(
                        poison,
                        "a record write failed; the log is truncated at this offset",
                    ));
                }
            }
            if state.durable >= target && state.flushed >= state.changes {
                return Ok(());
            }
            if state.flush_failed {
                return Err(failed());
            }

            if state.committed >= target && !state.syncing {
                // Become the fsync leader: flush everything contiguously written,
                // not just up to `target`, so one syscall serves later callers too.
                state.syncing = true;
                let flush_to = state.committed;
                let changes = state.changes;
                let marked = state.marked;
                let mark = !self.exact && flush_to.saturating_sub(marked) >= self.mark_every;
                drop(state);

                let result = self.flush(store, marked, flush_to);
                if mark && result.is_ok() {
                    // Still the only thread flushing. If the mark cannot be
                    // written it stays where it was, which is safe: the next
                    // open writes more of the log again.
                    let _ = store.mark_synced(flush_to);
                }

                state = self.lock();
                state.syncing = false;
                match result {
                    Ok(()) => {
                        if state.durable < flush_to {
                            state.durable = flush_to;
                        }
                        if state.flushed < changes {
                            state.flushed = changes;
                        }
                        if mark || self.exact {
                            state.marked = flush_to;
                        }
                        self.cond.notify_all();
                        // Loop: `durable >= target` now holds, so we return.
                    }
                    Err(error) => {
                        state.flush_failed = true;
                        self.cond.notify_all();
                        return Err(error);
                    }
                }
            } else {
                // Either a gap below `target` is still being written, or another
                // thread is the fsync leader. Wait to be woken and re-check.
                state.waiters += 1;
                state = match self.cond.wait(state) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                state.waiters -= 1;
            }
        }
    }
}

/// The error every sync past the durable watermark returns once a flush or a
/// truncation has failed.
fn failed() -> WalError {
    WalError::io(
        "flushing to stable storage",
        io::Error::other("an earlier flush or truncation failed; reopen the log"),
    )
}

impl State {
    /// Fold a completed region into the watermark, advancing `committed` across
    /// any pending regions that are now contiguous.
    fn insert_region(&mut self, start: u64, end: u64) {
        if start == self.committed {
            // Each region is one record, so the last one folded in is the
            // last record of the prefix.
            self.last = Some(start);
            self.committed = end;
            while let Some(next_end) = self.pending.remove(&self.committed) {
                self.last = Some(self.committed);
                self.committed = next_end;
            }
        } else {
            // Out of order: a gap before `start` is still open. Hold the region
            // until the gap fills. (Disjoint reservations guarantee start > committed.)
            let _ = self.pending.insert(start, end);
        }
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::store::MemStore;

    #[test]
    fn test_in_order_completion_advances_committed() {
        let commit = Commit::new(0);
        commit.mark_written(0, 10);
        assert_eq!(commit.committed(), 10);
        commit.mark_written(10, 25);
        assert_eq!(commit.committed(), 25);
    }

    #[test]
    fn test_out_of_order_completion_holds_until_gap_fills() {
        let commit = Commit::new(0);
        // The [10, 25) write finishes before [0, 10): committed must not jump.
        commit.mark_written(10, 25);
        assert_eq!(commit.committed(), 0);
        // Filling the gap merges both regions at once.
        commit.mark_written(0, 10);
        assert_eq!(commit.committed(), 25);
    }

    #[test]
    fn test_the_last_record_follows_the_readable_prefix() {
        let commit = Commit::new(0);
        assert_eq!(commit.last(), None);
        commit.mark_written(0, 10);
        assert_eq!(commit.last(), Some(0));
        // Written out of order: the prefix still ends with the record at 0.
        commit.mark_written(25, 40);
        assert_eq!(commit.last(), Some(0));
        commit.mark_written(40, 44);
        assert_eq!(commit.last(), Some(0));
        // The gap fills, and the prefix now runs to the last of them.
        commit.mark_written(10, 25);
        assert_eq!(commit.last(), Some(40));
        assert_eq!(commit.committed(), 44);

        commit.reset(25, Some(10));
        assert_eq!(commit.last(), Some(10));
        commit.mark_written(25, 30);
        assert_eq!(commit.last(), Some(25));
    }

    #[test]
    fn test_a_failed_write_keeps_the_last_record_below_it() {
        let commit = Commit::opened(30, Some(12));
        assert_eq!(commit.last(), Some(12));
        commit.mark_failed(30);
        // A later record was written, but nothing reads past the gap.
        commit.mark_written(50, 60);
        assert_eq!(commit.last(), Some(12));
    }

    #[test]
    fn test_sync_to_covered_target_is_durable() {
        let store = MemStore::new();
        let commit = Commit::new(0);
        commit.mark_written(0, 32);
        commit.sync_to(&store, 32).unwrap();
        // A second sync to the same target is already satisfied.
        commit.sync_to(&store, 32).unwrap();
    }

    #[test]
    fn test_sync_past_poison_errors() {
        let store = MemStore::new();
        let commit = Commit::new(0);
        commit.mark_written(0, 10);
        commit.mark_failed(10);
        // Below the poison is fine.
        commit.sync_to(&store, 10).unwrap();
        // At or past it is an error.
        let err = commit.sync_to(&store, 11).unwrap_err();
        assert!(matches!(err, WalError::Corruption { .. }));
    }

    /// A store whose first `sync` fails and whose later ones all succeed.
    struct FailsOnce {
        inner: MemStore,
        failed: std::sync::atomic::AtomicBool,
    }

    impl WalStore for FailsOnce {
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
            if self.failed.swap(true, Ordering::SeqCst) {
                Ok(())
            } else {
                Err(WalError::io("flush", std::io::Error::other("injected")))
            }
        }
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
    }

    #[test]
    fn test_failed_flush_is_sticky_past_the_durable_watermark() {
        let store = FailsOnce {
            inner: MemStore::new(),
            failed: std::sync::atomic::AtomicBool::new(false),
        };
        let commit = Commit::new(0);
        commit.mark_written(0, 10);
        assert!(commit.sync_to(&store, 10).is_err());
        // The store would succeed now, but the data may be gone from the cache.
        assert!(matches!(
            commit.sync_to(&store, 10),
            Err(WalError::Io { .. })
        ));
        commit.mark_written(10, 20);
        assert!(commit.sync_to(&store, 20).is_err());
    }

    #[test]
    fn test_failed_flush_keeps_what_was_already_durable() {
        let store = FailsOnce {
            inner: MemStore::new(),
            failed: std::sync::atomic::AtomicBool::new(true), // first sync succeeds
        };
        let commit = Commit::new(0);
        commit.mark_written(0, 10);
        commit.sync_to(&store, 10).unwrap();

        store.failed.store(false, Ordering::SeqCst);
        commit.mark_written(10, 20);
        assert!(commit.sync_to(&store, 20).is_err());

        commit.sync_to(&store, 10).unwrap();
        assert!(commit.sync_to(&store, 20).is_err());
    }

    #[test]
    fn test_reset_does_not_clear_a_failed_flush() {
        let store = FailsOnce {
            inner: MemStore::new(),
            failed: std::sync::atomic::AtomicBool::new(false),
        };
        let commit = Commit::new(0);
        commit.mark_written(0, 10);
        assert!(commit.sync_to(&store, 10).is_err());

        // A truncation back to 5 must not turn 5 into a durable offset.
        commit.reset(5, None);
        assert!(matches!(
            commit.sync_to(&store, 5),
            Err(WalError::Io { .. })
        ));
    }

    /// A store that records what it is told about how far it is synced.
    #[derive(Default)]
    struct Marks {
        inner: MemStore,
        marks: std::sync::Mutex<Vec<u64>>,
        fail_sync: std::sync::atomic::AtomicBool,
    }

    impl Marks {
        fn marks(&self) -> Vec<u64> {
            self.marks.lock().unwrap().clone()
        }
    }

    impl WalStore for Marks {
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
            if self.fail_sync.load(Ordering::SeqCst) {
                Err(WalError::io("flush", std::io::Error::other("injected")))
            } else {
                Ok(())
            }
        }
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }
        fn mark_synced(&self, offset: u64) -> Result<()> {
            self.marks.lock().unwrap().push(offset);
            Ok(())
        }
    }

    #[test]
    fn test_the_store_is_told_how_far_it_is_synced_every_so_often() {
        let store = Marks::default();
        let commit = Commit::with_mark_every(0, 100);

        commit.mark_written(0, 60);
        commit.sync_to(&store, 60).unwrap();
        assert!(store.marks().is_empty(), "60 bytes is not yet 100");

        commit.mark_written(60, 120);
        commit.sync_to(&store, 120).unwrap();
        assert_eq!(store.marks(), [120]);

        commit.mark_written(120, 200);
        commit.sync_to(&store, 200).unwrap();
        assert_eq!(store.marks(), [120], "80 more bytes is not yet 100");

        commit.mark_written(200, 230);
        commit.sync_to(&store, 230).unwrap();
        assert_eq!(store.marks(), [120, 230]);
    }

    #[test]
    fn test_a_log_opened_with_records_counts_from_where_it_was_recovered() {
        let store = Marks::default();
        let commit = Commit::with_mark_every(500, 100);
        commit.mark_written(500, 560);
        commit.sync_to(&store, 560).unwrap();
        assert!(store.marks().is_empty());
    }

    #[test]
    fn test_a_failed_flush_marks_nothing() {
        let store = Marks::default();
        let commit = Commit::with_mark_every(0, 100);
        commit.mark_written(0, 150);
        store.fail_sync.store(true, Ordering::SeqCst);
        assert!(commit.sync_to(&store, 150).is_err());
        assert!(store.marks().is_empty());
    }

    /// With every record durable, the first sync of an open still reaches
    /// the store, once. After that the store is asked again only when
    /// something changed that no record is waiting for.
    #[test]
    fn test_a_sync_with_no_record_reaches_the_store_while_something_is_left() {
        let store = Marks::default();
        let commit = Commit::new(10);

        // The store fails: the only way to see that it was reached.
        store.fail_sync.store(true, Ordering::SeqCst);
        let commit_failing = Commit::new(10);
        assert!(commit_failing.sync_to(&store, 10).is_err());

        store.fail_sync.store(false, Ordering::SeqCst);
        commit.sync_to(&store, 10).unwrap();
        store.fail_sync.store(true, Ordering::SeqCst);
        commit.sync_to(&store, 10).unwrap();

        commit.note_unflushed();
        assert!(commit.sync_to(&store, 10).is_err());
    }

    /// A flush made for a truncation counts: it leaves nothing for the next
    /// sync that carries no record.
    #[test]
    fn test_a_flush_outside_group_commit_leaves_nothing_for_the_next_sync() {
        let store = Marks::default();
        let commit = Commit::new(10);
        commit.sync_now(&store).unwrap();

        store.fail_sync.store(true, Ordering::SeqCst);
        commit.sync_to(&store, 10).unwrap();
    }

    /// The first flush of an open fails with no record waiting. That is a
    /// failed flush like any other: the handle promises nothing again.
    #[test]
    fn test_a_failed_first_flush_with_no_record_fails_the_handle() {
        let store = FailsOnce {
            inner: MemStore::new(),
            failed: std::sync::atomic::AtomicBool::new(false),
        };
        let commit = Commit::new(10);
        assert!(commit.sync_to(&store, 10).is_err());
        // The store would succeed now. It is not asked again.
        assert!(matches!(
            commit.sync_to(&store, 10),
            Err(WalError::Io { .. })
        ));
    }

    #[test]
    fn test_after_a_truncation_the_count_starts_at_the_cut() {
        let store = Marks::default();
        let commit = Commit::with_mark_every(0, 100);
        commit.mark_written(0, 120);
        commit.sync_to(&store, 120).unwrap();
        assert_eq!(store.marks(), [120]);

        commit.reset(50, None);
        commit.mark_written(50, 140);
        commit.sync_to(&store, 140).unwrap();
        assert_eq!(store.marks(), [120], "90 bytes past the cut is not yet 100");

        commit.mark_written(140, 150);
        commit.sync_to(&store, 150).unwrap();
        assert_eq!(store.marks(), [120, 150]);
    }
}
