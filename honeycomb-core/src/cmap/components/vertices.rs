//! Dedicated flat SSER+ transactional vertex storages for 2D and 3D combinatorial maps.

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use rustc_hash::FxHashMap;

use crate::attributes::{AttributeError, AttributeUpdate};
use crate::cmap::{DartIdType, VertexIdType};
use crate::geometry::{CoordsFloat, Vertex2, Vertex3};
use crate::stm::{
    StmClosureResult, Timestamp, Transaction, TransactionClosureResult, VertexWrite, abort,
    meta::{is_locked, timestamp_of_62},
    slots::{TVertex2, TVertex3, VertexSlot},
};

/// Dedicated flat transactional storage for 2D vertices (`Vertex2<T>`).
pub struct VertexStorage2<T: CoordsFloat>(Vec<TVertex2<T>>);

impl<T: CoordsFloat> VertexStorage2<T> {
    #[cfg(not(feature = "par-internals"))]
    pub fn new(length: usize) -> Self {
        Self((0..length).map(|_| TVertex2::new(None)).collect())
    }

    #[cfg(feature = "par-internals")]
    pub fn new(length: usize) -> Self {
        Self(
            (0..length)
                .into_par_iter()
                .map(|_| TVertex2::new(None))
                .collect(),
        )
    }

    #[cfg(not(feature = "par-internals"))]
    pub fn extend(&mut self, length: usize) {
        self.0.extend((0..length).map(|_| TVertex2::new(None)));
    }

    #[cfg(feature = "par-internals")]
    pub fn extend(&mut self, length: usize) {
        self.0
            .par_extend((0..length).into_par_iter().map(|_| TVertex2::new(None)));
    }

    pub(crate) fn set_atomic(&self, id: usize, val: Vertex2<T>) {
        self.0[id].write_atomic(Some(val));
    }

    pub fn n_attributes(&self) -> usize {
        self.0.iter().filter(|v| v.is_present_atomic()).count()
    }

    pub fn read(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex2<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.read_vertex(id, &self.0[id as usize])
    }

