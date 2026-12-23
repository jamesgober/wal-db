//! Measurement only (`--cfg wal_measure`): how long a log append and its
//! sync take while another thread writes much cached data to the same disk
//! without syncing it. Set `WAL_MEASURE_WRITE_THROUGH` to open the log's
//! segments with `FILE_FLAG_WRITE_THROUGH` (Windows).
#![cfg(wal_measure)]
#![allow(clippy::print_stdout, clippy::unwrap_used, missing_docs)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use wal_db::{Wal, WalConfig};

const SEGMENT: u64 = 16 * 1024 * 1024;
const RECORD: usize = 512;
const CHUNK: usize = 1024 * 1024;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn pct(sorted: &[Duration], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i].as_secs_f64() * 1e3
}

fn report(mode: &str, phase: &str, appends: &mut [Duration], syncs: &mut [Duration], totals: &mut [Duration], elapsed: Duration) {
    appends.sort_unstable();
    syncs.sort_unstable();
    totals.sort_unstable();
    let over = |ms: u64| totals.iter().filter(|d| **d > Duration::from_millis(ms)).count();
    println!(
        "MEASURE mode={mode} phase={phase} commits={} per_s={:.0} \
         append_ms p50={:.3} p99={:.3} p999={:.3} max={:.3} \
         sync_ms p50={:.3} p99={:.3} p999={:.3} max={:.3} \
         total_ms p99={:.3} max={:.3} over50={} over100={} over250={}",
        totals.len(),
        totals.len() as f64 / elapsed.as_secs_f64(),
        pct(appends, 0.5),
        pct(appends, 0.99),
        pct(appends, 0.999),
        pct(appends, 1.0),
        pct(syncs, 0.5),
        pct(syncs, 0.99),
        pct(syncs, 0.999),
        pct(syncs, 1.0),
        pct(totals, 0.99),
        pct(totals, 1.0),
        over(50),
        over(100),
        over(250),
    );
}

/// Commit (append one record, sync) for `secs`, as fast as the log goes.
fn commits(wal: &Wal<wal_db::SegmentedStore>, secs: u64, mode: &str, phase: &str) {
    let record = vec![0x5a_u8; RECORD];
    let mut appends = Vec::new();
    let mut syncs = Vec::new();
    let mut totals = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        let t0 = Instant::now();
        let _ = wal.append(&record).unwrap();
        let t1 = Instant::now();
        wal.sync().unwrap();
        let t2 = Instant::now();
        appends.push(t1 - t0);
        syncs.push(t2 - t1);
        totals.push(t2 - t0);
    }
    report(mode, phase, &mut appends, &mut syncs, &mut totals, start.elapsed());
}

/// Write cached data to files in `dir` until `stop`, never syncing, up to
/// `cap` bytes of files (then over the same files again).
fn pressure(dir: PathBuf, cap: u64, stop: Arc<AtomicBool>, written: Arc<AtomicU64>) {
    let chunk = vec![0xa5_u8; CHUNK];
    let per_file: u64 = 1024 * 1024 * 1024;
    let files = cap.div_ceil(per_file).max(1);
    let mut n = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let path = dir.join(format!("pressure-{}", n % files));
        let mut file = fs::File::create(&path).unwrap();
        let mut in_file = 0u64;
        while in_file < per_file && !stop.load(Ordering::Relaxed) {
            file.write_all(&chunk).unwrap();
            in_file += CHUNK as u64;
            let _ = written.fetch_add(CHUNK as u64, Ordering::Relaxed);
        }
        n += 1;
    }
}

fn base_dir() -> PathBuf {
    match std::env::var_os("WAL_MEASURE_DIR") {
        Some(d) => PathBuf::from(d),
        None => std::env::temp_dir(),
    }
    .join(format!("wal-measure-{}", std::process::id()))
}

fn remove(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn measure_log_under_cached_write_pressure() {
    let mode = if std::env::var_os("WAL_MEASURE_WRITE_THROUGH").is_some() {
        "write_through"
    } else {
        "plain"
    };
    let quiet = env_u64("WAL_MEASURE_QUIET_SECS", 5);
    let busy = env_u64("WAL_MEASURE_BUSY_SECS", 20);
    let cap = env_u64("WAL_MEASURE_PRESSURE_MIB", 8192) * 1024 * 1024;
    let base = base_dir();
    remove(&base);
    fs::create_dir_all(&base).unwrap();
    let log_dir = base.join("log");
    let bulk = base.join("bulk");
    fs::create_dir_all(&bulk).unwrap();

    let wal = Wal::open_segmented_with(&log_dir, SEGMENT, WalConfig::new()).unwrap();
    commits(&wal, quiet, mode, "quiet");

    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let worker = {
        let (stop, written, bulk) = (Arc::clone(&stop), Arc::clone(&written), bulk.clone());
        thread::spawn(move || pressure(bulk, cap, stop, written))
    };
    // Let the cached data build up first.
    thread::sleep(Duration::from_secs(2));
    commits(&wal, busy, mode, "busy");
    stop.store(true, Ordering::Relaxed);
    worker.join().unwrap();
    let mib = written.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    println!(
        "MEASURE mode={mode} pressure_mib={mib:.0} pressure_mib_per_s={:.0}",
        mib / started.elapsed().as_secs_f64()
    );
    // The commits right after the writer stops, while the cache drains.
    commits(&wal, quiet, mode, "after");
    drop(wal);
    remove(&base);
}
