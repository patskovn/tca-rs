//! What the store does when things go wrong or race: a reducer that panics,
//! effects that are cancelled mid-flight, reducers that send in a circle.
//!
//! Everything here goes through the public API only.

use std::sync::Arc;
use std::time::Duration;

use tca::{AnyActionSender, Effect, Reducer, Store, TestStore};
use tokio::sync::mpsc;

/// How long to wait for something that should happen at once. Only ever
/// waited out in full by a failing test.
const PATIENCE: Duration = Duration::from_secs(2);

/// Waits until `done` holds for the store's state. False if it never does.
async fn settles_within<S, A>(
    patience: Duration,
    store: &Store<S, A>,
    done: impl Fn(&S) -> bool,
) -> bool
where
    S: Send + Sync + 'static,
    A: Send + 'static,
{
    let mut changes = store.observe();
    let settled = async {
        loop {
            if done(&store.state()) {
                return true;
            }
            if changes.changed().await.is_err() {
                return done(&store.state());
            }
        }
    };
    tokio::time::timeout(patience, settled)
        .await
        .unwrap_or(false)
}

async fn settles<S, A>(store: &Store<S, A>, done: impl Fn(&S) -> bool) -> bool
where
    S: Send + Sync + 'static,
    A: Send + 'static,
{
    settles_within(PATIENCE, store, done).await
}

/// Waits for the store to say it is finished. False if it never does.
async fn closes<S, A>(store: &Store<S, A>) -> bool
where
    S: Send + Sync + 'static,
    A: Send + 'static,
{
    let mut changes = store.observe();
    let closed = async { while changes.changed().await.is_ok() {} };
    tokio::time::timeout(PATIENCE, closed).await.is_ok()
}

/// Says when it is dropped: held by an effect, it reports the effect ending.
struct SaysWhenDropped(mpsc::UnboundedSender<()>);

impl Drop for SaysWhenDropped {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

async fn was_dropped(dropped: &mut mpsc::UnboundedReceiver<()>) -> bool {
    matches!(
        tokio::time::timeout(PATIENCE, dropped.recv()).await,
        Ok(Some(()))
    )
}

// ---- a reducer that panics ----

mod fragile {
    use super::*;

    #[derive(Debug)]
    pub enum Action {
        Boom,
        Bump,
    }

    pub struct Feature;

    impl Reducer for Feature {
        type State = u32;
        type Action = Action;

        fn reduce(&self, state: &mut u32, action: Action) -> Effect<Action> {
            match action {
                Action::Boom => panic!("a bug in the reducer"),
                Action::Bump => {
                    *state += 1;
                    Effect::none()
                }
            }
        }
    }
}

/// A reducer panic ends the engine. Observers must be told, or an event loop
/// waiting on them sits there for ever with a dead store behind it.
#[tokio::test]
async fn a_panicking_reducer_closes_the_store() {
    let store = Store::new(fragile::Feature, 0);
    let mut changes = store.observe();
    store.send(fragile::Action::Boom);

    let closed = async { while changes.changed().await.is_ok() {} };
    assert!(
        tokio::time::timeout(PATIENCE, closed).await.is_ok(),
        "observers were left waiting on a store whose reducer had panicked"
    );
}

/// Once it has, a new observer learns at once too, and nothing sent is kept.
#[tokio::test]
async fn a_store_whose_reducer_panicked_stays_closed() {
    let store = Store::new(fragile::Feature, 0);
    store.send(fragile::Action::Boom);
    assert!(closes(&store).await);

    let mut late = store.observe();
    assert!(
        late.changed().await.is_err(),
        "a late observer was not told"
    );

    store.send(fragile::Action::Bump);
    tokio::task::yield_now().await;
    assert_eq!(*store.state(), 0);
}

// ---- reducers that send in a circle ----

mod cyclic {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    pub struct Nothing;

    #[derive(Debug, Clone, Copy)]
    pub enum Shape {
        /// `send` on its own.
        Bare,
        /// `send` beside another effect.
        Merged,
        /// `send` tagged with a cancellation id.
        Tagged,
    }

    #[derive(Debug)]
    pub enum Action {
        Spin,
        Ping,
    }

