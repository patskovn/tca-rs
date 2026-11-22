use std::collections::VecDeque;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};

use crate::action_sender::{ActionSender, AnyActionSender};
use crate::cancellation::{CancelKey, Tags};
use crate::effect::{AsyncActionJob, Effect, EffectValue};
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
/// # Order
///
/// Actions are received in the order the real store reduces them. What an
/// action sends with [`Effect::send`] comes next, ahead of anything sent
/// beside it earlier; what async effects send comes after all of that, in the
/// order the effects were started.
///
/// [`Effect::cancel`] and [`Effect::quit`] are honoured too: actions from a
/// cancelled effect are not received, and after a quit nothing is.
///
/// # Async effects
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
    /// What the actions so far have set off and the store has yet to get to,
    /// in the order it would get to it. The front is always an action.
    ahead: VecDeque<Step<R::Action>>,
    /// Actions sent by async effects: reduced once `ahead` has run out.
    late: VecDeque<Sent<R::Action>>,
    quit: bool,
}

/// An action waiting to be received.
struct Sent<Action> {
    action: Action,
    /// The cancellation ids of the effect it came from.
    tags: Option<Arc<Tags>>,
}

enum Step<Action> {
    /// An action sent with [`Effect::send`].
    Reduce(Sent<Action>),
    /// What an async effect sent as soon as it was started.
    Started(Vec<Sent<Action>>),
    Cancel(CancelKey),
    Quit,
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
            ahead: VecDeque::new(),
            late: VecDeque::new(),
            quit: false,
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
        self.apply(Sent { action, tags: None }, expect);
    }

    /// Asserts that *some* action was emitted, and the state applying it
    /// produces — without naming the action.
    ///
    /// Useful when the action type is not `PartialEq`.
    ///
    /// # Panics
    /// If no action is pending, or the resulting state differs from `expect`'s.
    #[track_caller]
    pub fn receive_next(&mut self, expect: impl FnOnce(&mut R::State)) {
        let Some(next) = self.next() else {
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
            let Some(next) = self.next() else {
                panic!("asked to skip {count} action(s), but only {i} were pending");
            };
            self.reduce(next);
        }
    }

    /// How many emitted actions are waiting to be asserted.
    ///
    /// Counts what has been emitted so far. An action still to be received
    /// can cancel an effect and so take some of these back.
    pub fn pending_len(&self) -> usize {
        self.pending().count()
    }

    /// Whether a reducer has asked the store to quit.
    ///
    /// The real store stops there. This one drops whatever was still pending
    /// when the quit was reached, and goes on taking actions.
    pub fn has_quit(&self) -> bool {
        self.quit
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
    /// If the queue has not drained after 128 actions, which means the
    /// reducers are emitting actions in a cycle.
    #[track_caller]
    pub fn settle(&mut self) -> usize {
        const MAX_STEPS: usize = 128;
        let mut applied = 0;
        while let Some(next) = self.next() {
            applied += 1;
            assert!(
                applied <= MAX_STEPS,
                "actions did not settle after {MAX_STEPS} steps; is there a cycle?"
            );
            self.reduce(next);
        }
        applied
    }

    /// Consumes the store, asserting that nothing was left unasserted.
    ///
    /// # Panics
    /// If any emitted action has not been received.
    #[track_caller]
    pub fn finish(self) {
        let pending: Vec<_> = self.pending().collect();
        assert!(
            pending.is_empty(),
            "test finished with {} unasserted action(s): {:?}\n\
             add a `receive` for each, or `skip_receive` them explicitly",
            pending.len(),
            pending,
        );
    }

    #[track_caller]
    fn assert_no_pending_actions(&self, what: &str) {
        let pending: Vec<_> = self.pending().collect();
        assert!(
            pending.is_empty(),
            "cannot {what}: {} action(s) from a previous step are still unasserted: {:?}",
            pending.len(),
            pending,
        );
    }

    /// The actions waiting to be received, in the order they would be.
    fn pending(&self) -> impl Iterator<Item = &R::Action> {
        let sent_now = self.ahead.iter().filter_map(|step| match step {
            Step::Reduce(sent) => Some(sent),
            _ => None,
        });
        let sent_on_starting = self.ahead.iter().flat_map(|step| match step {
            Step::Started(sent) => sent.as_slice(),
            _ => &[],
        });
        sent_now
            .chain(&self.late)
            .chain(sent_on_starting)
            .map(|sent| &sent.action)
    }

    /// Takes the action the store would reduce next.
    fn next(&mut self) -> Option<Sent<R::Action>> {
        match self.ahead.pop_front() {
            Some(Step::Reduce(sent)) => Some(sent),
            Some(_) => unreachable!("`advance` leaves an action at the front"),
            None => self.late.pop_front(),
        }
    }

    #[track_caller]
    fn apply(&mut self, next: Sent<R::Action>, expect: impl FnOnce(&mut R::State)) {
        let mut expected = self.state.clone();
        expect(&mut expected);

        let effect = self.reducer.reduce(&mut self.state, next.action);

        assert_eq!(
            self.state, expected,
            "state after reducing did not match expectation",
        );

        self.follow(effect, next.tags);
    }

    fn reduce(&mut self, next: Sent<R::Action>) {
        let effect = self.reducer.reduce(&mut self.state, next.action);
        self.follow(effect, next.tags);
    }

    /// Lines up what `effect` sets off, ahead of what was already waiting:
    /// the store follows an action through before it turns to the next.
    ///
    /// Async effects are started against a recording sender, so anything they
    /// send before their first suspension point is captured too.
    fn follow(&mut self, effect: Effect<R::Action>, tags: Option<Arc<Tags>>) {
        let mut steps = Vec::new();
        // A stack, so merged effects are pushed backwards to come off in order.
        let mut walk = vec![(effect, tags)];
        while let Some((effect, tags)) = walk.pop() {
            match effect.value {
                EffectValue::None => {}
                EffectValue::Send(action) => steps.push(Step::Reduce(Sent { action, tags })),
                EffectValue::Merge(effects) => walk.extend(
                    effects
                        .into_iter()
                        .rev()
                        .map(|effect| (effect, tags.clone())),
                ),
                EffectValue::Cancellable { inner, id } => {
                    walk.push((*inner, Tags::with(id, tags)));
                }
                EffectValue::Cancel(id) => steps.push(Step::Cancel(id)),
                EffectValue::Async(job) => {
                    let sent = sent_on_starting(job);
                    if !sent.is_empty() {
                        let tagged = |action| Sent {
                            action,
                            tags: tags.clone(),
                        };
                        steps.push(Step::Started(sent.into_iter().map(tagged).collect()));
                    }
                }
                EffectValue::Quit => {
                    // Nothing merged after a quit is ever run.
                    steps.push(Step::Quit);
                    break;
                }
            }
        }

        for step in steps.into_iter().rev() {
            self.ahead.push_front(step);
        }
        self.advance();
    }

    /// Deals with whatever stands before the next action to receive: effects
    /// that were started, cancelled, or a quit.
    fn advance(&mut self) {
        while let Some(step) = self.ahead.pop_front() {
            match step {
                Step::Reduce(sent) => {
                    self.ahead.push_front(Step::Reduce(sent));
                    return;
                }
                // The store gets to these once it has nothing left to reduce.
                Step::Started(sent) => self.late.extend(sent),
                // Whatever the cancelled effects sent is no longer wanted.
                Step::Cancel(id) => self
                    .late
                    .retain(|sent| !sent.tags.as_ref().is_some_and(|tags| tags.contains(&id))),
                Step::Quit => {
                    self.quit = true;
                    self.ahead.clear();
                    self.late.clear();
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
        let Some(next) = self.next() else {
            panic!("expected to receive {action:?}, but no effect emitted an action");
        };
        assert_eq!(
            next.action, action,
            "received a different action than expected"
        );
        self.apply(next, expect);
    }
}

/// Starts an async effect and returns what it sends before it first waits.
///
/// That much is deterministic and worth asserting. Anything after it is
/// genuinely concurrent and is not, so the effect is dropped there.
fn sent_on_starting<Action: Send + 'static>(job: AsyncActionJob<Action>) -> Vec<Action> {
    let recorder = Recorder::<Action>::default();
    let sent = recorder.clone();
    let mut work = job(AnyActionSender::from_sender(recorder));
    let _ = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    sent.take()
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
