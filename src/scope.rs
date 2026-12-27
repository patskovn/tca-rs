use crate::case_path::CasePath;
use crate::effect::EffectValue;
use crate::key_path::{ChildMut, ChildPath};
use crate::tracked::Tracked;
use crate::{Effect, Reducer};

/// How to reach a child's state from its parent's.
///
/// These are `fn` pointers rather than a generic `F: Fn(&mut PS) -> &mut CS`
/// on purpose. A closure like `|s: &mut State| &mut s.child` infers a signature
/// bound to one concrete lifetime, not the higher-ranked
/// `for<'a> Fn(&'a mut PS) -> &'a mut CS` such a bound requires, and the
/// resulting mismatch surfaces as an opaque "trait bounds were not satisfied"
/// error at the *call site*. Projections never capture anything, so `fn`
/// pointers cost nothing and coerce cleanly.
enum Projection<ParentState, ChildState> {
    Always(fn(&mut ParentState) -> &mut ChildState),
    /// The child is reached through its `Tracked` without that counting as
    /// a write to it: what the child's reducer goes on to write does.
    Tracked(fn(&mut ParentState) -> &mut Tracked<ChildState>),
    Optional(fn(&mut ParentState) -> Option<&mut ChildState>),
}

impl<ParentState, ChildState> Projection<ParentState, ChildState> {
    fn project<'a>(&self, state: &'a mut ParentState) -> Option<&'a mut ChildState> {
        match self {
            Self::Always(f) => Some(f(state)),
            Self::Tracked(f) => Some(f(state).pass_through()),
            Self::Optional(f) => f(state),
        }
    }
}

/// Embeds a child [`Reducer`] into its parent's domain.
///
/// A `Scope` claims only the actions matching its [`CasePath`] and hands
/// everything else back, which is what makes [`ReducerExt::then`] routing work.
///
/// [`ReducerExt::then`]: crate::ReducerExt::then
pub struct Scope<ParentState, ParentAction, R: Reducer> {
    projection: Projection<ParentState, R::State>,
    case: CasePath<ParentAction, R::Action>,
    child: R,
}

impl<ParentState, ParentAction, R> Scope<ParentState, ParentAction, R>
where
    R: Reducer,
    ParentAction: Send + 'static,
{
    /// Scopes to child state that is always present.
    ///
    /// ```rust ignore
    /// Scope::new(|s: &mut State| &mut s.child, case!(Action::Child), child::Feature)
    /// ```
    pub fn new(
        to_child: fn(&mut ParentState) -> &mut R::State,
        case: CasePath<ParentAction, R::Action>,
        child: R,
    ) -> Self {
        Self {
            projection: Projection::Always(to_child),
            case,
            child,
        }
    }

    /// Scopes to child state at a [`KeyPath`]: [`new`](Scope::new), with the
    /// way to the child written as [`path!`](crate::path) writes it.
    ///
    /// ```rust ignore
    /// Scope::at(path!(State.child), case!(Action::Child), child::Feature)
    /// ```
    ///
    /// The same pair of paths derives the child's store:
    /// [`Store::scope_at`](crate::Store::scope_at).
    ///
    /// The path may be to the child's state held in a
    /// [`Tracked`](crate::Tracked), `KeyPath<Parent, Tracked<Child>>`, as
    /// every field of a [`state`](macro@crate::state) is. The child's
    /// reducer is given its state as ever.
    ///
    /// Handing the child an action moves the `Tracked`'s revision, and does
    /// not count as writing it for a [`Reader`](crate::Reader): what the
    /// child's reducer writes of its own tracked fields does. So keep a
    /// child's fields tracked, which a `state` does.
    pub fn at(
        path: impl ChildPath<ParentState, R::State>,
        case: CasePath<ParentAction, R::Action>,
        child: R,
    ) -> Self {
        Self {
            projection: match path.child_mut() {
                ChildMut::Plain(to_child) => Projection::Always(to_child),
                ChildMut::Tracked(to_child) => Projection::Tracked(to_child),
            },
            case,
            child,
        }
    }

    /// Scopes to child state that may be absent — an `Option` field, or one
    /// case of an enum.
    ///
    /// When an action arrives while the child state is absent, it is logged and
    /// dropped rather than panicking. That situation is normal: it means an
    /// in-flight effect raced a state transition.
    ///
    /// ```rust ignore
    /// Scope::optional(
    ///     |s: &mut State| match s { State::Loaded(c) => Some(c), State::Loading => None },
    ///     case!(Action::Child),
    ///     child::Feature,
    /// )
    /// ```
    pub fn optional(
        to_child: fn(&mut ParentState) -> Option<&mut R::State>,
        case: CasePath<ParentAction, R::Action>,
        child: R,
    ) -> Self {
        Self {
            projection: Projection::Optional(to_child),
            case,
            child,
        }
    }

    /// Intercepts the child's delegate actions, letting the parent react to
    /// them without the child ever seeing them.
    ///
    /// The handler runs *inline* when the child emits a delegate synchronously,
    /// so a delegate does not round-trip through the store.
    pub fn on_delegate<D, H>(
        self,
        delegate: CasePath<R::Action, D>,
        handler: H,
    ) -> ScopeWithDelegate<ParentState, ParentAction, R, D, H>
    where
        H: Fn(&mut ParentState, D) -> Effect<ParentAction>,
    {
        ScopeWithDelegate {
            inner: self,
            delegate,
            handler,
        }
    }

    fn reduce_child(&self, state: &mut ParentState, action: R::Action) -> Effect<R::Action> {
        match self.projection.project(state) {
            Some(child_state) => self.child.reduce(child_state, action),
            None => {
                log::warn!(
                    "{}: action received while child state was absent; dropping",
                    std::any::type_name::<R>()
                );
                Effect::none()
            }
        }
    }
}

