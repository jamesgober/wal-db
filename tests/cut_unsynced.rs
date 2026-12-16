//! `OpenPolicy::CutUnsynced`: damage no sync had covered is cut, and an
//! acknowledged record is never cut without the open saying so, also when an
//! older wal-db wrote to the log in between.

#![cfg(not(outage))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use wal_db::{Lsn, MemStore, OpenPolicy, Wal, WalConfig, WalError, WalStore};

const SEGMENT: u64 = 1 << 20;
/// A record of [`record`], framed.
const FRAME: u64 = 708;

fn config(policy: OpenPolicy) -> WalConfig {
    WalConfig::new().with_open_policy(policy)
}

fn open(dir: &Path) -> Result<Wal<wal_db::SegmentedStore>, WalError> {
    Wal::open_segmented_with(dir, SEGMENT, config(OpenPolicy::CutUnsynced))
}

fn record(i: u8) -> Vec<u8> {
    vec![i + 1; 700]
}

fn first_segment(dir: &Path) -> PathBuf {
    dir.join(format!("{:020}.wal", 0))
}

/// Change a byte of the record at `lsn`, as a failing disk would.
fn damage(dir: &Path, lsn: u64) {
    let mut bytes = fs::read(first_segment(dir)).unwrap();
    bytes[lsn as usize + 108] ^= 0xFF;
    fs::write(first_segment(dir), bytes).unwrap();
}

/// The open refuses the log at `offset` and changes nothing.
#[track_caller]
fn assert_refused(dir: &Path, offset: u64, why: &str) {
    let before = files(dir);
    match open(dir) {
        Ok(wal) => panic!(
            "opened with {} records after cutting {} bytes",
            wal.iter().unwrap().count(),
            wal.truncated_on_open()
        ),
        Err(WalError::Corruption { offset: at, reason }) => {
            assert_eq!(at, offset, "{reason}");
            assert!(reason.contains(why), "{reason}");
        }
        Err(other) => panic!("{other}"),
    }
    assert_eq!(files(dir), before, "a refused open changed the log");
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, fs::read(entry.path()).unwrap())
        })
        .collect()
}

/// `synced` records, then `unsynced` more that no sync covered.
fn log(dir: &Path, synced: u8, unsynced: u8) {
    let wal = open(dir).unwrap();
    for i in 0..synced {
        let _ = wal.append_and_sync(&record(i)).unwrap();
    }
    for i in synced..synced + unsynced {
        let _ = wal.append(&record(i)).unwrap();
    }
}

#[test]
fn test_a_torn_group_is_cut_and_the_log_goes_on() {
    // From the first group of a new log on.
    for synced in [0u8, 1, 3] {
        let dir = tempfile::tempdir().unwrap();
        log(dir.path(), synced, 3);
        damage(dir.path(), u64::from(synced) * FRAME);
        // The case `Strict` refuses: whole records behind the torn one.
        let strict = Wal::open_segmented_with(dir.path(), SEGMENT, config(OpenPolicy::Strict));
        assert!(matches!(strict, Err(WalError::Corruption { .. })));

        let wal = open(dir.path()).unwrap();
        assert_eq!(wal.truncated_on_open(), 3 * FRAME);
        assert_eq!(wal.iter().unwrap().count(), usize::from(synced));
        let _ = wal.append_and_sync(b"next").unwrap();
        drop(wal);
        let wal = open(dir.path()).unwrap();
        assert_eq!(wal.truncated_on_open(), 0);
        assert_eq!(wal.last().unwrap().unwrap().data(), b"next");
    }
}

#[test]
fn test_damage_to_an_acknowledged_record_is_refused() {
    for damaged in 0..3u64 {
        let dir = tempfile::tempdir().unwrap();
        log(dir.path(), 3, 0);
        damage(dir.path(), damaged * FRAME);
        assert_refused(
            dir.path(),
            damaged * FRAME,
            "had reached the disk is damaged",
        );
    }
}

#[test]
fn test_a_log_that_ends_before_an_acknowledged_record_is_refused() {
    for kept in 0..3u64 {
        let dir = tempfile::tempdir().unwrap();
        log(dir.path(), 3, 0);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(first_segment(dir.path()))
            .unwrap();
        file.set_len(kept * FRAME).unwrap();
        drop(file);
        assert_refused(dir.path(), kept * FRAME, "ends before records");
    }
}

