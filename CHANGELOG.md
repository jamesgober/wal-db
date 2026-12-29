# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

### Changed

### Fixed

### Security

---

## [1.10.0] - 2026-12-29

A segmented log whose `head` or `meta` file was being replaced during a power
cut on Windows now opens. Before, a log that had had a prefix dropped could be
left refusing to open until a file was renamed by hand.

### Fixed

- **A crash while the head marker was replaced could leave a segmented log that
  refused to open.** On NTFS and FAT a rename over an existing file is two steps:
  the old file is removed, then the new one renamed. A crash between them during
  `truncate_before` left no `head` file and the new marker whole as `head.tmp`.
  Once the log's first segments had been dropped, the next open refused it with
  `Corruption` (nothing was deleted). The marker now goes through a free name:
  written to `head.tmp`, flushed, renamed to `head.next`, then over `head`. An
  open that finds `head.next` and no `head` puts it in place (not when a
  `head.tmp` is beside it, see below). The `meta` file goes the same way. While
  segment 0 was still there the open read the log from its start instead, and
  the records the drop had removed came back; that no longer happens either.
  Present since 1.0 for `head` and since 1.4 for `meta`.
  - **Cost:** one more rename at each head move and when a log is made, and
    nothing on the append or sync path.
  - **If it happened:** a log refused with the reason below that has a
    `head.tmp` and no `head` opens once `head.tmp` is renamed to `head`.
  - **Going back** to 1.9 or older works. An older version ignores a
    `head.next` or `meta.next` left beside the file. If it then moves the head
    and is cut inside its own rename, the newer marker is in `head.tmp`; 1.10
    does not take a `head.next` with a `head.tmp` beside it and no `head`, and
    opens such a log as 1.9 would (refused once a prefix was dropped, read from
    the start otherwise). The same holds for `meta`.

### Added

- `CorruptReason` and `WalError::corrupt_reason`: a name for some `Corruption`
  refusals. The first is `HeadMarkerMissing`, for an open that found the log's
  first segments dropped (or the start wiped) and the head marker missing or
  damaged. The error's variant, offset and text are unchanged; `None` means no
  named reason, not no corruption. The docs say what the reason proves and that
  it is no cause to recreate the log.

### Changed

- The docs say when `OpenPolicy::CutUnsynced` is needed: mostly when several
  threads append. The crash tests now tear a group on real ext4 and XFS.

---

## [1.9.0] - 2026-12-16

A power loss in the middle of a group commit no longer has to stop the log from
opening, and a sync after a failed truncation no longer says a record is safe
when it was never flushed. The new policy is opt-in. Without it nothing on disk
changes.

### Added

- **`OpenPolicy::CutUnsynced`**, for segmented logs. Every sync also writes and
  flushes a small mark that says how far the log is synced. At open, damage past
  the mark is cut, since nothing there was acknowledged, and damage below it is
  refused, also when it is the last record or when the log ends below the mark.
  `Strict` refuses a log whose last group was torn with a later record whole;
  this policy opens it.
  - **What it costs:** one more small write and flush for each flush of the log,
    so a commit took about 1.4 times as long on a Linux runner and twice as long
    on a Windows one. `docs/BENCHMARKS.md` has the numbers.
  - **What it writes:** the `synced` file holds 24 bytes instead of 12, filled
    with zeros up to 4 KiB. The log's own bytes do not change.
  - **Going back** to 1.6, 1.7 or 1.8 works. The first open there writes the whole
    log to the disk again, once. **A wal-db older than 1.6 must not open such a
    log:** it ignores the mark, and a later open under this policy could cut
    records the old version had acknowledged.
  - The first open under the policy after an older version or another policy wrote
    to the log treats it as `Strict` does.
- `WalStore::synced_mark` and `WalStore::mark_synced_exactly`, both with defaults,
  and `SyncedMark`, for stores that want to support the policy.
- `cargo bench --bench commit_mark`: commit latency with and without the mark.

### Fixed

- **After a failed `truncate_after`, the next `sync` could return `Ok` for a record
  that was never flushed.** The truncation counted the records it kept as durable
  before its own flush. When that flush failed, a later `sync` had nothing left to
  do and said so. It now returns the error, as the docs always said. Under every
  policy; present since 1.4.0.
- A cut of the log now also lowers the `synced` mark when an earlier write of the
  mark had failed. The file could keep a mark above the end of the log.

---

## [1.8.2] - 2026-12-16

One more state a power loss can leave at the start of a log now opens, and the
docs say how to recover from a strict refusal. Nothing on disk changes and no
API moved.

### Changed

- `OpenPolicy::Strict`: the docs say that group commit with several writers is
  what usually leads to a refusal of a log that was only torn, and give the
  steps to recover: copy the log, open the copy with `TruncateTail`, compare
  before replacing anything.
- A sync of a segmented log flushes the segments it has to oldest first. The
  order was not fixed before, so a power loss in the middle of a sync could
  leave a later record on the disk and not an earlier one, which a strict open
  refuses. That happened on ext4 and XFS under a simulated power cut, with
  groups of eight records over 16 KiB segments; with the new order the same
  runs pass. It makes the refusal rarer and does not rule it out: the operating
  system can still write files back by itself in any order.

### Fixed

- **A power loss during the first group of appends could make the log refuse to
  open** when none of the records had reached the disk whole. 1.8.1 fixed this
  for one record; this covers several before the first sync. They are cut when
  their lengths lead from one to the next up to the end of the store and no
  intact record follows. The cost: a log whose every record is damaged is cut
  too, unless the store knows the first one was on the disk. Two states are
  still refused, because a damaged log can look the same: an intact record
  behind the torn one, and a hole where the next record's header should be with
  more bytes behind it. Found on the simulated disk of the `outage` kit, not on
  a real one.
- **Unix: a log opened with `WalConfig::with_lock` could stay locked for a
  moment after it was dropped,** when another thread was starting a child
  process. The child holds a copy of the lock file until it runs its program,
  and an open in that moment returned `WalError::Locked`. Dropping the log now
  lets go of the lock itself. Present since 1.8.0, with Rust 1.89 or later.

---

## [1.8.1] - 2026-12-15

One fix to what an open refuses. Nothing on disk changes and no API moved.

### Fixed

