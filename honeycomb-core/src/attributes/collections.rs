//! Attribute storage structures
//!
//! This module contains all code used to describe custom collections used to store attributes
//! (see [`AttributeBind`], [`AttributeUpdate`]).

use num_traits::ToPrimitive;
#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use crate::attributes::{
    AttributeBind, AttributeError, AttributeStorage, AttributeUpdate, UnknownAttributeStorage,
    UnknownAttributeStorageStm,
};
use crate::cmap::DartIdType;
use crate::stm::{
    AttrReadMap, AttrWriteLog, MapLogs, SserpTarget, SserpTargetInternal, StmClosureResult,
    Timestamp, Transaction, TransactionClosureResult, TypedAttrWriteLog, abort,
    meta::{is_locked, timestamp_of},
    slots::TAttr,
};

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
}

unsafe impl<A: AttributeBind + AttributeUpdate> Send for AttrSparseVec<A> {}
unsafe impl<A: AttributeBind + AttributeUpdate> Sync for AttrSparseVec<A> {}

// Enables driving standalone `AttrSparseVec<A>` instances directly through `atomically`
// (used by attribute unit tests in `honeycomb-core` and downstream crates such as
// `honeycomb-kernels`).
impl<A: AttributeBind + AttributeUpdate> SserpTargetInternal for AttrSparseVec<A> {
    fn validate_reads(&self, logs: &MapLogs) -> bool {
        for log in logs.attrs.values() {
            if !UnknownAttributeStorageStm::validate_reads(self, &log.reads, &*log.writes) {
                return false;
            }
        }
        true
    }

    fn commit_writes(&self, logs: &mut MapLogs, commit_ts: Timestamp) {
        for log in logs.attrs.values_mut() {
            if !log.writes.is_empty() {
                UnknownAttributeStorageStm::commit_writes(self, &mut *log.writes, commit_ts);
            }
        }
    }

    fn unlock_writes(&self, logs: &mut MapLogs, tx_id: u64) {
        for log in logs.attrs.values_mut() {
            if !log.writes.is_empty() {
                UnknownAttributeStorageStm::unlock_writes(self, &mut *log.writes, tx_id);
            }
        }
    }

    #[cfg(debug_assertions)]
    fn owns_component(&self, addr: usize) -> bool {
        std::ptr::from_ref(self) as usize == addr
    }
}

impl<A: AttributeBind + AttributeUpdate> SserpTarget for AttrSparseVec<A> {}

impl<A: AttributeBind + AttributeUpdate> UnknownAttributeStorageStm for AttrSparseVec<A> {
    fn validate_reads(&self, reads: &AttrReadMap, writes: &dyn AttrWriteLog) -> bool {
        if reads.is_empty() {
            return true;
        }
        if writes.is_empty() {
            for (&id, &read_ts) in reads {
                let meta = self.data[id as usize].load_meta_acquire();
                if is_locked(meta) || timestamp_of(meta) != read_ts {
                    return false;
                }
            }
            return true;
        }
        let typed = writes
            .as_any()
            .downcast_ref::<TypedAttrWriteLog<A>>()
            .expect("E: attribute validate_reads type mismatch");
        for (&id, &read_ts) in reads {
            if let Some(&(_, prev_ts)) = typed.entries.get(&id) {
                if prev_ts != read_ts {
                    return false;
                }
            } else {
                let meta = self.data[id as usize].load_meta_acquire();
                if is_locked(meta) || timestamp_of(meta) != read_ts {
                    return false;
                }
            }
        }
        true
    }

    fn commit_writes(&self, writes: &mut dyn AttrWriteLog, commit_ts: Timestamp) {
        let typed = writes
            .as_any_mut()
            .downcast_mut::<TypedAttrWriteLog<A>>()
            .expect("E: attribute commit_writes type mismatch");
        for (id, (val, _)) in typed.entries.drain() {
            self.data[id as usize].commit_store(val, commit_ts);
        }
    }

    fn unlock_writes(&self, writes: &mut dyn AttrWriteLog, tx_id: u64) {
        let typed = writes
            .as_any_mut()
            .downcast_mut::<TypedAttrWriteLog<A>>()
            .expect("E: attribute unlock_writes type mismatch");
        for (id, (_, prev_ts)) in typed.entries.drain() {
            self.data[id as usize].unlock_restore(tx_id, prev_ts);
        }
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
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        t.write_attr(id, &self.data[id as usize], None)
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
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let lhs = t.exchange_attr(lhs_inp, &self.data[lhs_inp as usize], None)?;
        let rhs = t.exchange_attr(rhs_inp, &self.data[rhs_inp as usize], None)?;
        let new_v = match (lhs, rhs) {
            (Some(v1), Some(v2)) => AttributeUpdate::merge(v1, v2),
            (Some(v), None) | (None, Some(v)) => AttributeUpdate::merge_incomplete(v),
            (None, None) => AttributeUpdate::merge_from_none(),
        };
        match new_v {
            Ok(v) => {
                t.write_attr(out, &self.data[out as usize], Some(v))?;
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
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let old = t.exchange_attr(inp, &self.data[inp as usize], None)?;
        let res = if let Some(val) = old {
            AttributeUpdate::split(val)
        } else {
            AttributeUpdate::split_from_none()
        };
        match res {
            Ok((lhs_val, rhs_val)) => {
                t.write_attr(lhs_out, &self.data[lhs_out as usize], Some(lhs_val))?;
                t.write_attr(rhs_out, &self.data[rhs_out as usize], Some(rhs_val))?;
                Ok(())
            }
            Err(e) => abort(e),
        }
    }
}

impl<A: AttributeBind + AttributeUpdate> AttributeStorage<A> for AttrSparseVec<A> {
    fn write(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
        val: A,
    ) -> StmClosureResult<Option<A>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let idx = id.to_u32().unwrap();
        t.exchange_attr(idx, &self.data[idx as usize], Some(val))
    }

    fn read(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
    ) -> StmClosureResult<Option<A>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let idx = id.to_u32().unwrap();
        t.read_attr(idx, &self.data[idx as usize])
    }

    fn remove(
        &self,
        t: &mut Transaction,
        id: <A as AttributeBind>::IdentifierType,
    ) -> StmClosureResult<Option<A>> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let idx = id.to_u32().unwrap();
        t.exchange_attr(idx, &self.data[idx as usize], None)
    }
}
