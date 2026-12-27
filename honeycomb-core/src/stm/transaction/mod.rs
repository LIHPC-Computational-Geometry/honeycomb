//! SSER+ transaction execution, logging, validation, and commit implementation.

use std::any::{Any, TypeId};
use std::cell::{Cell, RefCell, RefMut};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use crate::attributes::{AttributeBind, AttributeUpdate};
use crate::cmap::{DartIdType, VertexIdType};
use crate::geometry::{Vertex2, Vertex3};

use super::meta::{MAX_TIMESTAMP, is_locked, timestamp_of};
use super::primitives::{PrimControlBlock, TransactionalVar};
use super::result::{
    StmClosureResult, StmError, TransactionClosureResult, TransactionError, TransactionResult,
};
use super::slots::{TAttr, TBoolSlot, TDartSlot, VertexSlot};
use super::tvar::{ArcAny, GenericControlBlock};
use super::{SserpTarget, SserpTargetInternal};

static NEXT_TX_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
fn alloc_tx_id() -> u64 {
    let id = NEXT_TX_ID.fetch_add(1, Ordering::Relaxed);
    assert!(
        id != 0 && id <= MAX_TIMESTAMP,
        "SSER+ transaction id overflow"
    );
    id
}

static DUMMY_TARGET: () = ();

#[inline]
fn dummy_target_ptr() -> *const dyn SserpTargetInternal {
    std::ptr::from_ref::<dyn SserpTargetInternal>(&DUMMY_TARGET)
}

thread_local! {
    static TLS_TRANSACTION: RefCell<Transaction> = RefCell::new(Transaction::new_idle());
}

const MAX_RETAINED_CAPACITY: usize = 4096;

#[inline]
fn shrink_map_if_oversized<K: Eq + std::hash::Hash, V>(map: &mut FxHashMap<K, V>) {
    if map.capacity() > MAX_RETAINED_CAPACITY {
        map.shrink_to(MAX_RETAINED_CAPACITY);
    }
}

/// RAII guard borrowing the thread-local [`Transaction`], binding `target`, enforcing
/// non-nesting, and guaranteeing lock release + cleanup even on panic unwind.
struct TlsTxGuard<'a> {
    tx: RefMut<'a, Transaction>,
}

