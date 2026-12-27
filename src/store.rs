use std::marker::PhantomData;
use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::action_sender::ActionSender;
use crate::case_path::CasePath;
use crate::change_observer::ChangeObserver;
use crate::engine::{Check, Engine, On, Watch};
use crate::executor::Executor;
use crate::key_path::ChildPath;
use crate::observer::Observer;
use crate::reader::{ReadCheck, Reader};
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
/// # Watching part of the state
///
/// [`observe`](Store::observe) tells of every action. A view that draws one
/// part of the state wants to hear only when that part changes, which is what
/// [`observe_map`](Store::observe_map) is for:
///
/// ```rust ignore
/// let mut unread = store.observe_map(|s| s.inbox.unread);
/// while unread.changed().await.is_ok() {
///     badge.set(*unread.borrow_and_update());
/// }
/// ```
///
/// # Lifetime
///
/// `Store` is a cheap handle: cloning and scoping both just share the engine.
/// The engine runs until every handle derived from it — root, clones, and
/// scoped children alike — has been dropped, or until it quits. What
/// [`observe`](Store::observe) and [`observe_map`](Store::observe_map) return
/// are not handles: they do not keep it running, and are told when it stops.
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
    /// Shared by every handle on the engine: the root, its clones, and the
    /// stores scoped from them.
    running: Arc<Running>,
}

/// What keeps the engine running. Dropped with the last handle on it, which
/// stops it.
///
/// It is held beside `inner` rather than within it, because `inner` is not
/// only held by handles. A projection being watched holds the scoped store it
/// reads through, and the engine holds the projection, so if `inner` were
/// what kept the engine running, watching a scoped store once would keep it
/// running for ever.
struct Running {
    run_loop: crate::executor::Handle,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.run_loop.abort();
    }
}

/// What a store is underneath: the engine itself, or a view onto a parent.
trait Inner<State, Action>: Send + Sync {
    fn state(&self) -> BorrowedState<'_, State>;
    fn send(&self, action: Action);
    fn observe(&self) -> Observer<u64>;
    /// The number of the engine underneath.
    fn engine(&self) -> u64;
    /// Has the engine watch this store's state with `check`.
    fn watch(self: Arc<Self>, check: Check<State>);
}

/// The store the engine was started for.
struct Root<State, Action: Send + 'static> {
    engine: Arc<Engine<State, Action>>,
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

    fn observe(&self) -> Observer<u64> {
        self.engine.observe()
    }

    fn engine(&self) -> u64 {
        self.engine.id()
    }

    fn watch(self: Arc<Self>, check: Check<State>) {
        self.engine.watch(check);
    }
}

/// A view onto part of a parent store.
struct Scoped<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
{
    parent: Arc<dyn Inner<ParentState, ParentAction>>,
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
    ToState: Fn(&ParentState) -> &ChildState + Send + Sync + 'static,
    ToAction: Fn(ChildAction) -> ParentAction + Send + Sync + 'static,
    ChildState: 'static,
    ChildAction: 'static,
{
    fn state(&self) -> BorrowedState<'_, ChildState> {
        BorrowedState::map(self.parent.state(), &self.to_state)
    }

    fn send(&self, action: ChildAction) {
        self.parent.send((self.to_action)(action));
    }

    fn observe(&self) -> Observer<u64> {
        self.parent.observe()
    }

    fn engine(&self) -> u64 {
        self.parent.engine()
    }

    fn watch(self: Arc<Self>, check: Check<ChildState>) {
        let parent = self.parent.clone();
        parent.watch(Box::new(Through {
            to_state: part(move |state: &ParentState| Some((self.to_state)(state))),
            check,
            state: PhantomData,
        }));
    }
}

