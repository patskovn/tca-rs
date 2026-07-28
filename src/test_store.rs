use std::collections::VecDeque;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use crate::action_sender::{ActionSender, AnyActionSender};
use crate::effect::{Effect, EffectValue};
use crate::reducer::Reducer;

/// Drives a [`Reducer`] deterministically so tests can assert both the state
/// transitions it makes and the actions it emits.
///
/// Two things distinguish it from poking at a real [`Store`](crate::Store):
///
/// * Reduction is synchronous — no `tokio::spawn`, no races, no sleeping.
/// * Assertions are **exhaustive**. Every action an effect emits must be
///   accounted for by a [`receive`](TestStore::receive) or an explicit
///   [`skip_receive`](TestStore::skip_receive), and [`finish`](TestStore::finish)
///   fails if any is left over. This is what catches "I added an effect and
///   forgot it fires twice" regressions.
///
/// Note where the `Clone + PartialEq + Debug` bounds live: on the test harness,
/// which needs them to diff state, and not on the runtime, which used to pay
/// for a deep clone of the whole state on every single action.
///
/// `TestStore` itself needs no runtime, but it polls async effects once to
/// capture what they emit up front. If any effect under test touches a Tokio
/// primitive — `tokio::time::sleep`, I/O — mark the test `#[tokio::test]` so a
/// reactor is in scope; otherwise that poll panics with "there is no reactor
/// running".
///
/// ```rust
/// # use tca::{Effect, Reducer, TestStore};
/// #[derive(Default, Clone, PartialEq, Debug)]
/// struct State { count: i32 }
///
/// #[derive(Debug, PartialEq)]
/// enum Action { Increment, Doubled }
///
/// struct Feature;
/// impl Reducer for Feature {
///     type State = State;
///     type Action = Action;
///     fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
///         match action {
///             Action::Increment => {
///                 state.count += 1;
///                 Effect::send(Action::Doubled)
///             }
///             Action::Doubled => {
///                 state.count *= 2;
///                 Effect::none()
///             }
///         }
///     }
/// }
///
/// let mut store = TestStore::new(Feature, State::default());
/// store.send(Action::Increment, |s| s.count = 1);
/// store.receive(Action::Doubled, |s| s.count = 2);
/// store.finish();
/// ```
pub struct TestStore<R: Reducer> {
    reducer: R,
    state: R::State,
    pending: VecDeque<R::Action>,
}

impl<R> TestStore<R>
where
    R: Reducer,
    R::State: Clone + PartialEq + Debug,
    R::Action: Debug,
{
    pub fn new(reducer: R, state: R::State) -> Self {
        Self {
            reducer,
            state,
            pending: VecDeque::new(),
        }
    }

    /// Reads the current state, for assertions that don't fit the `expect`
    /// closure form.
    pub fn state(&self) -> &R::State {
        &self.state
    }

    /// Sends an action and asserts the state it produces.
    ///
    /// `expect` receives a copy of the state *before* the action and should
    /// mutate it into what you expect afterwards.
    ///
    /// # Panics
    /// If the resulting state differs from `expect`'s, or if actions from a
    /// previous step have not been asserted yet.
    #[track_caller]
    pub fn send(&mut self, action: R::Action, expect: impl FnOnce(&mut R::State)) {
        self.assert_no_pending_actions("send");
        self.apply(action, expect);
    }

    /// Asserts that *some* action was emitted, and the state applying it
    /// produces — without naming the action.
    ///
    /// Useful when the action type is not `PartialEq`. Returns the action so
    /// callers can inspect it with `matches!`.
    ///
    /// # Panics
    /// If no action is pending, or the resulting state differs from `expect`'s.
    #[track_caller]
    pub fn receive_next(&mut self, expect: impl FnOnce(&mut R::State)) {
        let Some(next) = self.pending.pop_front() else {
            panic!("expected to receive an action, but no effect emitted one");
        };
        self.apply(next, expect);
    }

    /// Discards the next `count` emitted actions without asserting them.
    ///
    /// Use sparingly — it is exhaustiveness you are opting out of.
    ///
    /// # Panics
    /// If fewer than `count` actions are pending.
    #[track_caller]
    pub fn skip_receive(&mut self, count: usize) {
        for i in 0..count {
            let Some(action) = self.pending.pop_front() else {
                panic!("asked to skip {count} action(s), but only {i} were pending");
            };
            let mut state = self.state.clone();
            let effect = self.reducer.reduce(&mut state, action);
            self.state = state;
            self.drain(effect);
        }
    }

    /// How many emitted actions are waiting to be asserted.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Applies every queued action, and anything they emit in turn, until the
    /// queue is empty. Returns how many actions were applied.
    ///
    /// This is what the real store does inline for a chain of `Effect::send`s.
    /// Use it when a test is about the state a keypress *settles* into rather
    /// than each individual hop; use [`receive`](TestStore::receive) when the
    /// intermediate steps are the point.
    ///
    /// # Panics
    /// If the queue has not drained after `max_steps`, which means the reducers
    /// are emitting actions in a cycle.
    #[track_caller]
    pub fn settle(&mut self) -> usize {
        const MAX_STEPS: usize = 128;
        let mut applied = 0;
        while let Some(action) = self.pending.pop_front() {
            applied += 1;
            assert!(
                applied <= MAX_STEPS,
                "actions did not settle after {MAX_STEPS} steps; is there a cycle?"
            );
            let effect = self.reducer.reduce(&mut self.state, action);
            self.drain(effect);
        }
        applied
    }

    /// Consumes the store, asserting that nothing was left unasserted.
    ///
    /// # Panics
    /// If any emitted action has not been received.
    #[track_caller]
    pub fn finish(self) {
        assert!(
            self.pending.is_empty(),
            "test finished with {} unasserted action(s): {:?}\n\
             add a `receive` for each, or `skip_receive` them explicitly",
            self.pending.len(),
            self.pending,
        );
    }

    #[track_caller]
    fn assert_no_pending_actions(&self, what: &str) {
        assert!(
            self.pending.is_empty(),
            "cannot {what}: {} action(s) from a previous step are still unasserted: {:?}",
            self.pending.len(),
            self.pending,
        );
    }

    #[track_caller]
    fn apply(&mut self, action: R::Action, expect: impl FnOnce(&mut R::State)) {
        let mut expected = self.state.clone();
        expect(&mut expected);

        let effect = self.reducer.reduce(&mut self.state, action);

        assert_eq!(
            self.state, expected,
            "state after reducing did not match expectation",
        );

        self.drain(effect);
    }

    /// Collects the actions an effect emits synchronously.
    ///
    /// Async effects are executed against a recording sender, so anything they
    /// send before their first suspension point is captured too.
    fn drain(&mut self, effect: Effect<R::Action>) {
        let mut pending = vec![effect];
        while let Some(effect) = pending.pop() {
            match effect.value {
                EffectValue::None | EffectValue::Quit | EffectValue::Cancel(_) => {}
                EffectValue::Send(action) => self.pending.push_back(action),
                EffectValue::Merge(effects) => pending.extend(effects),
                EffectValue::Cancellable { inner, .. } => pending.push(*inner),
                EffectValue::Async(job) => {
                    let recorder = Recorder::<R::Action>::default();
                    let sink = recorder.clone();
                    let sender = AnyActionSender::new(Box::new(recorder));
                    // Poll once: everything emitted before the first real
                    // suspension point is deterministic and worth asserting.
                    // Anything after it is genuinely concurrent and is not.
                    let mut future = job(sender);
                    let waker = futures::task::noop_waker();
                    let mut cx = std::task::Context::from_waker(&waker);
                    let _ = std::future::Future::poll(future.as_mut(), &mut cx);
                    self.pending.extend(sink.take());
                }
            }
        }
    }
}

