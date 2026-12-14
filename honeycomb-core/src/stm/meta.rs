//! SSER+ 64-bit atomic metadata word helpers.
//!
//! Standard slots (`TDartSlot`, `TAttr`, standalone `PrimControlBlock` / `GenericControlBlock`)
//! use a 63-bit timestamp layout:
//! - Unlocked (`bit 0 == 0`): `timestamp << 1`
//! - Locked   (`bit 0 == 1`): `(owner_tx_id << 1) | 1`
//!
//! Compact flag-bearing slots (`TBoolSlot`, `TVertex2`, `TVertex3`) pack a 1-bit flag
//! (`bool` value or vertex presence bit) into `bit 1` alongside a 62-bit timestamp:
//! - Unlocked (`bit 0 == 0`): `(timestamp << 2) | (flag << 1)`
//! - Locked   (`bit 0 == 1`): `(owner_tx_id << 2) | (prev_flag << 1) | 1`

use std::sync::atomic::{AtomicU64, Ordering};

const LOCK_BIT: u64 = 1;
const FLAG_BIT: u64 = 1 << 1;

/// Maximum representable 62-bit timestamp or transaction identifier (shared upper bound
/// across both 63-bit and 62-bit flag-packed metadata words).
pub(crate) const MAX_TIMESTAMP: u64 = u64::MAX >> 2;

/// Maximum representable 31-bit timestamp or thread-local transaction identifier for
/// packed 8-byte `u32` slots ([`TDartSlot`][super::slots::TDartSlot]).
///
/// SSER+ timestamps advance along causal chains (`clock + 1`), not globally across
/// independent transactions, so $2^{31} - 1 \approx 2.14 \times 10^9$ covers all
/// practical meshing workflows. Overflowing this bound panics rather than wrapping.
pub(crate) const MAX_TIMESTAMP_31: u64 = (1u64 << 31) - 1;

/// Returns `true` if `meta` currently represents an active write lock.
#[inline]
pub(crate) const fn is_locked(meta: u64) -> bool {
    (meta & LOCK_BIT) != 0
}

/// Extracts the 63-bit timestamp from an unlocked standard `meta` word.
#[inline]
pub(crate) const fn timestamp_of(meta: u64) -> u64 {
    meta >> 1
}

/// Encodes an unlocked standard `meta` word with the given timestamp.
#[inline]
pub(crate) const fn make_unlocked(timestamp: u64) -> u64 {
    debug_assert!(timestamp <= MAX_TIMESTAMP);
    timestamp << 1
}

/// Encodes a locked standard `meta` word owned by `tx_id`.
#[inline]
pub(crate) const fn make_locked(tx_id: u64) -> u64 {
    debug_assert!(tx_id != 0 && tx_id <= MAX_TIMESTAMP);
    (tx_id << 1) | LOCK_BIT
}

/// Attempts to acquire the write lock on a standard `meta` word for `tx_id`, returning
/// the previous unlocked timestamp on success or `None` if already locked or raced.
#[inline]
pub(crate) fn try_acquire_meta(meta: &AtomicU64, tx_id: u64) -> Option<u64> {
    let m = meta.load(Ordering::Acquire);
    if is_locked(m) {
        return None;
    }
    meta.compare_exchange(m, make_locked(tx_id), Ordering::AcqRel, Ordering::Relaxed)
        .ok()
        .map(timestamp_of)
}

/// Releases a standard `meta` write lock owned by `tx_id`, restoring `prev_timestamp`.
#[inline]
pub(crate) fn unlock_restore_meta(meta: &AtomicU64, tx_id: u64, prev_timestamp: u64) {
    debug_assert_eq!(meta.load(Ordering::Relaxed), make_locked(tx_id));
    meta.store(make_unlocked(prev_timestamp), Ordering::Release);
}

// -- 62-bit timestamp + 1-bit flag metadata helpers (`TBoolSlot`, `TVertex2`, `TVertex3`)

/// Extracts the packed 1-bit flag from a 62-bit metadata word.
#[inline]
pub(crate) const fn flag_of_62(meta: u64) -> bool {
    (meta & FLAG_BIT) != 0
}

/// Extracts the 62-bit timestamp from an unlocked flag-packed `meta` word.
#[inline]
pub(crate) const fn timestamp_of_62(meta: u64) -> u64 {
    meta >> 2
}

/// Encodes an unlocked flag-packed `meta` word with `(timestamp, flag)`.
#[inline]
pub(crate) const fn make_unlocked_62(timestamp: u64, flag: bool) -> u64 {
    debug_assert!(timestamp <= MAX_TIMESTAMP);
    (timestamp << 2) | ((flag as u64) << 1)
}

/// Encodes a locked flag-packed `meta` word owned by `tx_id`, preserving `prev_flag`
/// so rollback restores the exact pre-lock flag without extra storage.
#[inline]
pub(crate) const fn make_locked_62(tx_id: u64, prev_flag: bool) -> u64 {
    debug_assert!(tx_id != 0 && tx_id <= MAX_TIMESTAMP);
    (tx_id << 2) | ((prev_flag as u64) << 1) | LOCK_BIT
}

/// Attempts to acquire the write lock on a flag-packed `meta` word for `tx_id`,
/// preserving the existing flag bit and returning the previous unlocked timestamp.
#[inline]
pub(crate) fn try_acquire_meta_62(meta: &AtomicU64, tx_id: u64) -> Option<u64> {
    let m = meta.load(Ordering::Acquire);
    if is_locked(m) {
        return None;
    }
    let locked = make_locked_62(tx_id, flag_of_62(m));
    meta.compare_exchange(m, locked, Ordering::AcqRel, Ordering::Relaxed)
        .ok()
        .map(timestamp_of_62)
}

/// Releases a flag-packed `meta` write lock owned by `tx_id`, restoring `(prev_timestamp, prev_flag)`.
#[inline]
pub(crate) fn unlock_restore_meta_62(meta: &AtomicU64, tx_id: u64, prev_timestamp: u64) {
    let cur = meta.load(Ordering::Relaxed);
    let prev_flag = flag_of_62(cur);
    debug_assert_eq!(cur, make_locked_62(tx_id, prev_flag));
    meta.store(
        make_unlocked_62(prev_timestamp, prev_flag),
        Ordering::Release,
    );
}

/// Quiescently sets or clears the packed flag bit in a flag-packed `meta` word without
/// altering its version timestamp.
#[inline]
pub(crate) fn store_flag_atomic_62(meta: &AtomicU64, flag: bool) {
    if flag {
        meta.fetch_or(FLAG_BIT, Ordering::Release);
    } else {
        meta.fetch_and(!FLAG_BIT, Ordering::Release);
    }
}
