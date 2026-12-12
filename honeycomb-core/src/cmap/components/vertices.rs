//! Dedicated flat SSER+ transactional vertex storages for 2D and 3D combinatorial maps.

use std::any::Any;

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use crate::attributes::{AttributeError, AttributeUpdate};
use crate::cmap::{DartIdType, VertexIdType};
use crate::geometry::{CoordsFloat, Vertex2, Vertex3};
use crate::stm::{
    SlotKey, StmClosureResult, Transaction, TransactionClosureResult, WritePayload, abort,
    slots::{TVertex2, TVertex3},
};

#[inline]
fn encode_v2<T: CoordsFloat>(val: Option<Vertex2<T>>) -> WritePayload {
    if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex2<f64>>>() {
        WritePayload::Vertex2F64(v)
    } else if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex2<f32>>>() {
        WritePayload::Vertex2F32(v)
    } else {
        WritePayload::VertexAny(Box::new(val))
    }
}

#[inline]
fn decode_v2<T: CoordsFloat>(payload: &WritePayload) -> Option<Vertex2<T>> {
    match payload {
        WritePayload::Vertex2F64(v) => *(v as &dyn Any)
            .downcast_ref::<Option<Vertex2<T>>>()
            .expect("mismatched f64 Vertex2 payload"),
        WritePayload::Vertex2F32(v) => *(v as &dyn Any)
            .downcast_ref::<Option<Vertex2<T>>>()
            .expect("mismatched f32 Vertex2 payload"),
        WritePayload::VertexAny(boxed) => *boxed
            .downcast_ref::<Option<Vertex2<T>>>()
            .expect("mismatched generic Vertex2 payload"),
        _ => unreachable!("mismatched WritePayload for Vertex2 slot"),
    }
}

#[inline]
fn take_v2<T: CoordsFloat>(payload: WritePayload) -> Option<Vertex2<T>> {
    match payload {
        WritePayload::Vertex2F64(v) => *(&v as &dyn Any)
            .downcast_ref::<Option<Vertex2<T>>>()
            .expect("mismatched f64 Vertex2 payload"),
        WritePayload::Vertex2F32(v) => *(&v as &dyn Any)
            .downcast_ref::<Option<Vertex2<T>>>()
            .expect("mismatched f32 Vertex2 payload"),
        WritePayload::VertexAny(boxed) => *boxed
            .downcast::<Option<Vertex2<T>>>()
            .expect("mismatched generic Vertex2 payload"),
        _ => unreachable!("mismatched WritePayload for Vertex2 slot"),
    }
}

#[inline]
fn encode_v3<T: CoordsFloat>(val: Option<Vertex3<T>>) -> WritePayload {
    if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex3<f64>>>() {
        WritePayload::Vertex3F64(v)
    } else if let Some(&v) = (&val as &dyn Any).downcast_ref::<Option<Vertex3<f32>>>() {
        WritePayload::Vertex3F32(v)
    } else {
        WritePayload::VertexAny(Box::new(val))
    }
}

#[inline]
fn decode_v3<T: CoordsFloat>(payload: &WritePayload) -> Option<Vertex3<T>> {
    match payload {
        WritePayload::Vertex3F64(v) => *(v as &dyn Any)
            .downcast_ref::<Option<Vertex3<T>>>()
            .expect("mismatched f64 Vertex3 payload"),
        WritePayload::Vertex3F32(v) => *(v as &dyn Any)
            .downcast_ref::<Option<Vertex3<T>>>()
            .expect("mismatched f32 Vertex3 payload"),
        WritePayload::VertexAny(boxed) => *boxed
            .downcast_ref::<Option<Vertex3<T>>>()
            .expect("mismatched generic Vertex3 payload"),
        _ => unreachable!("mismatched WritePayload for Vertex3 slot"),
    }
}

