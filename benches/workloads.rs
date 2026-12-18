//! Benchmarks shaped like the work an application gives a store, where
//! `benchmark.rs` isolates one cost at a time.
//!
//! Each one answers a question about how the store holds up as something
//! grows: the number of views watching it, the number of siblings an action
//! is routed past, the number of effects in flight, the rate at which one
//! effect sends.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use tca::{Effect, Reducer, ReducerExt, Scope, Store, case};

fn current_thread() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

/// A runtime as an application has it: several workers, and the I/O and time
/// drivers that `#[tokio::main]` turns on.
fn as_in_an_app() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

async fn until<S, A>(store: &Store<S, A>, done: impl Fn(&S) -> bool)
where
    S: Send + Sync + 'static,
    A: Send + 'static,
{
    let mut changes = store.observe();
    loop {
        if done(&store.state()) {
            return;
        }
        if changes.changed().await.is_err() {
            return;
        }
    }
}

// ---- many views, one of them affected ----

/// A window of `views` panels, each drawn by its own task. Every action
/// changes one panel, and the sender waits for that panel to notice.
mod views {
    use super::*;

    pub struct Panels;
    impl Reducer for Panels {
        type State = Vec<u64>;
        type Action = usize;
        fn reduce(&self, state: &mut Vec<u64>, panel: usize) -> Effect<usize> {
            state[panel] += 1;
            Effect::none()
        }
    }

    /// Each view waits on [`Store::observe`], so every action wakes them all,
    /// and each reads the state to find out whether it was meant.
    pub async fn every_view_wakes(views: usize, actions: usize) {
        let store = Store::new(Panels, vec![0u64; views]);
        let (seen, mut was_seen) = mpsc::unbounded_channel::<u64>();
        let mut tasks = JoinSet::new();
        for view in 0..views {
            let store = store.clone();
            let seen = seen.clone();
            // Subscribed here, not in the task: the first action must not
            // be reduced before the view is listening.
            let mut changes = store.observe();
            tasks.spawn(async move {
                let mut drawn = 0;
                while changes.changed().await.is_ok() {
                    let now = store.state()[view];
                    if now != drawn {
                        drawn = now;
                        let _ = seen.send(now);
                    }
                }
            });
        }
        for _ in 0..actions {
            store.send(0);
            was_seen.recv().await.unwrap();
        }
    }

    /// Each view waits on [`Store::observe_map`], so an action wakes only the
    /// view whose panel it changed.
    pub async fn only_the_affected_view_wakes(views: usize, actions: usize) {
        let store = Store::new(Panels, vec![0u64; views]);
        let (seen, mut was_seen) = mpsc::unbounded_channel::<u64>();
        let mut tasks = JoinSet::new();
        for view in 0..views {
            let seen = seen.clone();
            let mut panel = store.observe_map(move |panels: &Vec<u64>| panels[view]);
            tasks.spawn(async move {
                while panel.changed().await.is_ok() {
                    let _ = seen.send(*panel.borrow_and_update());
                }
            });
        }
        for _ in 0..actions {
            store.send(0);
            was_seen.recv().await.unwrap();
        }
    }

    /// As above, but nothing waits for the views: `actions` arrive in a
    /// burst while `views` projections are checked against each.
    pub async fn burst_under_watch(views: usize, actions: usize) {
        let store = Store::new(Panels, vec![0u64; views]);
        let watching: Vec<_> = (0..views)
            .map(|view| store.observe_map(move |panels: &Vec<u64>| panels[view]))
            .collect();
        for _ in 0..actions {
            store.send(0);
        }
        until(&store, |panels| panels[0] == actions as u64).await;
        black_box(watching);
    }

    pub fn register(c: &mut Criterion) {
        let runtime = current_thread();
        let actions = 1000;
        let mut group = c.benchmark_group("views");
        for views in [1usize, 10, 100] {
            group.bench_with_input(BenchmarkId::new("observe", views), &views, |b, &views| {
                b.to_async(&runtime)
                    .iter(|| every_view_wakes(views, actions))
            });
            group.bench_with_input(
                BenchmarkId::new("observe_map", views),
                &views,
                |b, &views| {
                    b.to_async(&runtime)
                        .iter(|| only_the_affected_view_wakes(views, actions))
                },
            );
            group.bench_with_input(
                BenchmarkId::new("burst_under_watch", views),
                &views,
                |b, &views| {
                    b.to_async(&runtime)
                        .iter(|| burst_under_watch(views, actions))
                },
            );
        }
        group.finish();
    }
}

