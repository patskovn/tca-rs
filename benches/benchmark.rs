use criterion::BenchmarkId;
use criterion::{Criterion, criterion_group, criterion_main};

use tca::Effect;
use tca::Reducer;

#[derive(Debug)]
struct Event {}

#[derive(Default, Clone, PartialEq, Eq)]
struct State {
    counter: usize,
}

#[derive(Debug)]
enum Action {
    StartButtonTapped,
    Event(Event),
}

struct Feature;
impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::StartButtonTapped => Effect::run(move |send| async move {
                send.send(Action::Event(Event {}));
            }),
            Action::Event(_) => {
                state.counter += 1;
                Effect::none()
            }
        }
    }
}

async fn store_direct_throughput(size: usize) {
    let store = tca::Store::new(Feature, State::default());
    let mut changes = store.observe();

    for _ in 0..size {
        store.send(Action::StartButtonTapped);
    }

    // `watch` coalesces and never lags, so there is no "skipped" case to
    // handle: just wait for the counter to reach its target.
    while changes.changed().await.is_ok() {
        if store.state().counter == size {
            return;
        }
    }
}

/// Deep parent -> child -> grandchild dispatch, the shape that used to cost a
/// full deep clone of the whole state per hop.
mod nested {
    use super::*;
    use tca::{ReducerExt, Scope, case};

    #[derive(Default, Clone, PartialEq, Eq)]
    pub struct Leaf {
        pub counter: usize,
    }

    #[derive(Debug)]
    pub enum LeafAction {
        Bump,
    }

    pub struct LeafFeature;
    impl Reducer for LeafFeature {
        type State = Leaf;
        type Action = LeafAction;
        fn reduce(&self, state: &mut Leaf, action: LeafAction) -> Effect<LeafAction> {
            match action {
                LeafAction::Bump => {
                    state.counter += 1;
                    Effect::none()
                }
            }
        }
    }

    #[derive(Default, Clone, PartialEq, Eq)]
    pub struct Mid {
        pub leaf: Leaf,
        pub padding: Vec<String>,
    }

    #[derive(Debug)]
    pub enum MidAction {
        Leaf(LeafAction),
        Forward,
    }

    pub struct MidFeature;
    impl Reducer for MidFeature {
        type State = Mid;
        type Action = MidAction;
        fn reduce(&self, state: &mut Mid, action: MidAction) -> Effect<MidAction> {
            Scope::new(
                |s: &mut Mid| &mut s.leaf,
                case!(MidAction::Leaf),
                LeafFeature,
            )
            .or_else(|_: &mut Mid, action| match action {
                MidAction::Forward => Effect::send(MidAction::Leaf(LeafAction::Bump)),
                MidAction::Leaf(_) => unreachable!(),
            })
            .reduce(state, action)
        }
    }

    #[derive(Default, Clone, PartialEq, Eq)]
    pub struct Root {
        pub mid: Mid,
    }

    #[derive(Debug)]
    pub enum RootAction {
        Mid(MidAction),
        Forward,
    }

    pub struct RootFeature;
    impl Reducer for RootFeature {
        type State = Root;
        type Action = RootAction;
        fn reduce(&self, state: &mut Root, action: RootAction) -> Effect<RootAction> {
            Scope::new(
                |s: &mut Root| &mut s.mid,
                case!(RootAction::Mid),
                MidFeature,
            )
            .or_else(|_: &mut Root, action| match action {
                RootAction::Forward => Effect::send(RootAction::Mid(MidAction::Forward)),
                RootAction::Mid(_) => unreachable!(),
            })
            .reduce(state, action)
        }
    }

    /// A state large enough that a per-action deep clone would dominate.
    pub fn heavy_state() -> Root {
        Root {
            mid: Mid {
                leaf: Leaf::default(),
                padding: (0..1000)
                    .map(|i| format!("message body number {i}"))
                    .collect(),
            },
        }
    }
}

async fn nested_dispatch_throughput(size: usize) {
    let store = tca::Store::new(nested::RootFeature, nested::heavy_state());
    let mut changes = store.observe();

    for _ in 0..size {
        store.send(nested::RootAction::Forward);
    }

    while changes.changed().await.is_ok() {
        if store.state().mid.leaf.counter == size {
            return;
        }
    }
}