impl<'a> TlsTxGuard<'a> {
    #[inline]
    fn acquire<'t>(cell: &'a RefCell<Transaction>, target: &'t dyn SserpTargetInternal) -> Self {
        let mut tx = cell.try_borrow_mut().expect("STM: Nested Transaction");
        let raw: *const (dyn SserpTargetInternal + 't) = std::ptr::from_ref(target);
        // SAFETY: `TlsTxGuard` is dropped before `run_loop` returns (including on panic
        // unwind), and `Drop` clears all locks and resets `tx.target` to `DUMMY_TARGET`
        // before `target` goes out of scope.
        #[allow(clippy::transmute_ptr_to_ptr, clippy::missing_transmute_annotations)]
        let target_ptr: *const (dyn SserpTargetInternal + 'static) =
            unsafe { std::mem::transmute(raw) };
        tx.target = target_ptr;
        tx.clock = 0;
        #[cfg(feature = "profiling")]
        {
            tx.tallies = RawTallies::default();
        }
        Self { tx }
    }
}

impl Drop for TlsTxGuard<'_> {
    fn drop(&mut self) {
        self.tx.clear();
        self.tx.shrink_if_oversized();
        self.tx.target = dummy_target_ptr();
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

/// Internal plain-integer tallies accumulated on the single-threaded [`Transaction`]
/// during execution (converted to [`TransactionTallies`] only when finished).
#[cfg(feature = "profiling")]
#[derive(Debug, Default)]
#[allow(clippy::struct_field_names)]
struct RawTallies {
    n_attempts: usize,
    n_retry: usize,
    n_error: usize,
    n_read: usize,
    n_redundant_read: usize,
    n_read_after_write: usize,
    n_write: usize,
}

#[cfg(feature = "profiling")]
impl RawTallies {
    fn to_atomic(&self) -> TransactionTallies {
        use std::sync::atomic::AtomicUsize;

        TransactionTallies {
            n_attempts: AtomicUsize::new(self.n_attempts),
            n_retry: AtomicUsize::new(self.n_retry),
            n_error: AtomicUsize::new(self.n_error),
            n_read: AtomicUsize::new(self.n_read),
            n_redundant_read: AtomicUsize::new(self.n_redundant_read),
            n_read_after_write: AtomicUsize::new(self.n_read_after_write),
            n_write: AtomicUsize::new(self.n_write),
        }
    }
}

// Fast per-thread xorshift64* PRNG for jittered contention backoff on SSER+ retries.
thread_local!(static BACKOFF_SEED: Cell<u64> = const { Cell::new(0) });

#[inline]
fn next_backoff_rand(tx_id: u64) -> u64 {
    BACKOFF_SEED.with(|cell| {
        let mut x = cell.get();
        if x == 0 {
            x = tx_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        }
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        cell.set(x);
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    })
}

/// Applies jittered exponential backoff after an SSER+ conflict to break symmetric
/// encounter-time locking livelocks across threads.
#[inline]
fn contention_backoff(failures: u32, tx_id: u64) {
    if failures <= 6 {
        let mask = (1u64 << failures) - 1;
        let spins = (next_backoff_rand(tx_id) & mask) + 1;
        for _ in 0..spins {
            std::hint::spin_loop();
        }
    } else if failures <= 10 {
        let spins = (next_backoff_rand(tx_id) & 0xFF) + 1;
        for _ in 0..spins {
            std::hint::spin_loop();
        }
        if failures.is_multiple_of(2) {
            std::thread::yield_now();
        }
    } else {
        std::thread::yield_now();
    }
}

// -- Typed SSER+ sub-logs

/// SSER+ version timestamp (and per-transaction snapshot clock value).
pub(crate) type Timestamp = u64;
/// Packed `(beta_idx, dart_id)` key in beta sub-logs.
pub(crate) type BetaKey = u64;
/// Buffered beta write entry: `(new_dart, prev_timestamp)`.
pub(crate) type BetaWrite = (DartIdType, Timestamp);
/// Buffered unused-dart write entry: `(new_flag, prev_timestamp)`.
pub(crate) type UnusedWrite = (bool, Timestamp);
/// Buffered vertex write entry: `(new_payload, prev_timestamp)`.
pub(crate) type VertexWrite = (VertexWritePayload, Timestamp);
/// Per-attribute read-set map: `cell_slot_id -> read_timestamp`.
pub(crate) type AttrReadMap = FxHashMap<u32, Timestamp>;
/// Buffered attribute write entry: `(new_value, prev_timestamp)`.
pub(crate) type AttrWrite<A> = (Option<A>, Timestamp);

type PrimRead = (Timestamp, Arc<PrimControlBlock>);
type PrimWrite = (u64, Timestamp, Arc<PrimControlBlock>);
type GenericRead = (Timestamp, Arc<GenericControlBlock>);
type GenericWrite = (ArcAny, Timestamp, Arc<GenericControlBlock>);

/// Pack `(beta_idx, dart_id)` into a compact `u64` map key.
#[inline]
pub(crate) const fn pack_beta_key(beta: u8, dart: DartIdType) -> BetaKey {
    ((beta as u64) << 32) | (dart as u64)
}

/// Unpack a packed beta key into `(beta_idx, dart_id)`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) const fn unpack_beta_key(key: BetaKey) -> (u8, DartIdType) {
    ((key >> 32) as u8, key as DartIdType)
}

/// Owned vertex write payload isolated to the vertex write sub-log so beta and unused
/// sub-logs never pay for vertex payload size.
pub(crate) enum VertexWritePayload {
    /// Buffered 2D `f32` vertex (inline, zero heap allocation).
    V2F32(Option<Vertex2<f32>>),
    /// Buffered 2D `f64` vertex (inline, zero heap allocation).
    V2F64(Option<Vertex2<f64>>),
    /// Buffered 3D `f32` vertex (inline, zero heap allocation).
    V3F32(Option<Vertex3<f32>>),
    /// Buffered 3D `f64` vertex (inline, zero heap allocation).
    V3F64(Option<Vertex3<f64>>),
    /// Fallback boxed vertex payload for non-`f32`/`f64` `CoordsFloat` implementations.
    Any(Box<dyn Any + Send + Sync>),
}

/// Type-erased handle to a concrete per-attribute write map ([`TypedAttrWriteLog<A>`]).
///
/// Allocated at most once per distinct attribute [`TypeId`] touched by a transaction,
/// eliminating per-write `Box<dyn Any>` allocations and per-slot downcasts.
pub(crate) trait AttrWriteLog {
    /// Returns `true` if no writes are buffered for this attribute type.
    fn is_empty(&self) -> bool;

    /// Shrinks the underlying map if it grew past an outlier threshold.
    fn shrink_if_oversized(&mut self);

    /// Downcast helper for read-only access.
    fn as_any(&self) -> &dyn Any;

    /// Downcast helper for mutable access.
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Concrete unboxed write log for a single generic attribute type `A`.
pub(crate) struct TypedAttrWriteLog<A: Copy + Send + Sync + 'static> {
    /// Buffered writes keyed by cell slot index: `slot_id -> (new_value, prev_timestamp)`.
    pub(crate) entries: FxHashMap<u32, AttrWrite<A>>,
}

impl<A: Copy + Send + Sync + 'static> Default for TypedAttrWriteLog<A> {
    fn default() -> Self {
        Self {
            entries: FxHashMap::default(),
        }
    }
}

impl<A: Copy + Send + Sync + 'static> AttrWriteLog for TypedAttrWriteLog<A> {
    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn shrink_if_oversized(&mut self) {
        shrink_map_if_oversized(&mut self.entries);
    }

    #[inline]
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[inline]
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Per-attribute-type SSER+ register holding concrete `u32`-keyed reads and an unboxed
/// per-type write map.
pub(crate) struct AttrTypeLog {
    /// Orbit bucket index (`0`=Vertex, `1`=Edge, `2`=Face, `3`=Volume, `4`=Custom).
    pub(crate) bucket: u8,
    /// Read timestamps keyed directly by cell slot `u32`.
    pub(crate) reads: AttrReadMap,
    /// Unboxed concrete [`TypedAttrWriteLog<A>`] allocated once per attribute type.
    pub(crate) writes: Box<dyn AttrWriteLog>,
}

