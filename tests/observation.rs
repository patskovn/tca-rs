//! Watching part of the state with `Store::observe_map`: who is told, of
//! what, and when they stop being told.
//!
//! Everything here goes through the public API only.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use tca::{Effect, Reducer, Store, Tracked, reducer_fn};
use tokio::sync::{mpsc, watch};

/// How long to wait for something that should happen at once. Only ever
/// waited out in full by a failing test.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Mail {
    unread: u32,
    drafts: u32,
    folders: Tracked<Vec<&'static str>>,
    compose: Option<Compose>,
    /// Tells the test when the state has been dropped.
    _dropped: Option<Dropped>,
}

#[derive(Default)]
struct Compose {
    body: String,
}

#[derive(Debug)]
enum Action {
    Received,
    Drafted,
    FolderAdded(&'static str),
    Compose(ComposeAction),
    OpenCompose,
    CloseCompose,
    Quit,
    Panic,
}

#[derive(Debug)]
enum ComposeAction {
    Typed(&'static str),
}

struct Feature;
impl Reducer for Feature {
    type State = Mail;
    type Action = Action;

    fn reduce(&self, state: &mut Mail, action: Action) -> Effect<Action> {
        match action {
            Action::Received => state.unread += 1,
            Action::Drafted => state.drafts += 1,
            Action::FolderAdded(name) => state.folders.push(name),
            Action::Compose(ComposeAction::Typed(text)) => {
                if let Some(compose) = &mut state.compose {
                    compose.body.push_str(text);
                }
            }
            Action::OpenCompose => state.compose = Some(Compose::default()),
            Action::CloseCompose => state.compose = None,
            Action::Quit => return Effect::quit(),
            Action::Panic => panic!("a bug in a reducer"),
        }
        Effect::none()
    }
}

fn store() -> Store<Mail, Action> {
    Store::new(Feature, Mail::default())
}

/// Waits until the store has reduced everything sent to it so far.
///
/// On the test runtime's one thread the store's task runs whenever this one
/// waits, and takes every action already queued, so a few yields are enough.
async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

async fn next<T: Clone>(changes: &mut watch::Receiver<T>) -> Option<T> {
    tokio::time::timeout(PATIENCE, changes.changed())
        .await
        .expect("nothing was told")
        .ok()?;
    Some(changes.borrow_and_update().clone())
}

async fn closes<T>(changes: &mut watch::Receiver<T>) -> bool {
    let closed = async { while changes.changed().await.is_ok() {} };
    tokio::time::timeout(PATIENCE, closed).await.is_ok()
}

/// Counts how often it is woken.
#[derive(Default)]
struct Woken(AtomicUsize);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

// ---- who is told ----

#[tokio::test]
async fn the_value_to_begin_with_is_the_current_one() {
    let store = store();
    store.send(Action::Received);
    store.send(Action::Received);
    settle().await;

    let unread = store.observe_map(|mail: &Mail| mail.unread);

    assert_eq!(*unread.borrow(), 2);
    assert!(!unread.has_changed().unwrap(), "told of what it began with");
}

#[tokio::test]
async fn a_change_to_what_is_watched_is_told_with_the_new_value() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    store.send(Action::Received);

