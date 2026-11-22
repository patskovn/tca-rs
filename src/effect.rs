use crate::action_sender::AnyActionSender;
use crate::cancellation::{CancelId, CancelKey};
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;

/// A description of work the store should perform after a reducer returns.
///
/// Reducers stay synchronous and pure; anything asynchronous, cancellable, or
/// externally observable is described as an `Effect` and executed by the store.
pub struct Effect<Action: Send + 'static> {
    pub(crate) value: EffectValue<Action>,
}

/// The work behind [`Effect::run`], waiting to be given a sender.
pub(crate) type AsyncActionJob<Action> =
    Box<dyn FnOnce(AnyActionSender<Action>) -> AsyncAction + Send>;

/// A started [`AsyncActionJob`].
pub(crate) type AsyncAction = Pin<Box<dyn Future<Output = ()> + Send>>;

pub(crate) enum EffectValue<Action: Send + 'static> {
    None,
    Send(Action),
    Async(AsyncActionJob<Action>),
    Quit,
    /// Several effects to run concurrently.
    Merge(Vec<Effect<Action>>),
    /// `inner`, with any async work it spawns registered under `id`.
    Cancellable {
        inner: Box<Effect<Action>>,
        id: CancelKey,
    },
    /// Abort every in-flight effect registered under `id`.
    Cancel(CancelKey),
}

impl<Action> Effect<Action>
where
    Action: Send + 'static,
{
    /// Transforms the actions this effect will emit, typically to lift a
    /// child feature's actions into its parent's action type.
    pub fn map<F, MappedAction>(self, map: F) -> Effect<MappedAction>
    where
        MappedAction: Send + 'static,
        F: Fn(Action) -> MappedAction + Send + Sync + Copy + 'static,
    {
        match self.value {
            EffectValue::None => Effect::none(),
            EffectValue::Quit => Effect::quit(),
            EffectValue::Send(a) => Effect::send(map(a)),
            EffectValue::Cancel(id) => Effect {
                value: EffectValue::Cancel(id),
            },
            EffectValue::Merge(effects) => Effect {
                value: EffectValue::Merge(effects.into_iter().map(|e| e.map(map)).collect()),
            },
            EffectValue::Cancellable { inner, id } => Effect {
                value: EffectValue::Cancellable {
                    inner: Box::new(inner.map(map)),
                    id,
                },
            },
            // The job is handed a sender that maps on the way out, and its
            // future is passed back as it is: mapping adds nothing to poll.
            EffectValue::Async(job) => Effect {
                value: EffectValue::Async(Box::new(move |sender| job(sender.mapped(map)))),
            },
        }
    }

    /// Wraps an asynchronous unit of work that can emit actions any number of
    /// times.
    ///
    /// For example, attaching to a stream and feeding each element back into
    /// the system:
    ///
    /// ```rust
    /// # use tca::Effect;
    /// # use crate::tca::ActionSender;
    /// # use futures::StreamExt;
    /// # struct Event {}
    /// # enum Action { StartButtonTapped, Event(Event) }
    /// # let action = Action::StartButtonTapped;
    /// # let events = || futures::stream::iter(vec![Event {}]);
    /// match action {
    ///     Action::StartButtonTapped => Effect::run(move |send| async move {
    ///         let mut stream = events();
    ///         while let Some(event) = stream.next().await {
    ///             send.send(Action::Event(event));
    ///         }
    ///     }),
    ///     Action::Event(_) => Effect::none(),
    /// };
    /// ```
    pub fn run<T, Fut>(job: T) -> Self
    where
        Fut: Future<Output = ()> + Send + 'static,
        T: FnOnce(AnyActionSender<Action>) -> Fut + Send + 'static,
    {
        let boxed_job: AsyncActionJob<Action> =
            Box::new(move |sender: AnyActionSender<Action>| Box::pin(job(sender)));
        Self {
            value: EffectValue::Async(boxed_job),
        }
    }

    /// An effect that does nothing and completes immediately.
    pub fn none() -> Self {
        Self {
            value: EffectValue::None,
        }
    }

    /// Stops the reducer engine and closes the observation stream, usually to
    /// gracefully exit the application.
    ///
    /// The store stops where the quit stands. Among merged effects, those
    /// before it have run and those after it never do; effects still in
    /// flight are ended, and actions still queued are dropped.
    ///
    /// Note that `map` preserves this verbatim, so a child feature can quit the
    /// whole application. Prefer routing exit intent to the root as a delegate
    /// action and calling `quit` there.
    pub fn quit() -> Self {
        Self {
            value: EffectValue::Quit,
        }
    }

    /// Immediately emits the action passed in.
    ///
    /// The store reduces it there and then, within the same hold of the state
    /// lock, so parent/child dispatch expressed this way does not round-trip
    /// through the event queue. It is followed all the way through — whatever
    /// it sends in turn — before anything merged after it.
    ///
    /// A chain of sends more than 128 actions deep is taken for reducers
    /// sending to each other in a circle, and cut.
    pub fn send(action: Action) -> Self {
        Self {
            value: EffectValue::Send(action),
        }
    }

    /// Emits each action in order.
    pub fn send_all(actions: impl IntoIterator<Item = Action>) -> Self {
        Self::merge(actions.into_iter().map(Self::send))
    }

    /// Runs several effects concurrently.
    ///
    /// They are started in the order given: sends are reduced in that order,
    /// and a [`cancel`](Effect::cancel) reaches the effects started before
    /// it but not those after. So `merge([cancel(id), run(..).cancellable(id)])`
    /// restarts whatever was running under `id`.
    ///
    /// Empty input produces [`Effect::none`]; a single effect is returned
    /// unwrapped.
    pub fn merge(effects: impl IntoIterator<Item = Self>) -> Self {
        let mut effects: Vec<Self> = effects
            .into_iter()
            .filter(|e| !matches!(e.value, EffectValue::None))
            .collect();
        match effects.len() {
            0 => Self::none(),
            1 => effects.pop().expect("length checked"),
            _ => Self {
                value: EffectValue::Merge(effects),
            },
        }
    }

    /// Runs this effect alongside `other`.
    pub fn concat(self, other: Self) -> Self {
        Self::merge([self, other])
    }

    /// Tags this effect so that in-flight async work it spawns can later be
    /// aborted with [`Effect::cancel`].
    ///
    /// The id covers everything the effect leads to: the work it starts, the
    /// actions it sends, and the effects those start in turn. An effect can
    /// be tagged more than once — a parent tagging what a child already
    /// tagged — and is cancelled by any of its ids.
    ///
    /// ```rust
    /// # use tca::Effect;
    /// #[derive(Hash, PartialEq, Eq)]
    /// struct StreamId(u32);
    /// # enum Action { Tick }
    /// # let _: Effect<Action> =
    /// Effect::run(|_send| async move { /* long-running stream */ })
    ///     .cancellable(StreamId(1));
    /// ```
    pub fn cancellable(self, id: impl CancelId) -> Self {
        Self {
            value: EffectValue::Cancellable {
                inner: Box::new(self),
                id: CancelKey::new(id),
            },
        }
    }

    /// Aborts every in-flight effect previously tagged with this id.
    ///
    /// Cancelling is final: nothing a cancelled effect sent is reduced
    /// afterwards. That goes for an action it had already queued, even if its
    /// work had ended by then, and for anything sent later through a sender it
    /// handed to another task or thread. A reply that arrives just as it stops
    /// being wanted is dropped rather than reduced.
    ///
    /// Cancelling an id with nothing in flight is a no-op.
    pub fn cancel(id: impl CancelId) -> Self {
        Self {
            value: EffectValue::Cancel(CancelKey::new(id)),
        }
    }

    /// Whether this effect describes no work at all.
    pub fn is_none(&self) -> bool {
        matches!(self.value, EffectValue::None)
    }
}

