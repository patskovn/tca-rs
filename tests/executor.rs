//! A store on an executor that is not Tokio's.
//!
//! Nothing in this file starts a Tokio runtime, and the executor is a few
//! plain threads. So everything here that works, works without one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use tca::{Effect, Executor, Reducer, Store, Task, reducer_fn};

/// How long to wait for something that should happen at once. Only ever
/// waited out in full by a failing test.
const PATIENCE: Duration = Duration::from_secs(2);

/// A thread pool, as small as one can be made.
#[derive(Clone)]
struct Pool {
    ready: mpsc::Sender<Arc<Job>>,
    spawned: Arc<AtomicUsize>,
}

struct Job {
    work: Mutex<Option<Task>>,
    ready: mpsc::Sender<Arc<Job>>,
}

impl Wake for Job {
    fn wake(self: Arc<Self>) {
        let _ = self.ready.send(self.clone());
    }
}

impl Pool {
    fn new(threads: usize) -> Self {
        Self::named("pool", threads)
    }

    fn named(name: &'static str, threads: usize) -> Self {
        let (ready, jobs) = mpsc::channel::<Arc<Job>>();
        let jobs = Arc::new(Mutex::new(jobs));
        for thread in 0..threads {
            let jobs = jobs.clone();
            std::thread::Builder::new()
                .name(format!("{name}-{thread}"))
                .spawn(move || {
                    loop {
                        let next = jobs.lock().unwrap().recv();
                        let Ok(job) = next else { return };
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
                })
                .unwrap();
        }
        Self {
            ready,
            spawned: Arc::default(),
        }
    }

    fn spawned(&self) -> usize {
        self.spawned.load(Ordering::Relaxed)
    }
}

impl Executor for Pool {
    fn spawn(&self, task: Task) {
        self.spawned.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            work: Mutex::new(Some(task)),
            ready: self.ready.clone(),
        });
        let _ = self.ready.send(job);
    }
}

fn on_the_pool() -> bool {
    std::thread::current()
        .name()
        .is_some_and(|name| name.starts_with("pool-"))
}

/// Waits until `done` holds. False if it never does.
fn eventually(done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + PATIENCE;
    while !done() {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    true
}

/// Sends on a channel when it is dropped: how a test sees that work it
/// cannot otherwise look into has been let go of.
struct SaysWhenDropped(mpsc::Sender<&'static str>, &'static str);

impl Drop for SaysWhenDropped {
    fn drop(&mut self) {
        let _ = self.0.send(self.1);
    }
}

#[derive(Hash, PartialEq, Eq)]
struct Work;

#[derive(Debug)]
enum Action {
    Add(u64),
    /// Starts an effect that answers `Add(1)` from wherever it runs.
    Fetch,
    /// Starts an effect that waits for ever.
    Wait,
    Cancel,
    Quit,
    Panic,
    PanicInEffect,
}

#[derive(Default)]
struct State {
    total: u64,
    reduced_off_the_pool: u64,
    fetched_off_the_pool: Arc<AtomicUsize>,
}

/// What the feature holds for as long as the store keeps it, and what its
/// waiting effect holds for as long as it is alive.
struct Feature {
    dropped: mpsc::Sender<&'static str>,
    _held: SaysWhenDropped,
}

impl Feature {
    fn new() -> (Self, mpsc::Receiver<&'static str>) {
        let (dropped, drops) = mpsc::channel();
        let feature = Self {
            _held: SaysWhenDropped(dropped.clone(), "reducer"),
            dropped,
        };
        (feature, drops)
    }
}

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        if !on_the_pool() {
            state.reduced_off_the_pool += 1;
        }
        match action {
            Action::Add(by) => {
                state.total += by;
                Effect::none()
            }
            Action::Fetch => {
                let off_the_pool = state.fetched_off_the_pool.clone();
                Effect::run(|send| async move {
                    if !on_the_pool() {
                        off_the_pool.fetch_add(1, Ordering::Relaxed);
                    }
                    send.send(Action::Add(1));
                })
            }
            Action::Wait => {
                let held = SaysWhenDropped(self.dropped.clone(), "effect");
                Effect::run(|_send| async move {
                    let _held = held;
                    std::future::pending::<()>().await;
                })
                .cancellable(Work)
            }
            Action::Cancel => Effect::cancel(Work),
            Action::Quit => Effect::quit(),
            Action::Panic => panic!("on purpose, in a reducer"),
            Action::PanicInEffect => {
                Effect::run(|_send| async move { panic!("on purpose, in an effect") })
            }
        }
    }
}

