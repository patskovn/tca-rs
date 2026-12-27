//! What runs a root store: the queue of actions, and what reduces them one
//! at a time and starts and cancels the effects they ask for.
//!
//! Two things reduce. The loop does: one task, on the store's executor,
//! which reduces what is queued. And a `send` does, there and then, when it
//! is called on the thread the loop runs on and nothing stands in its way:
//! the action has been reduced by the time `send` returns. That is the case
//! for what a user interface sends, when the loop is on its main thread. A
//! `send` from any other thread queues its action, as an effect's always
//! is, so reducers still run only where the executor put the loop.
//!
//! Whichever it is holds [`Live`] while it reduces, so actions are reduced
//! one at a time, and in the order they were sent.

use std::future::Future;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use crate::action_sender::{ActionSender, AnyActionSender};
use crate::cancellation::{CancelKey, Registry, Tags, Token};
use crate::effect::{AsyncAction, AsyncActionJob, Effect, EffectValue};
use crate::executor::{Executor, Handle, Spawner, Started, said, spawn_loop};
use crate::observer::{Observer, borrowed_here};
use crate::recording::Writes;
use crate::reducer::Reducer;
use crate::state_provider::BorrowedState;

/// How many actions deep a chain of `Effect::send`s may run before it is
/// taken for a cycle and cut. Without this, two reducers that send to each
/// other would spin forever while holding the state write lock.
const MAX_SYNC_DEPTH: usize = 128;

/// How long one turn of the loop may go on reducing actions that are already
/// waiting, before it makes way for the other tasks on its thread.
///
/// Time rather than a count, because what a turn costs everyone else is the
/// time it holds the thread, and reducers differ by orders of magnitude. A
/// count low enough to be safe for slow reducers makes fast ones yield every
/// few hundred nanoseconds, and a yield costs more than that: on a runtime
/// with drivers it polls them, and every notification wakes a thread.
const SLICE: Duration = Duration::from_micros(100);

/// How many actions a turn reduces between looks at the clock.
const CLOCK_EVERY: usize = 16;

/// How much room the loop's buffers keep between turns. One huge fan-out
/// should not hold its memory for as long as the store lives.
const KEPT: usize = 256;

/// The part of a store every handle shares.
///
/// The queue's receiving end and the sending end of the change channel are
/// in [`Live`], which is dropped when the store stops, however it stops: it
/// quits, its last handle is dropped, a reducer panics. Both close with it,
/// and from then on senders are refused and observers are told.
pub(crate) struct Engine<State, Action: Send + 'static> {
    state: parking_lot::RwLock<State>,
    reducer: Box<dyn Reducer<State = State, Action = Action> + Send + Sync>,
    queue: mpsc::UnboundedSender<Queued<Action>>,
    /// Never waited on: cloned for each observer, and kept so the generation
    /// is stored even while no one else is listening.
    changes: watch::Receiver<u64>,
    /// Whether it has been logged that the store stopped taking actions.
    refusal_logged: AtomicBool,
    watchers: Watchers<State>,
    /// Which engine this is, of all there have been.
    id: u64,
    /// The thread the loop was last run on, by [`this_thread`]. Nought
    /// until it has run once.
    loop_thread: AtomicU64,
    /// What reducing needs, held by whoever is reducing. `None` once the
    /// store has stopped.
    live: parking_lot::Mutex<Option<Live<State, Action>>>,
}

/// What it takes to reduce an action and do what it asks for. There is one,
/// behind a lock: the loop takes it for a turn, and so does a `send` that
/// reduces its action itself.
struct Live<State, Action: Send + 'static> {
    queued: mpsc::UnboundedReceiver<Queued<Action>>,
    changed: watch::Sender<u64>,
    spawner: Spawner,
    /// Dropped with this, which ends whatever is still running.
    effects: InFlight,
    registry: Registry,
    pass: Pass<Action>,
    generation: u64,
    /// The projections being watched. Dropped with this, which is how their
    /// observers learn the store has stopped.
    watching: Vec<Check<State>>,
    /// The loop, where it waits for the queue: woken when the store is
    /// stopped by something other than itself, so that it ends.
    loop_waker: Option<Waker>,
}

/// A number for the calling thread, never nought. `ThreadId` cannot be kept
/// in an atomic.
fn this_thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static THIS: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    THIS.with(|this| *this)
}

/// How a turn ended.
enum Turn {
    /// Nothing is left waiting.
    Done,
    /// More may be waiting, and the turn has had its time.
    OutOfTime,
    /// The store is to stop.
    Quit,
}

