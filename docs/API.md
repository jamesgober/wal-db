<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>wal-db</b><br>
    <sub><sup>API REFERENCE</sup></sub>
</h1>

<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>API</span>
        <span>&nbsp;│&nbsp;</span>
        <a href="../CHANGELOG.md" title="Changelog"><b>CHANGELOG</b></a>
    </sup>
</div>

<br>

> Complete reference for every public item in `wal-db`, with runnable examples.
>
> **Status: stable (`1.1`).** Every item below is frozen until `2.0`; the on-disk
> format is frozen for the 1.x line. 1.1 adds `OpenPolicy` and
> `Wal::truncated_on_open`. See
> [`docs/ON_DISK_FORMAT.md`](./ON_DISK_FORMAT.md).

<a id="top"></a>

## Table of Contents

- [Overview](#overview)
- [Installation](#installation)
- [Tier 1 — the four-call API](#tier-1--the-four-call-api)
  - [`Wal::open`](#walopen)
  - [`Wal::append`](#walappend)
  - [`Wal::sync`](#walsync)
  - [`Wal::append_and_sync`](#walappend_and_sync)
  - [`Wal::append_typed`](#walappend_typed)
  - [`Wal::iter`](#waliter)
  - [`Wal::iter_from`](#waliter_from)
  - [`Wal::last`](#wallast)
  - [`Wal::truncate_after`](#waltruncate_after)
  - [`Wal::truncate_before`](#waltruncate_before)
  - [`Wal::len` / `Wal::is_empty`](#wallen--walis_empty)
  - [`Wal::truncated_on_open`](#waltruncated_on_open)
  - [`Lsn`](#lsn)
  - [`Record`](#record)
  - [`WalIter`](#waliter-type)
- [Tier 2 — configuration](#tier-2--configuration)
  - [`WalConfig`](#walconfig)
  - [`RecoveryPolicy`](#recoverypolicy)
  - [`OpenPolicy`](#openpolicy)
  - [`Wal::open_with`](#walopen_with)
  - [`Wal::open_segmented`](#walopen_segmented)
- [Tier 3 — custom backends](#tier-3--custom-backends)
  - [`WalStore`](#walstore)
  - [`FileStore`](#filestore)
  - [`MemStore`](#memstore)
  - [`SegmentedStore`](#segmentedstore)
  - [`Wal::with_store` / `Wal::with_store_and_config`](#walwith_store--walwith_store_and_config)
- [Errors](#errors)
  - [`WalError`](#walerror)
  - [`CorruptReason`](#corruptreason)
  - [`Result`](#result)
- [The prelude](#the-prelude)
- [On-disk format](#on-disk-format)
- [Feature flags](#feature-flags)

---

## Overview

`wal-db` exposes a durable, append-only log. The common case is a constructor
plus `append` and `sync`, with `iter` for recovery. Advanced use adds a builder
for configuration and a trait for custom storage backends.

The API is layered:

| Tier | Surface | For |
|------|---------|-----|
| 1 | `Wal::open` / `append` / `sync` / `iter` (+ `append_and_sync`, `append_typed`, `iter_from`, `last`, `truncate_after`) | the common case — four calls, no generics to name |
| 2 | `WalConfig`, `RecoveryPolicy`, `OpenPolicy`, `Wal::open_with`, `Wal::open_segmented` | tuning record limits, recovery and open policy, segment rotation |
| 3 | `WalStore`, `FileStore`, `MemStore`, `SegmentedStore`, `Wal::with_store` | custom and segmented storage backends |

Durability is explicit: `append` returns when the record is buffered in the OS
page cache; `sync` returns when it is on stable storage. Recovery is
iterator-based and stops at the first torn or corrupt record.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Installation

```toml
[dependencies]
wal-db = "1.10"

# Typed records via pack-io:
wal-db = { version = "1.10", features = ["pack-io"] }
```

The default feature set is empty; the crate is standard-library only.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Tier 1 — the four-call API

Source: `src/wal.rs`

`Wal` is the log. It is generic over its storage backend, `Wal<S = FileStore>`,
so the plain name `Wal` is the file-backed log and nothing in Tier 1 requires
naming a type parameter.

`Wal` is `Send` and `Sync`, and the append path is lock-free: many threads can
share one `Wal` behind an `Arc` and call `append` at once with no global lock.
Each `append` reserves its byte range with a single atomic step — that range's
start offset is the record's [`Lsn`](#lsn) — so reservations never overlap or
reorder. Concurrent [`sync`](#walsync) calls coalesce into one fsync (group
commit).

### `Wal::open`

```rust
pub fn open(path: impl AsRef<Path>) -> Result<Wal<FileStore>>
```

Open the log at `path`, creating the file if it does not exist.

On open the log scans its contents, stops at the first record that is incomplete
or fails its checksum, and truncates that torn tail so the next append lands on a
clean boundary. The usual cause of a torn tail is a crash partway through an
earlier append; that record was never acknowledged durable, so discarding it
loses nothing the caller was promised.

Damage in the middle of the log (bit rot) is cut the same way, along with the
intact records after it. To refuse that instead, open with
[`OpenPolicy::Strict`](#openpolicy) through [`Wal::open_with`](#walopen_with).
[`Wal::truncated_on_open`](#waltruncated_on_open) reports how many bytes were
cut.

Since 1.6 the open also makes what it found durable before it returns. A record
can be readable and not on the disk: a process stopped before it synced, or a
flush failed and the operating system kept the pages it could not write in its
cache, marked clean (Linux does), so that the next flush has nothing to write.
The open writes those records again, unchanged, and flushes them. A single file
keeps no note of how far it was synced, so the whole log is written again at
every open: one more sequential write of the file. A segmented log
([`Wal::open_segmented`](#walopen_segmented)) keeps a mark and writes again only
what lies past it, so use one for a log that grows large. If the flush fails,
the open fails with `WalError::Io`.

**Parameters**

- `path` — the log file. Anything that is `AsRef<Path>`: a `&str`, `String`,
  `Path`, or `PathBuf`.

**Returns** a ready-to-use `Wal<FileStore>`, or [`WalError::Io`](#walerror) if
the file cannot be opened or scanned (for example a missing parent directory or
insufficient permissions).

**Examples**

Open a fresh log and use it:

```rust
use wal_db::Wal;

let wal = Wal::open("/var/lib/myapp/app.wal")?;
let _lsn = wal.append(b"first record")?;
wal.sync()?;
# Ok::<(), wal_db::WalError>(())
```

Reopen an existing log to recover it — any torn tail is truncated automatically:

```rust
use wal_db::Wal;

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
# { let w = Wal::open(&path)?; w.append(b"x")?; w.sync()?; }
let wal = Wal::open(&path)?;
let recovered = wal.iter()?.count();
println!("recovered {recovered} records");
# Ok(())
# }
```

### `Wal::append`

```rust
pub fn append(&self, record: &[u8]) -> Result<Lsn>
```

Append `record` to the log and return the [`Lsn`](#lsn) it was assigned — the
byte offset where the record begins.

Lock-free: the byte range is reserved with one atomic step and the record is
written without blocking other appenders. Returns once the bytes are in the
operating system's page cache. It does **not** flush the disk — call
[`sync`](#walsync) for that. A crash between `append` and `sync` may lose the
record.

**Parameters**

- `record` — the payload bytes. May be empty. Must not exceed the configured
  [`max_record_size`](#walconfig) (64 MiB by default).

**Returns** the assigned `Lsn`, or:

- [`WalError::RecordTooLarge`](#walerror) if the record exceeds the limit. The
  log is unchanged.
- [`WalError::Io`](#walerror) if the write fails. The reserved range becomes a
  permanent gap: the log is durable only up to that point, recovery stops there,
  and later syncs covering it report the truncation.

**Examples**

Append and capture the LSN (a byte offset):

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
let lsn = wal.append(b"a state change")?;
assert_eq!(lsn.get(), 0);
// The next record sits at the first one's end (8-byte header + 14-byte payload).
let next = wal.append(b"another record")?;
assert_eq!(next.get(), 22);
# Ok(())
# }
```

Handle an oversized record:

```rust
use wal_db::{MemStore, Wal, WalConfig, WalError};

# fn main() -> Result<(), wal_db::WalError> {
let config = WalConfig::new().with_max_record_size(8);
let wal = Wal::with_store_and_config(MemStore::new(), config)?;

match wal.append(b"this is definitely longer than eight bytes") {
    Err(WalError::RecordTooLarge { len, max }) => {
        eprintln!("rejected {len}-byte record (limit {max})");
    }
    other => { other?; }
}
# Ok(())
# }
```

### `Wal::sync`

```rust
pub fn sync(&self) -> Result<()>
```

Make every record appended before this call durable. Returns once the data is on
stable storage, using the platform's true durability barrier — `fdatasync` on
Linux, `FlushFileBuffers` on Windows, `fcntl(F_FULLFSYNC)` on macOS.

This is the only call that survives a power loss, and the expensive one, which is
why it is separate from `append`. Concurrent `sync` calls coalesce into a single
fsync — **group commit** — so the flush cost is shared by everyone committing at
the same moment. Amortise it further by appending several records and syncing
once.

**Returns** `Ok(())`, or [`WalError::Io`](#walerror) if the flush fails, or
[`WalError::Corruption`](#walerror) if an earlier append's write failed and left a
gap that cannot be made durable. A failed sync means the records are **not**
durable, and the failure is permanent for this handle: the operating system may
have dropped the pages it could not write, so a retry could succeed without them.
Every later sync covering anything not yet durable returns `WalError::Io`. Stop
appending and drop the handle.

Opening the log again is safe, in the same process or the next one (since 1.6).
The records from the failed sync may still be readable without being on the
disk, so the open does not take what it reads on trust: it writes again every
record it cannot vouch for, flushes, and only then treats the log as durable. If
the device is still failing, that flush fails and so does the open. The records
whose sync failed may or may not be in the log it finds; none of them was
acknowledged.

`sync` also flushes the log's directory after a segment file is created or removed,
and once per open, so a new file's name is as durable as its contents. For a
segmented log the first sync of every open flushes the directory that holds the
log directory too, which is where the log directory's own name lives (since
1.6.1 at every open; before that only on the handle whose open had made the
directory). Those steps are no-ops on Windows, where NTFS journals metadata.

The first `sync` of every open does this whether or not anything was appended
(since 1.6.2; before that a sync with nothing appended returned at once, and
the names waited for the sync that carried the first record). So `open`
followed by `sync` pays for the names up front, and the sync that carries the
first record has only the record to flush. A new log, still empty, is made
durable the same way. The same holds after a `truncate_before` that removed
segment files: the next `sync` flushes the removals. After that, a `sync` with
nothing new returns without reaching the store, as it always has.

**Examples**

Append a batch, then a single sync:

```rust
use wal_db::Wal;

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
let wal = Wal::open(&path)?;
for i in 0..100u32 {
    wal.append(&i.to_le_bytes())?;
}
wal.sync()?; // one flush makes all 100 durable
# Ok(())
# }
```

### `Wal::append_and_sync`

```rust
pub fn append_and_sync(&self, record: &[u8]) -> Result<Lsn>
```

Append `record` and make it durable in one call, returning its [`Lsn`](#lsn).
Equivalent to [`append`](#walappend) followed by a [`sync`](#walsync) scoped to
this record, but with the sync coalesced into the group commit of any other
threads syncing at the same moment. Use it when every record must be durable
before you proceed and you want group-commit throughput without managing the two
calls yourself.

**Returns** the assigned `Lsn`, or the union of [`append`](#walappend)'s and
[`sync`](#walsync)'s errors.

**Examples**

```rust
use std::sync::Arc;
use std::thread;
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Arc::new(Wal::with_store(MemStore::new())?);
let workers: Vec<_> = (0..4)
    .map(|t| {
        let wal = Arc::clone(&wal);
        thread::spawn(move || {
            for i in 0..25 {
                wal.append_and_sync(format!("{t}:{i}").as_bytes()).unwrap();
            }
        })
    })
    .collect();
for w in workers {
    w.join().unwrap();
}
assert_eq!(wal.iter()?.count(), 100);
# Ok(())
# }
```

### `Wal::append_typed`

```rust
// Requires the `pack-io` feature.
pub fn append_typed<T: pack_io::Serialize + ?Sized>(&self, value: &T) -> Result<Lsn>
```

The typed counterpart to [`append`](#walappend): serialise `value` with
`pack-io` and append it as one record, which [`Record::decode`](#record) reads
back. Available with the `pack-io` feature; like `append`, it does not sync. The
`Serialize`/`Deserialize` derives are re-exported as `wal_db::pack_io`, so
consumers do not add the dependency themselves.

**Returns** the assigned `Lsn`, or [`WalError::Encoding`](#walerror) if the value
fails to serialise (otherwise [`append`](#walappend)'s errors).

```rust
use wal_db::{MemStore, Wal};
use wal_db::pack_io::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Entry { key: String, value: u64 }

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append_typed(&Entry { key: "balance".into(), value: 100 })?;

let entry: Entry = wal.iter()?.next().unwrap()?.decode()?;
assert_eq!(entry.value, 100);
# Ok(())
# }
```

### `Wal::append_pack`

```rust
// Requires the `pack-io-2` feature (since 1.3).
pub fn append_pack<T: pack_io2::Serialize + ?Sized>(&self, value: &T) -> Result<Lsn>
```

`append_typed` through `pack-io` 2, whose decoder is bounded on hostile input.
[`Record::unpack`](#record) reads it back. For the values both codecs support,
the bytes are the same as `append_typed` writes, so a log written with one
reads with the other. The codec is re-exported as `wal_db::pack_io2`; its
derives default to a crate named `pack_io`, so a derived type names the path:

```rust
use wal_db::{MemStore, Wal};
use wal_db::pack_io2::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[pack_io(crate = "wal_db::pack_io2")]
struct Entry { key: String, value: u64 }

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append_pack(&Entry { key: "balance".into(), value: 100 })?;

let entry: Entry = wal.iter()?.next().unwrap()?.unpack()?;
assert_eq!(entry.value, 100);
# Ok(())
# }
```

### `Wal::iter`

```rust
pub fn iter(&self) -> Result<WalIter<'_, S>>
```

Iterate the log from the beginning, yielding each record in append order.

The iterator captures the log's length when it is created, so it walks the
records present at that moment and is unaffected by appends made afterwards. Each
item is a `Result<`[`Record`](#record)`>`: a damaged record (one that fails its
checksum) yields a single [`WalError::Corruption`](#walerror), after which the
iterator stops. In a log opened normally the torn tail has already been
truncated, so iteration simply runs to the end.

**Returns** a [`WalIter`](#waliter-type), or [`WalError::Io`](#walerror) if the
log's length cannot be read to start the scan. Per-record errors arrive as
iterator items.

**Examples**

Replay to rebuild state:

```rust
use wal_db::Wal;

# fn apply(_lsn: wal_db::Lsn, _bytes: &[u8]) {}
# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
# { let w = Wal::open(&path)?; w.append(b"x")?; w.sync()?; }
let wal = Wal::open(&path)?;
for entry in wal.iter()? {
    let entry = entry?;
    apply(entry.lsn(), entry.data());
}
# Ok(())
# }
```

Collect every payload:

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append(b"one")?;
wal.append(b"two")?;

let payloads: Vec<Vec<u8>> = wal
    .iter()?
    .map(|entry| entry.map(|record| record.into_data()))
    .collect::<Result<_, _>>()?;
assert_eq!(payloads, vec![b"one".to_vec(), b"two".to_vec()]);
# Ok(())
# }
```

Detect corruption explicitly:

```rust
use wal_db::{Wal, WalError};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
# { let w = Wal::open(&path)?; w.append(b"x")?; w.sync()?; }
let wal = Wal::open(&path)?;
for entry in wal.iter()? {
    match entry {
        Ok(record) => { /* use record */ }
        Err(WalError::Corruption { offset, reason }) => {
            eprintln!("log corrupt at byte {offset}: {reason}");
            break;
        }
        Err(e) => return Err(e),
    }
}
# Ok(())
# }
```

### `Wal::iter_from`

```rust
pub fn iter_from(&self, from: Lsn) -> Result<WalIter<'_, S>>
```

Iterate from `from` to the end, skipping the records before it. Because an
[`Lsn`](#lsn) is a byte offset, the seek is O(1) — iteration just starts at
`from` instead of 0. Pass an `Lsn` a previous [`append`](#walappend) or
[`iter`](#waliter) produced (a real record boundary); an `Lsn` that does not land
on one is read as a malformed record and surfaces as
[`WalError::Corruption`](#walerror), and an `Lsn` past the end yields an empty
iterator.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append(b"one")?;
let second = wal.append(b"two")?;
wal.append(b"three")?;

let from_second: Vec<Vec<u8>> = wal
    .iter_from(second)?
    .map(|entry| entry.map(|r| r.into_data()))
    .collect::<Result<_, _>>()?;
assert_eq!(from_second, vec![b"two".to_vec(), b"three".to_vec()]);
# Ok(())
# }
```

### `Wal::last`

```rust
pub fn last(&self) -> Result<Option<Record>>   // since 1.7
```

The last record in the log, or `None` when the log holds no record. It is the
record a full [`iter`](#waliter) would yield last, without the walk.

Opening a log already reads and checks every record, so the log knows where
its last one starts, and it keeps knowing as records are appended and cut.
`last` reads that one record back and checks it like any other read. Its cost
does not grow with the log: about two microseconds on a segmented log of a
million records, where walking to the end took about three seconds.

"Last" means what it means for `iter`: the last record that is fully written,
with every record before it.

- After an open that cut a torn tail, it is the last record that survived.
- After [`truncate_after`](#waltruncate_after), it is the record that was kept
  last.
- After a [`truncate_before`](#waltruncate_before) that dropped every record,
  it is `None`, and so it stays after the next open until a record is appended.
- With other threads appending, it is the last record at some moment during
  the call. A record written ahead of an earlier one that is still in flight
  is not the last yet, for `last` as for `iter`.

It works the same on a single file, a segmented log and a custom
[`WalStore`](#walstore), which needs nothing new for it. Nothing is stored on
disk for it.

Only that one record is read. `last` is not a check of the whole log; a full
[`iter`](#waliter) is. Damage that reaches another record of an open log is
found by reading that record, not by this call.

**Returns** `Ok(Some(record))`, `Ok(None)` for a log with no record,
[`WalError::Io`](#walerror) if the read fails, or
[`WalError::Corruption`](#walerror) if the record no longer reads back intact.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
assert!(wal.last()?.is_none());

wal.append(b"one")?;
let two = wal.append(b"two")?;

let last = wal.last()?.expect("the log has records");
assert_eq!(last.lsn(), two);
assert_eq!(last.data(), b"two");
# Ok(())
# }
```

### `Wal::truncate_after`

```rust
pub fn truncate_after(&self, lsn: Lsn) -> Result<()>
```

Drop every record after the one at `lsn`, keeping the log up to and including it
— the durable building block of compaction. The record at `lsn` becomes the new
last record, the next append lands right after it, and the truncation is made
durable before returning. On a segmented log the cut is carried by a flushed
change of length in the segment it lands in, never by the removal of a file
alone, so it holds on platforms where a directory cannot be flushed.

**Exclusive access.** This mutates the log's end, so it must **not** run
concurrently with [`append`](#walappend), [`sync`](#walsync), or another
`truncate_after`. The caller quiesces writers first — the usual case for
compaction, where the engine pauses, truncates, and resumes.

**Returns** `Ok(())`, or [`WalError::Corruption`](#walerror) if `lsn` does not
point at an intact record, or [`WalError::Io`](#walerror) if the truncation or its
sync fails. A failed truncation, like a failed sync, is permanent for the handle:
part of what lay past the cut may be gone and the rest still there, so the end of
the log is not known. Every later [`sync`](#walsync) of new records returns
`WalError::Io`; reopen the log, which reads what is on disk and finds its end.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append(b"keep me")?;
let last_kept = wal.append(b"and me")?;
wal.append(b"drop me")?;

wal.truncate_after(last_kept)?;
assert_eq!(wal.iter()?.count(), 2);
# Ok(())
# }
```

### `Wal::truncate_before`

```rust
pub fn truncate_before(&self, lsn: Lsn) -> Result<Lsn>
```

Drop the records *before* the one at `lsn` — prefix compaction — and return the
new head [`Lsn`](#lsn), the lowest record still present. The complement of
[`truncate_after`](#waltruncate_after): once a consumer has durably applied
everything up to a checkpoint, the old records can be reclaimed. **Offsets are
preserved** — surviving records keep their LSNs, so [`iter`](#waliter) and
[`iter_from`](#waliter_from) keep working.

Reading resumes at exactly `lsn` — the returned head is `lsn` itself (clamped so
it never moves backward or past the end). *Reclamation* is at the storage
backend's granularity: a **segmented** log
([`Wal::open_segmented`](#walopen_segmented)) deletes whole leading segment files
below the one that holds `lsn` and records the new head durably (a checksummed
marker), so a crash recovers from the same boundary; a little space just before
`lsn` is kept rather than reclaimed, and the segment with the most recent records
is never dropped. A **single-file** log cannot reclaim a prefix without moving the
surviving bytes (which would change their LSNs), so it is left unchanged and the
returned head is `Lsn(0)`.

The head is durable when the call returns. The records at and after it are as
durable as your last [`sync`](#walsync), no more. If a crash takes all of them,
the log opens empty at its head: [`len`](#wallen--walis_empty) is the head, and the next record
gets that LSN, never one below it.

Like [`truncate_after`](#waltruncate_after), this requires **exclusive access** —
no concurrent `append`, `sync`, `iter`, or other truncation — because it removes
files a reader could be holding open.

**Returns** the new head `Lsn`, or [`WalError::Io`](#walerror) if the removal
fails.

```rust
use wal_db::Wal;

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
let wal = Wal::open_segmented(dir.path(), 32)?; // small segments to span several files
for i in 0..10 {
    let _ = wal.append(format!("record {i}").as_bytes())?;
}
let checkpoint = wal.append(b"checkpoint")?;
wal.sync()?;

let head = wal.truncate_before(checkpoint)?;
assert!(head <= checkpoint);
assert!(wal.iter()?.next().unwrap()?.lsn() >= head);
# Ok(())
# }
```

### `Wal::len` / `Wal::is_empty`

```rust
pub fn len(&self) -> u64
pub fn is_empty(&self) -> bool
```

`len` is the logical size of the log in bytes, including per-record framing —
equivalently, the offset at which the next append will land. It is a single
atomic load, so it is infallible. `is_empty` reports whether the log holds no
records.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
assert!(wal.is_empty());
wal.append(b"data")?;
assert!(!wal.is_empty());
assert!(wal.len() > 0);
# Ok(())
# }
```

### `Wal::truncated_on_open`

```rust
pub fn truncated_on_open(&self) -> u64
```

How many bytes opening the log cut from its end (since 1.1). Zero when the log
opened clean. Under [`OpenPolicy::Strict`](#openpolicy) a non-zero value is only
ever a torn tail. Under the default `OpenPolicy::TruncateTail` it can also
include intact records that followed damage in the middle of the log; a consumer
that knows how much it last made durable can compare.

```rust
use std::io::Write;
use wal_db::{Wal, WalError};

# fn main() -> Result<(), WalError> {
# let dir = tempfile::tempdir().map_err(WalError::from)?;
# let path = dir.path().join("app.wal");
let wal = Wal::open(&path)?;
wal.append_and_sync(b"kept")?;
drop(wal);

// Five stray bytes after the last record: a torn tail.
let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
file.write_all(&[0xAB; 5])?;
drop(file);

let wal = Wal::open(&path)?;
assert_eq!(wal.truncated_on_open(), 5);
# Ok(())
# }
```

### `Lsn`

Source: `src/lsn.rs`

```rust
pub struct Lsn(/* private */);

impl Lsn {
    pub const fn new(value: u64) -> Self;
    pub const fn get(self) -> u64;
}
```

A log sequence number: a record's **byte offset** in the log, assigned at append
time. LSNs are monotonic and unique but **not consecutive** — the first record is
`Lsn(0)`, and the next sits at its end, larger by the first record's framed size.
Defining the LSN as the offset is what lets the append path reserve with a single
atomic and never reorder. `Lsn` is `Copy`, totally ordered, and `Display`s as its
number. `u64::from(lsn)` and `Lsn::new` convert in each direction.

```rust
use wal_db::Lsn;

let first = Lsn::new(0);
let later = Lsn::new(64); // a later record, at some higher offset
assert!(first < later);
assert_eq!(later.get(), 64);
assert_eq!(u64::from(later), 64);
assert_eq!(first.to_string(), "0");
```

### `Record`

Source: `src/wal.rs`

```rust
pub struct Record { /* private */ }

impl Record {
    pub fn lsn(&self) -> Lsn;
    pub fn data(&self) -> &[u8];
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn into_data(self) -> Vec<u8>;
    pub fn decode<T: pack_io::Deserialize>(&self) -> Result<T>; // pack-io feature
    pub fn unpack<T: pack_io2::Deserialize>(&self) -> Result<T>; // pack-io-2 feature
    pub fn unpack_with<T: pack_io2::Deserialize>(&self, config: pack_io2::Config) -> Result<T>; // pack-io-2 feature
}
```

One record read back during iteration: its [`Lsn`](#lsn) (its byte offset) and
its payload bytes. Yielded by [`Wal::iter`](#waliter). Borrow the payload with
`data`, or take ownership of it without copying via `into_data`. With the
`pack-io` feature, `decode` deserialises the payload into a typed value — the
mirror of [`Wal::append_typed`](#walappend_typed) — returning
[`WalError::Encoding`](#walerror) if the bytes do not match the requested type.

`decode` uses `pack-io` 1.0, whose decoder is not bounded on hostile input: a
few crafted bytes can make it allocate hundreds of MiB, and a record's CRC32C
catches damage, not a log written by someone else. Decode only logs your
program wrote. With the `pack-io-2` feature (since 1.3), `unpack` reads the
same records through `pack-io` 2: no allocation the input cannot back, at most
1 GiB for one value, and at most 128 levels of nested types by default.
`unpack_with(config)` takes other limits, for example a higher `max_depth` for
an old record nested deeper than 128 levels.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::new())?;
wal.append(b"payload")?;

let record = wal.iter()?.next().unwrap()?;
assert_eq!(record.lsn().get(), 0);
assert_eq!(record.data(), b"payload");
assert_eq!(record.len(), 7);
assert!(!record.is_empty());
let owned: Vec<u8> = record.into_data();
assert_eq!(owned, b"payload");
# Ok(())
# }
```

### `WalIter` (type) {#waliter-type}

Source: `src/wal.rs`

```rust
pub struct WalIter<'a, S: WalStore = FileStore> { /* private */ }

impl<'a, S: WalStore> Iterator for WalIter<'a, S> {
    type Item = Result<Record>;
}
```

The iterator returned by [`Wal::iter`](#waliter). A standard `Iterator`, so it
composes with `map`, `filter`, `collect`, `count`, and the rest. It borrows the
log for its lifetime. A corrupt record yields one `Err` and then the iterator
ends.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Tier 2 — configuration

### `WalConfig`

Source: `src/config.rs`

```rust
pub struct WalConfig { /* private */ }

impl WalConfig {
    pub const fn new() -> Self;                              // also: Default
    pub const fn with_max_record_size(self, bytes: u32) -> Self;
    pub const fn max_record_size(self) -> u32;
    pub const fn with_recovery_policy(self, policy: RecoveryPolicy) -> Self;
    pub const fn recovery_policy(self) -> RecoveryPolicy;
    pub const fn with_open_policy(self, policy: OpenPolicy) -> Self;   // since 1.1
    pub const fn open_policy(self) -> OpenPolicy;                     // since 1.1
    pub const fn with_secure_delete(self, on: bool) -> Self;          // since 1.5
    pub const fn secure_delete(self) -> bool;                         // since 1.5
    pub const fn with_lock(self, on: bool) -> Self;                   // since 1.8
    pub const fn lock(self) -> bool;                                  // since 1.8
}
```

A builder for log tunables. Construct with `new` (or `Default`), set parameters
with the `with_*` methods, and pass it to [`Wal::open_with`](#walopen_with) or
[`Wal::with_store_and_config`](#walwith_store--walwith_store_and_config). The
builder shape means new parameters do not break existing call sites.

**`max_record_size`** — the largest record the log will accept, in bytes
(default 64 MiB). [`append`](#walappend) rejects anything larger, and recovery
rejects any on-disk length prefix that claims to be larger *before* reading the
payload. That second use bounds the allocation a corrupt or hostile log can
request.

**`recovery_policy`** — how iteration reacts to a damaged record; see
[`RecoveryPolicy`](#recoverypolicy). Defaults to `StopAtFirstError`.

**`open_policy`** — what opening the log does with damage it finds; see
[`OpenPolicy`](#openpolicy). Defaults to `TruncateTail`.

**`secure_delete`** (since 1.5): overwrite the bytes the log drops with zeros,
and flush them, before they are freed. Off by default. It applies to the store
[`Wal::open_with`](#walopen_with) or [`Wal::open_segmented`](#walopen_segmented)
(`open_segmented_with`) opens; a store passed to `with_store_and_config` keeps
its own setting (`FileStore::with_secure_delete`,
`SegmentedStore::with_secure_delete`).

- `truncate_before` zeros every byte below the new head: the segments it
  removes, whole, and the start of the segment that holds the head. The first
  drop after an open also zeros what an earlier run left below its head.
- `truncate_after`, and the cut of a torn tail at open, zero what they cut
  before the file is shortened or removed.
- When the start of segment 0 is zeroed, an 8-byte mark is written at offset
  0, so a log whose `head` marker is later lost is refused at open instead of
  being read from 0 (see `docs/ON_DISK_FORMAT.md`).
- An iterator still reading below the new head while `truncate_before` runs
  meets the zeros and returns `WalError::Corruption` there; run prefix drops
  and such reads one at a time.

The cost is about one more write of each dropped byte, flushed, paid by the
call that drops it; appends, syncs and reads are unchanged. Measured on Windows
(NVMe), dropping 1 MiB from a log of 256 KiB segments: 13 ms plain, 66 ms
secure, most of it one flush per segment. On a file system that writes in
place the old bytes are gone once the zeros are flushed; a copy-on-write file
system, a disk that remaps blocks (SSD wear levelling), or a snapshot may
still keep them.

```rust
use wal_db::{Wal, WalConfig};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
let config = WalConfig::new().with_secure_delete(true);
let wal = Wal::open_segmented_with(dir.path(), 16 * 1024 * 1024, config)?;
wal.append(b"applied")?;
let checkpoint = wal.append(b"next")?;
wal.sync()?;
// The bytes of "applied" are zeros on disk once this returns.
wal.truncate_before(checkpoint)?;
# Ok(())
# }
```

**`lock`** (since 1.8): take a single-writer lock at open. Off by default.
Two handles appending to one log write over each other's records, since each
keeps its own idea of where the log ends, and nothing in the files can catch
that afterwards. With the lock, a second [`Wal::open_with`](#walopen_with) or
`open_segmented_with` of the same log, in another process or this one, fails
with [`WalError::Locked`](#walerror) before it reads or changes anything.

- The lock is a file next to the log: `<file>.lock` for a single-file log
  (`app.wal` gets `app.wal.lock`), `LOCK` inside a segmented log's directory.
  It is taken before recovery and held until the `Wal` is dropped. The file
  stays (the Unix fallback below removes it); the lock does not.
- The operating system lets go of it when the process ends, however it ends.
- It is advisory: only opens that ask for it are stopped.
- Built with Rust 1.89 or later it is the standard library's `File::try_lock`
  (`flock` on Unix, `LockFileEx` on Windows). With older compilers, down to
  the 1.85 MSRV: on Windows the lock file is opened with no sharing, which
  holds the same way; on Unix the lock file names the owner's process id, a
  lock left by a process that has ended is taken over, and two processes
  taking over the same stale lock at the same moment are not kept apart.
- A store passed to `with_store_and_config` is not locked. A build with
  `--cfg outage` takes no lock (the simulated disk has none).

The cost is one file opened, locked and written at open, and one handle held
while the log is open. Appends, syncs and reads are unchanged.

```rust
use wal_db::{Wal, WalConfig, WalError};

# fn main() -> Result<(), WalError> {
# let dir = tempfile::tempdir().map_err(WalError::from)?;
# let path = dir.path().join("app.wal");
let config = WalConfig::new().with_lock(true);
let wal = Wal::open_with(&path, config)?;
assert!(matches!(Wal::open_with(&path, config), Err(WalError::Locked { .. })));
drop(wal);
let _wal = Wal::open_with(&path, config)?;
# Ok(())
# }
```

```rust
use wal_db::{RecoveryPolicy, WalConfig};

let config = WalConfig::new()
    .with_max_record_size(1024 * 1024)
    .with_recovery_policy(RecoveryPolicy::SkipBadRecords);
assert_eq!(config.max_record_size(), 1024 * 1024);
assert_eq!(config.recovery_policy(), RecoveryPolicy::SkipBadRecords);

let default = WalConfig::default();
assert_eq!(default.max_record_size(), 64 * 1024 * 1024);
assert_eq!(default.recovery_policy(), RecoveryPolicy::StopAtFirstError);
```

### `RecoveryPolicy`

Source: `src/config.rs`

```rust
#[non_exhaustive]
pub enum RecoveryPolicy {
    StopAtFirstError,
    SkipBadRecords,
}
```

How [`Wal::iter`](#waliter) reacts to a damaged record. This governs
*iteration*, not what [`Wal::open`](#walopen) does with damage it finds while
opening (that is [`OpenPolicy`](#openpolicy)) — it matters when a record in the
middle of an already-recovered log is damaged (bit rot, say).

| Variant | Behaviour |
|---------|-----------|
| `StopAtFirstError` (default) | Yield the damaged record as a single [`WalError::Corruption`](#walerror), then end. Right for an append-only log, where a damaged record means everything after it is suspect. |
| `SkipBadRecords` | Yield the damage as a [`WalError::Corruption`](#walerror) — never silently — then resume at the next record. For forensic / partial recovery. Only works while the damaged record's length prefix is intact enough to locate the next one; an unreadable length still stops iteration. |

### `OpenPolicy`

Source: `src/config.rs` (since 1.1)

```rust
#[non_exhaustive]
pub enum OpenPolicy {
    TruncateTail,
    Strict,
    CutUnsynced, // since 1.9
}
```

What opening a log does when its scan stops before the end of the store, at a
record that is incomplete or fails its checksum. The common cause is a torn tail
from a crash mid-append: a final record never acknowledged durable, safe to cut.
The other cause is damage in the middle of the log (bit rot, a bad sector, a
missing segment file), where the records after the damage are intact and were
acknowledged; cutting them loses committed data.

| Variant | Behaviour |
|---------|-----------|
| `TruncateTail` (default) | Cut everything from the first damaged record to the end, then open. The 1.0 behaviour. Mid-log damage is cut together with every intact record after it. |
| `Strict` | Cut a damaged final record, but refuse to open if intact data follows the damage: open returns [`WalError::Corruption`](#walerror) at the damaged record's offset and the store is not modified. Also refuses when the store cannot read back bytes it reports holding (a missing segment file, or segments below a head marker that was lost), and when the record the scan stopped at is intact but longer than `max_record_size` (a log written with a larger limit). |
| `CutUnsynced` (since 1.9) | Cut damage only where nothing was acknowledged, and refuse it anywhere else. For a segmented log. Every sync also writes and flushes a small mark. See [below](#cutunsynced). |

How `Strict` decides: every byte offset after the damage is tried as the start of
a record (a full header, a length within `max_record_size`, the whole payload
present, a matching checksum). Every offset is tried because the damage may be in
the length field, which leaves the next record's position unknown.

When `Strict` refuses a log that was only torn: the check cannot tell damage from
a crash that left a later record complete behind an incomplete earlier one, which
happens when several appends are in flight together (concurrent appenders, or
several appends before one sync, with write-back persisting them out of order).
Group commit with several writers is what usually leads there. A segmented log
flushes its files oldest first (since 1.8.2), which makes it rarer for a group that
fills more than one file and does not rule it out.
It is exact for a log written one record at a time, each made durable before the
next is appended. Two rarer cases also refuse: a torn record whose payload itself
contains a framed record, and random bytes matching a checksum by chance (about
one in 2^32 per offset whose length field is plausible). Every refusal fails
closed: nothing is cut.

To recover from such a refusal:

1. Copy the log, and leave the original alone.
2. Open the copy with `TruncateTail`. It cuts from the damaged record on.
3. Compare what is left with what your program knows was acknowledged. Replace the
   original only when nothing is missing: if the damage was real, acknowledged
   records after it are cut as well.

Damage at the start of a log: when the first record is the one that does not
verify, cutting would empty the log, so both policies refuse: what is there may be
no log at all. The exception (since 1.8.1) is a record that ends exactly where the
store ends. That is the last write, cut short by a power loss after the file had
grown, and it is cut like any other damaged final record. The cost of that rule:
damage to the only record of a log is cut too, even if the record was synced,
unless the store knows it was on the disk (`WalStore::synced_to`), in which case it
is refused. A `FileStore` keeps no such mark; a `SegmentedStore` brings its mark up
at every open and every 8 MiB after that. Check
[`truncated_on_open`](#waltruncated_on_open) after an open when that matters to you.

Since 1.8.2 the same holds for several records appended before the first sync of a
log and all cut short. When the length fields lead from record to record to the end
of the store, and no intact record follows, all of it is cut. The cost: a log whose
every record is damaged is cut too, unless the store knows the first was on the
disk. Two states that a power loss can leave are still refused, because a damaged
log can look the same: an intact record behind the torn one, and a hole where the
next record's header should be with more bytes behind it. Nothing in them was
synced. A length over the limit is refused too.

Cost: nothing on a log that opens clean. With damage, one pass over the bytes
after it plus a checksum per offset with a plausible length. Candidates that fit
a 64 KiB window are checksummed from it; longer ones are checked from prefix
checksums kept every 4 KiB, so a candidate's cost does not grow with its length.
Memory: the window plus 4 bytes per 4 KiB scanned. Measured numbers are in
[`docs/BENCHMARKS.md`](./BENCHMARKS.md).

#### `CutUnsynced`

`Strict` refuses a log when a power loss tears a group of appends and keeps a later
record of it whole, because it cannot tell that from real damage. `CutUnsynced` can:
the log writes down how far it is synced at every sync, before that sync returns, so
the next open knows where the acknowledged records end.

| Where the log is damaged | What the open does |
|--------------------------|--------------------|
| At or past the mark: appends no sync had covered | Cuts the damage and everything after it, and opens |
| Below the mark | `WalError::Corruption` at the damaged record, nothing changed. Also when it is the last record, which `Strict` cuts |
| The log ends below the mark | `WalError::Corruption` where it ends, nothing changed |

Choosing the policy is the whole setting. It decides how the log opens and turns on
the mark at every sync. A sync whose mark cannot be written or flushed fails, and the
handle stops, as for a failed flush of the records.

**Whether you need it** depends on how many threads append. With several, a flush for
one record also takes a later record whose neighbour below is still being written, and
a power loss right then leaves a log that `Strict` refuses. In the tests that happens
on ext4 and XFS without help, though seldom. With one thread that appends a group and
syncs it, it also takes the kernel writing the later pages of the group on its own,
before the first one, and another file being flushed in between. Forced, that gives the
same hole on both file systems. Not forced, `Strict` refused none of about 69,000
states. No NTFS or APFS volume was tested this way.

**The log opens as under `Strict`** whenever the mark does not prove where the
acknowledged records end:

- at the first open after another policy or a wal-db from 1.6 to 1.8 wrote to the
  log; that open sets its own mark
- when there is no mark, or it does not verify
- when the store keeps none: a single file, or a custom store without
  [`synced_mark`](#walstore)

What is still possible, and no fault in the log:

- A power loss that tears the mark itself while another thread's append is torn too
  can be refused. The mark is 24 bytes in one sector, so that takes a disk that tears
  inside a sector, and a thread that appends while another one syncs.
- If both the mark and the last acknowledged record are damaged, that record is cut,
  as under `Strict`.
- 1.6 to 1.8 went on after a failed write of their own mark. If such a build then cut
  the log with `truncate_after` and nothing opened it since, its mark can lie above
  the end of the log, and the first open under this policy refuses it. A power loss
  alone does not do that. Open the log once under `Strict`, which sets the mark
  right.

**Going back to an older wal-db.** 1.6 to 1.8 open the log as they always did. The
first such open writes the whole log to disk again, once. Their mark then says
nothing about the records before it, so for that one open a damaged only record is
cut where 1.8 might have refused it. **Never open such a log with a wal-db older than
1.6**: it ignores the mark, and a later open under this policy could cut records it
had acknowledged. When you copy the files of a log in use, copy `synced` last.

The cost is one more write of 24 bytes and one more flush, of a small file, for each
flush of the log. Syncs that share a flush share this one. Nothing per append, and
nothing under the other policies. Numbers are in
[`docs/BENCHMARKS.md`](./BENCHMARKS.md#the-mark-at-every-sync).

```rust
use wal_db::{OpenPolicy, Wal, WalConfig, WalError};

# fn main() -> Result<(), WalError> {
# let dir = tempfile::tempdir().map_err(WalError::from)?;
# let path = dir.path().join("app.wal");
let config = WalConfig::new().with_open_policy(OpenPolicy::Strict);
match Wal::open_with(&path, config) {
    Ok(wal) => {
        // Intact, or only a torn tail was cut.
        let _ = wal.truncated_on_open();
    }
    Err(WalError::Corruption { offset, reason }) => {
        // Intact data follows damage at `offset`. Nothing was cut.
        eprintln!("refusing to open: {reason} at {offset}");
    }
    Err(other) => return Err(other),
}
# Ok(())
# }
```

### `Wal::open_with`

```rust
pub fn open_with(path: impl AsRef<Path>, config: WalConfig) -> Result<Wal<FileStore>>
```

Like [`Wal::open`](#walopen), but applies an explicit [`WalConfig`](#walconfig).

```rust
use wal_db::{Wal, WalConfig};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
let config = WalConfig::new().with_max_record_size(4096);
let wal = Wal::open_with(&path, config)?;
# let _ = wal;
# Ok(())
# }
```

### `Wal::open_segmented`

```rust
pub fn open_segmented(dir: impl AsRef<Path>, segment_size: u64) -> Result<Wal<SegmentedStore>>
pub fn open_segmented_with(dir: impl AsRef<Path>, segment_size: u64, config: WalConfig) -> Result<Wal<SegmentedStore>>
```

Open a log striped across fixed-size segment files in `dir` (created if needed)
instead of a single file — see [`SegmentedStore`](#segmentedstore). The log is
still one continuous byte stream, so everything else behaves identically;
`open_segmented_with` additionally applies a [`WalConfig`](#walconfig).

`dir` is created along with any directory missing above it. On Unix a new
directory is durable once the directory holding it has been flushed, so (since
1.6.1) the open flushes the name of every directory it makes above `dir`,
outermost first, and the first `sync` of every open flushes the name of `dir`
itself. One case is left to the caller: a process that stops between making a
directory above `dir` and flushing its name leaves it unflushed, and a later
open, which finds the directory in place, cannot tell. Where the whole path has
to survive that, create it and flush it before the first open.

**Returns** a `Wal<SegmentedStore>`, or [`WalError::Io`](#walerror) if
`segment_size` is zero or the directory cannot be created, scanned or flushed.

```rust
use wal_db::Wal;

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
let wal = Wal::open_segmented(dir.path(), 16 * 1024 * 1024)?; // 16 MiB segments
wal.append(b"record")?;
wal.sync()?;
# Ok(())
# }
```

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Tier 3 — custom backends

### `WalStore`

Source: `src/store.rs`

```rust
pub trait WalStore: Send + Sync {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
    fn truncate(&self, len: u64) -> Result<()>;
    fn sync(&self) -> Result<()>;
    fn len(&self) -> Result<u64>;
    fn is_empty(&self) -> Result<bool> { /* defaults to len() == 0 */ }
    fn head(&self) -> Result<u64> { /* defaults to 0 */ }
    fn truncate_before(&self, offset: u64) -> Result<u64> { /* defaults to a no-op */ }
    fn synced_to(&self) -> Result<u64> { /* defaults to len() */ }     // since 1.6
    fn mark_synced(&self, offset: u64) -> Result<()> { /* defaults to a no-op */ } // since 1.6
    fn synced_mark(&self) -> Result<SyncedMark> { /* defaults to None */ }          // since 1.9
    fn mark_synced_exactly(&self, offset: u64) -> Result<()> { /* defaults to mark_synced */ } // since 1.9
}

#[non_exhaustive]
pub enum SyncedMark { None, AtLeast(u64), Exact(u64) } // since 1.9
```

The two `head` / `truncate_before` methods have defaults, so existing backends
need not change: `head` reports the lowest offset still present (0 unless a
prefix was dropped), and `truncate_before` reclaims storage below an offset if the
backend can — a single file cannot, a segmented store deletes leading segments.

`synced_to` and `mark_synced` (since 1.6) have defaults too. `synced_to` is the
offset below which the store knows its bytes are on stable storage. When a log
opens it writes again every record at or past that offset, and flushes, before
it treats what it read as durable: a store over buffered files can read back
bytes that are in a cache and not on the disk, after a process that stopped
before it synced or after a flush that failed. The default is `len()`, which
means "everything I hold is durable" and writes nothing again; that is how every
store behaved before 1.6, and it is right for a store with no cache in front of
its medium. A store over buffered files should return its mark, or `0` if it
keeps none (`FileStore` returns `0`; `SegmentedStore` keeps a mark), and must
then accept a `write_at` over bytes it already holds.

`mark_synced` is how the log tells the store that everything below an offset is
now durable: once after the flush at open, and then each time another 8 MiB has
been synced. A store that keeps the mark must keep it true. It may fall behind,
which only costs the next open more writes, but it must never say more than is
on the disk, so it lowers the mark, durably, before `truncate` cuts below it.

`synced_mark` and `mark_synced_exactly` (since 1.9) serve
[`OpenPolicy::CutUnsynced`](#cutunsynced) and are not called under the other
policies. `mark_synced_exactly` says that everything below the offset is durable
*and that no record at or past it was acknowledged*. The log calls it at open before
the first append, and after the flush of every sync before that sync returns; an
error fails the sync. The mark must be on stable storage when it returns.
`synced_mark` returns the mark the store was opened with: `Exact` only if
`mark_synced_exactly` wrote it and nothing but an exact mark has replaced it since,
`AtLeast` for one `mark_synced` left. `truncate` lowers an exact mark and leaves it
exact. With the defaults a store has no exact mark and opens as under `Strict`.

A byte-addressable, append-only store with an explicit durability barrier. The
log frames records and hands out byte offsets; a `WalStore` just holds the bytes.
Every method takes `&self`, because the multi-writer append path writes from
several threads at once — the store must accept concurrent positioned writes.
Implement it to put a log somewhere other than a file.

**Contract**

- `write_at` writes `bytes` at `offset`, growing the store and zero-filling any
  gap if `offset` is past the current end (so a higher offset written first
  leaves detectable zero bytes, like a sparse file). Concurrent calls to disjoint
  ranges must not corrupt each other.
- `read_at` fills `buf` from `offset`, returning the number of bytes read. A
  short return (fewer than `buf.len()`) means the store ended first — this is how
  recovery detects a torn tail.
- `truncate` discards everything at or after `len`.
- `sync` returns only once every prior write is durable.

**Example** — a minimal in-memory backend (the shipped [`MemStore`](#memstore)
is this, with a lock for `&self` mutation):

```rust
use std::sync::Mutex;
use wal_db::{Result, WalStore};

#[derive(Default)]
struct VecStore { data: Mutex<Vec<u8>> }

impl WalStore for VecStore {
    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        let (start, end) = (offset as usize, offset as usize + bytes.len());
        let mut data = self.data.lock().unwrap();
        if data.len() < end { data.resize(end, 0); }
        data[start..end].copy_from_slice(bytes);
        Ok(())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let data = self.data.lock().unwrap();
        let start = offset as usize;
        if start >= data.len() { return Ok(0); }
        let n = (data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }
    fn truncate(&self, len: u64) -> Result<()> {
        self.data.lock().unwrap().truncate(len as usize);
        Ok(())
    }
    fn sync(&self) -> Result<()> { Ok(()) }
    fn len(&self) -> Result<u64> { Ok(self.data.lock().unwrap().len() as u64) }
}
```

### `FileStore`

Source: `src/store.rs`

```rust
pub struct FileStore { /* private */ }

impl FileStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self>;
    pub fn path(&self) -> &Path;
    pub fn with_secure_delete(self, on: bool) -> Self;   // since 1.5
}
```

The default file-backed `WalStore`, used by [`Wal::open`](#walopen). All reads
and writes are positioned (`pread`/`pwrite` on Unix, `seek_read`/`seek_write` on
Windows), so a recovery read never disturbs the append position. `sync` issues
the platform's true durability barrier. You rarely construct one directly —
`Wal::open` does it for you — but it is available for advanced composition.

A single file keeps no note of how far it was synced (`synced_to` is `0`), so a
log opened over it writes the whole file again and flushes it before it treats
any record as durable.

```rust
use wal_db::{FileStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let path = dir.path().join("app.wal");
let store = FileStore::open(&path)?;
assert_eq!(store.path(), path);
let wal = Wal::with_store(store)?;
# let _ = wal;
# Ok(())
# }
```

### `MemStore`

Source: `src/store.rs`

```rust
pub struct MemStore { /* private */ }

impl MemStore {
    pub fn new() -> Self;                          // also: Default
    pub fn with_capacity(capacity: usize) -> Self;
    pub fn from_bytes(bytes: Vec<u8>) -> Self;
}
```

An in-memory `WalStore` backed by a `Vec<u8>` behind a short lock. `sync` is a
no-op — memory has no durable tier — so it is for tests, examples, and
benchmarking the framing path in isolation, not for durability. `from_bytes`
preloads it with an existing log image so [`Wal::with_store`](#walwith_store--walwith_store_and_config)
can recover it; it is `Clone`, so an image can be snapshotted.

```rust
use wal_db::{MemStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
let wal = Wal::with_store(MemStore::with_capacity(4096))?;
wal.append(b"in memory")?;
assert_eq!(wal.iter()?.count(), 1);
# Ok(())
# }
```

### `SegmentedStore`

Source: `src/segment.rs`

```rust
pub struct SegmentedStore { /* private */ }

impl SegmentedStore {
    pub fn open(dir: impl AsRef<Path>, segment_size: u64) -> Result<Self>;
    pub fn dir(&self) -> &Path;
    pub fn segment_size(&self) -> u64;
    pub fn with_secure_delete(self, on: bool) -> Self;   // since 1.5
}
```

A `WalStore` that stripes one continuous byte space across fixed-size segment
files in a directory (`00000000000000000000.wal`, `…01.wal`, …). A write or read
that crosses a boundary is split across the two files, so records span segments
freely — the same scheme PostgreSQL's WAL uses. Bounded files keep recovery time
bounded and let old, fully superseded segments be archived or pruned. Segments
are created lazily as the log grows, and `sync` flushes only the segments with
unwritten changes.

Since 1.6 a `synced` file in the directory records how far the log is known to
be on stable storage. A log opened over the store writes again, and flushes,
only what lies past that mark.

Because the address space stays contiguous, a `Wal` over a `SegmentedStore`
behaves identically to one over a single file. Use it through
[`Wal::open_segmented`](#walopen_segmented), or construct it directly for
composition:

```rust
use wal_db::{SegmentedStore, Wal};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
let store = SegmentedStore::open(dir.path(), 1024 * 1024)?; // 1 MiB segments
assert_eq!(store.segment_size(), 1024 * 1024);
let wal = Wal::with_store(store)?;
let big = vec![0u8; 4096]; // larger than nothing here, but a record may span segments
wal.append(&big)?;
wal.sync()?;
# Ok(())
# }
```

The byte-level segment layout is specified in
[`docs/ON_DISK_FORMAT.md`](./ON_DISK_FORMAT.md).

### `Wal::with_store` / `Wal::with_store_and_config`

```rust
pub fn with_store(store: S) -> Result<Wal<S>>
pub fn with_store_and_config(store: S, config: WalConfig) -> Result<Wal<S>>
```

Build a log over any `S: WalStore`, with the default or an explicit
[`WalConfig`](#walconfig). Like `open`, these scan the store's existing contents
and truncate a torn tail, so a backend that persists (or a snapshot reloaded into
a `MemStore`) recovers correctly.

```rust
use wal_db::{MemStore, Wal, WalConfig};

# fn main() -> Result<(), wal_db::WalError> {
let a = Wal::with_store(MemStore::new())?;
let b = Wal::with_store_and_config(
    MemStore::new(),
    WalConfig::new().with_max_record_size(256),
)?;
# let _ = (a, b);
# Ok(())
# }
```

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Errors

### `WalError`

Source: `src/error.rs`

```rust
#[non_exhaustive]
pub enum WalError {
    Io { context: &'static str, source: io::Error },
    RecordTooLarge { len: usize, max: u32 },
    Corruption { offset: u64, reason: &'static str },
    Encoding { detail: String },
    Locked { path: PathBuf },                                // since 1.8
}
```

The crate error type. It implements `error_forge::ForgeError` (so it carries the
portfolio's stable `kind` / `is_fatal` metadata) and `std::error::Error`, and it
preserves the underlying `io::Error` through `Error::source` for code that needs
the OS error kind. It is `#[non_exhaustive]`: a `match` over it needs a wildcard
arm.

| Variant | Meaning | What to do |
|---------|---------|------------|
| `Io` | An underlying I/O operation failed; `context` names the operation, `source` is the original `io::Error`. | Inspect `source` for the kind (disk full, permission denied). After an append error, reopen the log. |
| `RecordTooLarge` | The record exceeds [`max_record_size`](#walconfig). The log is unchanged. | Split the payload or raise the limit. |
| `Corruption` | Recovery reached a record that is incomplete or fails its checksum, at byte `offset`. Also returned by open under [`OpenPolicy::Strict`](#openpolicy) when intact data follows a damaged record at `offset`; nothing is cut. | Everything after `offset` is untrustworthy; stop and investigate. `is_fatal()` returns `true`. |
| `Encoding` | A typed record (the `pack-io` feature) failed to encode or decode; `detail` is the codec error's message. | Check the value or the type being decoded into. |
| `Locked` | An open that asked for the [single-writer lock](#walconfig) found it held by another open, in another process or this one. `path` is the lock file. Nothing was read or changed. | Retry once the other handle is dropped or its process has ended. |

```rust
use wal_db::WalError;
use std::error::Error;

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
# let missing = dir.path().join("nope").join("deep").join("app.wal");
// Inspect the source io::Error behind a WalError::Io.
if let Err(err) = wal_db::Wal::open(&missing) {
    if let Some(source) = err.source() {
        eprintln!("underlying cause: {source}");
    }
}
# Ok(())
# }
```

### `CorruptReason`

Source: `src/error.rs`. Since 1.10.

```rust
#[non_exhaustive]
pub enum CorruptReason {
    HeadMarkerMissing,
}

impl WalError {
    pub fn corrupt_reason(&self) -> Option<CorruptReason>;
}
```

A name for some `WalError::Corruption` refusals, so a caller can act on one
without matching its text. The variant, offset and text of the error are the
same as before 1.10. `corrupt_reason` returns `None` for every other error;
`None` means no named reason, not no corruption. More reasons may be named
later, so a `match` needs a wildcard arm.

| Reason | Meaning | What to do |
|--------|---------|------------|
| `HeadMarkerMissing` | A segmented log's open found its first records dropped (segments removed, or the start of segment 0 wiped by secure delete) and the `head` marker missing or failing its checksum. Nothing was changed or deleted. wal-db itself removes only segments below the head, so what is left normally holds every record past it. | Put the marker back: a log written by 1.9 or older that lost it to a crash during a head move on NTFS or FAT has it whole as `head.tmp`, to rename to `head`. Otherwise restore from a copy. **Do not recreate or clear the log**: that discards the records that are left. |

```rust
use wal_db::{CorruptReason, SegmentedStore, WalError};

# fn main() -> Result<(), wal_db::WalError> {
# let dir = tempfile::tempdir().map_err(wal_db::WalError::from)?;
match SegmentedStore::open(dir.path(), 1024 * 1024) {
    Ok(_store) => {}
    Err(error) if error.corrupt_reason() == Some(CorruptReason::HeadMarkerMissing) => {
        // Keep the directory as it is, and put the marker back.
        return Err(error);
    }
    Err(error) => return Err(error),
}
# Ok(())
# }
```

### `Result`

```rust
pub type Result<T, E = WalError> = std::result::Result<T, E>;
```

The crate result alias, so signatures read `Result<Lsn>`, `Result<()>`, and so
on.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## The prelude

```rust
use wal_db::prelude::*;
```

Re-exports the four-call API and the types its methods return: `Wal`, `Lsn`,
`Record`, `WalConfig`, `RecoveryPolicy`, `OpenPolicy`, `WalStore`, `WalError`,
and `Result`.
Enough for the great majority of uses.

```rust
use wal_db::prelude::*;

# fn main() -> Result<()> {
# let dir = tempfile::tempdir().map_err(WalError::from)?;
# let path = dir.path().join("app.wal");
let wal = Wal::open(&path)?;
let _lsn: Lsn = wal.append(b"record")?;
wal.sync()?;
# Ok(())
# }
```

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## On-disk format

Each record is a fixed 8-byte header followed by its payload:

```text
+-----------+-----------+----------------------+
| crc32c    | length    | payload              |
| 4 bytes   | 4 bytes   | `length` bytes       |
+-----------+-----------+----------------------+
```

All integers are little-endian, fixed regardless of host byte order. The CRC32C
(Castagnoli) checksum covers the length and the payload — everything after the
checksum field. There is no stored LSN: a record's LSN is its byte offset, which
recovery already knows as it scans. A torn write leaves either too few bytes to
form a record or a payload that no longer matches the checksum; recovery detects
both and stops.

> **Frozen for 1.x.** The full normative specification — the exact CRC
> parameters, the recovery algorithm, and the segment-file layout — is in
> [`docs/ON_DISK_FORMAT.md`](./ON_DISK_FORMAT.md). The record format froze in
> 0.3.0 and the segment layout in 0.3.1.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

## Feature flags

| Feature | Default | Description |
|---------|---------|-------------|
| `pack-io` | no | Typed records via [`pack-io`](https://crates.io/crates/pack-io) 1.0: adds [`Wal::append_typed`](#walappend_typed) and [`Record::decode`](#record), and re-exports `wal_db::pack_io` for the derives. Its decoder is not bounded on hostile input; see [`Record`](#record). |
| `pack-io-2` | no | Since 1.3. Typed records via `pack-io` 2, whose decoder is bounded: adds [`Wal::append_pack`](#walappend_pack), [`Record::unpack`](#record), and `Record::unpack_with`, and re-exports `wal_db::pack_io2`. Reads records written through `pack-io`. In 2.0 it replaces `pack-io` under the original names. |

The default surface is empty and standard-library only. Feature flags are
additive: enabling `pack-io` or `pack-io-2` only adds API, it never changes
the byte-record behaviour. Both can be on at once.

<hr>
<br>
<a href="#top">&uarr; <b>TOP</b></a>
<br>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
