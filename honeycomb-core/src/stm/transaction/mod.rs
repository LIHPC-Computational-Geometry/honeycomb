//! Transaction execution, logging, and commit implementation.

pub(crate) mod log_var;

use std::any::Any;
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::SserpTarget;
use super::result::{
    StmClosureResult, StmError, TransactionClosureResult, TransactionError, TransactionResult,
};
use super::tvar::{TVar, VarControlBlock};
use log_var::LogVar;

thread_local!(static TRANSACTION_RUNNING: Cell<bool> = const { Cell::new(false) });

/// `TransactionGuard` checks against nested STM calls.
///
/// Dropping the guard resets the thread-local flag even on panic.
struct TransactionGuard;

impl TransactionGuard {
    fn new() -> TransactionGuard {
        TRANSACTION_RUNNING.with(|t| {
            assert!(!t.get(), "STM: Nested Transaction");
            t.set(true);
        });
        TransactionGuard
    }
}

impl Drop for TransactionGuard {
    fn drop(&mut self) {
        TRANSACTION_RUNNING.with(|t| {
            t.set(false);
        });
    }
}

/// Control flow directive returned by transaction control callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionControl {
    /// Retry the transaction.
    Retry,
    /// Abort the transaction and return without committing.
    Abort,
}

/// Per-transaction event counters collected when the `profiling` feature is enabled.
#[cfg(feature = "profiling")]
#[derive(Debug, Default)]
pub struct TransactionTallies {
    /// Total number of execution attempts for the transaction.
    pub n_attempts: std::sync::atomic::AtomicUsize,
    /// Number of attempts that returned [`StmError::Retry`].
    pub n_retry: std::sync::atomic::AtomicUsize,
    /// Number of attempts that returned [`StmError::Failure`].
    pub n_error: std::sync::atomic::AtomicUsize,
    /// Total number of `read` calls across all attempts.
    pub n_read: std::sync::atomic::AtomicUsize,
    /// Number of reads hitting an already-read log entry.
    pub n_redundant_read: std::sync::atomic::AtomicUsize,
    /// Number of reads hitting a previously written log entry.
    pub n_read_after_write: std::sync::atomic::AtomicUsize,
    /// Total number of `write`, `modify`, and `exchange` calls across all attempts.
    pub n_write: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "profiling")]
impl std::ops::AddAssign for TransactionTallies {
    fn add_assign(&mut self, rhs: Self) {
        use std::sync::atomic::Ordering::Relaxed;

        self.n_attempts
            .fetch_add(rhs.n_attempts.load(Relaxed), Relaxed);
        self.n_retry.fetch_add(rhs.n_retry.load(Relaxed), Relaxed);
        self.n_error.fetch_add(rhs.n_error.load(Relaxed), Relaxed);
        self.n_read.fetch_add(rhs.n_read.load(Relaxed), Relaxed);
        self.n_redundant_read
            .fetch_add(rhs.n_redundant_read.load(Relaxed), Relaxed);
        self.n_read_after_write
            .fetch_add(rhs.n_read_after_write.load(Relaxed), Relaxed);
        self.n_write.fetch_add(rhs.n_write.load(Relaxed), Relaxed);
    }
}

#[cfg(feature = "profiling")]
impl std::iter::Sum for TransactionTallies {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |mut acc, t| {
            acc += t;
            acc
        })
    }
}

// -- Transactions

struct VarEntry {
    ctrl: Arc<VarControlBlock>,
    log: LogVar,
}

type RegisterType = FxHashMap<*const VarControlBlock, VarEntry>;

/// Transaction tracks all the read and written variables to ensure atomicity.
#[derive(Default)]
pub struct Transaction {
    /// Map from control block pointer identity to its kept-alive `Arc` and access log.
    ///
    /// Entries are sorted by pointer address during commit to prevent lock-order deadlocks.
    vars: RegisterType,
    #[cfg(feature = "profiling")]
    tallies: TransactionTallies,
}

/// Public API
impl Transaction {
    /// Run a function with a transaction scoped to `target`.
    ///
    /// Equivalent to [`atomically`][super::atomically].
    pub fn with<M, T, F>(target: &M, f: F) -> T
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
    {
        match Transaction::with_control(target, |_| TransactionControl::Retry, f) {
            Some(t) => t,
            None => unreachable!(),
        }
    }