impl AttrTypeLog {
    fn new<A: Copy + Send + Sync + 'static>(bucket: u8) -> Self {
        Self {
            bucket,
            reads: FxHashMap::default(),
            writes: Box::new(TypedAttrWriteLog::<A>::default()),
        }
    }

    #[inline]
    pub(crate) fn typed_writes<A: Copy + Send + Sync + 'static>(&self) -> &TypedAttrWriteLog<A> {
        self.writes
            .as_any()
            .downcast_ref::<TypedAttrWriteLog<A>>()
            .expect("E: mismatched attribute write log type")
    }

    #[inline]
    pub(crate) fn typed_writes_mut<A: Copy + Send + Sync + 'static>(
        &mut self,
    ) -> &mut TypedAttrWriteLog<A> {
        self.writes
            .as_any_mut()
            .downcast_mut::<TypedAttrWriteLog<A>>()
            .expect("E: mismatched attribute write log type")
    }
}

/// Compact typed SSER+ registers for combinatorial map components.
#[derive(Default)]
pub(crate) struct MapLogs {
    /// Beta read timestamps keyed by packed `(beta, dart)`.
    pub(crate) beta_reads: FxHashMap<BetaKey, Timestamp>,
    /// Beta buffered writes: `packed(beta, dart) -> (new_dart, prev_ts)`.
    pub(crate) beta_writes: FxHashMap<BetaKey, BetaWrite>,
    /// Unused-dart read timestamps keyed by `dart_id`.
    pub(crate) unused_reads: FxHashMap<DartIdType, Timestamp>,
    /// Unused-dart buffered writes: `dart_id -> (new_flag, prev_ts)`.
    pub(crate) unused_writes: FxHashMap<DartIdType, UnusedWrite>,
    /// Vertex read timestamps keyed by `vertex_id`.
    pub(crate) vertex_reads: FxHashMap<VertexIdType, Timestamp>,
    /// Vertex buffered writes: `vertex_id -> (payload, prev_ts)`.
    pub(crate) vertex_writes: FxHashMap<VertexIdType, VertexWrite>,
    /// Per-attribute-type logs keyed by attribute [`TypeId`].
    pub(crate) attrs: FxHashMap<TypeId, AttrTypeLog>,
}

impl MapLogs {
    #[inline]
    pub(crate) fn has_reads(&self) -> bool {
        !self.beta_reads.is_empty()
            || !self.unused_reads.is_empty()
            || !self.vertex_reads.is_empty()
            || self.attrs.values().any(|log| !log.reads.is_empty())
    }

    #[inline]
    pub(crate) fn has_writes(&self) -> bool {
        !self.beta_writes.is_empty()
            || !self.unused_writes.is_empty()
            || !self.vertex_writes.is_empty()
            || self.attrs.values().any(|log| !log.writes.is_empty())
    }

    #[inline]
    pub(crate) fn clear_reads(&mut self) {
        self.beta_reads.clear();
        self.unused_reads.clear();
        self.vertex_reads.clear();
        for log in self.attrs.values_mut() {
            log.reads.clear();
        }
    }

    #[inline]
    fn shrink_if_oversized(&mut self) {
        shrink_map_if_oversized(&mut self.beta_reads);
        shrink_map_if_oversized(&mut self.beta_writes);
        shrink_map_if_oversized(&mut self.unused_reads);
        shrink_map_if_oversized(&mut self.unused_writes);
        shrink_map_if_oversized(&mut self.vertex_reads);
        shrink_map_if_oversized(&mut self.vertex_writes);
        for log in self.attrs.values_mut() {
            shrink_map_if_oversized(&mut log.reads);
            log.writes.shrink_if_oversized();
        }
    }
}

// -- Transaction

/// SSER+ transaction tracking read timestamps and buffered writes to guarantee atomicity
/// and opacity.
///
/// A `Transaction` is always constructed internally by [`Transaction::with`] (and its
/// variants) scoped to an [`SserpTarget`] reference that outlives the transaction.
pub struct Transaction {
    id: u64,
    clock: Timestamp,
    /// Non-owning pointer to the active [`SserpTarget`], valid strictly for the duration
    /// of the enclosing `Transaction::with*` call (including `Drop`).
    target: *const dyn SserpTargetInternal,
    map_logs: MapLogs,
    prim_reads: FxHashMap<usize, PrimRead>,
    prim_writes: FxHashMap<usize, PrimWrite>,
    generic_reads: FxHashMap<usize, GenericRead>,
    generic_writes: FxHashMap<usize, GenericWrite>,
    #[cfg(feature = "profiling")]
    tallies: RawTallies,
}

impl Drop for Transaction {
    fn drop(&mut self) {
        self.release_writes();
    }
}

