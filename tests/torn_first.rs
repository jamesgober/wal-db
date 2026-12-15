//! A log whose only record was cut short by a power loss, with the file
//! already at its full length (1.8.1). Nothing in it was acknowledged, so the
//! open cuts it, as it cuts such a record behind others. Before 1.8.1 it was
//! refused as "not a log". The same for a first group of records, none of them
//! whole (1.8.2).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

use wal_db::{MemStore, OpenPolicy, Wal, WalConfig, WalError, WalStore};

const POLICIES: [OpenPolicy; 2] = [OpenPolicy::TruncateTail, OpenPolicy::Strict];

/// Longer than a 512-byte block of a disk.
const RECORD: [u8; 800] = [7; 800];

fn config(policy: OpenPolicy) -> WalConfig {
    WalConfig::new().with_open_policy(policy)
}

/// Zero everything after the first 512 bytes of the file: the blocks that
/// did not arrive.
fn tear(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    bytes[512..].fill(0);
    fs::write(path, bytes).unwrap();
}

/// The torn record is gone and the log takes new ones.
fn assert_cut_and_usable(wal: &Wal<impl WalStore>, policy: OpenPolicy) {
    assert_eq!(wal.truncated_on_open(), 808, "{policy:?}");
    assert_eq!(wal.iter().unwrap().count(), 0, "{policy:?}");
    let _ = wal.append_and_sync(b"next").unwrap();
    let records: Vec<_> = wal.iter().unwrap().map(Result::unwrap).collect();
    assert_eq!(records.len(), 1, "{policy:?}");
    assert_eq!(records[0].data(), b"next", "{policy:?}");
}

fn assert_refused<T>(opened: Result<T, WalError>, what: &str) {
    assert!(
        matches!(opened, Err(WalError::Corruption { offset: 0, .. })),
        "{what}"
    );
}

#[test]
fn test_a_torn_first_record_of_a_file_is_cut() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let _ = Wal::open(&path).unwrap().append_and_sync(&RECORD).unwrap();
        tear(&path);
        let wal = Wal::open_with(&path, config(policy)).unwrap();
        assert_cut_and_usable(&wal, policy);
    }
}

#[test]
fn test_a_torn_first_record_of_a_segmented_log_is_cut() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open_segmented(dir.path(), 4096).unwrap();
            let _ = wal.append_and_sync(&RECORD).unwrap();
        }
        tear(&first_segment(dir.path()));
        let wal = Wal::open_segmented_with(dir.path(), 4096, config(policy)).unwrap();
        assert_cut_and_usable(&wal, policy);
    }
}

fn first_segment(dir: &Path) -> PathBuf {
    segments(dir).remove(0)
}

/// The segment files, in order.
fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wal"))
        .collect();
    names.sort();
    names
}

/// A segmented log marks what is on the disk at every open. A record below
/// the mark was there, so what is wrong with it is damage.
#[test]
fn test_a_first_record_known_to_be_on_the_disk_is_refused_and_kept() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        {
            let wal = Wal::open_segmented(dir.path(), 4096).unwrap();
            let _ = wal.append_and_sync(&RECORD).unwrap();
        }
        drop(Wal::open_segmented(dir.path(), 4096).unwrap());
        let segment = first_segment(dir.path());
        tear(&segment);
        let before = fs::read(&segment).unwrap();
        let opened = Wal::open_segmented_with(dir.path(), 4096, config(policy));
        assert_refused(opened, "a segmented log");
        assert_eq!(fs::read(&segment).unwrap(), before, "{policy:?}");
    }
}

/// A store that keeps the default `synced_to` says everything it holds is on
/// its medium, so nothing in it can be a write cut short.
#[test]
fn test_a_store_that_vouches_for_all_it_holds_is_refused() {
    for policy in POLICIES {
        let store = MemStore::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let _ = Wal::open(&path).unwrap().append_and_sync(&RECORD).unwrap();
        tear(&path);
        store.write_at(0, &fs::read(&path).unwrap()).unwrap();
        assert_refused(Wal::with_store_and_config(store, config(policy)), "a store");
    }
}

/// A frame that ends before the file does, and a length past the limit, are
/// not a last write cut short.
#[test]
fn test_other_damage_at_the_head_is_still_refused_and_kept() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        {
            let wal = Wal::open(&path).unwrap();
            let _ = wal.append_and_sync(&RECORD).unwrap();
        }
        tear(&path);
        let mut longer = fs::read(&path).unwrap();
        longer.extend_from_slice(&[0xAB; 40]);
        fs::write(&path, &longer).unwrap();
        assert_refused(Wal::open_with(&path, config(policy)), "bytes after it");
        assert_eq!(fs::read(&path).unwrap(), longer, "{policy:?}");

        let foreign = vec![0xFF; 808];
        fs::write(&path, &foreign).unwrap();
        assert_refused(Wal::open_with(&path, config(policy)), "a foreign file");
        assert_eq!(fs::read(&path).unwrap(), foreign, "{policy:?}");
    }
}

// ---------------------------------------------------------------------------
// Several records before the first sync, none of them whole (1.8.2)
// ---------------------------------------------------------------------------

/// A frame is its payload and eight bytes.
const FRAME: usize = RECORD.len() + 8;

/// A file that holds `count` records, changed by `change`.
fn group(path: &Path, count: usize, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    {
        let wal = Wal::open(path).unwrap();
        for _ in 0..count {
            let _ = wal.append(&RECORD).unwrap();
        }
        wal.sync().unwrap();
    }
    let mut bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len(), count * FRAME);
    change(&mut bytes);
    fs::write(path, &bytes).unwrap();
    bytes
}

