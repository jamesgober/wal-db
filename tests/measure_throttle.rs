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
        "\nMEASURE mode={mode} phase={phase} commits={} per_s={:.0} \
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

/// One commit: write a record and make it durable.
trait Log {
    fn commit(&mut self) -> (Duration, Duration);
}

struct WalLog(Wal<wal_db::SegmentedStore>, Vec<u8>);

impl Log for WalLog {
    fn commit(&mut self) -> (Duration, Duration) {
        let t0 = Instant::now();
        let _ = self.0.append(&self.1).unwrap();
        let t1 = Instant::now();
        self.0.sync().unwrap();
        (t1 - t0, t1.elapsed())
    }
}

/// A stand-in for a log written without the system cache: each commit
/// writes one aligned 4 KiB block at the next offset and flushes it.
#[cfg(windows)]
struct RawLog {
    file: fs::File,
    buf: Vec<u8>,
    at: usize,
    next: u64,
}

#[cfg(windows)]
impl RawLog {
    fn open(path: &Path, unbuffered: bool) -> RawLog {
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        let _ = options.read(true).write(true).create(true).truncate(true);
        if unbuffered {
            // FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH
            let _ = options.custom_flags(0x2000_0000 | 0x8000_0000);
        }
        let file = options.open(path).unwrap();
        let buf = vec![0x5a_u8; 8192];
        let at = (4096 - (buf.as_ptr() as usize % 4096)) % 4096;
        RawLog { file, buf, at, next: 0 }
    }
}

#[cfg(windows)]
impl Log for RawLog {
    fn commit(&mut self) -> (Duration, Duration) {
        use std::os::windows::fs::FileExt;
        let block = &self.buf[self.at..self.at + 4096];
        let t0 = Instant::now();
        let mut done = 0;
        while done < block.len() {
            done += self.file.seek_write(&block[done..], self.next + done as u64).unwrap();
        }
        let t1 = Instant::now();
        self.file.sync_data().unwrap();
        self.next = (self.next + 4096) % (256 * 1024 * 1024);
        (t1 - t0, t1.elapsed())
    }
}

/// Commit as fast as the log goes for `secs`.
fn commits(log: &mut dyn Log, secs: u64, mode: &str, phase: &str) {
    let mut appends = Vec::new();
    let mut syncs = Vec::new();
    let mut totals = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        let (a, s) = log.commit();
        appends.push(a);
        syncs.push(s);
        totals.push(a + s);
    }
    report(mode, phase, &mut appends, &mut syncs, &mut totals, start.elapsed());
}

/// Write cached data to files in `dir` until `stop`, never syncing, up to
/// `cap` bytes of files (then over the same files again).
fn pressure(dir: PathBuf, cap: u64, rate: u64, stop: Arc<AtomicBool>, written: Arc<AtomicU64>) {
    let began = Instant::now();
    let mut total = 0u64;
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
            total += CHUNK as u64;
            let _ = written.fetch_add(CHUNK as u64, Ordering::Relaxed);
            if rate > 0 {
                let due = Duration::from_secs_f64(total as f64 / rate as f64);
                if let Some(wait) = due.checked_sub(began.elapsed()) {
                    thread::sleep(wait);
                }
            }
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
    let kind = std::env::var("WAL_MEASURE_LOG").unwrap_or_else(|_| "wal".into());
    let rate_mib = env_u64("WAL_MEASURE_RATE_MIB", 0);
    let through = std::env::var_os("WAL_MEASURE_WRITE_THROUGH").is_some();
    let mode = format!(
        "{}{} rate_mib={rate_mib}",
        kind,
        if kind == "wal" && through { "_write_through" } else { "" }
    );
    let mode = mode.as_str();
    let quiet = env_u64("WAL_MEASURE_QUIET_SECS", 5);
    let busy = env_u64("WAL_MEASURE_BUSY_SECS", 20);
    let cap = env_u64("WAL_MEASURE_PRESSURE_MIB", 8192) * 1024 * 1024;
    let base = base_dir();
    remove(&base);
    fs::create_dir_all(&base).unwrap();
    let log_dir = base.join("log");
    let bulk = base.join("bulk");
    fs::create_dir_all(&bulk).unwrap();

    let mut log: Box<dyn Log> = match kind.as_str() {
        "wal" => Box::new(WalLog(
            Wal::open_segmented_with(&log_dir, SEGMENT, WalConfig::new()).unwrap(),
            vec![0x5a_u8; RECORD],
        )),
        #[cfg(windows)]
        "raw_buffered" => Box::new(RawLog::open(&base.join("raw"), false)),
        #[cfg(windows)]
        "raw_unbuffered" => Box::new(RawLog::open(&base.join("raw"), true)),
        other => panic!("unknown log {other}"),
    };
    commits(log.as_mut(), quiet, mode, "quiet");

    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let worker = {
        let (stop, written, bulk) = (Arc::clone(&stop), Arc::clone(&written), bulk.clone());
        thread::spawn(move || pressure(bulk, cap, rate_mib * 1024 * 1024, stop, written))
    };
    // Let the cached data build up first.
    thread::sleep(Duration::from_secs(2));
    commits(log.as_mut(), busy, mode, "busy");
    stop.store(true, Ordering::Relaxed);
    worker.join().unwrap();
    let mib = written.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    println!(
        "\nMEASURE mode={mode} pressure_mib={mib:.0} pressure_mib_per_s={:.0}",
        mib / started.elapsed().as_secs_f64()
    );
    // The commits right after the writer stops, while the cache drains.
    commits(log.as_mut(), quiet, mode, "after");
    drop(log);
    remove(&base);
}