impl Transaction {
    fn new_idle() -> Self {
        Self {
            id: alloc_tx_id(),
            clock: 0,
            target: dummy_target_ptr(),
            map_logs: MapLogs::default(),
            prim_reads: FxHashMap::default(),
            prim_writes: FxHashMap::default(),
            generic_reads: FxHashMap::default(),
            generic_writes: FxHashMap::default(),
            #[cfg(feature = "profiling")]
            tallies: RawTallies::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new<'a>(target: &'a dyn SserpTargetInternal) -> Self {
        let id = alloc_tx_id();
        let raw: *const (dyn SserpTargetInternal + 'a) = std::ptr::from_ref(target);
        // SAFETY invariant: `Transaction::new` is test-only and `target` outlives `Self`.
        #[allow(clippy::transmute_ptr_to_ptr, clippy::missing_transmute_annotations)]
        let target_ptr: *const (dyn SserpTargetInternal + 'static) =
            unsafe { std::mem::transmute(raw) };
        Self {
            id,
            clock: 0,
            target: target_ptr,
            map_logs: MapLogs::default(),
            prim_reads: FxHashMap::default(),
            prim_writes: FxHashMap::default(),
            generic_reads: FxHashMap::default(),
            generic_writes: FxHashMap::default(),
            #[cfg(feature = "profiling")]
            tallies: RawTallies::default(),
        }
    }

    #[inline]
    fn shrink_if_oversized(&mut self) {
        self.map_logs.shrink_if_oversized();
        shrink_map_if_oversized(&mut self.prim_reads);
        shrink_map_if_oversized(&mut self.prim_writes);
        shrink_map_if_oversized(&mut self.generic_reads);
        shrink_map_if_oversized(&mut self.generic_writes);
    }

    #[inline]
    fn target(&self) -> &dyn SserpTargetInternal {
        // SAFETY: `self.target` originates from `&dyn SserpTargetInternal` in
        // `TlsTxGuard::acquire` / `Transaction::new` and `Transaction` is never returned or
        // moved out of the enclosing `Transaction::with*` frame.
        unsafe { &*self.target }
    }

    #[inline]
    #[allow(unused_variables)]
    pub(crate) fn debug_assert_owns(&self, addr: usize) {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.target().owns_component(addr),
            "STM: attempted to access a map/storage slot belonging to a different SserpTarget"
        );
    }
}

/// Core unified execution engine
impl Transaction {
    #[cfg(not(feature = "profiling"))]
    fn run_loop<M, T, F, C, E>(target: &M, mut control: C, f: F) -> TransactionResult<T, E>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        TLS_TRANSACTION.with(|cell| {
            let mut guard = TlsTxGuard::acquire(cell, target);
            let transaction = &mut *guard.tx;
            let mut failures: u32 = 0;

            loop {
                match f(transaction) {
                    Ok(t) => {
                        if transaction.commit() {
                            return TransactionResult::Validated(t);
                        }
                        transaction.clear();
                        failures = failures.saturating_add(1);
                        contention_backoff(failures, transaction.id);
                    }
                    Err(TransactionError::Abort(err)) => {
                        transaction.clear();
                        return TransactionResult::Cancelled(err);
                    }
                    Err(TransactionError::Stm(err)) => {
                        transaction.clear();
                        if let TransactionControl::Abort = control(err) {
                            return TransactionResult::Abandoned;
                        }
                        match err {
                            StmError::Failure => {
                                failures = failures.saturating_add(1);
                                contention_backoff(failures, transaction.id);
                            }
                            StmError::Retry => {
                                std::thread::yield_now();
                            }
                        }
                    }
                }
            }
        })
    }

    #[cfg(feature = "profiling")]
    fn run_loop<M, T, F, C, E>(
        target: &M,
        mut control: C,
        f: F,
    ) -> (TransactionResult<T, E>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        TLS_TRANSACTION.with(|cell| {
            let mut guard = TlsTxGuard::acquire(cell, target);
            let transaction = &mut *guard.tx;
            let mut failures: u32 = 0;

            loop {
                transaction.tallies.n_attempts += 1;
                match f(transaction) {
                    Ok(t) => {
                        if transaction.commit() {
                            return (
                                TransactionResult::Validated(t),
                                transaction.tallies.to_atomic(),
                            );
                        }
                        transaction.tallies.n_error += 1;
                        transaction.clear();
                        failures = failures.saturating_add(1);
                        contention_backoff(failures, transaction.id);
                    }
                    Err(TransactionError::Abort(err)) => {
                        transaction.clear();
                        return (
                            TransactionResult::Cancelled(err),
                            transaction.tallies.to_atomic(),
                        );
                    }
                    Err(TransactionError::Stm(err)) => {
                        transaction.tally_error(err);
                        transaction.clear();
                        if let TransactionControl::Abort = control(err) {
                            return (
                                TransactionResult::Abandoned,
                                transaction.tallies.to_atomic(),
                            );
                        }
                        match err {
                            StmError::Failure => {
                                failures = failures.saturating_add(1);
                                contention_backoff(failures, transaction.id);
                            }
                            StmError::Retry => {
                                std::thread::yield_now();
                            }
                        }
                    }
                }
            }
        })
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
            TransactionResult::Validated(t) => t,
            TransactionResult::Cancelled(e) => match e {},
            TransactionResult::Abandoned => unreachable!(),
        }
    }

