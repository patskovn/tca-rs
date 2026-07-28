use crate::StateProvider;
use crate::state_provider::BorrowedState;

pub struct StateMapper<State, MappedState, F>
where
    State: Send,
    MappedState: Send,
    F: Fn(&State) -> &MappedState + Clone + Send + 'static,
{
    parent: Box<dyn StateProvider<State = State> + Sync>,
    map: F,
    _phantom: std::marker::PhantomData<fn(State)>,
}

impl<State, MappedState, F> StateMapper<State, MappedState, F>
where
    State: Send,
    MappedState: Send,
    F: Fn(&State) -> &MappedState + Send + Clone,
{
    pub fn new(parent: Box<dyn StateProvider<State = State> + Sync>, map: F) -> Self {
        Self {
            parent,
            map,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<State, MappedState, F> StateProvider for StateMapper<State, MappedState, F>
where
    State: Send + 'static,
    MappedState: Send + 'static,
    F: Fn(&State) -> &MappedState + Clone + Send + 'static,
{
    type State = MappedState;

    fn state(&self) -> BorrowedState<'_, Self::State> {
        BorrowedState::map(self.parent.state(), self.map.clone())
    }
}

/// State projection that may be absent — backing for
/// [`Store::scope_if_some`](crate::Store::scope_if_some).
///
/// `scope_if_some` holds a read guard on the parent for as long as the scoped
/// store is alive, so no writer can run in between and the projection cannot
/// stop resolving once it has been checked.
pub struct OptionalStateMapper<State, MappedState, F>
where
    State: Send,
    MappedState: Send,
    F: Fn(&State) -> Option<&MappedState> + Clone + Send + 'static,
{
    parent: Box<dyn StateProvider<State = State> + Sync>,
    map: F,
    _phantom: std::marker::PhantomData<fn(State)>,
}

impl<State, MappedState, F> OptionalStateMapper<State, MappedState, F>
where
    State: Send,
    MappedState: Send,
    F: Fn(&State) -> Option<&MappedState> + Send + Clone,
{
    pub fn new(parent: Box<dyn StateProvider<State = State> + Sync>, map: F) -> Self {
        Self {
            parent,
            map,
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<State, MappedState, F> StateProvider for OptionalStateMapper<State, MappedState, F>
where
    State: Send + 'static,
    MappedState: Send + 'static,
    F: Fn(&State) -> Option<&MappedState> + Clone + Send + 'static,
{
    type State = MappedState;

    fn state(&self) -> BorrowedState<'_, Self::State> {
        BorrowedState::try_map(self.parent.state(), self.map.clone()).unwrap_or_else(|_| {
            unreachable!(
                "optional scope projection stopped resolving while its parent \
                 state guard was held; scope_if_some should have made this \
                 impossible"
            )
        })
    }
}