/// A view onto part of a parent store that may not be there: what
/// [`Store::scope_if_some`] hands to its closure.
struct ScopedIfSome<ParentState, ParentAction, ToState, ToAction, ChildAction>
where
    ParentAction: Send + 'static,
    ParentState: Send + Sync + 'static,
{
    parent: Arc<dyn Inner<ParentState, ParentAction>>,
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
    ToState: Fn(&ParentState) -> Option<&ChildState> + Send + Sync + 'static,
    ToAction: Fn(ChildAction) -> ParentAction + Send + Sync + 'static,
    ChildState: 'static,
    ChildAction: 'static,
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

    fn observe(&self) -> Observer<u64> {
        self.parent.observe()
    }

    fn engine(&self) -> u64 {
        self.parent.engine()
    }

    fn watch(self: Arc<Self>, check: Check<ChildState>) {
        let parent = self.parent.clone();
        // While the state is away there is nothing to compare, and nothing
        // to tell: the watcher waits for it to come back.
        parent.watch(Box::new(Through {
            to_state: part(move |state: &ParentState| (self.to_state)(state)),
            check,
            state: PhantomData,
        }));
    }
}

/// Has the engine behind `store` work `project` out after each action, and
/// tell of it when it has changed.
fn watch_projection<State, Action, T>(
    store: &Arc<dyn Inner<State, Action>>,
    project: impl Fn(&State) -> T + Send + 'static,
) -> Observer<T>
where
    State: 'static,
    Action: 'static,
    T: Clone + PartialEq + Send + Sync + 'static,
{
    let last = project(&store.state());
    let (changed, changes) = watch::channel(last.clone());
    // The engine looks once as it starts watching, so a change made since
    // `last` was read is told of rather than missed.
    store.clone().watch(Box::new(Projected {
        project,
        last,
        changed,
    }));
    Observer::new(changes, store.engine())
}

/// A scoped store's watch, as its parent sees it: the child's check, shown
/// the child's part of the parent's state.
struct Through<ToState, ParentState, ChildState> {
    to_state: ToState,
    check: Check<ChildState>,
    state: PhantomData<fn(&ParentState)>,
}

impl<ToState, ParentState, ChildState> Watch<ParentState>
    for Through<ToState, ParentState, ChildState>
where
    ToState: Fn(&ParentState) -> Option<&ChildState> + Send,
{
    /// Asked of the check itself, never by way of the state: it must be let
    /// go of even if its part of the state is no longer there to be shown.
    fn gone(&self) -> bool {
        self.check.gone()
    }

    fn look(&mut self, state: &ParentState) {
        if let Some(state) = (self.to_state)(state) {
            self.check.look(state);
        }
    }

    fn written(&mut self, written: &[u64]) {
        self.check.written(written);
    }
}

/// Says of a closure that what it returns is borrowed from what it is given,
/// which the compiler does not work out for itself.
fn part<ParentState, ChildState, ToState>(to_state: ToState) -> ToState
where
    ToState: Fn(&ParentState) -> Option<&ChildState>,
{
    to_state
}

/// What [`Store::observe_map`] has the engine watch.
struct Projected<Project, T> {
    project: Project,
    last: T,
    changed: watch::Sender<T>,
}

