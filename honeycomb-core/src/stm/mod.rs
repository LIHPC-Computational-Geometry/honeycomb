//! Software Transactional Memory (STM) implementation for `honeycomb-core`.
//!
//! This module implements the disjoint-access parallel **SSER+** algorithm
//! (Sutra et al., *Boosting Transactional Memory with Stricter Serializability*, 2018),
//! guaranteeing opacity and strict serializability for composable map and standalone
//! transactional operations.
//!
//! ## STM safety
//!
//! - Do not perform irreversible side effects (e.g. I/O) inside transactional closures;
//!   failed attempts are transparently retried.
//! - Do not handle [`StmError`] manually unless you know what you are doing; propagate with `?`.
//! - Do not nest [`atomically`] calls; nested transactions panic at runtime. Instead, pass
//!   `&mut Transaction` into inner helpers.
//! - Do not mix external locks with transactions.
//!
//! ## Timestamp bounds
//!
//! Map beta slots (`TDartSlot`) pack a 32-bit dart identifier alongside a 31-bit SSER+ version
//! timestamp and 1 lock bit inside a single `AtomicU64` (halving `BetaFunctions` memory and
//! avoiding seqlock fences on reads). Consequently, causal chains of dependent commits touching
//! a single map's beta functions (as well as total STM-executing OS threads per process) must
//! stay below `2^31 - 1` (~2.14 billion); exceeding this bound panics rather than wrapping.

pub(crate) mod meta;
mod primitives;
mod result;
pub(crate) mod slots;
pub(crate) mod transaction;
mod tvar;

#[cfg(test)]
mod tests;

pub use primitives::{
    TBool, TChar, TF32, TF64, TI8, TI16, TI32, TI64, TIsize, TPtr, TU8, TU16, TU32, TU64, TUsize,
    TransactionalVar,
};
pub use result::{
    StmClosureResult, StmError, TransactionClosureResult, TransactionError, TransactionResult,
};
pub(crate) use transaction::{
    AttrReadMap, AttrWriteLog, BetaKey, BetaWrite, MapLogs, Timestamp, TypedAttrWriteLog,
    UnusedWrite, VertexWrite,
};
pub use transaction::{Transaction, TransactionControl};
pub use tvar::TVar;

#[cfg(feature = "profiling")]
pub use transaction::TransactionTallies;

/// Crate-internal batched SSER+ lifecycle hooks for an [`SserpTarget`].
pub(crate) trait SserpTargetInternal {
    /// Validate all map-owned read sets against current slot metadata in one batched call.
    fn validate_reads(&self, _logs: &MapLogs) -> bool {
        true
    }

    /// Commit all buffered map-owned writes and release their locks with `commit_ts`.
    fn commit_writes(&self, _logs: &mut MapLogs, _commit_ts: Timestamp) {}

    /// Release all write locks held on map-owned slots, restoring their previous timestamps.
    fn unlock_writes(&self, _logs: &mut MapLogs, _tx_id: u64) {}

    /// Debug-only ownership check guarding against cross-map transaction misuse.
    #[cfg(debug_assertions)]
    fn owns_component(&self, _addr: usize) -> bool {
        false
    }
}

/// Target data structure bound to an STM [`Transaction`].
///
/// This trait is sealed and implemented internally for combinatorial maps
/// ([`CMap2`][crate::cmap::CMap2], [`CMap3`][crate::cmap::CMap3]),
/// [`AttrSparseVec`][crate::attributes::AttrSparseVec], and `()` (for standalone
/// transactional variables not associated with a map).
#[allow(private_bounds)]
pub trait SserpTarget: SserpTargetInternal {}

impl SserpTargetInternal for () {}
impl SserpTarget for () {}

impl<M: SserpTargetInternal> SserpTargetInternal for &M {
    fn validate_reads(&self, logs: &MapLogs) -> bool {
        (**self).validate_reads(logs)
    }

    fn commit_writes(&self, logs: &mut MapLogs, commit_ts: Timestamp) {
        (**self).commit_writes(logs, commit_ts);
    }

    fn unlock_writes(&self, logs: &mut MapLogs, tx_id: u64) {
        (**self).unlock_writes(logs, tx_id);
    }

    #[cfg(debug_assertions)]
    fn owns_component(&self, addr: usize) -> bool {
        (**self).owns_component(addr)
    }
}

impl<M: SserpTarget> SserpTarget for &M {}

impl<M: SserpTargetInternal> SserpTargetInternal for &mut M {
    fn validate_reads(&self, logs: &MapLogs) -> bool {
        (**self).validate_reads(logs)
    }

    fn commit_writes(&self, logs: &mut MapLogs, commit_ts: Timestamp) {
        (**self).commit_writes(logs, commit_ts);
    }

    fn unlock_writes(&self, logs: &mut MapLogs, tx_id: u64) {
        (**self).unlock_writes(logs, tx_id);
    }

    #[cfg(debug_assertions)]
    fn owns_component(&self, addr: usize) -> bool {
        (**self).owns_component(addr)
    }
}

impl<M: SserpTarget> SserpTarget for &mut M {}

#[macro_export]
#[doc(hidden)]
macro_rules! __stm_try_or_coerce {
    ($op: expr, $to: ident) => {
        $op.map_err(|e| match e {
            $crate::stm::TransactionError::Abort(e) => {
                $crate::stm::TransactionError::Abort($to::from(e))
            }
            $crate::stm::TransactionError::Stm(e) => $crate::stm::TransactionError::Stm(e),
        })?
    };
}

