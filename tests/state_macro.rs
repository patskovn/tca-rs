//! `#[tca::state]`: every field tracked without being written so, and a
//! reader woken for the fields it read.

use futures::FutureExt;
use tca::{Effect, Reader, Reducer, ReducerExt, Scope, Store, TestStore, Tracked, case, path};

mod child {
    use tca::{Effect, Reducer};

    #[tca::state]
    #[derive(Debug, Default, Clone, PartialEq)]
    pub struct State {
        pub value: i64,
        pub other: i64,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub enum Action {
        ValueSetTo(i64),
        OtherSetTo(i64),
    }

    pub struct Feature;

    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::ValueSetTo(value) => state.value.set(value),
                Action::OtherSetTo(other) => state.other.set(other),
            };
            Effect::none()
        }
    }
}

#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
struct State {
    count: i64,
    names: Vec<String>,
    child: child::State,
    /// Written as tracked already: left as it is.
    kept: Tracked<bool>,
    #[untracked]
    plain: u8,
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Increment,
    Named(String),
    Child(child::Action),
    ChildReplaced,
    PlainSetTo(u8),
}

struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        Scope::at(path!(State.child), case!(Action::Child), child::Feature)
            .or_else(|state: &mut State, action| {
                match action {
                    Action::Increment => state.count += 1,
                    Action::Named(name) => state.names.push(name),
                    Action::ChildReplaced => {
                        *state.child = child::State {
                            value: 100.into(),
                            other: 100.into(),
                        }
                    }
                    Action::PlainSetTo(plain) => state.plain = plain,
                    Action::Child(_) => unreachable!("claimed by the scope"),
                }
                Effect::none()
            })
            .reduce(state, action)
    }
}

async fn store() -> Store<State, Action> {
    let store = Store::new(Feature, State::default());
    tokio::task::yield_now().await;
    store
}

fn told<S, A>(reader: &mut Reader<S, A>) -> bool
where
    S: Send + Sync + 'static,
    A: Send + 'static,
{
    reader
        .changed()
        .now_or_never()
        .is_some_and(|told| told.is_ok())
}

#[test]
fn every_field_is_tracked_but_those_it_is_told_to_leave() {
    let state = State::default();

    let _: &Tracked<i64> = &state.count;
    let _: &Tracked<Vec<String>> = &state.names;
    let _: &Tracked<child::State> = &state.child;
    let _: &Tracked<i64> = &state.child.value;
    let _: &Tracked<bool> = &state.kept;
    let _: &u8 = &state.plain;
}

#[test]
fn a_reducer_uses_the_fields_as_the_values_they_hold() {
    let mut store = TestStore::new(Feature, State::default());

    store.send(Action::Increment, |state| *state.count = 1);
    store.send(Action::Named("a".into()), |state| {
        state.names.push("a".into())
    });
    store.send(Action::Child(child::Action::ValueSetTo(3)), |state| {
        state.child.value.set(3);
    });
    store.send(Action::PlainSetTo(9), |state| state.plain = 9);

    assert!(store.state().count == 1 && store.state().names[0] == "a");
}

#[tokio::test]
async fn a_reader_is_woken_for_the_fields_it_read_and_no_others() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    store.send(Action::Named("a".into()));
    store.send(Action::Child(child::Action::ValueSetTo(1)));
    store.send(Action::PlainSetTo(1));
    assert!(!told(&mut reader));

    store.send(Action::Increment);
    assert!(told(&mut reader));
}

#[tokio::test]
async fn a_childs_reader_is_woken_for_the_fields_it_read_of_the_child() {
    let store = store().await;
    let child: Store<child::State, child::Action> =
        store.scope_at(path!(State.child), case!(Action::Child));
    let mut reader = child.reader();
    assert_eq!(reader.state().value, 0);

    child.send(child::Action::OtherSetTo(1));
    store.send(Action::Increment);
    assert!(!told(&mut reader));

    child.send(child::Action::ValueSetTo(1));
    assert!(told(&mut reader));
}

/// The action reaches the child through its `Tracked`, and that alone is
/// not a write to it.
#[tokio::test]
async fn an_action_the_child_does_nothing_with_wakes_no_one() {
    let store = store().await;
    let child: Store<child::State, child::Action> =
        store.scope_at(path!(State.child), case!(Action::Child));
    let mut reader = child.reader();
    let mut parents = store.reader();
    assert_eq!(reader.state().value, 0);
    assert_eq!(parents.state().child.value, 0);

    child.send(child::Action::ValueSetTo(0));

    assert!(!told(&mut reader));
    assert!(!told(&mut parents));
}

#[tokio::test]
async fn a_parents_reader_is_woken_by_what_the_child_writes() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().child.value, 0);

    store.send(Action::Child(child::Action::ValueSetTo(1)));

    assert!(told(&mut reader));
}

#[tokio::test]
async fn a_childs_reader_is_woken_when_its_parent_replaces_the_child() {
    let store = store().await;
    let child: Store<child::State, child::Action> =
        store.scope_at(path!(State.child), case!(Action::Child));
    let mut reader = child.reader();
    assert_eq!(reader.state().value, 0);

    store.send(Action::ChildReplaced);

    assert!(told(&mut reader));
    assert_eq!(reader.state().value, 100);
}

#[tokio::test]
async fn a_field_left_untracked_wakes_no_one() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().plain, 0);

    store.send(Action::PlainSetTo(1));

    assert!(!told(&mut reader));
}

/// A store scoped to one field is a store of its value.
#[tokio::test]
async fn a_reader_of_a_single_field_is_woken_for_it() {
    #[derive(Clone)]
    struct Set(i64);
    #[derive(Clone)]
    enum Whole {
        Count(Set),
    }
    #[tca::state]
    #[derive(Default)]
    struct Counted {
        count: i64,
        other: i64,
    }
    let store = Store::new(
        tca::reducer_fn(|state: &mut Counted, action: Whole| {
            let Whole::Count(Set(count)) = action;
            if count < 0 {
                state.other.set(count);
            } else {
                state.count.set(count);
            }
            Effect::none()
        }),
        Counted::default(),
    );
    tokio::task::yield_now().await;
    let count: Store<i64, Set> = store.scope_at(path!(Counted.count), case!(Whole::Count));
    let mut reader = count.reader();
    assert_eq!(*reader.state(), 0);

    count.send(Set(-1));
    assert!(!told(&mut reader));

    count.send(Set(5));
    assert!(told(&mut reader));
    assert_eq!(*reader.state(), 5);
}
