//! SSER+ transaction execution, logging, validation, and commit implementation.

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use crate::cmap::{DartIdType, VertexIdType};
use crate::geometry::{Vertex2, Vertex3};

use super::SserpTarget;
use super::meta::{MAX_TIMESTAMP, is_locked, timestamp_of};
use super::primitives::{PrimControlBlock, TransactionalVar};
use super::result::{
    StmClosureResult, StmError, TransactionClosureResult, TransactionError, TransactionResult,
};
use super::tvar::{ArcAny, GenericControlBlock};

static NEXT_TRANSACTION_ID: AtomicU64 = AtomicU64::new(1);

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

// -- SSER+ register keys & payloads

/// Identifies any transactional slot accessed within a [`Transaction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotKey {
    /// Beta function image slot: `(beta_idx, dart_id)`.
    Beta {
        /// Beta function index (`0..N`).
        beta: u8,
        /// Dart identifier.
        dart: DartIdType,
    },
    /// Unused dart flag slot.
    Unused(DartIdType),
    /// Built-in 2D or 3D vertex slot.
    Vertex(VertexIdType),
    /// Generic attribute slot identified by orbit bucket, attribute `TypeId`, and cell index.
    Attribute {
        /// Orbit bucket index (`0`=Vertex, `1`=Edge, `2`=Face, `3`=Volume, `4`=Custom).
        bucket: u8,
        /// Attribute concrete [`TypeId`].
        type_id: TypeId,
        /// Cell slot identifier.
        id: u32,
    },
    /// Standalone lockless primitive control block (keyed by address).
    StandalonePrim(usize),
    /// Standalone generic `TVar<T>` control block (keyed by address).
    StandaloneGeneric(usize),
}

/// Owned write payload buffered in a [`Transaction`]'s write set.
pub enum WritePayload {
    /// Buffered beta function image (`DartIdType`).
    Beta(DartIdType),
    /// Buffered unused dart flag.
    Unused(bool),
    /// Buffered 2D `f32` vertex (inline, zero heap allocation).
    Vertex2F32(Option<Vertex2<f32>>),
    /// Buffered 2D `f64` vertex (inline, zero heap allocation).
    Vertex2F64(Option<Vertex2<f64>>),
    /// Buffered 3D `f32` vertex (inline, zero heap allocation).
    Vertex3F32(Option<Vertex3<f32>>),
    /// Buffered 3D `f64` vertex (inline, zero heap allocation).
    Vertex3F64(Option<Vertex3<f64>>),
    /// Fallback boxed vertex payload for non-`f32`/`f64` `CoordsFloat` implementations.
    VertexAny(Box<dyn Any + Send + Sync>),
    /// Buffered generic attribute value (`Box<Option<A>>`), downcast on commit by
    /// `UnknownAttributeStorage::commit_slot`.
    Attribute(Box<dyn Any + Send + Sync>),
    /// Raw 64-bit primitive payload for a standalone primitive variable.
    StandalonePrim(u64),
    /// Shared type-erased payload for a standalone generic `TVar<T>`.
    StandaloneGeneric(ArcAny),
}

#[doc(hidden)]
pub enum StandaloneRef {
    Prim(Arc<PrimControlBlock>),
    Generic(Arc<GenericControlBlock>),
}

impl StandaloneRef {
    #[inline]
    fn load_meta_acquire(&self) -> u64 {
        match self {
            Self::Prim(ctrl) => ctrl.load_meta_acquire(),
            Self::Generic(ctrl) => ctrl.load_meta_acquire(),
        }
    }

    #[inline]
    fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        match self {
            Self::Prim(ctrl) => ctrl.unlock_restore(tx_id, prev_ts),
            Self::Generic(ctrl) => ctrl.unlock_restore(tx_id, prev_ts),
        }
    }

    #[inline]
    fn commit_store(&self, payload: WritePayload, commit_ts: u64) {
        match (self, payload) {
            (Self::Prim(ctrl), WritePayload::StandalonePrim(raw)) => {
                ctrl.commit_store(raw, commit_ts);
            }
            (Self::Generic(ctrl), WritePayload::StandaloneGeneric(val)) => {
                ctrl.commit_store(val, commit_ts);
            }
            _ => unreachable!("mismatched StandaloneRef and WritePayload"),
        }
    }
}

struct ReadEntry {
    timestamp: u64,
    standalone: Option<StandaloneRef>,
}

struct WriteEntry {
    payload: WritePayload,
    prev_timestamp: u64,
    standalone: Option<StandaloneRef>,
}

type ReadSet = FxHashMap<SlotKey, ReadEntry>;
type WriteSet = FxHashMap<SlotKey, WriteEntry>;

