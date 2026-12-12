//! Standalone lockless primitive transactional variables for out-of-map state.
//!
//! Analogous to [`std::sync::atomic`], these types store raw 64-bit primitive payloads
//! alongside a 64-bit SSER+ metadata word, enabling wait-free invisible seqlock reads
//! and lock-free commits with zero mutexes or `RwLock`s.

use std::fmt::{self, Debug};
use std::marker::PhantomData;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Transaction;
use super::meta::{is_locked, make_unlocked, timestamp_of, try_acquire_meta, unlock_restore_meta};
use super::result::StmClosureResult;
use super::transaction::{SlotKey, StandaloneRef, WritePayload};

/// Lockless storage and SSER+ metadata for a standalone primitive transactional variable.
#[doc(hidden)]
pub struct PrimControlBlock {
    meta: AtomicU64,
    value: AtomicU64,
}

impl PrimControlBlock {
    pub(crate) fn new(raw_val: u64) -> Arc<Self> {
        Arc::new(Self {
            meta: AtomicU64::new(make_unlocked(0)),
            value: AtomicU64::new(raw_val),
        })
    }

    #[inline]
    pub(crate) fn address(&self) -> usize {
        ptr::from_ref::<Self>(self) as usize
    }

    /// Wait-free invisible read of `(value, timestamp)` using seqlock ordering.
    ///
    /// Returns `None` if a concurrent writer holds the lock or commits while reading.
    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(u64, u64)> {
        let m1 = self.meta.load(Ordering::Acquire);
        if is_locked(m1) {
            return None;
        }
        let val = self.value.load(Ordering::Relaxed);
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
    pub(crate) fn read_atomic(&self) -> u64 {
        self.value.load(Ordering::Acquire)
    }

    /// Wait-free atomic write directly to the underlying value without updating SSER+
    /// version metadata. Intended for initialization or quiescent updates outside
    /// active transactions.
    #[inline]
    pub(crate) fn write_atomic(&self, raw_value: u64) {
        self.value.store(raw_value, Ordering::Release);
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_timestamp: u64) {
        unlock_restore_meta(&self.meta, tx_id, prev_timestamp);
    }

    /// Publishes `raw_value` and atomically releases the lock with `commit_timestamp`.
    #[inline]
    pub(crate) fn commit_store(&self, raw_value: u64, commit_timestamp: u64) {
        self.value.store(raw_value, Ordering::Relaxed);
        self.meta
            .store(make_unlocked(commit_timestamp), Ordering::Release);
    }
}

pub(crate) mod sealed {
    use super::{SlotKey, StandaloneRef, WritePayload};

    pub trait Sealed {
        type RawValue;

