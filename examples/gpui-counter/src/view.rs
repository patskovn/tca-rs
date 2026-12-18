//! The window's one view: it draws the store's state, and turns what the
//! user does into actions.

use gpui::prelude::*;
use gpui::{Context, Entity, Subscription, Task, Window, div, px};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::label::Label;
use gpui_component::{ActiveTheme, h_flex, v_flex};
use tca::Store;

use crate::feature::{Action, State};
use crate::typed::Typed;

pub struct CounterView {
    store: Store<State, Action>,
    name: Entity<InputState>,
    /// How many edits of the name field have been sent to the store.
    name_edits_sent: u64,
    _name_edited: Subscription,
    _state_changed: Task<()>,
}

impl CounterView {
    pub fn new(store: Store<State, Action>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Your name"));

        // Field to store: every edit is an action.
        let name_edited = cx.subscribe_in(&name, window, Self::name_field_changed);

        // Store to view: a task of GPUI's, on the main thread, woken when
        // the state has changed. It is dropped with the view.
        let mut changes = store.observe_map(State::clone);
        let state_changed = cx.spawn_in(window, async move |this, cx| {
            while changes.changed().await.is_ok() {
                let state = changes.borrow_and_update().clone();
                let drawn = this.update_in(cx, |this, window, cx| {
                    this.follow_name(&state.name, window, cx);
                    cx.notify();
                });
                if drawn.is_err() {
                    // The view or its window has gone.
                    return;
                }
            }
        });

        Self {
            store,
            name,
            name_edits_sent: 0,
            _name_edited: name_edited,
            _state_changed: state_changed,
        }
    }

    fn name_field_changed(
        &mut self,
        name: &Entity<InputState>,
        event: &InputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            self.name_edits_sent += 1;
            let text = name.read(cx).value().to_string();
            self.store.send(Action::NameTyped(text));
        }
    }

    /// Makes the field show the store's text, once the store has reduced
    /// everything typed into it. See [`Typed`].
    fn follow_name(&mut self, name: &Typed, window: &mut Window, cx: &mut Context<Self>) {
        if name.edits() < self.name_edits_sent {
            return;
        }
        if self.name.read(cx).value().as_ref() != name.text() {
            let text = name.text().to_owned();
            // Setting the value tells no one, so this is not sent back.
            self.name
                .update(cx, |field, cx| field.set_value(text, window, cx));
        }
    }
}

impl Render for CounterView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Copied out, so the state is not held while drawing.
        let (greeting, count) = {
            let state = self.store.state();
            (state.greeting(), state.count)
        };
        let increment = self.store.clone();
        let reset = self.store.clone();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(div().w(px(260.)).child(Input::new(&self.name)))
            .child(
                div()
                    .debug_selector(|| "greeting".into())
                    .child(Label::new(greeting)),
            )
            .child(
                div()
                    .debug_selector(|| "count".into())
                    .text_3xl()
                    .child(count.to_string()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div().debug_selector(|| "increment".into()).child(
                            Button::new("increment")
                                .primary()
                                .label("Increment")
                                .on_click(move |_, _, _| increment.send(Action::IncrementTapped)),
                        ),
                    )
                    .child(
                        div().debug_selector(|| "reset".into()).child(
                            Button::new("reset")
                                .label("Reset")
                                .on_click(move |_, _, _| reset.send(Action::ResetTapped)),
                        ),
                    ),
            )
    }
}

