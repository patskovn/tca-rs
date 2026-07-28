/// A borrowed view of a store's state.
///
/// Holding one keeps a read lock on the store, so the engine cannot apply the
/// next action until it is dropped. Take it, read what you need, and let it go
/// — in particular, never hold one across an `.await`.
pub type BorrowedState<'a, State> = parking_lot::MappedRwLockReadGuard<'a, State>;

/// Internal plumbing for [`Store::scope`](crate::Store::scope). Not intended to
/// be implemented outside this crate.
#[doc(hidden)]
pub trait StateProvider: Send {
    type State;

    fn state(&self) -> BorrowedState<'_, Self::State>;
}

#[doc(hidden)]
pub struct AnyStateProvider<State> {
    value: Box<dyn StateProvider<State = State> + Sync>,
}

impl<State: Send> AnyStateProvider<State> {
    pub fn new(value: Box<dyn StateProvider<State = State> + Sync>) -> Self {
        Self { value }
    }
}

impl<State: Send> StateProvider for AnyStateProvider<State> {
    type State = State;

    fn state(&self) -> BorrowedState<'_, Self::State> {
        self.value.state()
    }
}
