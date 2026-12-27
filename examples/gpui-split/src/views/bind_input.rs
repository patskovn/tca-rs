use gpui::{Context, Entity, Subscription, Task, Window};
use gpui_component::input::{InputEvent, InputState};
use tca::Store;

/// A piece of text in the store that a field shows and changes: a store
/// whose state is the text, and whose action is the text it is to become.
///
/// ```rust ignore
/// store.scope_at(path!(State.draft), case!(Action::DraftTyped))
/// ```
pub type TextBinding = Store<String, String>;

/// What keeps a field and its text in the store the same. Dropped with the
/// view, which ends it.
pub struct BoundInput {
    _to_store: Subscription,
    _to_field: Task<()>,
}

/// Keeps `input` and `text` the same, both ways.
///
/// What is typed is sent to the store. What a reducer makes of the text is
/// shown in the field: it has the last word, so it may empty the field, or
/// refuse what was typed.
///
/// Neither way is the text copied when the two already agree. That is all
/// the keeping in step there is, and it is enough because `send`, here on
/// the main thread, has reduced by the time it returns: the store is never
/// behind the field.
pub fn bind_input<V: 'static>(
    input: &Entity<InputState>,
    text: TextBinding,
    window: &mut Window,
    cx: &mut Context<V>,
) -> BoundInput {
    let to_store = {
        let text = text.clone();
        cx.subscribe_in(input, window, move |_, input, event, _, cx| {
            if let InputEvent::Change = event {
                let typed = input.read(cx).value().to_string();
                let differs = *text.state() != typed;
                if differs {
                    text.send(typed);
                }
            }
        })
    };

    // Woken when the text is written, and by nothing else in the store.
    let reader = text.reader();
    let mut changes = reader.changes();
    let input = input.downgrade();
    let to_field = cx.spawn_in(window, async move |_, cx| {
        loop {
            // Reading it is what says to be woken for it.
            let text = reader.state().clone();
            let shown = input.update_in(cx, |input, window, cx| {
                if input.value().as_ref() != text {
                    input.set_value(text, window, cx);
                }
            });
            // The field or its window is gone.
            if shown.is_err() {
                return;
            }
            // The store has stopped.
            if changes.changed().await.is_err() {
                return;
            }
        }
    });

    BoundInput {
        _to_store: to_store,
        _to_field: to_field,
    }
}
