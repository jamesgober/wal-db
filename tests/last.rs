//! `Wal::last` against a full replay.
//!
//! The last record is whatever a walk of the whole log yields last. These
//! tests drive a log through appends, truncations at both ends, reopens and
//! torn tails, on every kind of store, and after each step compare the two.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use proptest::prelude::*;
use wal_db::{Lsn, MemStore, Record, Result, Wal, WalStore};

/// What a full replay yields last.
fn replayed_last<S: WalStore>(wal: &Wal<S>) -> Option<Record> {
    wal.iter().unwrap().map(|entry| entry.unwrap()).last()
}

/// A store written to the trait's required methods only, over bytes that
/// outlive the log, so a test can open it again and tear its end.
struct Plain(Arc<MemStore>);

impl WalStore for Plain {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        self.0.write_at(offset, bytes)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }
    fn truncate(&self, len: u64) -> Result<()> {
        self.0.truncate(len)
    }
    fn sync(&self) -> Result<()> {
        self.0.sync()
    }
    fn len(&self) -> Result<u64> {
        self.0.len()
    }
}

/// The bytes of `payload` framed as a record.
fn frame(payload: &[u8]) -> Vec<u8> {
    let bytes = Arc::new(MemStore::new());
    let wal = Wal::with_store(Plain(Arc::clone(&bytes))).unwrap();
    let _ = wal.append(payload).unwrap();
    let mut framed = vec![0u8; wal.len() as usize];
    assert_eq!(bytes.read_at(0, &mut framed).unwrap(), framed.len());
    framed
}

/// The start of a record whose write was cut short: at least one byte of
/// it, never all of it.
fn torn(payload: &[u8], cut: usize) -> Vec<u8> {
    let mut framed = frame(payload);
    let keep = 1 + cut % (framed.len() - 1);
    framed.truncate(keep);
    framed
}

/// A log a test can close, tear at its end, and open again.
trait Backend {
    type Store: WalStore;
    fn open(&self) -> Wal<Self::Store>;
    /// Add `bytes` past the physical end of the closed log.
    fn tear(&self, bytes: &[u8]);
}

struct InMemory(Arc<MemStore>);

impl Backend for InMemory {
    type Store = Plain;
    fn open(&self) -> Wal<Plain> {
        Wal::with_store(Plain(Arc::clone(&self.0))).unwrap()
    }
    fn tear(&self, bytes: &[u8]) {
        let end = self.0.len().unwrap();
        self.0.write_at(end, bytes).unwrap();
    }
}

struct SingleFile(PathBuf);

impl Backend for SingleFile {
    type Store = wal_db::FileStore;
    fn open(&self) -> Wal<wal_db::FileStore> {
        Wal::open(&self.0).unwrap()
    }
    fn tear(&self, bytes: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(&self.0).unwrap();
        file.write_all(bytes).unwrap();
    }
}

struct Segmented {
    dir: PathBuf,
    segment_size: u64,
}

/// The highest segment file in `dir`, with its length.
fn highest_segment(dir: &Path) -> Option<(u64, u64)> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().ok()?;
            let index = name.strip_suffix(".wal")?.parse::<u64>().ok()?;
            Some((index, entry.metadata().unwrap().len()))
        })
        .max()
}

impl Backend for Segmented {
    type Store = wal_db::SegmentedStore;
    fn open(&self) -> Wal<wal_db::SegmentedStore> {
        Wal::open_segmented(&self.dir, self.segment_size).unwrap()
    }
    fn tear(&self, bytes: &[u8]) {
        // The log is one stream striped over the files, so its end is the
        // end of the highest file, or the start of the next when that one
        // is full. A log with no file yet is left alone.
        let Some((index, len)) = highest_segment(&self.dir) else {
            return;
        };
        let (index, room) = if len == self.segment_size {
            (index + 1, self.segment_size)
        } else {
            (index, self.segment_size - len)
        };
        let take = bytes.len().min(room as usize);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(format!("{index:020}.wal")))
            .unwrap();
        file.write_all(&bytes[..take]).unwrap();
    }
}

