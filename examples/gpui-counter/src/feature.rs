//! The feature itself: its state, what can happen to it, and what each of
//! those does. Nothing here knows about GPUI, and all of it is tested with
//! `TestStore`, without a window or an executor.

use tca::{Effect, Reducer};

use crate::typed::Typed;

#[derive(Default, Clone, PartialEq, Debug)]
pub struct State {
    pub name: Typed,
    pub count: i64,
}

impl State {
    pub fn greeting(&self) -> String {
        match self.name.text().trim() {
            "" => "Type your name".to_owned(),
            name => format!("Hello, {name}!"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// The text field now holds this.
    NameTyped(String),
    IncrementTapped,
    ResetTapped,
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::NameTyped(name) => state.name.typed(name),
            Action::IncrementTapped => state.count += 1,
            Action::ResetTapped => {
                state.count = 0;
                // The reducer changing what a text field shows.
                state.name.set("");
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
    fn typing_a_name_changes_the_greeting() {
        let mut store = TestStore::new(Feature, State::default());
        assert_eq!(store.state().greeting(), "Type your name");

        store.send(Action::NameTyped("Ada".into()), |state| {
            state.name.typed("Ada".into());
        });

        assert_eq!(store.state().greeting(), "Hello, Ada!");
        store.finish();
    }

    #[test]
    fn the_button_counts() {
        let mut store = TestStore::new(Feature, State::default());

        store.send(Action::IncrementTapped, |state| state.count = 1);
        store.send(Action::IncrementTapped, |state| state.count = 2);

        store.finish();
    }

    #[test]
    fn resetting_clears_the_count_and_the_name() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::NameTyped("Ada".into()), |state| {
            state.name.typed("Ada".into());
        });
        store.send(Action::IncrementTapped, |state| state.count = 1);

        store.send(Action::ResetTapped, |state| {
            state.count = 0;
            state.name.set("");
        });

        assert_eq!(store.state().name.text(), "");
        store.finish();
    }
}
