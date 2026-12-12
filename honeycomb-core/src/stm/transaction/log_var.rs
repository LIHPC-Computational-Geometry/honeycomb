//! Transaction log entry representation.

use std::any::Any;
use std::sync::Arc;

/// Shared type-erased value stored in transactional variables and logs.
pub(crate) type ArcAny = Arc<dyn Any + Send + Sync>;

/// `LogVar` tracks whether a variable has been read, written, or both within a transaction.
pub(crate) enum LogVar {
    /// Variable has been read.
    Read(ArcAny),

    /// Variable has been written and no dependency on the original exists.
    ///
    /// There is no need to check for consistency on commit.
    Write(ArcAny),

    /// `ReadWrite(original, pending_write)`.
    ///
    /// Variable has been read first and then written; the original value must
    /// be checked for consistency on commit.
    ReadWrite(ArcAny, ArcAny),
}

impl LogVar {
    /// Read the latest value visible to the current transaction.
    pub(crate) fn read(&self) -> ArcAny {
        match self {
            Self::Read(v) | Self::Write(v) | Self::ReadWrite(_, v) => Arc::clone(v),
        }
    }

    /// Record a write, preserving any previously observed read value.
    pub(crate) fn write(&mut self, w: ArcAny) {
        match self {
            Self::Read(r) => {
                let original = Arc::clone(r);
                *self = Self::ReadWrite(original, w);
            }
            Self::Write(existing) | Self::ReadWrite(_, existing) => *existing = w,
        }
    }
}