    assert_eq!(next(&mut unread).await, Some(1));
}

#[tokio::test]
async fn a_change_to_anything_else_is_not_told() {
    let store = store();
    let unread = store.observe_map(|mail: &Mail| mail.unread);

    store.send(Action::Drafted);
    store.send(Action::FolderAdded("Archive"));
    settle().await;

    assert_eq!(store.state().drafts, 1);
    assert!(!unread.has_changed().unwrap(), "told of a change elsewhere");
}

/// The point of it: with a view per part of the state, an action costs the
/// wake-up of the views it concerns, however many views there are.
#[tokio::test]
async fn an_action_wakes_only_the_observers_of_what_it_changed() {
    let store = Store::new(
        reducer_fn(|panels: &mut Vec<u32>, panel: usize| {
            panels[panel] += 1;
            Effect::none()
        }),
        vec![0; 50],
    );
    let mut observers: Vec<_> = (0..50)
        .map(|panel| store.observe_map(move |panels: &Vec<u32>| panels[panel]))
        .collect();
    let woken: Vec<_> = (0..50).map(|_| Arc::new(Woken::default())).collect();
    // Every observer is waiting, each with a waker of its own.
    let mut waiting: Vec<_> = observers
        .iter_mut()
        .map(|observer| Box::pin(observer.changed()))
        .collect();
    for (waiting, woken) in waiting.iter_mut().zip(&woken) {
        let waker = Waker::from(woken.clone());
        assert!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }

    store.send(17);
    settle().await;

    let counts: Vec<_> = woken
        .iter()
        .map(|woken| woken.0.load(Ordering::SeqCst))
        .collect();
    for (panel, count) in counts.iter().enumerate() {
        assert_eq!(*count, usize::from(panel == 17), "panel {panel}");
    }
}

#[tokio::test]
async fn several_changes_before_the_observer_looks_leave_the_latest() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    for _ in 0..5 {
        store.send(Action::Received);
    }
    settle().await;

    assert_eq!(next(&mut unread).await, Some(5));
    assert!(!unread.has_changed().unwrap());
}

/// A value that changes and changes back within one action is a value that
/// did not change.
#[tokio::test]
async fn what_ends_up_as_it_was_is_not_told() {
    #[derive(Debug)]
    enum Flicker {
        Start,
        On,
        Off,
    }
    let store = Store::new(
        reducer_fn(|on: &mut bool, action: Flicker| match action {
            Flicker::Start => Effect::send_all([Flicker::On, Flicker::Off]),
            Flicker::On => {
                *on = true;
                Effect::none()
            }
            Flicker::Off => {
                *on = false;
                Effect::none()
            }
        }),
        false,
    );
    let on = store.observe_map(|on: &bool| *on);
    let mut actions = store.observe();

    store.send(Flicker::Start);
    actions.changed().await.unwrap();

    assert!(!on.has_changed().unwrap());
}

// ---- tracked values ----

#[tokio::test]
async fn a_tracked_value_is_told_of_by_its_revision() {
    let store = store();
    let mut folders = store.observe_map(|mail: &Mail| mail.folders.revision());
    let before = *folders.borrow();

    store.send(Action::Received);
    settle().await;
    assert!(
        !folders.has_changed().unwrap(),
        "told though the list was not touched"
    );

    store.send(Action::FolderAdded("Archive"));
    assert_ne!(next(&mut folders).await, Some(before));
    assert_eq!(*store.state().folders, ["Archive"]);
}

// ---- scoped stores ----

#[tokio::test]
async fn a_scoped_store_watches_the_childs_state() {
    let store = Store::new(
        Feature,
        Mail {
            compose: Some(Compose::default()),
            ..Mail::default()
        },
    );
    let compose = store.scope(
        |mail: &Mail| mail.compose.as_ref().expect("open throughout this test"),
        Action::Compose,
    );
    let mut length = compose.observe_map(|compose: &Compose| compose.body.len());

    store.send(Action::Received);
    settle().await;
    assert!(
        !length.has_changed().unwrap(),
        "told of the parent's change"
    );

    compose.send(ComposeAction::Typed("hello"));
    assert_eq!(next(&mut length).await, Some(5));
}

/// `store.scope(..).observe_map(..)` drops the scoped store at the end of
/// the statement. What it returned must go on being told.
#[tokio::test]
async fn watching_outlives_the_scoped_store_it_was_asked_of() {
    let store = Store::new(
        Feature,
        Mail {
            compose: Some(Compose::default()),
            ..Mail::default()
        },
    );
    let mut length = store
        .scope(
            |mail: &Mail| mail.compose.as_ref().expect("open throughout this test"),
            Action::Compose,
        )
        .observe_map(|compose: &Compose| compose.body.len());

    store.send(Action::Compose(ComposeAction::Typed("hi")));

    assert_eq!(next(&mut length).await, Some(2));
}

