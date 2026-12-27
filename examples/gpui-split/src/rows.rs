//! A long list: a hundred thousand rows, one of which may be chosen.
//!
//! The feature holds every row. Its view draws the few that are showing.
//!
//! The rows have text of differing lengths under their titles, some none
//! and some a paragraph, so that they are of differing heights.

use tca::{Effect, Reducer};

/// How many rows there are.
pub const COUNT: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: u64,
    pub title: String,
    /// What is written under the title: nothing, or up to five sentences.
    pub body: String,
}

/// Text for a row, the same each time for the same row.
fn body(id: u64) -> String {
    const WORDS: [&str; 16] = [
        "the", "store", "sends", "an", "action", "and", "each", "view", "reads", "its", "state",
        "when", "a", "reducer", "writes", "it",
    ];
    // A small generator of numbers that look random: the rows need not
    // differ in any way that matters, only in length.
    let mut seed = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let sentences = next() % 6;
    let mut body = String::new();
    for _ in 0..sentences {
        let words = 4 + next() % 12;
        for word in 0..words {
            let chosen = WORDS[(next() % WORDS.len() as u64) as usize];
            if word == 0 {
                if !body.is_empty() {
                    body.push(' ');
                }
                body.push_str(&chosen[..1].to_uppercase());
                body.push_str(&chosen[1..]);
            } else {
                body.push(' ');
                body.push_str(chosen);
            }
        }
        body.push('.');
    }
    body
}

#[tca::state]
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub items: Vec<Row>,
    /// The id of the row that is chosen.
    pub chosen: Option<u64>,
}

impl Default for State {
    fn default() -> Self {
        let items: Vec<Row> = (0..COUNT as u64)
            .map(|id| Row {
                id,
                title: format!("Row {}", id + 1),
                body: body(id),
            })
            .collect();
        Self {
            items: items.into(),
            chosen: None.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Chooses the row, or lets go of it if it is the one chosen.
    RowTapped(u64),
}

pub struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::RowTapped(id) => {
                let chosen = (*state.chosen != Some(id)).then_some(id);
                state.chosen.set(chosen);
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
    fn the_rows_have_text_of_differing_lengths() {
        let lengths: std::collections::BTreeSet<usize> = (0..50).map(|id| body(id).len()).collect();

        assert!(lengths.contains(&0) && lengths.len() > 10);
        assert_eq!(body(7), body(7));
    }

    #[test]
    fn tapping_a_row_chooses_it_and_tapping_it_again_lets_go() {
        let mut store = TestStore::new(Feature, State::default());

        store.send(Action::RowTapped(7), |state| {
            state.chosen.set(Some(7));
        });
        store.send(Action::RowTapped(9), |state| {
            state.chosen.set(Some(9));
        });
        store.send(Action::RowTapped(9), |state| {
            state.chosen.set(None);
        });
    }
}
