//! A child placed in its parent by a key path and a case path: the reducer
//! is scoped with them, and so is the store.

use std::time::Duration;

use tca::{CasePath, Effect, KeyPath, Reducer, ReducerExt, Scope, Store, TestStore, case, path};

mod counter {
    use tca::{Effect, Reducer};

    #[derive(Debug, Default, Clone, PartialEq)]
    pub struct State {
        pub count: i32,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub enum Action {
        Increment,
        IncrementLater,
    }

    pub struct Feature;

    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Increment => {
                    state.count += 1;
                    Effect::none()
                }
                Action::IncrementLater => Effect::send(Action::Increment),
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Panels {
    left: counter::State,
    right: counter::State,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct State {
    title: String,
    top: counter::State,
    panels: Panels,
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Top(counter::Action),
    Left(counter::Action),
    Right(counter::Action),
    Renamed(String),
}

/// Each child's place, said once and used by the reducer and by the views.
const TOP: (
    KeyPath<State, counter::State>,
    CasePath<Action, counter::Action>,
) = (path!(State.top), case!(Action::Top));
const LEFT: (
    KeyPath<State, counter::State>,
    CasePath<Action, counter::Action>,
) = (path!(State.panels.left), case!(Action::Left));
const RIGHT: (
    KeyPath<State, counter::State>,
    CasePath<Action, counter::Action>,
) = (path!(State.panels.right), case!(Action::Right));

struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        Scope::at(TOP.0, TOP.1, counter::Feature)
            .then(Scope::at(LEFT.0, LEFT.1, counter::Feature))
            .then(Scope::at(RIGHT.0, RIGHT.1, counter::Feature))
            .or_else(|state: &mut State, action| {
                if let Action::Renamed(title) = action {
                    state.title = title;
                }
                Effect::none()
            })
            .reduce(state, action)
    }
}

async fn settled<T>(mut changes: tokio::sync::watch::Receiver<T>, done: impl Fn(&T) -> bool) {
    let wait = async {
        while !done(&changes.borrow_and_update()) {
            changes.changed().await.expect("the store stopped");
        }
    };
    tokio::time::timeout(Duration::from_secs(2), wait)
        .await
        .expect("the state never got there");
}

#[tokio::test]
async fn a_scope_at_a_path_reduces_the_child_it_leads_to() {
    let mut store = TestStore::new(Feature, State::default());

    store.send(Action::Top(counter::Action::Increment), |state| {
        state.top.count = 1;
    });
    store.send(Action::Right(counter::Action::Increment), |state| {
        state.panels.right.count = 1;
    });
    store.send(Action::Renamed("a".into()), |state| {
        state.title = "a".into();
    });
}

#[tokio::test]
async fn a_scope_at_a_path_sends_the_childs_effects_back_as_its_case() {
    let mut store = TestStore::new(Feature, State::default());

    store.send(Action::Left(counter::Action::IncrementLater), |_| {});
    store.receive(Action::Left(counter::Action::Increment), |state| {
        state.panels.left.count = 1;
    });
    store.finish();
}

#[tokio::test]
async fn a_store_scoped_at_a_path_reads_the_child_and_sends_its_case() {
    let store = Store::new(Feature, State::default());
    let left = store.scope_at(LEFT.0, LEFT.1);
    let right = store.scope_at(RIGHT.0, RIGHT.1);

    left.send(counter::Action::Increment);
    left.send(counter::Action::Increment);
    right.send(counter::Action::Increment);

    settled(store.observe_map(State::clone), |state| {
        state.panels.left.count == 2 && state.panels.right.count == 1
    })
    .await;

    assert_eq!(left.state().count, 2);
    assert_eq!(right.state().count, 1);
    assert_eq!(store.state().top.count, 0);
}

#[tokio::test]
async fn a_store_scoped_at_a_path_is_the_store_scoped_by_hand() {
    let store = Store::new(Feature, State::default());
    let at = store.scope_at(path!(State.top), case!(Action::Top));
    let by_hand = store.scope(|state| &state.top, Action::Top);

    at.send(counter::Action::Increment);
    by_hand.send(counter::Action::Increment);

    settled(at.observe_map(|top| top.count), |count| *count == 2).await;
    assert_eq!(by_hand.state().count, 2);
}

#[tokio::test]
async fn a_store_scoped_at_a_path_is_watched_for_the_child_alone() {
    let store = Store::new(Feature, State::default());
    let left = store.scope_at(LEFT.0, LEFT.1);
    let counts = left.observe_map(|left| left.count);

    store.send(Action::Right(counter::Action::Increment));
    store.send(Action::Renamed("b".into()));
    settled(store.observe_map(State::clone), |state| state.title == "b").await;
    assert!(
        !counts.has_changed().unwrap(),
        "told of another child's change"
    );

    left.send(counter::Action::Increment);
    settled(counts.clone(), |count| *count == 1).await;
    assert!(counts.has_changed().unwrap());
}

#[tokio::test]
async fn a_key_path_gives_what_observe_map_and_scope_take() {
    let store = Store::new(Feature, State::default());
    let top = store.scope(TOP.0.get_fn(), TOP.1.embed_fn());
    let get = TOP.0.get_fn();
    let watched = store.observe_map(move |state| get(state).clone());

    top.send(counter::Action::Increment);

    settled(watched, |top| top.count == 1).await;
}