#[inline]
fn take_v3<T: CoordsFloat>(payload: WritePayload) -> Option<Vertex3<T>> {
    match payload {
        WritePayload::Vertex3F64(v) => *(&v as &dyn Any)
            .downcast_ref::<Option<Vertex3<T>>>()
            .expect("mismatched f64 Vertex3 payload"),
        WritePayload::Vertex3F32(v) => *(&v as &dyn Any)
            .downcast_ref::<Option<Vertex3<T>>>()
            .expect("mismatched f32 Vertex3 payload"),
        WritePayload::VertexAny(boxed) => *boxed
            .downcast::<Option<Vertex3<T>>>()
            .expect("mismatched generic Vertex3 payload"),
        _ => unreachable!("mismatched WritePayload for Vertex3 slot"),
    }
}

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
        let slot = &self.0[id as usize];
        t.read_map_slot(SlotKey::Vertex(id), || slot.load_consistent(), decode_v2)
    }

    pub fn write(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
        val: Vertex2<T>,
    ) -> StmClosureResult<Option<Vertex2<T>>> {
        let slot = &self.0[id as usize];
        t.exchange_map_slot(
            SlotKey::Vertex(id),
            encode_v2(Some(val)),
            || slot.load_consistent(),
            decode_v2,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    pub fn remove(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex2<T>>> {
        let slot = &self.0[id as usize];
        t.exchange_map_slot(
            SlotKey::Vertex(id),
            encode_v2::<T>(None),
            || slot.load_consistent(),
            decode_v2,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    pub fn clear_slot(&self, t: &mut Transaction, id: DartIdType) -> StmClosureResult<()> {
        self.remove(t, id)?;
        Ok(())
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
                let slot = &self.0[out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(out),
                    encode_v2(Some(v)),
                    |tx_id| slot.try_acquire(tx_id),
                    |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
                )?;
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
                let lhs_slot = &self.0[lhs_out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(lhs_out),
                    encode_v2(Some(lhs_val)),
                    |tx_id| lhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| lhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                let rhs_slot = &self.0[rhs_out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(rhs_out),
                    encode_v2(Some(rhs_val)),
                    |tx_id| rhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| rhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    #[inline]
    pub(crate) fn load_meta(&self, id: VertexIdType) -> u64 {
        self.0[id as usize].load_meta_acquire()
    }

    #[inline]
    pub(crate) fn commit_slot(&self, id: VertexIdType, payload: WritePayload, commit_ts: u64) {
        self.0[id as usize].commit_store(take_v2(payload), commit_ts);
    }

    #[inline]
    pub(crate) fn unlock_slot(&self, id: VertexIdType, tx_id: u64, prev_ts: u64) {
        self.0[id as usize].unlock_restore(tx_id, prev_ts);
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
        let slot = &self.0[id as usize];
        t.read_map_slot(SlotKey::Vertex(id), || slot.load_consistent(), decode_v3)
    }

    pub fn write(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
        val: Vertex3<T>,
    ) -> StmClosureResult<Option<Vertex3<T>>> {
        let slot = &self.0[id as usize];
        t.exchange_map_slot(
            SlotKey::Vertex(id),
            encode_v3(Some(val)),
            || slot.load_consistent(),
            decode_v3,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    pub fn remove(
        &self,
        t: &mut Transaction,
        id: VertexIdType,
    ) -> StmClosureResult<Option<Vertex3<T>>> {
        let slot = &self.0[id as usize];
        t.exchange_map_slot(
            SlotKey::Vertex(id),
            encode_v3::<T>(None),
            || slot.load_consistent(),
            decode_v3,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    pub fn clear_slot(&self, t: &mut Transaction, id: DartIdType) -> StmClosureResult<()> {
        self.remove(t, id)?;
        Ok(())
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
                let slot = &self.0[out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(out),
                    encode_v3(Some(v)),
                    |tx_id| slot.try_acquire(tx_id),
                    |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
                )?;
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
                let lhs_slot = &self.0[lhs_out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(lhs_out),
                    encode_v3(Some(lhs_val)),
                    |tx_id| lhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| lhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                let rhs_slot = &self.0[rhs_out as usize];
                t.write_map_slot(
                    SlotKey::Vertex(rhs_out),
                    encode_v3(Some(rhs_val)),
                    |tx_id| rhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| rhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    #[inline]
    pub(crate) fn load_meta(&self, id: VertexIdType) -> u64 {
        self.0[id as usize].load_meta_acquire()
    }

    #[inline]
    pub(crate) fn commit_slot(&self, id: VertexIdType, payload: WritePayload, commit_ts: u64) {
        self.0[id as usize].commit_store(take_v3(payload), commit_ts);
    }

    #[inline]
    pub(crate) fn unlock_slot(&self, id: VertexIdType, tx_id: u64, prev_ts: u64) {
        self.0[id as usize].unlock_restore(tx_id, prev_ts);
    }
}