impl<ParentState, ParentAction, R> Reducer for Scope<ParentState, ParentAction, R>
where
    R: Reducer,
    ParentAction: Send + 'static,
{
    type State = ParentState;
    type Action = ParentAction;

    fn reduce(&self, state: &mut ParentState, action: ParentAction) -> Effect<ParentAction> {
        self.try_reduce(state, action)
            .unwrap_or_else(|_| Effect::none())
    }

    fn try_reduce(
        &self,
        state: &mut ParentState,
        action: ParentAction,
    ) -> Result<Effect<ParentAction>, ParentAction> {
        let child_action = self.case.extract(action)?;
        Ok(self
            .reduce_child(state, child_action)
            .map(self.case.embed_fn()))
    }
}

/// A [`Scope`] that also intercepts the child's delegate actions.
/// See [`Scope::on_delegate`].
pub struct ScopeWithDelegate<ParentState, ParentAction, R: Reducer, D, H> {
    inner: Scope<ParentState, ParentAction, R>,
    delegate: CasePath<R::Action, D>,
    handler: H,
}

impl<ParentState, ParentAction, R, D, H> Reducer
    for ScopeWithDelegate<ParentState, ParentAction, R, D, H>
where
    R: Reducer,
    ParentAction: Send + 'static,
    H: Fn(&mut ParentState, D) -> Effect<ParentAction>,
{
    type State = ParentState;
    type Action = ParentAction;

    fn reduce(&self, state: &mut ParentState, action: ParentAction) -> Effect<ParentAction> {
        self.try_reduce(state, action)
            .unwrap_or_else(|_| Effect::none())
    }

    fn try_reduce(
        &self,
        state: &mut ParentState,
        action: ParentAction,
    ) -> Result<Effect<ParentAction>, ParentAction> {
        let child_action = self.inner.case.extract(action)?;

        // A delegate arriving as an inbound action: the parent owns it.
        let child_action = match self.delegate.extract(child_action) {
            Ok(delegated) => return Ok((self.handler)(state, delegated)),
            Err(child_action) => child_action,
        };

        let effect = self.inner.reduce_child(state, child_action);

        // A delegate emitted synchronously by the child: handle it in this same
        // pass rather than letting it round-trip through the store. Async
        // delegates still take the long way round.
        let effect = match effect {
            Effect {
                value: EffectValue::Send(emitted),
                tags: None,
            } => {
                return Ok(match self.delegate.extract(emitted) {
                    Ok(delegated) => (self.handler)(state, delegated),
                    Err(other) => Effect::send(self.inner.case.embed(other)),
                });
            }
            // Anything else, a tagged send included, goes the long way.
            effect => effect,
        };

        Ok(effect.map(self.inner.case.embed_fn()))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{ReducerExt, case};

    mod child {
        use super::*;

        #[derive(Default, PartialEq, Debug)]
        pub struct State {
            pub ticks: i32,
        }

        #[derive(Debug)]
        pub enum Delegated {
            ReachedLimit,
            Unhandled(char),
        }

        #[derive(Debug)]
        pub enum Action {
            Tick,
            Key(char),
            Delegated(Delegated),
        }

        pub struct Feature;

        impl Reducer for Feature {
            type State = State;
            type Action = Action;

            fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
                match action {
                    Action::Tick => {
                        state.ticks += 1;
                        if state.ticks >= 3 {
                            Effect::send(Action::Delegated(Delegated::ReachedLimit))
                        } else {
                            Effect::none()
                        }
                    }
                    Action::Key(c) => Effect::send(Action::Delegated(Delegated::Unhandled(c))),
                    Action::Delegated(_) => Effect::none(),
                }
            }
        }
    }

    #[derive(Default, PartialEq, Debug)]
    struct State {
        child: child::State,
        limit_hits: i32,
        keys: String,
        local: i32,
    }

    #[derive(Debug)]
    enum Action {
        Child(child::Action),
        Local,
    }

    fn parent() -> impl Reducer<State = State, Action = Action> {
        Scope::new(
            |s: &mut State| &mut s.child,
            case!(Action::Child),
            child::Feature,
        )
        .on_delegate(case!(child::Action::Delegated), |state: &mut State, d| {
            match d {
                child::Delegated::ReachedLimit => state.limit_hits += 1,
                child::Delegated::Unhandled(c) => state.keys.push(c),
            }
            Effect::none()
        })
        .or_else(|state: &mut State, action| {
            match action {
                Action::Local => state.local += 1,
                Action::Child(_) => unreachable!("claimed by the scope"),
            }
            Effect::none()
        })
    }

    #[test]
    fn scope_routes_to_child_state() {
        let reducer = parent();
        let mut state = State::default();
        reducer.reduce(&mut state, Action::Child(child::Action::Tick));
        assert_eq!(state.child.ticks, 1);
    }

    #[test]
    fn synchronous_delegate_is_handled_inline_without_a_store_round_trip() {
        let reducer = parent();
        let mut state = State::default();

        for _ in 0..3 {
            let effect = reducer.reduce(&mut state, Action::Child(child::Action::Tick));
            // Nothing is left for the store to dispatch: the delegate was
            // consumed in the same pass that produced it.
            assert!(effect.is_none());
        }

        assert_eq!(state.child.ticks, 3);
        assert_eq!(state.limit_hits, 1);
    }

    #[test]
    fn delegate_payload_reaches_the_parent() {
        let reducer = parent();
        let mut state = State::default();
        reducer.reduce(&mut state, Action::Child(child::Action::Key('x')));
        assert_eq!(state.keys, "x");
    }

    #[test]
    fn non_matching_actions_fall_through_to_the_parent() {
        let reducer = parent();
        let mut state = State::default();
        reducer.reduce(&mut state, Action::Local);
        assert_eq!(state.local, 1);
        assert_eq!(state.child.ticks, 0);
    }

    // ---- optional child state ----

    #[derive(PartialEq, Debug)]
    enum LoaderState {
        Loading,
        Loaded(child::State),
    }

    #[derive(Debug)]
    enum LoaderAction {
        Child(child::Action),
    }

    fn loader() -> impl Reducer<State = LoaderState, Action = LoaderAction> {
        Scope::optional(
            |s: &mut LoaderState| match s {
                LoaderState::Loaded(c) => Some(c),
                LoaderState::Loading => None,
            },
            case!(LoaderAction::Child),
            child::Feature,
        )
    }

    #[test]
    fn optional_scope_reduces_when_state_is_present() {
        let reducer = loader();
        let mut state = LoaderState::Loaded(child::State::default());
        reducer.reduce(&mut state, LoaderAction::Child(child::Action::Tick));
        assert_eq!(state, LoaderState::Loaded(child::State { ticks: 1 }));
    }

    #[test]
    fn optional_scope_drops_action_when_state_is_absent() {
        let reducer = loader();
        let mut state = LoaderState::Loading;
        // The pre-migration code panicked here.
        let effect = reducer.reduce(&mut state, LoaderAction::Child(child::Action::Tick));
        assert!(effect.is_none());
        assert_eq!(state, LoaderState::Loading);
    }
}
