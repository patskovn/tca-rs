//! A tca store on GPUI's executors and nothing else: no Tokio runtime is
//! started. The store's loop runs on the main thread, its effects on GPUI's
//! background pool, and a foreground task watches part of the state as a
//! view would.
//!
//! It opens no window. It sends the store some work, checks where each part
//! of it ran and that a cancelled effect stayed cancelled, prints what it
//! found and quits.

use std::time::Duration;

use gpui::{App, BackgroundExecutor, SendForegroundExecutor};
use gpui_platform::application;
use tca::{Effect, Reducer, Store};

struct Gpui {
    main: SendForegroundExecutor,
    background: BackgroundExecutor,
}

impl tca::Executor for Gpui {
    fn spawn(&self, task: tca::Task) {
        self.background.spawn(task).detach();
    }
    fn spawn_loop(&self, task: tca::Task) {
        self.main.spawn(task).detach();
    }
}

#[derive(Hash, PartialEq, Eq)]
struct Slow;

#[derive(Debug)]
enum Action {
    Fetch,
    Fetched { on_main: bool },
    StartSlow,
    CancelSlow,
    SlowDone,
}

#[derive(Default, Clone, PartialEq, Debug)]
struct State {
    fetched: u32,
    reduced_off_main: u32,
    effects_on_main: u32,
    slow_done: u32,
    cancelled: bool,
}

fn on_main() -> bool {
    // GPUI's main thread is the process's first.
    std::thread::current().name() == Some("main")
}

struct Feature {
    timers: BackgroundExecutor,
}

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        if !on_main() {
            state.reduced_off_main += 1;
        }
        match action {
            Action::Fetch => {
                let timers = self.timers.clone();
                Effect::run(|send| async move {
                    // GPUI's own timer: there is no Tokio here to ask.
                    timers.timer(Duration::from_millis(1)).await;
                    send.send(Action::Fetched { on_main: on_main() });
                })
            }
            Action::Fetched { on_main } => {
                state.fetched += 1;
                if on_main {
                    state.effects_on_main += 1;
                }
                Effect::none()
            }
            Action::StartSlow => {
                let timers = self.timers.clone();
                Effect::run(|send| async move {
                    timers.timer(Duration::from_millis(200)).await;
                    send.send(Action::SlowDone);
                })
                .cancellable(Slow)
            }
            Action::CancelSlow => {
                state.cancelled = true;
                Effect::cancel(Slow)
            }
            Action::SlowDone => {
                state.slow_done += 1;
                Effect::none()
            }
        }
    }
}

fn main() {
    assert!(on_main());
    application().run(|cx: &mut App| {
        let store = Store::new_with_executor(
            Gpui {
                main: cx.foreground_executor().to_send(),
                background: cx.background_executor().clone(),
            },
            Feature {
                timers: cx.background_executor().clone(),
            },
            State::default(),
        );

        const FETCHES: u32 = 200;
        store.send(Action::StartSlow);
        for _ in 0..FETCHES {
            store.send(Action::Fetch);
        }
        store.send(Action::CancelSlow);

        // What a view would do: wait on its part of the state in a task of
        // GPUI's, on the main thread.
        let mut fetched = store.observe_map(|state| state.fetched);
        let timers = cx.background_executor().clone();
        cx.spawn(async move |cx| {
            let mut wakes = 0u32;
            while *fetched.borrow_and_update() < FETCHES {
                fetched.changed().await.expect("the store stopped");
                wakes += 1;
            }
            // Long enough for the cancelled effect to have answered, had it
            // not been cancelled.
            timers.timer(Duration::from_millis(400)).await;

            let state = store.state().clone();
            println!("{state:?}, woken {wakes} times");
            let ok = state.fetched == FETCHES
                && state.reduced_off_main == 0
                && state.effects_on_main == 0
                && state.cancelled
                && state.slow_done == 0;
            println!(
                "{}",
                if ok {
                    "GPUI CHECK PASSED"
                } else {
                    "GPUI CHECK FAILED"
                }
            );
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