/// An action waiting to be reduced.
struct Queued<Action> {
    action: Action,
    /// The effect that sent it, if that effect can be cancelled.
    from: Option<Arc<Token>>,
}

impl<State, Action> Engine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    /// Starts the loop where `on` says. The handle ends it.
    pub(crate) fn start<R>(on: On<'_>, reducer: R, state: State) -> (Arc<Self>, Handle)
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (queue, queued) = mpsc::unbounded_channel();
        let (changed, changes) = watch::channel(0u64);

        let spawner = match &on {
            On::Tokio(runtime) => Spawner::Tokio((*runtime).clone()),
            On::Executor(executor) => Spawner::Other(executor.clone()),
        };
        let engine = Arc::new(Self {
            state: parking_lot::RwLock::new(state),
            reducer: Box::new(reducer),
            queue,
            changes,
            refusal_logged: AtomicBool::new(false),
            watchers: Watchers::default(),
            id: {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            loop_thread: AtomicU64::new(0),
            live: parking_lot::Mutex::new(Some(Live {
                queued,
                changed,
                spawner: spawner.clone(),
                effects: InFlight::default(),
                registry: Registry::default(),
                pass: Pass::new(),
                generation: 0,
                watching: Vec::new(),
                loop_waker: None,
            })),
        });
        let close = CloseOnStop(engine.clone());
        let run_loop = match on {
            On::Tokio(runtime) => Handle::Tokio(runtime.spawn(run(close, spawner)).abort_handle()),
            On::Executor(executor) => spawn_loop(&*executor, Box::pin(run(close, spawner))),
        };
        (engine, run_loop)
    }
}

/// Where a store's loop and its effects are to run.
pub(crate) enum On<'a> {
    Tokio(&'a tokio::runtime::Handle),
    Executor(Arc<dyn Executor>),
}

