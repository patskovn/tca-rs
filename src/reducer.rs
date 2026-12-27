use crate::Effect;

/// Describes how to evolve the current state of an application to the next
/// state given an action, and what [`Effect`]s the store should run afterwards.
///
/// Reducers are values, not just types: they can hold dependencies, and they
/// can be composed with [`Scope`](crate::Scope), [`ReducerExt::then`] and
/// [`ReducerExt::or_else`].
///
/// ```rust
/// # use tca::{Effect, Reducer};
/// #[derive(Default, Clone, PartialEq, Debug)]
/// struct State { count: i32 }
///
/// #[derive(Debug)]
/// enum Action { Increment }
///
/// struct Feature;
///
/// impl Reducer for Feature {
///     type State = State;
///     type Action = Action;
///
///     fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
///         match action {
///             Action::Increment => {
///                 state.count += 1;
///                 Effect::none()
///             }
///         }
///     }
/// }
/// ```
pub trait Reducer {
    type State;
    type Action: Send + 'static;

    /// Handles an action this reducer owns.
    fn reduce(&self, state: &mut Self::State, action: Self::Action) -> Effect<Self::Action>;

    /// Attempts to handle an action, returning `Err(action)` to hand it back
    /// so the next reducer in a [`ReducerExt::then`] chain can claim it.
    ///
    /// Defaults to claiming every action, which is right for leaf features that
    /// match their action type exhaustively. Routing combinators override it.
    ///
    /// Rust ownership is why composition routes rather than broadcasts: an
    /// owned action cannot be handed to two reducers, so `.then()` is
    /// first-match-wins rather than run-them-all.
    fn try_reduce(
        &self,
        state: &mut Self::State,
        action: Self::Action,
    ) -> Result<Effect<Self::Action>, Self::Action> {
        Ok(self.reduce(state, action))
    }
}

/// A reducer can be used through a reference, a `Box` or an `Arc`.
///
/// This is what lets a parent keep its children and lend them to
/// [`Scope`](crate::Scope) for each action, rather than build them anew:
///
/// ```rust ignore
/// Scope::new(|s: &mut State| &mut s.child, case!(Action::Child), &self.child)
/// ```
macro_rules! forward_reducer {
    ($($pointer:ty),+) => {$(
        impl<R: Reducer + ?Sized> Reducer for $pointer {
            type State = R::State;
            type Action = R::Action;

            fn reduce(&self, state: &mut Self::State, action: Self::Action) -> Effect<Self::Action> {
                R::reduce(self, state, action)
            }

            fn try_reduce(
                &self,
                state: &mut Self::State,
                action: Self::Action,
            ) -> Result<Effect<Self::Action>, Self::Action> {
                R::try_reduce(self, state, action)
            }
        }
    )+};
}

forward_reducer!(&R, Box<R>, std::sync::Arc<R>);

/// Composition combinators, blanket-implemented for every [`Reducer`].
pub trait ReducerExt: Reducer + Sized {
    /// Runs `self` first; if it declines the action, hands it to `next`.
    fn then<R>(self, next: R) -> Combine<Self, R>
    where
        R: Reducer<State = Self::State, Action = Self::Action>,
    {
        Combine {
            first: self,
            second: next,
        }
    }

    /// Handles whatever `self` declines with a closure, so a feature's local
    /// logic does not need its own `Reducer` type.
    ///
    /// This is the usual tail of a scope chain:
    ///
    /// ```rust ignore
    /// Scope::new(|s| &mut s.child, case!(Action::Child), child::Feature)
    ///     .or_else(|state, action| match action {
    ///         // only the parent's own actions reach here
    ///     })
    ///     .reduce(state, action)
    /// ```
    fn or_else<F>(self, handler: F) -> Combine<Self, ReducerFn<Self::State, Self::Action, F>>
    where
        F: Fn(&mut Self::State, Self::Action) -> Effect<Self::Action>,
    {
        self.then(reducer_fn(handler))
    }
}

impl<T: Reducer> ReducerExt for T {}

