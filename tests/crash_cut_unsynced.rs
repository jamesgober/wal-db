//! Power cuts under [`OpenPolicy::CutUnsynced`]: no state of a power cut is
//! refused, no record a sync acknowledged is lost, and damage to one is never
//! cut, also when an older wal-db wrote to the log in between.
//!
//! Every test runs on the `outage` kit's simulated disk:
//!
//! ```text
//! RUSTFLAGS="--cfg outage" cargo test --test crash_cut_unsynced
//! RUSTFLAGS="--cfg outage --cfg windows_path" cargo test --test crash_cut_unsynced
//! ```
//!
//! and on a real ext4 or XFS over `dm-log-writes`, where this crate and the
//! older one are built as they ship. That needs Linux and root, or `sudo`
//! without a password:
//!
//! ```text
//! WAL_CRASH_FS=xfs WAL_CRASH_WORK=/tmp/wal WAL_CRASH_MNT=/mnt/wal \
//!   cargo test --test crash_cut_unsynced -- --ignored --test-threads=1 --nocapture
//! ```

#![cfg(any(outage, target_os = "linux"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    missing_docs
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use outage::{Acks, Budget, Outage, Report};
use wal_db::{Lsn, OpenPolicy, SegmentedStore, SyncedMark, Wal, WalConfig, WalError, WalStore};

type Failed = Box<dyn std::error::Error + Send + Sync>;

const LARGE: u64 = 1 << 20;

fn config(policy: OpenPolicy) -> WalConfig {
    WalConfig::new().with_open_policy(policy)
}

/// The bytes of record `i`, each of another length.
fn record(i: usize) -> Vec<u8> {
    vec![i as u8 + 1; 600 + 37 * i]
}

/// The disk a test runs on.
#[derive(Clone, Copy)]
enum Disk {
    /// The simulated one, which tears a write at every `block` bytes.
    #[cfg_attr(not(outage), allow(dead_code))]
    Simulated { block: u64 },
    #[cfg_attr(any(outage, not(target_os = "linux")), allow(dead_code))]
    Real,
}

impl Disk {
    fn kit(self, name: &str) -> Outage {
        match self {
            Disk::Simulated { block } => {
                // The rule for names that fits the code path built, as in
                // `tests/crash.rs`.
                #[cfg(any(not(unix), windows_path))]
                let model = outage::Model::ordered();
                #[cfg(all(unix, not(windows_path)))]
                let model = outage::Model::strict();
                Outage::new()
                    .model(model.block(block))
                    .budget(Budget::new(1 << 10, 1 << 15))
                    .recovery(Budget::new(4, 1 << 10))
            }
            Disk::Real => {
                use outage::kernel::{FileSystem, Kernel};
                let var = |v: &str| {
                    PathBuf::from(std::env::var_os(v).unwrap_or_else(|| panic!("{v} is not set")))
                };
                let fs = match std::env::var("WAL_CRASH_FS").as_deref() {
                    Ok("xfs") => FileSystem::Xfs,
                    Ok("ext4") => FileSystem::Ext4,
                    other => panic!("WAL_CRASH_FS is {other:?}, not ext4 or xfs"),
                };
                let kernel = Kernel::new(var("WAL_CRASH_WORK").join(name), var("WAL_CRASH_MNT"))
                    .file_system(fs)
                    .subsets(8);
                Outage::new().kernel(kernel).recovery(Budget::new(2, 32))
            }
        }
    }
}

/// The numbers of the records in the log, in order.
fn read(wal: &Wal<impl WalStore>) -> Result<Vec<usize>, String> {
    let mut found = Vec::new();
    for entry in wal.iter().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let i = usize::from(entry.data()[0]) - 1;
        if entry.data() != record(i) {
            return Err(format!("record {i} is not what was written"));
        }
        found.push(i);
    }
    Ok(found)
}

fn print(name: &str, report: &Report, refused: &AtomicUsize) {
    println!(
        "{name}: {} states, {} refused",
        report.states_checked,
        refused.load(Ordering::SeqCst)
    );
}

// ---------------------------------------------------------------------------
// One writer
// ---------------------------------------------------------------------------

/// Groups of one to four records, each synced once, from the first open of a
/// new log on. Returns how many states the open refused.
fn groups(disk: Disk, name: &str, config: WalConfig, size: u64, drop_prefix: bool) -> usize {
    let refused = AtomicUsize::new(0);
    let report = disk
        .kit(name)
        .run(
            |root: &Path, acks: &mut Acks<usize>| {
                // So that the power also goes inside the first open.
                acks.push(0);
                let wal = Wal::open_segmented_with(root.join("log"), size, config)?;
                let mut next = 0;
                for (turn, group) in [1usize, 4, 3, 2].into_iter().enumerate() {
                    let mut first = None;
                    for _ in 0..group {
                        let at = wal.append(&record(next))?;
                        let _ = first.get_or_insert(at);
                        next += 1;
                    }
                    wal.sync()?;
                    acks.push(next);
                    if turn == 1 && drop_prefix {
                        // Up to record 1.
                        let _ = wal.truncate_before(first.unwrap())?;
                    }
                }
                Ok::<(), Failed>(())
            },
            |root: &Path, acks: &[usize]| {
                let acked = acks.last().copied().unwrap_or(0);
                let wal = match Wal::open_segmented_with(root.join("log"), size, config) {
                    Ok(wal) => wal,
                    Err(WalError::Corruption { .. }) => {
                        let _ = refused.fetch_add(1, Ordering::SeqCst);
                        return Ok(());
                    }
                    Err(e) => return Err(e.to_string()),
                };
                let found = read(&wal)?;
                let first = usize::from(drop_prefix && found.first() == Some(&1));
                if found != (first..first + found.len()).collect::<Vec<_>>() {
                    return Err(format!("the log holds {found:?}"));
                }
                if first + found.len() < acked {
                    return Err(format!("{acked} were acknowledged, {found:?} are left"));
                }
                Ok(())
            },
        )
        .unwrap();
    print(name, &report, &refused);
    assert!(report.states_checked > 0);
    refused.into_inner()
}

