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
            Scope::new(|s: &mut Mid| &mut s.leaf, case!(MidAction::Leaf), LeafFeature)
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
            Scope::new(|s: &mut Root| &mut s.mid, case!(RootAction::Mid), MidFeature)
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
                padding: (0..1000).map(|i| format!("message body number {i}")).collect(),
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

criterion_group!(store, store_throughput_bench, nested_dispatch_bench);
criterion_main!(store);