    pub struct Feature(pub Shape);

    impl Reducer for Feature {
        type State = u32;
        type Action = Action;

        fn reduce(&self, pings: &mut u32, action: Action) -> Effect<Action> {
            match action {
                Action::Spin => match self.0 {
                    Shape::Bare => Effect::send(Action::Spin),
                    Shape::Merged => {
                        Effect::merge([Effect::send(Action::Spin), Effect::cancel(Nothing)])
                    }
                    Shape::Tagged => Effect::send(Action::Spin).cancellable(Nothing),
                },
                Action::Ping => {
                    *pings += 1;
                    Effect::none()
                }
            }
        }
    }

    /// Whether a store running `shape` gets past the cycle to the next action.
    pub fn recovers(shape: Shape) -> bool {
        // Its own runtime, with a second thread: an engine stuck in a cycle
        // never yields, and would otherwise hang the test with it.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap();

        let recovered = runtime.block_on(async {
            let store = Store::new(Feature(shape), 0);
            store.send(Action::Spin);
            store.send(Action::Ping);
            settles_within(Duration::from_millis(500), &store, |pings| *pings == 1).await
        });
        // Not joined, for the same reason.
        runtime.shutdown_background();
        recovered
    }
}

/// A reducer that sends to itself must not take the engine down with it,
/// whatever the send is wrapped in. The cycle is cut and the next action runs.
#[test]
fn a_bare_cycle_of_sends_is_cut_short() {
    assert!(cyclic::recovers(cyclic::Shape::Bare));
}

#[test]
fn a_cycle_of_sends_inside_a_merge_is_cut_short() {
    assert!(cyclic::recovers(cyclic::Shape::Merged));
}

#[test]
fn a_cycle_of_tagged_sends_is_cut_short() {
    assert!(cyclic::recovers(cyclic::Shape::Tagged));
}

// ---- cancellation ----

mod tagged {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    pub struct Inner;
    #[derive(Hash, PartialEq, Eq)]
    pub struct Outer;

    #[derive(Debug)]
    pub enum Action {
        /// An effect tagged with both ids.
        Start,
        /// A plain effect, started by an action sent from inside `Outer`.
        Kick,
        StartPlain,
        Stop(Which),
    }

    #[derive(Debug, Clone, Copy)]
    pub enum Which {
        Inner,
        Outer,
    }

    pub struct Feature {
        pub ended: mpsc::UnboundedSender<()>,
    }

    impl Feature {
        fn forever(&self) -> Effect<Action> {
            let alive = SaysWhenDropped(self.ended.clone());
            Effect::run(move |_send| async move {
                let _alive = alive;
                std::future::pending::<()>().await
            })
        }
    }

    impl Reducer for Feature {
        type State = ();
        type Action = Action;

        fn reduce(&self, _: &mut (), action: Action) -> Effect<Action> {
            match action {
                Action::Start => self.forever().cancellable(Inner).cancellable(Outer),
                Action::Kick => Effect::send(Action::StartPlain).cancellable(Outer),
                Action::StartPlain => self.forever(),
                Action::Stop(Which::Inner) => Effect::cancel(Inner),
                Action::Stop(Which::Outer) => Effect::cancel(Outer),
            }
        }
    }
}

/// An effect tagged twice answers to both ids: a parent can tag what a child
/// already tagged, and cancel the lot.
#[tokio::test]
async fn an_effect_tagged_twice_is_cancelled_by_its_inner_id() {
    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(tagged::Feature { ended }, ());

    store.send(tagged::Action::Start);
    store.send(tagged::Action::Stop(tagged::Which::Inner));

    assert!(was_dropped(&mut has_ended).await);
}

#[tokio::test]
async fn an_effect_tagged_twice_is_cancelled_by_its_outer_id() {
    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(tagged::Feature { ended }, ());

    store.send(tagged::Action::Start);
    store.send(tagged::Action::Stop(tagged::Which::Outer));

    assert!(was_dropped(&mut has_ended).await);
}

/// An id covers what its effect leads to: an action sent from inside it
/// starts work under the same id.
#[tokio::test]
async fn an_id_covers_effects_started_by_what_it_sends() {
    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(tagged::Feature { ended }, ());

    store.send(tagged::Action::Kick);
    store.send(tagged::Action::Stop(tagged::Which::Outer));

    assert!(was_dropped(&mut has_ended).await);
}

mod stream {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    pub struct Id;

