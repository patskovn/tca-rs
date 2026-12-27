//! The two screens side by side: each with its own state and actions, and
//! this feature holding both.

use tca::{Effect, Reducer, ReducerExt, Scope, case, path};

use crate::{counter, todos};

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub counter: counter::State,
    pub todos: todos::State,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Counter(counter::Action),
    Todos(todos::Action),
}

/// What the bar above both screens shows: a little of each.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub count: i64,
    pub open: usize,
    pub done: usize,
}

impl State {
    pub fn summary(&self) -> Summary {
        Summary {
            count: self.counter.count.get(),
            open: self.todos.list.open(),
            done: self.todos.list.done(),
        }
    }
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        Scope::at(
            path!(State.counter),
            case!(Action::Counter),
            counter::Feature,
        )
        .then(Scope::at(
            path!(State.todos),
            case!(Action::Todos),
            todos::Feature,
        ))
        .reduce(state, action)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tca::TestStore;

    #[test]
    fn each_screens_actions_reach_its_own_state() {
        let mut store = TestStore::new(Feature, State::default());

        store.send(Action::Counter(counter::Action::IncrementTapped), |state| {
            *state.counter.count = 1;
        });
        store.send(
            Action::Todos(todos::Action::DraftTyped("a".into())),
            |state| {
                *state.todos.draft = "a".into();
            },
        );

        assert_eq!(
            store.state().summary(),
            Summary {
                count: 1,
                open: 0,
                done: 0
            }
        );
    }
}
