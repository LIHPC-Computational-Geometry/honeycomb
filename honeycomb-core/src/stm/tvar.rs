//! Transactional variable (`TVar`) and control block definitions.

use std::any::Any;
use std::cmp;
use std::fmt::{self, Debug};
use std::marker::PhantomData;
use std::sync::Arc;

use parking_lot::RwLock;

use super::Transaction;
use super::result::StmClosureResult;

/// Type-erased storage control block for a [`TVar`].
///
/// The control block is accessed from other threads directly whereas [`TVar`]
/// is a type-safe wrapper around it.
pub struct VarControlBlock {
    /// The inner value of the variable, shared through an `Arc` and protected by a `RwLock`.
    ///
    /// The `Arc` pointer identity is also used by transactions to detect concurrent changes.
    pub(crate) value: RwLock<Arc<dyn Any + Send + Sync>>,
}

impl VarControlBlock {
    /// Create a new `VarControlBlock` initialized with `val`.
    pub(crate) fn new<T>(val: T) -> Arc<VarControlBlock>
    where
        T: Any + Sync + Send,
    {
        Arc::new(VarControlBlock {
            value: RwLock::new(Arc::new(val)),
        })
    }

    fn get_address(&self) -> usize {
        std::ptr::from_ref::<VarControlBlock>(self) as usize
    }
}

impl PartialEq for VarControlBlock {
    fn eq(&self, other: &Self) -> bool {
        self.get_address() == other.get_address()
    }
}

impl Eq for VarControlBlock {}

impl Ord for VarControlBlock {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.get_address().cmp(&other.get_address())
    }
}

impl PartialOrd for VarControlBlock {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A variable that can be accessed within an STM [`Transaction`].
#[derive(Clone)]
pub struct TVar<T> {
    /// The control block storing the type-erased value.
    control_block: Arc<VarControlBlock>,

    /// Marker preserving the concrete type `T`.
    _marker: PhantomData<T>,
}

impl<T> TVar<T>
where
    T: Any + Sync + Send + Clone,
{
    /// Create a new `TVar` initialized with `val`.
    #[must_use]
    pub fn new(val: T) -> TVar<T> {
        TVar {
            control_block: VarControlBlock::new(val),
            _marker: PhantomData,
        }
    }

    /// Reads a value atomically, without starting a transaction.
    ///
    /// It is semantically equivalent to:
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// atomically(&(), |trans| var.read(trans));
    /// ```
    ///
    /// but more efficient. Returns a clone of the stored value.
    ///
    /// <div class="warning">
    ///
    /// This method should not be used inside transactions.
    ///
    /// </div>
    #[allow(clippy::missing_panics_doc)]
    #[must_use]
    pub fn read_atomic(&self) -> T {
        let val = self.read_ref_atomic();

        (&*val as &dyn Any)
            .downcast_ref::<T>()
            .expect("wrong type in TVar<T>")
            .clone()
    }

    /// Writes a value atomically, without starting a transaction.
    ///
    /// It is semantically equivalent to:
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// atomically(&(), |trans| var.write(trans, 1));
    /// ```
    ///
    /// but more efficient.
    ///
    /// <div class="warning">
    ///
    /// This method should not be used inside transactions.
    ///
    /// </div>
    pub fn write_atomic(&self, value: T) {
        let mut val = self.control_block.value.write();
        *val = Arc::new(value);
    }

    /// Read a value atomically and return its shared type-erased reference.
    ///
    /// This is mostly used internally, avoiding cloning the inner value.
    #[must_use]
    pub fn read_ref_atomic(&self) -> Arc<dyn Any + Send + Sync> {
        self.control_block.value.read().clone()
    }

    /// Read the variable within a transaction.
    ///
    /// Equivalent to `transaction.read(self)`.
    #[allow(clippy::missing_errors_doc)]
    pub fn read(&self, transaction: &mut Transaction) -> StmClosureResult<T> {
        transaction.read(self)
    }

    /// Write a new value to the variable within a transaction.
    ///
    /// Equivalent to `transaction.write(self, value)`.
    #[allow(clippy::missing_errors_doc)]
    pub fn write(&self, transaction: &mut Transaction, value: T) -> StmClosureResult<()> {
        transaction.write(self, value)
    }

    /// Modify the content of a `TVar` in place within a transaction.
    ///
    /// Prefer this method over calling `read` then `write` for performance.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(21);
    /// atomically(&(), |trans| var.modify(trans, |x| x * 2));
    /// assert_eq!(var.read_atomic(), 42);
    /// ```
    #[allow(clippy::missing_errors_doc)]
    pub fn modify<F>(&self, transaction: &mut Transaction, f: F) -> StmClosureResult<()>
    where
        F: FnOnce(T) -> T,
    {
        transaction.modify(self, f)
    }

    /// Replace the value of a `TVar` with a new one, returning the old value.
    ///
    /// Prefer this method over calling `read` then `write` for performance.
    ///
    /// ```
    /// # use honeycomb_core::stm::*;
    /// let var = TVar::new(0);
    /// let x = atomically(&(), |trans| var.exchange(trans, 42));
    /// assert_eq!(x, 0);
    /// assert_eq!(var.read_atomic(), 42);
    /// ```
    #[allow(clippy::missing_errors_doc)]
    pub fn exchange(&self, transaction: &mut Transaction, value: T) -> StmClosureResult<T> {
        transaction.exchange(self, value)
    }

    /// Check if two `TVar`s refer to the same underlying variable.
    #[must_use]
    pub fn ref_eq(this: &TVar<T>, other: &TVar<T>) -> bool {
        Arc::ptr_eq(&this.control_block, &other.control_block)
    }

    /// Access the underlying control block of the variable.
    #[must_use]
    pub(crate) fn control_block(&self) -> &Arc<VarControlBlock> {
        &self.control_block
    }
}

impl<T> Default for TVar<T>
where
    T: Any + Sync + Send + Clone + Default,
{
    fn default() -> Self {
        Self::new(T::default())
    }
}

/// Debug output for a `TVar`.
///
/// Note that this does not print the state transactionally; running `atomically` inside
/// a running transaction panics, so `fmt` uses [`TVar::read_atomic`].
impl<T> Debug for TVar<T>
where
    T: Any + Sync + Send + Clone + Debug,
{
    #[inline(never)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        let x = self.read_atomic();
        f.debug_struct("TVar").field("value", &x).finish()
    }
}
