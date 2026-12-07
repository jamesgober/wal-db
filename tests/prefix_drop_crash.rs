//! A crash after `truncate_before`, when the head is past everything that
//! reached the disk.
//!
//! `truncate_before` records the new head durably. The records at and after
//! the head need not be durable yet, and a crash can take them. The log is
//! then empty, and it starts at its head: the next record gets an LSN at or
//! above it, and is still there after another open. These tests stand in for
//! the crash by cutting the last segment file the way unsynced bytes are lost.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use wal_db::{Lsn, SegmentedStore, Wal};

/// 24-byte payloads frame to 32 bytes: two records per segment.
const SEGMENT: u64 = 64;

fn segment_path(log: &Path, index: u64) -> PathBuf {
    log.join(format!("{index:020}.wal"))
}

fn cut_file(path: &Path, len: u64) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(len)
        .unwrap();
}

fn records(wal: &Wal<SegmentedStore>) -> Vec<Vec<u8>> {
    wal.iter()
        .unwrap()
        .map(|entry| entry.unwrap().into_data())
        .collect()
}

/// Six records in three full segments.
fn six_records(log: &Path) -> (Wal<SegmentedStore>, Vec<Lsn>) {
    let wal = Wal::open_segmented(log, SEGMENT).unwrap();
    let lsns = (0..6u8)
        .map(|i| wal.append_and_sync(&[i + 1; 24]).unwrap())
        .collect();
    (wal, lsns)
}

/// After the crash the log is empty at `head`. Whatever is appended next must
/// land at or above the head and survive the next open.
fn assert_the_log_goes_on_from(log: &Path, head: u64) {
    let wal = Wal::open_segmented(log, SEGMENT).unwrap();
    assert_eq!(wal.len(), head, "an empty log ends at its head");
    assert!(records(&wal).is_empty());
    drop(wal);

    // A second open with nothing appended in between sees the same log.
    let wal = Wal::open_segmented(log, SEGMENT).unwrap();
    assert_eq!(wal.len(), head, "the head is kept across opens");
    let next = wal.append_and_sync(b"after the crash").unwrap();
    assert_eq!(next.get(), head, "the next record starts at the head");
    drop(wal);

    let wal = Wal::open_segmented(log, SEGMENT).unwrap();
    assert_eq!(records(&wal), vec![b"after the crash".to_vec()]);
    assert_eq!(wal.iter().unwrap().next().unwrap().unwrap().lsn(), next);
}

/// The head is on a segment boundary and the only record after it is torn.
/// The open cuts the torn record, which removes the last segment file: no
/// segment is left, only the head marker.
#[test]
fn test_a_log_with_no_segment_left_keeps_its_head() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let (wal, lsns) = six_records(&log);
    let head = wal.truncate_before(lsns[4]).unwrap();
    assert_eq!(head.get(), 2 * SEGMENT);
    drop(wal);

    // Record 4 was torn in its payload; record 5 never reached the disk.
    cut_file(&segment_path(&log, 2), 18);

    let wal = Wal::open_segmented(&log, SEGMENT).unwrap();
    assert_eq!(wal.truncated_on_open(), 18);
    drop(wal);
    assert!(!segment_path(&log, 2).exists());

    assert_the_log_goes_on_from(&log, head.get());
}

/// Everything was dropped up to the end of the log, and the last records had
/// not been synced: their segment is empty after the crash, so the files end
/// before the head.
#[test]
fn test_a_head_past_the_end_of_the_files_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let (wal, _) = six_records(&log);
    let end = wal.len();
    let head = wal.truncate_before(Lsn::new(end)).unwrap();
    assert_eq!(head.get(), end);
    drop(wal);

    // Records 4 and 5 never reached the disk.
    cut_file(&segment_path(&log, 2), 0);

    assert_the_log_goes_on_from(&log, head.get());
}

/// The same with a head inside a segment: the file that holds it is shorter
/// than the head after the crash.
#[test]
fn test_a_head_inside_a_segment_that_ends_before_it_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let wal = Wal::open_segmented(&log, SEGMENT).unwrap();
    // 12-byte payloads frame to 20 bytes: boundaries at 20, 40, ... 140, 160.
    let lsns: Vec<Lsn> = (0..8u8)
        .map(|i| wal.append_and_sync(&[i + 1; 12]).unwrap())
        .collect();
    let head = wal.truncate_before(lsns[7]).unwrap();
    assert_eq!(head.get(), 140); // 12 bytes into segment 2
    drop(wal);

    // Segment 2 kept only its first 5 bytes.
    cut_file(&segment_path(&log, 2), 5);

    assert_the_log_goes_on_from(&log, head.get());
}
