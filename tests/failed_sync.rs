//! A sync that fails, and the open that follows it.
//!
//! After a failed flush an operating system may keep the pages it could not
//! write, mark them clean, and go on serving them to readers. Linux does. The
//! bytes are then readable and not on the disk, and the next flush has
//! nothing to write and succeeds. A log opened in that state must not
//! acknowledge anything until what it read is really on the disk.
//!
//! [`Disk`] is a store with that behaviour: a cache in front of a disk, in
//! 512-byte blocks. A failed sync drops the dirty marks and keeps the bytes
//! readable. A power cut leaves only what a sync wrote.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use wal_db::{Wal, WalError, WalStore};

const BLOCK: u64 = 512;

#[derive(Default)]
struct State {
    /// What a read returns.
    cache: Vec<u8>,
    /// What a power cut leaves.
    disk: Vec<u8>,
    /// Blocks written since the last sync.
    dirty: BTreeSet<u64>,
    /// Syncs so far, failed ones included.
    syncs: u64,
    /// The syncs that fail, counted from 1.
    failing: Vec<u64>,
}

/// A store with a page cache that forgets what a failed sync could not write.
#[derive(Clone, Default)]
struct Disk(Arc<Mutex<State>>);

impl Disk {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Fail the syncs with these numbers, counted from 1 over the store's life.
    fn fail_syncs(&self, numbers: &[u64]) {
        self.state().failing = numbers.to_vec();
    }

    /// Fail the next sync, whichever it is.
    fn fail_next_sync(&self) {
        let mut state = self.state();
        let next = state.syncs + 1;
        state.failing = vec![next];
    }

    fn syncs(&self) -> u64 {
        self.state().syncs
    }

    /// Lose the cache: every read now sees the disk.
    fn power_cut(&self) {
        let mut state = self.state();
        state.cache = state.disk.clone();
        state.dirty.clear();
    }

    /// Open the log the way a caller does after dropping its last handle.
    fn open(&self) -> Result<Wal<Disk>, WalError> {
        Wal::with_store(self.clone())
    }
}

impl WalStore for Disk {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> wal_db::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut state = self.state();
        let end = offset as usize + bytes.len();
        if state.cache.len() < end {
            state.cache.resize(end, 0);
        }
        state.cache[offset as usize..end].copy_from_slice(bytes);
        for block in offset / BLOCK..=(end as u64 - 1) / BLOCK {
            let _ = state.dirty.insert(block);
        }
        Ok(())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> wal_db::Result<usize> {
        let state = self.state();
        let start = (offset as usize).min(state.cache.len());
        let n = buf.len().min(state.cache.len() - start);
        buf[..n].copy_from_slice(&state.cache[start..start + n]);
        Ok(n)
    }

    fn truncate(&self, len: u64) -> wal_db::Result<()> {
        let mut state = self.state();
        let len = len as usize;
        state.cache.truncate(len);
        if state.disk.len() > len {
            state.disk.truncate(len);
        }
        Ok(())
    }

    fn sync(&self) -> wal_db::Result<()> {
        let mut state = self.state();
        state.syncs += 1;
        let number = state.syncs;
        if state.failing.contains(&number) {
            // The pages are marked clean and stay readable.
            state.dirty.clear();
            return Err(WalError::from(io::Error::other("the device failed")));
        }
        let len = state.cache.len();
        if state.disk.len() < len {
            state.disk.resize(len, 0);
        }
        let dirty = std::mem::take(&mut state.dirty);
        for block in dirty {
            let from = (block * BLOCK) as usize;
            let to = (from + BLOCK as usize).min(len);
            if from < to {
                let bytes = state.cache[from..to].to_vec();
                state.disk[from..to].copy_from_slice(&bytes);
            }
        }
        Ok(())
    }

    fn len(&self) -> wal_db::Result<u64> {
        Ok(self.state().cache.len() as u64)
    }

    /// Nothing read through the cache is known to be on the disk.
    fn synced_to(&self) -> wal_db::Result<u64> {
        Ok(0)
    }
}

/// Record `i`: 40, 237, 434, 631 ... bytes, so records share blocks unevenly.
fn payload(i: u64) -> Vec<u8> {
    let len = 40 + (i * 197 % 900) as usize;
    let mut bytes: Vec<u8> = (0..len).map(|j| (i as usize * 131 + j * 7) as u8).collect();
    bytes[..8].copy_from_slice(&i.to_le_bytes());
    bytes
}

/// How many records the log holds, each checked against what was written.
fn count(wal: &Wal<Disk>) -> u64 {
    let mut n = 0;
    for entry in wal.iter().unwrap() {
        assert_eq!(entry.unwrap().into_data(), payload(n), "record {n}");
        n += 1;
    }
    n
}