    /// Run a function with a transaction scoped to `target` and controlled by `control`.
    ///
    /// `control` can steer the control flow and abort early on retry/failure signals.
    pub fn with_control<M, T, F, C>(_target: &M, mut control: C, f: F) -> Option<T>
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return Some(t);
                    }
                }
                Err(e) => {
                    if let TransactionControl::Abort = control(e) {
                        return None;
                    }
                }
            }

            transaction.clear();
        }
    }

    /// Run a fallible function with a transaction scoped to `target`.
    ///
    /// The transaction is retried until it validates or is explicitly aborted via
    /// [`abort`][super::abort].
    #[allow(clippy::missing_errors_doc)]
    pub fn with_err<M, T, F, E>(_target: &M, f: F) -> Result<T, E>
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return Ok(t);
                    }
                }
                Err(TransactionError::Abort(err)) => return Err(err),
                Err(TransactionError::Stm(_)) => {}
            }

            transaction.clear();
        }
    }

    /// Run a fallible function with a transaction scoped to `target` and controlled by `control`.
    ///
    /// Returns a [`TransactionResult`] indicating validation, user-level cancellation, or
    /// control-flow abandonment.
    pub fn with_control_and_err<M, T, F, C, E>(
        _target: &M,
        mut control: C,
        f: F,
    ) -> TransactionResult<T, E>
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return TransactionResult::Validated(t);
                    }
                }
                Err(TransactionError::Abort(err)) => return TransactionResult::Cancelled(err),
                Err(TransactionError::Stm(err)) => {
                    if let TransactionControl::Abort = control(err) {
                        return TransactionResult::Abandoned;
                    }
                }
            }

            transaction.clear();
        }
    }

    /// Run a function with a transaction scoped to `target` and return collected
    /// [`TransactionTallies`].
    ///
    /// Equivalent to [`profile_atomically`][super::profile_atomically].
    #[cfg(feature = "profiling")]
    pub fn profile_with<M, T, F>(target: &M, f: F) -> (T, TransactionTallies)
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
    {
        match Transaction::profile_with_control(target, |_| TransactionControl::Retry, f) {
            (Some(t), tallies) => (t, tallies),
            (None, _) => unreachable!(),
        }
    }

    /// Run a controlled transaction scoped to `target` and return collected [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    pub fn profile_with_control<M, T, F, C>(
        _target: &M,
        mut control: C,
        f: F,
    ) -> (Option<T>, TransactionTallies)
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (Some(t), transaction.tallies);
                    }
                }
                Err(e) => {
                    transaction.tally_error(e);
                    if let TransactionControl::Abort = control(e) {
                        return (None, transaction.tallies);
                    }
                }
            }

            transaction.clear();
        }
    }

    /// Run a fallible transaction scoped to `target` and return collected [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    #[allow(clippy::missing_errors_doc)]
    pub fn profile_with_err<M, T, F, E>(_target: &M, f: F) -> (Result<T, E>, TransactionTallies)
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (Ok(t), transaction.tallies);
                    }
                }
                Err(TransactionError::Abort(err)) => return (Err(err), transaction.tallies),
                Err(TransactionError::Stm(err)) => transaction.tally_error(err),
            }

            transaction.clear();
        }
    }

    /// Run a controlled fallible transaction scoped to `target` and return collected
    /// [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    pub fn profile_with_control_and_err<M, T, F, C, E>(
        _target: &M,
        mut control: C,
        f: F,
    ) -> (TransactionResult<T, E>, TransactionTallies)
    where
        M: SserpTarget + ?Sized,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::default();

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (TransactionResult::Validated(t), transaction.tallies);
                    }
                }
                Err(TransactionError::Abort(err)) => {
                    return (TransactionResult::Cancelled(err), transaction.tallies);
                }
                Err(TransactionError::Stm(err)) => {
                    transaction.tally_error(err);
                    if let TransactionControl::Abort = control(err) {
                        return (TransactionResult::Abandoned, transaction.tallies);
                    }
                }
            }

            transaction.clear();
        }
    }
}

