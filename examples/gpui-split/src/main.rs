//! Two tabs in one GPUI window. One is two screens side by side, the other
//! a note. Every one of them has its own state, actions and reducer, and
//! one tca store holds them together.
//!
//! * `counter.rs` and `todos.rs` are the screens' features, and
//!   `todo_list.rs` the list inside the second. `app.rs` holds both
//!   screens.
//! * `notes.rs` is the other tab's feature.
//! * `root.rs` holds the tabs, and which is showing.
//! * `views/` draws them: a view for each screen, and one for the window.
//!   `views/bind_input.rs` is how a text field and a reducer share a piece
//!   of text.
//! * `executor.rs` runs the store on GPUI's executors.

mod app;
mod counter;
mod executor;
mod frames;
mod notes;
mod page;
mod root;
mod rows;
mod todo_list;
mod todos;
mod views;

use gpui::{App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;
use gpui_platform::application;
use tca::Store;

use executor::Gpui;
use root::{Feature, State};
use views::RootView;

fn main() {
    application().run(|cx: &mut App| {
        gpui_component::init(cx);

        let store = Store::new_with_executor(Gpui::new(cx), Feature, State::default());

        let bounds = Bounds::centered(None, size(px(760.), px(440.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Split".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| RootView::new(store, window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        })
        .detach();

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