impl<Action: Send> Debug for EffectValue<Action> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Send(_) => f.write_str("Send"),
            Self::Async(_) => f.write_str("Async"),
            Self::Quit => f.write_str("Quit"),
            Self::Merge(effects) => write!(f, "Merge({})", effects.len()),
            Self::Cancellable { id, .. } => write!(f, "Cancellable({id:?})"),
            Self::Cancel(id) => write!(f, "Cancel({id:?})"),
        }
    }
}

impl<Action: Send> Debug for Effect<Action> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Debug::fmt(&self.value, f)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Action {
        Tick,
    }

    #[test]
    fn merge_of_nothing_is_none() {
        assert!(Effect::<Action>::merge([]).is_none());
    }

    #[test]
    fn merge_drops_empty_effects() {
        let merged = Effect::merge([Effect::none(), Effect::send(Action::Tick), Effect::none()]);
        // A single surviving effect is unwrapped rather than left in a Merge.
        assert!(matches!(merged.value, EffectValue::Send(Action::Tick)));
    }

    #[test]
    fn merge_keeps_multiple_effects() {
        let merged = Effect::merge([Effect::send(Action::Tick), Effect::send(Action::Tick)]);
        assert!(matches!(merged.value, EffectValue::Merge(ref v) if v.len() == 2));
    }

    #[test]
    fn send_all_produces_one_effect_per_action() {
        let effect = Effect::send_all([Action::Tick, Action::Tick, Action::Tick]);
        assert!(matches!(effect.value, EffectValue::Merge(ref v) if v.len() == 3));
    }
}