impl<State, Action: Send + 'static> Engine<State, Action> {
    pub(crate) fn state(&self) -> BorrowedState<'_, State> {
        // `read_recursive` rather than `read`: parking_lot's RwLock is
        // task-fair, so a waiting writer would block a second read taken on a
        // thread that already holds one. UI code routinely does exactly that,
        // holding a guard while nested draw calls take their own.
        parking_lot::RwLockReadGuard::map(self.state.read_recursive(), |state| state)
    }

    /// Reduces `action` before returning, if nothing stands in the way, and
    /// queues it for the loop if something does.
    pub(crate) fn send(&self, action: Action) {
        if let Err(action) = self.reduce_now(action)
            && self.queue.send(Queued { action, from: None }).is_err()
        {
            self.refuse();
        }
    }

    fn refuse(&self) {
        if !self.refusal_logged.swap(true, Ordering::Relaxed) {
            log::warn!(
                "action sent to a store that is no longer running; dropping it, and \
                 any sent from now on"
            );
        }
    }

    /// Reduces `action` on this thread, after whatever was queued ahead of
    /// it. Hands it back if that cannot be done without waiting.
    fn reduce_now(&self, action: Action) -> Result<(), Action> {
        // Reducers run where the executor put the loop, and nowhere else.
        if self.loop_thread.load(Ordering::Relaxed) != this_thread() {
            return Err(action);
        }
        self.nothing_borrowed_here();
        // Someone is reading the state, or writing it. It may be this very
        // thread, holding what `state` gave it: waiting for that to be let
        // go of would be waiting for ourselves.
        if self.state.is_locked() {
            return Err(action);
        }
        // Something is reducing already: the loop, another thread's `send`,
        // or this thread, calling `send` from inside a reducer.
        let Some(mut guard) = self.live.try_lock() else {
            return Err(action);
        };
        let Some(live) = guard.as_mut() else {
            self.refuse();
            return Ok(());
        };

        let mut own = Some(Queued { action, from: None });
        // A reducer's panic stops the store, as it does in the loop, and
        // goes no further: not into whatever called `send`.
        let turn = catch_unwind(AssertUnwindSafe(|| self.turn(live, None, &mut own)));
        match turn {
            Ok(Turn::Done | Turn::OutOfTime) => {}
            Ok(Turn::Quit) => self.stopped(guard.take(), guard),
            Err(panic) => {
                log::error!("reducer panicked: {}; the store has stopped", said(&*panic));
                self.stopped(guard.take(), guard);
            }
        }
        Ok(())
    }

    /// One turn of reducing: `first`, then what is waiting on the queue.
    ///
    /// The loop gives the action it was woken by as `first`, and its turn
    /// goes on until the queue is empty or the turn has had its time. A
    /// `send` gives its action as `own`: the turn reduces what is queued
    /// ahead of it, then it, and ends there, however long that takes, since
    /// the sender is waiting on it.
    fn turn(
        &self,
        live: &mut Live<State, Action>,
        first: Option<Queued<Action>>,
        own: &mut Option<Queued<Action>>,
    ) -> Turn {
        let Live {
            queued,
            changed,
            spawner,
            effects,
            registry,
            pass,
            generation,
            watching,
            ..
        } = live;
        let sliced = own.is_none();
        let mut ended = false;
        let mut pull = |queued: &mut mpsc::UnboundedReceiver<Queued<Action>>| {
            if ended {
                return None;
            }
            queued.try_recv().ok().or_else(|| {
                ended = !sliced;
                own.take()
            })
        };

        let told = *generation;
        let mut taken = 0usize;
        let mut backlog_since: Option<Instant> = None;
        let mut turn = Turn::Done;
        let mut next = first.or_else(|| pull(queued));
        while let Some(Queued { action, from }) = next.take() {
            // Asked here, off the queue, because an effect can be cancelled
            // with its actions already queued behind the one that cancels
            // it. Those are no longer wanted.
            if !from.as_ref().is_some_and(|effect| effect.is_cancelled()) {
                self.reduce(action, from.as_ref().map(|effect| effect.tags()), pass);
                if let Some(effect) = from {
                    registry.release(effect);
                }
                *generation += 1;
                // Observers hear of the first change at once, so they can
                // be on their way while the rest are reduced.
                if *generation == told + 1 {
                    self.tell(changed, *generation, watching, &mut pass.written);
                }
                if pass
                    .finish(&self.queue, spawner, effects, registry)
                    .is_break()
                {
                    turn = Turn::Quit;
                    break;
                }
            }
            taken += 1;
            if sliced
                && taken.is_multiple_of(CLOCK_EVERY)
                && backlog_since.is_some_and(|since| since.elapsed() >= SLICE)
            {
                turn = Turn::OutOfTime;
                break;
            }
            next = pull(queued);
            // An action on its own, which is how an application sends them,
            // never looks at the clock.
            if taken == 1 && next.is_some() {
                backlog_since = Some(Instant::now());
            }
        }
        // And of the last, if others followed. They could not have told
        // the ones in between apart: `watch` keeps only the latest, and
        // telling them costs more than most reducers do.
        if *generation > told + 1 {
            self.tell(changed, *generation, watching, &mut pass.written);
        }
        pass.trim();
        turn
    }

    /// The store has stopped: closes what is watching it, and lets go of
    /// `live`, which ends its effects and tells its observers.
    fn stopped(
        &self,
        live: Option<Live<State, Action>>,
        guard: parking_lot::MutexGuard<'_, Option<Live<State, Action>>>,
    ) {
        drop(guard);
        self.watchers.close();
        if let Some(mut live) = live {
            let waiting = live.loop_waker.take();
            // Outside the lock: it holds whatever the effects captured.
            drop(live);
            if let Some(waiting) = waiting {
                waiting.wake();
            }
        }
    }

    fn stop(&self) {
        let mut guard = self.live.lock();
        let live = guard.take();
        self.stopped(live, guard);
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn observe(&self) -> Observer<u64> {
        let mut changes = self.changes.clone();
        // A clone has seen what the original has, which is nothing at all.
        // Start it from now, so it wakes only for what happens next.
        changes.mark_unchanged();
        Observer::new(changes, self.id)
    }

    /// Panics if this thread holds a value borrowed from one of the store's
    /// observers. Telling them waits for it to be let go of, and the thread
    /// that would let go of it is the one that would be waiting.
    fn nothing_borrowed_here(&self) {
        assert!(
            !borrowed_here(self.id),
            "an action is to be reduced on a thread that holds a value borrowed from \
             one of the store's observers (`Observer::borrow`). Telling the observers \
             would wait for it for ever: let go of the value before sending, or before \
             the next `.await`"
        );
    }

    /// Starts watching the state with `check`. See [`Check`].
    pub(crate) fn watch(&self, check: Check<State>) {
        self.watchers.add(check, &self.state);
    }

    /// Tells everyone watching that the state has moved on.
    fn tell(
        &self,
        changed: &watch::Sender<u64>,
        generation: u64,
        watching: &mut Vec<Check<State>>,
        written: &mut Vec<u64>,
    ) {
        changed.send_replace(generation);
        self.watchers.take(watching);
        written.sort_unstable();
        written.dedup();
        check(watching, &self.state, written);
        written.clear();
    }

    /// Reduces `action` and everything it synchronously sends, depth first,
    /// under one hold of the state lock. What must wait for the lock to be
    /// released is left in `pass.after`, in order.
    ///
    /// `under` is what the effect that sent the action could be cancelled
    /// by. An id covers everything its effect leads to, so whatever this
    /// action starts is started under the same ids. They are only cloned if
    /// it does start something.
    fn reduce(&self, action: Action, under: Option<&Arc<Tags>>, pass: &mut Pass<Action>) {
        // What the reducers write of the tracked state, for the readers.
        let writes = Writes::begin();
        self.reduce_all(action, under, pass);
        writes.finish(&mut pass.written);
    }

    fn reduce_all(&self, action: Action, under: Option<&Arc<Tags>>, pass: &mut Pass<Action>) {
        let mut state = self.state.write();
        let mut effect = self.reducer.reduce(&mut state, action);

        // Nearly every action ends in nothing, a lone job, or a short chain
        // of sends. None of those needs the stack.
        let mut depth = 0;
        loop {
            if effect.tags.is_some() {
                // Its ids have to be carried to whatever it leads to.
                pass.walk.push(Walk {
                    effect,
                    depth,
                    tags: under.cloned(),
                });
                break;
            }
            match effect.value {
                EffectValue::None => return,
                EffectValue::Async(job) => {
                    pass.after.push(After::Start(job, under.cloned()));
                    return;
                }
                EffectValue::Send(next) => {
                    depth += 1;
                    if depth > MAX_SYNC_DEPTH {
                        return cut_short();
                    }
                    effect = self.reducer.reduce(&mut state, next);
                }
                other => {
                    pass.walk.push(Walk {
                        effect: Effect::of(other),
                        depth,
                        tags: under.cloned(),
                    });
                    break;
                }
            }
        }

        while let Some(Walk {
            effect,
            depth,
            tags,
        }) = pass.walk.pop()
        {
            // The ids the effect was tagged with, and those it was reached
            // under.
            let tags = Tags::under(effect.tags, tags);
            match effect.value {
                EffectValue::None => {}
                EffectValue::Send(next) => {
                    if depth >= MAX_SYNC_DEPTH {
                        cut_short();
                        continue;
                    }
                    // What this action leads to comes off the stack next,
                    // ahead of whatever was sent beside it. Most lead to
                    // nothing, and that need not go by way of the stack.
                    let effect = self.reducer.reduce(&mut state, next);
                    if effect.is_none() {
                        continue;
                    }
                    pass.walk.push(Walk {
                        effect,
                        depth: depth + 1,
                        tags,
                    });
                }
                EffectValue::Merge(effects) => {
                    // A stack, so pushed backwards to come off in order.
                    pass.walk
                        .extend(effects.into_iter().rev().map(|effect| Walk {
                            effect,
                            depth,
                            tags: tags.clone(),
                        }));
                }
                EffectValue::Async(job) => pass.after.push(After::Start(job, tags)),
                EffectValue::Cancel(id) => pass.after.push(After::Cancel(id)),
                EffectValue::Quit => {
                    // Nothing merged after a quit is ever run.
                    pass.walk.clear();
                    pass.after.push(After::Quit);
                }
            }
        }
        // The lock is released here, before any effect is started: starting
        // one runs the caller's code, which is free to read the state.
    }
}