- **A power loss during the first write to a log could make the log refuse to
  open.** When the file had grown to its full length but not all of the
  record had reached the disk, the open took it for damage, or for a file
  that is not a log, and returned `Corruption` under both open policies.
  Nothing in such a log was acknowledged. A record at the start of a log that
  ends exactly where the store ends is now cut as a torn write, as a damaged
  final record further into a log always was. It takes a record that spans
  disk blocks, and it matters most to a program that starts a new log often.
  Found on the simulated disk of the `outage` kit, not on a real one. Present
  since 1.4.0.

  The cost: if the only record of a log is damaged later, after it was
  synced, the open cuts it where it used to refuse. A segmented log still
  refuses when the record lies below its synced mark, which is brought up at
  every open and every 8 MiB after that; a single-file log keeps no mark.
  `Wal::truncated_on_open` reports what was cut.

  Everything else at the start of a log is refused as before: a record with
  anything behind it, a length above the limit, a file that is not a log.

---

## [1.8.0] - 2026-12-12

A single-writer lock at open, a build for crash tests, and two fixes those
crash tests found. Nothing on disk changes. The MSRV stays 1.85.

### Added

- **`WalConfig::with_lock`** (and `lock`): an open takes a lock before it
  reads anything, and a second open of the same log, in another process or
  this one, fails with the new **`WalError::Locked { path }`**. The lock is a
  file next to the log (`<file>.lock`, or `LOCK` in a segmented log's
  directory), held until the `Wal` is dropped and let go by the operating
  system when the process ends. Off by default. Rust 1.89 and later use the
  standard library's `File::try_lock`; older compilers use a fallback (no
  sharing on Windows, a process-id file on Unix), detected by a new build
  script. The cost is one file opened and locked at open.
