//! The window's tabs: the two screens side by side in one, a note in the
//! other, and which of them is showing.
//!
//! Both tabs' states are here all the time, so what is in a tab is still
//! there when it is come back to.

use tca::{Effect, Reducer, ReducerExt, Scope, case, path};

use crate::{app, notes, page, rows};

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum Tab {
    #[default]
    Split,
    Notes,
    Rows,
    Page,
}

impl Tab {
    /// In the order the bar shows them.
    pub const ALL: [Tab; 4] = [Tab::Split, Tab::Notes, Tab::Rows, Tab::Page];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Split => "Split",
            Tab::Notes => "Notes",
            Tab::Rows => "Rows",
            Tab::Page => "Page",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .expect("every tab is in the bar")
    }
}

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    pub tab: Tab,
    pub split: app::State,
    pub notes: notes::State,
    pub rows: rows::State,
    pub page: page::State,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    TabSelected(Tab),
    Split(app::Action),
    Notes(notes::Action),
    Rows(rows::Action),
    Page(page::Action),
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        Scope::at(path!(State.split), case!(Action::Split), app::Feature)
            .then(Scope::at(
                path!(State.notes),
                case!(Action::Notes),
                notes::Feature,
            ))
            .then(Scope::at(
                path!(State.rows),
                case!(Action::Rows),
                rows::Feature,
            ))
            .then(Scope::at(
                path!(State.page),
                case!(Action::Page),
                page::Feature,
            ))
            .or_else(|state: &mut State, action| {
                match action {
                    Action::TabSelected(tab) => {
                        state.tab.set(tab);
                    }
                    Action::Split(_) | Action::Notes(_) | Action::Rows(_) | Action::Page(_) => {
                        unreachable!("claimed by a scope")
                    }
                }
                Effect::none()
            })
            .reduce(state, action)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::counter;
    use tca::TestStore;

    #[test]
    fn what_is_in_a_tab_is_there_when_it_is_come_back_to() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(
            Action::Split(app::Action::Counter(counter::Action::IncrementTapped)),
            |state| *state.split.counter.count = 1,
        );
        store.send(Action::TabSelected(Tab::Notes), |state| {
            *state.tab = Tab::Notes;
        });
        store.send(
            Action::Notes(notes::Action::TextTyped("hi".into())),
            |state| {
                *state.notes.text = "hi".into();
            },
        );
        store.send(Action::TabSelected(Tab::Split), |state| {
            *state.tab = Tab::Split;
        });
        assert_eq!(store.state().split.counter.count, 1);
        assert_eq!(*store.state().notes.text, "hi");
    }

    #[test]
    fn choosing_the_tab_that_is_showing_changes_nothing() {
        let mut store = TestStore::new(Feature, State::default());
        let before = store.state().tab.revision();
        store.send(Action::TabSelected(Tab::Split), |_| {});
        assert_eq!(store.state().tab.revision(), before);
    }
}
