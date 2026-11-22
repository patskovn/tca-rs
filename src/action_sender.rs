use std::marker::PhantomData;
use std::sync::Arc;

/// Something actions can be sent into — a store, or a mapped view of one.
pub trait ActionSender: Send {
    type SendableAction;

    fn send(&self, action: Self::SendableAction);
}

impl<T> ActionSender for Arc<T>
where
    T: ActionSender + Sync,
{
    type SendableAction = T::SendableAction;

    fn send(&self, action: Self::SendableAction) {
        T::send(self, action);
    }
}

/// A type-erased, cheaply cloneable [`ActionSender`].
///
/// Cloneable so an effect can fan its sender out to sub-tasks.
pub struct AnyActionSender<Action: Send + 'static> {
    value: Arc<dyn ActionSender<SendableAction = Action> + Sync>,
}

impl<Action: Send> AnyActionSender<Action> {
    pub fn new(value: Box<dyn ActionSender<SendableAction = Action> + Sync>) -> Self {
        Self {
            value: Arc::from(value),
        }
    }

    /// As [`new`](Self::new), for a sender whose type is known: one
    /// allocation rather than a box and then a copy of it.
    pub(crate) fn from_sender<S>(sender: S) -> Self
    where
        S: ActionSender<SendableAction = Action> + Sync + 'static,
    {
        Self {
            value: Arc::new(sender),
        }
    }

    /// A sender of `Child` actions, each sent on through `map`.
    pub(crate) fn mapped<Child, F>(self, map: F) -> AnyActionSender<Child>
    where
        Child: Send + 'static,
        F: Fn(Child) -> Action + Send + Sync + 'static,
    {
        AnyActionSender::from_sender(Mapped {
            parent: self,
            map,
            _child: PhantomData,
        })
    }

    /// Sends an action back into the store.
    ///
    /// Inherent, so effect bodies do not need to import [`ActionSender`] just
    /// to call the one method they use.
    pub fn send(&self, action: Action) {
        self.value.send(action)
    }
}

impl<Action: Send> Clone for AnyActionSender<Action> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
        }
    }
}

impl<Action: Send> ActionSender for AnyActionSender<Action> {
    type SendableAction = Action;

    fn send(&self, action: Action) {
        self.value.send(action)
    }
}

/// Sends `Child` actions into a sender of `Action`s.
struct Mapped<Child, Action: Send + 'static, F> {
    parent: AnyActionSender<Action>,
    map: F,
    _child: PhantomData<fn(Child)>,
}

impl<Child, Action, F> ActionSender for Mapped<Child, Action, F>
where
    Child: Send + 'static,
    Action: Send + 'static,
    F: Fn(Child) -> Action + Send + Sync + 'static,
{
    type SendableAction = Child;

    fn send(&self, action: Child) {
        self.parent.send((self.map)(action));
    }
}
