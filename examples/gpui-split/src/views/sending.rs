use gpui::{App, Window};
use tca::Store;

/// Makes the handler a control wants out of the action it should send.
///
/// A handler is kept by GPUI and called later, when the click comes, so it
/// cannot borrow the view: it has to own what it uses. This gives it a
/// handle on the store and the action, and nothing else. A handler made
/// this way can send, and cannot touch the view.
///
/// ```rust ignore
/// Button::new(here!()).on_click(self.store.sending(Action::AddTapped))
/// ```
pub trait Sending<Action> {
    /// A handler that sends `action` each time it is called, whatever the
    /// event: a button's click, a checkbox's new value.
    fn sending<Event>(&self, action: Action) -> impl Fn(&Event, &mut Window, &mut App) + 'static;
}

impl<State, Action> Sending<Action> for Store<State, Action>
where
    State: Send + Sync + 'static,
    // Cloned for each call: a button can be pressed more than once.
    Action: Clone + Send + 'static,
{
    fn sending<Event>(&self, action: Action) -> impl Fn(&Event, &mut Window, &mut App) + 'static {
        let store = self.clone();
        move |_, _, _| store.send(action.clone())
    }
}
