//! The test store against the real one. Given the same reducer and the same
//! action, both must reduce the same actions in the same order: otherwise a
//! test can pass on something the application never does.

use std::sync::{Arc, Mutex};

use tca::{Effect, Reducer, Store, TestStore};

#[derive(Hash, PartialEq, Eq)]
struct Id;
#[derive(Hash, PartialEq, Eq)]
struct Outer;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    // Where each scenario starts.
    Siblings,
    Mixed,
    StartedThenCancelled,
    Restarted,
    CancelledByWhatFollows,
    CancelledByOuterId,
    CancelledWhileQueued,
    ReplyStartsMore,
    ReplyCancelsWhatItStarts,
    ReplyStartsWhatIsCancelledLater,
    QuitMidway,

    // What they lead to.
    First,
    FirstsOwn,
    Second,
    FromEffect,
    FromLaterEffect,
    Reply,
    Stop,
    StopOuter,
    Saved,
    Never,
}

type Log = Arc<Mutex<Vec<Action>>>;

/// Records every action it reduces. The record is kept outside the state,
/// so the test store has nothing to assert but the order.
struct Feature {
    reduced: Log,
}

/// An async effect that sends one action as soon as it starts.
fn says(action: Action) -> Effect<Action> {
    Effect::run(move |send| async move { send.send(action) })
}

impl Reducer for Feature {
    type State = ();
    type Action = Action;

    fn reduce(&self, _: &mut (), action: Action) -> Effect<Action> {
        use Action::*;

        let chain_started_by = {
            let mut reduced = self.reduced.lock().unwrap();
            reduced.push(action);
            reduced[0]
        };

        match (chain_started_by, action) {
            (_, Siblings) => Effect::send_all([First, Second]),
            (Siblings, First) => Effect::send(FirstsOwn),

            (_, Mixed) => Effect::merge([says(FromEffect), Effect::send(First)]),
            (Mixed, First) => Effect::merge([says(FromLaterEffect), Effect::send(FirstsOwn)]),

            (_, StartedThenCancelled) => {
                Effect::merge([says(Never).cancellable(Id), Effect::cancel(Id)])
            }

            (_, Restarted) => Effect::merge([Effect::cancel(Id), says(FromEffect).cancellable(Id)]),

            (_, CancelledByWhatFollows) => {
                Effect::merge([says(Never).cancellable(Id), Effect::send(Stop)])
            }

            (_, CancelledByOuterId) => Effect::merge([
                says(Never).cancellable(Id).cancellable(Outer),
                Effect::send(StopOuter),
            ]),

            // Both effects get to send before either action is reduced: the
            // second is cancelled with its action already in the queue.
            (_, CancelledWhileQueued) => Effect::merge([says(Stop), says(Never).cancellable(Id)]),

            // An id covers what its effect leads to: the effects started by
            // the actions it sends are under it as well.
            (_, ReplyStartsMore) => says(Reply).cancellable(Id),
            (ReplyStartsMore, Reply) => says(FromEffect),

            (_, ReplyCancelsWhatItStarts) => says(Reply).cancellable(Id),
            (ReplyCancelsWhatItStarts, Reply) => Effect::merge([says(Never), Effect::cancel(Id)]),

            (_, ReplyStartsWhatIsCancelledLater) => says(Reply).cancellable(Id),
            (ReplyStartsWhatIsCancelledLater, Reply) => {
                Effect::merge([says(Never), Effect::send(Stop)])
            }

            (_, QuitMidway) => Effect::merge([
                Effect::send(Saved),
                says(Never),
                Effect::quit(),
                Effect::send(Never),
            ]),

            (_, Stop) => Effect::cancel(Id),
            (_, StopOuter) => Effect::cancel(Outer),
            _ => Effect::none(),
        }
    }
}

/// What the real store reduces, started with `start` and left to settle.
async fn store_reduces(start: Action) -> Vec<Action> {
    let reduced = Log::default();
    let store = Store::new(
        Feature {
            reduced: reduced.clone(),
        },
        (),
    );
    store.send(start);

    // Nothing here waits on anything but the scheduler, so on the test
    // runtime's one thread a few turns settle it. Far more are given.
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    reduced.lock().unwrap().clone()
}

