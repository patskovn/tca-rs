use std::sync::Arc;

/// Something actions can be sent into — a store, or a mapped view of one.
pub trait ActionSender: Send {
    type SendableAction;

    fn send(&self, action: Self::SendableAction);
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
