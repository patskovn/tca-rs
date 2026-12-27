//! A page of mixed content, longer than the window: labels and buttons.
//!
//! The buttons are counted, so that there is something for them to do.

use tca::{Effect, Reducer};

/// How many buttons the page has.
pub const BUTTONS: usize = 5;

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    /// How many times each button has been pressed.
    pub presses: [u32; BUTTONS],
    /// The button pressed last.
    pub last: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ButtonTapped(usize),
    ResetTapped,
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::ButtonTapped(button) => {
                state.presses[button] += 1;
                state.last.set(Some(button));
            }
            Action::ResetTapped => {
                state.presses.set([0; BUTTONS]);
                state.last.set(None);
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
    fn a_button_is_counted_and_reset_forgets() {
        let mut store = TestStore::new(Feature, State::default());

        store.send(Action::ButtonTapped(2), |state| {
            state.presses[2] = 1;
            state.last.set(Some(2));
        });
        store.send(Action::ButtonTapped(2), |state| state.presses[2] = 2);
        store.send(Action::ResetTapped, |state| {
            state.presses.set([0; BUTTONS]);
            state.last.set(None);
        });
    }
}
