use gpui::prelude::*;
use gpui::{Context, Window, div};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::scroll::ScrollableElement;
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};
use tca::Store;

use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::view_store::ViewStore;
use crate::todo_list::{Action, State, Todo};

/// The list, and the button that clears what is done from it.
pub struct TodoListView {
    store: ViewStore<State, Action>,
}

impl TodoListView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            store: ViewStore::new(store, window, cx),
        }
    }

    fn row(&self, todo: &Todo, cx: &Context<Self>) -> impl IntoElement + use<> {
        let id = todo.id;
        h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .child(
                Checkbox::new(here!(id))
                    .checked(todo.done)
                    .on_click(self.store.sending(Action::Toggled(id))),
            )
            .child(
                div()
                    .flex_1()
                    .when(todo.done, |title| {
                        title.line_through().text_color(cx.theme().muted_foreground)
                    })
                    .child(todo.title.clone()),
            )
            .child(
                Button::new(here!(id))
                    .ghost()
                    .xsmall()
                    .label("Remove")
                    .on_click(self.store.sending(Action::RemoveTapped(id))),
            )
    }
}

impl Render for TodoListView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.store.state();

        v_flex()
            .size_full()
            .gap_3()
            .child(
                v_flex()
                    .id(here!())
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .overflow_y_scrollbar()
                    .children(state.items.iter().map(|todo| self.row(todo, cx))),
            )
            .child(
                h_flex().justify_end().child(
                    div().named("clear-done").child(
                        Button::new(here!())
                            .xsmall()
                            .label("Clear done")
                            .disabled(state.done() == 0)
                            .on_click(self.store.sending(Action::ClearDoneTapped)),
                    ),
                ),
            )
    }
}
