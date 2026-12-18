//! A text field, a counter and a button, in a GPUI window, with the state
//! in a tca store.
//!
//! * `feature.rs` is the state, the actions and the reducer.
//! * `view.rs` draws the state and sends the actions.
//! * `executor.rs` runs the store on GPUI's executors.
//! * `typed.rs` is how a text field and a reducer share a piece of text.

mod executor;
mod feature;
mod typed;
mod view;

use gpui::{App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;
use gpui_platform::application;
use tca::Store;

use executor::Gpui;
use feature::{Feature, State};
use view::CounterView;

fn main() {
    application().run(|cx: &mut App| {
        gpui_component::init(cx);

        let store = Store::new_with_executor(Gpui::new(cx), Feature, State::default());

        let bounds = Bounds::centered(None, size(px(420.), px(320.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Counter".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| CounterView::new(store, window, cx));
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
