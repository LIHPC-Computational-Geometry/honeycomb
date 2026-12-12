//! Standalone generic transactional variable (`TVar<T>`) for arbitrary out-of-map data.

use std::any::Any;
use std::fmt::{self, Debug};
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use super::Transaction;
use super::meta::{is_locked, make_unlocked, timestamp_of, try_acquire_meta, unlock_restore_meta};
use super::primitives::{TransactionalVar, sealed};
use super::result::StmClosureResult;
use super::transaction::{SlotKey, StandaloneRef, WritePayload};

/// Shared type-erased value stored in standalone generic [`TVar`] instances.
pub(crate) type ArcAny = Arc<dyn Any + Send + Sync>;

/// Type-erased storage and SSER+ metadata for a standalone generic [`TVar<T>`].
///
/// `meta` follows the standard SSER+ encoding (`timestamp << 1` unlocked, `(tx_id << 1) | 1`
/// locked), allowing lock-free `extend()` read-set validation. Payload reads and commit swaps
/// are synchronized via `std::sync::RwLock`.
#[doc(hidden)]
pub struct GenericControlBlock {
    meta: AtomicU64,
    value: RwLock<ArcAny>,
}

impl GenericControlBlock {
    pub(crate) fn new<T>(val: T) -> Arc<Self>
    where
        T: Any + Sync + Send,
    {
        Arc::new(Self {
            meta: AtomicU64::new(make_unlocked(0)),
            value: RwLock::new(Arc::new(val)),
        })
    }

    #[inline]
    pub(crate) fn address(&self) -> usize {
        ptr::from_ref::<Self>(self) as usize
    }

