//! A reader is woken by a change to what it read of the state, and by
//! nothing else.

use futures::FutureExt;
use tca::{Effect, Reader, Reducer, ReducerExt, Scope, Store, Tracked, case, path};

mod leaf {
    use tca::{Effect, Reducer};

    /// Nothing in it is tracked: whoever holds it tracks it whole.
    #[derive(Debug, Default, Clone, PartialEq)]
    pub struct State {
        pub n: i64,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct Increment;

    pub struct Feature;

    impl Reducer for Feature {
        type State = State;
        type Action = Increment;

        fn reduce(&self, state: &mut State, _: Increment) -> Effect<Increment> {
            state.n += 1;
            Effect::none()
        }
    }
}

/// Not tracked itself: each of its fields is.
#[derive(Debug, Default, Clone, PartialEq)]
struct Child {
    value: Tracked<i64>,
    other: Tracked<i64>,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct State {
    count: Tracked<i64>,
    name: Tracked<String>,
    child: Child,
    whole: Tracked<leaf::State>,
    beside: Tracked<leaf::State>,
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Increment,
    /// `set`: written only if it differs.
    CountSetTo(i64),
    /// Assigned, whether or not it differs.
    CountAssigned(i64),
    Renamed(String),
    Child(ChildAction),
    ChildReplaced,
    Whole(leaf::Increment),
    Beside(leaf::Increment),
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
enum ChildAction {
    ValueSetTo(i64),
    OtherSetTo(i64),
}

struct Feature;

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        // The leaf tracks nothing of its own, so it is borrowed out of its
        // `Tracked` in the ordinary way, which counts as writing it.
        Scope::new(
            |state: &mut State| &mut *state.whole,
            case!(Action::Whole),
            leaf::Feature,
        )
        .then(Scope::new(
            |state: &mut State| &mut *state.beside,
            case!(Action::Beside),
            leaf::Feature,
        ))
        .or_else(|state: &mut State, action| {
            match action {
                Action::Increment => state.count += 1,
                Action::CountSetTo(count) => {
                    state.count.set(count);
                }
                Action::CountAssigned(count) => *state.count = count,
                Action::Renamed(name) => *state.name = name,
                Action::Child(ChildAction::ValueSetTo(value)) => {
                    state.child.value.set(value);
                }
                Action::Child(ChildAction::OtherSetTo(other)) => {
                    state.child.other.set(other);
                }
                Action::ChildReplaced => {
                    state.child = Child {
                        value: Tracked::new(100),
                        other: Tracked::new(100),
                    }
                }
                Action::Nothing => {}
                Action::Whole(_) | Action::Beside(_) => unreachable!("claimed by a scope"),
            }
            Effect::none()
        })
        .reduce(state, action)
    }
}

/// A store whose loop has run, so that what is sent is reduced at once.
async fn store() -> Store<State, Action> {
    let store = Store::new(Feature, State::default());
    tokio::task::yield_now().await;
    store
}

/// Whether `reader` has been told of a change since it was last asked.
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

#[tokio::test]
async fn it_is_told_of_a_change_to_what_it_read() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    store.send(Action::Increment);

    assert!(told(&mut reader));
    assert_eq!(reader.state().count, 1);
}

#[tokio::test]
async fn it_is_not_told_of_a_change_to_what_it_did_not_read() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    store.send(Action::Renamed("a".into()));
    store.send(Action::Child(ChildAction::ValueSetTo(1)));
    store.send(Action::Whole(leaf::Increment));
    store.send(Action::Nothing);

    assert!(!told(&mut reader));
}

#[tokio::test]
async fn it_is_told_of_nothing_until_it_has_read() {
    let store = store().await;
    let mut reader = store.reader();

    store.send(Action::Increment);

    assert!(!told(&mut reader));
}

#[tokio::test]
async fn setting_a_value_to_what_it_is_tells_no_one() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    store.send(Action::CountSetTo(0));
    assert!(!told(&mut reader));

    store.send(Action::CountSetTo(5));
    assert!(told(&mut reader));
}

/// Borrowed to be changed is what counts, changed or not.
#[tokio::test]
async fn assigning_a_value_what_it_is_tells_all_the_same() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    store.send(Action::CountAssigned(0));

    assert!(told(&mut reader));
}

#[tokio::test]
async fn what_was_read_is_forgotten_once_it_has_been_told_of() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);
    store.send(Action::Increment);
    assert!(told(&mut reader));

    // Not read again: not drawn, say.
    store.send(Action::Increment);
    assert!(!told(&mut reader));

    assert_eq!(reader.state().count, 2);
    store.send(Action::Increment);
    assert!(told(&mut reader));
}

#[tokio::test]
async fn what_is_read_on_separate_borrows_is_all_kept() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);
    assert_eq!(*reader.state().name, "");

    store.send(Action::Increment);
    assert!(told(&mut reader));

    assert_eq!(reader.state().count, 1);
    assert_eq!(*reader.state().name, "");
    store.send(Action::Renamed("a".into()));
    assert!(told(&mut reader));
}

#[tokio::test]
async fn two_borrows_at_once_each_note_their_own() {
    let store = store().await;
    let mut first = store.reader();
    let mut second = store.reader();
    {
        let one = first.state();
        let two = second.state();
        assert_eq!(*two.name, "");
        drop(one);
        // The first is finished: this is the second's still.
        assert_eq!(two.count, 0);
    }

    store.send(Action::Increment);

    assert!(!told(&mut first));
    assert!(told(&mut second));
}

#[tokio::test]
async fn a_reader_of_a_scoped_store_is_told_of_the_field_it_read() {
    let store = store().await;
    let child = store.scope(|state| &state.child, Action::Child);
    let mut reader = child.reader();
    assert_eq!(reader.state().value, 0);

    child.send(ChildAction::OtherSetTo(1));
    store.send(Action::Increment);
    assert!(!told(&mut reader));

    child.send(ChildAction::ValueSetTo(1));
    assert!(told(&mut reader));
}

/// Its fields were not borrowed: they went with it.
#[tokio::test]
async fn a_reader_is_told_when_what_it_read_is_replaced_whole() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().child.value, 0);

    store.send(Action::ChildReplaced);

    assert!(told(&mut reader));
    assert_eq!(reader.state().child.value, 100);
}

/// What is not tracked is put down to the tracked value it was reached
/// through: here the one the store is scoped to.
#[tokio::test]
async fn what_is_not_tracked_is_told_of_by_the_tracked_value_it_is_in() {
    let store = store().await;
    let whole: Store<leaf::State, leaf::Increment> =
        store.scope_at(path!(State.whole), case!(Action::Whole));
    let mut reader = whole.reader();
    assert_eq!(reader.state().n, 0);

    store.send(Action::Beside(leaf::Increment));
    store.send(Action::Increment);
    assert!(!told(&mut reader));

    whole.send(leaf::Increment);
    assert!(told(&mut reader));
    assert_eq!(reader.state().n, 1);
}

#[tokio::test]
async fn reading_through_the_store_itself_is_not_noted() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(store.state().count, 0);

    store.send(Action::Increment);

    assert!(!told(&mut reader));
}

#[tokio::test]
async fn a_reader_keeps_its_store_running() {
    let store = store().await;
    let mut reader = store.reader();
    assert_eq!(reader.state().count, 0);

    let store = {
        let kept = reader.store().clone();
        drop(store);
        kept
    };
    drop(store);
    // The reader holds the store, so it is the reader that keeps it going.
    assert!(reader.changed().now_or_never().is_none());
}
