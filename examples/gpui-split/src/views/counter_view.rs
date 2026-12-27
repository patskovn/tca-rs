use gpui::prelude::*;
use gpui::{Context, Window, div};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};
use tca::Store;

use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::view_store::ViewStore;
use crate::counter::{Action, State};

pub struct CounterView {
    store: ViewStore<State, Action>,
}

impl CounterView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            store: ViewStore::new(store, window, cx),
        }
    }
}

impl Render for CounterView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let state = self.store.state();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .child(
                div()
                    .named("count")
                    .text_3xl()
                    .child(state.count.to_string()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().named("decrement").child(
                            Button::new(here!())
                                .label("−")
                                .on_click(self.store.sending(Action::DecrementTapped)),
                        ),
                    )
                    .child(
                        div().named("increment").child(
                            Button::new(here!())
                                .primary()
                                .label("+")
                                .on_click(self.store.sending(Action::IncrementTapped)),
                        ),
                    )
                    .child(
                        div().named("reset").child(
                            Button::new(here!())
                                .label("Reset")
                                .on_click(self.store.sending(Action::ResetTapped)),
                        ),
                    ),
            )
    }
}