    /// Run a function with a transaction scoped to `target` and controlled by `control`.
    ///
    /// `control` can steer the control flow and abort early on retry/failure signals.
    pub fn with_control<M, T, F, C>(
        target: &M,
        control: C,
        f: F,
    ) -> TransactionResult<T, Infallible>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        Self::with_control_and_err(target, control, |tx| f(tx).map_err(TransactionError::Stm))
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
        match Self::with_control_and_err(target, |_| TransactionControl::Retry, f) {
            TransactionResult::Validated(t) => Ok(t),
            TransactionResult::Cancelled(err) => Err(err),
            TransactionResult::Abandoned => unreachable!(),
        }
    }

    /// Run a fallible function with a transaction scoped to `target` and controlled by `control`.
    ///
    /// Returns a [`TransactionResult`] indicating validation, user-level cancellation, or
    /// control-flow abandonment.
    pub fn with_control_and_err<M, T, F, C, E>(
        target: &M,
        control: C,
        f: F,
    ) -> TransactionResult<T, E>
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        #[cfg(not(feature = "profiling"))]
        {
            Self::run_loop(target, control, f)
        }
        #[cfg(feature = "profiling")]
        {
            Self::run_loop(target, control, f).0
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
            (TransactionResult::Validated(t), tallies) => (t, tallies),
            (TransactionResult::Cancelled(e), _) => match e {},
            (TransactionResult::Abandoned, _) => unreachable!(),
        }
    }

    /// Run a controlled transaction scoped to `target` and return collected [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    pub fn profile_with_control<M, T, F, C>(
        target: &M,
        control: C,
        f: F,
    ) -> (TransactionResult<T, Infallible>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> StmClosureResult<T>,
        C: FnMut(StmError) -> TransactionControl,
    {
        Self::run_loop(target, control, |tx| f(tx).map_err(TransactionError::Stm))
    }

    /// Run a fallible transaction scoped to `target` and return collected [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    #[allow(clippy::missing_errors_doc)]
    pub fn profile_with_err<M, T, F, E>(target: &M, f: F) -> (Result<T, E>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
    {
        match Self::profile_with_control_and_err(target, |_| TransactionControl::Retry, f) {
            (TransactionResult::Validated(t), tallies) => (Ok(t), tallies),
            (TransactionResult::Cancelled(err), tallies) => (Err(err), tallies),
            (TransactionResult::Abandoned, _) => unreachable!(),
        }
    }

    /// Run a controlled fallible transaction scoped to `target` and return collected
    /// [`TransactionTallies`].
    #[cfg(feature = "profiling")]
    pub fn profile_with_control_and_err<M, T, F, C, E>(
        target: &M,
        control: C,
        f: F,
    ) -> (TransactionResult<T, E>, TransactionTallies)
    where
        M: SserpTarget,
        F: Fn(&mut Transaction) -> TransactionClosureResult<T, E>,
        C: FnMut(StmError) -> TransactionControl,
    {
        Self::run_loop(target, control, f)
    }
}

/// Standalone transactional variable routines
impl Transaction {
    /// Read a standalone transactional variable (`TBool`..`TPtr<T>` or `TVar<T>`).
    #[allow(clippy::missing_errors_doc)]
    pub fn read<V: TransactionalVar>(&mut self, var: &V) -> StmClosureResult<V::Value> {
        var.tx_read(self)
    }

    /// Buffer a write to a standalone transactional variable.
    #[allow(clippy::missing_errors_doc)]
    pub fn write<V: TransactionalVar>(&mut self, var: &V, value: V::Value) -> StmClosureResult<()> {
        var.tx_write(self, value)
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
        var.tx_exchange(self, value)
    }

    pub(crate) fn read_prim(&mut self, ctrl: &Arc<PrimControlBlock>) -> StmClosureResult<u64> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        let key = ctrl.address();
        if let Some(&(val, _, _)) = self.prim_writes.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(val);
        }

        let Some((value, timestamp)) = ctrl.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(&(read_ts, _)) = self.prim_reads.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.prim_reads.insert(key, (timestamp, Arc::clone(ctrl)));
        Ok(value)
    }

    pub(crate) fn write_prim(
        &mut self,
        ctrl: &Arc<PrimControlBlock>,
        value: u64,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = ctrl.address();
        if let Some((slot_val, _, _)) = self.prim_writes.get_mut(&key) {
            *slot_val = value;
            return Ok(());
        }

        let Some(prev_timestamp) = ctrl.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(&(read_ts, _)) = self.prim_reads.get(&key)
            && read_ts != prev_timestamp
        {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.prim_writes
            .insert(key, (value, prev_timestamp, Arc::clone(ctrl)));
        Ok(())
    }

    pub(crate) fn exchange_prim(
        &mut self,
        ctrl: &Arc<PrimControlBlock>,
        value: u64,
    ) -> StmClosureResult<u64> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = ctrl.address();
        if let Some((slot_val, _, _)) = self.prim_writes.get_mut(&key) {
            return Ok(std::mem::replace(slot_val, value));
        }

        let Some(prev_timestamp) = ctrl.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = ctrl.load_locked();

        if let Some(&(read_ts, _)) = self.prim_reads.get(&key)
            && read_ts != prev_timestamp
        {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.prim_writes
            .insert(key, (value, prev_timestamp, Arc::clone(ctrl)));
        Ok(old)
    }

    pub(crate) fn read_generic(
        &mut self,
        ctrl: &Arc<GenericControlBlock>,
    ) -> StmClosureResult<ArcAny> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        let key = ctrl.address();
        if let Some((val, _, _)) = self.generic_writes.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(Arc::clone(val));
        }

        let Some((value, timestamp)) = ctrl.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(&(read_ts, _)) = self.generic_reads.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.generic_reads
            .insert(key, (timestamp, Arc::clone(ctrl)));
        Ok(value)
    }

    pub(crate) fn write_generic(
        &mut self,
        ctrl: &Arc<GenericControlBlock>,
        value: ArcAny,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = ctrl.address();
        if let Some((slot_val, _, _)) = self.generic_writes.get_mut(&key) {
            *slot_val = value;
            return Ok(());
        }

        let Some(prev_timestamp) = ctrl.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(&(read_ts, _)) = self.generic_reads.get(&key)
            && read_ts != prev_timestamp
        {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.generic_writes
            .insert(key, (value, prev_timestamp, Arc::clone(ctrl)));
        Ok(())
    }

    pub(crate) fn exchange_generic(
        &mut self,
        ctrl: &Arc<GenericControlBlock>,
        value: ArcAny,
    ) -> StmClosureResult<ArcAny> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = ctrl.address();
        if let Some((slot_val, _, _)) = self.generic_writes.get_mut(&key) {
            return Ok(std::mem::replace(slot_val, value));
        }

        let Some(prev_timestamp) = ctrl.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = ctrl.load_locked();

        if let Some(&(read_ts, _)) = self.generic_reads.get(&key)
            && read_ts != prev_timestamp
        {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        if prev_timestamp > self.clock && !self.extend(prev_timestamp) {
            ctrl.unlock_restore(self.id, prev_timestamp);
            return Err(StmError::Failure);
        }

        self.generic_writes
            .insert(key, (value, prev_timestamp, Arc::clone(ctrl)));
        Ok(old)
    }
}