#[test]
fn test_records_kept_by_a_truncation_lie_below_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    {
        let wal = open(dir.path()).unwrap();
        let _ = wal.append_and_sync(&record(0)).unwrap();
        let _ = wal.append(&record(1)).unwrap();
        let kept = wal.append(&record(2)).unwrap();
        let _ = wal.append(&record(3)).unwrap();
        wal.truncate_after(kept).unwrap();
    }
    damage(dir.path(), FRAME);
    assert_refused(dir.path(), FRAME, "had reached the disk is damaged");
}

/// A sync cannot acknowledge what the mark does not cover.
#[test]
fn test_a_mark_that_cannot_be_written_fails_the_sync() {
    struct NoMark(MemStore, AtomicBool);
    impl WalStore for NoMark {
        fn write_at(&self, offset: u64, bytes: &[u8]) -> wal_db::Result<()> {
            self.0.write_at(offset, bytes)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> wal_db::Result<usize> {
            self.0.read_at(offset, buf)
        }
        fn truncate(&self, len: u64) -> wal_db::Result<()> {
            self.0.truncate(len)
        }
        fn sync(&self) -> wal_db::Result<()> {
            self.0.sync()
        }
        fn len(&self) -> wal_db::Result<u64> {
            self.0.len()
        }
        fn mark_synced_exactly(&self, _offset: u64) -> wal_db::Result<()> {
            if self.1.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("no space for the mark").into());
            }
            Ok(())
        }
    }
    let store = NoMark(MemStore::new(), AtomicBool::new(false));
    let wal = Wal::with_store_and_config(store, config(OpenPolicy::CutUnsynced)).unwrap();
    let _ = wal.append_and_sync(b"one").unwrap();
    let dir = tempfile::tempdir().unwrap();
    drop(wal);
    // The same on files: the mark's file cannot be opened for writing.
    log(dir.path(), 1, 0);
    let synced = dir.path().join("synced");
    let keep = fs::read(&synced).unwrap();
    fs::remove_file(&synced).unwrap();
    fs::create_dir(&synced).unwrap();
    assert!(open(dir.path()).is_err());
    fs::remove_dir(&synced).unwrap();
    fs::write(&synced, keep).unwrap();

    let store = NoMark(MemStore::new(), AtomicBool::new(false));
    let wal = Wal::with_store_and_config(store, config(OpenPolicy::CutUnsynced)).unwrap();
    let _ = wal.append(b"one").unwrap();
    let store = NoMark(MemStore::new(), AtomicBool::new(true));
    assert!(Wal::with_store_and_config(store, config(OpenPolicy::CutUnsynced)).is_err());
    wal.sync().unwrap();
}

/// The mark is there, with its name flushed, before the first append.
#[test]
fn test_an_open_leaves_an_exact_mark() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()).unwrap());
    let bytes = fs::read(dir.path().join("synced")).unwrap();
    assert_eq!(bytes.len(), 4096);
    assert_eq!(bytes[24..], [0; 4096 - 24]);
}

/// No mark, or one that does not verify: the log opens as under `Strict`.
#[test]
fn test_without_a_mark_the_log_opens_as_under_strict() {
    for mark in [None, Some(vec![0u8; 24]), Some(vec![]), Some(vec![9u8; 12])] {
        let dir = tempfile::tempdir().unwrap();
        let put = || match &mark {
            None => fs::remove_file(dir.path().join("synced")).unwrap(),
            Some(bytes) => fs::write(dir.path().join("synced"), bytes).unwrap(),
        };
        log(dir.path(), 1, 3);
        put();
        damage(dir.path(), FRAME);
        assert_refused(dir.path(), FRAME, "intact data follows");

        // An ordinary torn tail opens, as it does today.
        let dir = tempfile::tempdir().unwrap();
        let put = || match &mark {
            None => fs::remove_file(dir.path().join("synced")).unwrap(),
            Some(bytes) => fs::write(dir.path().join("synced"), bytes).unwrap(),
        };
        log(dir.path(), 1, 1);
        put();
        damage(dir.path(), FRAME);
        assert_eq!(open(dir.path()).unwrap().truncated_on_open(), FRAME);
    }
}

#[test]
fn test_a_single_file_opens_as_under_strict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    {
        let wal = Wal::open_with(&path, config(OpenPolicy::CutUnsynced)).unwrap();
        let _ = wal.append_and_sync(&record(0)).unwrap();
    }
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&[0xAB; 5]).unwrap();
    drop(file);
    let wal = Wal::open_with(&path, config(OpenPolicy::CutUnsynced)).unwrap();
    assert_eq!(wal.truncated_on_open(), 5);
}