    pub fn write(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
        val: Vertex2<T>,
    ) -> StmClosureResult<Option<Vertex2<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.exchange_vertex(id, &self.0[id as usize], Some(val))
    }

    pub fn remove(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex2<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.exchange_vertex(id, &self.0[id as usize], None)
    }

    pub fn clear_slot(&self, t: &mut Transaction, id: DartIdType) -> StmClosureResult<()> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.write_vertex(id, &self.0[id as usize], None)
    }

    pub fn merge(
        &self,
        t: &mut Transaction,
        out: DartIdType,
        lhs_inp: DartIdType,
        rhs_inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_inp, rhs_inp);
        let new_v = match (self.remove(t, lhs_inp)?, self.remove(t, rhs_inp)?) {
            (Some(v1), Some(v2)) => AttributeUpdate::merge(v1, v2),
            (Some(v), None) | (None, Some(v)) => AttributeUpdate::merge_incomplete(v),
            (None, None) => AttributeUpdate::merge_from_none(),
        };
        match new_v {
            Ok(v) => {
                t.write_vertex(out, &self.0[out as usize], Some(v))?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    pub fn split(
        &self,
        t: &mut Transaction,
        lhs_out: DartIdType,
        rhs_out: DartIdType,
        inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_out, rhs_out);
        let res = if let Some(val) = self.remove(t, inp)? {
            AttributeUpdate::split(val)
        } else {
            AttributeUpdate::split_from_none()
        };
        match res {
            Ok((lhs_val, rhs_val)) => {
                t.write_vertex(lhs_out, &self.0[lhs_out as usize], Some(lhs_val))?;
                t.write_vertex(rhs_out, &self.0[rhs_out as usize], Some(rhs_val))?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    #[inline]
    pub(crate) fn validate_reads(
        &self,
        reads: &FxHashMap<VertexIdType, Timestamp>,
        writes: &FxHashMap<VertexIdType, VertexWrite>,
    ) -> bool {
        if reads.is_empty() {
            return true;
        }
        let has_writes = !writes.is_empty();
        for (&vid, &read_ts) in reads {
            if has_writes && let Some((_, prev_ts)) = writes.get(&vid) {
                if *prev_ts != read_ts {
                    return false;
                }
            } else {
                let meta = self.0[vid as usize].load_meta_acquire();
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
        writes: &mut FxHashMap<VertexIdType, VertexWrite>,
        commit_ts: Timestamp,
    ) {
        for (vid, (payload, _)) in writes.drain() {
            self.0[vid as usize].commit_store(TVertex2::<T>::take_payload(payload), commit_ts);
        }
    }

    #[inline]
    pub(crate) fn unlock_writes(
        &self,
        writes: &mut FxHashMap<VertexIdType, VertexWrite>,
        tx_id: u64,
    ) {
        for (vid, (_, prev_ts)) in writes.drain() {
            self.0[vid as usize].unlock_restore(tx_id, prev_ts);
        }
    }
}

/// Dedicated flat transactional storage for 3D vertices (`Vertex3<T>`).
pub struct VertexStorage3<T: CoordsFloat>(Vec<TVertex3<T>>);

impl<T: CoordsFloat> VertexStorage3<T> {
    #[cfg(not(feature = "par-internals"))]
    pub fn new(length: usize) -> Self {
        Self((0..length).map(|_| TVertex3::new(None)).collect())
    }

    #[cfg(feature = "par-internals")]
    pub fn new(length: usize) -> Self {
        Self(
            (0..length)
                .into_par_iter()
                .map(|_| TVertex3::new(None))
                .collect(),
        )
    }

    #[cfg(not(feature = "par-internals"))]
    pub fn extend(&mut self, length: usize) {
        self.0.extend((0..length).map(|_| TVertex3::new(None)));
    }

    #[cfg(feature = "par-internals")]
    pub fn extend(&mut self, length: usize) {
        self.0
            .par_extend((0..length).into_par_iter().map(|_| TVertex3::new(None)));
    }

    pub(crate) fn set_atomic(&self, id: usize, val: Vertex3<T>) {
        self.0[id].write_atomic(Some(val));
    }

    pub fn n_attributes(&self) -> usize {
        self.0.iter().filter(|v| v.is_present_atomic()).count()
    }

    pub fn read(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex3<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.read_vertex(id, &self.0[id as usize])
    }

    pub fn write(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
        val: Vertex3<T>,
    ) -> StmClosureResult<Option<Vertex3<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.exchange_vertex(id, &self.0[id as usize], Some(val))
    }

    pub fn remove(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex3<T>>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.exchange_vertex(id, &self.0[id as usize], None)
    }

    pub fn clear_slot(&self, t: &mut Transaction, id: DartIdType) -> StmClosureResult<()> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.write_vertex(id, &self.0[id as usize], None)
    }

    pub fn merge(
        &self,
        t: &mut Transaction,
        out: DartIdType,
        lhs_inp: DartIdType,
        rhs_inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_inp, rhs_inp);
        let new_v = match (self.remove(t, lhs_inp)?, self.remove(t, rhs_inp)?) {
            (Some(v1), Some(v2)) => AttributeUpdate::merge(v1, v2),
            (Some(v), None) | (None, Some(v)) => AttributeUpdate::merge_incomplete(v),
            (None, None) => AttributeUpdate::merge_from_none(),
        };
        match new_v {
            Ok(v) => {
                t.write_vertex(out, &self.0[out as usize], Some(v))?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    pub fn split(
        &self,
        t: &mut Transaction,
        lhs_out: DartIdType,
        rhs_out: DartIdType,
        inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_out, rhs_out);
        let res = if let Some(val) = self.remove(t, inp)? {
            AttributeUpdate::split(val)
        } else {
            AttributeUpdate::split_from_none()
        };
        match res {
            Ok((lhs_val, rhs_val)) => {
                t.write_vertex(lhs_out, &self.0[lhs_out as usize], Some(lhs_val))?;
                t.write_vertex(rhs_out, &self.0[rhs_out as usize], Some(rhs_val))?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    #[inline]
    pub(crate) fn validate_reads(
        &self,
        reads: &FxHashMap<VertexIdType, Timestamp>,
        writes: &FxHashMap<VertexIdType, VertexWrite>,
    ) -> bool {
        if reads.is_empty() {
            return true;
        }
        let has_writes = !writes.is_empty();
        for (&vid, &read_ts) in reads {
            if has_writes && let Some((_, prev_ts)) = writes.get(&vid) {
                if *prev_ts != read_ts {
                    return false;
                }
            } else {
                let meta = self.0[vid as usize].load_meta_acquire();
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
        writes: &mut FxHashMap<VertexIdType, VertexWrite>,
        commit_ts: Timestamp,
    ) {
        for (vid, (payload, _)) in writes.drain() {
            self.0[vid as usize].commit_store(TVertex3::<T>::take_payload(payload), commit_ts);
        }
    }

    #[inline]
    pub(crate) fn unlock_writes(
        &self,
        writes: &mut FxHashMap<VertexIdType, VertexWrite>,
        tx_id: u64,
    ) {
        for (vid, (_, prev_ts)) in writes.drain() {
            self.0[vid as usize].unlock_restore(tx_id, prev_ts);
        }
    }
}
