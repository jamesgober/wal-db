//! # wal-db
//!
//! A write-ahead log primitive for Rust storage engines.
//!
//! A write-ahead log (WAL) is the durability substrate every database leans on:
//! a state change is appended to a durable, append-only log *before* it is
//! acknowledged, and that log is the source of truth used to rebuild state after
//! a crash. `wal-db` publishes that primitive as a small, audited, benchmarked
//! crate so the storage engines in the portfolio (`lsm-db`, `txn-db`,
//! `raft-io`) share one well-tested implementation instead of each
//! re-deriving the durability contract and getting it subtly wrong.
//!
//! ## The four-call API
//!
//! The common case is four calls: open, append, sync, iterate.
//!
//! ```
//! use wal_db::Wal;
//!
//! # fn main() -> Result<(), wal_db::WalError> {
//! # let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
//! # let path = dir.path().join("app.wal");
//! // Open (or create) the log.
//! let wal = Wal::open(&path)?;
//!
//! // Append a record; `append` returns once the bytes are in the kernel
//! // page cache. It does not flush the disk. The returned LSN is the record's
//! // byte offset — the first record starts at 0.
//! let lsn = wal.append(b"the first record")?;
//! assert_eq!(lsn.get(), 0);
//!
//! // `sync` is the durability barrier: it returns once every record appended
//! // before it is on stable storage.
//! wal.sync()?;
//!
//! // On restart, replay the log to rebuild state.
//! for entry in wal.iter()? {
//!     let entry = entry?;
//!     assert_eq!(entry.data(), b"the first record");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! ## Concurrency and group commit
//!
//! `Wal` is built for many writers. [`append`](Wal::append) is lock-free: each
//! call reserves its byte range with a single atomic step — that range's start
//! offset *is* the record's [`Lsn`] — then writes its record without blocking
//! the others. Share one `Wal` behind an [`Arc`](std::sync::Arc) and append from
//! every thread.
//!
//! Durability is where threads cooperate. When several call [`sync`](Wal::sync)
//! at once, they coalesce into a single fsync — **group commit** — so the cost
//! of making data durable is amortised across everyone committing together
//! rather than paid N times. [`append_and_sync`](Wal::append_and_sync) does an
//! append and a group-commit-aware sync in one call.
//!
//! ## The durability contract
//!
//! Two operations, two distinct guarantees. Confusing them is the single most
//! common way to lose data with a WAL, so they are kept explicit:
//!
//! - [`Wal::append`] returns when the record is in the operating system's page
//!   cache. A crash *after* `append` but *before* `sync` may lose the record.
//! - [`Wal::sync`] returns only when every previously appended record is on
//!   stable storage and will survive a power loss.
//!
//! The flush is platform-correct on each target, which is not the same call
//! everywhere:
//!
//! | Platform | Durability call |
//! |----------|-----------------|
//! | Linux    | `fdatasync` (via [`std::fs::File::sync_data`]) |
//! | Windows  | `FlushFileBuffers` (via [`std::fs::File::sync_data`]) |
//! | macOS    | `fcntl(F_FULLFSYNC)` (via [`std::fs::File::sync_data`], which issues it on Apple platforms) — **not** plain `fsync`, which leaves data in the drive's write cache |
//!
//! ## Recovery
//!
//! Every record carries a CRC32C checksum over its own bytes. Recovery walks
//! the log forward and stops at the first record whose checksum fails or whose
//! bytes are incomplete — a torn write from a crash mid-append. Records up to
//! that point are returned; the torn tail is discarded. Recovery never reads a
//! partially written record as if it were complete, and a corrupt length prefix
//! can never trigger an unbounded allocation: lengths are validated against
//! [`WalConfig::max_record_size`] before a single byte of payload is read.
//!
//! By default the open scan cuts everything from the first damaged record on,
//! which also cuts intact records that follow damage in the middle of the log.
//! [`OpenPolicy::Strict`] refuses to open in that case instead, returning
//! [`WalError::Corruption`] with the store untouched, and still cuts a damaged
//! final record. [`Wal::truncated_on_open`] reports how many bytes were cut.
//!
//! ## Backends
//!
//! [`Wal::open`] uses the file-backed [`FileStore`]. Custom backends — in-memory
//! for tests, or an alternative storage layer — implement the [`WalStore`] trait
//! and plug in through [`Wal::with_store`]. An in-memory [`MemStore`] ships for
//! testing and examples.
//!
//! ## Status
//!
//! Stable 1.x: lock-free multi-writer append, group commit, segmented logs,
//! prefix and suffix truncation, and a frozen record format. The API does
//! not change shape before 2.0. For typed records use the `pack-io-2`
//! feature (`append_pack`, `Record::unpack`); the older `pack-io` feature's
//! decoder is not bounded on hostile input.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(unused_must_use)]
#![deny(unused_results)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::todo)]
#![deny(clippy::unimplemented)]
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]
#![deny(clippy::dbg_macro)]
#![deny(clippy::unreachable)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(clippy::missing_safety_doc)]

