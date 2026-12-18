//! Where the store runs: on GPUI's own executors, with no other runtime.

use gpui::{App, BackgroundExecutor, SendForegroundExecutor};

/// The store's loop on the main thread, its effects on the background pool.
///
/// With the loop on the main thread, an action sent from a click is reduced
/// and drawn without leaving that thread.
pub struct Gpui {
    main: SendForegroundExecutor,
    background: BackgroundExecutor,
}

impl Gpui {
    pub fn new(cx: &App) -> Self {
        Self {
            main: cx.foreground_executor().to_send(),
            background: cx.background_executor().clone(),
        }
    }
}

impl tca::Executor for Gpui {
    fn spawn(&self, task: tca::Task) {
        self.background.spawn(task).detach();
    }

    fn spawn_loop(&self, task: tca::Task) {
        self.main.spawn(task).detach();
    }
}