// ---- a burst of actions on a runtime that has drivers to poll ----

mod bursts {
    use super::*;

    pub struct Counter;
    impl Reducer for Counter {
        type State = usize;
        type Action = ();
        fn reduce(&self, state: &mut usize, _: ()) -> Effect<()> {
            *state += 1;
            Effect::none()
        }
    }

    pub async fn burst(size: usize) {
        let store = Store::new(Counter, 0usize);
        for _ in 0..size {
            store.send(());
        }
        until(&store, |count| *count == size).await;
    }

    /// One action at a time, each waited for, while an effect that never
    /// ends is in flight: the usual state of an application, which starts a
    /// subscription or two and keeps them.
    pub struct Subscribed;
    #[derive(Debug)]
    pub enum SubscribedAction {
        Subscribe,
        Bump,
    }
    impl Reducer for Subscribed {
        type State = usize;
        type Action = SubscribedAction;
        fn reduce(&self, state: &mut usize, action: SubscribedAction) -> Effect<SubscribedAction> {
            match action {
                SubscribedAction::Subscribe => Effect::run(|_send| std::future::pending::<()>()),
                SubscribedAction::Bump => {
                    *state += 1;
                    Effect::none()
                }
            }
        }
    }

    pub async fn one_at_a_time_while_subscribed(size: usize) {
        let store = Store::new(Subscribed, 0usize);
        store.send(SubscribedAction::Subscribe);
        let mut changes = store.observe();
        changes.changed().await.unwrap();
        for _ in 0..size {
            store.send(SubscribedAction::Bump);
            changes.changed().await.unwrap();
        }
        assert_eq!(*store.state(), size);
    }

    pub fn register(c: &mut Criterion) {
        let mut group = c.benchmark_group("bursts");

        let bare = current_thread();
        let with_drivers = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app = as_in_an_app();

        for size in [1000usize, 100_000] {
            group.bench_with_input(BenchmarkId::new("bare", size), &size, |b, &size| {
                b.to_async(&bare).iter(|| burst(size))
            });
            group.bench_with_input(BenchmarkId::new("with_drivers", size), &size, |b, &size| {
                b.to_async(&with_drivers).iter(|| burst(size))
            });
            group.bench_with_input(BenchmarkId::new("as_in_an_app", size), &size, |b, &size| {
                b.to_async(&app).iter(|| burst(size))
            });
        }
        group.bench_function("one_at_a_time_while_subscribed/1000", |b| {
            b.to_async(&bare)
                .iter(|| one_at_a_time_while_subscribed(1000))
        });
        group.finish();
    }
}

// ---- effects ----

mod effects {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    struct RequestId(usize);
    #[derive(Hash, PartialEq, Eq)]
    struct SearchId;
    #[derive(Hash, PartialEq, Eq)]
    struct StreamId;

    #[derive(Debug)]
    pub enum Action {
        /// Starts a request that answers at once.
        #[allow(dead_code)]
        Request(usize),
        /// As `Request`, tagged so it could be cancelled.
        CancellableRequest(usize),
        /// A request whose answer starts a second piece of work, as when a
        /// reply is saved or looked up further.
        #[allow(dead_code)]
        ChainedRequest(usize),
        /// As `ChainedRequest`, tagged: the second piece of work is started
        /// under the request's id.
        CancellableChainedRequest(usize),
        Loaded,
        /// Cancels the search in flight and starts another: what a search
        /// field does on every keystroke.
        Search,
        /// Starts one effect that sends this many actions.
        Stream(usize),
        CancellableStream(usize),
        Answered,
    }

    #[derive(Default)]
    pub struct State {
        pub answered: usize,
        pub searches: usize,
    }