    /// Reads `(value, timestamp)` consistently if no writer holds the SSER+ lock or commits
    /// concurrently.
    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(ArcAny, u64)> {
        let m1 = self.meta.load(Ordering::Acquire);
        if is_locked(m1) {
            return None;
        }
        let val = Arc::clone(&*self.value.read().unwrap_or_else(PoisonError::into_inner));
        std::sync::atomic::fence(Ordering::Acquire);
        let m2 = self.meta.load(Ordering::Relaxed);
        if m1 != m2 {
            return None;
        }
        Some((val, timestamp_of(m1)))
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.meta.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn read_ref_atomic(&self) -> ArcAny {
        Arc::clone(&*self.value.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Quiescent atomic write directly to the underlying value without updating SSER+ metadata.
    #[inline]
    pub(crate) fn write_atomic(&self, value: ArcAny) {
        *self.value.write().unwrap_or_else(PoisonError::into_inner) = value;
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_timestamp: u64) {
        unlock_restore_meta(&self.meta, tx_id, prev_timestamp);
    }

    /// Publishes `value` and releases the SSER+ write lock with `commit_timestamp`.
    #[inline]
    pub(crate) fn commit_store(&self, value: ArcAny, commit_timestamp: u64) {
        *self.value.write().unwrap_or_else(PoisonError::into_inner) = value;
        self.meta
            .store(make_unlocked(commit_timestamp), Ordering::Release);
    }
}

/// A standalone generic transactional variable for arbitrary out-of-map data.
///
/// For primitive scalars (`bool`, integers, floats, pointers), prefer the lockless primitive
/// types ([`TBool`][super::TBool], [`TUsize`][super::TUsize], [`TI32`][super::TI32], etc.).
#[derive(Clone)]
pub struct TVar<T> {
    control_block: Arc<GenericControlBlock>,
    _marker: PhantomData<T>,
}

impl<T> TVar<T>
where
    T: Any + Sync + Send + Clone,
{
    /// Create a new `TVar` initialized with `val`.
    #[must_use]
    pub fn new(val: T) -> TVar<T> {
        TVar {
            control_block: GenericControlBlock::new(val),
            _marker: PhantomData,
        }
    }

    #[inline]
    fn downcast_clone(val: &ArcAny) -> T {
        (&**val as &dyn Any)
            .downcast_ref::<T>()
            .expect("wrong type in TVar<T>")
            .clone()
    }

    /// Reads a value atomically, without starting a transaction.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// atomically(&(), |trans| var.read(trans));
    /// ```
    ///
    /// <div class="warning">
    ///
    /// This method should not be used inside transactions.
    ///
    /// </div>
    #[allow(clippy::missing_panics_doc)]
    #[must_use]
    pub fn read_atomic(&self) -> T {
        let val = self.read_ref_atomic();
        Self::downcast_clone(&val)
    }

    /// Writes a value directly without starting a transaction or updating SSER+ timestamps.
    ///
    /// Intended for initialization or quiescent updates when no transactions are concurrently
    /// accessing this variable.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// atomically(&(), |trans| var.write(trans, 1));
    /// ```
    pub fn write_atomic(&self, value: T) {
        self.control_block.write_atomic(Arc::new(value));
    }

    /// Read a value atomically and return its shared type-erased reference.
    #[must_use]
    pub fn read_ref_atomic(&self) -> Arc<dyn Any + Send + Sync> {
        self.control_block.read_ref_atomic()
    }

    /// Read the variable within a transaction.
    #[allow(clippy::missing_errors_doc)]
    pub fn read(&self, transaction: &mut Transaction) -> StmClosureResult<T> {
        transaction.read(self)
    }

    /// Write a new value to the variable within a transaction.
    #[allow(clippy::missing_errors_doc)]
    pub fn write(&self, transaction: &mut Transaction, value: T) -> StmClosureResult<()> {
        transaction.write(self, value)
    }

    /// Modify the content of a `TVar` in place within a transaction.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(21);
    /// atomically(&(), |trans| var.modify(trans, |x| x * 2));
    /// assert_eq!(var.read_atomic(), 42);
    /// ```
    #[allow(clippy::missing_errors_doc)]
    pub fn modify<F>(&self, transaction: &mut Transaction, f: F) -> StmClosureResult<()>
    where
        F: FnOnce(T) -> T,
    {
        transaction.modify(self, f)
    }

    /// Replace the value of a `TVar` with a new one, returning the old value.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// let x = atomically(&(), |trans| var.exchange(trans, 42));
    /// assert_eq!(x, 0);
    /// assert_eq!(var.read_atomic(), 42);
    /// ```
    #[allow(clippy::missing_errors_doc)]
    pub fn exchange(&self, transaction: &mut Transaction, value: T) -> StmClosureResult<T> {
        transaction.exchange(self, value)
    }

    /// Check if two `TVar`s refer to the same underlying variable.
    #[must_use]
    pub fn ref_eq(this: &TVar<T>, other: &TVar<T>) -> bool {
        Arc::ptr_eq(&this.control_block, &other.control_block)
    }
}

impl<T> Default for TVar<T>
where
    T: Any + Sync + Send + Clone + Default,
{
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Debug for TVar<T>
where
    T: Any + Sync + Send + Clone + Debug,
{
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        let x = self.read_atomic();
        f.debug_struct("TVar").field("value", &x).finish()
    }
}

impl<T> sealed::Sealed for TVar<T>
where
    T: Any + Sync + Send + Clone,
{
    type RawValue = T;

    #[inline]
    fn slot_key(&self) -> SlotKey {
        SlotKey::StandaloneGeneric(self.control_block.address())
    }

    #[inline]
    fn standalone_ref(&self) -> StandaloneRef {
        StandaloneRef::Generic(Arc::clone(&self.control_block))
    }

    #[inline]
    fn load_consistent(&self) -> Option<(Self::RawValue, u64)> {
        self.control_block
            .load_consistent()
            .map(|(arc, ts)| (Self::downcast_clone(&arc), ts))
    }

    #[inline]
    fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        self.control_block.try_acquire(tx_id)
    }

    #[inline]
    fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        self.control_block.unlock_restore(tx_id, prev_ts);
    }

    #[inline]
    fn encode_write(val: Self::RawValue) -> WritePayload {
        WritePayload::StandaloneGeneric(Arc::new(val))
    }

    #[inline]
    #[allow(clippy::match_wildcard_for_single_variants)]
    fn decode_write(payload: &WritePayload) -> Self::RawValue {
        match payload {
            WritePayload::StandaloneGeneric(arc) => Self::downcast_clone(arc),
            _ => unreachable!("mismatched WritePayload for TVar<T>"),
        }
    }
}

impl<T> TransactionalVar for TVar<T>
where
    T: Any + Sync + Send + Clone,
{
    type Value = T;
}
