//! `truncate_after` and a power loss that undoes a file removal.
//!
//! Removing a file changes its directory, and until that change is on disk a
//! power loss can bring the file back, holding whatever was last flushed into
//! it. A cut that removes whole segments must hold in that case too: a segment
//! that returns must not return with the records the cut dropped.
//!
//! The tests stand in for the power loss with a hard link. The link keeps each
//! segment's data alive across the cut, and moving it back under the segment's
//! name is the removal that never reached the disk: the file is there again,
//! with the bytes the cut left in it. They show what the cut left in the file,
//! not whether it was flushed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

use wal_db::{Lsn, OpenPolicy, Wal, WalConfig};

/// 24-byte payloads frame to 32 bytes: two records per segment.
const SEGMENT: u64 = 64;
const PAYLOAD: usize = 24;

fn payload(i: usize) -> Vec<u8> {
    vec![i as u8 + 1; PAYLOAD]
}

fn segment_path(log: &Path, index: u64) -> PathBuf {
    log.join(format!("{index:020}.wal"))
}

fn records(wal: &Wal<wal_db::SegmentedStore>) -> Vec<Vec<u8>> {
    wal.iter()
        .unwrap()
        .map(|entry| entry.unwrap().into_data())
        .collect()
}

/// Write six records (three full segments), cut after record `keep`, then
/// bring back the segments in `lost` as a power loss would if their removal
/// had not reached the disk. Returns the log directory's holder.
fn cut_then_lose_removals(keep: usize, lost: &[u64]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("log");
    let links = root.path().join("links");
    fs::create_dir(&links).unwrap();

    let wal = Wal::open_segmented(&log, SEGMENT).unwrap();
    let lsns: Vec<Lsn> = (0..6)
        .map(|i| wal.append_and_sync(&payload(i)).unwrap())
        .collect();
    for &index in lost {
        fs::hard_link(segment_path(&log, index), links.join(index.to_string())).unwrap();
    }

    wal.truncate_after(lsns[keep]).unwrap();
    drop(wal);

    for &index in lost {
        let name = segment_path(&log, index);
        // The cut may have removed the name or not; either way the link is
        // the file as the cut left it.
        let _ = fs::remove_file(&name);
        fs::rename(links.join(index.to_string()), &name).unwrap();
    }
    root
}

fn open(root: &tempfile::TempDir, policy: OpenPolicy) -> Wal<wal_db::SegmentedStore> {
    Wal::open_segmented_with(
        root.path().join("log"),
        SEGMENT,
        WalConfig::new().with_open_policy(policy),
    )
    .unwrap()
}

/// The cut ends exactly where segment 0 ends, so no segment is shrunk and
/// segments 1 and 2 are removed whole. If segment 1 comes back, it must come
/// back without records 2 and 3.
#[test]
fn test_a_cut_on_a_segment_boundary_holds_when_the_removed_segment_returns() {
    for policy in [OpenPolicy::TruncateTail, OpenPolicy::Strict] {
        let root = cut_then_lose_removals(1, &[1]);
        let wal = open(&root, policy);
        assert_eq!(records(&wal), vec![payload(0), payload(1)], "{policy:?}");

        // The log goes on from the cut.
        let next = wal.append_and_sync(b"after the cut").unwrap();
        assert_eq!(next.get(), SEGMENT, "{policy:?}");
        drop(wal);
        let wal = open(&root, policy);
        assert_eq!(
            records(&wal),
            vec![payload(0), payload(1), b"after the cut".to_vec()],
            "{policy:?}"
        );
    }
}

/// The same cut with every removed segment back.
#[test]
fn test_a_cut_on_a_segment_boundary_holds_when_every_removed_segment_returns() {
    let root = cut_then_lose_removals(1, &[1, 2]);
    let wal = open(&root, OpenPolicy::TruncateTail);
    assert_eq!(records(&wal), vec![payload(0), payload(1)]);
    drop(wal);
    // The open cleared what came back.
    assert!(!segment_path(&root.path().join("log"), 2).exists());
}

/// A cut inside a segment shrinks that segment and removes the ones after
/// it. The shrink ends the log there even if a later segment returns.
#[test]
fn test_a_cut_inside_a_segment_holds_when_a_later_segment_returns() {
    let root = cut_then_lose_removals(2, &[2]);
    let wal = open(&root, OpenPolicy::TruncateTail);
    assert_eq!(records(&wal), vec![payload(0), payload(1), payload(2)]);
}
