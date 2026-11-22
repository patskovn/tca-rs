use std::marker::PhantomData;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::action_sender::ActionSender;
use crate::change_observer::ChangeObserver;
use crate::engine::Engine;
use crate::reducer::Reducer;
use crate::state_provider::{BorrowedState, StateProvider};

/// The runtime that powers an application: it owns the state, runs the reducer,
/// and executes effects.
///
/// You construct one at the root of your application and derive focused child
/// stores from it with [`scope`](Store::scope).
///
/// ```rust ignore
/// let store = tca::Store::new(Feature, State::default());
/// let mut changes = store.observe();
///
/// while changes.changed().await.is_ok() {
///     terminal.draw(|f| ui(f, &store.state(), store.clone()))?;
/// }
/// ```
///
/// # Scoping
///
/// [`scope`](Store::scope) transforms a store into one that speaks a child's
/// state and actions, so a subview can be handed only the domain it cares
/// about:
///
/// ```rust ignore
/// fn draw_app(frame: &mut Frame, store: &Store<AppState, AppAction>) {
///     activity::draw(frame, store.scope(|s| &s.activity, AppAction::Activity));
/// }
/// ```
///
/// # Lifetime
///
/// `Store` is a cheap handle: cloning and scoping both just share the engine.
/// The engine runs until every handle derived from it — root, clones, and
/// scoped children alike — has been dropped, or until it quits.
///
/// An effect that holds a handle keeps the engine running for as long as the
/// effect does. Effects are given a sender for exactly this reason: use that
/// rather than capturing the store.
///
/// # When it stops
///
/// The store stops when a reducer returns [`Effect::quit`](crate::Effect::quit),
/// and also if a reducer panics. Either way its effects are ended, observers
/// are told ([`observe`](Store::observe) closes), and actions sent afterwards
/// are dropped. The state stays readable, as the last reducer left it — which
/// after a panic may be halfway through a change.
///
/// # Thread safety
///
/// `Store` and all of its child stores are thread-safe and may be used from any
/// thread.
pub struct Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    inner: Arc<dyn Inner<State, Action>>,
}

/// What a store is underneath: the engine itself, or a view onto a parent.
trait Inner<State, Action>: Send + Sync {
    fn state(&self) -> BorrowedState<'_, State>;
    fn send(&self, action: Action);
    fn observe(&self) -> watch::Receiver<u64>;
}

/// The store the engine was started for. Dropped when the last handle
/// derived from it is, which stops the engine.
struct Root<State, Action: Send + 'static> {
    engine: Arc<Engine<State, Action>>,
    run_loop: AbortHandle,
}

impl<State, Action: Send + 'static> Drop for Root<State, Action> {
    fn drop(&mut self) {
        self.run_loop.abort();
    }
}

impl<State, Action> Inner<State, Action> for Root<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn state(&self) -> BorrowedState<'_, State> {
        self.engine.state()
    }

    fn send(&self, action: Action) {
        self.engine.send(action);
    }

    fn observe(&self) -> watch::Receiver<u64> {
        self.engine.observe()
    }
}

/// A view onto part of a parent store.
///
/// Holding the parent keeps the engine running: without that, dropping the
/// root would stop it while children were still sending into it, and their
/// actions would vanish silently.
struct Scoped<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
{
    parent: Store<ParentState, ParentAction>,
    to_state: ToState,
    to_action: ToAction,
    _child: PhantomData<fn(ChildAction)>,
}

impl<ParentState, ParentAction, ToState, ToAction, ChildState, ChildAction>
    Inner<ChildState, ChildAction>
    for Scoped<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
    ToState: Fn(&ParentState) -> &ChildState + Send + Sync,
    ToAction: Fn(ChildAction) -> ParentAction + Send + Sync,
{
    fn state(&self) -> BorrowedState<'_, ChildState> {
        BorrowedState::map(self.parent.state(), &self.to_state)
    }

    fn send(&self, action: ChildAction) {
        self.parent.send((self.to_action)(action));
    }

    fn observe(&self) -> watch::Receiver<u64> {
        self.parent.observe()
    }
}