    pub struct Feature;
    impl Reducer for Feature {
        type State = State;
        type Action = Action;
        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Request(_) => Effect::run(|send| async move {
                    send.send(Action::Answered);
                }),
                Action::CancellableRequest(id) => Effect::run(|send| async move {
                    send.send(Action::Answered);
                })
                .cancellable(RequestId(id)),
                Action::ChainedRequest(_) => Effect::run(|send| async move {
                    send.send(Action::Loaded);
                }),
                Action::CancellableChainedRequest(id) => Effect::run(|send| async move {
                    send.send(Action::Loaded);
                })
                .cancellable(RequestId(id)),
                Action::Loaded => Effect::run(|send| async move {
                    send.send(Action::Answered);
                }),
                Action::Search => {
                    state.searches += 1;
                    Effect::merge([
                        Effect::cancel(SearchId),
                        Effect::run(|_send| std::future::pending::<()>()).cancellable(SearchId),
                    ])
                }
                Action::Stream(count) => Effect::run(move |send| async move {
                    for _ in 0..count {
                        send.send(Action::Answered);
                    }
                }),
                Action::CancellableStream(count) => Effect::run(move |send| async move {
                    for _ in 0..count {
                        send.send(Action::Answered);
                    }
                })
                .cancellable(StreamId),
                Action::Answered => {
                    state.answered += 1;
                    Effect::none()
                }
            }
        }
    }

    #[derive(Default)]
    pub struct Mid {
        pub leaf: State,
    }
    #[derive(Debug)]
    pub enum MidAction {
        Leaf(Action),
    }
    #[derive(Default)]
    pub struct Root {
        pub mid: Mid,
    }
    #[derive(Debug)]
    pub enum RootAction {
        Mid(MidAction),
    }
    pub fn two_scopes_down() -> impl Reducer<State = Root, Action = RootAction> + Send + Sync {
        Scope::new(
            |s: &mut Root| &mut s.mid,
            case!(RootAction::Mid),
            Scope::new(|s: &mut Mid| &mut s.leaf, case!(MidAction::Leaf), Feature),
        )
    }

    pub async fn requests(size: usize, action: fn(usize) -> Action) {
        let store = Store::new(Feature, State::default());
        for id in 0..size {
            store.send(action(id));
        }
        until(&store, |s| s.answered == size).await;
    }

    pub async fn searches(size: usize) {
        let store = Store::new(Feature, State::default());
        for _ in 0..size {
            store.send(Action::Search);
        }
        until(&store, |s| s.searches == size).await;
    }

    pub async fn stream(size: usize, action: fn(usize) -> Action) {
        let store = Store::new(Feature, State::default());
        store.send(action(size));
        until(&store, |s| s.answered == size).await;
    }

    pub async fn stream_two_scopes_down(size: usize) {
        let store = Store::new(two_scopes_down(), Root::default());
        store.send(RootAction::Mid(MidAction::Leaf(Action::Stream(size))));
        until(&store, |s| s.mid.leaf.answered == size).await;
    }

    pub fn register(c: &mut Criterion) {
        let runtime = current_thread();
        let app = as_in_an_app();
        let mut group = c.benchmark_group("effects");
        let size = 1000usize;
        group.bench_function("requests/1000", |b| {
            b.to_async(&runtime)
                .iter(|| requests(size, Action::Request))
        });
        group.bench_function("cancellable_requests/1000", |b| {
            b.to_async(&runtime)
                .iter(|| requests(size, Action::CancellableRequest))
        });
        group.bench_function("chained_requests/1000", |b| {
            b.to_async(&runtime)
                .iter(|| requests(size, Action::ChainedRequest))
        });
        group.bench_function("cancellable_chained_requests/1000", |b| {
            b.to_async(&runtime)
                .iter(|| requests(size, Action::CancellableChainedRequest))
        });
        group.bench_function("searches_restarted/1000", |b| {
            b.to_async(&runtime).iter(|| searches(size))
        });
        let size = 10_000usize;
        group.bench_function("stream/10000", |b| {
            b.to_async(&runtime).iter(|| stream(size, Action::Stream))
        });
        group.bench_function("cancellable_stream/10000", |b| {
            b.to_async(&runtime)
                .iter(|| stream(size, Action::CancellableStream))
        });
        group.bench_function("stream_two_scopes_down/10000", |b| {
            b.to_async(&runtime).iter(|| stream_two_scopes_down(size))
        });
        group.bench_function("stream_as_in_an_app/10000", |b| {
            b.to_async(&app).iter(|| stream(size, Action::Stream))
        });
        group.finish();
    }
}

// ---- routing ----

/// A parent with sixteen children, and an action for the last of them:
/// what it costs for the fifteen before it to decline.
mod routing {
    use super::*;

    #[derive(Debug)]
    pub enum ChildAction {
        Bump,
        /// Makes the action as large as real ones are: an enum is as big
        /// as its biggest case.
        #[allow(dead_code)]
        Edited([u64; 12]),
    }

    pub struct Child;
    impl Reducer for Child {
        type State = u64;
        type Action = ChildAction;
        fn reduce(&self, state: &mut u64, action: ChildAction) -> Effect<ChildAction> {
            match action {
                ChildAction::Bump => *state += 1,
                ChildAction::Edited(to) => *state = to[0],
            }
            Effect::none()
        }
    }

