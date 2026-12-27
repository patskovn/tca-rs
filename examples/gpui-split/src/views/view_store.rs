use std::ops::Deref;

use gpui::{Context, Task, Window};
use tca::{Reader, Reading, Store};

/// A store, as a view holds one: the view is drawn again when what it read
/// of the state has changed.
///
/// What it read is whatever `render` read through [`state`](Self::state),
/// of the state's `Tracked` values: nothing says what the view depends on.
/// So a view is not drawn again for a change to what it does not show, and
/// one that is not being drawn is not woken at all.
///
/// It is the store and the task that watches it, kept together so that
/// they are dropped together: the watching stops when the view goes. For
/// the rest it is used as the store it wraps (`send`, `sending`,
/// `scope_at`).
pub struct ViewStore<State, Action>
where
    State: Send + Sync + 'static,
    Action: Send + 'static,
{
    reader: Reader<State, Action>,
    _state_changed: Task<()>,
}

impl<State, Action> ViewStore<State, Action>
where
    State: Send + Sync + 'static,
    Action: Send + 'static,
{
    pub fn new<V: 'static>(
        store: Store<State, Action>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let reader = store.reader();
        let mut changes = reader.changes();

        let state_changed = cx.spawn_in(window, async move |view, cx| {
            while changes.changed().await.is_ok() {
                let drawn = view.update_in(cx, |_, _, cx| cx.notify());
                // The view or its window is gone.
                if drawn.is_err() {
                    return;
                }
            }
            // The store has stopped.
        });

        Self {
            reader,
            _state_changed: state_changed,
        }
    }

    /// The state, to draw from. What is read of it is what the view is
    /// drawn again for.
    pub fn state(&self) -> Reading<'_, State> {
        self.reader.state()
    }
}

impl<State, Action> Deref for ViewStore<State, Action>
where
    State: Send + Sync + 'static,
    Action: Send + 'static,
{
    type Target = Store<State, Action>;

    fn deref(&self) -> &Self::Target {
        self.reader.store()
    }
}