#[tokio::test]
async fn through_two_scopes_the_projection_sees_the_innermost_state() {
    struct Outer {
        inner: Inner,
    }
    struct Inner {
        count: u32,
    }
    let store = Store::new(
        reducer_fn(|outer: &mut Outer, by: u32| {
            outer.inner.count += by;
            Effect::none()
        }),
        Outer {
            inner: Inner { count: 0 },
        },
    );
    let mut count = store
        .scope(|outer: &Outer| outer, |by: u32| by)
        .scope(|outer: &Outer| &outer.inner, |by: u32| by)
        .observe_map(|inner: &Inner| inner.count);

    store.send(3);

    assert_eq!(next(&mut count).await, Some(3));
}

/// Child state that comes and goes: while it is away there is nothing to
/// tell, and the watching goes on for when it is back.
#[tokio::test]
async fn watching_optional_state_waits_out_its_absence() {
    let store = Store::new(
        Feature,
        Mail {
            compose: Some(Compose::default()),
            ..Mail::default()
        },
    );
    let mut length = store
        .scope_if_some(
            |mail: &Mail| mail.compose.as_ref(),
            Action::Compose,
            |compose| compose.observe_map(|compose: &Compose| compose.body.len()),
        )
        .expect("open to begin with");

    store.send(Action::Compose(ComposeAction::Typed("draft")));
    assert_eq!(next(&mut length).await, Some(5));

    store.send(Action::CloseCompose);
    settle().await;
    assert!(
        !length.has_changed().unwrap(),
        "told when the state went away"
    );

    store.send(Action::OpenCompose);
    assert_eq!(next(&mut length).await, Some(0));
}

// ---- when watching ends ----

#[tokio::test]
async fn quitting_closes_it() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    store.send(Action::Quit);

    assert!(closes(&mut unread).await);
}

#[tokio::test]
async fn a_reducer_panic_closes_it() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    store.send(Action::Panic);

    assert!(closes(&mut unread).await);
}

#[tokio::test]
async fn a_store_that_has_stopped_gives_a_closed_one() {
    let store = store();
    let mut stopped = store.observe();
    store.send(Action::Received);
    store.send(Action::Quit);
    while stopped.changed().await.is_ok() {}

    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    assert_eq!(*unread.borrow(), 1, "the state is still there to read");
    assert!(closes(&mut unread).await);
}

/// The receiver is not a handle on the store. If it were, a view that held
/// one could never see the store stop.
#[tokio::test]
async fn it_does_not_keep_the_store_running() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    drop(store);

    assert!(closes(&mut unread).await);
}