/// A view onto part of a parent store that may not be there: what
/// [`Store::scope_if_some`] hands to its closure.
struct ScopedIfSome<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
{
    parent: Store<ParentState, ParentAction>,
    to_state: ToState,
    to_action: ToAction,
    _child: PhantomData<fn(ChildAction)>,
}

impl<ParentState, ParentAction, ToState, ToAction, ChildState, ChildAction>
    Inner<ChildState, ChildAction>
    for ScopedIfSome<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
    ToState: Fn(&ParentState) -> Option<&ChildState> + Send + Sync,
    ToAction: Fn(ChildAction) -> ParentAction + Send + Sync,
{
    fn state(&self) -> BorrowedState<'_, ChildState> {
        // Inside the closure this cannot fail: `scope_if_some` found the
        // state there and holds a read guard, so no reducer has run since.
        BorrowedState::try_map(self.parent.state(), &self.to_state).unwrap_or_else(|_| {
            panic!(
                "the state behind a store from `scope_if_some` is gone: the store was \
                 kept after the closure it was given to had returned"
            )
        })
    }

    fn send(&self, action: ChildAction) {
        self.parent.send((self.to_action)(action));
    }

    fn observe(&self) -> watch::Receiver<u64> {
        self.parent.observe()
    }
}

impl<State, Action> Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    /// Creates a root store driven by `reducer`.
    ///
    /// Must be called from within a Tokio runtime: the reducer loop is spawned
    /// immediately.
    pub fn new<R>(reducer: R, state: State) -> Self
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (engine, run_loop) = Engine::start(reducer, state);
        Self {
            inner: Arc::new(Root { engine, run_loop }),
        }
    }

    /// Borrows the current state.
    ///
    /// The returned guard holds a read lock: drop it promptly, and never hold
    /// it across an `.await`. Reducers run under the write lock, so reading
    /// a store's state from inside one of its own reducers deadlocks.
    pub fn state(&self) -> BorrowedState<'_, State> {
        self.inner.state()
    }

    /// Queues an action to be reduced.
    ///
    /// The action is reduced by the store's own task, not by this call, so
    /// the state read back straight afterwards may not show it yet.
    pub fn send(&self, action: Action) {
        self.inner.send(action);
    }

    /// Subscribes to state changes. See [`ChangeObserver`].
    pub fn observe(&self) -> watch::Receiver<u64> {
        self.inner.observe()
    }

    /// Derives a store over a child's state and actions.
    pub fn scope<ChildState, ChildAction>(
        &self,
        state: impl Fn(&State) -> &ChildState + Send + Sync + 'static,
        action: impl Fn(ChildAction) -> Action + Send + Sync + 'static,
    ) -> Store<ChildState, ChildAction>
    where
        ChildState: Send + Sync + 'static,
        ChildAction: Send + 'static,
    {
        Store {
            inner: Arc::new(Scoped {
                parent: self.clone(),
                to_state: state,
                to_action: action,
                _child: PhantomData,
            }),
        }
    }

    /// Derives a store over child state that may be absent — an `Option` field,
    /// or one case of an enum — and runs `body` with it when it is present.
    ///
    /// Returns `None`, without invoking `body`, when the child state is absent.
    /// This is the read-side counterpart of
    /// [`Scope::optional`](crate::Scope::optional), and it replaces the
    /// `panic!`-in-an-accessor pattern that enum-shaped state otherwise forces.
    ///
    /// ```rust ignore
    /// store.scope_if_some(
    ///     |s| match s { State::Loaded(c) => Some(c), State::Loading => None },
    ///     Action::Child,
    ///     |child| child::ui(ctx, child),
    /// );
    /// ```
    ///
    /// A read guard on the parent is held for the duration of `body`, so the
    /// projection cannot stop resolving midway. Consequently `body` must not
    /// wait on the reducer making progress — draw with it, don't await on it.
    ///
    /// The child store is good only inside `body`. Kept beyond it — cloned
    /// away, or returned — its state can go missing, and reading it then
    /// panics.
    pub fn scope_if_some<ChildState, ChildAction, R>(
        &self,
        state: impl Fn(&State) -> Option<&ChildState> + Send + Sync + 'static,
        action: impl Fn(ChildAction) -> Action + Send + Sync + 'static,
        body: impl FnOnce(Store<ChildState, ChildAction>) -> R,
    ) -> Option<R>
    where
        ChildState: Send + Sync + 'static,
        ChildAction: Send + 'static,
    {
        let guard = self.state();
        state(&guard)?;

        let child = Store {
            inner: Arc::new(ScopedIfSome {
                parent: self.clone(),
                to_state: state,
                to_action: action,
                _child: PhantomData,
            }),
        };

        let result = body(child);
        drop(guard);
        Some(result)
    }
}

