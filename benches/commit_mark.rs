//! What a commit costs with the mark `OpenPolicy::CutUnsynced` keeps at every
//! sync, against the same log without it and against wal-db 1.8.2.
//!
//! Latencies of single commits, so the tail is printed too. The three logs
//! take turns in one directory, so that a slow spell of the disk hits them
//! all:
//!
//! - `one`: one thread, one record per sync.
//! - `batch`: one thread, 16 records per sync.
//! - `threads`: 8 threads, each one record per sync, sharing flushes.
//!
//! ```text
//! cargo bench --bench commit_mark            # 10 rounds
//! WAL_ROUNDS=40 cargo bench --bench commit_mark
//! ```

use std::path::Path;
use std::time::{Duration, Instant};

const PAYLOAD: &[u8] = &[0x5A; 256];
const SEGMENT: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    One,
    Batch,
    Threads,
}

impl Shape {
    const ALL: [(Shape, &'static str); 3] = [
        (Shape::One, "one"),
        (Shape::Batch, "batch"),
        (Shape::Threads, "threads"),
    ];
}

/// The latency of every commit of one round on a fresh log, and how long the
/// round took.
macro_rules! round {
    ($wal_db:ident, $policy:ident, $dir:expr, $shape:expr, $out:expr) => {{
        let config = $wal_db::WalConfig::new().with_open_policy($wal_db::OpenPolicy::$policy);
        let wal = $wal_db::Wal::open_segmented_with($dir, SEGMENT, config).expect("open");
        // Names, the first segment and its growth are not what is measured.
        for _ in 0..8 {
            let _ = wal.append_and_sync(PAYLOAD).expect("commit");
        }
        let (threads, each, batch) = match $shape {
            Shape::One => (1, 100, 1),
            Shape::Batch => (1, 100, 16),
            Shape::Threads => (8, 25, 1),
        };
        std::thread::scope(|scope| {
            let running: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        let mut times = Vec::with_capacity(each);
                        for _ in 0..each {
                            let start = Instant::now();
                            for _ in 0..batch {
                                let _ = wal.append(PAYLOAD).expect("append");
                            }
                            wal.sync().expect("sync");
                            times.push(start.elapsed());
                        }
                        times
                    })
                })
                .collect();
            for thread in running {
                $out.extend(thread.join().expect("thread"));
            }
        });
    }};
}

const LOGS: [&str; 3] = ["1.8.2, strict", "strict", "cut unsynced"];

fn run(log: usize, dir: &Path, shape: Shape, out: &mut Vec<Duration>) {
    use wal_db_1_8 as published;
    match log {
        0 => round!(published, Strict, dir, shape, out),
        1 => round!(wal_db, Strict, dir, shape, out),
        _ => round!(wal_db, CutUnsynced, dir, shape, out),
    }
}

fn main() {
    let rounds: usize = std::env::var("WAL_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(10);
    println!("{rounds} rounds, 256-byte records, microseconds per commit");
    println!(
        "{:<9}{:<16}{:>9}{:>9}{:>9}{:>9}{:>9}",
        "shape", "log", "median", "p90", "p99", "mean", "commits"
    );
    for (shape, name) in Shape::ALL {
        let mut times: [Vec<Duration>; 3] = Default::default();
        for round in 0..rounds {
            for turn in 0..LOGS.len() {
                let log = (round + turn) % LOGS.len();
                let dir = tempfile::tempdir().expect("temp dir");
                run(log, dir.path(), shape, &mut times[log]);
            }
        }
        for (log, times) in LOGS.iter().zip(&mut times) {
            times.sort_unstable();
            let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize].as_micros();
            let mean = times.iter().sum::<Duration>().as_micros() / times.len() as u128;
            println!(
                "{name:<9}{log:<16}{:>9}{:>9}{:>9}{mean:>9}{:>9}",
                at(0.5),
                at(0.9),
                at(0.99),
                times.len()
            );
        }
    }
}
