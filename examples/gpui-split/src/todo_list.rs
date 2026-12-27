//! The list of things to do: what is on it, ticking them off, removing them.
//!
//! It knows nothing of how things get onto it. The feature that holds it
//! (`todos.rs`) adds to it.

use tca::{Effect, Reducer};

#[derive(Debug, Clone, PartialEq)]
pub struct Todo {
    pub id: u64,
    pub title: String,
    pub done: bool,
}

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub items: Vec<Todo>,
    /// No view shows it.
    #[untracked]
    next_id: u64,
}

impl State {
    /// Puts something new at the end of the list. For the parent feature:
    /// the list has no action that adds.
    pub fn add(&mut self, title: String) {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Todo {
            id,
            title,
            done: false,
        });
    }

    pub fn done(&self) -> usize {
        self.items.iter().filter(|todo| todo.done).count()
    }

    pub fn open(&self) -> usize {
        self.items.len() - self.done()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Toggled(u64),
    RemoveTapped(u64),
    ClearDoneTapped,
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            // Each looks before it borrows the list to change it: borrowing
            // it that way is what wakes the list's view.
            Action::Toggled(id) => {
                if let Some(at) = state.items.iter().position(|todo| todo.id == id) {
                    let todo = &mut state.items[at];
                    todo.done = !todo.done;
                }
            }
            Action::RemoveTapped(id) => {
                if state.items.iter().any(|todo| todo.id == id) {
                    state.items.retain(|todo| todo.id != id);
                }
            }
            Action::ClearDoneTapped => {
                if state.done() > 0 {
                    state.items.retain(|todo| !todo.done);
                }
            }
        }
        Effect::none()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use tca::TestStore;

    fn listed(titles: &[&str]) -> State {
        let mut state = State::default();
        for title in titles {
            state.add((*title).to_owned());
        }
        state
    }

    #[test]
    fn adding_gives_each_its_own_id() {
        let state = listed(&["a", "b"]);
        let ids: Vec<_> = state.items.iter().map(|todo| todo.id).collect();
        assert_eq!(ids, [0, 1]);
        assert_eq!((state.open(), state.done()), (2, 0));
    }

    #[test]
    fn toggling_removing_and_clearing() {
        let mut store = TestStore::new(Feature, listed(&["a", "b", "c"]));

        store.send(Action::Toggled(1), |state| state.items[1].done = true);
        assert_eq!((store.state().open(), store.state().done()), (2, 1));

        store.send(Action::RemoveTapped(0), |state| {
            state.items.remove(0);
        });
        store.send(Action::ClearDoneTapped, |state| {
            state.items.remove(0);
        });
        assert_eq!(store.state().items.len(), 1);
        assert_eq!(store.state().items[0].title, "c");
    }
}