/// What the test store reduces, and whether it saw a quit.
fn test_store_reduces(start: Action) -> (Vec<Action>, bool) {
    let reduced = Log::default();
    let mut store = TestStore::new(
        Feature {
            reduced: reduced.clone(),
        },
        (),
    );
    store.send(start, |_| {});
    store.settle();
    let quit = store.has_quit();
    store.finish();

    let reduced = reduced.lock().unwrap().clone();
    (reduced, quit)
}

async fn both_reduce(start: Action, expected: &[Action]) {
    assert_eq!(store_reduces(start).await, expected, "the store");
    assert_eq!(test_store_reduces(start).0, expected, "the test store");
}

/// What an action sends is followed through before what was sent beside it.
#[tokio::test]
async fn sends_are_followed_through_before_their_siblings() {
    use Action::*;
    both_reduce(Siblings, &[Siblings, First, FirstsOwn, Second]).await;
}

/// Async effects are heard after everything sent directly, in the order they
/// were started.
#[tokio::test]
async fn async_effects_are_heard_last_in_the_order_they_started() {
    use Action::*;
    both_reduce(
        Mixed,
        &[Mixed, First, FirstsOwn, FromEffect, FromLaterEffect],
    )
    .await;
}

#[tokio::test]
async fn an_effect_cancelled_as_it_starts_is_never_heard() {
    use Action::*;
    both_reduce(StartedThenCancelled, &[StartedThenCancelled]).await;
}

/// Cancel, then start under the same id: the new effect is not the one
/// cancelled.
#[tokio::test]
async fn an_effect_started_after_the_cancel_is_heard() {
    use Action::*;
    both_reduce(Restarted, &[Restarted, FromEffect]).await;
}

#[tokio::test]
async fn an_effect_cancelled_by_a_sibling_action_is_never_heard() {
    use Action::*;
    both_reduce(CancelledByWhatFollows, &[CancelledByWhatFollows, Stop]).await;
}

#[tokio::test]
async fn an_effect_cancelled_by_its_outer_id_is_never_heard() {
    use Action::*;
    both_reduce(CancelledByOuterId, &[CancelledByOuterId, StopOuter]).await;
}

/// The effect has already sent its action when it is cancelled. The action
/// is in the queue, and is dropped from it.
#[tokio::test]
async fn an_action_queued_by_an_effect_since_cancelled_is_dropped() {
    use Action::*;
    both_reduce(CancelledWhileQueued, &[CancelledWhileQueued, Stop]).await;
}

/// What a cancellable effect's action starts is heard like anything else,
/// for as long as no one cancels the id.
#[tokio::test]
async fn what_a_cancellable_effects_action_starts_is_heard() {
    use Action::*;
    both_reduce(ReplyStartsMore, &[ReplyStartsMore, Reply, FromEffect]).await;
}

/// The id of a cancellable effect covers what its actions start in turn: an
/// effect started by the reply is cancelled with the request.
#[tokio::test]
async fn what_a_cancellable_effects_action_starts_is_under_its_id() {
    use Action::*;
    both_reduce(ReplyCancelsWhatItStarts, &[ReplyCancelsWhatItStarts, Reply]).await;
}

#[tokio::test]
async fn what_a_cancellable_effects_action_starts_is_cancelled_by_a_later_action() {
    use Action::*;
    both_reduce(
        ReplyStartsWhatIsCancelledLater,
        &[ReplyStartsWhatIsCancelledLater, Reply, Stop],
    )
    .await;
}

/// A quit stops everything where it stands: what was sent before it is
/// reduced, what was started or sent beside it never is.
#[tokio::test]
async fn nothing_is_reduced_after_a_quit() {
    use Action::*;
    both_reduce(QuitMidway, &[QuitMidway, Saved]).await;
    assert!(
        test_store_reduces(QuitMidway).1,
        "the test store missed the quit"
    );
    assert!(
        !test_store_reduces(Siblings).1,
        "the test store saw a quit that never was"
    );
}
