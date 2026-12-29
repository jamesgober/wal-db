//! The crate error type.
//!
//! Every fallible operation in `wal-db` returns [`Result<T>`], whose error is
//! [`WalError`]. The type integrates with the portfolio's `error-forge`
//! framework — it implements [`error_forge::ForgeError`], so callers get the
//! stable `kind` / `is_fatal` metadata other crates rely on — while still
//! exposing the underlying [`std::io::Error`] through [`std::error::Error::source`]
//! for code that needs to inspect the OS error kind directly.

use std::{fmt, io};

use error_forge::ForgeError;

/// A specialised [`Result`](std::result::Result) for log operations.
///
/// Defaults its error to [`WalError`], so most signatures read `Result<T>`.
pub type Result<T, E = WalError> = std::result::Result<T, E>;

/// Everything that can go wrong while appending to, syncing, or recovering a log.
///
/// The type is [`#[non_exhaustive]`](https://doc.rust-lang.org/reference/attributes/type_system.html#the-non_exhaustive-attribute):
/// future versions may add variants without a major bump, so a `match` over it
/// must include a wildcard arm.
#[non_exhaustive]
#[derive(Debug)]
pub enum WalError {
    /// An underlying I/O operation failed.
    ///
    /// `context` names the operation that was attempted (for example
    /// `"open log file"` or `"flush to stable storage"`) so the message is
    /// actionable without a backtrace. The original [`io::Error`] is preserved
    /// as the [`source`](std::error::Error::source); inspect it when the OS
    /// error kind (disk full, permission denied, interrupted) drives recovery.
    Io {
        /// What the log was trying to do when the I/O error occurred.
        context: &'static str,
        /// The underlying operating-system error.
        source: io::Error,
    },

    /// An append was rejected because the record is larger than the configured
    /// limit.
    ///
    /// Records are bounded by [`WalConfig::max_record_size`](crate::WalConfig::max_record_size)
    /// so that a single oversized — or maliciously crafted — record cannot force
    /// an unbounded allocation on the recovery path. The append makes no change
    /// to the log; the caller may split the payload or raise the limit.
    RecordTooLarge {
        /// The length of the rejected record, in bytes.
        len: usize,
        /// The configured maximum record size, in bytes.
        max: u32,
    },

    /// Recovery reached a record that is not intact.
    ///
    /// Either the record's checksum did not match its bytes, or its length
    /// prefix is implausible. In an append-only log a damaged record means
    /// everything after it is untrustworthy, so iteration surfaces this once and
    /// then stops. `offset` is the byte position of the record where the break
    /// was detected.
    Corruption {
        /// Byte offset of the record at which recovery stopped.
        offset: u64,
        /// A short, human-readable reason the record was rejected.
        reason: &'static str,
    },

    /// A typed record could not be encoded or decoded.
    ///
    /// Produced only by the typed-record API (the `pack-io` and `pack-io-2`
    /// features): `Wal::append_typed` or `Wal::append_pack` when a value fails
    /// to serialise, or `Record::decode`, `unpack`, or `unpack_with` when a
    /// record's bytes do not deserialise into the requested type.
    /// `detail` carries the underlying codec error's message.
    Encoding {
        /// The underlying serialization error, as text.
        detail: String,
    },

    /// The log is already open with its lock held, by another process or
    /// another handle in this one.
    ///
    /// Produced only by an open that asked for the single-writer lock
    /// ([`WalConfig::with_lock`](crate::WalConfig::with_lock)), before it
    /// reads or changes anything. `path` is the lock file. Retrying succeeds
    /// once the other handle is dropped or its process ends.
    ///
    /// Since 1.8.0.
    Locked {
        /// The lock file another open holds.
        path: std::path::PathBuf,
    },
}

/// The reason text of the open's refusal when a segmented log's first
/// segments were removed and its head marker is missing or damaged. Part of
/// the 1.x behaviour: unchanged since the refusal was added.
pub(crate) const HEAD_MARKER_DROPPED: &str =
    "the log's first segments were dropped and its head marker is missing or damaged";

/// As [`HEAD_MARKER_DROPPED`], when the start of segment 0 was wiped by
/// secure delete instead.
pub(crate) const HEAD_MARKER_WIPED: &str =
    "the log's start was wiped and its head marker is missing or damaged";

/// A named reason for a [`WalError::Corruption`], from
/// [`WalError::corrupt_reason`].
///
/// Only some refusals have a name; more may get one in later versions, so a
/// `match` over this type must include a wildcard arm.
///
/// Since 1.10.0.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CorruptReason {
    /// A segmented log's open found its first records dropped (their
    /// segments removed, or the start of segment 0 wiped by secure delete)
    /// and the head marker that says where the log now starts missing or
    /// failing its checksum. The open changed and deleted nothing.
    ///
    /// **What it proves:** the directory holds a segmented log whose first
    /// segments are gone (or whose start was wiped), and where its first
    /// surviving record starts cannot be read from the marker. Removing
    /// segment files by hand gives the same refusal, so it does not prove
    /// that every record past the old head is still there; wal-db itself
    /// removes only segments below the head, so what is left normally holds
    /// every record past it, acknowledged ones included.
    ///
    /// **What it does not prove:** that the log is empty, lost, or safe to
    /// replace. A caller must not take this as permission to recreate or
    /// clear the log: that discards every record in the segments that are
    /// left. Nor does it say the remaining records are intact; the open
    /// stopped before reading them.
    ///
    /// **What to do:** put the marker back. A log written by 1.9 or older
    /// that lost the marker to a crash during a head move on a file system
    /// where a rename over a file is two steps (NTFS, FAT) has the new marker
    /// whole as `head.tmp`; renaming it to `head` opens the log at that
    /// head. From 1.10 that crash leaves `head.next`, which the open puts in
    /// place itself. Otherwise restore the directory from a copy.
    HeadMarkerMissing,
}