- **`--cfg outage`**: the stores do their file system calls through the
  `outage` crash-test kit's `outage::fs`, which serves the paths of a
  simulated disk and passes every other path to `std::fs`. Never part of a
  normal build. `tests/crash.rs` uses it to open a single-file log and a
  segmented log on every state a power cut could leave at every point of a
  workload, and a crate that crash-tests its own store over wal-db gets
  wal-db's files on the simulated disk with the same cfg. `--cfg
  windows_path` builds the Windows directory-flush path (none) on Unix, so
  one host can check both.

### Fixed

- **Windows: `truncate_before` returned before its new head was durable.**
  The head marker is written to a temporary file, flushed, and renamed. On
  Unix the directory flush that follows makes the rename durable; on Windows
  no directory can be flushed, and nothing else was. A power loss just after
  the call returned could leave the old marker and bring back the records
  the call dropped, against its docs. The renamed file is now flushed under
  its new name, which carries the name change. The same applies to the meta
  file written once when a segmented log is made. Cost: one open and one
  flush per head move, on Windows only.
- **Strict open refused a segmented log after a power cut during an append
  that spans two segments.** When the end of the first segment's part was
  lost and the second segment's part reached the disk, the short segment
  read as a hole, and `OpenPolicy::Strict` refused the log as unreadable.
  None of the lost bytes were acknowledged. A segment shorter than its full
  size before the end of the log now reads as zeros where its bytes are
  missing, as a gap in a single file does, so strict open cuts such a torn
  tail like any other and still refuses when intact records follow. A
  missing segment file still ends the read. The default policy already cut
  there and is unchanged.

---

## [1.7.0] - 2026-12-10

One new method. Nothing on disk changes and nothing else moved.

### Added

- **`Wal::last`** returns the last record in the log, or `None` for a log
  with no record. It is the record a full `iter` would yield last, without
  the walk. Opening a log already reads and checks every record, so the log
  knows where its last one starts and keeps knowing as records are appended
  and cut; `last` reads that one record back and checks it. The cost does
  not grow with the log: about two microseconds on a segmented log of a
  million records, where walking to the end took about three seconds.
  It holds after a torn tail was cut at open, after `truncate_after`, and
  after a `truncate_before` that dropped every record (`None`). It works on
  a single file, a segmented log and a custom `WalStore`, which needs
  nothing new for it. Appending costs what it did.

What it does not change: opening a log still reads all of it from the head.
`last` saves the second walk, not the first. And it reads one record: it is
not a check of the whole log. A full `iter` is.

---

## [1.6.2] - 2026-12-10

A sync before the first record now does the work the open left for it.
Nothing on disk changes and no API moved.

### Fixed

- **A sync with nothing appended did not flush what the open left.** An open
  leaves the names of the log's file or directories to be flushed by the
  first sync, and the docs say the first sync of every open flushes them. A
  sync with nothing appended since the open returned before it reached the
  store, so the names waited for the sync that carried the first record. No
  acknowledged record was at risk, since that sync flushed the names before
  it returned. But there was no way to pay for them ahead of the first
  record, or to make a new, empty log durable. Now the first sync of every
  open reaches the store whether or not anything was appended, through the
  same group commit as any other, so the store still has one flush at a time.
- **After `truncate_before`, the removed segments waited for the next
  record.** The directory flush that makes the removals durable now happens
  on the next sync, with or without a record.

### Changed

- A custom `WalStore` sees one more `sync` call per open when the caller
  syncs before appending, and one after a `truncate_before` that moved the
  head. A store written to the trait needs no change.
- If that first flush fails, the handle is failed like after any other
  failed sync, and later syncs return the error until the log is reopened.

Cost, measured: a sync with nothing new on a log that has been synced since
its open does not reach the store, and takes about 9.5 ns before and after.
The sync of a log that is still empty used to return before taking the
commit lock; it now takes it like every other, about 9 ns. On Linux (ext4)
the two directory flushes of a segmented log took about 9 ms, and that time
moved from the first record's sync to the sync before it, as intended. On
Windows no directory is flushed, so nothing moves there.

---

## [1.6.1] - 2026-12-09

One durability fix, for the directories a segmented log's open makes. Nothing
on disk changes and no API moved. Single-file logs are not affected.

### Fixed

- **The name of a segmented log's directory could be left unflushed.** On
  Unix a new directory is durable once the directory that holds it has been
  flushed. `sync` did that for the log directory only on the handle whose open
  had made it. If that open failed after making the directory, or the process
  stopped before its first sync, the next open found the directory in place
  and never flushed its name. Records were then appended, synced and
  acknowledged in a directory that a power loss could still take away whole.
  The first sync of every open now flushes the directory that holds the log
  directory, as the single-file log has always done for its file.
- **Directories made above the log directory were never flushed.**
  `open_segmented("data/log")` makes `data` too when it is missing, and
  nothing flushed the name of `data`, with no failure involved. An open now
  flushes the name of every directory it makes on the way, outermost first,
  before it does anything else that can fail.

Affected: segmented logs on Linux and macOS, every earlier version. On a
file-system model that keeps a name only once its directory has been flushed,
which is all POSIX promises, both lose the log: one record acknowledged, none
comes back. On Linux the system calls show 1.6.0 never asking for those
flushes. I have not lost a log this way on a real disk and did not cut power
to try: ext4 and XFS are known to put a new directory's entry on disk along
with the flush of a file inside it, which hides the gap there.

One case is left to the caller. A process that stops between making a
directory above the log directory and flushing its name leaves it unflushed,
and a later open cannot tell. Where the whole path has to survive that, create
it and flush it before the first open.

---

## [1.6.0] - 2026-12-09

One durability fix, for a log that is opened again after a sync failed. The
record format is unchanged. A segmented log gets one small new file,
`synced`, which older versions ignore.

### Fixed

- **After a failed sync, opening the log again could acknowledge records that
  were not on the disk.** A failed `sync` stops the handle, and the docs said
  to open the log again "so recovery decides what survived". On Linux the
  open could not tell: after a failed flush the kernel keeps the pages it
  could not write, marks them clean, and goes on serving them. The open read
  those records back as good ones, its own flush had nothing to write and
  succeeded, and from there `sync` returned `Ok` for records that were only
  in memory and `append_and_sync` acknowledged new records written behind
  them. A power loss, or the kernel dropping those pages, then lost
  acknowledged records: with two records synced, the third record's sync
  failing, a reopen, and a fourth record acknowledged, two came back.
  An open now writes again every record it cannot vouch for, exactly as it
  read it, and flushes, before it treats anything as durable. Either the
  records reach the disk, or the flush fails and the open fails with
  `WalError::Io`. Affected: every earlier version, single-file and segmented
  logs, when a sync fails and the log is opened again before the machine
  restarts, by the same process or by the next one. A restart of the machine
  in between clears the cache and the open reads the disk. I reproduced it
  with a store that behaves like that cache, not on a failing device.
- **A single-file log opened after a process stopped without syncing treated
  the records it found as durable without flushing them.** `sync` on the new
  handle returned `Ok` at once, with the records still only in the cache.
  Segmented logs have flushed at open since 1.4; the single file did not. The
  write and flush at open covers it.

### Added

- **`WalStore::synced_to`** and **`WalStore::mark_synced`**, both with
  defaults. `synced_to` is the offset below which a store knows its bytes
  are on stable storage; a log opening over the store writes again, and
  flushes, everything at or past it. `mark_synced` is how the log tells the
  store how far it is synced: after the flush at open, and each time another
  8 MiB is durable. With the defaults a custom store behaves as before:
  nothing is written again. A store over buffered files should implement
  `synced_to` (returning `0` if it keeps no mark) to get the same protection.
- A `synced` file in a segmented log's directory: 12 bytes, the offset below
  which the log is known to be on the disk. The open writes again only what
  lies past it. It is lowered, and flushed, before the log is cut below it.

### Changed

- Opening a log writes to it. A single-file log has nowhere to keep a mark,
  so the whole file is written again and flushed at every open. Measured on
  Windows (NVMe): a 512 MiB log opened in about 1.3 s, up from about 0.7 s,
  and a 64 MiB one in about 0.17 s, up from about 0.1 s. A segmented log
  writes again only what lies past its mark, and opened in the same time as
  before; its first open by this version finds no mark and writes the whole
  log once. For a log that grows large, use a segmented one.
- The docs for `sync` no longer say that recovery decides what survived a
  failed sync. They say what to do: stop appending, drop the handle, and
  open the log again.

---

## [1.5.0] - 2026-12-07

Secure delete: bytes the log drops can be overwritten before they are freed.
Off by default; the record format, the directory layout and every existing
call are unchanged.

### Added

- **`WalConfig::with_secure_delete(bool)`** and `WalConfig::secure_delete()`.
  When on, the store `Wal::open_with` or `Wal::open_segmented_with` opens
  overwrites dropped bytes with zeros, and flushes them, before it frees them:
  - `truncate_before` zeros every byte below the new head: the segments it
    removes, whole, and the start of the segment that holds the head. The
    first drop after an open also zeros what an earlier run left below its
    head (a run without secure delete, or one that stopped part-way).
  - `truncate_after`, and the cut of a torn tail at open, zero what they cut
    before the file is shortened or removed.
- **`SegmentedStore::with_secure_delete(bool)`** and
  **`FileStore::with_secure_delete(bool)`**, the same for a store passed to
  `Wal::with_store_and_config`, which keeps its own setting.
- A `truncate_before` benchmark, plain and secure.

### Security

- When secure delete zeros the start of segment 0, it writes an 8-byte mark
  at offset 0. A log whose head marker is then lost is refused at open with
  `Corruption`, rather than read from 0, where recovery would find no record
  and cut the whole log.
- Cost: about one more write of each dropped byte, flushed, paid by the call
  that drops it; appends, syncs and reads are unchanged. Measured on Windows
  (NVMe), dropping 1 MiB from a log of 256 KiB segments: 13 ms plain, 66 ms
  secure, most of it one flush per segment.
- Limits: on a file system that writes in place the old bytes are gone once
  the zeros are flushed. A copy-on-write file system, a disk that remaps
  blocks (SSD wear levelling), or a snapshot may still keep them.

---

## [1.4.2] - 2026-12-06

Two fixes for segmented logs. The record format, the directory layout and the
API are unchanged.

### Fixed

- **After a crash a segmented log could hand out LSNs below its own head, and
  the next open did not read the records written there.** `truncate_before`
  flushes the head marker, not the records at and after the new head. If a
  power loss took all of those records, the segment files ended before the
  head, and the open moved the head back to where the files ended. Records
  appended after that got LSNs below the head in the marker. At the next open
  the marker won: synced records below it were not read, and when a record lay
  across it the open was refused with "nothing at the start of the log
  verifies" (before 1.4 the default open cut the log there instead). 1.4.0 and
  1.4.1 had a second way in: a head on a segment boundary, one torn record
  after it, and two opens in a row with nothing appended in between. The
  first open cut the torn record and removed the only segment left, and the
  second started the log at LSN 0. The marker is now the head whatever the
  files hold: a log whose files end before its head is empty and starts at
  the head, so `len()` is the head and the next record gets that LSN.
  Affected: segmented logs (`Wal::open_segmented`, `SegmentedStore`) that call
  `truncate_before`, on every 1.x version and every platform, after a crash
  or power loss that took everything at and after the head. Single-file logs
  are not affected.
- **A `truncate_after` that failed part-way left the handle running.** On a
  segmented log the segments past the cut are removed one file at a time. If
  one removal failed after others had gone through, the call returned the
  error and the handle carried on with the old end of the log. Records
  appended after that were written past a hole, `sync` acknowledged them, and
  the next open stopped at the hole and cut them off. A failed truncation now
  stops the handle the way a failed sync does: later syncs of new records
  return `WalError::Io` until the log is reopened. Affected: segmented logs
  that call `truncate_after`, get an error back and keep using the same
  handle. On Windows a removal fails when another handle has the file open
  without sharing deletes, which is how I reproduced it; a permission or I/O
  error does the same on any platform.

**If a log already went through the first one:** 1.4.2 opens it from the head
in the marker. If nothing was appended since the head went back, there is
nothing to do. Records that an earlier version wrote below the head are still
in the segment files, and 1.4.2 neither reads nor deletes them; an open that
was refused is still refused. The release note has the steps for reading
those records back from a copy of the directory:
[docs/release/v1.4.2.md](./docs/release/v1.4.2.md).

---

## [1.4.1] - 2026-12-03

One durability fix for segmented logs. The record format and the directory
layout are unchanged.

### Fixed

- **`truncate_after` on a segment boundary did not flush anything on Windows.**
  When the cut ended exactly where a segment ends, the segments after it were
  removed and no segment was shrunk, so no file was flushed; and on Windows
  the directory is not flushed either. The call returned with the removal
  resting on the file system alone, although the docs say the truncation is
  durable. If a power loss undid the removal, the segment came back with its
  records intact and the next open read them as part of the log. The segment
  that starts at the cut is now emptied and flushed before it is removed, the
  way a cut inside a segment is made, so the cut no longer depends on a
  removal. Affected: segmented logs (`Wal::open_segmented`, `SegmentedStore`)
  on Windows that call `truncate_after`, when the cut lands exactly on a
  segment boundary, from the call until the next successful `sync`.
  Single-file logs are not affected. On Linux and macOS the directory flush
  that follows the removal already covered it. I have not seen this lose
  records on a real disk; the path issued no flush, and that is not enough
  for a log.
- **A crash in the middle of `truncate_after` could leave a segmented log that
  `OpenPolicy::Strict` refused to open.** The segment holding the cut could be
  shrunk and flushed before the segments after it were removed, and a crash in
  between left a short segment followed by full ones, which a strict open
  reports as a log it cannot read to its end. The later segments are now
  removed first, highest first, and their removal flushed before the cut is
  made. No records were at risk: the default policy opened such a log and cut
  it again.

### Changed

- After a power loss a segmented log may end in an empty segment file. That is
  the end of the log, as it was before 1.4, and the next record is written
  into it.

---

## [1.4.0] - 2026-11-12

Durability and data-safety fixes. The record
format is unchanged and every existing log opens; segmented logs gain a `meta`
file that records their segment size, which older readers ignore.

### Fixed

- **A segmented log acknowledged records whose bytes were not on disk**
  (critical). `SegmentedStore::sync` chose the segments to flush from the
  highest byte written, so bytes written late into an older segment (a record
  whose writer finished after a later one, under group commit), or left
  unflushed by a process that stopped, were reported durable while dirty in
  the page cache. Each segment now carries a dirty flag set by every write and
  cleared by the sync that flushes it, and a sync flushes every dirty segment;
  an open flushes every existing segment before recovery reads it.
  `tests/page_cache.rs` (Linux 6.5+, run in CI) reads the page cache's dirty
  count with `cachestat(2)` after an acknowledged sync and finds none.
- **A lost or damaged `head` marker deleted a segmented log** once a prefix
  had been dropped: the default open read from offset 0, found nothing, and cut
  every segment. The open is now refused with `Corruption` and nothing is
  deleted.
- **Reopening with another segment size deleted a segmented log.** The size is
  now recorded in a checksummed `meta` file and an open with another size is
  refused. For a log from before 1.4 the size is checked against the segment
  files on the first open, then recorded.
- **A file that is not a log was emptied by `Wal::open`** under both policies.
  When nothing at the start of the log verifies and the frame there is whole
  (not a write cut short, and not zeros the file system never wrote), the open
  is refused and the file kept.
- **`truncate_before` accepted an offset that is not a record boundary** and
  made it the durable head, so the next open cut the log. It now checks that
  an intact record starts there.
- **Reopening with a lower `max_record_size` cut intact records** under the
  default policy. An intact record above the limit is now refused, as `Strict`
  already did.
- **`truncate_after` at a segment boundary** emptied the next segment without
  flushing the shrink; that segment is now removed, and a segment shrunk by a
  truncation is flushed at once.
- **A panic inside `append`** (a custom store) left its reserved range neither
  written nor failed, so every later sync waited forever. A guard now marks it
  failed, and later syncs return an error.
- **A failed sync inside `truncate_after`** did not mark the log's flush as
  failed and left the log's end past the file; the end now moves first and the
  failure is permanent for the handle, like any other.
- Recovery no longer allocates a record's declared length before checking
  that the store holds that many bytes.

### Changed

- The `typed` example, the README, and the crate docs use the `pack-io-2`
  feature (`append_pack`, `Record::unpack`). `Record::decode` (feature
  `pack-io`) documents that a five-byte record can make pack-io 1.0 allocate
  1 GiB.
- `truncate_after` documents that the records appended next reuse the dropped
  records' LSNs.
- The README recommends `OpenPolicy::Strict` for a log that holds durable
  state.

Cost: an open of a segmented log flushes each existing segment once (a no-op
for pages already on disk); a sync visits the open segments' dirty flags.

---

## [1.3.0] - 2026-11-11

Typed records through `pack-io` 2, whose decoder is bounded on hostile
input. The log format, the byte-record API, and the `pack-io` feature are
unchanged.

### Added

- Feature `pack-io-2`: `Wal::append_pack`, `Record::unpack`, and `Record::unpack_with(pack_io2::Config)`, through `pack-io` 2, re-exported as `wal_db::pack_io2`. They read records written with `append_typed`; the tests check that `pack-io` 2 decodes such records to the same values and encodes those values to the same bytes. `unpack` keeps `pack-io` 2's default limits, including at most 128 levels of nested types. `unpack_with` raises them, for example for an old record nested deeper than that. Derived types name the crate: `#[pack_io(crate = "wal_db::pack_io2")]`. Both features can be on at once.

