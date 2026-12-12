//! Inline flat SSER+ transactional slot types for combinatorial map components.
//!
//! Unlike standalone transactional variables (which wrap a heap-allocated `Arc` control block),
//! these slots live inline inside map vectors (`UnusedDarts`, `BetaFunctions`, etc.) and are
//! addressed directly by their `u32` slot index via [`SlotKey`][super::SlotKey].

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use atomic::Atomic;

use crate::cmap::DartIdType;
use crate::geometry::{CoordsFloat, Vertex2, Vertex3};

use super::meta::{is_locked, make_unlocked, timestamp_of, try_acquire_meta, unlock_restore_meta};

const _: () = assert!(size_of::<DartIdType>() == size_of::<u32>());

/// Inline lockless transactional `bool` slot used by `UnusedDarts`.
pub struct TBoolSlot {
    meta: AtomicU64,
    value: AtomicBool,
}

impl TBoolSlot {
    #[inline]
    pub(crate) const fn new(val: bool) -> Self {
        Self {
            meta: AtomicU64::new(make_unlocked(0)),
            value: AtomicBool::new(val),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(bool, u64)> {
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
    pub(crate) fn read_atomic(&self) -> bool {
        self.value.load(Ordering::Acquire)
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
    pub(crate) fn commit_store(&self, val: bool, commit_ts: u64) {
        self.value.store(val, Ordering::Relaxed);
        self.meta.store(make_unlocked(commit_ts), Ordering::Release);
    }
}

/// Inline lockless transactional `DartIdType` (`u32`) slot used by `BetaFunctions`.
pub struct TDartSlot {
    meta: AtomicU64,
    value: AtomicU32,
}

impl TDartSlot {
    #[inline]
    pub(crate) const fn new(val: DartIdType) -> Self {
        Self {
            meta: AtomicU64::new(make_unlocked(0)),
            value: AtomicU32::new(val),
        }
    }

    #[inline]
    pub(crate) fn load_consistent(&self) -> Option<(DartIdType, u64)> {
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
    pub(crate) fn read_atomic(&self) -> DartIdType {
        self.value.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: DartIdType) {
        self.value.store(val, Ordering::Release);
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
    pub(crate) fn commit_store(&self, val: DartIdType, commit_ts: u64) {
        self.value.store(val, Ordering::Relaxed);
        self.meta.store(make_unlocked(commit_ts), Ordering::Release);
    }
}

/// Inline lock-free transactional `Option<Vertex2<T>>` slot backed by `atomic::Atomic<T>`.
///
/// For `f32` and `f64`, every coordinate atomic is hardware lock-free and reads are
/// wait-free invisible seqlock loads.
pub struct TVertex2<T: CoordsFloat> {
    meta: AtomicU64,
    present: AtomicBool,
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
            meta: AtomicU64::new(make_unlocked(0)),
            present: AtomicBool::new(present),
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
        let val = if self.present.load(Ordering::Relaxed) {
            Some(Vertex2(
                self.x.load(Ordering::Relaxed),
                self.y.load(Ordering::Relaxed),
            ))
        } else {
            None
        };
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
    pub(crate) fn is_present_atomic(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: Option<Vertex2<T>>) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.present.store(true, Ordering::Release);
            }
            None => {
                self.present.store(false, Ordering::Release);
            }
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
    pub(crate) fn commit_store(&self, val: Option<Vertex2<T>>, commit_ts: u64) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.present.store(true, Ordering::Relaxed);
            }
            None => {
                self.present.store(false, Ordering::Relaxed);
            }
        }
        self.meta.store(make_unlocked(commit_ts), Ordering::Release);
    }
}

/// Inline lock-free transactional `Option<Vertex3<T>>` slot backed by `atomic::Atomic<T>`.
///
/// For `f32` and `f64`, every coordinate atomic is hardware lock-free and reads are
/// wait-free invisible seqlock loads.
pub struct TVertex3<T: CoordsFloat> {
    meta: AtomicU64,
    present: AtomicBool,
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
            meta: AtomicU64::new(make_unlocked(0)),
            present: AtomicBool::new(present),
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
        let val = if self.present.load(Ordering::Relaxed) {
            Some(Vertex3(
                self.x.load(Ordering::Relaxed),
                self.y.load(Ordering::Relaxed),
                self.z.load(Ordering::Relaxed),
            ))
        } else {
            None
        };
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
    pub(crate) fn is_present_atomic(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn write_atomic(&self, val: Option<Vertex3<T>>) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.z.store(v.2, Ordering::Relaxed);
                self.present.store(true, Ordering::Release);
            }
            None => {
                self.present.store(false, Ordering::Release);
            }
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
    pub(crate) fn commit_store(&self, val: Option<Vertex3<T>>, commit_ts: u64) {
        match val {
            Some(v) => {
                self.x.store(v.0, Ordering::Relaxed);
                self.y.store(v.1, Ordering::Relaxed);
                self.z.store(v.2, Ordering::Relaxed);
                self.present.store(true, Ordering::Relaxed);
            }
            None => {
                self.present.store(false, Ordering::Relaxed);
            }
        }
        self.meta.store(make_unlocked(commit_ts), Ordering::Release);
    }
}
