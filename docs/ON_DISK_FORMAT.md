<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>wal-db</b><br>
    <sub><sup>ON-DISK FORMAT</sup></sub>
</h1>

<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>ON-DISK FORMAT</span>
    </sup>
</div>

<br>

> Normative specification of the bytes `wal-db` writes. The **record format** in
> this document is **frozen for the 1.x line** as of `0.3.0`: a record written by
> any `>= 0.3.0`, `< 2.0.0` release reads back identically on any other. The
> **segment layout** below is frozen as of `0.3.1`.

## Status and stability

| Element | Stability |
|---------|-----------|
| Record framing | Frozen for 1.x as of 0.3.0 |
| Segment-file naming / directory layout | Frozen for 1.x as of 0.3.1 |

A change to the frozen record format would be a breaking change requiring a major
version and a documented migration. Additive, backward-compatible changes (a new
optional trailing section that older readers can ignore) may appear in a minor
version.

## Conventions

- All multi-byte integers are **little-endian**, independent of host byte order.
- Offsets and lengths are in **bytes**.
- The notation `u32`/`u64` denotes unsigned little-endian integers of that width.

## Log structure

A log is a bare sequence of records, back to back, in one continuous byte
address space starting at offset 0. There is no file header. A record's **log
sequence number (LSN) is the byte offset at which it begins**; the first record
has LSN 0.

```text
offset 0      LSN_1          LSN_2                    end
  |  record 1  |   record 2   |   record 3   | ... |
```

