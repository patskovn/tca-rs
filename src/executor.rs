//! Where a store's tasks run: on Tokio, or on an executor the application
//! brings.

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll, Waker};

use tokio::task::{AbortHandle, JoinHandle};

/// A piece of the store's work, to be run to its end: the store's loop, or
/// one effect.
pub type Task = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Something that runs tasks: a thread pool, an event loop, a UI framework's
/// background executor.
///
/// A store made with [`Store::new_with_executor`] hands it two kinds of task:
/// its loop, once, from the thread the store is made on; and each effect as
/// it starts, from wherever the loop is running. Nothing else is asked of
/// the executor. A task is ended by the store, not by the executor: one that
/// is cancelled, or whose store has stopped, finishes the next time it is
/// polled, so there is nothing to keep hold of and nothing to abort.
///
/// Any closure that takes a [`Task`] is an executor, and runs the loop and
/// the effects alike:
///
/// ```rust ignore
/// let background = cx.background_executor().clone();
/// let store = Store::new_with_executor(
///     move |task| background.spawn(task).detach(),
///     Feature,
///     State::default(),
/// );
/// ```
///
/// A type of your own can send the two to different places. In a GUI the
/// loop belongs on the main thread, where the views that read the state and
/// send the actions already are, and the effects on a pool:
///
/// ```rust ignore
/// struct Gpui {
///     main: gpui::SendForegroundExecutor,
///     background: gpui::BackgroundExecutor,
/// }
///
/// impl tca::Executor for Gpui {
///     fn spawn(&self, task: tca::Task) {
///         self.background.spawn(task).detach();
///     }
///     fn spawn_loop(&self, task: tca::Task) {
///         self.main.spawn(task).detach();
///     }
/// }
/// ```
///
/// The executor must run what it is given, and must not run one task on two
/// threads at once. Every executor worth the name does both. If it drops a
/// task instead of running it, the store treats the task as ended.
///
/// [`Store::new_with_executor`]: crate::Store::new_with_executor
pub trait Executor: Send + Sync + 'static {
    /// Starts `task`, and returns without waiting for it to end: the store's
    /// loop calls this between two actions.
    fn spawn(&self, task: Task);

    /// Starts the store's loop: the one task that reduces every action, and
    /// lives as long as the store. Unless said otherwise it goes where the
    /// effects go.
    ///
    /// Reducers run wherever this puts it, one action at a time, and a turn
    /// of the loop holds its thread for no more than a tenth of a
    /// millisecond beyond the reducer it is in.
    fn spawn_loop(&self, task: Task) {
        self.spawn(task);
    }
}

impl<F> Executor for F
where
    F: Fn(Task) + Send + Sync + 'static,
{
    fn spawn(&self, task: Task) {
        self(task)
    }
}

/// What a store starts its effects with.
#[derive(Clone)]
pub(crate) enum Spawner {
    /// The runtime the loop is running on. By its handle, because an effect
    /// may be started from a thread that is not one of the runtime's: the
    /// one that sent the action, when the action is reduced as it is sent.
    Tokio(tokio::runtime::Handle),
    Other(Arc<dyn Executor>),
}

impl Spawner {
    /// Starts `work`, and returns what ends it.
    ///
    /// `Unpin` is asked for so that the work can be dropped where it stands
    /// when it is ended. The store's work is boxed already, so it is.
    pub(crate) fn spawn<Work>(&self, work: Work) -> Started
    where
        Work: Future<Output = ()> + Send + Unpin + 'static,
    {
        match self {
            Self::Tokio(runtime) => Started::Tokio(runtime.spawn(work)),
            Self::Other(executor) => {
                let (task, switch) = switched(work);
                executor.spawn(task);
                Started::Other(switch)
            }
        }
    }

    /// Lets the other tasks on the loop's thread have a go.
    pub(crate) async fn make_way(&self) {
        match self {
            // Tokio's own, which also lets the runtime look at its drivers.
            Self::Tokio(_) => tokio::task::yield_now().await,
            Self::Other(_) => MakeWay { made: false }.await,
        }
    }
}

/// Starts a store's loop on `executor`, and returns what ends it.
pub(crate) fn spawn_loop<Work>(executor: &dyn Executor, work: Work) -> Handle
where
    Work: Future<Output = ()> + Send + Unpin + 'static,
{
    let (task, switch) = switched(work);
    executor.spawn_loop(task);
    Handle::Other(switch)
}

/// `work` as a task for someone else's executor, and the switch that ends
/// it there.
fn switched<Work>(work: Work) -> (Task, Arc<Switch>)
where
    Work: Future<Output = ()> + Send + Unpin + 'static,
{
    let switch = Arc::new(Switch::default());
    let task = Box::pin(Switched {
        work: Some(work),
        switch: switch.clone(),
    });
    (task, switch)
}