fn store(pool: &Pool) -> (Store<State, Action>, mpsc::Receiver<&'static str>) {
    let (feature, drops) = Feature::new();
    let store = Store::new_with_executor(pool.clone(), feature, State::default());
    (store, drops)
}

/// Whether the store's observers have been told that it stopped.
fn closes(store: &Store<State, Action>) -> bool {
    let changes = store.observe();
    eventually(|| changes.has_changed().is_err())
}

#[test]
fn actions_are_reduced_on_the_executor() {
    let pool = Pool::new(2);
    let (store, _drops) = store(&pool);

    for _ in 0..1000 {
        store.send(Action::Add(1));
    }

    assert!(eventually(|| store.state().total == 1000));
    assert_eq!(store.state().reduced_off_the_pool, 0);
    assert_eq!(pool.spawned(), 1, "the loop, and nothing else");
}

#[test]
fn effects_run_on_the_executor_and_are_heard_from() {
    let pool = Pool::new(2);
    let (store, _drops) = store(&pool);

    for _ in 0..100 {
        store.send(Action::Fetch);
    }

    assert!(eventually(|| store.state().total == 100));
    assert_eq!(
        store.state().fetched_off_the_pool.load(Ordering::Relaxed),
        0
    );
    assert_eq!(pool.spawned(), 101, "the loop, and each effect");
}

#[test]
fn observers_are_told_from_the_executor() {
    let pool = Pool::new(1);
    let (store, _drops) = store(&pool);
    let mut changes = store.observe();
    let mut total = store.observe_map(|state| state.total);

    store.send(Action::Add(5));

    // Waited for with no runtime at all: the receivers are woken by the
    // pool's thread, whoever is waiting.
    futures::executor::block_on(async {
        changes.changed().await.unwrap();
        total.changed().await.unwrap();
    });
    assert_eq!(*total.borrow(), 5);
}

#[test]
fn a_scoped_store_sends_and_reads_through_the_executor() {
    let pool = Pool::new(1);
    let store = Store::new_with_executor(
        pool.clone(),
        tca::Scope::new(
            |state: &mut (u64, u64)| &mut state.1,
            tca::case!(Outer::Inner),
            reducer_fn(|count: &mut u64, by: u64| {
                *count += by;
                Effect::none()
            }),
        ),
        (0, 0),
    );
    #[derive(Debug)]
    enum Outer {
        Inner(u64),
    }
    let child = store.scope(|state| &state.1, Outer::Inner);

    child.send(3);

    assert!(eventually(|| *child.state() == 3));
}

#[test]
fn cancelling_ends_an_effect_where_it_waits() {
    let pool = Pool::new(2);
    let (store, drops) = store(&pool);

    store.send(Action::Wait);
    store.send(Action::Add(1));
    assert!(eventually(|| store.state().total == 1));
    assert!(drops.try_recv().is_err(), "ended with no one cancelling it");

    store.send(Action::Cancel);

    assert_eq!(drops.recv_timeout(PATIENCE), Ok("effect"));
    // And the store goes on.
    store.send(Action::Add(1));
    assert!(eventually(|| store.state().total == 2));
}

#[test]
fn dropping_the_last_handle_ends_the_loop_and_its_effects() {
    let pool = Pool::new(2);
    let (store, drops) = store(&pool);
    let changes = store.observe();

    store.send(Action::Wait);
    store.send(Action::Add(1));
    assert!(eventually(|| store.state().total == 1));

    drop(store);

    let mut dropped = vec![
        drops.recv_timeout(PATIENCE).unwrap(),
        drops.recv_timeout(PATIENCE).unwrap(),
    ];
    dropped.sort_unstable();
    assert_eq!(dropped, ["effect", "reducer"]);
    assert!(eventually(|| changes.has_changed().is_err()));
}

#[test]
fn a_store_dropped_before_its_loop_ever_ran_is_cleaned_up() {
    // No threads: nothing is polled until some are given.
    let (ready, parked) = mpsc::channel::<Arc<Job>>();
    let pool = Pool {
        ready,
        spawned: Arc::default(),
    };
    let (store, drops) = store(&pool);
    store.send(Action::Wait);
    drop(store);
    assert!(drops.try_recv().is_err());

    // The loop is polled for the first time with its store already gone.
    let job = parked.recv_timeout(PATIENCE).unwrap();
    let ended = job
        .work
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .as_mut()
        .poll(&mut Context::from_waker(&Waker::from(job.clone())))
        .is_ready();

    assert!(ended);
    assert_eq!(drops.recv_timeout(PATIENCE), Ok("reducer"));
    assert_eq!(pool.spawned(), 1, "an effect was started for a dead store");
}

