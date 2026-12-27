//! The left screen: a number, and buttons that change it.

use tca::{Effect, Reducer};

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub count: i64,
}

// Named for what the user did, as actions are: here that is all taps.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    IncrementTapped,
    DecrementTapped,
    ResetTapped,
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::IncrementTapped => state.count += 1,
            Action::DecrementTapped => state.count -= 1,
            // Written only if it is not nought already.
            Action::ResetTapped => {
                state.count.set(0);
            }
        }
        Effect::none()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tca::TestStore;

    #[test]
    fn the_buttons_move_the_count() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::IncrementTapped, |state| *state.count = 1);
        store.send(Action::IncrementTapped, |state| *state.count = 2);
        store.send(Action::DecrementTapped, |state| *state.count = 1);
        store.send(Action::ResetTapped, |state| *state.count = 0);
    }
}
