//! Inline flat SSER+ transactional slot types for combinatorial map components.
//!
//! Unlike standalone transactional variables (which wrap a heap-allocated `Arc` control block),
//! these slots live inline inside map vectors (`UnusedDarts`, `BetaFunctions`, etc.) and are
//! logged in compact typed sub-logs on [`Transaction`][super::Transaction].

use std::any::Any;
use std::cell::UnsafeCell;
use std::fmt::{self, Debug};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use atomic::Atomic;

use crate::cmap::DartIdType;
use crate::geometry::{CoordsFloat, Vertex2, Vertex3};

use super::meta::{
    MAX_TIMESTAMP_31, flag_of_62, is_locked, make_unlocked, make_unlocked_62, store_flag_atomic_62,
    timestamp_of, timestamp_of_62, try_acquire_meta, try_acquire_meta_62, unlock_restore_meta,
    unlock_restore_meta_62,
};
use super::transaction::{Timestamp, VertexWritePayload};

const _: () = assert!(size_of::<DartIdType>() == size_of::<u32>());
const _: () = assert!(size_of::<TBoolSlot>() == 8);
const _: () = assert!(size_of::<TDartSlot>() == 8);
const _: () = assert!(size_of::<TVertex2<f64>>() == 24);
const _: () = assert!(size_of::<TVertex3<f64>>() == 32);

#[repr(align(64))]
struct CachePaddedSpinLock(AtomicBool);

impl CachePaddedSpinLock {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    #[inline]
    fn lock(&self) -> StripeGuard<'_> {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.0.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        StripeGuard(self)
    }
}

struct StripeGuard<'a>(&'a CachePaddedSpinLock);

impl Drop for StripeGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.0.store(false, Ordering::Release);
    }
}

const N_ATTR_STRIPES: usize = 64;
static ATTR_STRIPES: [CachePaddedSpinLock; N_ATTR_STRIPES] =
    [const { CachePaddedSpinLock::new() }; N_ATTR_STRIPES];

#[inline]
fn attr_stripe(addr: usize) -> &'static CachePaddedSpinLock {
    let idx = (addr.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize) >> (usize::BITS - 6))
        & (N_ATTR_STRIPES - 1);
    &ATTR_STRIPES[idx]
}

/// Inline lockless transactional `bool` slot used by `UnusedDarts`.
///
/// Packs the 1-bit `bool` payload into bit 1 of the 64-bit `meta` word alongside the
/// lock bit (bit 0) and a 62-bit version timestamp (bits 2..64). This shrinks each slot
/// to 8 bytes and makes transactional reads a single wait-free `Acquire` load with no
/// seqlock fence.
pub struct TBoolSlot {
    meta: AtomicU64,
}

