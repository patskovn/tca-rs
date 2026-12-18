use crate::action_sender::AnyActionSender;
use crate::cancellation::{CancelId, CancelKey, Tags};
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// A description of work the store should perform after a reducer returns.
///
/// Reducers stay synchronous and pure; anything asynchronous, cancellable, or
/// externally observable is described as an `Effect` and executed by the store.
pub struct Effect<Action: Send + 'static> {
    pub(crate) value: EffectValue<Action>,
    /// The ids [`cancellable`](Effect::cancellable) has tagged it with.
    ///
    /// Beside the value rather than wrapped around it: a wrapper would be
    /// one more allocation for every effect that can be cancelled, and those
    /// are most of the effects an application starts.
    pub(crate) tags: Option<Arc<Tags>>,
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
    /// Abort every in-flight effect registered under `id`.
    Cancel(CancelKey),
}

impl<Action> Effect<Action>
where
    Action: Send + 'static,
{
    /// An effect with no tags.
    pub(crate) fn of(value: EffectValue<Action>) -> Self {
        Self { value, tags: None }
    }

    /// Transforms the actions this effect will emit, typically to lift a
    /// child feature's actions into its parent's action type.
    ///
    /// `map` is cloned for each effect merged into this one, which costs
    /// nothing for a function or a closure that captures nothing. One that
    /// captures — the id of the element an action belongs to, say — should
    /// capture something cheap to clone.
    pub fn map<F, MappedAction>(self, map: F) -> Effect<MappedAction>
    where
        MappedAction: Send + 'static,
        F: Fn(Action) -> MappedAction + Send + Sync + Clone + 'static,
    {
        // The effect of nearly every action, and nothing to carry over.
        if self.is_none() {
            return Effect::none();
        }
        let value = match self.value {
            EffectValue::None => EffectValue::None,
            EffectValue::Quit => EffectValue::Quit,
            EffectValue::Send(a) => EffectValue::Send(map(a)),
            EffectValue::Cancel(id) => EffectValue::Cancel(id),
            EffectValue::Merge(effects) => {
                EffectValue::Merge(effects.into_iter().map(|e| e.map(map.clone())).collect())
            }
            // The job is handed a sender that maps on the way out, and its
            // future is passed back as it is: mapping adds nothing to poll.
            EffectValue::Async(job) => {
                EffectValue::Async(Box::new(move |sender| job(sender.mapped(map))))
            }
        };
        Effect {
            value,
            tags: self.tags,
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
        Self::of(EffectValue::Async(boxed_job))
    }

    /// An effect that does nothing and completes immediately.
    pub fn none() -> Self {
        Self::of(EffectValue::None)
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
        Self::of(EffectValue::Quit)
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
        Self::of(EffectValue::Send(action))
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
            _ => Self::of(EffectValue::Merge(effects)),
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
    pub fn cancellable(mut self, id: impl CancelId) -> Self {
        // Nothing to cancel in an effect that does nothing.
        if !self.is_none() {
            self.tags = Tags::with(CancelKey::new(id), self.tags.take());
        }
        self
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
        Self::of(EffectValue::Cancel(CancelKey::new(id)))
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
            Self::Cancel(id) => write!(f, "Cancel({id:?})"),
        }
    }
}

impl<Action: Send> Debug for Effect<Action> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.tags {
            Some(tags) => write!(f, "Cancellable({:?}, {:?})", self.value, tags),
            None => Debug::fmt(&self.value, f),
        }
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

    #[derive(Hash, PartialEq, Eq)]
    struct Inner;
    #[derive(Hash, PartialEq, Eq)]
    struct Outer;

    fn tagged_with(effect: &Effect<Action>, id: impl CancelId) -> bool {
        effect
            .tags
            .as_ref()
            .is_some_and(|tags| tags.contains(&CancelKey::new(id)))
    }

    #[test]
    fn a_cancellable_effect_keeps_its_value_and_gains_a_tag() {
        let effect = Effect::send(Action::Tick).cancellable(Inner);
        assert!(matches!(effect.value, EffectValue::Send(Action::Tick)));
        assert!(tagged_with(&effect, Inner));
        assert!(!tagged_with(&effect, Outer));
    }

    #[test]
    fn an_effect_tagged_twice_is_under_both_ids() {
        let effect = Effect::send(Action::Tick)
            .cancellable(Inner)
            .cancellable(Outer);
        assert!(tagged_with(&effect, Inner));
        assert!(tagged_with(&effect, Outer));
    }

    /// There is nothing in it to cancel, and a tag would keep it from being
    /// dropped out of a merge.
    #[test]
    fn nothing_made_cancellable_is_still_nothing() {
        let effect = Effect::<Action>::none().cancellable(Inner);
        assert!(effect.is_none());
        assert!(effect.tags.is_none());
    }

    #[test]
    fn mapping_keeps_the_tags() {
        let effect = Effect::send(Action::Tick)
            .cancellable(Inner)
            .map(|action| (1, action));
        assert!(matches!(effect.value, EffectValue::Send((1, Action::Tick))));
        assert!(
            effect
                .tags
                .is_some_and(|tags| tags.contains(&CancelKey::new(Inner)))
        );
    }

    #[test]
    fn a_merge_made_cancellable_is_tagged_once_for_all_of_it() {
        let effect = Effect::merge([Effect::send(Action::Tick), Effect::send(Action::Tick)])
            .cancellable(Inner);
        assert!(tagged_with(&effect, Inner));
        let EffectValue::Merge(merged) = &effect.value else {
            panic!("still a merge");
        };
        assert!(merged.iter().all(|effect| effect.tags.is_none()));
    }

    #[test]
    fn debug_shows_what_an_effect_is_tagged_with() {
        let shown = format!("{:?}", Effect::send(Action::Tick).cancellable(Inner));
        assert!(shown.starts_with("Cancellable("), "{shown}");
        assert!(shown.contains("Inner"), "{shown}");
    }

    /// Every reducer returns one, and every scope it passes through moves
    /// it, so its size is paid for by actions that have no effect at all.
    /// A list of effects is the biggest thing in it.
    #[test]
    fn an_effect_is_no_bigger_than_a_list_and_its_tags() {
        use std::mem::size_of;
        assert!(
            size_of::<Effect<()>>() <= size_of::<Vec<()>>() + 2 * size_of::<usize>(),
            "{} bytes",
            size_of::<Effect<()>>()
        );
    }

    #[test]
    fn send_all_produces_one_effect_per_action() {
        let effect = Effect::send_all([Action::Tick, Action::Tick, Action::Tick]);
        assert!(matches!(effect.value, EffectValue::Merge(ref v) if v.len() == 3));
    }
}