        fn slot_key(&self) -> SlotKey;
        fn standalone_ref(&self) -> StandaloneRef;
        fn load_consistent(&self) -> Option<(Self::RawValue, u64)>;
        fn try_acquire(&self, tx_id: u64) -> Option<u64>;
        fn unlock_restore(&self, tx_id: u64, prev_ts: u64);
        fn encode_write(val: Self::RawValue) -> WritePayload;
        fn decode_write(payload: &WritePayload) -> Self::RawValue;
    }
}

/// Sealed trait implemented by all standalone transactional variables
/// (lockless primitives [`TBool`]..[`TPtr`] and generic [`TVar`][super::TVar]).
///
/// Enables [`Transaction::read`], [`Transaction::write`], [`Transaction::modify`],
/// and [`Transaction::exchange`] to operate uniformly across heterogeneous standalone
/// transactional variables.
pub trait TransactionalVar: sealed::Sealed<RawValue = Self::Value> {
    /// The value type stored in this transactional variable.
    type Value;
}

macro_rules! define_primitive_tvar {
    (
        $(#[$meta:meta])*
        $name:ident,
        $ty:ty,
        $default:expr,
        encode: |$enc_val:ident| $encode:expr,
        decode: |$dec_raw:ident| $decode:expr
    ) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            control_block: Arc<PrimControlBlock>,
        }

        impl $name {
            /// Creates a new transactional variable initialized with `val`.
            #[inline]
            #[must_use]
            pub fn new(val: $ty) -> Self {
                Self {
                    control_block: PrimControlBlock::new(Self::encode_raw(val)),
                }
            }

            #[inline]
            fn encode_raw($enc_val: $ty) -> u64 {
                $encode
            }

            #[inline]
            #[allow(clippy::cast_possible_truncation)]
            fn decode_raw($dec_raw: u64) -> $ty {
                $decode
            }

            /// Reads the current value atomically without starting a transaction.
            #[inline]
            #[must_use]
            pub fn read_atomic(&self) -> $ty {
                Self::decode_raw(self.control_block.read_atomic())
            }

            /// Writes a new value directly to the underlying atomic storage without
            /// starting a transaction or updating SSER+ timestamps.
            ///
            /// Intended for fast initialization or quiescent updates when no transactions
            /// are concurrently accessing this variable.
            #[inline]
            pub fn write_atomic(&self, value: $ty) {
                self.control_block.write_atomic(Self::encode_raw(value));
            }

            /// Reads the value within `transaction`.
            #[inline]
            #[allow(clippy::missing_errors_doc)]
            pub fn read(&self, transaction: &mut Transaction) -> StmClosureResult<$ty> {
                transaction.read(self)
            }

            /// Buffers a write to this variable within `transaction`.
            #[inline]
            #[allow(clippy::missing_errors_doc)]
            pub fn write(&self, transaction: &mut Transaction, value: $ty) -> StmClosureResult<()> {
                transaction.write(self, value)
            }

            /// Modifies the variable in place within `transaction`.
            #[inline]
            #[allow(clippy::missing_errors_doc)]
            pub fn modify<F>(&self, transaction: &mut Transaction, f: F) -> StmClosureResult<()>
            where
                F: FnOnce($ty) -> $ty,
            {
                transaction.modify(self, f)
            }

            /// Replaces the variable's value within `transaction`, returning the previous value.
            #[inline]
            #[allow(clippy::missing_errors_doc)]
            pub fn exchange(
                &self,
                transaction: &mut Transaction,
                value: $ty,
            ) -> StmClosureResult<$ty> {
                transaction.exchange(self, value)
            }

            /// Returns `true` if `this` and `other` point to the same underlying variable.
            #[inline]
            #[must_use]
            pub fn ref_eq(this: &Self, other: &Self) -> bool {
                Arc::ptr_eq(&this.control_block, &other.control_block)
            }
        }

        impl Default for $name {
            #[inline]
            fn default() -> Self {
                Self::new($default)
            }
        }

        impl Debug for $name {
            #[inline(never)]
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("value", &self.read_atomic())
                    .finish()
            }
        }

        impl sealed::Sealed for $name {
            type RawValue = $ty;

            #[inline]
            fn slot_key(&self) -> SlotKey {
                SlotKey::StandalonePrim(self.control_block.address())
            }

            #[inline]
            fn standalone_ref(&self) -> StandaloneRef {
                StandaloneRef::Prim(Arc::clone(&self.control_block))
            }

            #[inline]
            fn load_consistent(&self) -> Option<(Self::RawValue, u64)> {
                self.control_block
                    .load_consistent()
                    .map(|(raw, ts)| (Self::decode_raw(raw), ts))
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
                WritePayload::StandalonePrim(Self::encode_raw(val))
            }

            #[inline]
            #[allow(clippy::match_wildcard_for_single_variants)]
            fn decode_write(payload: &WritePayload) -> Self::RawValue {
                match *payload {
                    WritePayload::StandalonePrim(raw) => Self::decode_raw(raw),
                    _ => unreachable!("mismatched WritePayload for primitive variable"),
                }
            }
        }