    #[derive(Debug)]
    pub enum Action {
        Start,
        Stop,
        Restart,
        Chunk,
        /// Held and never read: a test watches for it being dropped.
        Held(#[allow(dead_code)] Arc<()>),
        /// Does nothing but count: sent last, it says the queue has drained.
        Mark,
    }

    #[derive(Default)]
    pub struct State {
        pub chunks: u32,
        pub marks: u32,
    }

    pub struct Feature {
        /// Each started effect hands its sender out here, as an effect would
        /// to a task or thread of its own.
        pub senders: mpsc::UnboundedSender<AnyActionSender<Action>>,
    }

    impl Feature {
        fn start(&self) -> Effect<Action> {
            let senders = self.senders.clone();
            Effect::run(move |send| async move {
                let _ = senders.send(send.clone());
                std::future::pending::<()>().await
            })
            .cancellable(Id)
        }
    }

    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Start => self.start(),
                Action::Stop => Effect::cancel(Id),
                Action::Restart => Effect::merge([Effect::cancel(Id), self.start()]),
                Action::Chunk => {
                    state.chunks += 1;
                    Effect::none()
                }
                Action::Held(_) => Effect::none(),
                Action::Mark => {
                    state.marks += 1;
                    Effect::none()
                }
            }
        }
    }

    pub async fn sender_of_started_effect(
        senders: &mut mpsc::UnboundedReceiver<AnyActionSender<Action>>,
    ) -> AnyActionSender<Action> {
        tokio::time::timeout(PATIENCE, senders.recv())
            .await
            .expect("the effect never started")
            .expect("the feature is gone")
    }
}

/// Cancelling an effect means none of its actions are reduced afterwards: not
/// one already queued behind the cancel, and not one sent later by something
/// the effect handed its sender to.
///
/// Without this a cancelled stream can still write into whatever replaced it.
#[tokio::test]
async fn nothing_a_cancelled_effect_sent_is_reduced() {
    use stream::Action;

    let (senders, mut started) = mpsc::unbounded_channel();
    let store = Store::new(stream::Feature { senders }, stream::State::default());

    store.send(Action::Start);
    let effect = stream::sender_of_started_effect(&mut started).await;

    // While it runs, what it sends arrives.
    effect.send(Action::Chunk);
    store.send(Action::Mark);
    assert!(settles(&store, |s| s.marks == 1).await);
    assert_eq!(store.state().chunks, 1);

    // Queued behind the cancel before the engine has run: Stop, Chunk, Mark.
    store.send(Action::Stop);
    effect.send(Action::Chunk);
    store.send(Action::Mark);
    assert!(settles(&store, |s| s.marks == 2).await);
    assert_eq!(
        store.state().chunks,
        1,
        "an action queued behind the cancel was reduced"
    );

    // Sent after the cancel has taken effect.
    effect.send(Action::Chunk);
    store.send(Action::Mark);
    assert!(settles(&store, |s| s.marks == 3).await);
    assert_eq!(
        store.state().chunks,
        1,
        "an action sent after the cancel was reduced"
    );

    // Not even queued: a producer still feeding a cancelled effect's sender
    // costs the store nothing.
    let held = Arc::new(());
    let still_held = Arc::downgrade(&held);
    effect.send(Action::Held(held));
    assert!(
        still_held.upgrade().is_none(),
        "an action sent after the cancel was queued"
    );
}