// The file system the stores use: `std::fs`, or under `--cfg outage` the
// crash-test kit's stand-in for it, which serves the paths of a simulated
// disk and passes every other path to `std::fs` unchanged. A crate that
// crash-tests its own store over a wal-db log builds with that cfg, and the
// log's files then live on the simulated disk with the rest.
#[cfg(outage)]
pub(crate) use outage::fs as disk;
#[cfg(not(outage))]
pub(crate) use std::fs as disk;

mod commit;
mod config;
mod crc;
mod error;
// The opens that take the lock are not built under loom.
#[cfg_attr(loom, allow(dead_code))]
mod lock;
mod lsn;
mod record;
mod segment;
mod store;
mod strict;
mod sync;
mod wal;

pub use crate::config::{OpenPolicy, RecoveryPolicy, WalConfig};
pub use crate::error::{CorruptReason, Result, WalError};
pub use crate::lsn::Lsn;
pub use crate::segment::SegmentedStore;
pub use crate::store::{FileStore, MemStore, SyncedMark, WalStore};
pub use crate::wal::{Record, Wal, WalIter};

/// The `pack-io` codec, re-exported so typed-record consumers can derive
/// `Serialize`/`Deserialize` without adding the dependency themselves.
///
/// Available only with the `pack-io` feature. Use it as
/// `use wal_db::pack_io::{Serialize, Deserialize};` alongside
/// [`Wal::append_typed`] and [`Record::decode`].
#[cfg(feature = "pack-io")]
pub use pack_io;

/// The `pack-io` 2 codec, re-exported for [`Wal::append_pack`] and
/// [`Record::unpack`].
///
/// Available only with the `pack-io-2` feature. Derived types name this path,
/// since the derives default to a crate called `pack_io`:
///
/// ```
/// # #[cfg(feature = "pack-io-2")]
/// # {
/// use wal_db::pack_io2::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize, PartialEq, Debug)]
/// #[pack_io(crate = "wal_db::pack_io2")]
/// struct Event {
///     id: u64,
/// }
/// # }
/// ```
#[cfg(feature = "pack-io-2")]
pub use pack_io2;

/// The common imports for working with a log.
///
/// Glob-importing the prelude pulls in the four-call API and the types its
/// methods return, which is enough for the great majority of uses.
///
/// ```
/// use wal_db::prelude::*;
///
/// # fn main() -> Result<()> {
/// # let dir = tempfile::tempdir().map_err(WalError::from)?;
/// # let path = dir.path().join("p.wal");
/// let wal = Wal::open(&path)?;
/// let _lsn: Lsn = wal.append(b"record")?;
/// wal.sync()?;
/// # Ok(())
/// # }
/// ```
pub mod prelude {
    pub use crate::config::{OpenPolicy, RecoveryPolicy, WalConfig};
    pub use crate::error::{Result, WalError};
    pub use crate::lsn::Lsn;
    pub use crate::store::WalStore;
    pub use crate::wal::{Record, Wal};
}