        impl TransactionalVar for $name {
            type Value = $ty;
        }
    };
}

define_primitive_tvar!(
    /// A lockless transactional `bool` variable.
    TBool,
    bool,
    false,
    encode: |v| u64::from(v),
    decode: |r| r != 0
);

define_primitive_tvar!(
    /// A lockless transactional `i8` variable.
    TI8,
    i8,
    0,
    encode: |v| u64::from(v.cast_unsigned()),
    decode: |r| (r as u8).cast_signed()
);

define_primitive_tvar!(
    /// A lockless transactional `u8` variable.
    TU8,
    u8,
    0,
    encode: |v| u64::from(v),
    decode: |r| r as u8
);

define_primitive_tvar!(
    /// A lockless transactional `i16` variable.
    TI16,
    i16,
    0,
    encode: |v| u64::from(v.cast_unsigned()),
    decode: |r| (r as u16).cast_signed()
);

define_primitive_tvar!(
    /// A lockless transactional `u16` variable.
    TU16,
    u16,
    0,
    encode: |v| u64::from(v),
    decode: |r| r as u16
);

define_primitive_tvar!(
    /// A lockless transactional `i32` variable.
    TI32,
    i32,
    0,
    encode: |v| u64::from(v.cast_unsigned()),
    decode: |r| (r as u32).cast_signed()
);

define_primitive_tvar!(
    /// A lockless transactional `u32` variable.
    TU32,
    u32,
    0,
    encode: |v| u64::from(v),
    decode: |r| r as u32
);

define_primitive_tvar!(
    /// A lockless transactional `i64` variable.
    TI64,
    i64,
    0,
    encode: |v| v.cast_unsigned(),
    decode: |r| r.cast_signed()
);

define_primitive_tvar!(
    /// A lockless transactional `u64` variable.
    TU64,
    u64,
    0,
    encode: |v| v,
    decode: |r| r
);

const _: () = assert!(size_of::<usize>() <= size_of::<u64>());

define_primitive_tvar!(
    /// A lockless transactional `isize` variable.
    TIsize,
    isize,
    0,
    encode: |v| v.cast_unsigned() as u64,
    decode: |r| (r as usize).cast_signed()
);

define_primitive_tvar!(
    /// A lockless transactional `usize` variable.
    TUsize,
    usize,
    0,
    encode: |v| v as u64,
    decode: |r| r as usize
);

define_primitive_tvar!(
    /// A lockless transactional `f32` variable.
    TF32,
    f32,
    0.0,
    encode: |v| u64::from(v.to_bits()),
    decode: |r| f32::from_bits(r as u32)
);

define_primitive_tvar!(
    /// A lockless transactional `f64` variable.
    TF64,
    f64,
    0.0,
    encode: |v| v.to_bits(),
    decode: |r| f64::from_bits(r)
);

define_primitive_tvar!(
    /// A lockless transactional `char` variable.
    TChar,
    char,
    '\0',
    encode: |v| u64::from(u32::from(v)),
    decode: |r| char::from_u32(r as u32).expect("invalid char payload in TChar")
);

/// A lockless transactional raw pointer (`*mut T`) variable, analogous to
/// [`std::sync::atomic::AtomicPtr`].
pub struct TPtr<T> {
    control_block: Arc<PrimControlBlock>,
    _marker: PhantomData<*mut T>,
}

// SAFETY: Mirrors `std::sync::atomic::AtomicPtr<T>`: `TPtr<T>` only stores and
// loads pointer addresses atomically and never dereferences the pointee.
unsafe impl<T> Send for TPtr<T> {}
// SAFETY: Mirrors `std::sync::atomic::AtomicPtr<T>`: all shared accesses go
// through atomic operations on `PrimControlBlock`.
unsafe impl<T> Sync for TPtr<T> {}

impl<T> Clone for TPtr<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            control_block: Arc::clone(&self.control_block),
            _marker: PhantomData,
        }
    }
}