/// Cancel-then-start in one effect restarts: the old one goes silent and the
/// new one, under the same id, is heard.
#[tokio::test]
async fn restarting_under_the_same_id_silences_only_the_old_effect() {
    use stream::Action;

    let (senders, mut started) = mpsc::unbounded_channel();
    let store = Store::new(stream::Feature { senders }, stream::State::default());

    store.send(Action::Start);
    let old = stream::sender_of_started_effect(&mut started).await;
    store.send(Action::Restart);
    let new = stream::sender_of_started_effect(&mut started).await;

    old.send(Action::Chunk);
    store.send(Action::Mark);
    assert!(settles(&store, |s| s.marks == 1).await);
    assert_eq!(
        store.state().chunks,
        0,
        "the replaced effect was still heard"
    );

    new.send(Action::Chunk);
    store.send(Action::Mark);
    assert!(settles(&store, |s| s.marks == 2).await);
    assert_eq!(
        store.state().chunks,
        1,
        "the restarted effect was silenced too"
    );
}

/// A reply can be in the queue, and the effect that sent it already ended,
/// when the action that cancels it is reduced. The reply is as unwanted as
/// if the effect were still running.
#[tokio::test]
async fn an_ended_effect_is_cancelled_with_its_reply_still_queued() {
    #[derive(Hash, PartialEq, Eq)]
    struct Request;

    #[derive(Debug)]
    enum Action {
        Fetch,
        Leave,
        Reply,
    }

    #[derive(Default)]
    struct State {
        left: bool,
        replies: u32,
    }

    struct Feature;
    impl Reducer for Feature {
        type State = State;
        type Action = Action;
        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                // Both effects send as they start and end at once, so the
                // queue holds `Leave`, then `Reply`.
                Action::Fetch => Effect::merge([
                    Effect::run(|send| async move { send.send(Action::Leave) }),
                    Effect::run(|send| async move { send.send(Action::Reply) })
                        .cancellable(Request),
                ]),
                Action::Leave => {
                    state.left = true;
                    Effect::cancel(Request)
                }
                Action::Reply => {
                    state.replies += 1;
                    Effect::none()
                }
            }
        }
    }

    // With both effects ended, the store may notice that before it reduces
    // `Leave` or after: it is left to chance. Enough rounds see both.
    for _ in 0..100 {
        let store = Store::new(Feature, State::default());
        store.send(Action::Fetch);
        assert!(settles(&store, |s| s.left).await);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            store.state().replies,
            0,
            "a reply was reduced after its request was cancelled"
        );
    }
}

/// An id covers everything its effect leads to. A search under an id sends
/// its results; the results start a slower piece of work, tagged with
/// nothing; leaving cancels the search, and that work with it.
#[tokio::test]
async fn cancelling_an_effect_cancels_what_its_actions_started() {
    #[derive(Hash, PartialEq, Eq)]
    struct Search;

    #[derive(Debug)]
    enum Action {
        Search,
        Results,
        Leave,
        Enriched,
        /// Sent from outside, and starts the same work under no id.
        Refresh,
    }

    #[derive(Default)]
    struct State {
        results: u32,
        left: bool,
        enriched: u32,
    }

    struct Feature {
        /// Held by the work for as long as it is alive.
        working: mpsc::UnboundedSender<()>,
        release: Arc<tokio::sync::Notify>,
    }

    impl Feature {
        fn enrich(&self) -> Effect<Action> {
            let working = self.working.clone();
            let release = self.release.clone();
            Effect::run(|send| async move {
                let _working = working;
                release.notified().await;
                send.send(Action::Enriched);
            })
        }
    }

    impl Reducer for Feature {
        type State = State;
        type Action = Action;
        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Search => Effect::run(|send| async move { send.send(Action::Results) })
                    .cancellable(Search),
                Action::Results => {
                    state.results += 1;
                    self.enrich()
                }
                Action::Refresh => self.enrich(),
                Action::Leave => {
                    state.left = true;
                    Effect::cancel(Search)
                }
                Action::Enriched => {
                    state.enriched += 1;
                    Effect::none()
                }
            }
        }
    }

    let (working, mut stopped) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let store = Store::new(
        Feature {
            working,
            release: release.clone(),
        },
        State::default(),
    );

    // One piece of work started by the search's results, one by an action
    // of our own.
    store.send(Action::Search);
    assert!(settles(&store, |s| s.results == 1).await);
    store.send(Action::Refresh);
    store.send(Action::Leave);
    assert!(settles(&store, |s| s.left).await);

    // The first was aborted where it waited: only the reducer's own sender
    // and the second's are left, so the channel stays open and empty.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    release.notify_waiters();
    assert!(
        settles(&store, |s| s.enriched >= 1).await,
        "work started under no id was cancelled too"
    );
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        store.state().enriched,
        1,
        "work started by a cancelled effect's action outlived it"
    );
    drop(store);
    assert!(
        tokio::time::timeout(PATIENCE, stopped.recv())
            .await
            .is_ok_and(|ended| ended.is_none()),
        "something was still held after the store was dropped"
    );
}