impl<State, Action> Clone for Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    /// Cheap: shares the same engine rather than building a new mapping layer.
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<State, Action> ChangeObserver for Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn observe(&self) -> watch::Receiver<u64> {
        Store::observe(self)
    }
}

impl<State, Action> ActionSender for Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    type SendableAction = Action;

    fn send(&self, action: Action) {
        Store::send(self, action)
    }
}

impl<State, Action> StateProvider for Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    type State = State;

    fn state(&self) -> BorrowedState<'_, State> {
        Store::state(self)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::effect::Effect;
    use crate::{ReducerExt, Scope, case};

    #[derive(Default, PartialEq, Debug)]
    struct ChildState {
        child_counter: i32,
    }

    #[derive(Debug)]
    enum ChildAction {
        Increment,
    }

    struct ChildFeature;
    impl Reducer for ChildFeature {
        type State = ChildState;
        type Action = ChildAction;

        fn reduce(&self, state: &mut ChildState, action: ChildAction) -> Effect<ChildAction> {
            match action {
                ChildAction::Increment => {
                    state.child_counter += 1;
                    Effect::none()
                }
            }
        }
    }

    #[derive(Default, PartialEq, Debug)]
    struct State {
        counter: i32,
        child: ChildState,
        optional_child: Option<ChildState>,
    }

    #[derive(Debug)]
    enum Action {
        Child(ChildAction),
        Increment,
        Quit,
    }

    struct Feature;
    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            Scope::new(
                |s: &mut State| &mut s.child,
                case!(Action::Child),
                ChildFeature,
            )
            .or_else(|state: &mut State, action| match action {
                Action::Increment => {
                    state.counter += 1;
                    Effect::none()
                }
                Action::Quit => Effect::quit(),
                Action::Child(_) => unreachable!("claimed by the scope"),
            })
            .reduce(state, action)
        }
    }

    fn store() -> Store<State, Action> {
        Store::new(Feature, State::default())
    }

    #[tokio::test]
    async fn simple_action() -> anyhow::Result<()> {
        let store = store();
        let mut changes = store.observe();
        store.send(Action::Increment);
        changes.changed().await?;
        assert_eq!(store.state().counter, 1);
        Ok(())
    }

    #[tokio::test]
    async fn closes_on_quit() -> anyhow::Result<()> {
        let store = store();
        let mut changes = store.observe();
        store.send(Action::Increment);
        changes.changed().await?;

        let mut long_observe = store.observe();
        store.send(Action::Quit);

        // Every processed action notifies (change detection no longer costs a
        // deep clone), so quitting yields a final notification and *then* the
        // channel closes. This is exactly the shape of a real event loop.
        let closed = async {
            let mut notifications = 0;
            while long_observe.changed().await.is_ok() {
                notifications += 1;
                assert!(notifications < 10, "channel never closed after quit");
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), closed)
            .await
            .expect("channel never closed after quit");
        Ok(())
    }

    #[tokio::test]
    async fn send_after_quit_is_ignored_rather_than_panicking() {
        let store = store();
        store.send(Action::Quit);
        tokio::task::yield_now().await;
        store.send(Action::Increment);
        tokio::task::yield_now().await;
        assert_eq!(store.state().counter, 0);
    }

    #[tokio::test]
    async fn scoped_store_routes_to_child() -> anyhow::Result<()> {
        let store = store();
        let mut changes = store.observe();
        let child = store.scope(|s| &s.child, Action::Child);

        child.send(ChildAction::Increment);
        changes.changed().await?;

        assert_eq!(child.state().child_counter, 1);
        assert_eq!(store.state().child.child_counter, 1);
        Ok(())
    }

    #[tokio::test]
    async fn nested_state_reads_do_not_deadlock() {
        // The UI takes a guard on the parent, then nested draw calls take their
        // own on scoped stores. A non-recursive read lock would deadlock here
        // as soon as the engine was waiting to write.
        let store = store();
        let child = store.scope(|s| &s.child, Action::Child);

        let parent_guard = store.state();
        let child_guard = child.state();

        assert_eq!(child_guard.child_counter, 0);
        drop(child_guard);
        drop(parent_guard);
    }

    #[tokio::test]
    async fn scope_if_some_yields_nothing_when_state_is_absent() {
        let store = store();
        let called = store.scope_if_some(
            |s: &State| s.optional_child.as_ref(),
            Action::Child,
            |_child| true,
        );
        assert_eq!(called, None);
    }

    #[tokio::test]
    async fn scope_if_some_runs_body_when_state_is_present() {
        let store = Store::new(
            Feature,
            State {
                optional_child: Some(ChildState::default()),
                ..Default::default()
            },
        );

        let counter = store.scope_if_some(
            |s: &State| s.optional_child.as_ref(),
            Action::Child,
            |child| child.state().child_counter,
        );

        assert_eq!(counter, Some(0));
    }

    /// `scope_if_some` promises the state only for as long as its closure
    /// runs. A store smuggled out says so when the state has gone, rather
    /// than claiming the impossible happened.
    #[tokio::test]
    #[should_panic(expected = "kept after the closure it was given to had returned")]
    async fn a_store_kept_beyond_scope_if_some_panics_once_its_state_is_gone() {
        #[derive(Debug)]
        enum A {
            Close,
            Child(ChildAction),
        }

        struct F;
        impl Reducer for F {
            type State = Option<ChildState>;
            type Action = A;
            fn reduce(&self, state: &mut Option<ChildState>, action: A) -> Effect<A> {
                match action {
                    A::Close => *state = None,
                    A::Child(_) => {}
                }
                Effect::none()
            }
        }

        let store = Store::new(F, Some(ChildState::default()));
        let kept = store
            .scope_if_some(|s: &Option<ChildState>| s.as_ref(), A::Child, |child| child)
            .expect("the state is there to begin with");
        assert_eq!(kept.state().child_counter, 0);

        let mut changes = store.observe();
        store.send(A::Close);
        changes.changed().await.expect("the store is running");

        let _ = kept.state();
    }

    /// Characterises the trade made by dropping `State: PartialEq`: the engine
    /// can no longer tell a no-op action from a real one, so it notifies for
    /// both. Observers must therefore treat a notification as "something
    /// happened", not "state definitely changed".
    #[tokio::test]
    async fn an_action_that_changes_nothing_still_notifies() {
        #[derive(Debug)]
        enum A {
            Noop,
        }

        struct F;
        impl Reducer for F {
            type State = i32;
            type Action = A;
            fn reduce(&self, _state: &mut i32, action: A) -> Effect<A> {
                match action {
                    A::Noop => Effect::none(),
                }
            }
        }

        let store = Store::new(F, 0i32);
        let mut changes = store.observe();
        store.send(A::Noop);

        assert!(
            changes.changed().await.is_ok(),
            "no notification for a no-op action"
        );
        assert_eq!(*store.state(), 0);
    }

    #[tokio::test]
    async fn send_all_delivers_actions_in_order() {
        #[derive(Debug)]
        enum A {
            Start,
            Push(u8),
        }

        struct F;
        impl Reducer for F {
            type State = Vec<u8>;
            type Action = A;
            fn reduce(&self, state: &mut Vec<u8>, action: A) -> Effect<A> {
                match action {
                    A::Start => Effect::send_all([A::Push(1), A::Push(2), A::Push(3)]),
                    A::Push(n) => {
                        state.push(n);
                        Effect::none()
                    }
                }
            }
        }

        let store = Store::new(F, Vec::new());
        store.send(A::Start);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            *store.state(),
            vec![1, 2, 3],
            "send_all must preserve order"
        );
    }

    #[tokio::test]
    async fn cancel_stops_an_in_flight_effect() -> anyhow::Result<()> {
        #[derive(Hash, PartialEq, Eq)]
        struct Ticker;

        #[derive(Debug)]
        enum A {
            Start,
            Stop,
            Tick,
        }

        struct F;
        impl Reducer for F {
            type State = i32;
            type Action = A;
            fn reduce(&self, state: &mut i32, action: A) -> Effect<A> {
                match action {
                    A::Start => Effect::run(|send| async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            send.send(A::Tick);
                        }
                    })
                    .cancellable(Ticker),
                    A::Stop => Effect::cancel(Ticker),
                    A::Tick => {
                        *state += 1;
                        Effect::none()
                    }
                }
            }
        }

        let store = Store::new(F, 0i32);
        store.send(A::Start);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;

        store.send(A::Stop);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let after_cancel = *store.state();

        // The stream is dead: no further ticks land.
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            *store.state(),
            after_cancel,
            "effect kept running after cancel"
        );
        assert!(after_cancel > 0, "effect never ran at all");
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_an_unknown_id_is_a_no_op() {
        #[derive(Hash, PartialEq, Eq)]
        struct Nothing;

        #[derive(Debug)]
        enum A {
            Cancel,
        }

        struct F;
        impl Reducer for F {
            type State = i32;
            type Action = A;
            fn reduce(&self, _: &mut i32, action: A) -> Effect<A> {
                match action {
                    A::Cancel => Effect::cancel(Nothing),
                }
            }
        }

        let store = Store::new(F, 0i32);
        store.send(A::Cancel);
        tokio::task::yield_now().await;
        assert_eq!(*store.state(), 0);
    }

    #[tokio::test]
    async fn merged_effects_all_run() -> anyhow::Result<()> {
        #[derive(Debug)]
        enum A {
            Start,
            Bump,
        }

        struct F;
        impl Reducer for F {
            type State = i32;
            type Action = A;
            fn reduce(&self, state: &mut i32, action: A) -> Effect<A> {
                match action {
                    A::Start => Effect::merge([
                        Effect::send(A::Bump),
                        Effect::run(|send| async move { send.send(A::Bump) }),
                        Effect::send(A::Bump),
                    ]),
                    A::Bump => {
                        *state += 1;
                        Effect::none()
                    }
                }
            }
        }

        let store = Store::new(F, 0i32);
        store.send(A::Start);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(*store.state(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn child_store_keeps_the_engine_alive() -> anyhow::Result<()> {
        let child = {
            let store = store();
            store.scope(|s| &s.child, Action::Child)
            // the root handle drops here
        };

        let mut changes = child.observe();
        child.send(ChildAction::Increment);
        changes.changed().await?;

        assert_eq!(child.state().child_counter, 1);
        Ok(())
    }
}