fn store_throughput_bench(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let size: usize = 1000;
    c.bench_with_input(
        BenchmarkId::new("store_throughput_bench", size),
        &size,
        |b, &s| b.to_async(&runtime).iter(|| store_direct_throughput(s)),
    );
}

fn nested_dispatch_bench(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let size: usize = 1000;
    c.bench_with_input(
        BenchmarkId::new("nested_dispatch_bench", size),
        &size,
        |b, &s| b.to_async(&runtime).iter(|| nested_dispatch_throughput(s)),
    );
}

/// Micro-benchmarks that isolate one cost each. The two above measure whole
/// round trips; these say where the time inside them goes.
mod micro {
    use super::*;
    use std::hint::black_box;
    use tca::{Scope, Store, case};

    // ---- a store with nothing but a counter ----

    #[derive(Debug)]
    pub enum CounterAction {
        Bump,
        FanOut(usize),
    }

    pub struct Counter;
    impl Reducer for Counter {
        type State = usize;
        type Action = CounterAction;
        fn reduce(&self, state: &mut usize, action: CounterAction) -> Effect<CounterAction> {
            match action {
                CounterAction::Bump => {
                    *state += 1;
                    Effect::none()
                }
                CounterAction::FanOut(n) => Effect::send_all((0..n).map(|_| CounterAction::Bump)),
            }
        }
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

    /// The engine's cost per action when the reducer does nothing else.
    pub async fn plain_actions(size: usize) {
        let store = Store::new(Counter, 0usize);
        for _ in 0..size {
            store.send(CounterAction::Bump);
        }
        until(&store, |s| *s == size).await;
    }

    /// How an application uses a store: one action, wait to be told, draw,
    /// and only then the next. Nothing is ever waiting in the queue.
    pub async fn one_at_a_time(size: usize) {
        let store = Store::new(Counter, 0usize);
        let mut changes = store.observe();
        for _ in 0..size {
            store.send(CounterAction::Bump);
            changes.changed().await.unwrap();
        }
        assert_eq!(*store.state(), size);
    }

    /// One action that fans out into `size` synchronous sends.
    pub async fn fan_out(size: usize) {
        let store = Store::new(Counter, 0usize);
        store.send(CounterAction::FanOut(size));
        until(&store, |s| *s == size).await;
    }

    // ---- async effects started three features deep ----

    #[derive(Debug)]
    pub enum LeafAction {
        Start,
        Done,
    }
    pub struct Leaf;
    impl Reducer for Leaf {
        type State = usize;
        type Action = LeafAction;
        fn reduce(&self, state: &mut usize, action: LeafAction) -> Effect<LeafAction> {
            match action {
                LeafAction::Start => Effect::run(|send| async move {
                    send.send(LeafAction::Done);
                }),
                LeafAction::Done => {
                    *state += 1;
                    Effect::none()
                }
            }
        }
    }

    #[derive(Default)]
    pub struct Mid {
        pub leaf: usize,
    }
    #[derive(Debug)]
    pub enum MidAction {
        Leaf(LeafAction),
    }
    pub fn mid() -> impl Reducer<State = Mid, Action = MidAction> + Send + Sync {
        Scope::new(|s: &mut Mid| &mut s.leaf, case!(MidAction::Leaf), Leaf)
    }

    #[derive(Default)]
    pub struct Root {
        pub mid: Mid,
    }
    #[derive(Debug)]
    pub enum RootAction {
        Mid(MidAction),
    }
    pub fn root() -> impl Reducer<State = Root, Action = RootAction> + Send + Sync {
        Scope::new(|s: &mut Root| &mut s.mid, case!(RootAction::Mid), mid())
    }

    /// `size` async effects, each started two scopes down and sending one
    /// action back up through both.
    pub async fn mapped_effects(size: usize) {
        let store = Store::new(root(), Root::default());
        for _ in 0..size {
            store.send(RootAction::Mid(MidAction::Leaf(LeafAction::Start)));
        }
        until(&store, |s| s.mid.leaf == size).await;
    }

    // ---- cancellable effects ----

    #[derive(Hash, PartialEq, Eq)]
    struct Parked(usize);
    #[derive(Hash, PartialEq, Eq)]
    struct Short(usize);