mod nested {
    use super::*;
    use tca::{Scope, case};

    #[derive(Hash, PartialEq, Eq)]
    pub struct Work;

    #[derive(Debug)]
    pub enum LeafAction {
        Start,
        Stop,
        Done,
    }

    pub struct Leaf {
        pub ended: mpsc::UnboundedSender<()>,
    }

    impl Reducer for Leaf {
        type State = u32;
        type Action = LeafAction;

        fn reduce(&self, done: &mut u32, action: LeafAction) -> Effect<LeafAction> {
            match action {
                LeafAction::Start => {
                    let alive = SaysWhenDropped(self.ended.clone());
                    Effect::run(move |send| async move {
                        let _alive = alive;
                        send.send(LeafAction::Done);
                        std::future::pending::<()>().await
                    })
                    .cancellable(Work)
                }
                LeafAction::Stop => Effect::cancel(Work),
                LeafAction::Done => {
                    *done += 1;
                    Effect::none()
                }
            }
        }
    }

    #[derive(Default)]
    pub struct Mid {
        pub leaf: u32,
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

    pub fn root(
        ended: mpsc::UnboundedSender<()>,
    ) -> impl Reducer<State = Root, Action = RootAction> + Send + Sync {
        let mid = Scope::new(
            |s: &mut Mid| &mut s.leaf,
            case!(MidAction::Leaf),
            Leaf { ended },
        );
        Scope::new(|s: &mut Root| &mut s.mid, case!(RootAction::Mid), mid)
    }

    pub fn leaf(action: LeafAction) -> RootAction {
        RootAction::Mid(MidAction::Leaf(action))
    }
}

/// An effect started two scopes down sends its actions back up through both,
/// and can be cancelled from down there too.
#[tokio::test]
async fn an_effect_started_in_a_child_is_heard_and_cancelled_through_its_scopes() {
    use nested::LeafAction;

    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(nested::root(ended), nested::Root::default());

    store.send(nested::leaf(LeafAction::Start));
    assert!(
        settles(&store, |s| s.mid.leaf == 1).await,
        "the child never heard back from its own effect"
    );

    store.send(nested::leaf(LeafAction::Stop));
    assert!(
        was_dropped(&mut has_ended).await,
        "the child could not cancel it"
    );
}

// ---- effects that misbehave ----

/// A panic inside an effect is that effect's problem, not the store's.
#[tokio::test]
async fn a_panicking_effect_leaves_the_store_running() {
    #[derive(Hash, PartialEq, Eq)]
    struct Id;

    #[derive(Debug)]
    enum Action {
        Crash,
        CrashTagged,
        Bump,
    }

    struct Feature;
    impl Reducer for Feature {
        type State = u32;
        type Action = Action;
        fn reduce(&self, state: &mut u32, action: Action) -> Effect<Action> {
            match action {
                Action::Crash => Effect::run(|_send| async { panic!("a bug in an effect") }),
                Action::CrashTagged => {
                    Effect::run(|_send| async { panic!("a bug in a tagged effect") })
                        .cancellable(Id)
                }
                Action::Bump => {
                    *state += 1;
                    Effect::none()
                }
            }
        }
    }

    let store = Store::new(Feature, 0);
    store.send(Action::Crash);
    store.send(Action::CrashTagged);
    tokio::task::yield_now().await;
    store.send(Action::Bump);

    assert!(settles(&store, |s| *s == 1).await);
}

// ---- quitting ----

mod quitting {
    use super::*;

    pub enum Action {
        Start,
        SaveThenQuit,
        Saved,
        TooLate,
        /// Held and never read: the tests watch for it being dropped.
        Payload(#[allow(dead_code)] Arc<()>),
    }

