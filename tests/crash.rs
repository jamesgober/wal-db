//! Power cuts at every point, on the `outage` kit's simulated disk.
//!
//! Built only with `RUSTFLAGS="--cfg outage"`, which routes the stores' file
//! system calls through `outage::fs` (see `src/lib.rs`). Each test runs a
//! workload once on the simulated disk, then opens the log on every state a
//! power cut could leave at every point and checks it: the records a `sync`
//! acknowledged are there, in order, with nothing before them missing, and
//! the open finds no damage before the tail (it opens with
//! [`OpenPolicy::Strict`], which refuses a log with intact data after a
//! damaged record).
//!
//! ```text
//! RUSTFLAGS="--cfg outage" cargo test --test crash
//! RUSTFLAGS="--cfg outage --cfg windows_path" cargo test --test crash
//! ```
//!
//! The second line, on a Unix host, builds the Windows code path, which
//! flushes no directory. That path is checked under the kit's ordered rule
//! for names (a name change is durable at the next flush of any file), the
//! Unix path under its strict rule (a name is durable once its directory is
//! flushed). Under the strict rule the Windows path fails at its first
//! record, and that is the platform: no directory can be flushed there.

#![cfg(outage)]

use std::path::Path;

use wal_db::{Lsn, OpenPolicy, Wal, WalConfig, WalError};

/// The bytes of record `i`: its number, padded so a few fill a segment.
fn record(i: usize) -> Vec<u8> {
    format!("record {i:04} {}", "x".repeat(i % 7)).into_bytes()
}

/// The record number `bytes` names, if it is one of [`record`]'s.
fn number(bytes: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(bytes).ok()?;
    let i: usize = text.strip_prefix("record ")?.get(..4)?.parse().ok()?;
    (bytes == record(i).as_slice()).then_some(i)
}

/// What a check reads back: each record's LSN and number, in log order.
fn read(wal: &Wal<impl wal_db::WalStore>) -> Result<Vec<(Lsn, usize)>, String> {
    let mut out = Vec::new();
    for entry in wal.iter().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| format!("a damaged record before the tail: {e}"))?;
        let i = number(entry.data())
            .ok_or_else(|| format!("{:?} is no record written", entry.data()))?;
        out.push((entry.lsn(), i));
    }
    Ok(out)
}

/// The numbers read are one run, `first, first + 1, ...`, with no gap.
fn one_run(records: &[(Lsn, usize)]) -> Result<(), String> {
    for pair in records.windows(2) {
        if pair[1].1 != pair[0].1 + 1 {
            return Err(format!("record {} follows record {}", pair[1].1, pair[0].1));
        }
    }
    Ok(())
}

/// The kit, with the rule for names that fits the code path built.
fn outage() -> outage::Outage {
    #[cfg(any(not(unix), windows_path))]
    let model = outage::Model::ordered();
    #[cfg(all(unix, not(windows_path)))]
    let model = outage::Model::strict();
    outage::Outage::new().model(model)
}

fn strict() -> WalConfig {
    WalConfig::new().with_open_policy(OpenPolicy::Strict)
}

/// A single-file log: records appended and synced one at a time, then three
/// appended together and synced once. Every record a sync covered survives.
#[test]
fn test_a_file_log_keeps_every_synced_record_across_a_power_cut() {
    let report = outage()
        .run(
            |root: &Path, acks| {
                let wal = Wal::open_with(root.join("log"), strict())?;
                for i in 0..4 {
                    let _ = wal.append(&record(i))?;
                    wal.sync()?;
                    acks.push(i);
                }
                for i in 4..7 {
                    let _ = wal.append(&record(i))?;
                }
                wal.sync()?;
                for i in 4..7 {
                    acks.push(i);
                }
                Ok::<(), WalError>(())
            },
            |root: &Path, acked: &[usize]| {
                let wal = Wal::open_with(root.join("log"), strict()).map_err(|e| e.to_string())?;
                let records = read(&wal)?;
                one_run(&records)?;
                if let Some(&(_, first)) = records.first() {
                    if first != 0 {
                        return Err(format!("the log starts at record {first}"));
                    }
                }
                match acked.last() {
                    Some(&last) if records.len() <= last => Err(format!(
                        "record {last} was synced; {} records are left",
                        records.len()
                    )),
                    _ => Ok(()),
                }
            },
        )
        .unwrap();
    // Small enough to check every state the model allows, at every point.
    assert!(report.exhaustive && report.states_checked > 0, "{report:?}");
}

