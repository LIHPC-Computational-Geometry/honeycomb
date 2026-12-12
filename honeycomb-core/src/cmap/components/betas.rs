use std::ops::{Index, IndexMut};

#[cfg(feature = "par-internals")]
use rayon::prelude::*;

use crate::cmap::{LinkError, NULL_DART_ID};
use crate::stm::{
    SlotKey, StmClosureResult, Transaction, TransactionClosureResult, WritePayload, abort,
    slots::TDartSlot,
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
        let slot = &self[(beta, dart_id)];
        t.read_map_slot(
            SlotKey::Beta {
                beta,
                dart: dart_id,
            },
            || slot.load_consistent(),
            |payload| match *payload {
                WritePayload::Beta(v) => v,
                _ => unreachable!("mismatched WritePayload for Beta slot"),
            },
        )
    }

    /// Write beta image `beta(dart_id) = val` transactionally.
    pub fn write_tx(
        &self,
        t: &mut Transaction,
        beta: u8,
        dart_id: DartIdType,
        val: DartIdType,
    ) -> StmClosureResult<()> {
        let slot = &self[(beta, dart_id)];
        t.write_map_slot(
            SlotKey::Beta {
                beta,
                dart: dart_id,
            },
            WritePayload::Beta(val),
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
        let slot = &self[(beta, dart_id)];
        t.exchange_map_slot(
            SlotKey::Beta {
                beta,
                dart: dart_id,
            },
            WritePayload::Beta(val),
            || slot.load_consistent(),
            |payload| match *payload {
                WritePayload::Beta(v) => v,
                _ => unreachable!("mismatched WritePayload for Beta slot"),
            },
            |tx_id| slot.try_acquire(tx_id),
            |tx_id, prev_ts| slot.unlock_restore(tx_id, prev_ts),
        )
    }

    #[inline]
    pub(crate) fn load_meta(&self, beta: u8, dart_id: DartIdType) -> u64 {
        self[(beta, dart_id)].load_meta_acquire()
    }

    #[inline]
    pub(crate) fn commit_slot(
        &self,
        beta: u8,
        dart_id: DartIdType,
        val: DartIdType,
        commit_ts: u64,
    ) {
        self[(beta, dart_id)].commit_store(val, commit_ts);
    }

    #[inline]
    pub(crate) fn unlock_slot(&self, beta: u8, dart_id: DartIdType, tx_id: u64, prev_ts: u64) {
        self[(beta, dart_id)].unlock_restore(tx_id, prev_ts);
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
