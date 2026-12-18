//! What the store allocates, counted.
//!
//! Time is the wrong thing for a test to assert: it depends on the machine
//! and on what else the machine is doing. Allocations do not. A store that
//! starts allocating on a path that used not to is slower on every machine,
//! and these tests fail on all of them, the same way each time.
//!
//! The counts are budgets rather than exact figures, because some of what is
//! counted is Tokio's (a task, a block of its queue) and may differ between
//! its versions. Each budget says what it is made of.
//!
//! Every test runs its store on a runtime of one thread, the test's own, and
//! allocations are counted per thread, so tests running side by side do not
//! see each other's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;

use tca::{Effect, ForEach, Reducer, Scope, Store, Tracked, case, reducer_fn};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count_one() {
    // Not there once the thread is being torn down, when nothing is
    // measuring any more.
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

// SAFETY: every call is passed straight on to the system allocator; the only
// thing added is a count.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_one();
        unsafe { System.realloc(at, layout, new_size) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

/// Runs `test` on a runtime whose one thread is this one.
fn on_this_thread<F: Future>(test: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(test)
}

/// Lets the store reduce what it has been sent, and what that set off.
async fn settle() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

/// How many allocations `rounds` rounds of `round` make, once the store is
/// warm: its buffers grown, its queue's blocks made.
async fn allocated_by(rounds: usize, mut round: impl AsyncFnMut()) -> usize {
    for _ in 0..rounds {
        round().await;
    }
    settle().await;

    let before = allocations();
    for _ in 0..rounds {
        round().await;
    }
    settle().await;
    allocations() - before
}

const ROUNDS: usize = 1024;

/// Tokio's queue is a list of blocks of 32, made as it grows and reused
/// when it can be. Nothing else may allocate for an action that starts no
/// effect, so over many actions this is all that is left.
const QUEUE_BLOCKS: usize = ROUNDS / 32 + 2;

// ---- actions ----

fn counter() -> impl Reducer<State = u64, Action = u64> + Send + Sync {
    reducer_fn(|count: &mut u64, sends: u64| {
        *count += 1;
        // A chain of synchronous sends, each reduced in the same pass.
        match sends {
            0 => Effect::none(),
            more => Effect::send(more - 1),
        }
    })
}

#[test]
fn an_action_allocates_nothing() {
    on_this_thread(async {
        let store = Store::new(counter(), 0);
        let mut changes = store.observe();

        let allocated = allocated_by(ROUNDS, async || {
            store.send(0);
            changes.changed().await.unwrap();
        })
        .await;

        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

#[test]
fn a_burst_of_actions_allocates_nothing() {
    on_this_thread(async {
        let store = Store::new(counter(), 0);

        let allocated = allocated_by(1, async || {
            for _ in 0..ROUNDS {
                store.send(0);
            }
            settle().await;
        })
        .await;

        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

#[test]
fn actions_sent_from_a_reducer_allocate_nothing() {
    on_this_thread(async {
        let store = Store::new(counter(), 0);
        let mut changes = store.observe();

        let allocated = allocated_by(ROUNDS, async || {
            store.send(8);
            changes.changed().await.unwrap();
        })
        .await;

        assert_eq!(*store.state(), 2 * 9 * ROUNDS as u64);
        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

// ---- composition ----

mod nested {
    use super::*;

    #[derive(Default)]
    pub struct Leaf {
        pub count: u64,
    }
    #[derive(Debug)]
    pub enum LeafAction {
        Bump,
        Finished(u64),
    }
    #[derive(Default)]
    pub struct Mid {
        pub leaf: Leaf,
        pub finished: u64,
    }
    #[derive(Debug)]
    pub enum MidAction {
        Leaf(LeafAction),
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
        let leaf = reducer_fn(|leaf: &mut Leaf, action: LeafAction| match action {
            LeafAction::Bump => {
                leaf.count += 1;
                Effect::send(LeafAction::Finished(leaf.count))
            }
            LeafAction::Finished(_) => Effect::none(),
        });
        let mid = Scope::new(|mid: &mut Mid| &mut mid.leaf, case!(MidAction::Leaf), leaf)
            .on_delegate(case!(LeafAction::Finished), |mid: &mut Mid, count| {
                mid.finished = count;
                Effect::none()
            });
        Scope::new(|root: &mut Root| &mut root.mid, case!(RootAction::Mid), mid)
    }

    pub fn bump() -> RootAction {
        RootAction::Mid(MidAction::Leaf(LeafAction::Bump))
    }
}

/// Routing an action down through scopes, and a delegate back up, is
/// function calls and nothing more.
#[test]
fn routing_through_scopes_allocates_nothing() {
    on_this_thread(async {
        let store = Store::new(nested::root(), nested::Root::default());
        let mut changes = store.observe();

        let allocated = allocated_by(ROUNDS, async || {
            store.send(nested::bump());
            changes.changed().await.unwrap();
        })
        .await;

        assert_eq!(store.state().mid.finished, 2 * ROUNDS as u64);
        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

#[test]
fn an_action_for_an_element_allocates_nothing() {
    type Rows = HashMap<u32, u64>;
    #[derive(Debug)]
    enum Action {
        Row(u32, ()),
    }
    let reducer = ForEach::new(
        |rows: &mut Rows, id: &u32| rows.get_mut(id),
        case!(Action::Row(id, action)),
        reducer_fn(|row: &mut u64, _: ()| {
            *row += 1;
            Effect::none()
        }),
    );
    let mut rows: Rows = (0..100).map(|id| (id, 0)).collect();

    let before = allocations();
    for id in 0..100 {
        assert!(reducer.reduce(&mut rows, Action::Row(id, ())).is_none());
    }

    assert_eq!(allocations() - before, 0);
    assert!(rows.values().all(|row| *row == 1));
}

// ---- views ----

/// A scoped store is one allocation, whatever it is scoped from. A view
/// that derives its children's stores each frame pays this per child.
#[test]
fn a_scoped_store_is_one_allocation() {
    on_this_thread(async {
        let store = Store::new(nested::root(), nested::Root::default());

        let before = allocations();
        let mid = store.scope(|root| &root.mid, nested::RootAction::Mid);
        let one = allocations() - before;
        let leaf = mid.scope(|mid| &mid.leaf, nested::MidAction::Leaf);
        let two = allocations() - before;

        assert_eq!((one, two), (1, 2));
        drop((mid, leaf));
    });
}

#[test]
fn reading_and_cloning_a_store_allocate_nothing() {
    on_this_thread(async {
        let store = Store::new(nested::root(), nested::Root::default());
        let leaf = store
            .scope(|root| &root.mid, nested::RootAction::Mid)
            .scope(|mid| &mid.leaf, nested::MidAction::Leaf);

        let before = allocations();
        for _ in 0..100 {
            let copy = leaf.clone();
            assert_eq!(copy.state().count, 0);
            assert_eq!(store.state().mid.finished, 0);
        }

        assert_eq!(allocations() - before, 0);
    });
}

/// Checking projections is part of every action once anything is watched,
/// so it must not allocate: not when the value is as it was, and not, for a
/// value that owns nothing, when it has changed.
#[test]
fn watched_projections_are_checked_without_allocating() {
    #[derive(Default)]
    struct State {
        counts: [u64; 2],
        list: Tracked<Vec<u64>>,
    }
    on_this_thread(async {
        let store = Store::new(
            reducer_fn(|state: &mut State, which: usize| {
                state.counts[which] += 1;
                Effect::none()
            }),
            State::default(),
        );
        let _changing = store.observe_map(|state: &State| state.counts[0]);
        let _steady: Vec<_> = (0..16)
            .map(|_| store.observe_map(|state: &State| state.counts[1]))
            .collect();
        let _tracked = store.observe_map(|state: &State| state.list.revision());
        let mut changes = store.observe();

        let allocated = allocated_by(ROUNDS, async || {
            store.send(0);
            changes.changed().await.unwrap();
        })
        .await;

        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

// ---- effects ----

#[derive(Hash, PartialEq, Eq)]
struct RequestId(u64);
#[derive(Hash, PartialEq, Eq)]
struct SearchId;

#[derive(Debug)]
enum Request {
    Start,
    StartCancellable,
    Search,
    Answered,
}

#[derive(Default)]
struct Requests {
    started: u64,
    answered: u64,
}

fn requests() -> impl Reducer<State = Requests, Action = Request> + Send + Sync {
    reducer_fn(|state: &mut Requests, action: Request| match action {
        Request::Start => {
            state.started += 1;
            Effect::run(|send| async move { send.send(Request::Answered) })
        }
        Request::StartCancellable => {
            state.started += 1;
            Effect::run(|send| async move { send.send(Request::Answered) })
                .cancellable(RequestId(state.started))
        }
        Request::Search => {
            state.started += 1;
            Effect::merge([
                Effect::cancel(SearchId),
                Effect::run(|_send| std::future::pending::<()>()).cancellable(SearchId),
            ])
        }
        Request::Answered => {
            state.answered += 1;
            Effect::none()
        }
    })
}

/// What one round of `action` allocates, averaged over many.
fn per_effect(action: fn() -> Request, answered: bool) -> f64 {
    per_effect_on(Runs::OnTokio, action, answered)
}

enum Runs {
    OnTokio,
    /// On an executor of the application's. It is Tokio here too, so that
    /// what is counted is what the store adds, not what another executor
    /// allocates for itself.
    OnAnExecutor,
}

fn per_effect_on(runs: Runs, action: fn() -> Request, answered: bool) -> f64 {
    on_this_thread(async {
        let store = match runs {
            Runs::OnTokio => Store::new(requests(), Requests::default()),
            Runs::OnAnExecutor => Store::new_with_executor(
                |task: tca::Task| drop(tokio::spawn(task)),
                requests(),
                Requests::default(),
            ),
        };
        let mut changes = store.observe();

        let mut sent = 0;
        let allocated = allocated_by(ROUNDS, async || {
            store.send(action());
            sent += 1;
            loop {
                let done = {
                    let state = store.state();
                    state.started >= sent && (!answered || state.answered >= sent)
                };
                if done {
                    return;
                }
                changes.changed().await.unwrap();
            }
        })
        .await;

        allocated as f64 / ROUNDS as f64
    })
}

/// An effect's own allocations: the future it runs, the task that runs it,
/// and the sender it is handed. Three, and a share of a queue block for the
/// two actions of each round.
#[test]
fn an_effect_allocates_its_future_its_task_and_its_sender() {
    let each = per_effect(|| Request::Start, true);
    assert!(each <= 3.2, "{each} allocations for each effect");
}

/// Tagging an effect adds its id, the chain of ids it runs under, and the
/// token that travels with what it sends: three more, six in all. The
/// registry that finds it by id grows by doubling, which is the little over.
#[test]
fn a_cancellable_effect_allocates_three_more_for_its_tag() {
    let each = per_effect(|| Request::StartCancellable, true);
    assert!(each <= 6.2, "{each} allocations for each effect");
}

/// On an executor that is not asked to end tasks, each effect carries the
/// means of ending it: a switch, and the box that holds the two together.
/// Two more, five in all.
#[test]
fn an_effect_on_another_executor_allocates_two_more_to_be_ended_by() {
    let each = per_effect_on(Runs::OnAnExecutor, || Request::Start, true);
    assert!(each <= 5.2, "{each} allocations for each effect");
}

#[test]
fn a_cancellable_effect_on_another_executor_allocates_the_same_two_more() {
    let each = per_effect_on(Runs::OnAnExecutor, || Request::StartCancellable, true);
    assert!(each <= 8.2, "{each} allocations for each effect");
}

/// The loop is one task whatever it runs on: an action still allocates
/// nothing.
#[test]
fn an_action_on_another_executor_allocates_nothing() {
    on_this_thread(async {
        let store =
            Store::new_with_executor(|task: tca::Task| drop(tokio::spawn(task)), counter(), 0);
        let mut changes = store.observe();

        let allocated = allocated_by(ROUNDS, async || {
            store.send(0);
            changes.changed().await.unwrap();
        })
        .await;

        assert!(
            allocated <= QUEUE_BLOCKS,
            "{allocated} for {ROUNDS} actions"
        );
    });
}

/// A search restarted on each keystroke: the cancel has an id of its own,
/// and the merge of the two a list. Seven in all, with nothing sent back to
/// need a sender, and the tasks cancelled are forgotten rather than kept.
#[test]
fn restarting_an_effect_allocates_no_more_each_time() {
    let each = per_effect(|| Request::Search, false);
    assert!(each <= 7.5, "{each} allocations for each restart");
}
