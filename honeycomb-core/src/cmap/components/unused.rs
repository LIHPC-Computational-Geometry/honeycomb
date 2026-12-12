use std::{
    ops::{Index, IndexMut},
    slice::Iter,
};

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use crate::stm::{SlotKey, StmClosureResult, Transaction, WritePayload, slots::TBoolSlot};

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
        let slot = &self.0[dart_id as usize];
        t.read_map_slot(
            SlotKey::Unused(dart_id),
            || slot.load_consistent(),
            |payload| match *payload {
                WritePayload::Unused(v) => v,
                _ => unreachable!("mismatched WritePayload for Unused slot"),
            },
        )
    }

    /// Write the unused mark of `dart_id` transactionally.
    pub fn write_tx(
        &self,
        t: &mut Transaction,
        dart_id: DartIdType,
        val: bool,
    ) -> StmClosureResult<()> {
        let slot = &self.0[dart_id as usize];
        t.write_map_slot(
            SlotKey::Unused(dart_id),
            WritePayload::Unused(val),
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
        let slot = &self.0[dart_id as usize];
        t.exchange_map_slot(
            SlotKey::Unused(dart_id),
            WritePayload::Unused(val),
            || slot.load_consistent(),
            |payload| match *payload {
                WritePayload::Unused(v) => v,
                _ => unreachable!("mismatched WritePayload for Unused slot"),
            },
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    #[inline]
    pub(crate) fn load_meta(&self, dart_id: DartIdType) -> u64 {
        self.0[dart_id as usize].load_meta_acquire()
    }

    #[inline]
    pub(crate) fn commit_slot(&self, dart_id: DartIdType, val: bool, commit_ts: u64) {
        self.0[dart_id as usize].commit_store(val, commit_ts);
    }

    #[inline]
    pub(crate) fn unlock_slot(&self, dart_id: DartIdType, tx_id: u64, prev_ts: u64) {
        self.0[dart_id as usize].unlock_restore(tx_id, prev_ts);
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