fn cut_short() {
    log::error!(
        "a chain of sent actions ran more than {MAX_SYNC_DEPTH} deep; dropping the \
         rest of it (do two reducers send to each other?)"
    );
}

/// Buffers for one turn of the loop, kept from turn to turn so that a turn
/// allocates nothing once they have grown.
struct Pass<Action: Send + 'static> {
    /// Effects still to be looked at, the next one last.
    walk: Vec<Walk<Action>>,
    /// What to do once the state lock is released, in order.
    after: Vec<After<Action>>,
    /// The tracked values written since observers were last told.
    written: Vec<u64>,
}

impl<Action: Send + 'static> Pass<Action> {
    fn new() -> Self {
        Self {
            walk: Vec::new(),
            after: Vec::new(),
            written: Vec::new(),
        }
    }

    /// Gives back what an unusually large pass made the buffers grow to.
    fn trim(&mut self) {
        if self.walk.capacity() > KEPT {
            self.walk.shrink_to(KEPT);
        }
        if self.after.capacity() > KEPT {
            self.after.shrink_to(KEPT);
        }
        if self.written.capacity() > KEPT {
            self.written.shrink_to(KEPT);
        }
    }

    /// Does what the pass left for after the lock, in the order the effects
    /// asked for it. Breaks if one of them was a quit.
    fn finish(
        &mut self,
        queue: &mpsc::UnboundedSender<Queued<Action>>,
        spawner: &Spawner,
        effects: &mut InFlight,
        registry: &mut Registry,
    ) -> ControlFlow<()> {
        for after in self.after.drain(..) {
            match after {
                After::Start(job, tags) => {
                    let token = tags.map(|tags| registry.token(tags));
                    let sender = AnyActionSender::from_sender(EffectSender {
                        queue: queue.clone(),
                        from: token.clone(),
                    });
                    let running = spawner.spawn(Running {
                        work: job(sender),
                        token: token.clone(),
                    });
                    if let Some(token) = &token {
                        registry.register(token, &running.handle());
                    }
                    effects.add(running);
                }
                After::Cancel(id) => {
                    let cancelled = registry.cancel(&id);
                    log::debug!("cancelled {cancelled} effect(s) in flight for {id:?}");
                }
                // Whatever was to follow is dropped with the drain.
                After::Quit => return ControlFlow::Break(()),
            }
        }
        ControlFlow::Continue(())
    }
}