/// Pending once, having asked to be polled again.
struct MakeWay {
    made: bool,
}

impl Future for MakeWay {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.made {
            return Poll::Ready(());
        }
        self.made = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

/// A task just started, as the one who started it holds it.
///
/// On Tokio this is the task's own handle and nothing more: most effects
/// are never cancelled, and a second handle to end them by is only made for
/// those that can be.
pub(crate) enum Started {
    Tokio(JoinHandle<()>),
    Other(Arc<Switch>),
}

impl Started {
    /// Ends the task at the next point it waits. Harmless if it has ended.
    pub(crate) fn abort(&self) {
        match self {
            Self::Tokio(task) => task.abort(),
            Self::Other(switch) => switch.turn_off(),
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        match self {
            Self::Tokio(task) => task.is_finished(),
            Self::Other(switch) => switch.is_ended(),
        }
    }

    /// Another handle to the same task, for whoever else may end it.
    pub(crate) fn handle(&self) -> Handle {
        match self {
            Self::Tokio(task) => Handle::Tokio(task.abort_handle()),
            Self::Other(switch) => Handle::Other(switch.clone()),
        }
    }
}

/// A started task, for ending it from somewhere else.
#[derive(Clone)]
pub(crate) enum Handle {
    Tokio(AbortHandle),
    Other(Arc<Switch>),
}

impl Handle {
    /// Ends the task at the next point it waits. Harmless if it has ended.
    pub(crate) fn abort(&self) {
        match self {
            Self::Tokio(task) => task.abort(),
            Self::Other(switch) => switch.turn_off(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_finished(&self) -> bool {
        match self {
            Self::Tokio(task) => task.is_finished(),
            Self::Other(switch) => switch.is_ended(),
        }
    }
}

const RUNNING: u8 = 0;
/// Asked to end, and not yet polled since.
const OFF: u8 = 1;
const ENDED: u8 = 2;

/// What ends a task on an executor that cannot be asked to end it.
///
/// The task looks at it each time it is polled, and leaves its waker here so
/// that it can be polled once more when it is turned off while waiting.
#[derive(Default)]
pub(crate) struct Switch {
    state: AtomicU8,
    waker: parking_lot::Mutex<Option<Waker>>,
}

impl Switch {
    fn turn_off(&self) {
        if self
            .state
            .compare_exchange(RUNNING, OFF, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // Taken out before it is woken: waking runs the executor's code.
            let waker = self.waker.lock().take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    fn is_off(&self) -> bool {
        self.state.load(Ordering::Acquire) != RUNNING
    }

    fn is_ended(&self) -> bool {
        self.state.load(Ordering::Acquire) == ENDED
    }

    fn listen(&self, waker: &Waker) {
        let replaced = {
            let mut kept = self.waker.lock();
            if kept.as_ref().is_some_and(|kept| kept.will_wake(waker)) {
                return;
            }
            kept.replace(waker.clone())
        };
        // Outside the lock, like every other call into the executor's code.
        drop(replaced);
    }

    fn ended(&self) {
        self.state.store(ENDED, Ordering::Release);
        // The waker may be all that keeps the executor's task alive.
        let waker = self.waker.lock().take();
        drop(waker);
    }
}

/// A task as it is handed to an executor: the work, and the switch that
/// ends it.
///
/// A panic in the work ends it here, rather than in the executor's thread:
/// what a reducer's panic does to a store should not depend on what the
/// executor does with a panic.
struct Switched<Work> {
    /// Dropped as soon as it ends or is ended, whenever the executor gets
    /// round to dropping the task.
    work: Option<Work>,
    switch: Arc<Switch>,
}

impl<Work> Future for Switched<Work>
where
    Work: Future<Output = ()> + Unpin,
{
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if this.switch.is_off() {
            this.end();
            return Poll::Ready(());
        }
        // Listening first, then looking again: a switch turned off in
        // between finds the waker, and one turned off before is seen here.
        this.switch.listen(cx.waker());
        if this.switch.is_off() {
            this.end();
            return Poll::Ready(());
        }
        let Some(work) = this.work.as_mut() else {
            return Poll::Ready(());
        };
        match catch_unwind(AssertUnwindSafe(|| Pin::new(work).poll(cx))) {
            Ok(Poll::Pending) => return Poll::Pending,
            Ok(Poll::Ready(())) => {}
            Err(panic) => {
                log::error!("a store's task panicked and was ended: {}", said(&*panic));
            }
        }
        this.end();
        Poll::Ready(())
    }
}

impl<Work> Switched<Work> {
    fn end(&mut self) {
        // The work first, so that it is gone by the time it is said to be.
        self.work = None;
        self.switch.ended();
    }
}

impl<Work> Drop for Switched<Work> {
    /// An executor that is itself dropped takes its tasks with it.
    fn drop(&mut self) {
        self.end();
    }
}

/// What a panic said, if it said it in words.
pub(crate) fn said(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic that was not a string")
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::task::Wake;

    /// Keeps what it is given, to be polled by hand.
    #[derive(Default)]
    struct ByHand {
        tasks: parking_lot::Mutex<Vec<Task>>,
    }

    impl ByHand {
        fn spawner(self: &Arc<Self>) -> Spawner {
            let tasks = self.clone();
            Spawner::Other(Arc::new(move |task| tasks.tasks.lock().push(task)))
        }

        /// Polls the only task once.
        fn poll(&self, waker: &Waker) -> Poll<()> {
            let mut tasks = self.tasks.lock();
            assert_eq!(tasks.len(), 1);
            tasks[0].as_mut().poll(&mut Context::from_waker(waker))
        }
    }

    #[derive(Default)]
    struct Woken(AtomicUsize);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Says when it is dropped.
    struct Held(Arc<AtomicBool>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Work that waits for ever, holding something.
    fn waits(dropped: &Arc<AtomicBool>) -> Task {
        let held = Held(dropped.clone());
        Box::pin(async move {
            let _held = held;
            std::future::pending::<()>().await;
        })
    }

    #[test]
    fn work_runs_to_its_end_and_is_then_finished() {
        let executor = Arc::new(ByHand::default());
        let handle = executor.spawner().spawn(Box::pin(async {}));
        assert!(!handle.is_finished());

        assert!(executor.poll(Waker::noop()).is_ready());
        assert!(handle.is_finished());
    }

    #[test]
    fn work_ended_before_it_was_ever_polled_is_dropped_unpolled() {
        let polled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let executor = Arc::new(ByHand::default());
        let handle = executor.spawner().spawn(Box::pin({
            let polled = polled.clone();
            let held = Held(dropped.clone());
            async move {
                let _held = held;
                polled.store(true, Ordering::Relaxed);
            }
        }));

        handle.abort();
        assert!(executor.poll(Waker::noop()).is_ready());
        assert!(!polled.load(Ordering::Relaxed));
        assert!(dropped.load(Ordering::Relaxed));
        assert!(handle.is_finished());
    }

    #[test]
    fn work_that_is_waiting_is_woken_to_be_ended() {
        let dropped = Arc::new(AtomicBool::new(false));
        let executor = Arc::new(ByHand::default());
        let handle = executor.spawner().spawn(waits(&dropped));

        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        assert!(executor.poll(&waker).is_pending());
        assert_eq!(woken.0.load(Ordering::Relaxed), 0);

        handle.abort();
        assert_eq!(woken.0.load(Ordering::Relaxed), 1);
        assert!(!dropped.load(Ordering::Relaxed), "ended off its executor");

        assert!(executor.poll(&waker).is_ready());
        assert!(dropped.load(Ordering::Relaxed));
        assert!(handle.is_finished());
    }

    #[test]
    fn ending_twice_wakes_once() {
        let executor = Arc::new(ByHand::default());
        let handle = executor
            .spawner()
            .spawn(waits(&Arc::new(AtomicBool::new(false))));
        let woken = Arc::new(Woken::default());
        assert!(executor.poll(&Waker::from(woken.clone())).is_pending());

        handle.abort();
        handle.handle().abort();
        assert_eq!(woken.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn work_dropped_by_its_executor_counts_as_finished() {
        let dropped = Arc::new(AtomicBool::new(false));
        let executor = Arc::new(ByHand::default());
        let handle = executor.spawner().spawn(waits(&dropped));

        executor.tasks.lock().clear();
        assert!(dropped.load(Ordering::Relaxed));
        assert!(handle.is_finished());
        // And ending it afterwards is harmless.
        handle.abort();
    }

    #[test]
    fn a_panic_ends_the_work_and_goes_no_further() {
        let executor = Arc::new(ByHand::default());
        let handle = executor
            .spawner()
            .spawn(Box::pin(async { panic!("on purpose") }));

        assert!(executor.poll(Waker::noop()).is_ready());
        assert!(handle.is_finished());
    }

    #[test]
    fn the_waker_is_let_go_of_when_the_work_ends() {
        let executor = Arc::new(ByHand::default());
        let _handle = executor.spawner().spawn(Box::pin(async {}));
        let woken = Arc::new(Woken::default());

        assert!(executor.poll(&Waker::from(woken.clone())).is_ready());
        assert_eq!(Arc::strong_count(&woken), 1);
    }

    #[test]
    fn making_way_is_pending_once_and_asks_to_be_polled_again() {
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let spawner = Spawner::Other(Arc::new(|_task: Task| {}));
        let mut making_way = std::pin::pin!(spawner.make_way());

        assert!(making_way.as_mut().poll(&mut cx).is_pending());
        assert_eq!(woken.0.load(Ordering::Relaxed), 1);
        assert!(making_way.as_mut().poll(&mut cx).is_ready());
    }
}