impl<R> TestStore<R>
where
    R: Reducer,
    R::State: Clone + PartialEq + Debug,
    R::Action: Debug + PartialEq,
{
    /// Asserts that an effect emitted `action`, and the state it produces.
    ///
    /// Requires `Action: PartialEq`. When your action tree cannot reasonably
    /// implement it — because it carries third-party payloads, say — use
    /// [`receive_next`](TestStore::receive_next), which asserts the state
    /// transition without naming the action.
    ///
    /// # Panics
    /// If no action is pending, if the pending action differs from `action`, or
    /// if the resulting state differs from `expect`'s.
    #[track_caller]
    pub fn receive(&mut self, action: R::Action, expect: impl FnOnce(&mut R::State)) {
        let Some(next) = self.pending.pop_front() else {
            panic!("expected to receive {action:?}, but no effect emitted an action");
        };
        assert_eq!(next, action, "received a different action than expected");
        self.apply(next, expect);
    }
}

/// An [`ActionSender`] that records instead of dispatching.
struct Recorder<Action> {
    actions: Arc<Mutex<Vec<Action>>>,
}

impl<Action> Default for Recorder<Action> {
    fn default() -> Self {
        Self {
            actions: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl<Action> Clone for Recorder<Action> {
    fn clone(&self) -> Self {
        Self {
            actions: self.actions.clone(),
        }
    }
}

impl<Action> Recorder<Action> {
    fn take(&self) -> Vec<Action> {
        std::mem::take(&mut *self.actions.lock().expect("recorder mutex poisoned"))
    }
}

impl<Action: Send> ActionSender for Recorder<Action> {
    type SendableAction = Action;

    fn send(&self, action: Action) {
        self.actions
            .lock()
            .expect("recorder mutex poisoned")
            .push(action);
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Default, Clone, PartialEq, Debug)]
    struct State {
        count: i32,
    }

    #[derive(Debug, PartialEq)]
    enum Action {
        Increment,
        Doubled,
        StartAsync,
        AsyncDone,
    }

    struct Feature;
    impl Reducer for Feature {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            match action {
                Action::Increment => {
                    state.count += 1;
                    Effect::send(Action::Doubled)
                }
                Action::Doubled => {
                    state.count *= 2;
                    Effect::none()
                }
                Action::StartAsync => Effect::run(|send| async move {
                    send.send(Action::AsyncDone);
                }),
                Action::AsyncDone => {
                    state.count = 100;
                    Effect::none()
                }
            }
        }
    }

    #[test]
    fn asserts_state_and_emitted_actions() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::Increment, |s| s.count = 1);
        store.receive(Action::Doubled, |s| s.count = 2);
        store.finish();
    }

    #[test]
    fn captures_actions_emitted_from_async_effects() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::StartAsync, |_| {});
        store.receive(Action::AsyncDone, |s| s.count = 100);
        store.finish();
    }

    #[test]
    #[should_panic(expected = "unasserted action")]
    fn finish_fails_when_an_action_was_not_received() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::Increment, |s| s.count = 1);
        store.finish();
    }

    #[test]
    #[should_panic(expected = "state after reducing did not match expectation")]
    fn fails_on_an_unexpected_state_change() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::Increment, |s| s.count = 99);
    }

    #[test]
    #[should_panic(expected = "received a different action than expected")]
    fn fails_when_a_different_action_arrives() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::Increment, |s| s.count = 1);
        store.receive(Action::AsyncDone, |_| {});
    }

    #[test]
    fn skip_receive_opts_out_explicitly() {
        let mut store = TestStore::new(Feature, State::default());
        store.send(Action::Increment, |s| s.count = 1);
        store.skip_receive(1);
        store.finish();
    }
}