struct Walk<Action: Send + 'static> {
    effect: Effect<Action>,
    /// How many sends led here.
    depth: usize,
    tags: Option<Arc<Tags>>,
}

enum After<Action: Send + 'static> {
    Start(AsyncActionJob<Action>, Option<Arc<Tags>>),
    Cancel(CancelKey),
    Quit,
}

/// A projection of the state being watched for [`Store::observe_map`].
///
/// [`Store::observe_map`]: crate::Store::observe_map
pub(crate) trait Watch<State>: Send {
    /// Whether whoever was watching has stopped.
    ///
    /// Asked before every look, and answered without the state: a view onto
    /// state that has since gone away could not be shown it, and its
    /// watchers must still be let go of.
    fn gone(&self) -> bool;

    /// Given the state, works out its value, and if that differs from the
    /// last one tells whoever is watching.
    fn look(&mut self, state: &State);

    /// Given the tracked values written since it was last asked, sorted and
    /// each once. For a [`Reader`](crate::Reader), which goes by these and
    /// not by the state.
    fn written(&mut self, _written: &[u64]) {}
}

pub(crate) type Check<State> = Box<dyn Watch<State>>;

/// Where projections wait to be watched.
///
/// They are checked by the loop, on its own task, each time observers are
/// told. That is what lets an action wake only the observers whose slice of
/// the state it changed: the alternative is to wake them all and have each
/// find out for itself, which costs a wake-up per observer per action.
///
/// The loop keeps the ones it is checking to itself, and takes new ones
/// from here. So it holds no lock of this while it checks and tells, and a
/// thread that is slow to let go of a value it was told of cannot hold up
/// one that is asking to watch.
struct Watchers<State> {
    /// Set when there is something here the loop has not taken, so that it
    /// need not lock to find nothing.
    added: AtomicBool,
    waiting: parking_lot::Mutex<Waiting<State>>,
}

struct Waiting<State> {
    checks: Vec<Check<State>>,
    /// Set when the loop ends. What is added afterwards is dropped at once,
    /// which is how its observer learns the store has stopped.
    closed: bool,
}

impl<State> Default for Watchers<State> {
    fn default() -> Self {
        Self {
            added: AtomicBool::new(false),
            waiting: parking_lot::Mutex::new(Waiting {
                checks: Vec::new(),
                closed: false,
            }),
        }
    }
}

impl<State> Watchers<State> {
    fn add(&self, mut check: Check<State>, state: &parking_lot::RwLock<State>) {
        let mut waiting = self.waiting.lock();
        if waiting.closed {
            return;
        }
        // Flagged before it looks at the state, not after. The loop reads
        // the flag once it has let go of the state, so either it finds it
        // set and waits here for the lock, or it had already reduced and
        // this first look sees what it did. Flagged afterwards, an action
        // could fall between the look and the flag and go untold. The
        // state's lock is what orders the two, so the flag can be relaxed.
        self.added.store(true, Ordering::Relaxed);
        // The value its observer was given was read before this lock was
        // taken, and may be out of date already.
        check.look(&state.read_recursive());
        waiting.checks.push(check);
    }

    /// Moves what has been added since the last time into `watching`.
    fn take(&self, watching: &mut Vec<Check<State>>) {
        if self.added.swap(false, Ordering::Relaxed) {
            watching.append(&mut self.waiting.lock().checks);
        }
    }

    fn close(&self) {
        let waiting = {
            let mut waiting = self.waiting.lock();
            waiting.closed = true;
            std::mem::take(&mut waiting.checks)
        };
        // Dropped outside the lock: a projection may own anything at all.
        drop(waiting);
    }
}

