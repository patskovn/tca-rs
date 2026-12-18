use crate::case_path::CasePath;
use crate::effect::EffectValue;
use crate::{Effect, Reducer};

/// How to reach one element's state from the parent's, given its id.
///
/// A `fn` pointer for the reason [`Scope`](crate::Scope)'s projections are:
/// a closure coerces to it with the lifetimes the reducer needs.
type ToElement<ParentState, Id, ChildState> =
    for<'a> fn(&'a mut ParentState, &Id) -> Option<&'a mut ChildState>;

/// Embeds a child [`Reducer`] once for every element of a collection.
///
/// Where [`Scope`](crate::Scope) runs a child on one field of the parent's
/// state, `ForEach` runs it on whichever element an action names. The action
/// carries the element's id next to the child's action, and the first
/// argument finds the element with that id:
///
/// ```rust
/// # use std::collections::HashMap;
/// # use tca::{case, Effect, ForEach, Reducer, ReducerExt};
/// # #[derive(Default, Clone, PartialEq, Debug)]
/// # struct Row { done: bool }
/// # #[derive(Debug, PartialEq)]
/// # enum RowAction { Toggle }
/// # struct RowFeature;
/// # impl Reducer for RowFeature {
/// #     type State = Row;
/// #     type Action = RowAction;
/// #     fn reduce(&self, row: &mut Row, _: RowAction) -> Effect<RowAction> {
/// #         row.done = !row.done;
/// #         Effect::none()
/// #     }
/// # }
/// #[derive(Default)]
/// struct State {
///     rows: HashMap<u32, Row>,
/// }
///
/// enum Action {
///     Row(u32, RowAction),
///     Add(u32),
/// }
///
/// struct Feature;
/// impl Reducer for Feature {
///     type State = State;
///     type Action = Action;
///
///     fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
///         ForEach::new(
///             |state: &mut State, id: &u32| state.rows.get_mut(id),
///             case!(Action::Row(id, action)),
///             RowFeature,
///         )
///         .or_else(|state: &mut State, action| match action {
///             Action::Add(id) => {
///                 state.rows.insert(id, Row::default());
///                 Effect::none()
///             }
///             Action::Row(..) => unreachable!("claimed by the rows"),
///         })
///         .reduce(state, action)
///     }
/// }
/// # let mut state = State::default();
/// # Feature.reduce(&mut state, Action::Add(1));
/// # Feature.reduce(&mut state, Action::Row(1, RowAction::Toggle));
/// # assert!(state.rows[&1].done);
/// ```
///
/// The collection can be anything the lookup can search: a map, a `Vec`
/// scanned for the id, a slab indexed by it. The lookup runs once for each
/// action, so for a long list it should not be a scan.
///
/// # Effects
///
/// Whatever the child's effects send comes back as the same element's
/// actions: the id is kept and put back on each.
///
/// An action for an element that is not there is logged and dropped. That is
/// normal: it means an effect was still in flight when its element was
/// removed.
///
/// # Cancellation ids
///
/// Every element runs the same child, so a cancellation id the child uses is
/// shared by all of them: `Effect::cancel(LoadId)` in one row cancels the
/// load of every row. Put the element's own id into the ids it tags effects
/// with — `LoadId(row.id)` — to keep them apart. Tagged that way, the parent
/// can also end an element's effects when it removes the element.
///
/// # The view's side
///
/// [`Store::scope`](crate::Store::scope) takes closures, so a store for one
/// element is derived by capturing its id:
///
/// ```rust ignore
/// store.scope_if_some(
///     move |state| state.rows.get(&id),
///     move |action| Action::Row(id, action),
///     |row| draw_row(frame, row),
/// );
/// ```
pub struct ForEach<ParentState, ParentAction, Id, R: Reducer> {
    to_element: ToElement<ParentState, Id, R::State>,
    case: CasePath<ParentAction, (Id, R::Action)>,
    child: R,
}