/// What comes back after a power cut, on a device that works again.
fn after_power_cut(disk: &Disk) -> u64 {
    disk.power_cut();
    disk.fail_syncs(&[]);
    count(&disk.open().expect("the log opens after a power cut"))
}

/// The case as it was reported. Two records are synced. The sync of the
/// third fails. The caller opens the log again, and a fourth record's
/// `append_and_sync` returns `Ok`: four records are now acknowledged.
#[test]
fn test_a_record_acknowledged_after_a_reopen_survives_a_power_cut() {
    let disk = Disk::default();
    let wal = disk.open().unwrap();
    let _ = wal.append_and_sync(&payload(0)).unwrap();
    let _ = wal.append_and_sync(&payload(1)).unwrap();

    disk.fail_next_sync();
    assert!(wal.append_and_sync(&payload(2)).is_err());
    drop(wal);

    // The device is back. The log opens, with or without the third record.
    let wal = disk.open().unwrap();
    let held = count(&wal);
    let _ = wal.append_and_sync(&payload(held)).unwrap();
    let acknowledged = held + 1;
    drop(wal);

    let back = after_power_cut(&disk);
    assert!(
        back >= acknowledged,
        "{acknowledged} records were acknowledged and {back} came back"
    );
}

/// The shorter one: after the reopen, `sync` says everything is durable.
#[test]
fn test_a_sync_after_a_reopen_covers_what_the_open_found() {
    let disk = Disk::default();
    let wal = disk.open().unwrap();
    let _ = wal.append_and_sync(&payload(0)).unwrap();
    let _ = wal.append_and_sync(&payload(1)).unwrap();

    disk.fail_next_sync();
    assert!(wal.append_and_sync(&payload(2)).is_err());
    drop(wal);

    let wal = disk.open().unwrap();
    let held = count(&wal);
    wal.sync().unwrap();
    drop(wal);

    let back = after_power_cut(&disk);
    assert!(
        back >= held,
        "sync returned Ok with {held} records in the log and {back} came back"
    );
}

/// No sync failed at all: a process appended, and stopped before it synced.
/// The records are in the cache. The next process opens the log, finds them,
/// and its `sync` must put them on the disk before it says so.
#[test]
fn test_a_sync_after_an_open_covers_records_left_unsynced() {
    let disk = Disk::default();
    let wal = disk.open().unwrap();
    let _ = wal.append_and_sync(&payload(0)).unwrap();
    let _ = wal.append(&payload(1)).unwrap();
    let _ = wal.append(&payload(2)).unwrap();
    drop(wal); // the process stops here

    let wal = disk.open().unwrap();
    let held = count(&wal);
    assert_eq!(held, 3);
    wal.sync().unwrap();
    drop(wal);

    let back = after_power_cut(&disk);
    assert!(
        back >= held,
        "sync returned Ok with {held} records in the log and {back} came back"
    );
}

/// The device is still failing when the log is opened again: the open's own
/// flush fails. Nothing may be acknowledged from that open.
#[test]
fn test_an_open_on_a_device_still_failing_acknowledges_nothing() {
    let disk = Disk::default();
    let wal = disk.open().unwrap();
    let _ = wal.append_and_sync(&payload(0)).unwrap();
    let first = disk.syncs() + 1;
    // The sync of record 1 and the one after it, whoever issues it.
    disk.fail_syncs(&[first, first + 1]);
    assert!(wal.append_and_sync(&payload(1)).is_err());
    drop(wal);

    let mut acknowledged = 1;
    if let Ok(wal) = disk.open() {
        if wal.sync().is_ok() {
            acknowledged = count(&wal);
        }
    }

    let back = after_power_cut(&disk);
    assert!(
        back >= acknowledged,
        "{acknowledged} records were acknowledged and {back} came back"
    );
}

/// What the caller does when a sync fails.
#[derive(Clone, Copy, Debug)]
enum Caller {
    /// Opens the log again, syncs it, and counts what it holds as durable.
    ReopensAndSyncs,
    /// Opens the log again and counts nothing until a later record's
    /// `append_and_sync` returns.
    ReopensAndAppends,
}

/// Six records, with the `nth` sync failing (and the `also` after it, when
/// given). Returns how many records were acknowledged and how many syncs ran.
fn workload(disk: &Disk, caller: Caller, failing: &[u64]) -> (u64, u64) {
    disk.fail_syncs(failing);
    let mut acknowledged = 0;
    let Ok(mut wal) = disk.open() else {
        return (acknowledged, disk.syncs());
    };
    let mut next = 0;
    let mut failures = 0;
    while next < 6 {
        match wal.append_and_sync(&payload(next)) {
            Ok(_) => {
                next += 1;
                acknowledged = next;
            }
            Err(_) if failures < 3 => {
                failures += 1;
                drop(wal);
                wal = match disk.open() {
                    Ok(wal) => wal,
                    Err(_) => break,
                };
                next = count(&wal);
                if matches!(caller, Caller::ReopensAndSyncs) && wal.sync().is_ok() {
                    acknowledged = next;
                }
            }
            Err(_) => break,
        }
    }
    (acknowledged, disk.syncs())
}

