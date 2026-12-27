use gpui::prelude::*;
use gpui::{Context, Entity, Window, div};
use gpui_component::{ActiveTheme, h_flex, v_flex};
use tca::{Store, case, path};

use super::named::Named;
use super::view_store::ViewStore;
use super::{CounterView, TodosView};
use crate::app::{Action, State, Summary};

/// The two screens, and a bar above them that shows a little of each.
///
/// It gives each screen a store of its own, scoped to that screen's state
/// and actions. The bar is drawn again for what it reads of them, the count
/// and the list, and not for the rest.
pub struct AppView {
    counter: Entity<CounterView>,
    todos: Entity<TodosView>,
    store: ViewStore<State, Action>,
}

impl AppView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let counter = {
            let store = store.scope_at(path!(State.counter), case!(Action::Counter));
            cx.new(|cx| CounterView::new(store, window, cx))
        };
        let todos = cx.new(|cx| {
            TodosView::new(
                store.scope_at(path!(State.todos), case!(Action::Todos)),
                window,
                cx,
            )
        });

        Self {
            counter,
            todos,
            store: ViewStore::new(store, window, cx),
        }
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.store.state();
        let Summary { count, open, done } = state.summary();

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .named("summary")
                            .child(format!("Count {count} · {open} to do · {done} done")),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .w_2_5()
                            .h_full()
                            .border_r_1()
                            .border_color(cx.theme().border)
                            .child(self.counter.clone()),
                    )
                    .child(div().flex_1().h_full().child(self.todos.clone())),
            )
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use crate::app::Feature;
    use crate::executor::Gpui;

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
            move |window, cx| AppView::new(store, window, cx)
        });
        let mut opened = Opened { store, window };
        opened.settle();
        // The field is the window's to keep, not a view's to hand over: it
        // is focused as a user would focus it.
        opened.click("draft");
        opened
    }

    impl Opened<'_> {
        /// Lets the store and the views finish, and draws what asked to be.
        fn settle(&mut self) {
            self.window.run_until_parked();
            self.window.update(|window, cx| window.draw(cx).clear(cx));
            self.window.run_until_parked();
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
    }

    #[gpui::test]
    fn each_screen_changes_its_own_state(cx: &mut TestAppContext) {
        let mut app = open(cx);

        app.click("increment");
        app.click("increment");
        app.click("decrement");
        app.typed("milk");
        app.click("add");

        let state = app.store.state();
        assert_eq!(state.counter.count, 1);
        assert_eq!(state.todos.list.items.len(), 1);
        assert_eq!(state.todos.list.items[0].title, "milk");
        assert_eq!(*state.todos.draft, "");
    }

    /// Were the field left as it was, the second would be "milkeggs".
    #[gpui::test]
    fn adding_empties_the_field(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.typed("milk");
        app.click("add");
        app.typed("eggs");
        app.click("add");

        let state = app.store.state();
        let titles: Vec<&str> = state
            .todos
            .list
            .items
            .iter()
            .map(|todo| todo.title.as_str())
            .collect();
        assert_eq!(titles, ["milk", "eggs"]);
    }

    #[gpui::test]
    fn the_bar_shows_a_little_of_each_screen(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.click("increment");
        app.typed("milk");
        app.click("add");

        assert_eq!(
            app.store.state().summary(),
            Summary {
                count: 1,
                open: 1,
                done: 0
            }
        );
    }
}