That address space may live in a single file or be striped across segment files
(see [Segments](#segments) below); either way the bytes and the offsets are
identical. The record format does not depend on which storage is used.

## Record layout

Each record is an 8-byte header followed by its payload:

```text
        +--------------------+--------------------+----------------------+
 field  | crc32c             | length             | payload              |
 type   | u32 (LE)           | u32 (LE)           | length bytes         |
 offset | +0                 | +4                 | +8                   |
        +--------------------+--------------------+----------------------+
```

| Field | Type | Offset | Meaning |
|-------|------|--------|---------|
| `crc32c` | `u32` | 0 | Checksum of `length` and `payload` (every byte from offset +4 to the end of the payload). |
| `length` | `u32` | 4 | Payload length in bytes. Must not exceed the reader's configured maximum record size. |
| `payload` | bytes | 8 | The caller's record bytes, exactly `length` of them. |

A record's total on-disk size is `8 + length` bytes. The next record begins
immediately after, so a record at offset `L` with payload length `n` is followed
by a record at offset `L + 8 + n`.

There is no sequence-number field: a record's LSN is its offset, which the reader
already knows while scanning, so storing it again would only waste space.

## Checksum

The checksum is **CRC32C** (Castagnoli), the standard storage checksum, computed
with these parameters:

| Parameter | Value |
|-----------|-------|
| Width | 32 bits |
| Polynomial | `0x1EDC6F41` |
| Initial value | `0xFFFFFFFF` |
| Reflect input | yes |
| Reflect output | yes |
| Final XOR | `0xFFFFFFFF` |
| Check value (`"123456789"`) | `0xE3069283` |

This matches the CRC-32C used by iSCSI, SCTP, ext4, and the Rust `crc32c` crate (which computed it until 1.1; since 1.2 the crate computes it itself, with identical values).
On x86-64 and aarch64 it compiles to the hardware CRC instruction.

The checksum covers the `length` field and the `payload`, in that order — every
byte of the record except the 4-byte checksum field itself. Equivalently, it is
`crc32c(length_le_bytes ++ payload)`.

## Writing

To append a record with payload `P`:

1. Reserve a byte range of size `8 + P.len()` at the current end of the log; the
   range's start offset is the record's LSN.
2. Lay out the header: write `P.len()` as the `length` field, compute the CRC32C
   over `length` followed by `P`, and write it as the `crc32c` field.
3. Write the 8-byte header followed by `P` into the reserved range.

Reservations are disjoint, so concurrent writers never overlap. A writer's bytes
reach stable storage only when a subsequent `sync` (the platform durability
barrier) returns.

## Reading and recovery

To read the log, scan forward from offset 0. At each offset `L < end`:

1. Read 8 bytes. If fewer than 8 are available, stop — the log ends in a partial
   header (a torn tail).
2. Parse `crc32c` and `length`. If `length` exceeds the configured maximum record
   size, stop — the length is implausible; treat the remainder as a torn tail.
   **The length is validated before any payload bytes are read, so a corrupt
   length can never drive an unbounded allocation.**
3. Read `length` payload bytes. If fewer are available, stop — a torn tail.
4. Recompute the CRC32C over `length` and the payload and compare it to the stored
   `crc32c`. If they differ, stop — the record is damaged.
5. Otherwise the record is intact: its LSN is `L`, and the next record is at
   `L + 8 + length`.

Recovery returns every record up to the first stop and no partial record. A log
opened for appending truncates anything beyond the last intact record, so the
next append lands on a clean boundary.

Since 1.6 a log opened for appending then writes again, unchanged, the records
it read and cannot show to be on stable storage, and flushes them: the whole
file for a single-file log, and what lies past the `synced` mark for a
segmented one (see below). The bytes on disk are the same before and after.

### Torn writes

A crash partway through an append leaves either too few bytes to form a record
(caught at step 1 or 3) or a payload that no longer matches the checksum (caught
at step 4). In every case recovery stops cleanly at that record and never reports
it as complete.

## Segments

A log may be stored as a single file, or striped across **segment files** in a
directory so each file stays bounded (which keeps recovery time bounded and lets
old, fully superseded files be archived or pruned). The two are equivalent at the
byte level: the continuous address space above is simply split into fixed-size
pieces.

### Directory layout

Each segment is a file named with its **zero-padded 20-digit decimal index** and
the extension `.wal`:

```text
00000000000000000000.wal   segment 0  -> byte range [0,           S)
00000000000000000001.wal   segment 1  -> byte range [S,         2*S)
00000000000000000002.wal   segment 2  -> byte range [2*S,       3*S)
...
```

where `S` is the configured segment size in bytes. Segment `k` holds the
log's bytes `[k*S, (k+1)*S)`. The index is fixed-width so the files sort
lexically into log order, and any file in the directory whose name is not exactly
20 digits followed by `.wal` is ignored.

Since 1.4 the directory also holds a file named `meta` that records `S`, so a
log is never read with the wrong size (every offset would be wrong):

```text
        +--------------------+--------------------+--------------------+
 field  | magic "WALSEGSZ"   | segment size S     | crc32c             |
 type   | 8 bytes            | u64 (LE)           | u32 (LE)           |
 offset | +0                 | +8                 | +16                |
        +--------------------+--------------------+--------------------+
```

`crc32c` covers the first 16 bytes. An open with another size is refused. A log
written before 1.4 has no `meta` file: on its first open the size is checked
against the segment files (every segment but the last is full, so one longer
than `S`, or none of them exactly `S` long, means another size) and then
recorded. Readers before 1.4 ignore the file. It is replaced through
`meta.tmp` and `meta.next`, like the `head` marker below.

### Mapping and spanning

A logical byte at offset `O` lives in segment `O / S` at local offset `O % S`. A
record is **not** aligned to segments and may **span** them: a write or read that
crosses a boundary is split across the two files. Every segment except the last
is exactly `S` bytes; the last is partially filled. There are no gaps and no
padding — the address space is contiguous across files, exactly as in a single
file.

This is the same scheme PostgreSQL uses for its WAL (a continuous record stream
divided into fixed-size segment files).

### Recovery and truncation across segments

Recovery is the same forward scan as above, reading through segment boundaries
transparently. It ends when a read returns short — either a torn record (as
above) or a missing segment file, which marks the end of the log. Suffix
truncation to length `L` shrinks the segment containing `L` to `L % S` bytes and
deletes every segment file with index greater than `L / S`; since 1.4, when `L`
falls exactly on a boundary (`L % S == 0`), the segment `L / S` is deleted
rather than left empty. Since 1.4.1 that segment is emptied and flushed before
it is deleted, and the later segments are deleted first, highest index first.
A power loss can therefore leave segment `L / S` present and empty. An empty
last segment is the end of the log, as it was before 1.4, and the next record
is written into it.

Since 1.4 an open flushes every existing segment before recovery reads it (a
process that stopped without syncing may have left bytes only in the page
cache), and a sync flushes every segment written since its last flush. Since
1.6 an open also writes again what lies past the `synced` mark before it
flushes, for the pages a failed flush left clean in the cache.

### Prefix truncation and the `head` marker

A segmented log can also drop its **prefix** — reclaim old, already-applied
records — by deleting whole leading segment files. Because records span segments,
the lowest surviving segment may begin in the middle of a record, so recovery
cannot infer where the first complete record starts. The directory therefore
holds an optional file named `head`, a 12-byte checksummed marker:

```text
        +--------------------+--------------------+
 field  | head offset        | crc32c             |
 type   | u64 (LE)           | u32 (LE)           |
 offset | +0                 | +8                 |
        +--------------------+--------------------+
```

The `head offset` is the byte offset of the first surviving record — a real
record boundary — and `crc32c` is the CRC32C of those 8 bytes. The marker is
written and flushed *before* any segment is deleted, so a crash mid-truncation
still recovers from the correct boundary. It is absent until the first prefix
truncation; when absent, the head is 0.

A writer replaces the marker atomically: it writes `head.tmp`, flushes it,
renames it to `head.next` (removing a `head.next` left by an earlier write
first, so the name is free), renames that over `head`, and flushes the
directory where the platform allows, or else the marker under its new name. A
crash leaves the old marker or the new one, and possibly a stale `head.tmp` or
`head.next`.

Where a rename over a file is two steps (NTFS and FAT remove the old file
first), a crash between them leaves no `head` and the new marker whole as
`head.next`. An open that finds `head.next`, no `head` and no `head.tmp` renames
it to `head` first; with `head` present it leaves `head.next` alone, since the
write that made it did not return. A writer does the same before it creates
`head.tmp`, so it never leaves `head.tmp`, `head.next` and no `head` together.
That state comes from an older version run on the log after such a crash: it
ignores `head.next`, writes a newer marker through `head.tmp` straight over
`head`, and a crash there leaves the newer marker in `head.tmp`. `head.next` is
then stale and is not taken: the open goes on as below, as the older version
would. The same holds for `meta`, `meta.tmp` and `meta.next`. (Since
1.10. Before, the marker was renamed from `head.tmp` straight over `head`, and
that crash left `head.tmp` whole and no `head`; the open below then refused a
log that had had a prefix dropped. Renaming `head.tmp` to `head` opens it.)

The marker is the head even when the segment files end before it. Dropping a
prefix flushes the marker, not the records at and after the new head, so a
power loss can take those records and leave the files shorter than the head,
or leave no segment file at all. The log is then empty and starts at its head:
its length is the head offset and the next record is written there. Whatever
the files hold below the head is never read. (Before 1.4.2 an open moved the
head back to where the files ended, and the records written after that got
offsets below the marker, which the next open did not read.)

On open, a marker that is missing, short, or whose checksum does not match is
treated as absent. While segment 0 still exists the head falls back to 0 and
recovery reads the whole log, which never skips a live record. Once a prefix has
been dropped (the lowest segment is above 0), an unreadable marker leaves no
safe place to start, so since 1.4 the open is refused with `Corruption` and
nothing is deleted. Since 1.10 that error's `corrupt_reason()` is
`HeadMarkerMissing`. (Before 1.4 the default open read from 0, found nothing,
and cut the whole log.) A reader that does not understand the `head` file
ignores it entirely (it is not a `.wal` segment), which is correct only for logs
that never had a prefix dropped.

### The `synced` mark

Since 1.6 the directory may hold a file named `synced`: 12 bytes, laid out like
the `head` marker, an offset as a `u64` (LE) followed by the CRC32C of those 8
bytes. Every byte of the log below that offset is on stable storage. It is a
lower bound, not the end of the log: records past it may be durable too.

It is there for the open. What an open reads comes through the operating
system's cache, and a record can be in the cache without being on the disk:
appended by a process that stopped before it synced, or left by a flush that
failed, after which the system may mark the pages clean and keep serving them.
A flush has nothing to write for such pages. So the open writes again every
record from the mark (or from the head, if that is higher) to the end of the
log, unchanged, flushes, and then sets the mark to the end of the log. Without a
mark, or with one that is short or fails its checksum, the whole log is written
again.

A writer moves the mark up after a successful sync, each time another 8 MiB of
the log is durable, and brings it down, flushed, before it cuts the log below
it (suffix truncation, or the cut of a damaged tail at open). The file is
written in place and flushed, not renamed into place: a lowered mark has to be
on the disk before the cut, and a rename is not durable on every platform when
it returns. A write of the mark torn by a power loss fails the checksum and
reads as no mark.

A reader before 1.6 ignores the file. A writer before 1.6 does not maintain it:
appending with one leaves the mark low, which is safe, but cutting the log below
the mark with one leaves it too high until the next open by 1.6 or later. Do not
go back to an older version for writing and then forward again without that in
mind. A single-file log has no mark and is written again in full at every open.

### The exact mark (since 1.9, opt-in)

A log opened with `OpenPolicy::CutUnsynced` moves the mark at every sync, before
that sync returns, and writes it as 24 bytes at the start of the `synced` file:

```text
        +--------------------+--------------------+--------------------+--------------------+
 field  | 1                  | crc32c of it       | offset             | crc32c of it       |
 type   | u64 (LE)           | u32 (LE)           | u64 (LE)           | u32 (LE)           |
 offset | +0                 | +8                 | +12                | +20                |
        +--------------------+--------------------+--------------------+--------------------+
```

It says that every byte below `offset` is on stable storage **and that no record
at or past it was acknowledged**. The 24 bytes are written as one piece and flushed.
If either checksum does not match, there is no mark. The rest of the file is zeros,
up to 4096 bytes, and carries nothing: it is there because a flush of a very small
file takes about twice as long on NTFS. Nothing else on disk changes: records, segments and the other files are
byte for byte what they are under the other policies, and so is `synced` itself
unless this policy wrote it.

The first 12 bytes are a mark of 1 to a build from 1.6 to 1.8, which reads no
further. That is true, and it is never where a log ends, since the shortest
record takes 8 bytes. So such a build finds its mark out of date at every open
and writes the end of the log over the first 12 bytes, flushed, before it appends
anything. The second 12 bytes then mean nothing: a first mark other than 1 is an
ordinary `synced` mark, a lower bound. That is how a log that was opened by an
older build, or under another policy, is told from one that was not.

What follows from it:

- **Going back** to 1.6, 1.7 or 1.8 works. The first open by such a build writes
  the whole log to the disk again, once, since a mark of 1 covers nothing.
- The first open under `CutUnsynced` after that treats the log as `Strict` does,
  and writes an exact mark.
- **A build before 1.6 must not open such a log.** It ignores the file, so it
  would leave an exact mark in place behind records it acknowledged, and a later
  open under `CutUnsynced` could cut them.
- **Copying the files of a log in use: copy `synced` last.** Copied before the
  segments, it lies behind records in them that were acknowledged.

### Secure delete (since 1.5)

With secure delete on, every byte a truncation drops is overwritten with zeros
and flushed before it is freed. A prefix drop writes the `head` marker first,
then zeros the start of the segment that holds the new head (from the lowest
offset not yet zeroed up to the head), then zeros and deletes each segment
below it. A suffix truncation zeros the segments it deletes and the part of
the segment it shortens, before the deletion or the shrink.

When a prefix drop zeros the start of segment 0, it writes 8 bytes at offset
0: `FF 57 49 50 45 44 FF FF` (`0xFF`, `WIPED`, `0xFF 0xFF`). The rest of the
dropped range stays zeros. An open that finds no readable `head` marker while
segment 0 starts with these bytes refuses with `Corruption`, as it does when
the lowest segment is above 0: the records at 0 were dropped, and reading the
log from 0 would find nothing and cut it. A suffix truncation never writes the
mark: a log cut back to 0 is empty, which recovery finds from the zeros.
Readers before 1.5 never see the mark on a log whose marker is intact, since
they start at the head.

<hr>
<br>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
