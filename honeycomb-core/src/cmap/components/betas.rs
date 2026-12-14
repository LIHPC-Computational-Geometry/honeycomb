use std::ops::{Index, IndexMut};

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use rustc_hash::FxHashMap;

use crate::cmap::{LinkError, NULL_DART_ID};
use crate::stm::{
    StmClosureResult, Transaction, TransactionClosureResult, abort,
    meta::{is_locked, timestamp_of},
    slots::TDartSlot,
    transaction::unpack_beta_key,
};

use super::identifiers::DartIdType;

/// Beta functions storage backed by flat inline SSER+ [`TDartSlot`]s.
///
/// `N` is the number of beta functions stored, including `B0`. This means that, for example,
/// a 2-map will have a `BetaFunctions<3>` object field.
pub struct BetaFunctions<const N: usize>(Vec<[TDartSlot; N]>);

#[allow(unused)]
impl<const N: usize> BetaFunctions<N> {
    #[cfg(not(feature = "par-internals"))]
    /// Constructor
    pub fn new(n_darts: usize) -> Self {
        Self(
            (0..n_darts)
                .map(|_| std::array::from_fn(|_| TDartSlot::new(NULL_DART_ID)))
                .collect(),
        )
    }

    #[cfg(feature = "par-internals")]
    /// Constructor
    pub fn new(n_darts: usize) -> Self {
        Self(
            (0..n_darts)
                .into_par_iter()
                .map(|_| std::array::from_fn(|_| TDartSlot::new(NULL_DART_ID)))
                .collect(),
        )
    }

    #[cfg(not(feature = "par-internals"))]
    /// Extend internal storage capacity
    pub fn extend(&mut self, len: usize) {
        self.0
            .extend((0..len).map(|_| std::array::from_fn(|_| TDartSlot::new(NULL_DART_ID))));
    }

    #[cfg(feature = "par-internals")]
    /// Extend internal storage capacity
    pub fn extend(&mut self, len: usize) {
        self.0.par_extend(
            (0..len)
                .into_par_iter()
                .map(|_| std::array::from_fn(|_| TDartSlot::new(NULL_DART_ID))),
        );
    }

