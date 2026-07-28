use std::sync::Arc;

use crate::action_sender::ActionSender;

pub type EventSender<T> = tokio::sync::mpsc::UnboundedSender<T>;

/// Owns the channel handle actions are queued onto.
///
/// Note that this holds only the *sender*; the receiver lives in `EngineData`.
/// An in-flight effect therefore keeps this alive without keeping the receiver
/// alive, which is why a failed send is reported rather than unwrapped.
pub struct EventSenderHolder<Action>
where
    Action: Send + 'static,
{
    event_sender: EventSender<Action>,
}

impl<Action> EventSenderHolder<Action>
where
    Action: Send + 'static,
{
    pub fn new(event_sender: EventSender<Action>) -> Self {
        Self { event_sender }
    }
}

impl<Action> ActionSender for Arc<EventSenderHolder<Action>>
where
    Action: Send,
{
    type SendableAction = Action;

    fn send(&self, action: Action) {
        // Previously an `.unwrap()`. The receiver can be gone while this sender
        // is still alive (see the type docs), so a failed send means a dropped
        // action, not a reason to abort the process.
        if self.event_sender.send(action).is_err() {
            log::warn!("store is no longer running; dropping action");
        }
    }
}