/// Shows the state to everything watching it, and lets go of what no one is
/// watching through any more.
fn check<State>(
    watching: &mut Vec<Check<State>>,
    state: &parking_lot::RwLock<State>,
    written: &[u64],
) {
    if watching.is_empty() {
        return;
    }
    let state = state.read_recursive();
    watching.retain_mut(|check| {
        if check.gone() {
            return false;
        }
        check.look(&state);
        if !written.is_empty() {
            check.written(written);
        }
        true
    });
}

/// Closes the watchers when the loop ends, however it ends: it returns, it
/// is aborted, or a reducer panics in it.
///
/// It is made before the loop's task is, and handed to it. A store dropped
/// before its loop has run once never reaches the loop's first line, and a
/// guard made there would never have closed anything.
struct CloseOnStop<State, Action: Send + 'static>(Arc<Engine<State, Action>>);

impl<State, Action: Send + 'static> Drop for CloseOnStop<State, Action> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The effects whose work may still be running.
///
/// Nothing reports back when an effect ends. Those that have ended are
/// dropped from the list each time it has doubled, so the cost per effect is
/// constant and the list is never more than twice the effects that were in
/// flight when it was last cleared, give or take a few dozen. What is kept
/// of an ended effect until then is its handle and the task's own block of
/// memory, not anything it captured. Hearing of each ending as it happens would mean
/// a wake-up of the loop per effect, and a place to wait for them that every
/// turn of the loop had to poll.
#[derive(Default)]
pub(crate) struct InFlight {
    effects: Vec<Started>,
    sweep_at: usize,
}

impl InFlight {
    fn add(&mut self, effect: Started) {
        if self.effects.len() >= self.sweep_at {
            self.effects.retain(|effect| !effect.is_finished());
            self.sweep_at = (self.effects.len() * 2).max(64);
        }
        self.effects.push(effect);
    }
}

impl Drop for InFlight {
    /// The store has stopped: whatever is still running is ended.
    fn drop(&mut self) {
        for effect in &self.effects {
            effect.abort();
        }
    }
}

/// The loop: waits for the queue, and takes a turn at each action it is
/// woken by. It reduces what `send` could not reduce itself, and all that
/// effects send.
async fn run<State, Action>(close: CloseOnStop<State, Action>, spawner: Spawner)
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    let engine = &close.0;
    loop {
        // The queue is read and the turn taken under one hold of the lock,
        // so that nothing sent after an action can be reduced before it.
        let turn = std::future::poll_fn(|cx| {
            engine.loop_thread.store(this_thread(), Ordering::Relaxed);
            let mut guard = engine.live.lock();
            let Some(live) = guard.as_mut() else {
                return Poll::Ready(Turn::Quit);
            };
            // Ends when every sender is gone. The engine holds one, so in
            // practice the loop is ended from outside, or by a quit.
            match live.queued.poll_recv(cx) {
                Poll::Ready(Some(first)) => {
                    engine.nothing_borrowed_here();
                    Poll::Ready(engine.turn(live, Some(first), &mut None))
                }
                Poll::Ready(None) => Poll::Ready(Turn::Quit),
                Poll::Pending => {
                    if !live
                        .loop_waker
                        .as_ref()
                        .is_some_and(|waker| waker.will_wake(cx.waker()))
                    {
                        live.loop_waker = Some(cx.waker().clone());
                    }
                    Poll::Pending
                }
            }
        })
        .await;
        match turn {
            Turn::Done => {}
            // More may be waiting. Reading the queue with `try_recv` spends
            // none of the task's budget, so make way here.
            Turn::OutOfTime => spawner.make_way().await,
            Turn::Quit => break,
        }
    }
}

/// Where an effect sends its actions: onto the store's queue, each marked
/// with the effect it came from.
struct EffectSender<Action> {
    queue: mpsc::UnboundedSender<Queued<Action>>,
    from: Option<Arc<Token>>,
}

impl<Action: Send + 'static> ActionSender for EffectSender<Action> {
    type SendableAction = Action;

    fn send(&self, action: Action) {
        // The store checks again when it takes the action off the queue;
        // this only spares queueing what is already known to be unwanted.
        if self
            .from
            .as_ref()
            .is_some_and(|effect| effect.is_cancelled())
        {
            return;
        }
        let queued = Queued {
            action,
            from: self.from.clone(),
        };
        if self.queue.send(queued).is_err() {
            // Only from a sender the effect gave away: the effect itself
            // ended with the store.
            log::debug!("action sent to a store that is no longer running; dropping");
        }
    }
}

/// An effect's work as the loop runs it. It holds the effect's token while
/// it runs, and lets go of it when it ends: an effect can be cancelled for
/// as long as its token is held somewhere.
///
/// A panic in the work ends it like any other ending, and is logged here,
/// because nothing waits on the task to hear of it.
struct Running {
    work: AsyncAction,
    token: Option<Arc<Token>>,
}

