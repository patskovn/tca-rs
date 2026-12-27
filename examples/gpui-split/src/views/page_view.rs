use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, Window, div};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{ActiveTheme, Disableable, h_flex, v_flex};
use tca::Store;

use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::view_store::ViewStore;
use crate::page::{Action, BUTTONS, State};

/// A page of labels and buttons, longer than the window, that scrolls.
///
/// It is an ordinary element told to scroll, not a list: everything on the page is made and laid out in every frame,
/// whether it is in sight or not. That is the way for a page of a few
/// dozen things. A list is for what would be too many to make.
///
/// What it is told is gpui-component's `overflow_y_scrollbar`, in place of
/// GPUI's `overflow_y_scroll`. It adds the scrollbar, and on a Mac the
/// give at the top and the bottom: pulled past its end the page comes a
/// little way and springs back. GPUI draws its own scrolling, so that is
/// not the system's doing but a likeness of it. How far the page is
/// scrolled is kept by the window, under the element's id.
pub struct PageView {
    store: ViewStore<State, Action>,
}

/// What the labels say, in the order they are on the page.
const LABELS: [&str; 15] = [
    "A store holds the state of the application.",
    "A view sends an action when something is done to it: a button pressed, a letter typed.",
    "The reducer is given the state and the action, and changes the state.",
    "It is the one place the state is changed.",
    "What takes time is an effect: the reducer returns it, and it is run elsewhere. When it is done it sends an action of its own.",
    "A view reads the state when it is drawn.",
    "What it read is noted, field by field.",
    "When a reducer writes to one of those fields, the view is drawn again. A view that read none of them is left alone.",
    "A feature has a state, its actions and a reducer.",
    "A feature can hold another: the child's state is a field of the parent's, and the child's actions are a case of the parent's.",
    "A child's view is given a store scoped to the child.",
    "It can read no more than the child's state, and send no more than the child's actions.",
    "Tests send actions and say what the state should be afterwards.",
    "They need no window.",
    "This is the last label on the page. The buttons above it are counted, and the counts are at the top.",
];

impl PageView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            store: ViewStore::new(store, window, cx),
        }
    }

    fn label(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        div()
            // Every third is a heading, so the page is not all of a size.
            .when(index.is_multiple_of(3), |label| {
                label.text_lg().font_weight(FontWeight::SEMIBOLD)
            })
            .when(index % 3 == 2, |label| {
                label.text_sm().text_color(cx.theme().muted_foreground)
            })
            .child(LABELS[index])
            .into_any_element()
    }

    fn button(&self, button: usize, presses: u32) -> AnyElement {
        const NAMES: [&str; BUTTONS] = ["button-1", "button-2", "button-3", "button-4", "button-5"];
        h_flex()
            .gap_3()
            .items_center()
            .child(
                div().named(NAMES[button]).child(
                    // One place makes all five, so it says which.
                    Button::new(here!(button))
                        .label(format!("Button {}", button + 1))
                        .when(button.is_multiple_of(2), |button| button.primary())
                        .on_click(self.store.sending(Action::ButtonTapped(button))),
                ),
            )
            .child(format!("pressed {presses} times"))
            .into_any_element()
    }
}

impl Render for PageView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.store.state();
        let total: u32 = state.presses.iter().sum();
        let last = match *state.last {
            Some(button) => format!("{total} presses, the last on button {}", button + 1),
            None => "No button pressed".into(),
        };

        // Three labels, then a button, five times over.
        let mut content = Vec::with_capacity(LABELS.len() + BUTTONS);
        for (index, _) in LABELS.iter().enumerate() {
            content.push(self.label(index, cx));
            if index % 3 == 2 {
                let button = index / 3;
                content.push(self.button(button, state.presses[button]));
            }
        }

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().flex_1().named("presses").child(last))
                    .child(
                        div().named("reset-presses").child(
                            Button::new(here!())
                                .label("Reset")
                                .disabled(total == 0)
                                .on_click(self.store.sending(Action::ResetTapped)),
                        ),
                    ),
            )
            .child(
                div().flex_1().min_h_0().child(
                    v_flex()
                        .size_full()
                        .pl_4()
                        .pr_6()
                        .py_4()
                        .gap_4()
                        .children(content)
                        .overflow_y_scrollbar()
                        .id(here!()),
                ),
            )
    }
}
