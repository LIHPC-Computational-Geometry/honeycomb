//! Attribute storage structures
//!
//! This module contains all code used to describe custom collections used to store attributes
//! (see [`AttributeBind`], [`AttributeUpdate`]).

use std::any::{Any, TypeId};

use num_traits::ToPrimitive;
#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use crate::attributes::{
    AttributeBind, AttributeError, AttributeStorage, AttributeUpdate, UnknownAttributeStorage,
};
use crate::cmap::{DartIdType, OrbitPolicy};
use crate::stm::{
    SlotKey, SserpTarget, StmClosureResult, Transaction, TransactionClosureResult, WritePayload,
    abort, slots::TAttr,
};

#[inline]
pub(crate) const fn orbit_bucket(orbit: &OrbitPolicy) -> u8 {
    match orbit {
        OrbitPolicy::Vertex | OrbitPolicy::VertexLinear => 0,
        OrbitPolicy::Edge => 1,
        OrbitPolicy::Face | OrbitPolicy::FaceLinear => 2,
        OrbitPolicy::Volume | OrbitPolicy::VolumeLinear => 3,
        OrbitPolicy::Custom(_) => 4,
    }
}

/// Custom storage structure
///
/// **This structure is not meant to be used directly** but with the [`AttributeBind`] trait.
///
/// The structure is used to store user-defined attributes using a vector of inline SSER+
/// transactional `Option<T>` slots.
///
/// # Generics
///
/// - `T: AttributeBind + AttributeUpdate` -- Type of the stored attributes.
///
#[derive(Debug)]
pub struct AttrSparseVec<T: AttributeBind + AttributeUpdate> {
    /// Inner inline transactional storage.
    data: Vec<TAttr<T>>,
}

impl<A: AttributeBind + AttributeUpdate> AttrSparseVec<A> {
    #[allow(dead_code)]
    pub(crate) fn set_atomic(&self, id: usize, val: A) {
        self.data[id].write_atomic(Some(val));
    }

    #[inline]
    fn slot_key(id: u32) -> SlotKey {
        SlotKey::Attribute {
            bucket: orbit_bucket(&A::BIND_POLICY),
            type_id: TypeId::of::<A>(),
            id,
        }
    }

    #[inline]
    fn decode_payload(payload: &WritePayload) -> Option<A> {
        match payload {
            WritePayload::Attribute(boxed) => *boxed
                .downcast_ref::<Option<A>>()
                .expect("E: mismatched attribute payload type"),
            _ => unreachable!("mismatched WritePayload for Attribute slot"),
        }
    }
}

unsafe impl<A: AttributeBind + AttributeUpdate> Send for AttrSparseVec<A> {}
unsafe impl<A: AttributeBind + AttributeUpdate> Sync for AttrSparseVec<A> {}

impl<A: AttributeBind + AttributeUpdate> SserpTarget for AttrSparseVec<A> {
    fn load_meta(&self, key: &SlotKey) -> u64 {
        let SlotKey::Attribute { id, .. } = *key else {
            unreachable!("unsupported SlotKey for AttrSparseVec")
        };
        UnknownAttributeStorage::load_meta(self, id)
    }

    fn commit_slot(&self, key: &SlotKey, payload: WritePayload, commit_ts: u64) {
        let (SlotKey::Attribute { id, .. }, WritePayload::Attribute(val)) = (*key, payload) else {
            unreachable!("mismatched SlotKey and WritePayload for AttrSparseVec")
        };
        UnknownAttributeStorage::commit_slot(self, id, val, commit_ts);
    }

    fn unlock_slot(&self, key: &SlotKey, tx_id: u64, prev_ts: u64) {
        let SlotKey::Attribute { id, .. } = *key else {
            unreachable!("unsupported SlotKey for AttrSparseVec")
        };
        UnknownAttributeStorage::unlock_slot(self, id, tx_id, prev_ts);
    }
}

impl<A: AttributeBind + AttributeUpdate> UnknownAttributeStorage for AttrSparseVec<A> {
    #[cfg(not(feature = "par-internals"))]
    fn new(length: usize) -> Self
    where
        Self: Sized,
    {
        Self {
            data: (0..length).map(|_| TAttr::new(None)).collect(),
        }
    }

    #[cfg(feature = "par-internals")]
    fn new(length: usize) -> Self
    where
        Self: Sized,
    {
        Self {
            data: (0..length)
                .into_par_iter()
                .map(|_| TAttr::new(None))
                .collect(),
        }
    }

    #[cfg(not(feature = "par-internals"))]
    fn extend(&mut self, length: usize) {
        self.data.extend((0..length).map(|_| TAttr::new(None)));
    }

    #[cfg(feature = "par-internals")]
    fn extend(&mut self, length: usize) {
        self.data
            .par_extend((0..length).into_par_iter().map(|_| TAttr::new(None)));
    }

    fn clear_slot(&self, t: &mut Transaction, id: DartIdType) -> StmClosureResult<()> {
        self.remove(t, A::IdentifierType::from(id))?;
        Ok(())
    }