/// The view driven as a user would drive it, in a window that is never
/// shown. GPUI's test executor stands in for the main thread and the
/// background pool, so the store runs on it exactly as it does in the app.
#[cfg(test)]
mod test {
    use super::*;
    use gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext};

    use crate::executor::Gpui;
    use crate::feature::Feature;

    struct Opened<'a> {
        store: Store<State, Action>,
        view: Entity<CounterView>,
        window: &'a mut VisualTestContext,
    }

    fn open(cx: &mut TestAppContext) -> Opened<'_> {
        cx.update(gpui_component::init);
        let store =
            cx.update(|cx| Store::new_with_executor(Gpui::new(cx), Feature, State::default()));
        let (view, window) = cx.add_window_view({
            let store = store.clone();
            move |window, cx| CounterView::new(store, window, cx)
        });
        view.update_in(window, |view, window, cx| {
            view.name.update(cx, |field, cx| field.focus(window, cx));
        });
        window.run_until_parked();
        Opened {
            store,
            view,
            window,
        }
    }

    impl Opened<'_> {
        fn field(&mut self) -> String {
            self.view.read_with(self.window, |view, cx| {
                view.name.read(cx).value().to_string()
            })
        }

        fn click(&mut self, selector: &'static str) {
            self.window.update(|window, cx| window.draw(cx).clear(cx));
            let target = self
                .window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("nothing drawn is called {selector}"));
            self.window
                .simulate_click(target.center(), Modifiers::default());
            self.window.run_until_parked();
        }

        /// One key, and then `ticks` tasks: fewer than it takes for the
        /// store and the view to settle, as when keys come quickly.
        fn key(&mut self, key: &'static str, ticks: usize) {
            let keystroke = Keystroke::parse(key).unwrap();
            self.window
                .update(|window, cx| window.dispatch_keystroke(keystroke, cx));
            for _ in 0..ticks {
                self.window.executor().tick();
            }
        }
    }

    #[gpui::test]
    fn what_is_typed_reaches_the_store(cx: &mut TestAppContext) {
        let mut app = open(cx);

        app.window.simulate_input("Ada");
        app.window.run_until_parked();

        assert_eq!(app.field(), "Ada");
        assert_eq!(app.store.state().name.text(), "Ada");
        assert_eq!(app.store.state().greeting(), "Hello, Ada!");
    }

    #[gpui::test]
    fn the_button_counts(cx: &mut TestAppContext) {
        let mut app = open(cx);

        app.click("increment");
        app.click("increment");
        app.click("increment");

        assert_eq!(app.store.state().count, 3);
    }

    #[gpui::test]
    fn the_view_is_redrawn_when_the_state_changes(cx: &mut TestAppContext) {
        let mut app = open(cx);
        let redrawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let _watching = app.window.update(|_, cx| {
            let redrawn = redrawn.clone();
            cx.observe(&app.view, move |_, _| redrawn.set(redrawn.get() + 1))
        });

        app.click("increment");
        assert_eq!(redrawn.get(), 1);

        // Sent from anywhere, not only from the view.
        app.store.send(Action::IncrementTapped);
        app.window.run_until_parked();
        assert_eq!(redrawn.get(), 2);
    }

    #[gpui::test]
    fn a_reducer_changing_the_text_changes_the_field(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.window.simulate_input("Ada");
        app.window.run_until_parked();
        app.click("increment");

        app.click("reset");

        assert_eq!(app.field(), "");
        assert_eq!(app.store.state().name.text(), "");
        assert_eq!(app.store.state().count, 0);

        // And the field goes on being typed into.
        app.window.simulate_input("Bo");
        app.window.run_until_parked();
        assert_eq!(app.field(), "Bo");
        assert_eq!(app.store.state().name.text(), "Bo");
    }

    /// Keys that come faster than the store and the view settle. However
    /// the tasks fall between them, no key is lost and the two agree at the
    /// end. Run under many schedules, with the tasks between keys cut short
    /// in several ways.
    #[gpui::test(iterations = 50)]
    fn typing_faster_than_the_store_loses_nothing(cx: &mut TestAppContext) {
        for ticks_between_keys in [[0, 0, 0], [1, 1, 1], [2, 2, 2], [1, 0, 2], [3, 1, 0]] {
            let mut app = open(cx);
            let typed = "the quick brown fox";

            for (at, key) in typed.split_inclusive(|_| true).enumerate() {
                let key = if key == " " { "space" } else { key };
                app.key(key, ticks_between_keys[at % 3]);
            }
            app.window.run_until_parked();

            assert_eq!(app.field(), typed, "ticks {ticks_between_keys:?}");
            assert_eq!(app.store.state().name.text(), typed);
        }
    }

    /// A reset in the middle of typing: the keys before it are cleared, the
    /// keys after it are kept, whatever order the tasks ran in.
    #[gpui::test(iterations = 50)]
    fn a_reset_between_keys_keeps_what_is_typed_after_it(cx: &mut TestAppContext) {
        for ticks in [0, 1, 2, 3] {
            let mut app = open(cx);
            app.key("a", ticks);
            app.key("b", ticks);
            app.window.run_until_parked();

            app.store.send(Action::ResetTapped);
            app.window.run_until_parked();
            app.key("c", ticks);
            app.key("d", ticks);
            app.window.run_until_parked();

            assert_eq!(app.field(), "cd", "ticks {ticks}");
            assert_eq!(app.store.state().name.text(), "cd");
        }
    }

    /// The moment `Typed` is for: the store has reduced the first key, the
    /// field already holds the second.
    #[gpui::test]
    fn a_field_ahead_of_the_store_is_left_alone(cx: &mut TestAppContext) {
        let mut app = open(cx);
        app.window.simulate_input("ab");
        app.window.run_until_parked();

        let mut behind = Typed::default();
        behind.typed("a".into());
        let mut caught_up = behind.clone();
        caught_up.typed("ab".into());
        let mut set_by_the_reducer = caught_up.clone();
        set_by_the_reducer.set("AB");

        app.view.update_in(app.window, |view, window, cx| {
            view.follow_name(&behind, window, cx);
        });
        assert_eq!(app.field(), "ab", "what was typed was undone");

        app.view.update_in(app.window, |view, window, cx| {
            view.follow_name(&caught_up, window, cx);
        });
        assert_eq!(app.field(), "ab");

        app.view.update_in(app.window, |view, window, cx| {
            view.follow_name(&set_by_the_reducer, window, cx);
        });
        assert_eq!(app.field(), "AB", "the reducer's text was not shown");
    }
}
