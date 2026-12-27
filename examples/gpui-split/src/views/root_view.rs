use gpui::prelude::*;
use gpui::{Context, Entity, Window, div};
use gpui_component::tab::TabBar;
use gpui_component::{ActiveTheme, v_flex};
use tca::{Store, case, path};

use super::here::here;
use super::view_store::ViewStore;
use super::{AppView, NotesView, PageView, RowsView};
use crate::root::{Action, State, Tab};

/// The window: a bar of tabs, and beneath it the one that is showing.
///
/// Each tab's view is made once and kept, showing or not, so what a view
/// holds itself is still there when its tab is come back to. What the
/// window holds for a view (a text field made where it is drawn) is let
/// go of while the tab is away.
pub struct RootView {
    /// The tab that is showing, and nothing else of the state.
    tab: ViewStore<Tab, Tab>,
    split: Entity<AppView>,
    notes: Entity<NotesView>,
    rows: Entity<RowsView>,
    page: Entity<PageView>,
}

impl RootView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let split = {
            let store = store.scope_at(path!(State.split), case!(Action::Split));
            cx.new(|cx| AppView::new(store, window, cx))
        };
        let notes = {
            let store = store.scope_at(path!(State.notes), case!(Action::Notes));
            cx.new(|cx| NotesView::new(store, window, cx))
        };
        let rows = {
            let store = store.scope_at(path!(State.rows), case!(Action::Rows));
            cx.new(|cx| RowsView::new(store, window, cx))
        };
        let page = {
            let store = store.scope_at(path!(State.page), case!(Action::Page));
            cx.new(|cx| PageView::new(store, window, cx))
        };
        let tab = store.scope_at(path!(State.tab), case!(Action::TabSelected));

        Self {
            tab: ViewStore::new(tab, window, cx),
            split,
            notes,
            rows,
            page,
        }
    }
}

impl Render for RootView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::frames::begun(cx);
        let showing = *self.tab.state();
        let choose = {
            let tab = (*self.tab).clone();
            move |index: &usize, _: &mut Window, _: &mut gpui::App| tab.send(Tab::ALL[*index])
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                TabBar::new(here!())
                    .selected_index(showing.index())
                    .children(Tab::ALL.map(Tab::title))
                    .on_click(choose),
            )
            .child(div().flex_1().min_h_0().child(match showing {
                Tab::Split => self.split.clone().into_any_element(),
                Tab::Notes => self.notes.clone().into_any_element(),
                Tab::Rows => self.rows.clone().into_any_element(),
                Tab::Page => self.page.clone().into_any_element(),
            }))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use crate::executor::Gpui;
    use crate::root::Feature;

    struct Opened<'a> {
        store: Store<State, Action>,
        window: &'a mut VisualTestContext,
    }

    fn open(cx: &mut TestAppContext) -> Opened<'_> {
        cx.update(gpui_component::init);
        let store =
            cx.update(|cx| Store::new_with_executor(Gpui::new(cx), Feature, State::default()));
        let (_, window) = cx.add_window_view({
            let store = store.clone();
            move |window, cx| RootView::new(store, window, cx)
        });
        let mut opened = Opened { store, window };
        opened.settle();
        opened
    }

    impl Opened<'_> {
        /// Lets the store and the views finish, and draws what asked to be.
        fn settle(&mut self) {
            self.window.run_until_parked();
            self.window.update(|window, cx| window.draw(cx).clear(cx));
            self.window.run_until_parked();
        }

        fn drawn(&mut self, selector: &'static str) -> bool {
            self.window.debug_bounds(selector).is_some()
        }

        fn click(&mut self, selector: &'static str) {
            let target = self
                .window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("nothing drawn is called {selector}"));
            self.window
                .simulate_click(target.center(), Modifiers::default());
            self.settle();
        }

        fn typed(&mut self, text: &str) {
            self.window.simulate_input(text);
            self.settle();
        }

        fn show(&mut self, tab: Tab) {
            self.store.send(Action::TabSelected(tab));
            self.settle();
        }
    }

    #[gpui::test]
    fn only_the_tab_that_is_showing_is_drawn(cx: &mut TestAppContext) {
        let mut app = open(cx);
        assert!(app.drawn("summary") && !app.drawn("note"));

        app.show(Tab::Notes);
        assert!(app.drawn("note") && !app.drawn("summary"));

        app.show(Tab::Split);
        assert!(app.drawn("summary") && !app.drawn("note"));
    }

    #[gpui::test]
    fn each_tab_changes_its_own_state(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.click("increment");

        app.show(Tab::Notes);
        app.click("note");
        app.typed("hello");

        let state = app.store.state();
        assert_eq!(state.split.counter.count, 1);
        assert_eq!(*state.notes.text, "hello");
    }

    /// A hundred thousand rows, and the ones made are the ones that fit.
    #[gpui::test]
    fn a_long_list_makes_the_rows_that_are_showing(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.show(Tab::Rows);
        assert!(app.drawn("row-0"));
        assert!(!app.drawn("row-200") && !app.drawn("row-99999"));

        app.click("to-bottom");
        assert!(app.drawn("row-99999"));
        assert!(!app.drawn("row-0") && !app.drawn("row-99000"));

        app.click("row-99999");
        assert_eq!(app.store.state().rows.chosen, Some(99_999));
    }

    /// The page is longer than the window: its last button is reached by
    /// scrolling, and is pressed where it then is.
    #[gpui::test]
    fn a_page_scrolls_to_what_is_below_the_window(cx: &mut TestAppContext) {
        let mut app = open(cx);
        // As the application's window is.
        app.window
            .simulate_resize(gpui::size(gpui::px(760.), gpui::px(440.)));
        app.show(Tab::Page);
        app.click("button-1");

        let window_height = app.window.update(|window, _| window.viewport_size().height);
        let below = app.window.debug_bounds("button-5").expect("laid out");
        assert!(below.top() > window_height);

        let over = app.window.debug_bounds("button-1").expect("drawn").center();
        app.window.simulate_event(gpui::ScrollEvent {
            position: over,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-5000.))),
            ..Default::default()
        });
        app.settle();
        app.click("button-5");

        let state = app.store.state();
        assert_eq!(*state.page.presses, [1, 0, 0, 0, 1]);
        assert_eq!(state.page.last, Some(4));
    }

    /// A row is as tall as its text, wrapped to the width of the list.
    #[gpui::test]
    fn a_row_is_as_tall_as_its_text(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.show(Tab::Rows);

        let rows = ["row-0", "row-1", "row-2", "row-3"];
        let mut tallest = (0, gpui::px(0.));
        let mut shortest = (0, gpui::px(f32::MAX));
        for (index, row) in rows.into_iter().enumerate() {
            let height = app.window.debug_bounds(row).expect("drawn").size.height;
            if height > tallest.1 {
                tallest = (index, height);
            }
            if height < shortest.1 {
                shortest = (index, height);
            }
        }

        assert!(tallest.1 > shortest.1);
        let state = app.store.state();
        assert!(state.rows.items[tallest.0].body.len() > state.rows.items[shortest.0].body.len());
    }

    /// The field is let go of while its tab is away, and made again when
    /// the tab is come back to. What was typed is in the store, and the new
    /// field starts from it: were it to start empty, this would add "lk".
    #[gpui::test]
    fn a_field_shows_what_was_typed_before_its_tab_was_left(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.click("draft");
        app.typed("mi");

        app.show(Tab::Notes);
        app.show(Tab::Split);
        app.click("draft");
        app.typed("lk");
        app.click("add");

        assert_eq!(app.store.state().split.todos.list.items[0].title, "milk");
    }
}
