use gpui::prelude::*;
use gpui::{App, Entity, Subscription, Window};
use gpui_component::input::{Input, InputEvent, InputState};

use super::bind_input::{BoundInput, TextBinding, bind_input};

/// A text field bound to a piece of text in the store, made where it is
/// drawn: the view that draws it holds nothing for it.
///
/// The window keeps the field, under the place in the code that asked for
/// it, for as long as it goes on being drawn. So a place asks for one
/// field: not one in a loop. And what it is given is taken the first time
/// it is drawn, and
/// passed over every time after: `text`, `placeholder` and `on_enter` are
/// not to change from one frame to the next.
///
/// A field that is not drawn for a frame is let go of. Its text is in the
/// store, and is shown again when it is next drawn. Where the cursor was
/// is not.
#[track_caller]
pub fn text_field(
    text: TextBinding,
    placeholder: &'static str,
    on_enter: impl Fn(&InputEvent, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Input {
    let kept = window.use_state(cx, |window, cx| {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let bound = bind_input(&input, text, window, cx);
        let enter_pressed = cx.subscribe_in(&input, window, move |_, _, event, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                on_enter(event, window, cx);
            }
        });
        Kept {
            input,
            _bound: bound,
            _enter_pressed: enter_pressed,
        }
    });
    Input::new(&kept.read(cx).input)
}

/// What the window keeps for one field.
struct Kept {
    input: Entity<InputState>,
    _bound: BoundInput,
    _enter_pressed: Subscription,
}
