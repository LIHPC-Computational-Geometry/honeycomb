//! SSER+ 64-bit atomic metadata word helpers.
//!
//! Each transactional slot carries a single `AtomicU64` metadata word:
//! - Unlocked state (`bit 0 == 0`): `timestamp << 1` (63-bit version timestamp).
//! - Locked state   (`bit 0 == 1`): `(owner_tx_id << 1) | 1`.

use std::sync::atomic::{AtomicU64, Ordering};

const LOCK_BIT: u64 = 1;

/// Maximum representable 63-bit timestamp or transaction identifier.
pub(crate) const MAX_TIMESTAMP: u64 = u64::MAX >> 1;

/// Returns `true` if `meta` currently represents an active write lock.
#[inline]
pub(crate) const fn is_locked(meta: u64) -> bool {
    (meta & LOCK_BIT) != 0
}

/// Extracts the 63-bit timestamp from an unlocked `meta` word.
#[inline]
pub(crate) const fn timestamp_of(meta: u64) -> u64 {
    meta >> 1
}

/// Encodes an unlocked `meta` word with the given 63-bit `timestamp`.
#[inline]
pub(crate) const fn make_unlocked(timestamp: u64) -> u64 {
    debug_assert!(timestamp <= MAX_TIMESTAMP);
    timestamp << 1
}

/// Encodes a locked `meta` word owned by `tx_id`.
#[inline]
pub(crate) const fn make_locked(tx_id: u64) -> u64 {
    debug_assert!(tx_id != 0 && tx_id <= MAX_TIMESTAMP);
    (tx_id << 1) | LOCK_BIT
}

/// Attempts to acquire the write lock on `meta` for `tx_id`, returning the previous
/// unlocked timestamp on success or `None` if already locked or raced.
#[inline]
pub(crate) fn try_acquire_meta(meta: &AtomicU64, tx_id: u64) -> Option<u64> {
    let m = meta.load(Ordering::Acquire);
    if is_locked(m) {
        return None;
    }
    meta.compare_exchange(m, make_locked(tx_id), Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(timestamp_of)
}

/// Restores `meta` to its previous unlocked timestamp if still owned by `tx_id`.
#[inline]
pub(crate) fn unlock_restore_meta(meta: &AtomicU64, tx_id: u64, prev_timestamp: u64) {
    let _ = meta.compare_exchange(
        make_locked(tx_id),
        make_unlocked(prev_timestamp),
        Ordering::Release,
        Ordering::Relaxed,
    );
}