impl<ParentState, ParentAction, Id, R> ForEach<ParentState, ParentAction, Id, R>
where
    R: Reducer,
    ParentAction: Send + 'static,
    Id: Clone + Send + Sync + 'static,
{
    /// Runs `child` on the element `to_element` finds for the id each action
    /// carries. Build `case` with [`case!`](crate::case), naming the fields:
    /// `case!(Action::Row(id, action))`.
    pub fn new(
        to_element: for<'a> fn(&'a mut ParentState, &Id) -> Option<&'a mut R::State>,
        case: CasePath<ParentAction, (Id, R::Action)>,
        child: R,
    ) -> Self {
        Self {
            to_element,
            case,
            child,
        }
    }

    /// Intercepts the elements' delegate actions, letting the parent react
    /// to them without any element ever seeing them. The handler is told
    /// which element the delegate came from.
    ///
    /// As with [`Scope::on_delegate`](crate::Scope::on_delegate), a delegate
    /// an element emits synchronously is handled inline, without a round
    /// trip through the store. That is where a row asks to be removed:
    ///
    /// ```rust ignore
    /// ForEach::new(to_row, case!(Action::Row(id, action)), row::Feature)
    ///     .on_delegate(case!(row::Action::Delegated), |state: &mut State, id, delegated| {
    ///         match delegated {
    ///             row::Delegated::Deleted => {
    ///                 state.rows.remove(&id);
    ///                 Effect::cancel(row::LoadId(id))
    ///             }
    ///         }
    ///     })
    /// ```
    pub fn on_delegate<D, H>(
        self,
        delegate: CasePath<R::Action, D>,
        handler: H,
    ) -> ForEachWithDelegate<ParentState, ParentAction, Id, R, D, H>
    where
        H: Fn(&mut ParentState, Id, D) -> Effect<ParentAction>,
    {
        ForEachWithDelegate {
            inner: self,
            delegate,
            handler,
        }
    }

    fn reduce_element(
        &self,
        state: &mut ParentState,
        id: &Id,
        action: R::Action,
    ) -> Effect<R::Action> {
        match (self.to_element)(state, id) {
            Some(element) => self.child.reduce(element, action),
            None => {
                log::warn!(
                    "{}: action received for an element that is not there; dropping",
                    std::any::type_name::<R>()
                );
                Effect::none()
            }
        }
    }

    /// Lifts an element's effect into the parent's actions, each marked as
    /// coming from the element with this id.
    fn embed(&self, id: Id, effect: Effect<R::Action>) -> Effect<ParentAction> {
        if effect.is_none() {
            return Effect::none();
        }
        let embed = self.case.embed_fn();
        effect.map(move |action| embed((id.clone(), action)))
    }
}

impl<ParentState, ParentAction, Id, R> Reducer for ForEach<ParentState, ParentAction, Id, R>
where
    R: Reducer,
    ParentAction: Send + 'static,
    Id: Clone + Send + Sync + 'static,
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
        let (id, action) = self.case.extract(action)?;
        let effect = self.reduce_element(state, &id, action);
        Ok(self.embed(id, effect))
    }
}

/// A [`ForEach`] that also intercepts its elements' delegate actions.
/// See [`ForEach::on_delegate`].
pub struct ForEachWithDelegate<ParentState, ParentAction, Id, R: Reducer, D, H> {
    inner: ForEach<ParentState, ParentAction, Id, R>,
    delegate: CasePath<R::Action, D>,
    handler: H,
}

impl<ParentState, ParentAction, Id, R, D, H> Reducer
    for ForEachWithDelegate<ParentState, ParentAction, Id, R, D, H>
where
    R: Reducer,
    ParentAction: Send + 'static,
    Id: Clone + Send + Sync + 'static,
    H: Fn(&mut ParentState, Id, D) -> Effect<ParentAction>,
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
        let (id, action) = self.inner.case.extract(action)?;

        // A delegate arriving as an inbound action: the parent owns it.
        let action = match self.delegate.extract(action) {
            Ok(delegated) => return Ok((self.handler)(state, id, delegated)),
            Err(action) => action,
        };

        let effect = self.inner.reduce_element(state, &id, action);

        // A delegate the element emitted synchronously: handled in this same
        // pass. One sent from an async effect takes the long way round, and
        // arrives as an inbound action above.
        let effect = match effect {
            Effect {
                value: EffectValue::Send(emitted),
                tags: None,
            } => {
                return Ok(match self.delegate.extract(emitted) {
                    Ok(delegated) => (self.handler)(state, id, delegated),
                    Err(other) => Effect::send(self.inner.case.embed((id, other))),
                });
            }
            // Anything else, a tagged send included, goes the long way.
            effect => effect,
        };

        Ok(self.inner.embed(id, effect))
    }
}

#[cfg(test)]
mod test {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{ReducerExt, TestStore, case};

    #[derive(Default, Clone, PartialEq, Debug)]
    struct Row {
        count: i32,
        loaded: bool,
    }

    #[derive(Debug, PartialEq)]
    enum RowAction {
        Increment,
        Load,
        Loaded,
        DeleteTapped,
        Delegated(Delegated),
    }

    #[derive(Debug, PartialEq)]
    enum Delegated {
        Deleted,
    }

    struct RowFeature;
    impl Reducer for RowFeature {
        type State = Row;
        type Action = RowAction;

        fn reduce(&self, row: &mut Row, action: RowAction) -> Effect<RowAction> {
            match action {
                RowAction::Increment => {
                    row.count += 1;
                    Effect::none()
                }
                RowAction::Load => Effect::run(|send| async move {
                    send.send(RowAction::Loaded);
                }),
                RowAction::Loaded => {
                    row.loaded = true;
                    Effect::none()
                }
                RowAction::DeleteTapped => Effect::send(RowAction::Delegated(Delegated::Deleted)),
                RowAction::Delegated(_) => Effect::none(),
            }
        }
    }