    fn n_attributes(&self) -> usize {
        self.data
            .iter()
            .filter(|v| v.read_atomic().is_some())
            .count()
    }

    fn merge(
        &self,
        t: &mut Transaction,
        out: DartIdType,
        lhs_inp: DartIdType,
        rhs_inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_inp, rhs_inp);
        let lhs_slot = &self.data[lhs_inp as usize];
        let lhs = t.exchange_map_slot(
            Self::slot_key(lhs_inp),
            WritePayload::Attribute(Box::new(Option::<A>::None)),
            || lhs_slot.load_consistent(),
            Self::decode_payload,
            |tx_id| lhs_slot.try_acquire(tx_id),
            |tx_id, prev_ts| lhs_slot.unlock_restore(tx_id, prev_ts),
        )?;
        let rhs_slot = &self.data[rhs_inp as usize];
        let rhs = t.exchange_map_slot(
            Self::slot_key(rhs_inp),
            WritePayload::Attribute(Box::new(Option::<A>::None)),
            || rhs_slot.load_consistent(),
            Self::decode_payload,
            |tx_id| rhs_slot.try_acquire(tx_id),
            |tx_id, prev_ts| rhs_slot.unlock_restore(tx_id, prev_ts),
        )?;
        let new_v = match (lhs, rhs) {
            (Some(v1), Some(v2)) => AttributeUpdate::merge(v1, v2),
            (Some(v), None) | (None, Some(v)) => AttributeUpdate::merge_incomplete(v),
            (None, None) => AttributeUpdate::merge_from_none(),
        };
        match new_v {
            Ok(v) => {
                let out_slot = &self.data[out as usize];
                t.write_map_slot(
                    Self::slot_key(out),
                    WritePayload::Attribute(Box::new(Some(v))),
                    |tx_id| out_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| out_slot.unlock_restore(tx_id, prev_ts),
                )?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    fn split(
        &self,
        t: &mut Transaction,
        lhs_out: DartIdType,
        rhs_out: DartIdType,
        inp: DartIdType,
    ) -> TransactionClosureResult<(), AttributeError> {
        assert_ne!(lhs_out, rhs_out);
        let inp_slot = &self.data[inp as usize];
        let old = t.exchange_map_slot(
            Self::slot_key(inp),
            WritePayload::Attribute(Box::new(Option::<A>::None)),
            || inp_slot.load_consistent(),
            Self::decode_payload,
            |tx_id| inp_slot.try_acquire(tx_id),
            |tx_id, prev_ts| inp_slot.unlock_restore(tx_id, prev_ts),
        )?;
        let res = if let Some(val) = old {
            AttributeUpdate::split(val)
        } else {
            AttributeUpdate::split_from_none()
        };
        match res {
            Ok((lhs_val, rhs_val)) => {
                let lhs_slot = &self.data[lhs_out as usize];
                t.write_map_slot(
                    Self::slot_key(lhs_out),
                    WritePayload::Attribute(Box::new(Some(lhs_val))),
                    |tx_id| lhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| lhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                let rhs_slot = &self.data[rhs_out as usize];
                t.write_map_slot(
                    Self::slot_key(rhs_out),
                    WritePayload::Attribute(Box::new(Some(rhs_val))),
                    |tx_id| rhs_slot.try_acquire(tx_id),
                    |tx_id, prev_ts| rhs_slot.unlock_restore(tx_id, prev_ts),
                )?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }

    fn load_meta(&self, id: u32) -> u64 {
        self.data[id as usize].load_meta_acquire()
    }

    fn commit_slot(&self, id: u32, value: Box<dyn Any + Send + Sync>, commit_ts: u64) {
        let val = *value
            .downcast::<Option<A>>()
            .expect("E: attribute commit type mismatch");
        self.data[id as usize].commit_store(val, commit_ts);
    }

    fn unlock_slot(&self, id: u32, tx_id: u64, prev_ts: u64) {
        self.data[id as usize].unlock_restore(tx_id, prev_ts);
    }
}

impl<A: AttributeBind + AttributeUpdate> AttributeStorage<A> for AttrSparseVec<A> {
    fn write(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
        val: A,
    ) -> StmClosureResult<Option<A>> {
        let idx = id.to_u32().unwrap();
        let slot = &self.data[idx as usize];
        t.exchange_map_slot(
            Self::slot_key(idx),
            WritePayload::Attribute(Box::new(Some(val))),
            || slot.load_consistent(),
            Self::decode_payload,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    fn read(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
    ) -> StmClosureResult<Option<A>> {
        let idx = id.to_u32().unwrap();
        let slot = &self.data[idx as usize];
        t.read_map_slot(
            Self::slot_key(idx),
            || slot.load_consistent(),
            Self::decode_payload,
        )
    }

    fn remove(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
    ) -> StmClosureResult<Option<A>> {
        let idx = id.to_u32().unwrap();
        let slot = &self.data[idx as usize];
        t.exchange_map_slot(
            Self::slot_key(idx),
            WritePayload::Attribute(Box::new(Option::<A>::None)),
            || slot.load_consistent(),
            Self::decode_payload,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }
}