// -- Transaction

/// SSER+ transaction tracking read timestamps and buffered writes to guarantee atomicity
/// and opacity.
///
/// A `Transaction` is always constructed internally by [`Transaction::with`] (and its
/// variants) scoped to an [`SserpTarget`] reference that outlives the transaction.
pub struct Transaction {
    id: u64,
    clock: u64,
    /// Non-owning pointer to the active [`SserpTarget`], valid strictly for the duration
    /// of the enclosing `Transaction::with*` call (including `Drop`).
    target: *const dyn SserpTarget,
    reads: ReadSet,
    writes: WriteSet,
    #[cfg(feature = "profiling")]
    tallies: TransactionTallies,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        self.release_writes();
    }
}

impl Transaction {
    pub(crate) fn new<'a>(target: &'a dyn SserpTarget) -> Self {
        let id = NEXT_TRANSACTION_ID.fetch_add(1, Ordering::Relaxed);
        assert!(
            id != 0 && id <= MAX_TIMESTAMP,
            "SSER+ transaction id overflow"
        );
        let raw: *const (dyn SserpTarget + 'a) = std::ptr::from_ref(target);
        // SAFETY invariant: `Transaction::new` is crate-private and only invoked inside
        // `Transaction::with*` (and unit tests) where `target` outlives `Self`, including `Drop`.
        #[allow(clippy::transmute_ptr_to_ptr, clippy::missing_transmute_annotations)]
        let target_ptr: *const (dyn SserpTarget + 'static) = unsafe { std::mem::transmute(raw) };
        Self {
            id,
            clock: 0,
            target: target_ptr,
            reads: ReadSet::default(),
            writes: WriteSet::default(),
            #[cfg(feature = "profiling")]
            tallies: TransactionTallies::default(),
        }
    }

    #[inline]
    fn target(&self) -> &dyn SserpTarget {
        // SAFETY: `self.target` originates from `&dyn SserpTarget` in `Transaction::new` and
        // `Transaction` is never returned or moved out of the enclosing `Transaction::with*` frame.
        unsafe { &*self.target }
    }
}

/// Public API
impl Transaction {
    /// Run a function with a transaction scoped to `target`.
    ///
    /// Equivalent to [`atomically`][super::atomically].
    pub fn with<M, T, F>(target: &M, f: F) -> T
    where
        M: SserpTarget,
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
    pub fn with_control<M, T, F, C>(target: &M, mut control: C, f: F) -> Option<T>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return Some(t);
                    }
                }
                Err(e) => {
                    if let TransactionControl::Abort = control(e) {
                        transaction.clear();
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
    pub fn with_err<M, T, F, E>(target: &M, f: F) -> Result<T, E>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return Ok(t);
                    }
                }
                Err(TransactionError::Abort(err)) => {
                    transaction.clear();
                    return Err(err);
                }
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
        target: &M,
        mut control: C,
        f: F,
    ) -> TransactionResult<T, E>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return TransactionResult::Validated(t);
                    }
                }
                Err(TransactionError::Abort(err)) => {
                    transaction.clear();
                    return TransactionResult::Cancelled(err);
                }
                Err(TransactionError::Stm(err)) => {
                    if let TransactionControl::Abort = control(err) {
                        transaction.clear();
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
        M: SserpTarget,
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
        target: &M,
        mut control: C,
        f: F,
    ) -> (Option<T>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (Some(t), transaction.finish_tallies());
                    }
                }
                Err(e) => {
                    transaction.tally_error(e);
                    if let TransactionControl::Abort = control(e) {
                        transaction.clear();
                        return (None, transaction.finish_tallies());
                    }
                }
            }

            transaction.clear();
        }
    }

    /// Run a fallible transaction scoped to `target` and return collected [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    #[allow(clippy::missing_errors_doc)]
    pub fn profile_with_err<M, T, F, E>(target: &M, f: F) -> (Result<T, E>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (Ok(t), transaction.finish_tallies());
                    }
                }
                Err(TransactionError::Abort(err)) => {
                    transaction.clear();
                    return (Err(err), transaction.finish_tallies());
                }
                Err(TransactionError::Stm(err)) => transaction.tally_error(err),
            }

            transaction.clear();
        }
    }

    /// Run a controlled fallible transaction scoped to `target` and return collected
    /// [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    pub fn profile_with_control_and_err<M, T, F, C, E>(
        target: &M,
        mut control: C,
        f: F,
    ) -> (TransactionResult<T, E>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        let _guard = TransactionGuard::new();
        let mut transaction = Transaction::new(target);

        loop {
            transaction
                .tallies
                .n_attempts
                .fetch_add(1, Ordering::Relaxed);
            match f(&mut transaction) {
                Ok(t) => {
                    if transaction.commit() {
                        return (
                            TransactionResult::Validated(t),
                            transaction.finish_tallies(),
                        );
                    }
                }
                Err(TransactionError::Abort(err)) => {
                    transaction.clear();
                    return (
                        TransactionResult::Cancelled(err),
                        transaction.finish_tallies(),
                    );
                }
                Err(TransactionError::Stm(err)) => {
                    transaction.tally_error(err);
                    if let TransactionControl::Abort = control(err) {
                        transaction.clear();
                        return (TransactionResult::Abandoned, transaction.finish_tallies());
                    }
                }
            }

            transaction.clear();
        }
    }
}

