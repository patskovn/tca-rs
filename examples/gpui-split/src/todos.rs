//! The right screen: a field to write something to do in, and the list it
//! is added to. The list is a feature of its own (`todo_list.rs`).

use tca::{Effect, Reducer, ReducerExt, Scope, case, path};

use crate::todo_list;

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub draft: String,
    pub list: todo_list::State,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    DraftTyped(String),
    AddTapped,
    List(todo_list::Action),
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        Scope::at(path!(State.list), case!(Action::List), todo_list::Feature)
            .or_else(|state: &mut State, action| {
                match action {
                    Action::DraftTyped(text) => {
                        state.draft.set(text);
                    }
                    Action::AddTapped => {
                        let title = state.draft.trim().to_owned();
                        if !title.is_empty() {
                            state.list.add(title);
                            state.draft.clear();
                        }
                    }
                    Action::List(_) => unreachable!("claimed by the scope"),
                }
                Effect::none()
            })
            .reduce(state, action)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tca::TestStore;

    fn typed(store: &mut TestStore<Feature>, text: &str) {
        store.send(Action::DraftTyped(text.into()), |state| {
            *state.draft = text.into();
        });
    }

    #[test]
    fn adding_takes_the_draft_and_empties_it() {
        let mut store = TestStore::new(Feature, State::default());
        typed(&mut store, "  milk ");
        store.send(Action::AddTapped, |state| {
            state.list.add("milk".into());
            state.draft.clear();
        });
        assert_eq!(store.state().list.items[0].title, "milk");
    }

    #[test]
    fn an_empty_draft_adds_nothing() {
        let mut store = TestStore::new(Feature, State::default());
        typed(&mut store, "   ");
        store.send(Action::AddTapped, |_| {});
    }

    #[test]
    fn the_lists_actions_reach_the_list() {
        let mut store = TestStore::new(Feature, State::default());
        typed(&mut store, "milk");
        store.send(Action::AddTapped, |state| {
            state.list.add("milk".into());
            state.draft.clear();
        });
        store.send(Action::List(todo_list::Action::Toggled(0)), |state| {
            state.list.items[0].done = true;
        });
    }

    #[test]
    fn typing_leaves_the_list_alone() {
        let mut store = TestStore::new(Feature, State::default());
        let before = store.state().list.items.revision();
        typed(&mut store, "x");
        assert_eq!(store.state().list.items.revision(), before);
    }
}