    /// Return internal storage capacity
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Read beta image `beta(dart_id)` transactionally.
    pub fn read_tx(
        &self,
        t: &mut Transaction,
        beta: u8,
        dart_id: DartIdType,
    ) -> StmClosureResult<DartIdType> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self[(beta, dart_id)];
        t.read_beta(beta, dart_id, || slot.load_consistent())
    }

    /// Write beta image `beta(dart_id) = val` transactionally.
    pub fn write_tx(
        &self,
        t: &mut Transaction,
        beta: u8,
        dart_id: DartIdType,
        val: DartIdType,
    ) -> StmClosureResult<()> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self[(beta, dart_id)];
        t.write_beta(
            beta,
            dart_id,
            val,
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    /// Exchange beta image `beta(dart_id)` transactionally, returning the previous value.
    pub fn exchange_tx(
        &self,
        t: &mut Transaction,
        beta: u8,
        dart_id: DartIdType,
        val: DartIdType,
    ) -> StmClosureResult<DartIdType> {
        t.debug_assert_owns(std::ptr::from_ref(self) as usize);
        let slot = &self[(beta, dart_id)];
        t.exchange_beta(
            beta,
            dart_id,
            val,
            || slot.load_consistent(),
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    #[inline]
    pub(crate) fn validate_reads(
        &self,
        reads: &FxHashMap<u64, u64>,
        writes: &FxHashMap<u64, (DartIdType, u64)>,
    ) -> bool {
        if reads.is_empty() {
            return true;
        }
        let has_writes = !writes.is_empty();
        for (&key, &read_ts) in reads {
            if has_writes && let Some(&(_, prev_ts)) = writes.get(&key) {
                if prev_ts != read_ts {
                    return false;
                }
            } else {
                let (beta, dart) = unpack_beta_key(key);
                let meta = self[(beta, dart)].load_meta_acquire();
                if is_locked(meta) || timestamp_of(meta) != read_ts {
                    return false;
                }
            }
        }
        true
    }

    #[inline]
    pub(crate) fn commit_writes(
        &self,
        writes: &mut FxHashMap<u64, (DartIdType, u64)>,
        commit_ts: u64,
    ) {
        for (key, (val, _)) in writes.drain() {
            let (beta, dart) = unpack_beta_key(key);
            self[(beta, dart)].commit_store(val, commit_ts);
        }
    }

    #[inline]
    pub(crate) fn unlock_writes(&self, writes: &mut FxHashMap<u64, (DartIdType, u64)>, tx_id: u64) {
        for (key, (_, prev_ts)) in writes.drain() {
            let (beta, dart) = unpack_beta_key(key);
            self[(beta, dart)].unlock_restore(tx_id, prev_ts);
        }
    }
}

impl<const N: usize> Index<(u8, DartIdType)> for BetaFunctions<N> {
    type Output = TDartSlot;

    fn index(&self, (beta_id, dart_id): (u8, DartIdType)) -> &Self::Output {
        &self.0[dart_id as usize][beta_id as usize]
    }
}

impl<const N: usize> IndexMut<(u8, DartIdType)> for BetaFunctions<N> {
    fn index_mut(&mut self, (beta_id, dart_id): (u8, DartIdType)) -> &mut Self::Output {
        &mut self.0[dart_id as usize][beta_id as usize]
    }
}

// link / unlink methods

impl<const N: usize> BetaFunctions<N> {
    /// 1-link operation.
    pub fn one_link_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
        rd: DartIdType,
    ) -> TransactionClosureResult<(), LinkError> {
        let b1ld = self.exchange_tx(t, 1, ld, rd)?;
        let b0rd = self.exchange_tx(t, 0, rd, ld)?;

        if b1ld != NULL_DART_ID {
            return abort(LinkError::NonFreeBase(1, ld, rd));
        }
        if b0rd != NULL_DART_ID {
            return abort(LinkError::NonFreeImage(0, ld, rd));
        }

        Ok(())
    }

    /// 2-link operation.
    pub fn two_link_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
        rd: DartIdType,
    ) -> TransactionClosureResult<(), LinkError> {
        let b2ld = self.exchange_tx(t, 2, ld, rd)?;
        let b2rd = self.exchange_tx(t, 2, rd, ld)?;

        if b2ld != NULL_DART_ID {
            return abort(LinkError::NonFreeBase(2, ld, rd));
        }
        if b2rd != NULL_DART_ID {
            return abort(LinkError::NonFreeImage(2, ld, rd));
        }

        Ok(())
    }

    /// 3-link operation.
    pub fn three_link_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
        rd: DartIdType,
    ) -> TransactionClosureResult<(), LinkError> {
        let b3ld = self.exchange_tx(t, 3, ld, rd)?;
        let b3rd = self.exchange_tx(t, 3, rd, ld)?;

        if b3ld != NULL_DART_ID {
            return abort(LinkError::NonFreeBase(3, ld, rd));
        }
        if b3rd != NULL_DART_ID {
            return abort(LinkError::NonFreeImage(3, ld, rd));
        }

        Ok(())
    }

    /// 1-unlink operation.
    pub fn one_unlink_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
    ) -> TransactionClosureResult<DartIdType, LinkError> {
        let rd = self.exchange_tx(t, 1, ld, NULL_DART_ID)?;
        if rd == NULL_DART_ID {
            return abort(LinkError::AlreadyFree(1, ld));
        }
        self.write_tx(t, 0, rd, NULL_DART_ID)?;
        Ok(rd)
    }

    /// 2-unlink operation.
    pub fn two_unlink_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
    ) -> TransactionClosureResult<DartIdType, LinkError> {
        let rd = self.exchange_tx(t, 2, ld, NULL_DART_ID)?;
        if rd == NULL_DART_ID {
            return abort(LinkError::AlreadyFree(2, ld));
        }
        self.write_tx(t, 2, rd, NULL_DART_ID)?;
        Ok(rd)
    }

    /// 3-unlink operation.
    pub fn three_unlink_core(
        &self,
        t: &mut Transaction,
        ld: DartIdType,
    ) -> TransactionClosureResult<DartIdType, LinkError> {
        let rd = self.exchange_tx(t, 3, ld, NULL_DART_ID)?;
        if rd == NULL_DART_ID {
            return abort(LinkError::AlreadyFree(3, ld));
        }
        self.write_tx(t, 3, rd, NULL_DART_ID)?;
        Ok(rd)
    }
}