/// Map-component SSER+ typed sub-log helpers (crate-internal)
impl Transaction {
    #[inline]
    pub(crate) fn read_beta(
        &mut self,
        beta: u8,
        dart: DartIdType,
        slot: &TDartSlot,
    ) -> StmClosureResult<DartIdType> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        let key = pack_beta_key(beta, dart);
        if let Some(&(val, _)) = self.map_logs.beta_writes.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(val);
        }

        let Some((value, timestamp)) = slot.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.beta_reads.get(&key) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.map_logs.beta_reads.insert(key, timestamp);
        Ok(value)
    }

    #[inline]
    pub(crate) fn write_beta(
        &mut self,
        beta: u8,
        dart: DartIdType,
        slot: &TDartSlot,
        val: DartIdType,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = pack_beta_key(beta, dart);
        if let Some((slot_val, _)) = self.map_logs.beta_writes.get_mut(&key) {
            *slot_val = val;
            return Ok(());
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.beta_reads.get(&key)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.beta_writes.insert(key, (val, prev_ts));
        Ok(())
    }

    #[inline]
    pub(crate) fn exchange_beta(
        &mut self,
        beta: u8,
        dart: DartIdType,
        slot: &TDartSlot,
        val: DartIdType,
    ) -> StmClosureResult<DartIdType> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let key = pack_beta_key(beta, dart);
        if let Some((slot_val, _)) = self.map_logs.beta_writes.get_mut(&key) {
            return Ok(std::mem::replace(slot_val, val));
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = slot.load_locked();

        if let Some(&read_ts) = self.map_logs.beta_reads.get(&key)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.beta_writes.insert(key, (val, prev_ts));
        Ok(old)
    }

    #[inline]
    pub(crate) fn read_unused(
        &mut self,
        dart: DartIdType,
        slot: &TBoolSlot,
    ) -> StmClosureResult<bool> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        if let Some(&(val, _)) = self.map_logs.unused_writes.get(&dart) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(val);
        }

        let Some((value, timestamp)) = slot.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.unused_reads.get(&dart) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.map_logs.unused_reads.insert(dart, timestamp);
        Ok(value)
    }

    #[inline]
    pub(crate) fn write_unused(
        &mut self,
        dart: DartIdType,
        slot: &TBoolSlot,
        val: bool,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        if let Some((slot_val, _)) = self.map_logs.unused_writes.get_mut(&dart) {
            *slot_val = val;
            return Ok(());
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.unused_reads.get(&dart)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.unused_writes.insert(dart, (val, prev_ts));
        Ok(())
    }

    #[inline]
    pub(crate) fn exchange_unused(
        &mut self,
        dart: DartIdType,
        slot: &TBoolSlot,
        val: bool,
    ) -> StmClosureResult<bool> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        if let Some((slot_val, _)) = self.map_logs.unused_writes.get_mut(&dart) {
            return Ok(std::mem::replace(slot_val, val));
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = slot.load_locked();

        if let Some(&read_ts) = self.map_logs.unused_reads.get(&dart)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.unused_writes.insert(dart, (val, prev_ts));
        Ok(old)
    }

    #[inline]
    pub(crate) fn read_vertex<S: VertexSlot>(
        &mut self,
        vid: VertexIdType,
        slot: &S,
    ) -> StmClosureResult<S::Value> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        if let Some((payload, _)) = self.map_logs.vertex_writes.get(&vid) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(S::decode_payload(payload));
        }

        let Some((value, timestamp)) = slot.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.vertex_reads.get(&vid) {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.map_logs.vertex_reads.insert(vid, timestamp);
        Ok(value)
    }

    #[inline]
    pub(crate) fn write_vertex<S: VertexSlot>(
        &mut self,
        vid: VertexIdType,
        slot: &S,
        val: S::Value,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let payload = S::encode_payload(val);
        if let Some((slot_payload, _)) = self.map_logs.vertex_writes.get_mut(&vid) {
            *slot_payload = payload;
            return Ok(());
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(&read_ts) = self.map_logs.vertex_reads.get(&vid)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.vertex_writes.insert(vid, (payload, prev_ts));
        Ok(())
    }

    #[inline]
    pub(crate) fn exchange_vertex<S: VertexSlot>(
        &mut self,
        vid: VertexIdType,
        slot: &S,
        val: S::Value,
    ) -> StmClosureResult<S::Value> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let payload = S::encode_payload(val);
        if let Some((slot_payload, _)) = self.map_logs.vertex_writes.get_mut(&vid) {
            let old = std::mem::replace(slot_payload, payload);
            return Ok(S::take_payload(old));
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = slot.load_locked();

        if let Some(&read_ts) = self.map_logs.vertex_reads.get(&vid)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs.vertex_writes.insert(vid, (payload, prev_ts));
        Ok(old)
    }

    #[inline]
    pub(crate) fn read_attr<A: AttributeBind + AttributeUpdate>(
        &mut self,
        id: u32,
        slot: &TAttr<A>,
    ) -> StmClosureResult<Option<A>> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_read += 1;
        }

        let tid = TypeId::of::<A>();
        if let Some(log) = self.map_logs.attrs.get(&tid)
            && let Some(&(val, _)) = log.typed_writes::<A>().entries.get(&id)
        {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_read_after_write += 1;
            }
            return Ok(val);
        }

        let Some((value, timestamp)) = slot.load_consistent() else {
            return Err(StmError::Failure);
        };

        if let Some(log) = self.map_logs.attrs.get(&tid)
            && let Some(&read_ts) = log.reads.get(&id)
        {
            #[cfg(feature = "profiling")]
            {
                self.tallies.n_redundant_read += 1;
            }
            if read_ts != timestamp {
                return Err(StmError::Failure);
            }
            return Ok(value);
        }

        if timestamp > self.clock && !self.extend(timestamp) {
            return Err(StmError::Failure);
        }

        self.map_logs
            .attrs
            .entry(tid)
            .or_insert_with(|| AttrTypeLog::new::<A>(A::BIND_POLICY.bucket()))
            .reads
            .insert(id, timestamp);
        Ok(value)
    }

    #[inline]
    pub(crate) fn write_attr<A: AttributeBind + AttributeUpdate>(
        &mut self,
        id: u32,
        slot: &TAttr<A>,
        val: Option<A>,
    ) -> StmClosureResult<()> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let tid = TypeId::of::<A>();
        if let Some(log) = self.map_logs.attrs.get_mut(&tid)
            && let Some((slot_val, _)) = log.typed_writes_mut::<A>().entries.get_mut(&id)
        {
            *slot_val = val;
            return Ok(());
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        if let Some(log) = self.map_logs.attrs.get(&tid)
            && let Some(&read_ts) = log.reads.get(&id)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs
            .attrs
            .entry(tid)
            .or_insert_with(|| AttrTypeLog::new::<A>(A::BIND_POLICY.bucket()))
            .typed_writes_mut::<A>()
            .entries
            .insert(id, (val, prev_ts));
        Ok(())
    }

    #[inline]
    pub(crate) fn exchange_attr<A: AttributeBind + AttributeUpdate>(
        &mut self,
        id: u32,
        slot: &TAttr<A>,
        val: Option<A>,
    ) -> StmClosureResult<Option<A>> {
        #[cfg(feature = "profiling")]
        {
            self.tallies.n_write += 1;
        }

        let tid = TypeId::of::<A>();
        if let Some(log) = self.map_logs.attrs.get_mut(&tid)
            && let Some((slot_val, _)) = log.typed_writes_mut::<A>().entries.get_mut(&id)
        {
            return Ok(std::mem::replace(slot_val, val));
        }

        let Some(prev_ts) = slot.try_acquire(self.id) else {
            return Err(StmError::Failure);
        };

        let old = slot.load_locked();

        if let Some(log) = self.map_logs.attrs.get(&tid)
            && let Some(&read_ts) = log.reads.get(&id)
            && read_ts != prev_ts
        {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        if prev_ts > self.clock && !self.extend(prev_ts) {
            slot.unlock_restore(self.id, prev_ts);
            return Err(StmError::Failure);
        }

        self.map_logs
            .attrs
            .entry(tid)
            .or_insert_with(|| AttrTypeLog::new::<A>(A::BIND_POLICY.bucket()))
            .typed_writes_mut::<A>()
            .entries
            .insert(id, (val, prev_ts));
        Ok(old)
    }
}