impl WalError {
    /// The named reason of a [`WalError::Corruption`], if it has one.
    ///
    /// `None` means "no named reason": the error is another variant, or a
    /// corruption this version gives no name to. It does not mean there is
    /// no corruption. The reason is found from the error's reason text, so
    /// the variant and the text stay what they were before 1.10, and callers
    /// that match on them see no change.
    ///
    /// Since 1.10.0.
    ///
    /// # Examples
    ///
    /// ```
    /// use wal_db::{CorruptReason, SegmentedStore, WalError};
    ///
    /// # let dir = tempfile::tempdir().map_err(WalError::from)?;
    /// match SegmentedStore::open(dir.path(), 1024 * 1024) {
    ///     Ok(_store) => {}
    ///     Err(error) if error.corrupt_reason() == Some(CorruptReason::HeadMarkerMissing) => {
    ///         // Keep the directory as it is, and put the head marker back.
    ///         return Err(error);
    ///     }
    ///     Err(error) => return Err(error),
    /// }
    /// # Ok::<(), WalError>(())
    /// ```
    #[must_use]
    pub fn corrupt_reason(&self) -> Option<CorruptReason> {
        match self {
            WalError::Corruption { reason, .. }
                if *reason == HEAD_MARKER_DROPPED || *reason == HEAD_MARKER_WIPED =>
            {
                Some(CorruptReason::HeadMarkerMissing)
            }
            _ => None,
        }
    }

    /// Wrap an [`io::Error`] with the static context describing the operation.
    pub(crate) fn io(context: &'static str, source: io::Error) -> Self {
        WalError::Io { context, source }
    }

    /// Build a [`WalError::Corruption`] for the record at `offset`.
    pub(crate) fn corruption(offset: u64, reason: &'static str) -> Self {
        WalError::Corruption { offset, reason }
    }

    /// Build a [`WalError::Encoding`] from a codec error's message.
    #[cfg(any(feature = "pack-io", feature = "pack-io-2"))]
    pub(crate) fn encoding(detail: impl core::fmt::Display) -> Self {
        WalError::Encoding {
            detail: detail.to_string(),
        }
    }
}

impl fmt::Display for WalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalError::Io { context, source } => {
                write!(f, "i/o error while {context}: {source}")
            }
            WalError::RecordTooLarge { len, max } => {
                write!(
                    f,
                    "record of {len} bytes exceeds the maximum of {max} bytes"
                )
            }
            WalError::Corruption { offset, reason } => {
                write!(f, "log corruption at byte offset {offset}: {reason}")
            }
            WalError::Encoding { detail } => {
                write!(f, "typed record codec error: {detail}")
            }
            WalError::Locked { path } => {
                write!(f, "the log is already open: {} is held", path.display())
            }
        }
    }
}

impl std::error::Error for WalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WalError::Io { source, .. } => Some(source),
            WalError::RecordTooLarge { .. }
            | WalError::Corruption { .. }
            | WalError::Encoding { .. }
            | WalError::Locked { .. } => None,
        }
    }
}

/// A bare [`io::Error`] converts into [`WalError::Io`] with a generic context.
///
/// Call sites that know what they were doing attach a specific context instead;
/// this exists for the `?` ergonomics of code that does not.
impl From<io::Error> for WalError {
    fn from(source: io::Error) -> Self {
        WalError::Io {
            context: "performing a log i/o operation",
            source,
        }
    }
}

impl ForgeError for WalError {
    fn kind(&self) -> &'static str {
        match self {
            WalError::Io { .. } => "Io",
            WalError::RecordTooLarge { .. } => "RecordTooLarge",
            WalError::Corruption { .. } => "Corruption",
            WalError::Encoding { .. } => "Encoding",
            WalError::Locked { .. } => "Locked",
        }
    }

    fn caption(&self) -> &'static str {
        "write-ahead log error"
    }

    /// Corruption is unrecoverable by retry: the bytes on disk are already
    /// damaged. I/O and size errors are left non-fatal for the caller to judge.
    fn is_fatal(&self) -> bool {
        matches!(self, WalError::Corruption { .. })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_io_error_exposes_source() {
        let inner = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let err = WalError::io("open log file", inner);
        let source = std::error::Error::source(&err).expect("io error has a source");
        let io_source = source
            .downcast_ref::<io::Error>()
            .expect("source downcasts to io::Error");
        assert_eq!(io_source.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn test_record_too_large_has_no_source() {
        let err = WalError::RecordTooLarge {
            len: 4096,
            max: 1024,
        };
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn test_corruption_is_fatal_others_are_not() {
        assert!(WalError::corruption(128, "checksum mismatch").is_fatal());
        assert!(!WalError::RecordTooLarge { len: 1, max: 0 }.is_fatal());
        let io = WalError::io("x", io::Error::from(io::ErrorKind::Other));
        assert!(!io.is_fatal());
    }

    #[test]
    fn test_kind_matches_variant() {
        assert_eq!(WalError::corruption(0, "x").kind(), "Corruption");
        assert_eq!(
            WalError::RecordTooLarge { len: 1, max: 0 }.kind(),
            "RecordTooLarge"
        );
    }

    #[test]
    fn test_display_is_actionable() {
        let err = WalError::RecordTooLarge {
            len: 4096,
            max: 1024,
        };
        assert_eq!(
            err.to_string(),
            "record of 4096 bytes exceeds the maximum of 1024 bytes"
        );
    }
}