    #[derive(Default, Clone, PartialEq, Debug)]
    struct State {
        rows: BTreeMap<&'static str, Row>,
        total: i32,
    }

    #[derive(Debug, PartialEq)]
    enum Action {
        Row(&'static str, RowAction),
        Reset,
    }

    fn rows(ids: &[&'static str]) -> State {
        State {
            rows: ids.iter().map(|id| (*id, Row::default())).collect(),
            total: 0,
        }
    }

    fn feature() -> impl Reducer<State = State, Action = Action> {
        ForEach::new(
            |state: &mut State, id: &&'static str| state.rows.get_mut(id),
            case!(Action::Row(id, action)),
            RowFeature,
        )
        .or_else(|state: &mut State, action| match action {
            Action::Reset => {
                state.total = 0;
                Effect::none()
            }
            Action::Row(..) => unreachable!("claimed by the rows"),
        })
    }

    #[test]
    fn an_action_reaches_the_element_it_names_and_no_other() {
        let mut store = TestStore::new(feature(), rows(&["a", "b"]));

        store.send(Action::Row("b", RowAction::Increment), |state| {
            state.rows.get_mut("b").unwrap().count = 1;
        });
        store.finish();
    }

    #[test]
    fn what_an_element_sends_comes_back_as_its_own_action() {
        let mut store = TestStore::new(feature(), rows(&["a", "b"]));

        store.send(Action::Row("b", RowAction::Load), |_| {});
        store.receive(Action::Row("b", RowAction::Loaded), |state| {
            state.rows.get_mut("b").unwrap().loaded = true;
        });
        store.finish();
    }

    #[test]
    fn the_parents_own_actions_are_handed_on() {
        let mut state = rows(&["a"]);
        state.total = 5;
        let mut store = TestStore::new(feature(), state);

        store.send(Action::Reset, |state| state.total = 0);
        store.finish();
    }

    /// Not a bug in the reducer: an effect was in flight when its element
    /// was removed.
    #[test]
    fn an_action_for_an_element_that_is_gone_is_dropped() {
        let mut store = TestStore::new(feature(), rows(&["a"]));

        store.send(Action::Row("gone", RowAction::Increment), |_| {});
        store.finish();
    }

    fn deleting() -> impl Reducer<State = State, Action = Action> {
        ForEach::new(
            |state: &mut State, id: &&'static str| state.rows.get_mut(id),
            case!(Action::Row(id, action)),
            RowFeature,
        )
        .on_delegate(
            case!(RowAction::Delegated),
            |state: &mut State, id, delegated| match delegated {
                Delegated::Deleted => {
                    state.rows.remove(id);
                    Effect::none()
                }
            },
        )
    }

    /// One pass: the element asks, and the parent has removed it, before
    /// `send` returns. Nothing is left to receive.
    #[test]
    fn a_delegate_an_element_emits_is_handled_inline_with_its_id() {
        let mut store = TestStore::new(deleting(), rows(&["a", "b"]));

        store.send(Action::Row("a", RowAction::DeleteTapped), |state| {
            state.rows.remove("a");
        });
        store.finish();
    }

    #[test]
    fn a_delegate_arriving_as_an_action_goes_to_the_parent() {
        let mut store = TestStore::new(deleting(), rows(&["a", "b"]));

        store.send(
            Action::Row("b", RowAction::Delegated(Delegated::Deleted)),
            |state| {
                state.rows.remove("b");
            },
        );
        store.finish();
    }

    #[test]
    fn with_a_delegate_other_actions_still_reach_their_element() {
        let mut store = TestStore::new(deleting(), rows(&["a"]));

        store.send(Action::Row("a", RowAction::Increment), |state| {
            state.rows.get_mut("a").unwrap().count = 1;
        });
        store.send(Action::Row("a", RowAction::Load), |_| {});
        store.receive(Action::Row("a", RowAction::Loaded), |state| {
            state.rows.get_mut("a").unwrap().loaded = true;
        });
        store.finish();
    }

    #[test]
    fn declines_what_is_not_an_elements_action() {
        let mut state = rows(&["a"]);
        assert_eq!(
            deleting().try_reduce(&mut state, Action::Reset).err(),
            Some(Action::Reset)
        );
    }

    /// Ids that are not `Copy` are cloned onto each action an effect sends.
    #[test]
    fn ids_need_only_be_clone() {
        #[derive(Debug, PartialEq)]
        enum Named {
            Row(String, RowAction),
        }
        let reducer = ForEach::new(
            |rows: &mut BTreeMap<String, Row>, id: &String| rows.get_mut(id),
            case!(Named::Row(id, action)),
            RowFeature,
        );
        let mut store = TestStore::new(
            reducer,
            BTreeMap::from([(String::from("a"), Row::default())]),
        );

        store.send(Named::Row("a".into(), RowAction::Load), |_| {});
        store.receive(Named::Row("a".into(), RowAction::Loaded), |rows| {
            rows.get_mut("a").unwrap().loaded = true;
        });
        store.finish();
    }
}
