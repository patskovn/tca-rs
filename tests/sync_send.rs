//! `send`, on the thread the store's loop runs on, reduces before it
//! returns. Anywhere else, and whenever something stands in the way, the
//! action is queued for the loop.
//!
//! The executor here is a queue the test's own thread drains when it says
//! so, as a user interface's main thread would between events.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Wake, Waker};

use tca::{Effect, Executor, Reducer, Store, Task};

type Ready = Arc<Mutex<VecDeque<Arc<Job>>>>;

#[derive(Clone, Default)]
struct Main {
    ready: Ready,
}

struct Job {
    work: Mutex<Option<Task>>,
    ready: Ready,
}

impl Wake for Job {
    fn wake(self: Arc<Self>) {
        self.ready.lock().unwrap().push_back(self.clone());
    }
}

impl Executor for Main {
    fn spawn(&self, task: Task) {
        let job = Arc::new(Job {
            work: Mutex::new(Some(task)),
            ready: self.ready.clone(),
        });
        self.ready.lock().unwrap().push_back(job);
    }
}

impl Main {
    /// Runs what is ready, and what that makes ready, on this thread.
    fn run(&self) {
        loop {
            let next = self.ready.lock().unwrap().pop_front();
            let Some(job) = next else { return };
            let waker = Waker::from(job.clone());
            let mut work = job.work.lock().unwrap();
            let ended = work.as_mut().is_some_and(|work| {
                work.as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_ready()
            });
            if ended {
                *work = None;
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct State {
    log: Vec<&'static str>,
    reduced_on: Vec<std::thread::ThreadId>,
}

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Say(&'static str),
    /// Sends `Say("again")` to the store from inside the reducer.
    SendAgain,
    /// Starts an effect that answers `Say("fetched")`.
    Fetch,
    /// Leads straight to `Say("chained")`.
    Chain,
    Quit,
    Panic,
}

#[derive(Default)]
struct Feature {
    /// The store itself, for the reducer that sends to it.
    store: Arc<OnceLock<Store<State, Action>>>,
}

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        state.reduced_on.push(std::thread::current().id());
        match action {
            Action::Say(what) => {
                state.log.push(what);
                Effect::none()
            }
            Action::SendAgain => {
                state.log.push("sending");
                self.store.get().unwrap().send(Action::Say("again"));
                state.log.push("sent");
                Effect::none()
            }
            Action::Fetch => Effect::run(|send| async move { send.send(Action::Say("fetched")) }),
            Action::Chain => Effect::send(Action::Say("chained")),
            Action::Quit => Effect::quit(),
            Action::Panic => panic!("a bug in a reducer"),
        }
    }
}

/// A store whose loop has run once, so it is known which thread it is on.
fn store() -> (Store<State, Action>, Main) {
    let main = Main::default();
    let feature = Feature::default();
    let itself = feature.store.clone();
    let store = Store::new_with_executor(main.clone(), feature, State::default());
    let _ = itself.set(store.clone());
    main.run();
    (store, main)
}

fn log(store: &Store<State, Action>) -> Vec<&'static str> {
    store.state().log.clone()
}

#[test]
fn an_action_is_reduced_by_the_time_send_returns() {
    let (store, _main) = store();

    store.send(Action::Say("one"));
    assert_eq!(log(&store), ["one"]);

    store.send(Action::Say("two"));
    assert_eq!(log(&store), ["one", "two"]);
}

#[test]
fn what_an_action_leads_to_is_reduced_with_it() {
    let (store, _main) = store();

    store.send(Action::Chain);

    assert_eq!(log(&store), ["chained"]);
}

#[test]
fn a_scoped_store_sends_as_its_parent_does() {
    let (store, _main) = store();
    let says = store.scope(|state| &state.log, Action::Say);

    says.send("scoped");

    assert_eq!(*says.state(), ["scoped"]);
}

#[test]
fn observers_have_been_told_by_the_time_send_returns() {
    let (store, _main) = store();
    let changes = store.observe();
    let said = store.observe_map(|state| state.log.len());

    store.send(Action::Say("one"));

    assert!(changes.has_changed().unwrap());
    assert_eq!(*said.borrow(), 1);
}

#[test]
fn before_the_loop_has_run_an_action_waits_for_it() {
    let main = Main::default();
    let store = Store::new_with_executor(main.clone(), Feature::default(), State::default());

    store.send(Action::Say("early"));
    assert_eq!(log(&store), [] as [&str; 0]);

    main.run();
    assert_eq!(log(&store), ["early"]);
}

#[test]
fn an_action_from_another_thread_waits_for_the_loop_and_is_reduced_on_its_thread() {
    let (store, main) = store();

    let elsewhere = store.clone();
    std::thread::spawn(move || elsewhere.send(Action::Say("elsewhere")))
        .join()
        .unwrap();
    assert_eq!(log(&store), [] as [&str; 0]);

    main.run();
    assert_eq!(log(&store), ["elsewhere"]);
    assert_eq!(store.state().reduced_on, [std::thread::current().id()]);
}

#[test]
fn what_was_queued_first_is_reduced_first() {
    let (store, _main) = store();

    let elsewhere = store.clone();
    std::thread::spawn(move || elsewhere.send(Action::Say("queued")))
        .join()
        .unwrap();
    // The loop has not had its turn. This reduces what waits for it, too.
    store.send(Action::Say("sent"));

    assert_eq!(log(&store), ["queued", "sent"]);
}

#[test]
fn an_action_sent_while_the_state_is_borrowed_waits_for_the_loop() {
    let (store, main) = store();

    let state = store.state();
    store.send(Action::Say("held"));
    assert!(state.log.is_empty());
    drop(state);

    main.run();
    assert_eq!(log(&store), ["held"]);
}

#[test]
fn an_action_sent_from_a_reducer_is_reduced_after_the_one_being_reduced() {
    let (store, main) = store();

    store.send(Action::SendAgain);
    assert_eq!(log(&store), ["sending", "sent"]);

    main.run();
    assert_eq!(log(&store), ["sending", "sent", "again"]);
}

#[test]
fn an_effect_is_started_on_the_executor_and_its_actions_wait_for_the_loop() {
    let (store, main) = store();

    store.send(Action::Fetch);
    assert_eq!(log(&store), [] as [&str; 0]);

    main.run();
    assert_eq!(log(&store), ["fetched"]);
}

#[test]
fn quitting_from_a_send_stops_the_store() {
    let (store, main) = store();
    let changes = store.observe();
    let said = store.observe_map(|state| state.log.len());

    store.send(Action::Quit);
    store.send(Action::Say("after"));
    main.run();

    assert!(changes.has_changed().is_err());
    assert!(said.has_changed().is_err());
    assert_eq!(log(&store), [] as [&str; 0]);
}

#[test]
fn a_reducers_panic_stops_the_store_and_not_the_sender() {
    let (store, main) = store();
    let changes = store.observe();
    store.send(Action::Say("before"));

    store.send(Action::Panic);
    store.send(Action::Say("after"));
    main.run();

    assert!(changes.has_changed().is_err());
    assert_eq!(log(&store), ["before"]);
}

#[tokio::test]
async fn on_tokio_an_action_sent_from_the_loops_thread_is_reduced_at_once() {
    let store = Store::new(Feature::default(), State::default());
    // Lets the loop run once, on this thread: the runtime has no other.
    tokio::task::yield_now().await;

    store.send(Action::Say("one"));

    assert_eq!(log(&store), ["one"]);
}

/// Telling the observers would wait for the value to be let go of, by the
/// thread that is waiting.
#[test]
#[should_panic(expected = "holds a value borrowed from one of the store's observers")]
fn sending_while_holding_a_value_borrowed_from_an_observer_panics() {
    let (store, _main) = store();
    let said = store.observe_map(|state| state.log.len());

    let held = said.borrow();
    store.send(Action::Say("one"));
    drop(held);
}

#[test]
#[should_panic(expected = "holds a value borrowed from one of the store's observers")]
fn sending_while_holding_the_generation_panics() {
    let (store, _main) = store();
    let mut changes = store.observe();

    let held = changes.borrow_and_update();
    store.send(Action::Say("one"));
    drop(held);
}

#[test]
fn sending_once_the_value_is_let_go_of_is_fine() {
    let (store, _main) = store();
    let said = store.observe_map(|state| state.log.len());

    let before = *said.borrow();
    store.send(Action::Say("one"));

    assert_eq!((before, *said.borrow()), (0, 1));
}

#[test]
fn a_value_borrowed_from_another_stores_observer_is_no_concern() {
    let (store, _main) = store();
    let (other, _others_main) = self::store();
    let said = other.observe_map(|state| state.log.len());

    let held = said.borrow();
    store.send(Action::Say("one"));
    drop(held);

    assert_eq!(log(&store), ["one"]);
}

/// The sender is told, and the store is none the worse for it.
#[test]
fn the_store_goes_on_after_a_send_that_panicked() {
    let (store, _main) = store();
    let said = store.observe_map(|state| state.log.len());

    let held = said.borrow();
    let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.send(Action::Say("lost"));
    }));
    drop(held);
    assert!(sent.is_err());

    store.send(Action::Say("one"));
    assert_eq!(log(&store), ["one"]);
    assert_eq!(*said.borrow(), 1);
}