/// Standalone transactional variable routines
impl Transaction {
    /// Read a standalone transactional variable (`TBool`..`TPtr<T>` or `TVar<T>`).
    #[allow(clippy::missing_errors_doc)]
    pub fn read<V: TransactionalVar>(&mut self, var: &V) -> StmClosureResult<V::Value> {
        #[cfg(feature = "profiling")]
        self.tallies.n_read.fetch_add(1, Ordering::Relaxed);

        let key = var.slot_key();
        if let Some(write) = self.writes.get(&key) {
            #[cfg(feature = "profiling")]
            self.tallies
                .n_read_after_write
                .fetch_add(1, Ordering::Relaxed);
            return Ok(V::decode_write(&write.payload));
        }

        let Some((value, timestamp)) = var.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(read) = self.reads.get(&key) {
            #[cfg(feature = "profiling")]
            self.tallies
                .n_redundant_read
                .fetch_add(1, Ordering::Relaxed);
            if read.timestamp != timestamp {
                return Err(StmError::Failure);
            }
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        if let Some(read) = self.reads.get_mut(&key) {
            read.timestamp = timestamp;
        } else {
            self.reads.insert(
                key,
                ReadEntry {
                    timestamp,
                    standalone: Some(var.standalone_ref()),
                },
            );
        }

        Ok(value)
    }

    /// Buffer a write to a standalone transactional variable.
    #[allow(clippy::missing_errors_doc)]
    pub fn write<V: TransactionalVar>(&mut self, var: &V, value: V::Value) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        self.tallies.n_write.fetch_add(1, Ordering::Relaxed);

        let payload = V::encode_write(value);
        let key = var.slot_key();

        if let Some(write) = self.writes.get_mut(&key) {
            write.payload = payload;
            return Ok(());
        }

        let Some(prev_timestamp) = var.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(read) = self.reads.get(&key)
            && read.timestamp != prev_timestamp
        {
            var.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            var.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.writes.insert(
            key,
            WriteEntry {
                payload,
                prev_timestamp,
                standalone: Some(var.standalone_ref()),
            },
        );
        Ok(())
    }

    /// Modify a standalone transactional variable in place.
    #[allow(clippy::missing_errors_doc)]
    pub fn modify<V: TransactionalVar, F>(&mut self, var: &V, f: F) -> StmClosureResult<()>
    where
        F: FnOnce(V::Value) -> V::Value,
    {
        let value = self.read(var)?;
        self.write(var, f(value))
    }

    /// Replace a standalone transactional variable's value, returning the previous value.
    #[allow(clippy::missing_errors_doc)]
    pub fn exchange<V: TransactionalVar>(
        &mut self,
        var: &V,
        value: V::Value,
    ) -> StmClosureResult<V::Value> {
        let old = self.read(var)?;
        self.write(var, value)?;
        Ok(old)
    }
}

/// Map-component SSER+ helpers (crate-internal)
impl Transaction {
    /// Read a map-owned slot identified by `key` using the SSER+ protocol.
    pub(crate) fn read_map_slot<T>(
        &mut self,
        key: SlotKey,
        load_consistent: impl FnOnce() -> Option<(T, u64)>,
        decode: impl FnOnce(&WritePayload) -> T,
    ) -> StmClosureResult<T> {
        #[cfg(feature = "profiling")]
        self.tallies.n_read.fetch_add(1, Ordering::Relaxed);

        if let Some(write) = self.writes.get(&key) {
            #[cfg(feature = "profiling")]
            self.tallies
                .n_read_after_write
                .fetch_add(1, Ordering::Relaxed);
            return Ok(decode(&write.payload));
        }

        let Some((value, timestamp)) = load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(read) = self.reads.get(&key) {
            #[cfg(feature = "profiling")]
            self.tallies
                .n_redundant_read
                .fetch_add(1, Ordering::Relaxed);
            if read.timestamp != timestamp {
                return Err(StmError::Failure);
            }
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        if let Some(read) = self.reads.get_mut(&key) {
            read.timestamp = timestamp;
        } else {
            self.reads.insert(
                key,
                ReadEntry {
                    timestamp,
                    standalone: None,
                },
            );
        }

        Ok(value)
    }

    /// Buffer a write to a map-owned slot identified by `key` using the SSER+ protocol.
    pub(crate) fn write_map_slot(
        &mut self,
        key: SlotKey,
        payload: WritePayload,
        try_acquire: impl FnOnce(u64) -> Option<u64>,
        unlock_restore: impl FnOnce(u64, u64),
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        self.tallies.n_write.fetch_add(1, Ordering::Relaxed);

        if let Some(write) = self.writes.get_mut(&key) {
            write.payload = payload;
            return Ok(());
        }

        let Some(prev_timestamp) = try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(read) = self.reads.get(&key)
            && read.timestamp != prev_timestamp
        {
            unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.writes.insert(
            key,
            WriteEntry {
                payload,
                prev_timestamp,
                standalone: None,
            },
        );
        Ok(())
    }

    /// Read and replace a map-owned slot atomically within the transaction.
    pub(crate) fn exchange_map_slot<T>(
        &mut self,
        key: SlotKey,
        payload: WritePayload,
        load_consistent: impl FnOnce() -> Option<(T, u64)>,
        decode: impl FnOnce(&WritePayload) -> T,
        try_acquire: impl FnOnce(u64) -> Option<u64>,
        unlock_restore: impl FnOnce(u64, u64),
    ) -> StmClosureResult<T> {
        let old = self.read_map_slot(key, load_consistent, decode)?;
        self.write_map_slot(key, payload, try_acquire, unlock_restore)?;
        Ok(old)
    }
}

/// Internal SSER+ routines
impl Transaction {
    pub(crate) fn extend(&mut self, timestamp: u64) -> bool {
        let target = self.target();
        for (key, read) in &self.reads {
            if let Some(write) = self.writes.get(key) {
                if write.prev_timestamp != read.timestamp {
                    return false;
                }
            } else {
                let meta = match &read.standalone {
                    Some(sref) => sref.load_meta_acquire(),
                    None => target.load_meta(key),
                };
                if is_locked(meta) || timestamp_of(meta) != read.timestamp {
                    return false;
                }
            }
        }

        self.clock = self.clock.max(timestamp);
        true
    }

    fn clear(&mut self) {
        self.release_writes();
        self.reads.clear();
        self.clock = 0;
    }

    fn release_writes(&mut self) {
        let writes = std::mem::take(&mut self.writes);
        let tx_id = self.id;
        let target = self.target();
        for (key, write) in writes {
            match write.standalone {
                Some(sref) => sref.unlock_restore(tx_id, write.prev_timestamp),
                None => target.unlock_slot(&key, tx_id, write.prev_timestamp),
            }
        }
    }

    pub(crate) fn commit(&mut self) -> bool {
        if !self.extend(self.clock) {
            self.release_writes();
            return false;
        }

        if !self.writes.is_empty() {
            let commit_timestamp = self.clock.checked_add(1).expect("SSER+ timestamp overflow");
            assert!(
                commit_timestamp <= MAX_TIMESTAMP,
                "SSER+ timestamp overflow"
            );
            self.clock = commit_timestamp;

            let writes = std::mem::take(&mut self.writes);
            let target = self.target();

            // Release fence orders prior lock acquisitions before the relaxed value stores
            // so concurrent seqlock readers cannot observe a new value with an old meta.
            std::sync::atomic::fence(Ordering::Release);

            for (key, write) in writes {
                match write.standalone {
                    Some(sref) => sref.commit_store(write.payload, commit_timestamp),
                    None => target.commit_slot(&key, write.payload, commit_timestamp),
                }
            }
        }

        self.reads.clear();
        true
    }

    #[cfg(feature = "profiling")]
    fn tally_error(&self, err: StmError) {
        match err {
            StmError::Failure => {
                self.tallies.n_error.fetch_add(1, Ordering::Relaxed);
            }
            StmError::Retry => {
                self.tallies.n_retry.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(feature = "profiling")]
    fn finish_tallies(&self) -> TransactionTallies {
        let tallies = TransactionTallies::default();
        tallies.n_attempts.store(
            self.tallies.n_attempts.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_retry.store(
            self.tallies.n_retry.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_error.store(
            self.tallies.n_error.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_read.store(
            self.tallies.n_read.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_redundant_read.store(
            self.tallies.n_redundant_read.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_read_after_write.store(
            self.tallies.n_read_after_write.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies.n_write.store(
            self.tallies.n_write.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        tallies
    }
}