/// Internal SSER+ routines
impl Transaction {
    #[inline]
    fn has_any_writes(&self) -> bool {
        self.map_logs.has_writes()
            || !self.prim_writes.is_empty()
            || !self.generic_writes.is_empty()
    }

    pub(crate) fn extend(&mut self, timestamp: Timestamp) -> bool {
        if self.map_logs.has_reads() && !self.target().validate_reads(&self.map_logs) {
            return false;
        }

        if !self.prim_reads.is_empty() {
            let has_writes = !self.prim_writes.is_empty();
            for (key, (read_ts, ctrl)) in &self.prim_reads {
                if has_writes && let Some(&(_, prev_ts, _)) = self.prim_writes.get(key) {
                    if prev_ts != *read_ts {
                        return false;
                    }
                } else {
                    let meta = ctrl.load_meta_acquire();
                    if is_locked(meta) || timestamp_of(meta) != *read_ts {
                        return false;
                    }
                }
            }
        }

        if !self.generic_reads.is_empty() {
            let has_writes = !self.generic_writes.is_empty();
            for (key, (read_ts, ctrl)) in &self.generic_reads {
                if has_writes && let Some((_, prev_ts, _)) = self.generic_writes.get(key) {
                    if *prev_ts != *read_ts {
                        return false;
                    }
                } else {
                    let meta = ctrl.load_meta_acquire();
                    if is_locked(meta) || timestamp_of(meta) != *read_ts {
                        return false;
                    }
                }
            }
        }

        self.clock = self.clock.max(timestamp);
        true
    }