/// Runs two reducers in sequence, routing each action to the first one that
/// claims it. See [`ReducerExt::then`].
pub struct Combine<A, B> {
    first: A,
    second: B,
}

impl<A, B> Reducer for Combine<A, B>
where
    A: Reducer,
    B: Reducer<State = A::State, Action = A::Action>,
{
    type State = A::State;
    type Action = A::Action;

    fn reduce(&self, state: &mut Self::State, action: Self::Action) -> Effect<Self::Action> {
        match self.try_reduce(state, action) {
            Ok(effect) => effect,
            Err(_unhandled) => {
                log::debug!("action claimed by no reducer in chain; dropping");
                Effect::none()
            }
        }
    }

    fn try_reduce(
        &self,
        state: &mut Self::State,
        action: Self::Action,
    ) -> Result<Effect<Self::Action>, Self::Action> {
        match self.first.try_reduce(state, action) {
            Ok(effect) => Ok(effect),
            Err(action) => self.second.try_reduce(state, action),
        }
    }
}

/// A [`Reducer`] built from a plain closure. See [`reducer_fn`].
pub struct ReducerFn<State, Action, F> {
    handler: F,
    _phantom: std::marker::PhantomData<fn(&mut State, Action)>,
}

/// Wraps a closure as a [`Reducer`], so local logic does not need its own type.
pub fn reducer_fn<State, Action, F>(handler: F) -> ReducerFn<State, Action, F>
where
    Action: Send + 'static,
    F: Fn(&mut State, Action) -> Effect<Action>,
{
    ReducerFn {
        handler,
        _phantom: std::marker::PhantomData,
    }
}

impl<State, Action, F> Reducer for ReducerFn<State, Action, F>
where
    Action: Send + 'static,
    F: Fn(&mut State, Action) -> Effect<Action>,
{
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        (self.handler)(state, action)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Default, PartialEq, Debug)]
    struct State {
        a: i32,
        b: i32,
    }

    #[derive(Debug)]
    enum Action {
        A,
        B,
    }

    struct OnlyA;
    impl Reducer for OnlyA {
        type State = State;
        type Action = Action;

        fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
            self.try_reduce(state, action)
                .unwrap_or_else(|_| Effect::none())
        }

        fn try_reduce(&self, state: &mut State, action: Action) -> Result<Effect<Action>, Action> {
            match action {
                Action::A => {
                    state.a += 1;
                    Ok(Effect::none())
                }
                other => Err(other),
            }
        }
    }

    #[test]
    fn then_routes_declined_actions_onward() {
        let reducer = OnlyA.or_else(|state: &mut State, action| {
            match action {
                Action::B => state.b += 1,
                Action::A => unreachable!("claimed by OnlyA"),
            }
            Effect::none()
        });

        let mut state = State::default();
        reducer.reduce(&mut state, Action::A);
        reducer.reduce(&mut state, Action::B);

        assert_eq!(state, State { a: 1, b: 1 });
    }

    /// A reducer lent out reduces as itself, and still hands back what it
    /// does not claim so the next in the chain can have it.
    #[test]
    fn a_borrowed_reducer_reduces_and_routes_like_the_one_it_borrows() {
        let owned = OnlyA;
        let shared = std::sync::Arc::new(OnlyA);
        let boxed: Box<dyn Reducer<State = State, Action = Action>> = Box::new(OnlyA);

        let reducer =
            (&owned)
                .then(shared.clone())
                .then(boxed)
                .or_else(|state: &mut State, action| {
                    match action {
                        Action::B => state.b += 1,
                        Action::A => unreachable!("claimed by the first OnlyA"),
                    }
                    Effect::none()
                });

        let mut state = State::default();
        reducer.reduce(&mut state, Action::A);
        reducer.reduce(&mut state, Action::B);

        assert_eq!(state, State { a: 1, b: 1 });
    }

    #[test]
    fn unclaimed_action_is_dropped_not_panicked() {
        let reducer = OnlyA.then(OnlyA);
        let mut state = State::default();
        // Nothing in the chain claims `B`; this must not panic.
        reducer.reduce(&mut state, Action::B);
        assert_eq!(state, State::default());
    }
}