#[derive(Debug, Clone)]
enum Op {
    Append(Vec<u8>),
    Sync,
    /// Keep the log up to the record picked by this number.
    TruncateAfter(usize),
    /// Drop the records before the one picked by this number, or all of them.
    TruncateBefore(usize),
    Reopen,
    /// Close, leave the start of this record past the end, open again.
    Tear(Vec<u8>, usize),
}

fn op() -> impl Strategy<Value = Op> {
    let payload = || proptest::collection::vec(any::<u8>(), 0..60);
    prop_oneof![
        6 => payload().prop_map(Op::Append),
        1 => Just(Op::Sync),
        2 => any::<usize>().prop_map(Op::TruncateAfter),
        2 => any::<usize>().prop_map(Op::TruncateBefore),
        2 => Just(Op::Reopen),
        2 => (payload(), any::<usize>()).prop_map(|(p, cut)| Op::Tear(p, cut)),
    ]
}

/// Run `ops` against the log, comparing `last` with a full replay after
/// every one of them.
fn run<B: Backend>(backend: &B, ops: &[Op]) -> std::result::Result<(), TestCaseError> {
    let mut wal = backend.open();
    prop_assert_eq!(wal.last().unwrap(), replayed_last(&wal));

    for op in ops {
        match op {
            Op::Append(payload) => {
                let _ = wal.append(payload).unwrap();
            }
            Op::Sync => wal.sync().unwrap(),
            Op::TruncateAfter(pick) => {
                let records: Vec<Record> = wal.iter().unwrap().map(|r| r.unwrap()).collect();
                if !records.is_empty() {
                    let keep = records[pick % records.len()].lsn();
                    wal.truncate_after(keep).unwrap();
                    prop_assert_eq!(wal.last().unwrap().map(|r| r.lsn()), Some(keep));
                }
            }
            Op::TruncateBefore(pick) => {
                let records: Vec<Record> = wal.iter().unwrap().map(|r| r.unwrap()).collect();
                // One past the last record is the end of the log: drop all.
                let at = match records.get(pick % (records.len() + 1)) {
                    Some(record) => record.lsn(),
                    None => Lsn::new(wal.len()),
                };
                let _ = wal.truncate_before(at).unwrap();
            }
            Op::Reopen => {
                drop(wal);
                wal = backend.open();
            }
            Op::Tear(payload, cut) => {
                let before = wal.last().unwrap();
                drop(wal);
                backend.tear(&torn(payload, *cut));
                wal = backend.open();
                prop_assert_eq!(&wal.last().unwrap(), &before, "a torn tail moves nothing");
            }
        }
        prop_assert_eq!(wal.last().unwrap(), replayed_last(&wal), "after {:?}", op);
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A store written to the trait alone: no head, no prefix drop, no mark.
    #[test]
    fn last_matches_a_full_replay_on_a_custom_store(
        ops in proptest::collection::vec(op(), 0..40),
    ) {
        run(&InMemory(Arc::new(MemStore::new())), &ops)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn last_matches_a_full_replay_on_a_single_file(
        ops in proptest::collection::vec(op(), 0..24),
    ) {
        let dir = tempfile::tempdir().unwrap();
        run(&SingleFile(dir.path().join("log.wal")), &ops)?;
    }

    /// Segments small enough that records span them, that the last segment
    /// often holds no whole record, and that a dropped prefix removes files.
    #[test]
    fn last_matches_a_full_replay_on_a_segmented_log(
        ops in proptest::collection::vec(op(), 0..24),
        segment_size in 9u64..96,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let backend = Segmented { dir: dir.path().join("log"), segment_size };
        run(&backend, &ops)?;
    }
}

#[test]
fn an_empty_log_has_no_last_record() {
    let wal = Wal::with_store(MemStore::new()).unwrap();
    assert_eq!(wal.last().unwrap(), None);

    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        Wal::open(dir.path().join("log.wal"))
            .unwrap()
            .last()
            .unwrap(),
        None
    );
    let segmented = Wal::open_segmented(dir.path().join("log"), 64).unwrap();
    assert_eq!(segmented.last().unwrap(), None);
}

/// The last segment holds only the end of a record that began several
/// segments back, and then nothing but a torn write. The answer is not in
/// the last file at all.
#[test]
fn the_last_record_can_start_segments_before_the_last_file() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Segmented {
        dir: dir.path().join("log"),
        segment_size: 32,
    };

    let long = vec![7u8; 100];
    let lsn = {
        let wal = backend.open();
        let _ = wal.append_and_sync(b"short").unwrap();
        wal.append_and_sync(&long).unwrap()
    };
    let (highest, _) = highest_segment(&backend.dir).unwrap();
    assert!(highest >= 3, "the long record spans several files");
    assert!(lsn.get() < 32, "and starts in the first");

    let wal = backend.open();
    let last = wal.last().unwrap().unwrap();
    assert_eq!((last.lsn(), last.data()), (lsn, &long[..]));
    drop(wal);

    // A record whose write was cut short lands in the last file, and in the
    // one after it.
    backend.tear(&torn(&[9u8; 50], 40));
    let wal = backend.open();
    assert!(wal.truncated_on_open() > 0);
    let last = wal.last().unwrap().unwrap();
    assert_eq!((last.lsn(), last.data()), (lsn, &long[..]));
    assert_eq!(Some(last), replayed_last(&wal));
}