    fn clear(&mut self) {
        self.release_writes();
        self.map_logs.clear_reads();
        self.prim_reads.clear();
        self.generic_reads.clear();
        self.clock = 0;
    }

    fn release_writes(&mut self) {
        let tx_id = self.id;
        if self.map_logs.has_writes() {
            // SAFETY: `self.target` outlives `self` and does not alias `self.map_logs`.
            let target = unsafe { &*self.target };
            target.unlock_writes(&mut self.map_logs, tx_id);
        }
        for (_, (_, prev_ts, ctrl)) in self.prim_writes.drain() {
            ctrl.unlock_restore(tx_id, prev_ts);
        }
        for (_, (_, prev_ts, ctrl)) in self.generic_writes.drain() {
            ctrl.unlock_restore(tx_id, prev_ts);
        }
    }

    pub(crate) fn commit(&mut self) -> bool {
        // SSER+ read-only fast path: every read was already validated at `self.clock`, so
        // read-only transactions are linearized at their snapshot in O(1).
        if !self.has_any_writes() {
            self.map_logs.clear_reads();
            self.prim_reads.clear();
            self.generic_reads.clear();
            return true;
        }

        if !self.extend(self.clock) {
            self.release_writes();
            return false;
        }

        let commit_timestamp = self.clock.checked_add(1).expect("SSER+ timestamp overflow");
        assert!(
            commit_timestamp <= MAX_TIMESTAMP,
            "SSER+ timestamp overflow"
        );
        self.clock = commit_timestamp;

        // Release fence orders prior lock acquisitions before the relaxed value stores
        // so concurrent seqlock readers cannot observe a new value with an old meta.
        std::sync::atomic::fence(Ordering::Release);

        if self.map_logs.has_writes() {
            // SAFETY: `self.target` outlives `self` and does not alias `self.map_logs`.
            let target = unsafe { &*self.target };
            target.commit_writes(&mut self.map_logs, commit_timestamp);
        }
        for (_, (raw, _, ctrl)) in self.prim_writes.drain() {
            ctrl.commit_store(raw, commit_timestamp);
        }
        for (_, (val, _, ctrl)) in self.generic_writes.drain() {
            ctrl.commit_store(val, commit_timestamp);
        }

        self.map_logs.clear_reads();
        self.prim_reads.clear();
        self.generic_reads.clear();
        true
    }

    #[cfg(feature = "profiling")]
    fn tally_error(&mut self, err: StmError) {
        match err {
            StmError::Failure => {
                self.tallies.n_error += 1;
            }
            StmError::Retry => {
                self.tallies.n_retry += 1;
            }
        }
    }
}