    #[derive(Debug)]
    pub enum ChurnAction {
        Park(usize),
        Short(usize),
        Done,
    }
    pub struct Churn;
    impl Reducer for Churn {
        type State = usize;
        type Action = ChurnAction;
        fn reduce(&self, state: &mut usize, action: ChurnAction) -> Effect<ChurnAction> {
            match action {
                ChurnAction::Park(i) => {
                    Effect::run(|_send| std::future::pending::<()>()).cancellable(Parked(i))
                }
                ChurnAction::Short(i) => Effect::run(|send| async move {
                    send.send(ChurnAction::Done);
                })
                .cancellable(Short(i)),
                ChurnAction::Done => {
                    *state += 1;
                    Effect::none()
                }
            }
        }
    }

    /// `size` short cancellable effects finishing while `size` long-lived ones
    /// stay registered: what bookkeeping costs per finished effect.
    pub async fn cancellable_churn(size: usize) {
        let store = Store::new(Churn, 0usize);
        for i in 0..size {
            store.send(ChurnAction::Park(i));
        }
        for i in 0..size {
            store.send(ChurnAction::Short(i));
        }
        until(&store, |s| *s == size).await;
    }

    // ---- no store at all ----

    pub fn register(c: &mut Criterion) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let size: usize = 1000;

        c.bench_with_input(BenchmarkId::new("plain_actions", size), &size, |b, &s| {
            b.to_async(&runtime).iter(|| plain_actions(s))
        });
        c.bench_with_input(BenchmarkId::new("one_at_a_time", size), &size, |b, &s| {
            b.to_async(&runtime).iter(|| one_at_a_time(s))
        });
        c.bench_with_input(BenchmarkId::new("fan_out", size), &size, |b, &s| {
            b.to_async(&runtime).iter(|| fan_out(s))
        });

        // The same two with the store's task on another thread from the
        // caller, as under `#[tokio::main]`.
        let threads = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        c.bench_with_input(
            BenchmarkId::new("plain_actions_across_threads", size),
            &size,
            |b, &s| b.to_async(&threads).iter(|| plain_actions(s)),
        );
        c.bench_with_input(
            BenchmarkId::new("one_at_a_time_across_threads", size),
            &size,
            |b, &s| b.to_async(&threads).iter(|| one_at_a_time(s)),
        );
        c.bench_with_input(BenchmarkId::new("mapped_effects", size), &size, |b, &s| {
            b.to_async(&runtime).iter(|| mapped_effects(s))
        });
        c.bench_with_input(
            BenchmarkId::new("cancellable_churn", size),
            &size,
            |b, &s| b.to_async(&runtime).iter(|| cancellable_churn(s)),
        );

        // Composition alone: one action routed two scopes down, no store.
        c.bench_function("reduce_through_two_scopes", |b| {
            let reducer = nested::RootFeature;
            let mut state = nested::heavy_state();
            b.iter(|| {
                let effect = reducer.reduce(
                    &mut state,
                    nested::RootAction::Mid(nested::MidAction::Leaf(nested::LeafAction::Bump)),
                );
                black_box(effect.is_none())
            })
        });

        // What a view pays: deriving child stores, and reading through them.
        let _context = runtime.enter();
        let store = Store::new(nested::RootFeature, nested::heavy_state());
        c.bench_function("scope_two_levels", |b| {
            b.iter(|| {
                let mid = store.scope(|s| &s.mid, nested::RootAction::Mid);
                let leaf = mid.scope(|s| &s.leaf, nested::MidAction::Leaf);
                black_box(leaf)
            })
        });
        let mid = store.scope(|s| &s.mid, nested::RootAction::Mid);
        let leaf = mid.scope(|s| &s.leaf, nested::MidAction::Leaf);
        c.bench_function("state_read_root", |b| {
            b.iter(|| black_box(store.state().mid.leaf.counter))
        });
        c.bench_function("state_read_two_levels", |b| {
            b.iter(|| black_box(leaf.state().counter))
        });
        c.bench_function("store_clone", |b| b.iter(|| black_box(store.clone())));
    }
}

criterion_group!(
    store,
    store_throughput_bench,
    nested_dispatch_bench,
    micro::register
);
criterion_main!(store);