/// An intact record above `max_record_size` is not damage under any policy.
#[test]
fn test_an_oversized_record_past_the_mark_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    log(dir.path(), 0, 1);
    let small = config(OpenPolicy::CutUnsynced).with_max_record_size(100);
    assert!(matches!(
        Wal::open_segmented_with(dir.path(), SEGMENT, small),
        Err(WalError::Corruption { offset: 0, .. })
    ));
}

/// A truncation that could not flush leaves records no flush has covered, and
/// no later sync may say otherwise. Under every policy.
#[test]
fn test_no_sync_says_ok_after_a_truncation_that_was_not_flushed() {
    struct Failing {
        inner: MemStore,
        fail: Arc<AtomicBool>,
        flushed: Arc<AtomicU64>,
    }
    impl WalStore for Failing {
        fn write_at(&self, offset: u64, bytes: &[u8]) -> wal_db::Result<()> {
            self.inner.write_at(offset, bytes)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> wal_db::Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn truncate(&self, len: u64) -> wal_db::Result<()> {
            self.inner.truncate(len)
        }
        fn len(&self) -> wal_db::Result<u64> {
            self.inner.len()
        }
        fn sync(&self) -> wal_db::Result<()> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("the device failed").into());
            }
            self.flushed.store(self.inner.len()?, Ordering::SeqCst);
            Ok(())
        }
    }
    for policy in [
        OpenPolicy::TruncateTail,
        OpenPolicy::Strict,
        OpenPolicy::CutUnsynced,
    ] {
        let fail = Arc::new(AtomicBool::new(false));
        let flushed = Arc::new(AtomicU64::new(0));
        let store = Failing {
            inner: MemStore::new(),
            fail: Arc::clone(&fail),
            flushed: Arc::clone(&flushed),
        };
        let wal = Wal::with_store_and_config(store, config(policy)).unwrap();
        wal.sync().unwrap();
        let kept = wal.append(b"kept").unwrap();
        let _ = wal.append(b"dropped").unwrap();
        fail.store(true, Ordering::SeqCst);
        assert!(wal.truncate_after(kept).is_err());
        assert!(wal.sync().is_err(), "{policy:?}: flushed {flushed:?}");
    }
}

/// The published 1.8.2.
mod older {
    use super::*;
    use wal_db_1_8 as wal_db;

    pub fn open(dir: &Path) -> wal_db::Wal<wal_db::SegmentedStore> {
        let strict = wal_db::WalConfig::new().with_open_policy(wal_db::OpenPolicy::Strict);
        wal_db::Wal::open_segmented_with(dir, SEGMENT, strict).unwrap()
    }

    /// Open, append and sync `records`, and say how many the log then has.
    pub fn run(dir: &Path, records: std::ops::Range<u8>) -> usize {
        let wal = open(dir);
        for i in records {
            let _ = wal.append_and_sync(&record(i)).unwrap();
        }
        wal.iter().unwrap().map(Result::unwrap).count()
    }
}