/// Open the changed file under each policy: `cut` says whether all of it is
/// cut or it is refused and left as it was.
fn expect(count: usize, change: impl Fn(&mut Vec<u8>), cut: bool, what: &str) {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let before = group(&path, count, &change);
        let opened = Wal::open_with(&path, config(policy));
        if cut {
            let wal = opened.unwrap_or_else(|e| panic!("{what}, {policy:?}: {e}"));
            assert_eq!(wal.truncated_on_open(), before.len() as u64, "{what}");
            assert_eq!(wal.iter().unwrap().count(), 0, "{what}");
            let _ = wal.append_and_sync(b"next").unwrap();
            drop(wal);
            let wal = Wal::open_with(&path, config(policy)).unwrap();
            assert_eq!(wal.iter().unwrap().count(), 1, "{what}");
        } else {
            assert_refused(opened, what);
            assert_eq!(fs::read(&path).unwrap(), before, "{what}, {policy:?}");
        }
    }
}

/// Zero the end of record `n`, from its byte 400 on.
fn lose_end(bytes: &mut [u8], n: usize) {
    bytes[n * FRAME + 400..(n + 1) * FRAME].fill(0);
}

#[test]
fn test_a_torn_first_group_is_cut() {
    expect(
        3,
        |b| (0..3).for_each(|n| lose_end(b, n)),
        true,
        "every record torn",
    );
    expect(
        3,
        |b| {
            lose_end(b, 0);
            lose_end(b, 1);
            b.truncate(2 * FRAME + 300);
        },
        true,
        "the last one runs past the end",
    );
    expect(
        3,
        |b| {
            lose_end(b, 0);
            lose_end(b, 1);
            b.truncate(2 * FRAME + 5);
        },
        true,
        "the last header is cut",
    );
    expect(
        3,
        |b| b[512..].fill(0),
        true,
        "only the first block arrived",
    );
}

#[test]
fn test_a_torn_first_group_of_a_segmented_log_is_cut() {
    // In one file, and over several.
    for segment in [1 << 20, 1_000] {
        for policy in POLICIES {
            let dir = tempfile::tempdir().unwrap();
            {
                let wal = Wal::open_segmented(dir.path(), segment).unwrap();
                for _ in 0..3 {
                    let _ = wal.append(&RECORD).unwrap();
                }
                wal.sync().unwrap();
            }
            // One bit of each record, wherever the files split.
            for n in 0..3 {
                let at = n * FRAME + 600;
                let path = segments(dir.path()).swap_remove(at / segment as usize);
                let mut bytes = fs::read(&path).unwrap();
                bytes[at % segment as usize] ^= 1;
                fs::write(&path, bytes).unwrap();
            }
            let wal = Wal::open_segmented_with(dir.path(), segment, config(policy)).unwrap();
            assert_eq!(wal.truncated_on_open(), 3 * FRAME as u64, "{policy:?}");
            assert_eq!(wal.iter().unwrap().count(), 0, "{policy:?}");
        }
    }
}

/// The price of the rule, on purpose: the first record was synced and is
/// damaged later, the second is torn. The file looks like a first group cut
/// short, and a single file keeps no mark to tell them apart, so both go.
#[test]
fn test_a_damaged_first_record_with_a_torn_one_behind_it_is_cut() {
    expect(
        2,
        |b| {
            b[100] ^= 1;
            lose_end(b, 1);
        },
        true,
        "damage, then a torn record",
    );
}

/// The same in a segmented log that was opened again in between: the first
/// record is below its mark, so this is known to be damage.
#[test]
fn test_a_damaged_first_record_below_the_mark_is_refused() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let wal = Wal::open_segmented(dir.path(), 1 << 20).unwrap();
            let _ = wal.append_and_sync(&RECORD).unwrap();
        }
        let segment = first_segment(dir.path());
        let mut bytes = fs::read(&segment).unwrap();
        assert_eq!(bytes.len(), 2 * FRAME);
        bytes[100] ^= 1;
        lose_end(&mut bytes, 1);
        fs::write(&segment, &bytes).unwrap();
        assert_refused(
            Wal::open_segmented_with(dir.path(), 1 << 20, config(policy)),
            "below the mark",
        );
        assert_eq!(fs::read(&segment).unwrap(), bytes, "{policy:?}");
    }
}

#[test]
fn test_what_is_not_a_torn_first_group_is_refused() {
    expect(
        3,
        |b| {
            lose_end(b, 0);
            lose_end(b, 1);
        },
        false,
        "the last record is intact",
    );
    expect(
        3,
        |b| {
            lose_end(b, 0);
            // The second length now runs past the end and hides the third.
            b[FRAME + 4..FRAME + 8].copy_from_slice(&4_000u32.to_le_bytes());
        },
        false,
        "an intact record the lengths do not lead to",
    );
    expect(
        3,
        |b| {
            (0..3).for_each(|n| lose_end(b, n));
            b[FRAME + 4..FRAME + 8].fill(0xFF);
        },
        false,
        "a length over the limit",
    );
    expect(
        3,
        |b| {
            (0..3).for_each(|n| lose_end(b, n));
            b[FRAME..FRAME + 8].fill(0);
        },
        false,
        "zeros for a header, and more behind them",
    );
}
