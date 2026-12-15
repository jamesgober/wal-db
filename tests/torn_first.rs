//! A log whose only record was cut short by a power loss, with the file
//! already at its full length (1.8.1). Nothing in it was acknowledged, so the
//! open cuts it, as it cuts such a record behind others. Before 1.8.1 it was
//! refused as "not a log".

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;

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

fn first_segment(dir: &Path) -> std::path::PathBuf {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wal"))
        .collect();
    names.sort();
    names.remove(0)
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