struct Dropped(mpsc::UnboundedSender<()>);
impl Drop for Dropped {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// A projection on a scoped store holds that store, and the engine holds
/// the projection. That must not keep the engine, or the state, alive once
/// every handle on the store is gone.
#[tokio::test]
async fn a_watched_scoped_store_does_not_keep_the_state_alive() {
    let (dropped, mut was_dropped) = mpsc::unbounded_channel();
    let store = Store::new(
        Feature,
        Mail {
            compose: Some(Compose::default()),
            _dropped: Some(Dropped(dropped)),
            ..Mail::default()
        },
    );
    let mut length = store
        .scope(
            |mail: &Mail| mail.compose.as_ref().expect("open throughout this test"),
            Action::Compose,
        )
        .observe_map(|compose: &Compose| compose.body.len());

    drop(store);

    assert!(closes(&mut length).await);
    tokio::time::timeout(PATIENCE, was_dropped.recv())
        .await
        .expect("the state outlived every handle on its store");
}

/// An observer that has gone must not be worked out for ever after.
#[tokio::test]
async fn a_dropped_observer_is_no_longer_projected_for() {
    let store = store();
    let projected = Arc::new(AtomicUsize::new(0));
    let unread = store.observe_map({
        let projected = projected.clone();
        move |mail: &Mail| {
            projected.fetch_add(1, Ordering::SeqCst);
            mail.unread
        }
    });

    store.send(Action::Received);
    settle().await;
    let while_watched = projected.load(Ordering::SeqCst);
    assert!(
        while_watched >= 2,
        "once to begin with, once for the action"
    );

    drop(unread);
    for _ in 0..5 {
        store.send(Action::Received);
        settle().await;
    }

    assert_eq!(projected.load(Ordering::SeqCst), while_watched);
}

/// A view of one row holds a scoped store that only works while the row is
/// there. When the row goes, the view goes with it, and its watcher must
/// then be let go of without the store being asked for the row again: the
/// accessor of a plain `scope` panics, and would take the store down.
#[tokio::test]
async fn an_observer_dropped_before_its_state_went_away_does_no_harm() {
    let store = store();
    store.send(Action::OpenCompose);
    settle().await;
    let length = store
        .scope(
            |mail: &Mail| mail.compose.as_ref().expect("only while it is open"),
            Action::Compose,
        )
        .observe_map(|compose: &Compose| compose.body.len());
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    drop(length);
    store.send(Action::CloseCompose);
    store.send(Action::Received);

    assert_eq!(next(&mut unread).await, Some(1), "the store has stopped");
}

/// Its state being away must not be what keeps a watcher: a list of rows
/// that come and go would leave one behind for every row there ever was.
#[tokio::test]
async fn an_observer_dropped_while_its_state_is_away_is_let_go_of() {
    let store = store();
    store.send(Action::OpenCompose);
    settle().await;
    let held = Arc::new(());
    let length = store
        .scope_if_some(
            |mail: &Mail| mail.compose.as_ref(),
            Action::Compose,
            |compose| {
                let held = held.clone();
                compose.observe_map(move |compose: &Compose| {
                    let _held = &held;
                    compose.body.len()
                })
            },
        )
        .expect("it is open");
    assert_eq!(Arc::strong_count(&held), 2);

    store.send(Action::CloseCompose);
    settle().await;
    drop(length);
    store.send(Action::Received);
    settle().await;

    assert_eq!(Arc::strong_count(&held), 1, "the projection is still kept");
}

/// Someone reading a value they were told of holds its channel. The store
/// has to wait for them before it can tell of the next one, and while it
/// waits it must not be holding anything a new observer needs: the reader
/// may be the very thread that is asking to watch.
#[test]
fn watching_can_be_asked_for_while_holding_a_value_that_was_told() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let store = Store::new_on(runtime.handle(), Feature, Mail::default());
    let unread = store.observe_map(|mail: &Mail| mail.unread);

    let reading = unread.borrow();
    // The store finds `unread` changed, and waits for `reading` to tell.
    store.send(Action::Received);
    std::thread::sleep(Duration::from_millis(50));

    let (asked, was_asked) = std::sync::mpsc::channel();
    let asking = std::thread::spawn({
        let store = store.clone();
        move || {
            let drafts = store.observe_map(|mail: &Mail| mail.drafts);
            let _ = asked.send(());
            drafts
        }
    });
    let answered = was_asked.recv_timeout(PATIENCE);
    drop(reading);
    let _ = asking.join();

    assert!(answered.is_ok(), "asking to watch waited on the reader");
}

/// A panic in a projection is a panic on the store's task, and ends the
/// store the way a reducer's does: everyone is told.
#[tokio::test]
async fn a_projection_that_panics_stops_the_store() {
    let store = store();
    let _doomed = store.observe_map(|mail: &Mail| {
        assert!(mail.unread < 2, "a bug in a projection");
        mail.unread
    });
    let mut other = store.observe_map(|mail: &Mail| mail.drafts);
    let mut actions = store.observe();

    store.send(Action::Received);
    actions.changed().await.expect("one unread is fine");
    store.send(Action::Received);

    assert!(closes(&mut other).await);
    assert!(closes(&mut actions).await);
}

// ---- off the runtime ----