impl<T> TPtr<T> {
    /// Creates a new transactional pointer initialized with `ptr`.
    #[inline]
    #[must_use]
    pub fn new(ptr: *mut T) -> Self {
        Self {
            control_block: PrimControlBlock::new(Self::encode_raw(ptr)),
            _marker: PhantomData,
        }
    }

    #[inline]
    fn encode_raw(val: *mut T) -> u64 {
        val.expose_provenance() as u64
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn decode_raw(raw: u64) -> *mut T {
        ptr::with_exposed_provenance_mut(raw as usize)
    }

    /// Reads the pointer atomically without starting a transaction.
    #[inline]
    #[must_use]
    pub fn read_atomic(&self) -> *mut T {
        Self::decode_raw(self.control_block.read_atomic())
    }

    /// Writes a new pointer directly to the underlying atomic storage without
    /// starting a transaction or updating SSER+ timestamps.
    #[inline]
    pub fn write_atomic(&self, value: *mut T) {
        self.control_block.write_atomic(Self::encode_raw(value));
    }

    /// Reads the pointer within `transaction`.
    #[inline]
    #[allow(clippy::missing_errors_doc)]
    pub fn read(&self, transaction: &mut Transaction) -> StmClosureResult<*mut T> {
        transaction.read(self)
    }

    /// Buffers a pointer write within `transaction`.
    #[inline]
    #[allow(clippy::missing_errors_doc)]
    pub fn write(&self, transaction: &mut Transaction, value: *mut T) -> StmClosureResult<()> {
        transaction.write(self, value)
    }

    /// Modifies the pointer in place within `transaction`.
    #[inline]
    #[allow(clippy::missing_errors_doc)]
    pub fn modify<F>(&self, transaction: &mut Transaction, f: F) -> StmClosureResult<()>
    where
        F: FnOnce(*mut T) -> *mut T,
    {
        transaction.modify(self, f)
    }

    /// Replaces the pointer within `transaction`, returning the previous pointer.
    #[inline]
    #[allow(clippy::missing_errors_doc)]
    pub fn exchange(
        &self,
        transaction: &mut Transaction,
        value: *mut T,
    ) -> StmClosureResult<*mut T> {
        transaction.exchange(self, value)
    }

    /// Returns `true` if `this` and `other` point to the same underlying variable.
    #[inline]
    #[must_use]
    pub fn ref_eq(this: &Self, other: &Self) -> bool {
        Arc::ptr_eq(&this.control_block, &other.control_block)
    }
}

impl<T> Default for TPtr<T> {
    #[inline]
    fn default() -> Self {
        Self::new(ptr::null_mut())
    }
}

impl<T> Debug for TPtr<T> {
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TPtr")
            .field("value", &self.read_atomic())
            .finish()
    }
}

impl<T> sealed::Sealed for TPtr<T> {
    type RawValue = *mut T;

    #[inline]
    fn slot_key(&self) -> SlotKey {
        SlotKey::StandalonePrim(self.control_block.address())
    }

    #[inline]
    fn standalone_ref(&self) -> StandaloneRef {
        StandaloneRef::Prim(Arc::clone(&self.control_block))
    }

    #[inline]
    fn load_consistent(&self) -> Option<(Self::RawValue, u64)> {
        self.control_block
            .load_consistent()
            .map(|(raw, ts)| (Self::decode_raw(raw), ts))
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
        WritePayload::StandalonePrim(Self::encode_raw(val))
    }

    #[inline]
    #[allow(clippy::match_wildcard_for_single_variants)]
    fn decode_write(payload: &WritePayload) -> Self::RawValue {
        match *payload {
            WritePayload::StandalonePrim(raw) => Self::decode_raw(raw),
            _ => unreachable!("mismatched WritePayload for TPtr"),
        }
    }
}

impl<T> TransactionalVar for TPtr<T> {
    type Value = *mut T;
}