/// The first twelve bytes of the mark file: what builds from 1.6 to 1.8 read.
fn older_mark(dir: &Path) -> u64 {
    let bytes = fs::read(dir.join("synced")).unwrap();
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

#[derive(Clone, Copy, Debug)]
enum Start {
    Empty,
    Records,
    TornEnd,
    AllDropped,
}

impl Start {
    const ALL: [Start; 4] = [
        Start::Empty,
        Start::Records,
        Start::TornEnd,
        Start::AllDropped,
    ];

    fn make(self, dir: &Path) {
        match self {
            Start::Empty => log(dir, 0, 0),
            Start::Records => log(dir, 2, 0),
            Start::TornEnd => {
                log(dir, 2, 1);
                damage(dir, 2 * FRAME);
            }
            Start::AllDropped => {
                log(dir, 2, 0);
                let wal = open(dir).unwrap();
                let _ = wal.truncate_before(Lsn::new(wal.len())).unwrap();
            }
        }
    }

    fn end(self) -> u64 {
        if matches!(self, Start::Empty) {
            0
        } else {
            2 * FRAME
        }
    }

    fn records(self) -> usize {
        if matches!(self, Start::Records | Start::TornEnd) {
            2
        } else {
            0
        }
    }
}

/// An older build replaces the mark at its open, before it appends anything.
#[test]
fn test_an_older_build_replaces_the_mark_at_its_open() {
    for start in Start::ALL {
        let dir = tempfile::tempdir().unwrap();
        start.make(dir.path());
        assert_eq!(older_mark(dir.path()), 1, "{start:?}");
        drop(older::open(dir.path()));
        assert_eq!(older_mark(dir.path()), start.end(), "{start:?}");
    }
}

/// Going back to an older build and forward again: what it acknowledged lies
/// past the mark this build left, and is not cut.
#[test]
fn test_what_an_older_build_acknowledged_is_not_cut() {
    for start in Start::ALL {
        let dir = tempfile::tempdir().unwrap();
        start.make(dir.path());
        assert_eq!(older::run(dir.path(), 5..8), start.records() + 3);
        let whole = files(dir.path());
        damage(dir.path(), start.end() + FRAME);
        assert_refused(dir.path(), start.end() + FRAME, "intact data follows");

        // Undamaged, it opens with everything, and has an exact mark again.
        for (name, bytes) in whole {
            fs::write(dir.path().join(name), bytes).unwrap();
        }
        let wal = open(dir.path()).unwrap();
        assert_eq!(wal.iter().unwrap().count(), start.records() + 3);
        drop(wal);
        assert_eq!(older_mark(dir.path()), 1);
    }
}

/// The same with this build and another policy in between.
#[test]
fn test_what_another_policy_acknowledged_is_not_cut() {
    for policy in [OpenPolicy::Strict, OpenPolicy::TruncateTail] {
        for start in Start::ALL {
            let dir = tempfile::tempdir().unwrap();
            start.make(dir.path());
            {
                let wal = Wal::open_segmented_with(dir.path(), SEGMENT, config(policy)).unwrap();
                for i in 5..8 {
                    let _ = wal.append_and_sync(&record(i)).unwrap();
                }
            }
            damage(dir.path(), start.end() + FRAME);
            assert_refused(dir.path(), start.end() + FRAME, "intact data follows");
        }
    }
}

/// A log that comes from an older build opens, and has an exact mark after.
#[test]
fn test_a_log_from_an_older_build_takes_the_policy() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(older::run(dir.path(), 0..3), 3);
    let wal = open(dir.path()).unwrap();
    assert_eq!(wal.iter().unwrap().count(), 3);
    let _ = wal.append(&record(3)).unwrap();
    let _ = wal.append(&record(4)).unwrap();
    drop(wal);
    damage(dir.path(), 3 * FRAME);
    assert_eq!(open(dir.path()).unwrap().iter().unwrap().count(), 3);
    // And 1.8.2 opens what that cut left.
    assert_eq!(older::run(dir.path(), 6..7), 4);
}

/// Without the policy this build leaves the same files, byte for byte, as
/// 1.8.2 does, past the 8 MiB at which the mark moves too.
#[test]
fn test_the_other_policies_leave_the_files_1_8_2_leaves() {
    macro_rules! workload {
        ($wal_db:ident, $policy:ident, $dir:expr) => {{
            let open = || {
                let config = $wal_db::WalConfig::new()
                    .with_open_policy($wal_db::OpenPolicy::$policy)
                    .with_secure_delete(true);
                $wal_db::Wal::open_segmented_with($dir, SEGMENT, config).unwrap()
            };
            let mut seen = Vec::new();
            let wal = open();
            let mut lsns = Vec::new();
            for i in 0..40u32 {
                lsns.push(wal.append(&vec![i as u8; 250_000]).unwrap());
                if i % 3 == 0 {
                    wal.sync().unwrap();
                    seen.push(files($dir));
                }
            }
            wal.truncate_after(lsns[36]).unwrap();
            let _ = wal.truncate_before(lsns[20]).unwrap();
            wal.sync().unwrap();
            seen.push(files($dir));
            drop(wal);
            let wal = open();
            let _ = wal.append(b"after a reopen").unwrap();
            drop(wal);
            let wal = open();
            wal.sync().unwrap();
            drop(wal);
            seen.push(files($dir));
            seen
        }};
    }
    use wal_db_1_8 as older;
    let (new_dir, old_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let new = workload!(wal_db, Strict, new_dir.path());
    let old = workload!(older, Strict, old_dir.path());
    assert!(new == old, "Strict leaves other bytes than 1.8.2");
    let (new_dir, old_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let new = workload!(wal_db, TruncateTail, new_dir.path());
    let old = workload!(older, TruncateTail, old_dir.path());
    assert!(new == old, "TruncateTail leaves other bytes than 1.8.2");
}