impl Future for Running {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let work = self.work.as_mut();
        match catch_unwind(AssertUnwindSafe(|| work.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(())) => {
                self.token = None;
                Poll::Ready(())
            }
            Err(panic) => {
                log::error!("effect panicked: {}", said(&*panic));
                self.token = None;
                Poll::Ready(())
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Hash, PartialEq, Eq)]
    struct Id;

    fn poll_once(running: &mut Running) -> Poll<()> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        Pin::new(running).poll(&mut cx)
    }

    fn tokio_spawner() -> Spawner {
        Spawner::Tokio(tokio::runtime::Handle::current())
    }

    fn token() -> Arc<Token> {
        let tags = Tags::with(CancelKey::new(Id), None).expect("one id");
        Registry::default().token(tags)
    }

    #[test]
    fn work_that_ends_lets_go_of_its_token() {
        let token = token();
        let mut running = Running {
            work: Box::pin(async {}),
            token: Some(token.clone()),
        };
        assert!(poll_once(&mut running).is_ready());
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn work_that_waits_keeps_its_token() {
        let token = token();
        let mut running = Running {
            work: Box::pin(std::future::pending()),
            token: Some(token.clone()),
        };
        assert!(poll_once(&mut running).is_pending());
        assert_eq!(Arc::strong_count(&token), 2);
    }

    /// One enormous pass must not leave the loop holding its memory.
    #[test]
    fn buffers_grown_by_a_large_pass_are_given_back() {
        let mut pass = Pass::<()>::new();
        pass.walk.extend((0..10_000).map(|_| Walk {
            effect: Effect::none(),
            depth: 0,
            tags: None,
        }));
        pass.after.extend((0..10_000).map(|_| After::Quit));
        pass.walk.clear();
        pass.after.clear();

        pass.trim();

        assert!(pass.walk.capacity() < 1_000, "{}", pass.walk.capacity());
        assert!(pass.after.capacity() < 1_000, "{}", pass.after.capacity());
    }

    /// The token must be let go of even by work that panics, or its effect
    /// stays cancellable for as long as the task is remembered.
    #[test]
    fn work_that_panics_lets_go_of_its_token() {
        let token = token();
        let mut running = Running {
            work: Box::pin(async { panic!("a bug in an effect") }),
            token: Some(token.clone()),
        };
        assert!(poll_once(&mut running).is_ready());
        assert_eq!(Arc::strong_count(&token), 1);
    }

    /// A check that counts its looks and stays for as long as `watched`.
    struct Counting {
        looks: Arc<AtomicUsize>,
        watched: Arc<AtomicBool>,
        saw: Arc<AtomicUsize>,
    }

    impl Watch<u32> for Counting {
        fn gone(&self) -> bool {
            !self.watched.load(Ordering::SeqCst)
        }

        fn look(&mut self, state: &u32) {
            self.looks.fetch_add(1, Ordering::SeqCst);
            self.saw.store(*state as usize, Ordering::SeqCst);
        }
    }

    fn counting(looks: &Arc<AtomicUsize>, watched: &Arc<AtomicBool>) -> Check<u32> {
        Box::new(Counting {
            looks: looks.clone(),
            watched: watched.clone(),
            saw: Arc::default(),
        })
    }

    /// What the loop does each time it tells observers.
    fn told(
        watchers: &Watchers<u32>,
        watching: &mut Vec<Check<u32>>,
        state: &parking_lot::RwLock<u32>,
    ) {
        watchers.take(watching);
        check(watching, state, &[]);
    }

    #[test]
    fn a_check_looks_once_as_it_is_added_and_again_each_time_after() {
        let state = parking_lot::RwLock::new(0u32);
        let watchers = Watchers::default();
        let mut watching = Vec::new();
        let looks = Arc::new(AtomicUsize::new(0));
        let watched = Arc::new(AtomicBool::new(true));

        watchers.add(counting(&looks, &watched), &state);
        assert_eq!(looks.load(Ordering::SeqCst), 1);

        told(&watchers, &mut watching, &state);
        told(&watchers, &mut watching, &state);
        assert_eq!(looks.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_check_no_one_is_watching_through_is_dropped_without_a_look() {
        let state = parking_lot::RwLock::new(0u32);
        let watchers = Watchers::default();
        let mut watching = Vec::new();
        let looks = Arc::new(AtomicUsize::new(0));
        let watched = Arc::new(AtomicBool::new(true));
        watchers.add(counting(&looks, &watched), &state);
        watchers.add(counting(&looks, &Arc::new(AtomicBool::new(true))), &state);

        watched.store(false, Ordering::SeqCst);
        told(&watchers, &mut watching, &state);

        assert_eq!(watching.len(), 1);
        assert_eq!(
            Arc::strong_count(&looks),
            2,
            "the dropped check is still held"
        );
        assert_eq!(
            looks.load(Ordering::SeqCst),
            3,
            "two as added, one for the one left"
        );
    }

    /// With nothing watched, telling observers must not take a lock: it is
    /// on the path of every action.
    #[test]
    fn nothing_is_flagged_when_nothing_was_added() {
        let state = parking_lot::RwLock::new(0u32);
        let watchers = Watchers::default();
        let mut watching = Vec::new();
        assert!(!watchers.added.load(Ordering::SeqCst));

        watchers.add(
            counting(&Arc::default(), &Arc::new(AtomicBool::new(true))),
            &state,
        );
        assert!(watchers.added.load(Ordering::SeqCst));

        told(&watchers, &mut watching, &state);
        assert!(!watchers.added.load(Ordering::SeqCst));
        assert!(watchers.waiting.lock().checks.is_empty());
    }

    #[test]
    fn closing_drops_what_is_waiting_and_whatever_is_added_afterwards() {
        let state = parking_lot::RwLock::new(0u32);
        let watchers = Watchers::default();
        let looks = Arc::new(AtomicUsize::new(0));
        let watched = Arc::new(AtomicBool::new(true));
        watchers.add(counting(&looks, &watched), &state);

        watchers.close();
        assert_eq!(Arc::strong_count(&looks), 1, "held after closing");

        watchers.add(counting(&looks, &watched), &state);
        assert_eq!(Arc::strong_count(&looks), 1, "added after closing");
        assert_eq!(looks.load(Ordering::SeqCst), 1, "looked after closing");
    }

    /// A check may be handed the state while a reader holds it: the view
    /// that asks to watch is often in the middle of drawing.
    #[test]
    fn a_check_is_added_while_the_state_is_being_read() {
        let state = parking_lot::RwLock::new(7u32);
        let watchers = Watchers::default();
        let reading = state.read();

        let saw = Arc::new(AtomicUsize::new(0));
        watchers.add(
            Box::new(Counting {
                looks: Arc::default(),
                watched: Arc::new(AtomicBool::new(true)),
                saw: saw.clone(),
            }),
            &state,
        );

        assert_eq!(saw.load(Ordering::SeqCst), 7);
        drop(reading);
    }

    /// The loop holds no lock of the watchers while it checks, so a check
    /// that is slow, or stuck behind a reader of its channel, does not keep
    /// another from being added.
    #[test]
    fn a_check_can_be_added_while_others_are_being_checked() {
        struct AddsAnother {
            watchers: Arc<Watchers<u32>>,
            state: Arc<parking_lot::RwLock<u32>>,
            looks: Arc<AtomicUsize>,
        }
        impl Watch<u32> for AddsAnother {
            fn gone(&self) -> bool {
                false
            }
            fn look(&mut self, _: &u32) {
                let watched = Arc::new(AtomicBool::new(true));
                self.watchers
                    .add(counting(&self.looks, &watched), &self.state);
            }
        }

        let state = Arc::new(parking_lot::RwLock::new(0u32));
        let watchers = Arc::new(Watchers::default());
        let mut watching: Vec<Check<u32>> = vec![Box::new(AddsAnother {
            watchers: watchers.clone(),
            state: state.clone(),
            looks: Arc::default(),
        })];

        told(&watchers, &mut watching, &state);
        assert_eq!(watching.len(), 1);
        told(&watchers, &mut watching, &state);
        assert_eq!(watching.len(), 2);
    }

    /// Effects that have ended must not be remembered for as long as the
    /// store lives.
    #[tokio::test]
    async fn effects_that_have_ended_do_not_pile_up() {
        let mut effects = InFlight::default();
        for _ in 0..10_000 {
            effects.add(tokio_spawner().spawn(Box::pin(async {})));
            tokio::task::yield_now().await;
        }
        assert!(effects.effects.len() <= 128, "{}", effects.effects.len());
    }

    #[tokio::test]
    async fn effects_still_running_are_kept_and_ended_with_the_store() {
        let mut effects = InFlight::default();
        let running: Vec<_> = (0..500)
            .map(|_| {
                let effect = tokio_spawner().spawn(std::future::pending::<()>());
                let handle = effect.handle();
                effects.add(effect);
                handle
            })
            .collect();
        assert_eq!(effects.effects.len(), 500);

        drop(effects);
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(running.iter().all(Handle::is_finished));
    }
}
