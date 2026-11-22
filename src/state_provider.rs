use std::sync::Arc;

/// A borrowed view of a store's state.
///
/// Holding one keeps a read lock on the store, so the engine cannot apply the
/// next action until it is dropped. Take it, read what you need, and let it go
/// — in particular, never hold one across an `.await`.
pub type BorrowedState<'a, State> = parking_lot::MappedRwLockReadGuard<'a, State>;

/// Something state can be read from: a store. Not intended to be implemented
/// outside this crate.
#[doc(hidden)]
pub trait StateProvider: Send {
    type State;

    fn state(&self) -> BorrowedState<'_, Self::State>;
}

impl<T> StateProvider for Arc<T>
where
    T: StateProvider + Sync,
{
    type State = T::State;

    fn state(&self) -> BorrowedState<'_, Self::State> {
        T::state(self)
    }
}