    macro_rules! parent {
        ($($field:ident $case:ident),+) => {
            #[derive(Default)]
            pub struct State { $(pub $field: u64),+ }

            #[derive(Debug)]
            pub enum Action { $($case(ChildAction)),+ }

            pub fn parent() -> impl Reducer<State = State, Action = Action> {
                tca::reducer_fn(|_: &mut State, action: Action| -> Effect<Action> {
                    unreachable!("claimed by no child: {action:?}")
                })
                $(.then_first(Scope::new(|s: &mut State| &mut s.$field, case!(Action::$case), Child)))+
            }
        };
    }

    /// Puts `first` in front of `self`, so the macro can list children in
    /// order and still end with the catch-all.
    trait ThenFirst: Reducer + Sized {
        fn then_first<R>(self, first: R) -> tca::Combine<R, Self>
        where
            R: Reducer<State = Self::State, Action = Self::Action>,
        {
            first.then(self)
        }
    }
    impl<T: Reducer> ThenFirst for T {}

    parent!(
        a A, b B, c C, d D, e E, f F, g G, h H, i I, j J, k K, l L, m M, n N, o O, p P
    );

    pub fn register(c: &mut Criterion) {
        let reducer = parent();
        let mut state = State::default();
        let mut group = c.benchmark_group("routing");
        // The macro nests the chain so that the last child listed is tried
        // first, and the first last.
        group.bench_function("first_of_sixteen", |b| {
            b.iter(|| {
                black_box(
                    reducer
                        .reduce(&mut state, black_box(Action::P(ChildAction::Bump)))
                        .is_none(),
                )
            })
        });
        group.bench_function("last_of_sixteen", |b| {
            b.iter(|| {
                black_box(
                    reducer
                        .reduce(&mut state, black_box(Action::A(ChildAction::Bump)))
                        .is_none(),
                )
            })
        });
        group.finish();
    }
}

// ---- an executor of the application's ----

/// The same work with the store on Tokio by the front door, and on Tokio
/// handed over as if it were someone else's executor. The runtime is the
/// same one thread either way, so the difference is what the store adds to
/// run where it cannot ask for a task to be ended.
mod executors {
    use super::*;
    use effects::{Action, Feature, State};

    type MakeStore = fn() -> Store<State, Action>;

    fn on_tokio() -> Store<State, Action> {
        Store::new(Feature, State::default())
    }

    fn on_an_executor() -> Store<State, Action> {
        Store::new_with_executor(
            |task: tca::Task| drop(tokio::spawn(task)),
            Feature,
            State::default(),
        )
    }

    async fn burst(store: Store<State, Action>, size: usize) {
        for _ in 0..size {
            store.send(Action::Answered);
        }
        until(&store, |s| s.answered == size).await;
    }

    async fn one_at_a_time(store: Store<State, Action>, size: usize) {
        let mut changes = store.observe();
        for _ in 0..size {
            store.send(Action::Answered);
            changes.changed().await.unwrap();
        }
    }

    async fn requests(store: Store<State, Action>, size: usize, action: fn(usize) -> Action) {
        for id in 0..size {
            store.send(action(id));
        }
        until(&store, |s| s.answered == size).await;
    }

    pub fn register(c: &mut Criterion) {
        let runtime = current_thread();
        let mut group = c.benchmark_group("executors");
        let size = 1000usize;
        let stores: [(&str, MakeStore); 2] = [("tokio", on_tokio), ("other", on_an_executor)];
        for (name, store) in stores {
            group.bench_function(format!("burst/{name}/1000"), |b| {
                b.to_async(&runtime).iter(|| burst(store(), size))
            });
            group.bench_function(format!("one_at_a_time/{name}/1000"), |b| {
                b.to_async(&runtime).iter(|| one_at_a_time(store(), size))
            });
            group.bench_function(format!("requests/{name}/1000"), |b| {
                b.to_async(&runtime)
                    .iter(|| requests(store(), size, Action::Request))
            });
            group.bench_function(format!("cancellable_requests/{name}/1000"), |b| {
                b.to_async(&runtime)
                    .iter(|| requests(store(), size, Action::CancellableRequest))
            });
        }
        group.finish();
    }
}

criterion_group!(
    workloads,
    views::register,
    bursts::register,
    effects::register,
    routing::register,
    executors::register
);
criterion_main!(workloads);