/// A GUI's main thread is not a Tokio thread. The store is started on a
/// runtime from there, sent to from there, and watched from there, by an
/// executor that knows nothing of Tokio.
#[test]
fn a_store_runs_on_a_runtime_it_was_not_made_within() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    let store = Store::new_on(runtime.handle(), Feature, Mail::default());
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);

    store.send(Action::Received);
    store.send(Action::Received);

    let seen = futures::executor::block_on(async {
        loop {
            unread.changed().await.expect("the store is running");
            let now = *unread.borrow_and_update();
            if now == 2 {
                return now;
            }
        }
    });
    assert_eq!(seen, 2);
}

#[test]
fn effects_of_a_store_made_off_the_runtime_run_on_it() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let store = Store::new_on(
        runtime.handle(),
        reducer_fn(|answered: &mut bool, action: &'static str| match action {
            "ask" => Effect::run(|send| async move {
                // Needs the runtime's timer: this would panic anywhere else.
                tokio::time::sleep(Duration::from_millis(1)).await;
                send.send("answer");
            }),
            _ => {
                *answered = true;
                Effect::none()
            }
        }),
        false,
    );
    let mut answered = store.observe_map(|answered: &bool| *answered);

    store.send("ask");

    futures::executor::block_on(answered.changed()).expect("the store is running");
    assert!(*answered.borrow());
}

#[test]
#[should_panic(expected = "runtime")]
fn making_a_store_with_no_runtime_to_run_on_panics() {
    let _ = Store::new(Feature, Mail::default());
}

// ---- under load ----

/// Observers that start watching while actions are pouring in, from another
/// thread, with the store on a third. Whenever one starts, it must end up
/// knowing the final value: a change falling between its first look at the
/// state and its being listed would otherwise go untold for ever.
#[test]
fn an_observer_that_starts_mid_stream_does_not_miss_the_end() {
    const ACTIONS: u32 = 2_000;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_time()
        .build()
        .unwrap();

    for _ in 0..50 {
        let store = Store::new_on(
            runtime.handle(),
            reducer_fn(|count: &mut u32, _: ()| {
                *count += 1;
                Effect::none()
            }),
            0u32,
        );
        let sender = std::thread::spawn({
            let store = store.clone();
            move || {
                for _ in 0..ACTIONS {
                    store.send(());
                }
            }
        });

        let mut late: Vec<watch::Receiver<u32>> = Vec::new();
        while !sender.is_finished() {
            late.push(store.observe_map(|count: &u32| *count));
            std::thread::yield_now();
        }
        sender.join().unwrap();
        late.push(store.observe_map(|count: &u32| *count));

        runtime.block_on(async {
            for (nth, mut observer) in late.into_iter().enumerate() {
                let caught_up = observer.wait_for(|count| *count == ACTIONS);
                tokio::time::timeout(PATIENCE, caught_up)
                    .await
                    .unwrap_or_else(|_| panic!("observer {nth} never heard of the last action"))
                    .expect("the store is running");
            }
        });
    }
}

/// The value read from an observer is one the state really had, and they
/// never go backwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn values_are_told_in_the_order_they_happened() {
    let store = Store::new(
        reducer_fn(|count: &mut u64, _: ()| {
            *count += 1;
            Effect::none()
        }),
        0u64,
    );
    let mut count = store.observe_map(|count: &u64| *count);
    let sender = tokio::spawn({
        let store = store.clone();
        async move {
            for nth in 0..20_000 {
                store.send(());
                if nth % 64 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        }
    });

    let mut last = 0;
    while last < 20_000 {
        let now = next(&mut count).await.expect("the store is running");
        assert!(now > last, "told {now} after {last}");
        last = now;
    }
    sender.await.unwrap();
}

/// Polling by hand: nothing is ready until something has changed.
#[tokio::test]
async fn nothing_is_ready_until_something_changes() {
    let store = store();
    let mut unread = store.observe_map(|mail: &Mail| mail.unread);
    let mut changed = std::pin::pin!(unread.changed());

    let first = changed
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));

    assert!(matches!(first, Poll::Pending));
}
