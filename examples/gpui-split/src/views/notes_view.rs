use gpui::prelude::*;
use gpui::{Context, Window, div};
use gpui_component::button::Button;
use gpui_component::{ActiveTheme, Disableable, h_flex, v_flex};
use tca::{Store, case, path};

use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::text_field::text_field;
use super::view_store::ViewStore;
use crate::notes::{Action, State};

/// A note, how long it is, and a button that empties it.
pub struct NotesView {
    store: ViewStore<State, Action>,
}

impl NotesView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            store: ViewStore::new(store, window, cx),
        }
    }
}

impl Render for NotesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let note = text_field(
            self.store
                .scope_at(path!(State.text), case!(Action::TextTyped)),
            "A note",
            |_, _, _| {},
            window,
            cx,
        );
        let state = self.store.state();

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .child(div().named("note").child(note))
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_color(cx.theme().muted_foreground)
                            .named("characters")
                            .child(format!("{} characters", state.characters())),
                    )
                    .child(
                        div().named("clear-note").child(
                            Button::new(here!())
                                .label("Clear")
                                .disabled(state.text.is_empty())
                                .on_click(self.store.sending(Action::ClearTapped)),
                        ),
                    ),
            )
    }
}