    #[derive(Default)]
    pub struct State {
        pub saved: bool,
        pub too_late: bool,
    }

    pub struct Feature {
        pub senders: mpsc::UnboundedSender<AnyActionSender<Action>>,
        pub ended: mpsc::UnboundedSender<()>,
    }

    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Start => {
                    let senders = self.senders.clone();
                    let alive = SaysWhenDropped(self.ended.clone());
                    Effect::run(move |send| async move {
                        let _alive = alive;
                        let _ = senders.send(send.clone());
                        std::future::pending::<()>().await
                    })
                }
                Action::SaveThenQuit => Effect::merge([
                    Effect::send(Action::Saved),
                    Effect::quit(),
                    Effect::send(Action::TooLate),
                ]),
                Action::Saved => {
                    state.saved = true;
                    Effect::none()
                }
                Action::TooLate => {
                    state.too_late = true;
                    Effect::none()
                }
                Action::Payload(_) => Effect::none(),
            }
        }
    }
}

/// Quitting takes effect where it stands among merged effects: what came
/// before it has happened, what came after never does.
#[tokio::test]
async fn quit_stops_the_store_where_it_stands() {
    use quitting::Action;

    let (senders, _started) = mpsc::unbounded_channel();
    let (ended, _has_ended) = mpsc::unbounded_channel();
    let store = Store::new(
        quitting::Feature { senders, ended },
        quitting::State::default(),
    );

    store.send(Action::SaveThenQuit);
    assert!(closes(&store).await);

    assert!(store.state().saved, "an action sent before quit was lost");
    assert!(
        !store.state().too_late,
        "an action sent after quit was reduced"
    );
}

/// A store that has quit ends its effects and keeps nothing sent to it, even
/// by a sender an effect handed out while it ran.
#[tokio::test]
async fn a_quit_store_ends_its_effects_and_keeps_nothing_sent_to_it() {
    use quitting::Action;

    let (senders, mut started) = mpsc::unbounded_channel();
    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(
        quitting::Feature { senders, ended },
        quitting::State::default(),
    );

    store.send(Action::Start);
    let leaked = tokio::time::timeout(PATIENCE, started.recv())
        .await
        .expect("the effect never started")
        .expect("the feature is gone");

    store.send(Action::SaveThenQuit);
    assert!(closes(&store).await);
    assert!(was_dropped(&mut has_ended).await, "an effect outlived quit");

    // Dropped on the spot if nothing holds it: a queue no one reads would.
    let payload = Arc::new(());
    let held = Arc::downgrade(&payload);
    leaked.send(Action::Payload(payload));
    assert!(
        held.upgrade().is_none(),
        "an action sent to a store that had quit was queued anyway"
    );

    let payload = Arc::new(());
    let held = Arc::downgrade(&payload);
    store.send(Action::Payload(payload));
    assert!(held.upgrade().is_none());
}

/// Dropping the last handle ends the store's effects.
#[tokio::test]
async fn dropping_the_store_ends_its_effects() {
    use quitting::Action;

    let (senders, mut started) = mpsc::unbounded_channel();
    let (ended, mut has_ended) = mpsc::unbounded_channel();
    let store = Store::new(
        quitting::Feature { senders, ended },
        quitting::State::default(),
    );

    store.send(Action::Start);
    let _leaked = tokio::time::timeout(PATIENCE, started.recv()).await;
    drop(store);

    assert!(
        was_dropped(&mut has_ended).await,
        "an effect outlived its store"
    );
}

// ---- order, and what observers are told ----

mod ordered {
    use super::*;

    #[derive(Debug, PartialEq)]
    pub enum Action {
        Start,
        A,
        A1,
        B,
        FanOut(u32),
        Bump,
    }

    #[derive(Default, Clone, PartialEq, Debug)]
    pub struct State {
        pub seen: Vec<&'static str>,
        pub count: u32,
    }

