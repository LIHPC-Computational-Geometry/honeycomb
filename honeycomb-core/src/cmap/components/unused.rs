use std::{
    ops::{Index, IndexMut},
    slice::Iter,
};

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use rustc_hash::FxHashMap;

use crate::stm::{
    StmClosureResult, Transaction,
    meta::{is_locked, timestamp_of_62},
    slots::TBoolSlot,
};

use super::identifiers::DartIdType;

/// Unused dart tracking structure backed by flat inline SSER+ [`TBoolSlot`]s.
pub struct UnusedDarts(Vec<TBoolSlot>);

#[allow(unused)]
impl UnusedDarts {
    #[cfg(not(feature = "par-internals"))]
    /// Constructor
    pub fn new(n_darts: usize) -> Self {
        Self((0..n_darts).map(|_| TBoolSlot::new(false)).collect())
    }

    #[cfg(feature = "par-internals")]
    /// Constructor
    pub fn new(n_darts: usize) -> Self {
        Self(
            (0..n_darts)
                .into_par_iter()
                .map(|_| TBoolSlot::new(false))
                .collect(),
        )
    }

    #[cfg(not(feature = "par-internals"))]
    /// Extend internal storage capacity
    pub fn extend_with(&mut self, len: usize, val: bool) {
        self.0.extend((0..len).map(|_| TBoolSlot::new(val)));
    }

    #[cfg(feature = "par-internals")]
    /// Extend internal storage capacity
    pub fn extend_with(&mut self, len: usize, val: bool) {
        self.0
            .par_extend((0..len).into_par_iter().map(|_| TBoolSlot::new(val)));
    }

    /// Return internal storage length
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> Iter<'_, TBoolSlot> {
        self.0.iter()
    }

    #[cfg(feature = "par-internals")]
    pub fn par_iter(&self) -> rayon::slice::Iter<'_, TBoolSlot> {
        self.0.par_iter()
    }

    /// Read the unused mark of `dart_id` transactionally.
    pub fn read_tx(&self, t: &mut Transaction, dart_id: DartIdType) -> StmClosureResult<bool> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self.0[dart_id as usize];
        t.read_unused(dart_id, || slot.load_consistent())
    }

    /// Write the unused mark of `dart_id` transactionally.
    pub fn write_tx(
        &self,
        t: &mut Transaction,
        dart_id: DartIdType,
        val: bool,
    ) -> StmClosureResult<()> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self.0[dart_id as usize];
        t.write_unused(
            dart_id,
            val,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    /// Exchange the unused mark of `dart_id` transactionally, returning the previous value.
    pub fn exchange_tx(
        &self,
        t: &mut Transaction,
        dart_id: DartIdType,
        val: bool,
    ) -> StmClosureResult<bool> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self.0[dart_id as usize];
        t.exchange_unused(
            dart_id,
            val,
            || slot.load_locked(),
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    #[inline]
    pub(crate) fn validate_reads(
        &self,
        reads: &FxHashMap<DartIdType, u64>,
        writes: &FxHashMap<DartIdType, (bool, u64)>,
    ) -> bool {
        if reads.is_empty() {
            return true;
        }
        let has_writes = !writes.is_empty();
        for (&dart, &read_ts) in reads {
            if has_writes && let Some(&(_, prev_ts)) = writes.get(&dart) {
                if prev_ts != read_ts {
                    return false;
                }
            } else {
                let meta = self.0[dart as usize].load_meta_acquire();
                if is_locked(meta) || timestamp_of_62(meta) != read_ts {
                    return false;
                }
            }
        }
        true
    }

    #[inline]
    pub(crate) fn commit_writes(
        &self,
        writes: &mut FxHashMap<DartIdType, (bool, u64)>,
        commit_ts: u64,
    ) {
        for (dart, (val, _)) in writes.drain() {
            self.0[dart as usize].commit_store(val, commit_ts);
        }
    }

    #[inline]
    pub(crate) fn unlock_writes(
        &self,
        writes: &mut FxHashMap<DartIdType, (bool, u64)>,
        tx_id: u64,
    ) {
        for (dart, (_, prev_ts)) in writes.drain() {
            self.0[dart as usize].unlock_restore(tx_id, prev_ts);
        }
    }
}

impl Index<DartIdType> for UnusedDarts {
    type Output = TBoolSlot;

    fn index(&self, dart_id: DartIdType) -> &Self::Output {
        &self.0[dart_id as usize]
    }
}

impl IndexMut<DartIdType> for UnusedDarts {
    fn index_mut(&mut self, dart_id: DartIdType) -> &mut Self::Output {
        &mut self.0[dart_id as usize]
    }
}
