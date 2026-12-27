use gpui::prelude::*;
use gpui::{Context, Entity, Window, div};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};
use tca::{Store, case, path};

use super::TodoListView;
use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::text_field::text_field;
use crate::todos::{Action, State};

/// The field and its button, above the list.
///
/// It draws nothing of the state itself: the field shows the draft, which
/// it is bound to, and the list is a view of its own, with a store of its
/// own.
pub struct TodosView {
    store: Store<State, Action>,
    list: Entity<TodoListView>,
}

impl TodosView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let list = {
            let store = store.scope_at(path!(State.list), case!(Action::List));
            cx.new(|cx| TodoListView::new(store, window, cx))
        };

        Self { store, list }
    }
}

impl Render for TodosView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The field and `state.draft` are kept the same, both ways.
        let draft = text_field(
            self.store
                .scope_at(path!(State.draft), case!(Action::DraftTyped)),
            "Something to do",
            self.store.sending(Action::AddTapped),
            window,
            cx,
        );

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().named("draft").child(draft))
                    .child(
                        div().named("add").child(
                            Button::new(here!())
                                .primary()
                                .label("Add")
                                .on_click(self.store.sending(Action::AddTapped)),
                        ),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.list.clone()))
    }
}