    pub struct Feature;

    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Start => Effect::send_all([Action::A, Action::B]),
                Action::A => {
                    state.seen.push("A");
                    Effect::send(Action::A1)
                }
                Action::A1 => {
                    state.seen.push("A1");
                    Effect::none()
                }
                Action::B => {
                    state.seen.push("B");
                    Effect::none()
                }
                Action::FanOut(n) => Effect::send_all((0..n).map(|_| Action::Bump)),
                Action::Bump => {
                    state.count += 1;
                    Effect::none()
                }
            }
        }
    }
}

/// What an action sends is dealt with, and all that follows from it, before
/// the next thing sent beside it.
#[tokio::test]
async fn sends_are_followed_through_before_their_siblings() {
    let store = Store::new(ordered::Feature, ordered::State::default());
    store.send(ordered::Action::Start);

    assert!(settles(&store, |s| s.seen.len() == 3).await);
    assert_eq!(store.state().seen, ["A", "A1", "B"]);
}

/// The test store must show the order the real one runs in, or a test can
/// pass on an order that never happens.
#[test]
fn the_test_store_receives_in_the_order_the_store_reduces() {
    use ordered::Action;

    let mut store = TestStore::new(ordered::Feature, ordered::State::default());
    store.send(Action::Start, |_| {});
    store.receive(Action::A, |s| s.seen.push("A"));
    store.receive(Action::A1, |s| s.seen.push("A1"));
    store.receive(Action::B, |s| s.seen.push("B"));
    store.finish();
}

#[test]
fn the_test_store_settles_in_the_order_the_store_reduces() {
    let mut store = TestStore::new(ordered::Feature, ordered::State::default());
    store.send(ordered::Action::Start, |_| {});
    store.settle();
    assert_eq!(store.state().seen, ["A", "A1", "B"]);
}

/// One action from outside is one notification, however many actions it set
/// off inside: observers are woken once, to a state that has settled.
#[tokio::test]
async fn an_action_notifies_once_whatever_it_sets_off() {
    let store = Store::new(ordered::Feature, ordered::State::default());
    let changes = store.observe();

    store.send(ordered::Action::FanOut(5));
    assert!(settles(&store, |s| s.count == 5).await);

    assert_eq!(*changes.borrow(), 1);
}

/// An observer is woken for what happens after it starts watching, not for
/// what happened before.
#[tokio::test]
async fn a_new_observer_is_not_woken_for_the_past() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let store = Store::new(ordered::Feature, ordered::State::default());
    store.send(ordered::Action::Bump);
    assert!(settles(&store, |s| s.count == 1).await);

    let mut late = store.observe();
    let mut changed = std::pin::pin!(late.changed());
    let woken = changed
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    assert!(woken.is_pending(), "woken with nothing new to see");
}

/// A reducer that takes its time: long enough that a queue of them cannot be
/// worked through in one turn.
fn slow_counter() -> impl Reducer<State = u32, Action = ()> + Send + Sync {
    tca::reducer_fn(|count: &mut u32, _: ()| {
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_micros(20) {
            std::hint::spin_loop();
        }
        *count += 1;
        Effect::none()
    })
}

/// A long queue is worked through in turns of bounded time. Observers are
/// told, and other tasks let in, well before the last action: on a runtime
/// with one thread nothing else could run until then.
#[tokio::test]
async fn a_long_queue_does_not_keep_everything_else_waiting() {
    let store = Store::new(slow_counter(), 0);
    let mut changes = store.observe();
    for _ in 0..1000 {
        store.send(());
    }

    changes.changed().await.expect("the store is running");
    let reduced_when_first_told = *store.state();
    assert!(
        (1..=100).contains(&reduced_when_first_told),
        "first told with {reduced_when_first_told} of 1000 actions reduced"
    );

    assert!(settles(&store, |count| *count == 1000).await);
    assert_eq!(*changes.borrow(), 1000, "the last actions went untold");
}

/// The generation counts actions whether or not anyone was watching.
#[tokio::test]
async fn the_generation_counts_actions_no_one_watched() {
    let store = Store::new(ordered::Feature, ordered::State::default());
    store.send(ordered::Action::Bump);
    store.send(ordered::Action::Bump);

    for _ in 0..1000 {
        if store.state().count == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(store.state().count, 2);

    assert_eq!(*store.observe().borrow(), 2);
}