impl<State, Project, T> Watch<State> for Projected<Project, T>
where
    Project: Fn(&State) -> T + Send,
    T: Clone + PartialEq + Send + Sync,
{
    fn gone(&self) -> bool {
        self.changed.is_closed()
    }

    fn look(&mut self, state: &State) {
        let now = (self.project)(state);
        if now != self.last {
            self.last = now.clone();
            self.changed.send_replace(now);
        }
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
    /// immediately. Where there is none to be within, as on the main thread of
    /// a GUI, use [`new_on`](Store::new_on); to do without Tokio altogether,
    /// [`new_with_executor`](Store::new_with_executor).
    ///
    /// # Panics
    ///
    /// If called from outside a Tokio runtime.
    pub fn new<R>(reducer: R, state: State) -> Self
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        Self::new_on(&Handle::current(), reducer, state)
    }

    /// Creates a root store driven by `reducer`, running on `runtime`.
    ///
    /// The store's loop and every effect it starts run there, whichever
    /// thread this is called from and whichever threads the store is later
    /// used from. That is what an application wants whose main thread
    /// belongs to something other than Tokio:
    ///
    /// ```rust
    /// # use tca::{Effect, Store, reducer_fn};
    /// let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    /// // No `runtime.enter()`, and no `block_on`.
    /// let store = Store::new_on(
    ///     runtime.handle(),
    ///     reducer_fn(|count: &mut u32, by: u32| {
    ///         *count += by;
    ///         Effect::none()
    ///     }),
    ///     0,
    /// );
    /// store.send(1);
    /// ```
    pub fn new_on<R>(runtime: &Handle, reducer: R, state: State) -> Self
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (engine, run_loop) = Engine::start(On::Tokio(runtime), reducer, state);
        Self {
            inner: Arc::new(Root { engine }),
            running: Arc::new(Running { run_loop }),
        }
    }

    /// Creates a root store driven by `reducer`, running on `executor`
    /// rather than on Tokio.
    ///
    /// For an application that already has an executor and would rather not
    /// start a second runtime beside it: a UI framework's, or any thread
    /// pool. The store's loop and every effect it starts are handed to
    /// `executor`, and no Tokio runtime is needed anywhere. A closure that
    /// takes a [`Task`](crate::Task) will do:
    ///
    /// ```rust
    /// # use tca::{Effect, Store, reducer_fn};
    /// // A thread for every task: an executor, if not a good one.
    /// let executor = |task: tca::Task| {
    ///     std::thread::spawn(move || futures::executor::block_on(task));
    /// };
    /// let store = Store::new_with_executor(
    ///     executor,
    ///     reducer_fn(|count: &mut u32, by: u32| {
    ///         *count += by;
    ///         Effect::none()
    ///     }),
    ///     0,
    /// );
    /// store.send(1);
    /// ```
    ///
    /// Everything else is as on Tokio: `send`, `state`, `scope` and the
    /// observers work from any thread, effects are cancelled by their ids,
    /// and the store stops in the same three ways. See [`Executor`] for what
    /// is asked of the executor.
    ///
    /// What does change is what an effect may wait on. Its future is polled
    /// by `executor`, so Tokio's timers, sockets and anything built on them
    /// are not there for it; it has what the executor offers instead.
    /// Channels, and whatever else is woken by another thread, work on any
    /// executor.
    pub fn new_with_executor<R>(executor: impl Executor, reducer: R, state: State) -> Self
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (engine, run_loop) = Engine::start(On::Executor(Arc::new(executor)), reducer, state);
        Self {
            inner: Arc::new(Root { engine }),
            running: Arc::new(Running { run_loop }),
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

    /// Sends an action to be reduced.
    ///
    /// Called on the thread the store's loop runs on, it reduces the action
    /// before it returns: the state read back straight afterwards shows it,
    /// and observers have been told. That is how a user interface sends,
    /// when the store was started on its main thread
    /// ([`new_with_executor`](Store::new_with_executor)).
    ///
    /// Otherwise the action is queued, and the loop reduces it in its turn.
    /// That is so when this is called
    ///
    /// - from any other thread, since reducers run only where the loop does;
    /// - before the loop has run for the first time;
    /// - while this thread holds what [`state`](Store::state) returned;
    /// - from inside a reducer, or a projection given to
    ///   [`observe_map`](Store::observe_map).
    ///
    /// Either way actions are reduced one at a time, in the order they were
    /// sent: an action reduced here is reduced after everything queued
    /// ahead of it.
    pub fn send(&self, action: Action) {
        self.inner.send(action);
    }

    /// A reader of this store: something to read the state through that
    /// tells when what was read has changed. See [`Reader`].
    pub fn reader(&self) -> Reader<State, Action> {
        Reader::new(self.clone())
    }

    /// Has the engine ask `check` after each action, and gives the number
    /// of the engine.
    pub(crate) fn watch_reads(&self, check: ReadCheck) -> u64 {
        self.inner.clone().watch(Box::new(check));
        self.inner.engine()
    }

    /// Subscribes to state changes. See [`ChangeObserver`].
    pub fn observe(&self) -> Observer<u64> {
        self.inner.observe()
    }

    /// Watches one part of the state, and tells of it only when it changes.
    ///
    /// `project` works a value out of the state: a field, a count, a small
    /// view model. The receiver holds the latest one, and its
    /// [`changed`](Observer::changed) resolves when an action has left
    /// the value different from what it was, not for every action as
    /// [`observe`](Store::observe) does. So a view is woken for the actions
    /// that matter to it, and can draw from the value without reading the
    /// store:
    ///
    /// ```rust
    /// # use tca::{Effect, Store, reducer_fn};
    /// # #[derive(Default)]
    /// # struct State { unread: u32, drafts: u32 }
    /// # enum Action { Received, Drafted }
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() {
    /// # let store = Store::new(
    /// #     reducer_fn(|state: &mut State, action: Action| {
    /// #         match action {
    /// #             Action::Received => state.unread += 1,
    /// #             Action::Drafted => state.drafts += 1,
    /// #         }
    /// #         Effect::none()
    /// #     }),
    /// #     State::default(),
    /// # );
    /// let mut unread = store.observe_map(|state: &State| state.unread);
    ///
    /// store.send(Action::Drafted); // not told: `unread` is as it was
    /// store.send(Action::Received);
    ///
    /// unread.changed().await.unwrap();
    /// assert_eq!(*unread.borrow_and_update(), 1);
    /// # }
    /// ```
    ///
    /// On a scoped store, `project` is given the child's state.
    ///
    /// # What it costs
    ///
    /// `project` runs on the store's own task each time observers are told:
    /// after an action sent on its own, and at the start and end of a run of
    /// them. It is compared with the last value, and only cloned when it
    /// differs. So keep it cheap, and keep what it returns small. To watch a
    /// large part of the state, such as a list, wrap that part in
    /// [`Tracked`](crate::Tracked) and project its
    /// [`revision`](crate::Tracked::revision) rather than cloning and
    /// comparing the list for every action.
    ///
    /// `project` is called with the state locked, so it must not use the
    /// store. If it panics the store stops, as it does when a reducer panics.
    ///
    /// On a store derived with [`scope`](Store::scope), the same goes for
    /// the function that finds the child's state, which is called first. One
    /// that panics when its state is absent is safe to watch through only
    /// for as long as the state is there: drop the receiver before the
    /// action that removes it, or derive the store with
    /// [`scope_if_some`](Store::scope_if_some), whose watchers wait out an
    /// absence and are told again when the state is back.
    ///
    /// # When the store stops
    ///
    /// The channel closes, as that of [`observe`](Store::observe) does. Like
    /// it, the receiver does not keep the store running.
    pub fn observe_map<T>(&self, project: impl Fn(&State) -> T + Send + 'static) -> Observer<T>
    where
        T: Clone + PartialEq + Send + Sync + 'static,
    {
        watch_projection(&self.inner, project)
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
                parent: self.inner.clone(),
                to_state: state,
                to_action: action,
                _child: PhantomData,
            }),
            running: self.running.clone(),
        }
    }

    /// Derives a store over a child's state and actions from the two paths
    /// that place the child in its parent: [`scope`](Store::scope), with the
    /// paths [`Scope::at`](crate::Scope::at) was given.
    ///
    /// ```rust ignore
    /// let child = store.scope_at(path!(State.child), case!(Action::Child));
    /// ```
    ///
    /// The path may be to the child's state held in a
    /// [`Tracked`](crate::Tracked), as every field of a
    /// [`state`](macro@crate::state) is: the store is still one over the
    /// child's own state.
    pub fn scope_at<ChildState, ChildAction>(
        &self,
        path: impl ChildPath<State, ChildState>,
        case: CasePath<Action, ChildAction>,
    ) -> Store<ChildState, ChildAction>
    where
        ChildState: Send + Sync + 'static,
        ChildAction: Send + 'static,
    {
        self.scope(move |state| path.child(state), case.embed_fn())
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
                parent: self.inner.clone(),
                to_state: state,
                to_action: action,
                _child: PhantomData,
            }),
            running: self.running.clone(),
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
            running: self.running.clone(),
        }
    }
}

impl<State, Action> ChangeObserver for Store<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn observe(&self) -> Observer<u64> {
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