fn no_group_is_refused(disk: Disk) {
    for size in [2_000, LARGE] {
        for wipe in [false, true] {
            for drop_prefix in [false, true] {
                let name = format!("groups-{size}-wipe-{wipe}-drop-{drop_prefix}");
                let cut = config(OpenPolicy::CutUnsynced).with_secure_delete(wipe);
                assert_eq!(groups(disk, &name, cut, size, drop_prefix), 0, "{name}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Several writers
// ---------------------------------------------------------------------------

/// Three threads append and sync at once, so a group is torn while another
/// thread's sync writes the mark. Returns how many states were refused.
fn threads(disk: Disk, name: &str, size: u64) -> usize {
    const THREADS: usize = 3;
    const EACH: usize = 3;
    let config = config(OpenPolicy::CutUnsynced).with_secure_delete(true);
    let refused = AtomicUsize::new(0);
    let report = disk
        .kit(name)
        .run(
            |root: &Path, acks: &mut Acks<Option<usize>>| {
                acks.push(None);
                let wal = Wal::open_segmented_with(root.join("log"), size, config)?;
                let acks = Mutex::new(acks);
                let start = std::sync::Barrier::new(THREADS);
                std::thread::scope(|scope| {
                    let running: Vec<_> = (0..THREADS)
                        .map(|thread| {
                            let (wal, acks, start) = (&wal, &acks, &start);
                            scope.spawn(move || {
                                let _ = start.wait();
                                for turn in 0..EACH {
                                    let i = thread * EACH + turn;
                                    let _ = wal.append(&record(i))?;
                                    wal.sync()?;
                                    acks.lock().unwrap().push(Some(i));
                                }
                                Ok::<(), WalError>(())
                            })
                        })
                        .collect();
                    for thread in running {
                        thread.join().unwrap()?;
                    }
                    Ok::<(), Failed>(())
                })
            },
            |root: &Path, acks: &[Option<usize>]| {
                let wal = match Wal::open_segmented_with(root.join("log"), size, config) {
                    Ok(wal) => wal,
                    Err(WalError::Corruption { .. }) => {
                        let _ = refused.fetch_add(1, Ordering::SeqCst);
                        return Ok(());
                    }
                    Err(e) => return Err(e.to_string()),
                };
                let found = read(&wal)?;
                let set: BTreeSet<usize> = found.iter().copied().collect();
                if set.len() != found.len() {
                    return Err(format!("a record is there twice: {found:?}"));
                }
                match acks.iter().flatten().find(|i| !set.contains(*i)) {
                    Some(i) => Err(format!("record {i} was acknowledged, {found:?} are left")),
                    None => Ok(()),
                }
            },
        )
        .unwrap();
    print(name, &report, &refused);
    assert!(report.states_checked > 0);
    refused.into_inner()
}

// ---------------------------------------------------------------------------
// A group torn by another writer's flush
// ---------------------------------------------------------------------------
//
// A file system shows no bytes past the size it has on the disk, and that size
// only grows with a flush. So a power cut while one thread appends and syncs
// leaves a shorter file, not a torn group. With several threads it does tear
// one: a flush for an earlier record takes everything written so far, also a
// record whose neighbour below is still on its way. The file then has a hole
// with a whole record behind it until the next flush.

/// Record `i`: its number, then bytes that go with it.
fn numbered(i: usize, len: usize) -> Vec<u8> {
    let mut data = vec![(i % 251) as u8 + 1; len];
    data[..4].copy_from_slice(&(i as u32).to_le_bytes());
    data
}

/// Records of two tests below: small ones and ones of many pages.
fn mixed(i: usize) -> Vec<u8> {
    numbered(i, [300, 21_000, 90, 5_000, 700, 60_000][i % 6] + i)
}

/// What one run found.
#[derive(Debug, Default)]
struct Torn {
    /// The log was written under `Strict`, so only that policy opens it.
    written_strict: bool,
    /// States checked, those of a second cut during the open included.
    states: AtomicUsize,
    /// Those that hold records no acknowledgement covers: the power went
    /// with part of a group, or all of it, already on the disk.
    ahead: AtomicUsize,
    /// Those that `Strict` refuses, in a copy.
    strict: AtomicUsize,
    /// Those that `CutUnsynced` refuses.
    cut: AtomicUsize,
}

impl Torn {
    /// Fewer states on the simulated disk: the records are long, and each
    /// state is copied to a real one.
    fn kit(disk: Disk, name: &str) -> Outage {
        match disk {
            Disk::Simulated { .. } => disk
                .kit(name)
                .budget(Budget::new(4, 800))
                .without_recovery_crashes(),
            Disk::Real => disk.kit(name),
        }
    }

    /// Opens one state under both policies. Under `CutUnsynced` no record in
    /// `acks` may be missing.
    fn check(&self, root: &Path, size: u64, acks: &[Option<usize>]) -> Result<(), String> {
        let add = |count: &AtomicUsize| {
            let _ = count.fetch_add(1, Ordering::SeqCst);
        };
        let dir = root.join("log");
        add(&self.states);
        if outage::fs::exists(&dir).map_err(|e| e.to_string())? {
            let copy = tempfile::tempdir().map_err(|e| e.to_string())?;
            for file in outage::fs::read_dir(&dir).map_err(|e| e.to_string())? {
                let file = file.map_err(|e| e.to_string())?;
                let to = copy.path().join(file.file_name());
                outage::fs::read(file.path())
                    .and_then(|bytes| std::fs::write(to, bytes))
                    .map_err(|e| e.to_string())?;
            }
            match Wal::open_segmented_with(copy.path(), size, config(OpenPolicy::Strict)) {
                Ok(_) => {}
                Err(WalError::Corruption { .. }) => add(&self.strict),
                Err(e) => return Err(e.to_string()),
            }
        }
        let policy = if self.written_strict {
            OpenPolicy::Strict
        } else {
            OpenPolicy::CutUnsynced
        };
        let wal = match Wal::open_segmented_with(&dir, size, config(policy)) {
            Ok(wal) => wal,
            Err(WalError::Corruption { .. }) => {
                if !self.written_strict {
                    add(&self.cut);
                }
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut found = BTreeSet::new();
        for entry in wal.iter().map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let (number, _) = entry.data().split_first_chunk().unwrap();
            let i = u32::from_le_bytes(*number) as usize;
            if entry.data() != numbered(i, entry.data().len()) || !found.insert(i) {
                return Err(format!(
                    "record {i} is not what was written, or there twice"
                ));
            }
        }
        if found.len() > acks.iter().flatten().count() {
            add(&self.ahead);
        }
        match acks.iter().flatten().find(|i| !found.contains(*i)) {
            Some(i) => Err(format!("record {i} was acknowledged, {found:?} are left")),
            None => Ok(()),
        }
    }

    /// Prints the counts and returns how many states each policy refused.
    fn counts(self, name: &str) -> (usize, usize) {
        let (strict, cut) = (self.strict.into_inner(), self.cut.into_inner());
        let states = self.states.into_inner();
        let ahead = self.ahead.into_inner();
        let states = format!("{states} states, {ahead} with unacknowledged records");
        if self.written_strict {
            println!("{name}: {states}, Strict refused {strict}");
        } else {
            println!("{name}: {states}, Strict refused {strict}, CutUnsynced refused {cut}");
        }
        (strict, cut)
    }
}

/// Where the threads of [`late`] are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    Free,
    /// The next flush waits.
    FlushNext,
    Flushing,
    /// The next write waits.
    WriteNext,
    Writing,
}

#[derive(Default)]
struct Gate {
    turn: Mutex<Option<Turn>>,
    moved: Condvar,
}

impl Gate {
    fn set(&self, turn: Turn) {
        *self.turn.lock().unwrap() = Some(turn);
        self.moved.notify_all();
    }

    fn wait(&self, until: impl Fn(Turn) -> bool) {
        let turn = self.turn.lock().unwrap();
        drop(
            self.moved
                .wait_while(turn, |turn| !until(turn.unwrap_or(Turn::Free)))
                .unwrap(),
        );
    }

    /// If the turn is `from`, makes it `to` and waits until it is another.
    fn stop(&self, from: Turn, to: Turn, until: impl Fn(Turn) -> bool) {
        {
            let mut turn = self.turn.lock().unwrap();
            if *turn != Some(from) {
                return;
            }
            *turn = Some(to);
        }
        self.moved.notify_all();
        self.wait(until);
    }
}

/// The store as it ships, with a write or a flush that takes its time.
struct Late<'a> {
    inner: SegmentedStore,
    flush: &'a Gate,
    write: &'a Gate,
}

impl WalStore for Late<'_> {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> wal_db::Result<()> {
        self.write
            .stop(Turn::WriteNext, Turn::Writing, |turn| turn == Turn::Free);
        self.inner.write_at(offset, bytes)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> wal_db::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn truncate(&self, len: u64) -> wal_db::Result<()> {
        self.inner.truncate(len)
    }
    fn sync(&self) -> wal_db::Result<()> {
        self.flush
            .stop(Turn::FlushNext, Turn::Flushing, |turn| turn == Turn::Free);
        self.inner.sync()
    }
    fn len(&self) -> wal_db::Result<u64> {
        self.inner.len()
    }
    fn synced_to(&self) -> wal_db::Result<u64> {
        self.inner.synced_to()
    }
    fn mark_synced(&self, offset: u64) -> wal_db::Result<()> {
        self.inner.mark_synced(offset)
    }
    fn synced_mark(&self) -> wal_db::Result<SyncedMark> {
        self.inner.synced_mark()
    }
    fn mark_synced_exactly(&self, offset: u64) -> wal_db::Result<()> {
        self.inner.mark_synced_exactly(offset)
    }
}

/// Four times over: a thread appends a record and syncs it, and while that
/// flush waits, a second thread is slow to write the next record and a third
/// has written the ones after it. The flush takes those and not the slow one.
/// Returns how many states each policy refused.
fn late(disk: Disk, name: &str, size: u64) -> (usize, usize) {
    let torn = Torn::default();
    let _ = Torn::kit(disk, name)
        .run(
            |root: &Path, acks: &mut Acks<Option<usize>>| {
                acks.push(None);
                let (flush, write) = (Gate::default(), Gate::default());
                let store = Late {
                    inner: SegmentedStore::open(root.join("log"), size)?,
                    flush: &flush,
                    write: &write,
                };
                let wal = Wal::with_store_and_config(store, config(OpenPolicy::CutUnsynced))?;
                for first in [0, 4, 8, 12] {
                    let _ = std::thread::scope(|scope| {
                        flush.set(Turn::FlushNext);
                        let synced = scope.spawn(|| wal.append_and_sync(&mixed(first)));
                        flush.wait(|turn| turn == Turn::Flushing);
                        write.set(Turn::WriteNext);
                        let slow = scope.spawn(|| wal.append(&mixed(first + 1)));
                        write.wait(|turn| turn == Turn::Writing);
                        let after = wal
                            .append(&mixed(first + 2))
                            .and_then(|_| wal.append(&mixed(first + 3)));
                        flush.set(Turn::Free);
                        let synced = synced.join().unwrap();
                        if synced.is_ok() {
                            acks.push(Some(first));
                        }
                        write.set(Turn::Free);
                        let slow = slow.join().unwrap();
                        synced.and(after).and(slow)
                    })?;
                    wal.sync()?;
                    for i in first + 1..first + 4 {
                        acks.push(Some(i));
                    }
                }
                Ok::<(), Failed>(())
            },
            |root: &Path, acks: &[Option<usize>]| torn.check(root, size, acks),
        )
        .unwrap();
    torn.counts(name)
}

/// The same with nothing held back: eight threads append records of mixed
/// sizes and sync every second one. How often a flush tears a group is up to
/// the scheduler. Returns how many states each policy refused.
fn writers(disk: Disk, name: &str, size: u64) -> (usize, usize) {
    const THREADS: usize = 8;
    const EACH: usize = 12;
    let torn = Torn::default();
    let _ = Torn::kit(disk, name)
        .run(
            |root: &Path, acks: &mut Acks<Option<usize>>| {
                acks.push(None);
                let cut = config(OpenPolicy::CutUnsynced);
                let wal = Wal::open_segmented_with(root.join("log"), size, cut)?;
                let acks = Mutex::new(acks);
                let start = std::sync::Barrier::new(THREADS);
                std::thread::scope(|scope| {
                    let running: Vec<_> = (0..THREADS)
                        .map(|thread| {
                            let (wal, acks, start) = (&wal, &acks, &start);
                            scope.spawn(move || {
                                let _ = start.wait();
                                for turn in (0..EACH).step_by(2) {
                                    let i = thread * EACH + turn;
                                    let _ = wal.append(&mixed(i))?;
                                    let _ = wal.append_and_sync(&mixed(i + 1))?;
                                    let mut acks = acks.lock().unwrap();
                                    acks.push(Some(i));
                                    acks.push(Some(i + 1));
                                }
                                Ok::<(), WalError>(())
                            })
                        })
                        .collect();
                    for thread in running {
                        thread.join().unwrap()?;
                    }
                    Ok::<(), Failed>(())
                })
            },
            |root: &Path, acks: &[Option<usize>]| torn.check(root, size, acks),
        )
        .unwrap();
    torn.counts(name)
}

/// One writer at a time: a group of records, one sync, the next group. The
/// shape of a database whose commits take turns at the log.
#[cfg(all(target_os = "linux", not(outage)))]
#[derive(Clone, Copy)]
struct OneWriter {
    segment: u64,
    /// How many records each group has.
    groups: &'static [usize],
    /// The length of record `i`.
    len: fn(usize) -> usize,
    /// How long the writer stops half way through a group, and again before
    /// its sync.
    pause: std::time::Duration,
    /// Whether another file on the same file system is written and flushed
    /// all the while.
    neighbour: bool,
}

/// Returns how many states each policy refused.
#[cfg(all(target_os = "linux", not(outage)))]
fn one_writer(name: &str, policy: OpenPolicy, shape: OneWriter) -> (usize, usize) {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    let torn = Torn {
        written_strict: policy == OpenPolicy::Strict,
        ..Torn::default()
    };
    let name = format!("{name}-{policy:?}");
    let report = Torn::kit(Disk::Real, &name)
        .run(
            |root: &Path, acks: &mut Acks<Option<usize>>| {
                acks.push(None);
                let config = config(policy).with_secure_delete(true);
                let wal = Wal::open_segmented_with(root.join("log"), shape.segment, config)?;
                let done = AtomicBool::new(false);
                std::thread::scope(|scope| {
                    let neighbour = scope.spawn(|| {
                        let mut file = std::fs::File::create(root.join("neighbour"))?;
                        while shape.neighbour && !done.load(Ordering::SeqCst) {
                            file.write_all(&[7; 100])?;
                            file.sync_all()?;
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Ok::<(), std::io::Error>(())
                    });
                    let mut write = || {
                        let mut next = 0;
                        for &group in shape.groups {
                            let first = next;
                            for turn in 0..group {
                                if turn == group / 2 {
                                    std::thread::sleep(shape.pause);
                                }
                                let _ = wal.append(&numbered(next, (shape.len)(next)))?;
                                next += 1;
                            }
                            std::thread::sleep(shape.pause);
                            wal.sync()?;
                            // Each push is a mark in the device's log: the
                            // last one says it for the group.
                            debug_assert!(first < next);
                            acks.push(Some(next - 1));
                        }
                        Ok::<(), Failed>(())
                    };
                    let written = write();
                    done.store(true, Ordering::SeqCst);
                    neighbour.join().unwrap()?;
                    written
                })
            },
            |root: &Path, acks: &[Option<usize>]| {
                // A sync covers every record before it.
                let all: Vec<Option<usize>> = match acks.iter().flatten().max() {
                    Some(&last) => (0..=last).map(Some).collect(),
                    None => Vec::new(),
                };
                torn.check(root, shape.segment, &all)
            },
        )
        .unwrap();
    println!("{name}: {report}");
    torn.counts(&name)
}

/// The sizes of a segment in the two tests: many segments, and one.
const SIZES: [u64; 2] = [16_384, 1 << 22];

// ---------------------------------------------------------------------------
// An older wal-db in between
// ---------------------------------------------------------------------------

/// What comes between two opens under the policy.
#[derive(Clone, Copy, Debug)]
enum Between {
    Older,
    OlderTruncates,
    Strict,
}

#[derive(Clone, Copy)]
enum Step {
    Start,
    Record(u64),
    /// Everything from here on is dropped, on purpose.
    Dropped(u64),
}

fn older() -> wal_db_1_8::WalConfig {
    wal_db_1_8::WalConfig::new()
        .with_open_policy(wal_db_1_8::OpenPolicy::Strict)
        .with_secure_delete(true)
}

/// Change one byte in place, through the file system the test runs on.
fn damage(dir: &Path, at: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let path = dir.join(format!("{:020}.wal", 0));
    let mut file = outage::fs::OpenOptions::new().write(true).open(path)?;
    let _ = file.seek(SeekFrom::Start(at))?;
    file.write_all(&[0xEE])?;
    file.sync_all()
}

/// `before` records under the policy, then an older build or another policy
/// takes over, the power cut at every point, inside every open too. In each
/// state an acknowledged record with another one behind it is then damaged:
/// the open under the policy has to refuse it.
fn in_between(disk: Disk, between: Between, before: usize, drop_prefix: bool) {
    let name = format!("{between:?}-after-{before}-drop-{drop_prefix}");
    let cut = config(OpenPolicy::CutUnsynced).with_secure_delete(true);
    let strict = config(OpenPolicy::Strict).with_secure_delete(true);
    let damaged = AtomicUsize::new(0);
    let refused = AtomicUsize::new(0);
    let report = disk
        .kit(&name)
        .run(
            |root: &Path, acks: &mut Acks<Step>| {
                let dir = root.join("log");
                acks.push(Step::Start);
                {
                    let wal = Wal::open_segmented_with(&dir, LARGE, cut)?;
                    let mut at = 0;
                    for i in 0..before {
                        at = wal.append_and_sync(&record(i))?.get();
                        acks.push(Step::Record(at));
                    }
                    if drop_prefix {
                        let _ = wal.truncate_before(Lsn::new(at))?;
                    }
                }
                if matches!(between, Between::Strict) {
                    let wal = Wal::open_segmented_with(&dir, LARGE, strict)?;
                    for i in before..before + 3 {
                        acks.push(Step::Record(wal.append_and_sync(&record(i))?.get()));
                    }
                    return Ok::<(), Failed>(());
                }
                let wal = wal_db_1_8::Wal::open_segmented_with(&dir, LARGE, older())?;
                let first = wal.append_and_sync(&record(before))?;
                acks.push(Step::Record(first.get()));
                for i in before + 1..before + 3 {
                    acks.push(Step::Record(wal.append_and_sync(&record(i))?.get()));
                }
                if matches!(between, Between::OlderTruncates) {
                    acks.push(Step::Dropped(first.get() + 1));
                    wal.truncate_after(first)?;
                    for i in before + 3..before + 5 {
                        acks.push(Step::Record(wal.append_and_sync(&record(i))?.get()));
                    }
                }
                Ok(())
            },
            |root: &Path, steps: &[Step]| {
                let dir = root.join("log");
                let mut acked: Vec<u64> = Vec::new();
                for step in steps {
                    match *step {
                        Step::Start => {}
                        Step::Record(at) => acked.push(at),
                        Step::Dropped(from) => acked.retain(|&at| at < from),
                    }
                }
                let hit = match acked.as_slice() {
                    [.., at, _] if !drop_prefix || acked.len() > before + 1 => Some(*at),
                    _ => None,
                };
                if let Some(at) = hit {
                    let _ = damaged.fetch_add(1, Ordering::SeqCst);
                    damage(&dir, at + 8 + 50).map_err(|e| e.to_string())?;
                }
                match (hit, Wal::open_segmented_with(&dir, LARGE, cut)) {
                    (_, Err(WalError::Corruption { .. })) => {
                        if hit.is_none() {
                            let _ = refused.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(())
                    }
                    (_, Err(e)) => Err(e.to_string()),
                    (Some(at), Ok(wal)) => {
                        // The kit cuts the power inside the damage too: the
                        // byte may not have changed.
                        let left = read(&wal)?.len();
                        let want = acked.len() - if drop_prefix { before } else { 0 };
                        if left >= want {
                            return Ok(());
                        }
                        Err(format!(
                            "the record at {at} was damaged; the open cut {} bytes",
                            wal.truncated_on_open()
                        ))
                    }
                    (None, Ok(wal)) => {
                        let left = read(&wal)?.len();
                        if !drop_prefix && left < acked.len() {
                            return Err(format!("{} acknowledged, {left} left", acked.len()));
                        }
                        Ok(())
                    }
                }
            },
        )
        .unwrap();
    print(&name, &report, &refused);
    assert!(damaged.into_inner() > 0);
}

fn nothing_is_cut_after_another_build(disk: Disk) {
    for between in [Between::Older, Between::OlderTruncates, Between::Strict] {
        for (before, drop_prefix) in [(0, false), (1, false), (2, false), (2, true)] {
            in_between(disk, between, before, drop_prefix);
        }
    }
}

/// A log only an older build wrote to, opened again and again, with records
/// cut off its end: no power cut leaves its mark above the end of the log, so
/// the first open under the policy never takes it for one that lost records.
fn a_mark_of_an_older_build_is_never_too_high(disk: Disk) {
    let refused = AtomicUsize::new(0);
    let report = disk
        .kit("older-alone")
        .run(
            |root: &Path, acks: &mut Acks<()>| {
                let open = || {
                    wal_db_1_8::Wal::open_segmented_with(root.join("log"), 2_000, older())
                        .map_err(Failed::from)
                };
                acks.push(());
                let mut next = 0;
                for turn in 0..3 {
                    let wal = open()?;
                    let mut lsns = Vec::new();
                    for _ in 0..3 {
                        lsns.push(wal.append(&record(next))?);
                        next += 1;
                    }
                    wal.sync()?;
                    acks.push(());
                    drop(wal);
                    // The mark is at the end of the log now.
                    let wal = open()?;
                    if turn < 2 {
                        wal.truncate_after(lsns[turn])?;
                        acks.push(());
                    }
                }
                Ok::<(), Failed>(())
            },
            |root: &Path, _: &[()]| {
                let dir = root.join("log");
                let cut = config(OpenPolicy::CutUnsynced).with_secure_delete(true);
                match Wal::open_segmented_with(&dir, 2_000, cut) {
                    Ok(_) => Ok(()),
                    Err(WalError::Corruption { reason, .. })
                        if !reason.contains("had reached the disk") =>
                    {
                        let _ = refused.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                    Err(e) => Err(e.to_string()),
                }
            },
        )
        .unwrap();
    print("older-alone", &report, &refused);
}

// ---------------------------------------------------------------------------
// The simulated disk
// ---------------------------------------------------------------------------

#[cfg(outage)]
mod simulated {
    use super::*;

    const DISK: Disk = Disk::Simulated { block: 512 };

    #[test]
    fn test_no_torn_group_is_refused_and_nothing_acknowledged_is_lost() {
        no_group_is_refused(DISK);
    }

    /// The workload reaches what the policy is for: `Strict` refuses some.
    #[test]
    fn test_strict_refuses_some_of_the_same_states() {
        let strict = config(OpenPolicy::Strict).with_secure_delete(true);
        assert!(groups(DISK, "strict", strict, LARGE, false) > 0);
    }

    /// Inside the mark as well.
    #[test]
    fn test_a_write_torn_at_any_byte_is_not_refused_either() {
        let cut = config(OpenPolicy::CutUnsynced).with_secure_delete(true);
        for size in [2_000, LARGE] {
            let name = format!("any-byte-{size}");
            let disk = Disk::Simulated { block: 1 };
            assert_eq!(groups(disk, &name, cut, size, true), 0);
        }
    }

    #[test]
    fn test_threads_that_append_and_sync_at_once() {
        for turn in 0..4 {
            for size in [2_000, LARGE] {
                assert_eq!(threads(DISK, &format!("threads-{size}-{turn}"), size), 0);
            }
        }
    }

    #[test]
    fn test_a_group_torn_by_another_writers_flush_is_cut() {
        for size in SIZES {
            let (strict, cut) = late(DISK, &format!("late-{size}"), size);
            assert!(strict > 0 && cut == 0, "{strict} and {cut}");
            let (_, cut) = writers(DISK, &format!("writers-{size}"), size);
            assert_eq!(cut, 0);
        }
    }

    #[test]
    fn test_nothing_is_cut_after_another_build_or_policy() {
        nothing_is_cut_after_another_build(DISK);
    }

    #[test]
    fn test_a_mark_of_an_older_build_is_never_above_the_end() {
        a_mark_of_an_older_build_is_never_too_high(DISK);
    }

    /// A store over which another thread appends the next group while a mark
    /// is being written: its bytes go in just before the mark's.
    struct Racing {
        inner: SegmentedStore,
        frames: Vec<(u64, Vec<u8>)>,
        ends: Vec<u64>,
    }

    impl WalStore for Racing {
        fn write_at(&self, offset: u64, bytes: &[u8]) -> wal_db::Result<()> {
            self.inner.write_at(offset, bytes)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> wal_db::Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn truncate(&self, len: u64) -> wal_db::Result<()> {
            self.inner.truncate(len)
        }
        fn sync(&self) -> wal_db::Result<()> {
            self.inner.sync()
        }
        fn len(&self) -> wal_db::Result<u64> {
            self.inner.len()
        }
        fn synced_to(&self) -> wal_db::Result<u64> {
            self.inner.synced_to()
        }
        fn mark_synced(&self, offset: u64) -> wal_db::Result<()> {
            self.inner.mark_synced(offset)
        }
        fn synced_mark(&self) -> wal_db::Result<SyncedMark> {
            self.inner.synced_mark()
        }
        fn mark_synced_exactly(&self, offset: u64) -> wal_db::Result<()> {
            let end = self.ends.iter().find(|&&end| end > offset);
            if let (Some(&end), true) = (end, offset > 0) {
                for (at, frame) in &self.frames {
                    if (offset..end).contains(at) {
                        self.inner.write_at(*at, frame)?;
                    }
                }
            }
            self.inner.mark_synced_exactly(offset)
        }
    }

    /// The one refusal a power cut can still cause, as the docs say: the mark
    /// itself is torn, inside a sector, while another thread's append is torn
    /// too. Never with a whole mark, and never in place of a lost record.
    #[test]
    fn test_only_a_torn_mark_under_another_append_is_refused() {
        const GROUPS: [usize; 3] = [1, 3, 2];
        let cut = config(OpenPolicy::CutUnsynced);
        // Small records, so that every combination of blocks is tried.
        let data = |i: usize| vec![i as u8 + 1; 16];
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log");
        let wal = Wal::open(&file).unwrap();
        let (mut lsns, mut ends) = (Vec::new(), Vec::new());
        for group in GROUPS {
            for _ in 0..group {
                lsns.push(wal.append(&data(lsns.len())).unwrap().get());
            }
            ends.push(wal.len());
        }
        drop(wal);
        let all = std::fs::read(&file).unwrap();
        let frames = lsns
            .iter()
            .map(|&at| (at, all[at as usize..][..24].to_vec()));
        let frames: Vec<(u64, Vec<u8>)> = frames.collect();

        for block in [512, 8] {
            let (torn, other) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let report = Disk::Simulated { block }
                .kit("racing")
                .budget(Budget::new(1 << 14, 1 << 18))
                .run(
                    |root: &Path, acks: &mut Acks<usize>| {
                        acks.push(0);
                        let store = Racing {
                            inner: SegmentedStore::open(root.join("log"), LARGE)?,
                            frames: frames.clone(),
                            ends: ends.clone(),
                        };
                        let wal = Wal::with_store_and_config(store, cut)?;
                        let mut next = 0;
                        for group in GROUPS {
                            for _ in 0..group {
                                let _ = wal.append(&data(next))?;
                                next += 1;
                            }
                            wal.sync()?;
                            acks.push(next);
                        }
                        Ok::<(), Failed>(())
                    },
                    |root: &Path, acks: &[usize]| {
                        let acked = acks.last().copied().unwrap_or(0);
                        let dir = root.join("log");
                        match Wal::open_segmented_with(&dir, LARGE, cut) {
                            Ok(wal) => {
                                let left = wal.iter().map_err(|e| e.to_string())?.count();
                                if left < acked {
                                    return Err(format!("{acked} acknowledged, {left} left"));
                                }
                            }
                            Err(WalError::Corruption { .. }) => {
                                let mark = SegmentedStore::open(&dir, LARGE)
                                    .and_then(|store| store.synced_mark())
                                    .map_err(|e| e.to_string())?;
                                let count = match mark {
                                    SyncedMark::None => &torn,
                                    _ => &other,
                                };
                                let _ = count.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(e) => return Err(e.to_string()),
                        }
                        Ok(())
                    },
                )
                .unwrap();
            print(&format!("racing-{block}, torn mark"), &report, &torn);
            assert_eq!(other.into_inner(), 0);
            assert_eq!(torn.into_inner() > 0, block == 8);
        }
    }
}

// ---------------------------------------------------------------------------
// A real file system
// ---------------------------------------------------------------------------

#[cfg(all(target_os = "linux", not(outage)))]
mod real {
    use super::*;
    use std::time::Duration;

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_no_torn_group_is_refused_and_nothing_acknowledged_is_lost() {
        no_group_is_refused(Disk::Real);
    }

    /// For comparison, not a rule: how many of the same states `Strict`
    /// refuses.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_count_what_strict_refuses() {
        for size in [2_000, LARGE] {
            for drop_prefix in [false, true] {
                let strict = config(OpenPolicy::Strict).with_secure_delete(true);
                let name = format!("strict-{size}-drop-{drop_prefix}");
                let _ = groups(Disk::Real, &name, strict, size, drop_prefix);
            }
        }
    }

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_threads_that_append_and_sync_at_once() {
        for turn in 0..3 {
            for size in [2_000, LARGE] {
                let name = format!("threads-{size}-{turn}");
                assert_eq!(threads(Disk::Real, &name, size), 0);
            }
        }
    }

    /// What the policy is for, on the file system itself: `Strict` refuses
    /// states that `CutUnsynced` opens with every acknowledged record.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_a_group_torn_by_another_writers_flush_is_cut() {
        for size in SIZES {
            let (strict, cut) = late(Disk::Real, &format!("late-{size}"), size);
            assert!(strict > 0 && cut == 0, "{strict} and {cut}");
        }
    }

    /// Runs one shape as a log under each policy. How many states `Strict`
    /// refuses is for reading; `CutUnsynced` refuses none.
    fn both(name: &str, shape: OneWriter) {
        let _ = one_writer(name, OpenPolicy::Strict, shape);
        let (_, cut) = one_writer(name, OpenPolicy::CutUnsynced, shape);
        assert_eq!(cut, 0);
    }

    const ONE_WRITER: OneWriter = OneWriter {
        segment: 16 << 20,
        groups: &[
            1, 8, 3, 20, 5, 1, 2, 13, 1, 30, 4, 1, 6, 2, 9, 1, 17, 3, 1, 24,
        ],
        len: |i| 150 + i * 397 % 1_900,
        pause: Duration::ZERO,
        neighbour: false,
    };

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_plain() {
        both("one-writer", ONE_WRITER);
        let neighbour = true;
        both(
            "one-writer-neighbour",
            OneWriter {
                neighbour,
                ..ONE_WRITER
            },
        );
    }

    /// Every group goes over the end of a segment.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_across_segments() {
        let cross = OneWriter {
            segment: 16_384,
            groups: &[20, 17, 24, 18, 30, 16, 21, 19],
            ..ONE_WRITER
        };
        both("cross", cross);
        let neighbour = true;
        both("cross-neighbour", OneWriter { neighbour, ..cross });
    }

    /// Groups of 6 MiB in segments of 16 MiB.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_large_groups() {
        let large = OneWriter {
            groups: &[2, 60, 1, 60, 3, 60],
            len: |i| 100_000 + i * 977 % 9_000,
            neighbour: true,
            ..ONE_WRITER
        };
        both("large", large);
    }

    /// The writer stops long enough for the kernel to write part of a group
    /// on its own. `WAL_CRASH_PAUSE_MS` goes with the `vm.dirty_*` settings
    /// of the machine: by default the kernel waits 30 seconds.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_paused() {
        let Some(pause) = std::env::var("WAL_CRASH_PAUSE_MS").ok() else {
            panic!("WAL_CRASH_PAUSE_MS is not set");
        };
        let pause = Duration::from_millis(pause.parse().unwrap());
        let long = pause > Duration::from_secs(5);
        let paused = OneWriter {
            groups: if long {
                &[3, 20, 13]
            } else {
                &[3, 20, 13, 1, 30, 4, 17, 24]
            },
            pause,
            neighbour: !long,
            ..ONE_WRITER
        };
        both("paused", paused);
        let segment = 16_384;
        both("paused-cross", OneWriter { segment, ..paused });
    }

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_large_and_slow() {
        let large = OneWriter {
            groups: &[2, 60, 1, 60, 3, 60, 1, 60, 2, 60, 1, 60],
            len: |i| 100_000 + i * 977 % 9_000,
            pause: Duration::from_millis(200),
            neighbour: true,
            ..ONE_WRITER
        };
        both("large-paused", large);
    }

    /// One writer, and the kernel writes the later pages of a group before
    /// the page the group starts in. `sync_file_range` has it do so here.
    /// Then another file is flushed, which commits the log's new size.
    #[test]
    #[ignore = "needs root, dm-log-writes, xfs_io and a mount point"]
    fn test_one_writer_later_pages_first() {
        use std::io::Write;
        for policy in [OpenPolicy::Strict, OpenPolicy::CutUnsynced] {
            let torn = Torn {
                written_strict: policy == OpenPolicy::Strict,
                ..Torn::default()
            };
            let size = 16 << 20;
            let name = format!("later-first-{policy:?}");
            let _ = Torn::kit(Disk::Real, &name)
                .run(
                    |root: &Path, acks: &mut Acks<Option<usize>>| {
                        acks.push(None);
                        let wal = Wal::open_segmented_with(root.join("log"), size, config(policy))?;
                        let mut other = std::fs::File::create(root.join("neighbour"))?;
                        let mut next = 0;
                        for group in [1, 6, 6, 6, 6] {
                            let from = (wal.len() / 4_096 + 1) * 4_096;
                            for _ in 0..group {
                                let _ = wal.append(&numbered(next, 900))?;
                                next += 1;
                            }
                            if wal.len() > from {
                                // Two commands: `xfs_io` takes one flag at a time.
                                let range = format!("{from} {}", wal.len() - from);
                                let done = std::process::Command::new("xfs_io")
                                    .args(["-c", &format!("sync_range -w {range}")])
                                    .args(["-c", &format!("sync_range -b {range}")])
                                    .arg(root.join("log").join(format!("{:020}.wal", 0)))
                                    .output()?;
                                assert!(
                                    done.status.success() && done.stderr.is_empty(),
                                    "{done:?}"
                                );
                                other.write_all(b"x")?;
                                other.sync_all()?;
                            }
                            wal.sync()?;
                            for i in next - group..next {
                                acks.push(Some(i));
                            }
                        }
                        Ok::<(), Failed>(())
                    },
                    |root: &Path, acks: &[Option<usize>]| torn.check(root, size, acks),
                )
                .unwrap();
            let (strict, cut) = torn.counts(&name);
            assert!(strict > 0 && cut == 0, "{strict} and {cut}");
        }
    }

    /// Short stops, and another file flushed every millisecond.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_one_writer_busy() {
        let busy = OneWriter {
            groups: &[6; 60],
            pause: Duration::from_millis(12),
            neighbour: true,
            ..ONE_WRITER
        };
        both("busy", busy);
    }

    /// Without anything held back. How many `Strict` refuses is for reading.
    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_many_writers_tear_no_group_that_is_refused() {
        for turn in 0..3 {
            for size in SIZES {
                let name = format!("writers-{size}-{turn}");
                let (_, cut) = writers(Disk::Real, &name, size);
                assert_eq!(cut, 0);
            }
        }
    }

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_nothing_is_cut_after_an_older_build() {
        nothing_is_cut_after_another_build(Disk::Real);
    }

    #[test]
    #[ignore = "needs root, dm-log-writes and a mount point"]
    fn test_a_mark_of_an_older_build_is_never_above_the_end() {
        a_mark_of_an_older_build_is_never_too_high(Disk::Real);
    }
}