impl TBoolSlot {
    #[inline]
    pub(crate) const fn new(val: bool) -> Self {
        Self {
            meta: AtomicU64::new(make_unlocked_62(0, val)),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(bool, u64)> {
        let m = self.meta.load(Ordering::Acquire);
        if is_locked(m) {
            return None;
        }
        Some((flag_of_62(m), timestamp_of_62(m)))
    }

    #[inline]
    pub(crate) fn load_locked(&self) -> bool {
        flag_of_62(self.meta.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.meta.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn read_atomic(&self) -> bool {
        flag_of_62(self.meta.load(Ordering::Acquire))
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta_62(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        unlock_restore_meta_62(&self.meta, tx_id, prev_ts);
    }

    #[inline]
    pub(crate) fn commit_store(&self, val: bool, commit_ts: u64) {
        self.meta
            .store(make_unlocked_62(commit_ts, val), Ordering::Release);
    }
}

/// Inline lockless transactional `DartIdType` (`u32`) slot used by `BetaFunctions`.
///
/// Packs both the 32-bit dart identifier and the 32-bit SSER+ metadata word into a single
/// `AtomicU64`:
/// - Bits `32..64`: committed `DartIdType` (`u32`) — preserved across lock acquisition so
///   quiescent `read_atomic` and rollback never lose the pre-lock value.
/// - Bits `1..32`: 31-bit SSER+ version timestamp (when unlocked) or thread-local `tx_id`
///   (when locked).
/// - Bit `0`: lock bit (`0` = unlocked, `1` = locked).
///
/// # Assumptions
///
/// This 8-byte layout halves `BetaFunctions` memory (24 B/dart in 2D, 32 B/dart in 3D) and
/// makes transactional beta reads a single wait-free `Acquire` load with no seqlock fence.
/// It assumes that:
/// 1. The longest causal chain of dependent commits touching a single map stays below
///    `2^31 - 1` (~2.14 billion commits).
/// 2. Total OS threads that execute STM transactions in a process stay below `2^31 - 1`.
///
/// Exceeding either bound panics explicitly rather than silently wrapping.
pub struct TDartSlot {
    word: AtomicU64,
}

impl TDartSlot {
    const VAL_MASK: u64 = 0xFFFF_FFFF_0000_0000;
    const META_MASK: u64 = 0x0000_0000_FFFF_FFFF;

    #[inline]
    const fn pack_unlocked(val: DartIdType, ts: u64) -> u64 {
        ((val as u64) << 32) | (ts << 1)
    }

    #[inline]
    const fn unpack_val(word: u64) -> DartIdType {
        (word >> 32) as DartIdType
    }

    #[inline]
    pub(crate) const fn timestamp_of_word(word: u64) -> u64 {
        (word & Self::META_MASK) >> 1
    }

    #[inline]
    pub(crate) const fn new(val: DartIdType) -> Self {
        Self {
            word: AtomicU64::new(Self::pack_unlocked(val, 0)),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(DartIdType, u64)> {
        let w = self.word.load(Ordering::Acquire);
        if is_locked(w) {
            return None;
        }
        Some((Self::unpack_val(w), Self::timestamp_of_word(w)))
    }

    #[inline]
    pub(crate) fn load_locked(&self) -> DartIdType {
        Self::unpack_val(self.word.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.word.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn read_atomic(&self) -> DartIdType {
        Self::unpack_val(self.word.load(Ordering::Acquire))
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: DartIdType) {
        let cur = self.word.load(Ordering::Relaxed);
        let next = (u64::from(val) << 32) | (cur & Self::META_MASK);
        self.word.store(next, Ordering::Release);
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        assert!(
            tx_id != 0 && tx_id <= MAX_TIMESTAMP_31,
            "SSER+ 31-bit TDartSlot tx_id overflow"
        );
        let w = self.word.load(Ordering::Acquire);
        if is_locked(w) {
            return None;
        }
        let locked = (w & Self::VAL_MASK) | (tx_id << 1) | 1;
        self.word
            .compare_exchange(w, locked, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(Self::timestamp_of_word)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        let cur = self.word.load(Ordering::Relaxed);
        let prev_val = cur & Self::VAL_MASK;
        debug_assert_eq!(cur, prev_val | (tx_id << 1) | 1);
        self.word
            .store(prev_val | (prev_ts << 1), Ordering::Release);
    }

    #[inline]
    pub(crate) fn commit_store(&self, val: DartIdType, commit_ts: u64) {
        assert!(
            commit_ts <= MAX_TIMESTAMP_31,
            "SSER+ 31-bit TDartSlot timestamp overflow"
        );
        self.word
            .store(Self::pack_unlocked(val, commit_ts), Ordering::Release);
    }
}

/// Inline lock-free transactional `Option<Vertex2<T>>` slot backed by `atomic::Atomic<T>`.
///
/// Packs the presence flag into bit 1 of `meta` (62-bit version timestamp), shrinking
/// `TVertex2<f64>` to 24 bytes and making `None` reads a single `Acquire` load.
/// For `f32` and `f64`, every coordinate atomic is hardware lock-free and reads are
/// wait-free invisible seqlock loads.
pub struct TVertex2<T: CoordsFloat> {
    meta: AtomicU64,
    x: Atomic<T>,
    y: Atomic<T>,
}

impl<T: CoordsFloat> TVertex2<T> {
    #[inline]
    pub(crate) fn new(val: Option<Vertex2<T>>) -> Self {
        let (present, x, y) = match val {
            Some(v) => (true, v.0, v.1),
            None => (false, T::default(), T::default()),
        };
        Self {
            meta: AtomicU64::new(make_unlocked_62(0, present)),
            x: Atomic::new(x),
            y: Atomic::new(y),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(Option<Vertex2<T>>, u64)> {
        let m1 = self.meta.load(Ordering::Acquire);
        if is_locked(m1) {
            return None;
        }
        if !flag_of_62(m1) {
            return Some((None, timestamp_of_62(m1)));
        }
        let val = Vertex2(
            self.x.load(Ordering::Relaxed),
            self.y.load(Ordering::Relaxed),
        );
        std::sync::atomic::fence(Ordering::Acquire);
        let m2 = self.meta.load(Ordering::Relaxed);
        if m1 != m2 {
            return None;
        }
        Some((Some(val), timestamp_of_62(m1)))
    }

    #[inline]
    pub(crate) fn load_locked(&self) -> Option<Vertex2<T>> {
        if flag_of_62(self.meta.load(Ordering::Relaxed)) {
            Some(Vertex2(
                self.x.load(Ordering::Relaxed),
                self.y.load(Ordering::Relaxed),
            ))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.meta.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_present_atomic(&self) -> bool {
        flag_of_62(self.meta.load(Ordering::Acquire))
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: Option<Vertex2<T>>) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                store_flag_atomic_62(&self.meta, true);
            }
            None => {
                store_flag_atomic_62(&self.meta, false);
            }
        }
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta_62(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        unlock_restore_meta_62(&self.meta, tx_id, prev_ts);
    }

    #[inline]
    pub(crate) fn commit_store(&self, val: Option<Vertex2<T>>, commit_ts: u64) {
        let present = match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                true
            }
            None => false,
        };
        self.meta
            .store(make_unlocked_62(commit_ts, present), Ordering::Release);
    }
}

/// Inline lock-free transactional `Option<Vertex3<T>>` slot backed by `atomic::Atomic<T>`.
///
/// Packs the presence flag into bit 1 of `meta` (62-bit version timestamp), shrinking
/// `TVertex3<f64>` to 32 bytes (half a 64-byte cache line) and making `None` reads a
/// single `Acquire` load. For `f32` and `f64`, every coordinate atomic is hardware
/// lock-free and reads are wait-free invisible seqlock loads.
pub struct TVertex3<T: CoordsFloat> {
    meta: AtomicU64,
    x: Atomic<T>,
    y: Atomic<T>,
    z: Atomic<T>,
}

impl<T: CoordsFloat> TVertex3<T> {
    #[inline]
    pub(crate) fn new(val: Option<Vertex3<T>>) -> Self {
        let (present, x, y, z) = match val {
            Some(v) => (true, v.0, v.1, v.2),
            None => (false, T::default(), T::default(), T::default()),
        };
        Self {
            meta: AtomicU64::new(make_unlocked_62(0, present)),
            x: Atomic::new(x),
            y: Atomic::new(y),
            z: Atomic::new(z),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(Option<Vertex3<T>>, u64)> {
        let m1 = self.meta.load(Ordering::Acquire);
        if is_locked(m1) {
            return None;
        }
        if !flag_of_62(m1) {
            return Some((None, timestamp_of_62(m1)));
        }
        let val = Vertex3(
            self.x.load(Ordering::Relaxed),
            self.y.load(Ordering::Relaxed),
            self.z.load(Ordering::Relaxed),
        );
        std::sync::atomic::fence(Ordering::Acquire);
        let m2 = self.meta.load(Ordering::Relaxed);
        if m1 != m2 {
            return None;
        }
        Some((Some(val), timestamp_of_62(m1)))
    }

    #[inline]
    pub(crate) fn load_locked(&self) -> Option<Vertex3<T>> {
        if flag_of_62(self.meta.load(Ordering::Relaxed)) {
            Some(Vertex3(
                self.x.load(Ordering::Relaxed),
                self.y.load(Ordering::Relaxed),
                self.z.load(Ordering::Relaxed),
            ))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.meta.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_present_atomic(&self) -> bool {
        flag_of_62(self.meta.load(Ordering::Acquire))
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: Option<Vertex3<T>>) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.z.store(v.2, Ordering::Relaxed);
                store_flag_atomic_62(&self.meta, true);
            }
            None => {
                store_flag_atomic_62(&self.meta, false);
            }
        }
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta_62(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        unlock_restore_meta_62(&self.meta, tx_id, prev_ts);
    }

    #[inline]
    pub(crate) fn commit_store(&self, val: Option<Vertex3<T>>, commit_ts: u64) {
        let present = match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.z.store(v.2, Ordering::Relaxed);
                true
            }
            None => false,
        };
        self.meta
            .store(make_unlocked_62(commit_ts, present), Ordering::Release);
    }
}

/// Crate-internal abstraction over inline vertex slots ([`TVertex2<T>`] and [`TVertex3<T>`])
/// so [`Transaction`][super::Transaction] can access vertex slots directly without closure
/// indirection.
pub(crate) trait VertexSlot {
    type Value: Copy;

    fn load_consistent(&self) -> Option<(Self::Value, Timestamp)>;
    fn load_locked(&self) -> Self::Value;
    fn try_acquire(&self, tx_id: u64) -> Option<Timestamp>;
    fn unlock_restore(&self, tx_id: u64, prev_ts: Timestamp);
    fn encode_payload(val: Self::Value) -> VertexWritePayload;
    fn decode_payload(payload: &VertexWritePayload) -> Self::Value;
    fn take_payload(payload: VertexWritePayload) -> Self::Value;
}

impl<T: CoordsFloat> VertexSlot for TVertex2<T> {
    type Value = Option<Vertex2<T>>;

    #[inline]
    fn load_consistent(&self) -> Option<(Self::Value, Timestamp)> {
        Self::load_consistent(self)
    }

    #[inline]
    fn load_locked(&self) -> Self::Value {
        Self::load_locked(self)
    }

    #[inline]
    fn try_acquire(&self, tx_id: u64) -> Option<Timestamp> {
        Self::try_acquire(self, tx_id)
    }

    #[inline]
    fn unlock_restore(&self, tx_id: u64, prev_ts: Timestamp) {
        Self::unlock_restore(self, tx_id, prev_ts);
    }

    #[inline]
    fn encode_payload(val: Self::Value) -> VertexWritePayload {
        if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex2<f64>>>() {
            VertexWritePayload::V2F64(v)
        } else if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex2<f32>>>() {
            VertexWritePayload::V2F32(v)
        } else {
            VertexWritePayload::Any(Box::new(val))
        }
    }

    #[inline]
    fn decode_payload(payload: &VertexWritePayload) -> Self::Value {
        match payload {
            VertexWritePayload::V2F64(v) => *(v as &dyn Any)
                .downcast_ref::<Option<Vertex2<T>>>()
                .expect("mismatched f64 Vertex2 payload"),
            VertexWritePayload::V2F32(v) => *(v as &dyn Any)
                .downcast_ref::<Option<Vertex2<T>>>()
                .expect("mismatched f32 Vertex2 payload"),
            VertexWritePayload::Any(boxed) => *boxed
                .downcast_ref::<Option<Vertex2<T>>>()
                .expect("mismatched generic Vertex2 payload"),
            _ => unreachable!("mismatched VertexWritePayload for Vertex2 slot"),
        }
    }

    #[inline]
    fn take_payload(payload: VertexWritePayload) -> Self::Value {
        match payload {
            VertexWritePayload::V2F64(v) => *(&v as &dyn Any)
                .downcast_ref::<Option<Vertex2<T>>>()
                .expect("mismatched f64 Vertex2 payload"),
            VertexWritePayload::V2F32(v) => *(&v as &dyn Any)
                .downcast_ref::<Option<Vertex2<T>>>()
                .expect("mismatched f32 Vertex2 payload"),
            VertexWritePayload::Any(boxed) => *boxed
                .downcast::<Option<Vertex2<T>>>()
                .expect("mismatched generic Vertex2 payload"),
            _ => unreachable!("mismatched VertexWritePayload for Vertex2 slot"),
        }
    }
}

impl<T: CoordsFloat> VertexSlot for TVertex3<T> {
    type Value = Option<Vertex3<T>>;

    #[inline]
    fn load_consistent(&self) -> Option<(Self::Value, Timestamp)> {
        Self::load_consistent(self)
    }

    #[inline]
    fn load_locked(&self) -> Self::Value {
        Self::load_locked(self)
    }

    #[inline]
    fn try_acquire(&self, tx_id: u64) -> Option<Timestamp> {
        Self::try_acquire(self, tx_id)
    }

    #[inline]
    fn unlock_restore(&self, tx_id: u64, prev_ts: Timestamp) {
        Self::unlock_restore(self, tx_id, prev_ts);
    }

    #[inline]
    fn encode_payload(val: Self::Value) -> VertexWritePayload {
        if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex3<f64>>>() {
            VertexWritePayload::V3F64(v)
        } else if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex3<f32>>>() {
            VertexWritePayload::V3F32(v)
        } else {
            VertexWritePayload::Any(Box::new(val))
        }
    }

    #[inline]
    fn decode_payload(payload: &VertexWritePayload) -> Self::Value {
        match payload {
            VertexWritePayload::V3F64(v) => *(v as &dyn Any)
                .downcast_ref::<Option<Vertex3<T>>>()
                .expect("mismatched f64 Vertex3 payload"),
            VertexWritePayload::V3F32(v) => *(v as &dyn Any)
                .downcast_ref::<Option<Vertex3<T>>>()
                .expect("mismatched f32 Vertex3 payload"),
            VertexWritePayload::Any(boxed) => *boxed
                .downcast_ref::<Option<Vertex3<T>>>()
                .expect("mismatched generic Vertex3 payload"),
            _ => unreachable!("mismatched VertexWritePayload for Vertex3 slot"),
        }
    }

    #[inline]
    fn take_payload(payload: VertexWritePayload) -> Self::Value {
        match payload {
            VertexWritePayload::V3F64(v) => *(&v as &dyn Any)
                .downcast_ref::<Option<Vertex3<T>>>()
                .expect("mismatched f64 Vertex3 payload"),
            VertexWritePayload::V3F32(v) => *(&v as &dyn Any)
                .downcast_ref::<Option<Vertex3<T>>>()
                .expect("mismatched f32 Vertex3 payload"),
            VertexWritePayload::Any(boxed) => *boxed
                .downcast::<Option<Vertex3<T>>>()
                .expect("mismatched generic Vertex3 payload"),
            _ => unreachable!("mismatched VertexWritePayload for Vertex3 slot"),
        }
    }
}

/// Inline transactional `Option<A>` slot used by `AttrSparseVec<A>`.
///
/// Stores `Option<A>` directly inline without `RwLock`, `Arc`, or `Box<dyn Any>`.
/// Concurrent `Copy` loads/stores of `Option<A>` are synchronized via a 64-entry
/// cache-line-padded striped spinlock table, while SSER+ `extend()` validation reads
/// `meta` completely lock-free.
pub struct TAttr<A: Copy + Send + Sync + 'static> {
    meta: AtomicU64,
    value: UnsafeCell<Option<A>>,
}

// SAFETY: All reads and writes to `value` are mutually excluded by `attr_stripe(self)`,
// and `A: Copy + Send + Sync`.
unsafe impl<A: Copy + Send + Sync + 'static> Send for TAttr<A> {}
unsafe impl<A: Copy + Send + Sync + 'static> Sync for TAttr<A> {}

impl<A: Copy + Send + Sync + 'static> TAttr<A> {
    #[inline]
    pub(crate) const fn new(val: Option<A>) -> Self {
        Self {
            meta: AtomicU64::new(make_unlocked(0)),
            value: UnsafeCell::new(val),
        }
    }

    #[inline]
    fn stripe(&self) -> &'static CachePaddedSpinLock {
        attr_stripe(std::ptr::from_ref(self) as usize)
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(Option<A>, u64)> {
        let m1 = self.meta.load(Ordering::Acquire);
        if is_locked(m1) {
            return None;
        }
        let val = self.read_atomic();
        let m2 = self.meta.load(Ordering::Acquire);
        if m1 != m2 {
            return None;
        }
        Some((val, timestamp_of(m1)))
    }

    #[inline]
    pub(crate) fn load_locked(&self) -> Option<A> {
        // SAFETY: Caller holds the SSER+ write lock on `self.meta` acquired with `AcqRel`,
        // excluding all concurrent writers to `self.value`.
        unsafe { *self.value.get() }
    }

    #[inline]
    pub(crate) fn load_meta_acquire(&self) -> u64 {
        self.meta.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn read_atomic(&self) -> Option<A> {
        let _guard = self.stripe().lock();
        // SAFETY: `StripeGuard` guarantees mutual exclusion with all concurrent writes to `self`.
        unsafe { *self.value.get() }
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: Option<A>) {
        let _guard = self.stripe().lock();
        // SAFETY: `StripeGuard` guarantees exclusive access to `self.value`.
        unsafe {
            *self.value.get() = val;
        }
    }

    #[inline]
    pub(crate) fn try_acquire(&self, tx_id: u64) -> Option<u64> {
        try_acquire_meta(&self.meta, tx_id)
    }

    #[inline]
    pub(crate) fn unlock_restore(&self, tx_id: u64, prev_ts: u64) {
        unlock_restore_meta(&self.meta, tx_id, prev_ts);
    }

    #[inline]
    pub(crate) fn commit_store(&self, val: Option<A>, commit_ts: u64) {
        {
            let _guard = self.stripe().lock();
            // SAFETY: `StripeGuard` guarantees exclusive access to `self.value`.
            unsafe {
                *self.value.get() = val;
            }
        }
        self.meta.store(make_unlocked(commit_ts), Ordering::Release);
    }
}

impl<A: Copy + Send + Sync + Debug + 'static> Debug for TAttr<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TAttr")
            .field("value", &self.read_atomic())
            .finish()
    }
}