/// What the segmented workload acknowledged.
#[derive(Debug, Clone, Copy)]
enum Ack {
    /// Record `i` is synced.
    Synced(usize),
    /// `truncate_before` at record `at` returned `head`, durable.
    Cut { at: usize, head: Lsn },
}

/// A segmented log with 64-byte segments, so records rotate through files:
/// records synced one at a time, and the prefix before record 5 dropped
/// after record 7. Every synced record from the head on survives; once the
/// cut returned, the log starts at or after its head, never before; and no
/// cut, done or under way, takes record 5 or anything after it.
#[test]
fn test_a_segmented_log_keeps_every_synced_record_and_its_head_across_a_power_cut() {
    let report = outage()
        .run(
            |root: &Path, acks| {
                let wal = Wal::open_segmented_with(root.join("log"), 64, strict())?;
                let mut lsns = Vec::new();
                for i in 0..12 {
                    lsns.push(wal.append(&record(i))?);
                    wal.sync()?;
                    acks.push(Ack::Synced(i));
                    if i == 7 {
                        let head = wal.truncate_before(lsns[5])?;
                        acks.push(Ack::Cut { at: 5, head });
                    }
                }
                Ok::<(), WalError>(())
            },
            |root: &Path, acked: &[Ack]| {
                let wal = Wal::open_segmented_with(root.join("log"), 64, strict())
                    .map_err(|e| e.to_string())?;
                let records = read(&wal)?;
                one_run(&records)?;
                let synced = acked.iter().rev().find_map(|ack| match ack {
                    Ack::Synced(i) => Some(*i),
                    Ack::Cut { .. } => None,
                });
                let cut = acked.iter().find_map(|ack| match ack {
                    Ack::Cut { at, head } => Some((*at, *head)),
                    Ack::Synced(_) => None,
                });
                let first = records.first().map(|&(lsn, i)| (lsn, i));
                match (synced, records.last()) {
                    (Some(last), Some(&(_, end))) if end < last => {
                        return Err(format!("record {last} was synced; the log ends at {end}"));
                    }
                    (Some(last), None) => {
                        return Err(format!("record {last} was synced; the log is empty"));
                    }
                    _ => {}
                }
                match (cut, first) {
                    (Some((at, head)), Some((lsn, i))) => {
                        if lsn < head {
                            return Err(format!(
                                "the log starts at {lsn:?}, before its head {head:?}"
                            ));
                        }
                        if i > at {
                            return Err(format!(
                                "the cut before record {at} took it: the log starts at record {i}"
                            ));
                        }
                    }
                    // A cut under way when the power went may have taken effect,
                    // never past its record.
                    (None, Some((_, i))) if i > 5 => {
                        return Err(format!("the log starts at record {i}; no cut goes past 5"));
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
    // Small enough to check every state the model allows, at every point.
    assert!(report.exhaustive && report.states_checked > 0, "{report:?}");
}

/// Record `i` of the torn-write workload: longer than a block of the disk.
fn long_record(i: usize) -> Vec<u8> {
    vec![i as u8 + 1; 700 + i]
}

/// Three long records, synced one at a time, on the log `open` opens, with
/// the power cut at every point. Every synced record is there whole, and the
/// log opens.
fn torn_records<S: wal_db::WalStore>(open: impl Fn(&Path) -> Result<Wal<S>, WalError>) {
    let every = outage::Budget::new(1 << 12, 1 << 20);
    let report = outage()
        .budget(every)
        .recovery(every)
        .run(
            |root: &Path, acks| {
                let wal = open(&root.join("log"))?;
                // The empty log is on the disk, and the kit cuts the power
                // from here on, so inside the first record too.
                wal.sync()?;
                acks.push(0);
                for i in 0..3 {
                    let _ = wal.append_and_sync(&long_record(i))?;
                    acks.push(i + 1);
                }
                Ok::<(), WalError>(())
            },
            |root: &Path, acked: &[usize]| {
                let wal = open(&root.join("log")).map_err(|e| e.to_string())?;
                let mut found = 0;
                for entry in wal.iter().map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| format!("a damaged record: {e}"))?;
                    if entry.data() != long_record(found) {
                        return Err(format!("record {found} is not what was written"));
                    }
                    found += 1;
                }
                let synced = acked.last().copied().unwrap_or(0);
                if found < synced {
                    return Err(format!("{synced} records synced, {found} found"));
                }
                Ok(())
            },
        )
        .unwrap();
    // Small enough to check every state the model allows, at every point.
    assert!(report.exhaustive && report.states_checked > 0, "{report:?}");
}

/// A power cut can tear a record that spans blocks with the file already at
/// its full length, the first record of a log as much as a later one. A
/// segment of 1,000 bytes splits the records over two files as well.
#[test]
fn test_a_torn_record_is_cut_wherever_it_is() {
    for policy in [OpenPolicy::TruncateTail, OpenPolicy::Strict] {
        let config = WalConfig::new().with_open_policy(policy);
        torn_records(|path| Wal::open_with(path, config));
        torn_records(|path| Wal::open_segmented_with(path, 1_000, config));
        torn_records(|path| Wal::open_segmented_with(path, 4_096, config));
    }
}

/// Three long records and one sync, twice. Once the first group is synced the
/// log opens after every power cut, and every synced record is there. Before
/// that the open may still refuse: a whole record behind a torn one, or a hole
/// where a header should be, also looks like a damaged log. Then nothing was
/// synced, so nothing is lost.
#[test]
fn test_a_power_cut_in_a_group_costs_no_synced_record() {
    torn_groups(|path| Wal::open(path));
    torn_groups(|path| Wal::open_segmented(path, 1_000));
    torn_groups(|path| Wal::open_segmented(path, 8_192));
}

fn torn_groups<S: wal_db::WalStore>(open: impl Fn(&Path) -> Result<Wal<S>, WalError>) {
    let report = outage()
        .budget(outage::Budget::new(1 << 10, 1 << 16))
        .recovery(outage::Budget::new(4, 1 << 10))
        .run(
            |root: &Path, acks| {
                let wal = open(&root.join("log"))?;
                wal.sync()?;
                acks.push(0);
                for group in 0..2 {
                    for i in 0..3 {
                        let _ = wal.append(&long_record(group * 3 + i))?;
                    }
                    wal.sync()?;
                    acks.push((group + 1) * 3);
                }
                Ok::<(), WalError>(())
            },
            |root: &Path, acked: &[usize]| {
                let synced = acked.last().copied().unwrap_or(0);
                let wal = match open(&root.join("log")) {
                    Ok(wal) => wal,
                    Err(WalError::Corruption { offset: 0, .. }) if synced == 0 => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                };
                let mut found = 0;
                for entry in wal.iter().map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| format!("a damaged record: {e}"))?;
                    if entry.data() != long_record(found) {
                        return Err(format!("record {found} is not what was written"));
                    }
                    found += 1;
                }
                if found < synced {
                    return Err(format!("{synced} records synced, {found} found"));
                }
                Ok(())
            },
        )
        .unwrap();
    assert!(report.states_checked > 0);
}
