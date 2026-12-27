use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, FontWeight, ListAlignment, ListOffset, ListState, Window, div, list, px,
};
use gpui_base::ScrollBounce;
use gpui_component::button::Button;
use gpui_component::scroll::Scrollbar;
use gpui_component::{ActiveTheme, h_flex, v_flex};
use tca::Store;

use super::here::here;
use super::named::Named;
use super::sending::Sending;
use super::view_store::ViewStore;
use crate::rows::{Action, COUNT, State};

/// A hundred thousand rows of differing heights, of which the ones that
/// are showing are made.
///
/// The list is GPUI's `list`. It is given a function that makes one row,
/// and a `ListState`, which this view keeps for it. Each frame it makes
/// the rows that are showing, and a little more above and below, and lays
/// them out as wide as it is: that is when the text is wrapped, and so
/// when a row's height is found. The height is kept in the `ListState`,
/// so a row that has been seen once is known from then on.
///
/// A row not yet seen has no height. Until it has, the list goes by a
/// guess for it (`ROW_HEIGHT_GUESS`), so how long the scrollbar is and
/// where it sits are a little out, and less so as more is seen.
///
/// The heights are the list's to keep and this view's to throw away: it
/// takes a row that is out of sight to be as tall as it was. Were the
/// rows to change, the `ListState` would have to be told (`splice`,
/// `remeasure_items`, `reset`). Here they never do: choosing a row
/// changes its colour and not its height.
pub struct RowsView {
    store: ViewStore<State, Action>,
    /// The heights the list has found, and how far it is scrolled. It is
    /// the view's: the feature has no use for it.
    list: ListState,
    /// The rows the list has asked for in this frame.
    asked: Option<Range<usize>>,
    /// The rows the line above the list says were made.
    made: Range<usize>,
}

/// How tall a row is taken to be before it has been laid out.
const ROW_HEIGHT_GUESS: f32 = 80.;

/// How far above and below what is showing rows are made, so that a row
/// scrolled to has its height already.
const MADE_BEYOND: f32 = 200.;

impl RowsView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            store: ViewStore::new(store, window, cx),
            list: ListState::new(COUNT, ListAlignment::Top, px(MADE_BEYOND))
                .with_uniform_item_height(px(ROW_HEIGHT_GUESS)),
            asked: None,
            made: 0..0,
        }
    }

    /// Makes the row the list asks for. It is called while the list is
    /// laid out, after `render` has returned.
    fn row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let _timed = crate::frames::row();
        // Once the frame is done with, the rows the list asked for in it
        // are what the line above the list should say: draw again if it
        // says otherwise.
        let asked = self.asked.get_or_insert(index..index + 1);
        asked.start = asked.start.min(index);
        asked.end = asked.end.max(index + 1);
        let view = cx.entity();
        cx.defer(move |cx| {
            view.update(cx, |view, cx| {
                if let Some(asked) = &view.asked
                    && view.made != *asked
                {
                    view.made = asked.clone();
                    cx.notify();
                }
            })
        });

        let state = self.store.state();
        let row = &state.items[index];
        let id = row.id;
        let chosen = *state.chosen == Some(id);

        v_flex()
            .id(here!(id))
            .debug_selector(move || format!("row-{id}"))
            .w_full()
            .pl_4()
            .pr_6()
            .py_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .when(chosen, |row| row.bg(cx.theme().accent))
            .hover(|row| row.bg(cx.theme().accent.opacity(0.5)))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(row.title.clone()),
            )
            .when(!row.body.is_empty(), |element| {
                element.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(row.body.clone()),
                )
            })
            .on_click(self.store.sending(Action::RowTapped(id)))
            .into_any_element()
    }

    fn jump(
        &self,
        to: usize,
        cx: &mut Context<Self>,
    ) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |view, _, _, cx| {
            view.list.scroll_to(ListOffset {
                item_ix: to,
                offset_in_item: px(0.),
            });
            cx.notify();
        })
    }
}

impl Render for RowsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The list asks afresh for the rows of each frame.
        self.asked = None;
        let chosen = match *self.store.state().chosen {
            Some(id) => format!("Row {} chosen", id + 1),
            None => "No row chosen".into(),
        };
        let made = format!(
            "Made rows {}–{}: {} of {COUNT}",
            self.made.start + 1,
            self.made.end,
            self.made.len(),
        );

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().named("made").child(made))
                    .child(
                        div()
                            .flex_1()
                            .text_color(cx.theme().muted_foreground)
                            .named("chosen")
                            .child(chosen),
                    )
                    .child(
                        div()
                            .named("to-top")
                            .child(Button::new(here!()).label("Top").on_click(self.jump(0, cx))),
                    )
                    .child(
                        div().named("to-middle").child(
                            Button::new(here!())
                                .label("Middle")
                                .on_click(self.jump(COUNT / 2, cx)),
                        ),
                    )
                    .child(
                        div().named("to-bottom").child(
                            Button::new(here!())
                                .label("Bottom")
                                .on_click(self.jump(COUNT - 1, cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        // The give at the top and the bottom, as on the
                        // page: the list scrolls, and this moves it when
                        // it is pulled past an end.
                        ScrollBounce::new(
                            here!(),
                            &self.list,
                            list(
                                self.list.clone(),
                                cx.processor(|view, index, _, cx| view.row(index, cx)),
                            )
                            .size_full(),
                        ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(Scrollbar::width())
                            .child(Scrollbar::vertical(&self.list)),
                    ),
            )
    }
}
