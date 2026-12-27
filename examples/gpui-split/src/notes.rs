//! The second tab: a note, and how long it is.

use tca::{Effect, Reducer};

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub text: String,
}

impl State {
    pub fn characters(&self) -> usize {
        self.text.chars().count()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    TextTyped(String),
    ClearTapped,
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::TextTyped(text) => {
                state.text.set(text);
            }
            Action::ClearTapped => {
                state.text.set(String::new());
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
    fn clearing_empties_the_note() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::TextTyped("héllo".into()), |state| {
            *state.text = "héllo".into();
        });
        assert_eq!(store.state().characters(), 5);
        store.send(Action::ClearTapped, |state| state.text.clear());
    }
}
