use std::any::Any;
use std::ops::Deref;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::StateProvider;
use crate::action_mapper::ActionMapper;
use crate::action_sender::{ActionSender, AnyActionSender};
use crate::change_observer::ChangeObserver;
use crate::reducer::Reducer;
use crate::state_mapper::{OptionalStateMapper, StateMapper};
use crate::state_provider::{AnyStateProvider, BorrowedState};

use super::engine::StoreEngine;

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
/// scoped children alike — has been dropped.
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
    inner: Arc<StoreInner<State, Action>>,
}

enum StoreInner<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    Root(RootStore<State, Action>),
    Scoped(ScopedStore<State, Action>),
}

struct RootStore<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    engine: StoreEngine<State, Action>,
    run_loop: AbortHandle,
}

impl<State, Action> Drop for RootStore<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.run_loop.abort();
    }
}

struct ScopedStore<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    state_provider: Arc<AnyStateProvider<State>>,
    action_sender: Arc<AnyActionSender<Action>>,
    change_observer: Arc<dyn ChangeObserver + Send + Sync>,
    /// Keeps the store this one was derived from alive. Without it, dropping
    /// the root would abort the engine while children were still sending into
    /// it, and their actions would vanish silently.
    _parent: Arc<dyn Any + Send + Sync>,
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
        let engine = StoreEngine::new(reducer, state);
        let run_loop = engine.run_loop();
        Self {
            inner: Arc::new(StoreInner::Root(RootStore { engine, run_loop })),
        }
    }

    /// Borrows the current state.
    ///
    /// The returned guard holds a read lock: drop it promptly, and never hold
    /// it across an `.await`.
    pub fn state(&self) -> BorrowedState<'_, State> {
        match self.inner.as_ref() {
            StoreInner::Root(root) => root.engine.state(),
            StoreInner::Scoped(scoped) => scoped.state_provider.state(),
        }
    }

    /// Queues an action to be reduced.
    pub fn send(&self, action: Action) {
        match self.inner.as_ref() {
            StoreInner::Root(root) => ActionSender::send(&root.engine, action),
            StoreInner::Scoped(scoped) => scoped.action_sender.send(action),
        }
    }

    /// Subscribes to state changes. See [`ChangeObserver`].
    pub fn observe(&self) -> watch::Receiver<u64> {
        match self.inner.as_ref() {
            StoreInner::Root(root) => root.engine.observe(),
            StoreInner::Scoped(scoped) => scoped.change_observer.observe(),
        }
    }

    #[allow(clippy::type_complexity)]
    fn parts(
        &self,
    ) -> (
        Box<dyn StateProvider<State = State> + Sync>,
        Box<dyn ActionSender<SendableAction = Action> + Sync>,
        Arc<dyn ChangeObserver + Send + Sync>,
    ) {
        match self.inner.as_ref() {
            StoreInner::Root(root) => (
                Box::new(root.engine.clone()),
                Box::new(root.engine.clone()),
                Arc::new(root.engine.clone()),
            ),
            StoreInner::Scoped(scoped) => (
                Box::new(scoped.state_provider.clone()),
                Box::new(scoped.action_sender.clone()),
                scoped.change_observer.clone(),
            ),
        }
    }

    /// Derives a store over a child's state and actions.
    pub fn scope<ChildState, ChildAction>(
        &self,
        state: impl Fn(&State) -> &ChildState + Clone + Send + Sync + 'static,
        action: impl Fn(ChildAction) -> Action + Send + Sync + 'static,
    ) -> Store<ChildState, ChildAction>
    where
        ChildState: Send + Sync + 'static,
        ChildAction: Send + 'static,
    {
        let (state_provider, action_sender, change_observer) = self.parts();
        let mapped_state = AnyStateProvider::new(Box::new(StateMapper::new(state_provider, state)));
        let mapped_sender = AnyActionSender::new(Box::new(ActionMapper::new(action_sender, action)));

        Store {
            inner: Arc::new(StoreInner::Scoped(ScopedStore {
                state_provider: Arc::new(mapped_state),
                action_sender: Arc::new(mapped_sender),
                change_observer,
                _parent: self.inner.clone(),
            })),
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
    pub fn scope_if_some<ChildState, ChildAction, R>(
        &self,
        state: impl Fn(&State) -> Option<&ChildState> + Clone + Send + Sync + 'static,
        action: impl Fn(ChildAction) -> Action + Send + Sync + 'static,
        body: impl FnOnce(Store<ChildState, ChildAction>) -> R,
    ) -> Option<R>
    where
        ChildState: Send + Sync + 'static,
        ChildAction: Send + 'static,
    {
        let guard = self.state();
        state(&guard)?;

        let (state_provider, action_sender, change_observer) = self.parts();
        let mapped_state =
            AnyStateProvider::new(Box::new(OptionalStateMapper::new(state_provider, state)));
        let mapped_sender = AnyActionSender::new(Box::new(ActionMapper::new(action_sender, action)));

        let child = Store {
            inner: Arc::new(StoreInner::Scoped(ScopedStore {
                state_provider: Arc::new(mapped_state),
                action_sender: Arc::new(mapped_sender),
                change_observer,
                _parent: self.inner.clone(),
            })),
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

impl<T> ActionSender for Arc<T>
where
    T: ActionSender + Sync,
{
    type SendableAction = T::SendableAction;
    fn send(&self, action: Self::SendableAction) {
        self.deref().send(action);
    }
}

impl<T> StateProvider for Arc<T>
where
    T: StateProvider + Sync,
{
    type State = T::State;

    fn state(&self) -> BorrowedState<'_, Self::State> {
        self.deref().state()
    }
}

impl<T> ChangeObserver for Arc<T>
where
    T: ChangeObserver,
{
    fn observe(&self) -> watch::Receiver<u64> {
        self.deref().observe()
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
        let mut notifications = 0;
        while long_observe.changed().await.is_ok() {
            notifications += 1;
            assert!(notifications < 10, "channel never closed after quit");
        }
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

        assert!(changes.changed().await.is_ok(), "no notification for a no-op action");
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
        assert_eq!(*store.state(), vec![1, 2, 3], "send_all must preserve order");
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
        assert_eq!(*store.state(), after_cancel, "effect kept running after cancel");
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