### Security

- `Record::decode` (feature `pack-io`) now documents that `pack-io` 1.0's decoder is not bounded on hostile input: a few crafted bytes can make it allocate hundreds of MiB, and a record's CRC32C catches damage, not a log written by someone else. Use `Record::unpack` for logs from any other source. In 2.0, `pack-io` 2 replaces 1.0 under the original names.

---

## [1.2.0] - 2026-11-10

No third-party crate in a default build, on any platform. The on-disk format
and every checksum are unchanged.

### Changed

- CRC32C is computed in the crate (`src/crc.rs`) instead of by the `crc32c`
  crate, which is gone from `[dependencies]`. The CPU is asked at run time:
  the SSE4.2 `crc32` instruction on x86_64 or the ARMv8 CRC extension on
  aarch64, three streams at a time, and slicing-by-8 tables on other CPUs (the
  design of `page-db`'s and `lsm-db`'s). The values are byte-identical: the
  tests check every path, whole buffers and appends at every split, against
  the published vectors and against the `crc32c` crate (now a dev-dependency
  only) on every length and alignment.
- macOS: the durability call is `File::sync_data`, as on every other platform,
  and `libc` is gone. The standard library issues `fcntl(F_FULLFSYNC)` for
  `sync_data` and `sync_all` on Apple platforms (`os_datasync` in
  `library/std/src/sys/pal/unix/fs.rs`, checked in the 1.85 MSRV's source), so
  1.0 and 1.1's own `F_FULLFSYNC` call made the same call; the barrier is the
  same.
- `error-forge` 1.1, which brings in no third-party crate. A default build's
  `cargo tree -e normal` is `wal-db`, `error-forge`, and `error-forge-derive`.
- `unsafe` code: the CRC instructions in `src/crc.rs` (module `hw`, each block
  commented), called only after the CPU said it has them. The `libc` call was
  the only other `unsafe` block.

Measured on the release machine (Windows, x86_64), alternating 1.1 and 1.2 in
one job, three rounds: `append/single/memstore` 96, 113, 97 ns against 97,
131, 96 ns, and `recovery/replay/10k` 91, 93, 110 ms against 101, 95, 97 ms,
equal within noise; the rest of the suite (fsync-bound on this machine)
unchanged within noise.

---

## [1.1.1] - 2026-11-05

Durability fixes. No API or on-disk format change.

### Fixed

- **A torn `head` marker could cost a whole segmented log.** The marker was
  rewritten in place, so a crash during `truncate_before` could leave it empty.
  The head then fell back to 0, below the segments already dropped, and a default
  open cut the log to nothing and deleted every segment. The marker is now written
  to `head.tmp`, flushed, renamed over `head`, and the directory is flushed.
- **New files were not durable until their directory was.** On Unix, flushing a
  file does not make its name durable, so a power loss could lose a synced
  segment. `sync` now flushes the directory after a segment file is created or
  removed, and once per open for both store types, covering a new single-file log
  and a new log directory. Removals matter too: a truncated segment that came back
  after a power loss could bring truncated records with it.
- **A failed flush could be followed by a false `Ok`.** After a failed `sync` the
  operating system may have dropped the pages it could not write, so a retried
  flush can succeed without them. Threads waiting on the failed flush also retried
  it themselves. Now every thread gets the error, and every later `sync` covering
  anything not yet durable returns `WalError::Io` until the log is reopened.

### Changed

- **Behaviour after a failed flush:** code that retried `sync` after an error and
  could get `Ok` now keeps getting an error until it reopens the log. The docs have
  always said to treat a failed sync as fatal.

### Notes

- Cost: one directory flush per new or removed segment and per open, inside `sync`,
  never in `append`. The append path pays one atomic store per new segment.
- Windows has no directory flush through the standard library, so that step is a
  no-op there; NTFS commits metadata through its journal. A directory that cannot
  be opened for lack of permission, or a filesystem that does not support the
  flush, is skipped.

---

## [1.1.0] - 2026-10-29

An opt-in strict open, so a consumer can fail closed on damage in the middle of
the log. Additive: the default behaviour, the API from 1.0, and the on-disk format
are unchanged.

### Added

- **`OpenPolicy`** and **`WalConfig::with_open_policy` / `open_policy`.** What
  opening a log does when its scan stops at a damaged or incomplete record.
  `OpenPolicy::TruncateTail` (the default) cuts everything from that record on,
  as every 1.0 release does. `OpenPolicy::Strict` cuts it only when nothing
  after it is an intact record: if an intact record follows the damage, or the
  store cannot read back bytes it reports holding (a missing segment file), the
  open fails with `WalError::Corruption` at the damaged record's offset and the
  store is not modified. It also refuses an intact record whose length is above
  the configured `max_record_size` (a log written with a larger limit) instead
  of cutting it as a torn tail. A damaged or incomplete final record (a torn
  tail) is still cut. `OpenPolicy` is `#[non_exhaustive]` and is in the prelude.
- **`Wal::truncated_on_open`.** How many bytes the open scan cut from the end of
  the log; zero when it opened clean.
- Tests: `tests/strict_open.rs` (torn tail cut under both policies, mid-log
  damage in the payload, length, and checksum fields refused under strict with
  the file unchanged, the default still cutting, segmented logs including a
  missing segments and a lost head marker after prefix compaction, a record
  above a lowered `max_record_size`, and property tests over random truncation
  points and random single-byte damage). The fuzz target also opens under the
  strict policy.
- Benchmark `recovery/strict_torn_tail` (64 KiB, 1 MiB, and 16 MiB torn tails of
  random bytes under each policy); numbers in `docs/BENCHMARKS.md`.

### Notes

- Strict open checks every byte offset after the damage as a possible record
  start, because damage to a length field leaves the next record's position
  unknown. Candidates longer than the 64 KiB read window are checked from prefix
  checksums, so one candidate's cost does not grow with its length. There is no
  cost on a log that opens clean.
- Strict open cannot tell damage from a crash that left a later record complete
  behind an incomplete earlier one (several appends in flight at once). It is
  exact for a log written one record at a time, each made durable before the
  next; otherwise such a crash makes it refuse, and reopening with the default
  policy cuts as before.
- `Wal::sync` documents that a failed sync is not remembered: a later sync can
  return `Ok` without the earlier data being durable, so reopen after a failure.

---

## [1.0.0] - 2026-06-05

First stable release. The public API is now frozen until 2.0, and the on-disk
format is frozen for the 1.x line.

There are no functional changes since 0.9.1 — 1.0.0 is the stability commitment to
the surface built across the 0.x series:

- Lock-free multi-writer append, with the byte-offset LSN model.
- Group commit — concurrent syncs coalesce into one fsync.
- Platform-correct durability (`fdatasync` / `FlushFileBuffers` / `F_FULLFSYNC`).
- CRC32C torn-write detection and self-healing recovery, with selectable recovery
  policies.
- Segment rotation, LSN seeking (`iter_from`), and suffix and prefix compaction
  (`truncate_after` / `truncate_before`).
- Optional typed records via `pack-io`, and a pluggable `WalStore` backend.

Hardened with a continuous fuzz harness, loom model checks, adversarial-input and
fault-injection tests, and property tests; benchmarked against a hand-rolled WAL.

### Stability

- **API:** frozen until 2.0. `WalError` and `RecoveryPolicy` are
  `#[non_exhaustive]` and `WalConfig` is a builder, so the surface can still grow
  additively within 1.x.
- **On-disk format:** record framing and segment layout are frozen for 1.x; see
  `docs/ON_DISK_FORMAT.md`.

---

## [0.9.1] - 2026-06-05

Release-candidate hardening of the 0.9.0 prefix-compaction feature, ahead of 1.0.

### Fixed

- **The segmented `head` marker is now checksummed** (`[head: u64][crc32c: u32]`).
  A torn write of the marker itself — a crash partway through writing it — is now
  detected on open and ignored, so recovery falls back to reading the whole log
  instead of trusting a corrupt head and possibly skipping live records. The
  fallback is always safe: a dropped prefix the marker can no longer vouch for is
  re-read, never lost.
- Documentation accuracy: `truncate_before`'s returned head is the **exact**
  checkpoint LSN — reading resumes precisely there — while *reclamation* is
  segment-granular. The earlier wording ("the head may sit at the start of the
  segment") was corrected in the API reference, the rustdoc, and
  `docs/ON_DISK_FORMAT.md`.

### Added

- A property test that soaks `truncate_before` across random record sets, segment
  sizes, and truncation points, asserting every record from the checkpoint on
  reads back intact after a reopen; and a torn-head-marker test proving recovery
  falls back to the full log without data loss.

### Notes

- **On-disk:** the `head` marker grew from 8 to 12 bytes (the trailing CRC32C).
  It is brand new in 0.9.0 and not part of the frozen record/segment format; an
  older 8-byte marker is simply ignored on open (safe — the log recovers in full).

---

## [0.9.0] - 2026-06-05

Prefix compaction — the complement to suffix truncation — so a consumer can
reclaim old records after a checkpoint. Additive; no breaking changes.

### Added

- **`Wal::truncate_before(lsn)`** — drop the records before `lsn` and return the
  new head LSN. On a segmented log it deletes whole leading segment files and
  records the new head durably (so a crash recovers from the right boundary);
  surviving records keep their LSNs. A single-file log cannot reclaim a prefix
  without moving the surviving bytes, so it is left unchanged.
- **`WalStore::head`** and **`WalStore::truncate_before`** — additive trait
  methods with defaults (`head` reports the lowest present offset, `0` by
  default; `truncate_before` is a no-op by default), so existing backends are
  unaffected.

### Changed

- Recovery and iteration now resume from a log's **head** — the lowest surviving
  offset — instead of always 0, so a prefix-compacted log reads back from the
  right record boundary. For single-file and never-compacted logs the head stays
  0 and behaviour is unchanged.

### Notes

- **On-disk:** after a prefix truncation, a segmented log's directory holds an
  optional `head` file — 8 little-endian bytes giving the first surviving record's
  offset. It is absent until the first `truncate_before`. See
  `docs/ON_DISK_FORMAT.md`.

---

## [0.8.0] - 2026-06-05

A documentation-accuracy, examples, and edge-coverage pass — the polish before
consumer integration. No public API change.

### Added

- `examples/checkpoint.rs` — replay from a checkpoint with `iter_from`, then
  truncate the log back to it with `truncate_after`.
- `tests/edge.rs` — boundary and edge coverage: a record exactly at the size
  limit is accepted and one byte over is rejected, a maximum-size record
  round-trips through recovery, a thousand empty records, alternating empty and
  full records, the on-disk image is byte-for-byte deterministic, and `len` /
  `is_empty` track the log exactly.

### Fixed

- Documentation accuracy: the install snippets in `README.md` and `docs/API.md`,
  and the `docs/API.md` status header (which still read "0.2 foundation"), now
  reflect the current version and the frozen API. The API reference's tier tables
  list the segment and recovery-policy surface that shipped after they were
  written.

### Notes

- An audit of the codebase confirmed the hot path and integrity guarantees are at
  the level the design allows: a ~4 ns lock-free LSN reservation, a syscall-bound
  (not lock-bound) file append, a conservative durable watermark that never
  over-reports (loom-verified), bounded-allocation recovery (fuzz-verified), a
  per-record CRC32C, and a byte-deterministic on-disk format. No issues were
  found that warranted a code change.

---

## [0.7.0] - 2026-06-05

Hardening, and the API freeze. Adversarial recovery inputs and injected I/O
failures join the fuzz harness and loom model checks, and the public surface is
now stable for the 1.x line. No public API change.

### Added

- `tests/hostile.rs` — named adversarial recovery cases: a garbage prefix, an
  implausible length (rejected before any allocation), all-zeros, a garbage tail
  after valid records, a corrupt middle record, and truncation mid-header and
  mid-payload. Each asserts recovery reads all-and-only the intact records and
  never trusts an unverified length or checksum.
- `tests/faults.rs` — injected I/O failures through the `WalStore` seam: a
  disk-full append surfaces the error and leaves the earlier records intact, a
  failed write fail-stops the log so a later sync reports the truncation rather
  than a false durability, and an fsync failure is always reported.

### Changed

- **API frozen.** The public surface will not change in a breaking way before
  2.0. `WalError` and `RecoveryPolicy` are `#[non_exhaustive]`, `WalConfig` is a
  builder, and `WalStore`'s one non-required method has a default, so the surface
  can still grow additively.

### Notes

- Cross-platform durability is re-verified by the cross-process durability test in
  the CI matrix on Linux, macOS, and Windows. The macOS "kernel reports success
  but the device did not flush" bug is avoided structurally by using
  `fcntl(F_FULLFSYNC)`.

---

## [0.6.0] - 2026-06-05

The optimization pass — measurement-driven, with an honest benchmark suite. No
public API change.

### Added

- `benches/compare.rs` — a head-to-head against a hand-rolled inline WAL
  (`Mutex<File>` + fsync per commit). wal-db's group commit is **~1.9× faster**
  for eight concurrent durable committers, from coalescing fsyncs and never taking
  a global lock on the write path.
- A `reservation/fetch_add` microbenchmark (the LSN-allocation primitive, ~4 ns)
  and a file-backed multi-writer append benchmark.
- `docs/BENCHMARKS.md` records the full 0.6 baseline, the comparison, and the
  measurement findings.

### Changed

- The recovery scan no longer allocates a buffer per record — it reuses one —
  cutting recovery-replay time by ~12%.

### Performance notes

- The LSN reservation is a single atomic at **~4 ns**.
- A file-backed append is **syscall-bound** (the `pwrite` the page-cache
  durability contract requires), not lock-bound. The commit-watermark mutex is
  negligible against it, so the append data plane stays lock-free and the
  watermark keeps its short, correct, loom-verified lock — the planned lock-free
  watermark rewrite was deliberately **not** done, because the measurement shows
  it would not move the number and would risk the integrity guarantees.
- O_DIRECT was evaluated and **not** implemented: it requires aligning every
  buffer, offset, and size — which a variable-size record stream violates — and
  does not reduce the per-append syscall or the fsync, so it offers no clear
  benefit for this workload.

---

## [0.5.0] - 2026-06-05

Feature complete. LSN seeking and compaction truncation round out what a storage
engine needs from a WAL, with a recorded benchmark suite. The feature set is now
frozen; remaining milestones are optimization and hardening.

### Added

- **`Wal::iter_from(lsn)`** — replay from any LSN. Because an LSN is a byte
  offset, the seek is O(1): iteration starts at the LSN instead of scanning from
  the beginning.
- **`Wal::truncate_after(lsn)`** — drop every record after the one at `lsn`,
  keeping the log up to and including it, for compaction. The truncation is made
  durable before returning, and works across single-file and segmented logs.
- A `recovery/replay` benchmark, and **`docs/BENCHMARKS.md`** recording baseline
  numbers for the append, commit, group-commit, and recovery paths.

### Changed

- CI now runs `clippy`, `test`, and `doc` on **both** the default and
  `--all-features` configurations (previously only `--all-features`).
- Feature freeze declared. No async wrapper is shipped — the core stays
  synchronous and runtime-agnostic by design; the docs show the one-line
  `spawn_blocking` pattern for async callers.

### Fixed

- `cargo doc` on the default feature set: the always-present `WalError::Encoding`
  variant linked to the `pack-io`-only `Wal::append_typed` / `Record::decode`,
  which broke the doc build without the feature. The links are now plain code
  spans.
- CI fuzz job: pinned the fuzz build to `x86_64-unknown-linux-gnu`. The prebuilt
  `cargo-fuzz` is a musl-static binary and otherwise defaulted the fuzz target to
  musl, where AddressSanitizer cannot link against the statically linked libc.

---

## [0.4.0] - 2026-06-05

Recovery hardening and optional typed records. A continuous fuzz harness proves
the recovery path never panics or over-allocates on arbitrary bytes; a
skip-bad-records policy enables forensic partial recovery; and the `pack-io`
feature lets records be typed values rather than raw bytes. Additive — the
default byte-record API is unchanged.

### Added

- **`pack-io` feature** — typed records. `Wal::append_typed` serialises any
  `pack_io::Serialize` value into a record, and `Record::decode` reads it back as
  a `pack_io::Deserialize` type. The derives are re-exported as `wal_db::pack_io`,
  so consumers need not add the dependency. Off by default; the byte-record API is
  unchanged when it is off.
- **`RecoveryPolicy`** — `StopAtFirstError` (default) or `SkipBadRecords`, set via
  `WalConfig::with_recovery_policy`. `SkipBadRecords` surfaces each damaged record
  as an error and then resumes at the next one, for forensic or partial recovery
  of mid-log corruption. `Wal::open` still truncates a torn tail regardless, to
  keep the append boundary clean.
- **`WalError::Encoding`** — a typed record failed to encode or decode (additive,
  via `#[non_exhaustive]`).
- **Recovery fuzz harness** (`fuzz/`, `cargo-fuzz`) — arbitrary bytes fed to the
  recovery path never panic, over-allocate, or read past the input. Run with
  `cargo +nightly fuzz run recover`.
- `examples/concurrent.rs` (multi-writer group commit) and `examples/typed.rs`
  (typed records).

### Changed

- CI now runs the `loom` job for real (it previously swallowed failures while no
  loom tests existed) and adds a continuous fuzz job.

---

## [0.3.1] - 2026-06-05

Segment rotation. The log can now be striped across bounded, fixed-size segment
files instead of one growing file, which keeps recovery time bounded and lets old
segments be archived or pruned. Additive and non-breaking: single-file logs are
unchanged, and records, LSNs, and the four-call API are identical.

### Added

- **`SegmentedStore`** — a `WalStore` that maps the log's continuous byte space
  onto fixed-size segment files in a directory. A write or read crossing a
  boundary is split across files, so records span segments freely (the
  PostgreSQL scheme). Segments are created lazily, and `sync` flushes only the
  segments with unwritten changes.
- **`Wal::open_segmented`** and **`Wal::open_segmented_with`** — open a log over a
  directory of segment files.
- `docs/ON_DISK_FORMAT.md` now specifies the segment-file naming and directory
  layout, **frozen for the 1.x line**.

---

## [0.3.0] - 2026-06-05

The concurrency core: lock-free multi-writer append, group commit, and a record
format frozen for the 1.x line. Built for many writers under an `Arc`, with the
durability and torn-write recovery from 0.2 underneath. Segment rotation follows
in 0.3.1.

### Added

- **Lock-free multi-writer append.** Each `append` reserves its byte range with a
  single atomic step and writes its record without a global lock, concurrently
  with other writers. Steady-state framing is allocation-free (a reused
  thread-local buffer).
- **Group commit.** Concurrent `sync` calls coalesce into a single fsync. A short
  mutex+condvar coordinator tracks the contiguous-written watermark and elects one
  fsync leader; the expensive work runs outside the lock.
- `Wal::append_and_sync` — append plus a group-commit-aware sync in one call.
- **Fail-stop data integrity.** A failed record write poisons the log from that
  offset on: recovery stops at the gap, and syncs covering it return
  `WalError::Corruption` rather than silently dropping data.
- `MemStore::from_bytes` — preload an in-memory store with an existing log image.
- `docs/ON_DISK_FORMAT.md` — the normative record-format specification, with the
  exact CRC32C parameters and the recovery algorithm.
- `tests/loom_wal.rs` — model-checked concurrency: the lock-free reservation
  (no overlap, no reorder, no loss) and group commit (at most one fsync per
  syncer, every record durable), verified under `loom`.
- Throughput benchmarks for single- and multi-writer append and for group-commit
  commit rate.

### Changed

- **Breaking — LSNs are byte offsets.** `Lsn` is now a record's byte position in
  the log: monotonic and unique, but no longer consecutive. The first record is
  `0`; the next sits at its end. This is what makes the append path lock-free and
  reorder-free. Code that assumed dense `0, 1, 2, …` LSNs must adjust.
- **Breaking — `WalStore` trait.** Methods now take `&self` (the multi-writer path
  writes concurrently), `append(&mut self, bytes)` became
  `write_at(&self, offset, bytes)`, and the trait requires `Send + Sync`.
- **Breaking — `Wal::len` and `Wal::is_empty`** return `u64` and `bool` directly
  (a single atomic load) instead of `Result`.
- **Breaking — on-disk record format.** The header is now 8 bytes (CRC32C + length)
  instead of 16; the redundant stored LSN is gone, since a record's LSN is its
  offset. Logs written by 0.2 are not readable by 0.3. **This format is frozen for
  the 1.x line.**
- The single-writer append path is faster: the 0.2 internal mutex is gone.

### Notes

- Segment rotation moved to 0.3.1 (recorded in the roadmap). The byte-offset LSN
  design here is forward-compatible with it. The record format is frozen; the
  multi-file segment layout finalizes in 0.3.1.

---

## [0.2.0] - 2026-06-05

The foundation release: a working single-writer write-ahead log with
platform-correct durability and torn-write recovery. The four-call API is in
place and stable; the lock-free multi-writer path, group commit, and the frozen
on-disk format follow in 0.3.

### Added

- `Wal` — the log. The Tier-1 entry points `Wal::open`, `Wal::append`,
  `Wal::sync`, and `Wal::iter` cover the common case in four calls. `Wal` is
  generic over its backend (`Wal<S = FileStore>`), so the plain name is the
  file-backed log and custom backends plug in through `Wal::with_store`.
- `WalStore` — the backend trait: `append`, `read_at`, `truncate`, `sync`,
  `len`. The seam for swapping where a log is kept.
- `FileStore` — the default file backend, using positioned I/O so recovery reads
  never disturb the append position.
- `MemStore` — an in-memory backend for tests, examples, and benchmarking the
  framing path in isolation.
- `WalConfig` — a builder for tunables, starting with `max_record_size`.
- `Lsn` — a dense, monotonic log sequence number, returned by `append`.
- `Record` — a recovered record (its `Lsn` and payload), yielded by iteration.
- `WalIter` — the recovery iterator. It snapshots the log length on creation,
  yields each record in order, and surfaces a corrupt record once before
  stopping.
- `WalError` — the domain error type, implementing `error_forge::ForgeError`
  and preserving the underlying `io::Error` through `Error::source`.
- `prelude` — the common imports for the four-call API.
- Per-record CRC32C (Castagnoli) checksums for torn-write detection, using the
  hardware CRC instruction on x86-64 and aarch64.
- Platform-correct durability: `fdatasync` on Linux, `FlushFileBuffers` on
  Windows, and `fcntl(F_FULLFSYNC)` on macOS — the last because macOS's `fsync`
  does not flush the drive's write cache.
- Recovery that truncates a torn tail on open: the log scans on `open`, stops at
  the first incomplete or failed-checksum record, and trims it so the next
  append lands on a clean boundary with no sequence-number gap.
- Bounded-allocation recovery: an on-disk length prefix is validated against
  `max_record_size` before any payload bytes are read, so a corrupt or hostile
  log cannot force a wild allocation.
- `examples/basic.rs` and `examples/recovery.rs` — runnable demonstrations of
  the four-call API and torn-write recovery.
- `benches/wal_bench.rs` — criterion baselines for the append and append-and-sync
  paths.
- Integration tests for the single-writer round-trip, cross-process durability,
  and a property test proving recovery returns all-and-only complete records
  after truncation at any byte offset.

### Changed

- The crate is now standard-library only. The scaffold's `no_std` posture was
  removed: a file-backed, fsync-driven log is inherently a `std` component, and
  the mandated `error-forge` dependency is itself `std`.
- Dropped the scaffold's placeholder `pack-io` optional dependency and the
  `std` / `batching` feature flags. Typed record framing returns as an additive
  `pack-io` feature in 0.4; group-commit tuning in 0.3. The default feature set
  is empty.

### Notes

- **On-disk format is unstable across 0.x.** It is documented and frozen for the
  1.x line in 0.3, alongside `docs/ON_DISK_FORMAT.md`. Logs written by 0.2 are
  not guaranteed readable by later 0.x releases.

---

## [0.1.0] - 2026-05-29

Initial scaffold and repository bootstrap. No WAL logic yet — this release establishes the structure, tooling, and quality gates the implementation will be built on.

### Added

- `Cargo.toml` with full crate metadata, Rust 2024 edition, MSRV 1.85, dual `Apache-2.0 OR MIT` license, `docs.rs` configuration, perf-tuned release profile.
- Feature flags: `std` (default), `batching`, `pack-io` (optional record framing).
- Dev-dependencies for the test stack: `criterion`, `proptest`, `tempfile`, and `loom` under `cfg(loom)`.
- `README.md` — overview, the "why a shared WAL primitive" positioning, Tier-1 quick start, group-commit example, cross-platform durability notes.
- `docs/API.md` reference skeleton.
- `REPS.md` compliance baseline at the repository root.
- `.github/workflows/ci.yml` — Linux/macOS/Windows CI matrix on stable and MSRV.
- `deny.toml` — cargo-deny license / advisory / source policy.
- `.gitattributes` normalising line endings and excluding development paths from archives.

[Unreleased]: https://github.com/jamesgober/wal-db/compare/v1.10.0...HEAD
[1.10.0]: https://github.com/jamesgober/wal-db/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/jamesgober/wal-db/compare/v1.8.2...v1.9.0
[1.8.2]: https://github.com/jamesgober/wal-db/compare/v1.8.1...v1.8.2
[1.8.1]: https://github.com/jamesgober/wal-db/compare/v1.8.0...v1.8.1
[1.8.0]: https://github.com/jamesgober/wal-db/compare/v1.7.0...v1.8.0
[1.7.0]: https://github.com/jamesgober/wal-db/compare/v1.6.2...v1.7.0
[1.6.2]: https://github.com/jamesgober/wal-db/compare/v1.6.1...v1.6.2
[1.6.1]: https://github.com/jamesgober/wal-db/compare/v1.6.0...v1.6.1
[1.6.0]: https://github.com/jamesgober/wal-db/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/jamesgober/wal-db/compare/v1.4.2...v1.5.0
[1.4.2]: https://github.com/jamesgober/wal-db/compare/v1.4.1...v1.4.2
[1.4.1]: https://github.com/jamesgober/wal-db/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/jamesgober/wal-db/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/jamesgober/wal-db/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/jamesgober/wal-db/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/jamesgober/wal-db/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/jamesgober/wal-db/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/jamesgober/wal-db/compare/v0.9.1...v1.0.0
[0.9.1]: https://github.com/jamesgober/wal-db/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/jamesgober/wal-db/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/jamesgober/wal-db/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jamesgober/wal-db/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/jamesgober/wal-db/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jamesgober/wal-db/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jamesgober/wal-db/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/jamesgober/wal-db/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/jamesgober/wal-db/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jamesgober/wal-db/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/wal-db/releases/tag/v0.1.0