#[test]
fn quitting_ends_effects_and_tells_observers() {
    let pool = Pool::new(2);
    let (store, drops) = store(&pool);

    store.send(Action::Wait);
    store.send(Action::Quit);

    assert_eq!(drops.recv_timeout(PATIENCE), Ok("effect"));
    assert!(closes(&store));
    store.send(Action::Add(1));
    assert_eq!(store.state().total, 0);
}

/// A reducer's panic stops its store, as on Tokio, and goes no further: the
/// executor's thread is not the store's to take down. One thread here, so a
/// second store working afterwards is that thread having survived.
#[test]
fn a_reducer_panic_stops_the_store_and_spares_the_executor() {
    let pool = Pool::new(1);
    let (doomed, drops) = store(&pool);

    doomed.send(Action::Wait);
    doomed.send(Action::Panic);

    assert!(closes(&doomed));
    assert_eq!(drops.recv_timeout(PATIENCE), Ok("effect"));

    let (other, _drops) = store(&pool);
    other.send(Action::Add(1));
    assert!(eventually(|| other.state().total == 1));
}

#[test]
fn an_effect_panic_ends_that_effect_only() {
    let pool = Pool::new(1);
    let (store, _drops) = store(&pool);

    store.send(Action::PanicInEffect);
    store.send(Action::Fetch);

    assert!(eventually(|| store.state().total == 1));
}

/// A long run of actions must not keep an executor's thread to itself.
/// With one thread, a task spawned behind the run gets in before it ends.
#[test]
fn a_long_run_of_actions_makes_way_for_other_tasks() {
    let pool = Pool::new(1);
    let store = Store::new_with_executor(
        pool.clone(),
        reducer_fn(|count: &mut u64, by: u64| {
            // About 20 µs: a few to a turn of the loop.
            let until = Instant::now() + Duration::from_micros(20);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
            *count += by;
            Effect::none()
        }),
        0u64,
    );

    const ACTIONS: u64 = 2000;
    for _ in 0..ACTIONS {
        store.send(1);
    }
    let (got_in, at) = mpsc::channel();
    let seen = store.clone();
    pool.spawn(Box::pin(async move {
        let _ = got_in.send(*seen.state());
    }));

    let at = at.recv_timeout(PATIENCE).unwrap();
    assert!(at < ACTIONS, "the other task waited for all {ACTIONS}");
    assert!(eventually(|| *store.state() == ACTIONS));
}

/// As a GUI wants it: reducers on one thread, the effects on others.
#[test]
fn the_loop_can_be_given_a_place_of_its_own() {
    struct Split {
        main: Pool,
        background: Pool,
    }

    impl Executor for Split {
        fn spawn(&self, task: Task) {
            self.background.spawn(task);
        }
        fn spawn_loop(&self, task: Task) {
            self.main.spawn(task);
        }
    }

    #[derive(Default)]
    struct Seen {
        reduced_on: Vec<String>,
        fetched_on: Vec<String>,
    }
    enum Action {
        Fetch,
        Fetched(String),
    }
    fn here() -> String {
        std::thread::current().name().unwrap_or("?").to_owned()
    }

    let main = Pool::named("main", 1);
    let background = Pool::named("background", 2);
    let store = Store::new_with_executor(
        Split {
            main: main.clone(),
            background: background.clone(),
        },
        reducer_fn(|seen: &mut Seen, action: Action| {
            seen.reduced_on.push(here());
            match action {
                Action::Fetch => {
                    Effect::run(|send| async move { send.send(Action::Fetched(here())) })
                }
                Action::Fetched(on) => {
                    seen.fetched_on.push(on);
                    Effect::none()
                }
            }
        }),
        Seen::default(),
    );

    for _ in 0..50 {
        store.send(Action::Fetch);
    }

    assert!(eventually(|| store.state().fetched_on.len() == 50));
    let seen = store.state();
    assert!(seen.reduced_on.iter().all(|on| on == "main-0"));
    assert!(
        seen.fetched_on
            .iter()
            .all(|on| on.starts_with("background-"))
    );
    assert_eq!(main.spawned(), 1);
    assert_eq!(background.spawned(), 50);
}

#[test]
fn a_closure_is_an_executor() {
    let pool = Pool::new(1);
    let store = Store::new_with_executor(
        move |task| pool.spawn(task),
        reducer_fn(|count: &mut u64, by: u64| {
            *count += by;
            Effect::none()
        }),
        0u64,
    );

    store.send(2);

    assert!(eventually(|| *store.state() == 2));
}