/// Every sync of the workload fails in turn, alone and together with the
/// one after it, for both callers. Whatever was acknowledged comes back.
#[test]
fn test_no_acknowledged_record_is_lost_whichever_sync_fails() {
    let mut lost = Vec::new();
    for caller in [Caller::ReopensAndSyncs, Caller::ReopensAndAppends] {
        for pair in [false, true] {
            for nth in 1..=40u64 {
                let failing = if pair { vec![nth, nth + 1] } else { vec![nth] };
                let disk = Disk::default();
                let (acknowledged, syncs) = workload(&disk, caller, &failing);
                let back = after_power_cut(&disk);
                if back < acknowledged {
                    lost.push(format!(
                        "{caller:?}, sync {failing:?} failing: {acknowledged} acknowledged, {back} came back"
                    ));
                }
                if syncs < nth {
                    break; // the workload has no sync that late
                }
            }
        }
    }
    assert!(lost.is_empty(), "{}", lost.join("\n"));
}

// ---------------------------------------------------------------------------
// The stores that ship: what an open leaves on the disk.
// ---------------------------------------------------------------------------

/// The offset in a segmented log's `synced` file, if it has one.
fn mark(log: &std::path::Path) -> Option<u64> {
    let bytes = std::fs::read(log.join("synced")).ok()?;
    assert_eq!(bytes.len(), 12, "the mark is 12 bytes");
    Some(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
}

/// Every file under `dir`, by name, with its bytes.
fn files(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

#[test]
fn test_a_segmented_log_marks_how_far_it_is_synced_when_it_opens() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let wal = Wal::open_segmented(&log, 512).unwrap();
    let lsns: Vec<_> = (0..4)
        .map(|i| wal.append_and_sync(&payload(i)).unwrap())
        .collect();
    let end = wal.len();
    drop(wal);
    assert_eq!(mark(&log), None, "a new log has no mark until it has grown");

    let wal = Wal::open_segmented(&log, 512).unwrap();
    assert_eq!(mark(&log), Some(end));
    assert_eq!(wal.iter().unwrap().count(), 4);

    // A cut below the mark brings it down with it.
    wal.truncate_after(lsns[1]).unwrap();
    assert_eq!(mark(&log), Some(lsns[2].get()));
    let _ = wal.append_and_sync(&payload(2)).unwrap();
    drop(wal);

    let wal = Wal::open_segmented(&log, 512).unwrap();
    assert_eq!(mark(&log), Some(wal.len()));
    assert_eq!(wal.iter().unwrap().count(), 3);
}

/// Writing the records again at open changes nothing in them.
#[test]
fn test_an_open_leaves_every_byte_of_the_log_as_it_was() {
    let dir = tempfile::tempdir().unwrap();

    let single = dir.path().join("single");
    std::fs::create_dir(&single).unwrap();
    let wal = Wal::open(single.join("log.wal")).unwrap();
    for i in 0..6 {
        let _ = wal.append_and_sync(&payload(i)).unwrap();
    }
    drop(wal);
    let before = files(&single);
    drop(Wal::open(single.join("log.wal")).unwrap());
    assert_eq!(files(&single), before);
    assert_eq!(
        before.len(),
        1,
        "nothing is added next to a single-file log"
    );

    let segmented = dir.path().join("segmented");
    let wal = Wal::open_segmented(&segmented, 512).unwrap();
    for i in 0..6 {
        let _ = wal.append_and_sync(&payload(i)).unwrap();
    }
    drop(wal);
    let before = files(&segmented);
    drop(Wal::open_segmented(&segmented, 512).unwrap());
    let mut after = files(&segmented);
    after.retain(|(name, _)| name != "synced");
    assert_eq!(after, before);
}

/// While a log runs, the mark follows it: after 8 MiB has been synced there
/// is one, without any reopen.
#[test]
fn test_the_mark_moves_up_while_the_log_runs() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let wal = Wal::open_segmented(&log, 1024 * 1024).unwrap();
    let record = vec![0x5A; 1024 * 1024 - 8];
    for _ in 0..7 {
        let _ = wal.append_and_sync(&record).unwrap();
    }
    assert_eq!(mark(&log), None, "7 MiB is not yet 8");
    let _ = wal.append_and_sync(&record).unwrap();
    assert_eq!(mark(&log), Some(8 * 1024 * 1024));
    let _ = wal.append_and_sync(&record).unwrap();
    assert_eq!(
        mark(&log),
        Some(8 * 1024 * 1024),
        "the next one is at 16 MiB"
    );
}
