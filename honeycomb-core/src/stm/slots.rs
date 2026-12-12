//! Inline flat SSER+ transactional slot types for combinatorial map components.
//!
//! Unlike standalone transactional variables (which wrap a heap-allocated `Arc` control block),
//! these slots live inline inside map vectors (`UnusedDarts`, `BetaFunctions`, etc.) and are
//! addressed directly by their `u32` slot index via [`SlotKey`][super::SlotKey].

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::cmap::DartIdType;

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