/// Convert a [`TransactionClosureResult<T, E_A>`] to [`TransactionClosureResult<T, E_B>`].
///
/// This macro is used to cleanly write transactions where multiple error types are possible.
/// It coerces user-defined [`TransactionError::Abort`] errors using `From`, while forwarding
/// [`TransactionError::Stm`] signals unchanged.
///
/// # Examples
///
/// ```
/// # use honeycomb_core::stm::{
/// #     Transaction, TransactionClosureResult, abort, atomically_with_err, try_or_coerce,
/// # };
/// struct Error1;
/// struct Error2;
///
/// impl From<Error1> for Error2 {
///     fn from(_: Error1) -> Self {
///         Error2
///     }
/// }
///
/// fn op1(_trans: &mut Transaction) -> TransactionClosureResult<(), Error1> {
///     Ok(())
/// }
///
/// fn op2(_trans: &mut Transaction) -> TransactionClosureResult<(), Error2> {
///     Ok(())
/// }
///
/// let res: Result<(), Error2> = atomically_with_err(&(), |trans| {
///     try_or_coerce!(op1(trans), Error2);
///     op2(trans)?;
///     Ok(())
/// });
/// assert!(res.is_ok());
/// ```
#[doc(inline)]
pub use crate::__stm_try_or_coerce as try_or_coerce;

/// Abort a fallible transaction and return a user-defined error.
///
/// # Examples
///
/// ```
/// # use honeycomb_core::stm::*;
/// struct MyError;
///
/// let res: Result<u32, _> = atomically_with_err(&(), |_| abort(MyError));
/// assert!(res.is_err());
/// ```
#[inline]
#[allow(clippy::missing_errors_doc)]
pub fn abort<T, E>(e: E) -> TransactionClosureResult<T, E> {
    Err(TransactionError::Abort(e))
}

/// Signal that the current transaction should abort its attempt and retry.
#[inline]
#[allow(clippy::missing_errors_doc)]
pub fn retry<T>() -> StmClosureResult<T> {
    Err(StmError::Retry)
}

/// Run a closure atomically inside an STM [`Transaction`] scoped to `target`.
///
/// Equivalent to [`Transaction::with`].
pub fn atomically<M, T, F>(target: &M, f: F) -> T
where
    M: SserpTarget,
    F: Fn(&mut Transaction) -> StmClosureResult<T>,
{
    Transaction::with(target, f)
}

/// Run a fallible closure atomically inside an STM [`Transaction`] scoped to `target`.
///
/// Equivalent to [`Transaction::with_err`].
#[allow(clippy::missing_errors_doc)]
pub fn atomically_with_err<M, T, E, F>(target: &M, f: F) -> Result<T, E>
where
    M: SserpTarget,
    F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
{
    Transaction::with_err(target, f)
}

/// Unwrap an [`Option`] or call [`retry`] if it is `None`.
///
/// # Examples
///
/// ```
/// # use honeycomb_core::stm::*;
/// let x = TVar::new(Some(42));
///
/// let val = atomically(&(), |tx| {
///     let inner = unwrap_or_retry(x.read(tx)?)?;
///     Ok(inner)
/// });
/// assert_eq!(val, 42);
/// ```
#[inline]
#[allow(clippy::missing_errors_doc)]
pub fn unwrap_or_retry<T>(option: Option<T>) -> StmClosureResult<T> {
    match option {
        Some(x) => Ok(x),
        None => retry(),
    }
}

/// Unwrap an [`Option`] or call [`abort`] with `e` if it is `None`.
///
/// # Examples
///
/// ```
/// # use honeycomb_core::stm::*;
/// struct MyError;
/// let x: TVar<Option<i32>> = TVar::new(None);
///
/// let res = atomically_with_err(&(), |tx| {
///     let inner = unwrap_or_abort(x.read(tx)?, MyError)?;
///     Ok(inner)
/// });
/// assert!(res.is_err());
/// ```
#[inline]
#[allow(clippy::missing_errors_doc)]
pub fn unwrap_or_abort<T, E>(option: Option<T>, e: E) -> TransactionClosureResult<T, E> {
    match option {
        Some(x) => Ok(x),
        None => abort(e),
    }
}

/// Retry the transaction if `cond` is `false`.
#[inline]
#[allow(clippy::missing_errors_doc)]
pub fn guard(cond: bool) -> StmClosureResult<()> {
    if cond { Ok(()) } else { retry() }
}

/// Run a closure atomically scoped to `target` and return collected [`TransactionTallies`].
#[cfg(feature = "profiling")]
pub fn profile_atomically<M, T, F>(target: &M, f: F) -> (T, TransactionTallies)
where
    M: SserpTarget,
    F: Fn(&mut Transaction) -> StmClosureResult<T>,
{
    Transaction::profile_with(target, f)
}

/// Run a fallible closure atomically scoped to `target` and return collected [`TransactionTallies`].
#[cfg(feature = "profiling")]
#[allow(clippy::missing_errors_doc)]
pub fn profile_atomically_with_err<M, T, E, F>(
    target: &M,
    f: F,
) -> (Result<T, E>, TransactionTallies)
where
    M: SserpTarget,
    F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
{
    Transaction::profile_with_err(target, f)
}