/// In-closure routines
impl Transaction {
    /// Read a variable and return its value.
    ///
    /// Note that this implementation does not guarantee opacity: a live transaction may observe
    /// inconsistent intermediate values, which will be rejected at commit time.
    #[allow(clippy::missing_errors_doc)]
    pub fn read<T: Send + Sync + Any + Clone>(&mut self, var: &TVar<T>) -> StmClosureResult<T> {
        #[cfg(feature = "profiling")]
        self.tallies
            .n_read
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let key = Arc::as_ptr(var.control_block());
        let value = match self.vars.entry(key) {
            Entry::Occupied(entry) => {
                let log = &entry.get().log;
                #[cfg(feature = "profiling")]
                match log {
                    LogVar::Read(_) => {
                        self.tallies
                            .n_redundant_read
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::Write(_) => {
                        self.tallies
                            .n_read_after_write
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::ReadWrite(_, _) => {}
                }
                log.read()
            }
            Entry::Vacant(entry) => {
                let value = var.read_ref_atomic();
                entry.insert(VarEntry {
                    ctrl: Arc::clone(var.control_block()),
                    log: LogVar::Read(Arc::clone(&value)),
                });
                value
            }
        };

        Ok(Transaction::downcast(&value))
    }

    /// Write a variable.
    ///
    /// The write is buffered locally and atomically committed at the end of the transaction.
    #[allow(clippy::missing_errors_doc)]
    pub fn write<T: Any + Send + Sync + Clone>(
        &mut self,
        var: &TVar<T>,
        value: T,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        self.tallies
            .n_write
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let boxed = Arc::new(value);
        let key = Arc::as_ptr(var.control_block());
        match self.vars.entry(key) {
            Entry::Occupied(mut entry) => entry.get_mut().log.write(boxed),
            Entry::Vacant(entry) => {
                entry.insert(VarEntry {
                    ctrl: Arc::clone(var.control_block()),
                    log: LogVar::Write(boxed),
                });
            }
        }

        Ok(())
    }

    /// Modify a variable in place using `f`.
    ///
    /// Prefer this method over calling `read` then `write` for performance.
    #[allow(clippy::missing_errors_doc)]
    pub fn modify<T: Any + Send + Sync + Clone, F>(
        &mut self,
        var: &TVar<T>,
        f: F,
    ) -> StmClosureResult<()>
    where
        F: FnOnce(T) -> T,
    {
        #[cfg(feature = "profiling")]
        self.tallies
            .n_write
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let key = Arc::as_ptr(var.control_block());
        match self.vars.entry(key) {
            Entry::Occupied(mut entry) => {
                let log = &mut entry.get_mut().log;
                #[cfg(feature = "profiling")]
                match log {
                    LogVar::Read(_) => {
                        self.tallies
                            .n_redundant_read
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::Write(_) => {
                        self.tallies
                            .n_read_after_write
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::ReadWrite(_, _) => {}
                }
                let value = Transaction::downcast(&log.read());
                let boxed = Arc::new(f(value));
                log.write(boxed);
            }
            Entry::Vacant(entry) => {
                let value = var.read_ref_atomic();
                let boxed = Arc::new(f(Transaction::downcast(&value)));
                entry.insert(VarEntry {
                    ctrl: Arc::clone(var.control_block()),
                    log: LogVar::ReadWrite(value, boxed),
                });
            }
        }

        Ok(())
    }

    /// Replace a variable's value, returning the previous value.
    ///
    /// Prefer this method over calling `read` then `write` for performance.
    #[allow(clippy::missing_errors_doc)]
    pub fn exchange<T: Any + Send + Sync + Clone>(
        &mut self,
        var: &TVar<T>,
        value: T,
    ) -> StmClosureResult<T> {
        #[cfg(feature = "profiling")]
        self.tallies
            .n_write
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let boxed = Arc::new(value);
        let key = Arc::as_ptr(var.control_block());
        let old = match self.vars.entry(key) {
            Entry::Occupied(mut entry) => {
                let log = &mut entry.get_mut().log;
                #[cfg(feature = "profiling")]
                match log {
                    LogVar::Read(_) => {
                        self.tallies
                            .n_redundant_read
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::Write(_) => {
                        self.tallies
                            .n_read_after_write
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    LogVar::ReadWrite(_, _) => {}
                }
                let old = log.read();
                log.write(boxed);
                old
            }
            Entry::Vacant(entry) => {
                let old = var.read_ref_atomic();
                entry.insert(VarEntry {
                    ctrl: Arc::clone(var.control_block()),
                    log: LogVar::ReadWrite(Arc::clone(&old), boxed),
                });
                old
            }
        };

        Ok(Transaction::downcast(&old))
    }
}

/// Internal routines
impl Transaction {
    fn downcast<T: Any + Clone>(var: &log_var::ArcAny) -> T {
        match (&**var as &dyn Any).downcast_ref::<T>() {
            Some(s) => s.clone(),
            None => unreachable!("TVar has wrong type"),
        }
    }

    fn clear(&mut self) {
        self.vars.clear();
    }

    #[cfg(feature = "profiling")]
    fn tally_error(&self, err: StmError) {
        match err {
            StmError::Failure => {
                self.tallies
                    .n_error
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            StmError::Retry => {
                self.tallies
                    .n_retry
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Validate read dependencies and commit buffered writes via two-phase locking.
    ///
    /// Returns `true` on success or `false` if any read variable changed concurrently.
    pub(crate) fn commit(&mut self) -> bool {
        let mut read_vec = Vec::with_capacity(self.vars.len());
        let mut write_vec = Vec::with_capacity(self.vars.len());

        let mut records: Vec<_> = self.vars.iter().collect();
        records.sort_unstable_by_key(|(k, _)| *k);

        // Phase 1: acquire locks in address order and verify read consistency.
        for (_, entry) in records {
            let var = &entry.ctrl;
            match entry.log {
                LogVar::Write(ref w) => {
                    let lock = var.value.write();
                    write_vec.push((w, lock));
                }
                LogVar::ReadWrite(ref original, ref w) => {
                    let lock = var.value.write();
                    if !Arc::ptr_eq(&lock, original) {
                        return false;
                    }
                    write_vec.push((w, lock));
                }
                LogVar::Read(ref original) => {
                    let lock = var.value.read();
                    if !Arc::ptr_eq(&lock, original) {
                        return false;
                    }
                    read_vec.push(lock);
                }
            }
        }

        // Phase 2: release read locks first, then apply and release write locks.
        drop(read_vec);

        for (value, mut lock) in write_vec {
            *lock = Arc::clone(value);
        }

        true
    }
}