#[test]
fn after_a_cut_the_kept_record_is_last_and_appends_move_it() {
    let wal = Wal::with_store(MemStore::new()).unwrap();
    let _ = wal.append(b"one").unwrap();
    let two = wal.append(b"two").unwrap();
    let _ = wal.append(b"three").unwrap();

    wal.truncate_after(two).unwrap();
    assert_eq!(wal.last().unwrap().unwrap().data(), b"two");

    let four = wal.append(b"four").unwrap();
    let last = wal.last().unwrap().unwrap();
    assert_eq!((last.lsn(), last.data()), (four, &b"four"[..]));
}

#[test]
fn a_dropped_prefix_that_takes_every_record_leaves_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let wal = Wal::open_segmented(&path, 32).unwrap();
    for i in 0..6 {
        let _ = wal.append(format!("record {i}").as_bytes()).unwrap();
    }
    wal.sync().unwrap();

    let end = Lsn::new(wal.len());
    assert_eq!(wal.truncate_before(end).unwrap(), end);
    assert_eq!(wal.last().unwrap(), None);
    assert_eq!(replayed_last(&wal), None);
    drop(wal);

    // The same after an open, and the next record is the last again.
    let wal = Wal::open_segmented(&path, 32).unwrap();
    assert_eq!(wal.last().unwrap(), None);
    let next = wal.append(b"next").unwrap();
    assert_eq!(next, end);
    assert_eq!(wal.last().unwrap().unwrap().lsn(), next);
}

/// Writers finish in any order. Once they are done, the last record is the
/// one a replay ends on.
#[test]
fn concurrent_appends_agree_with_a_replay_once_they_finish() {
    let wal = Arc::new(Wal::with_store(MemStore::new()).unwrap());
    let writers: Vec<_> = (0..8u8)
        .map(|writer| {
            let wal = Arc::clone(&wal);
            thread::spawn(move || {
                for i in 0..200u8 {
                    let _ = wal.append(&[writer, i]).unwrap();
                    // Whatever it is at this moment, it is a whole record.
                    // (There may be none yet: a record written ahead of an
                    // earlier one still in flight is not readable either.)
                    if let Some(record) = wal.last().unwrap() {
                        assert_eq!(record.len(), 2);
                    }
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    assert_eq!(wal.last().unwrap(), replayed_last(&wal));
}

/// The record is read back and checked, not remembered.
#[test]
fn a_last_record_damaged_under_an_open_log_is_an_error() {
    let bytes = Arc::new(MemStore::new());
    let wal = Wal::with_store(Plain(Arc::clone(&bytes))).unwrap();
    let _ = wal.append(b"first").unwrap();
    let last = wal.append(b"second").unwrap();

    // Flip one payload byte of the last record behind the log's back.
    let at = last.get() + 8;
    let mut byte = [0u8; 1];
    assert_eq!(bytes.read_at(at, &mut byte).unwrap(), 1);
    bytes.write_at(at, &[byte[0] ^ 0xFF]).unwrap();

    assert!(matches!(
        wal.last(),
        Err(wal_db::WalError::Corruption { .. })
    ));
}
