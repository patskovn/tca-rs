//! What runs a root store: one task that owns the queue of actions, reduces
//! them one at a time, and starts and cancels the effects they ask for.

use std::future::Future;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};

use crate::action_sender::{ActionSender, AnyActionSender};
use crate::cancellation::{CancelKey, Registry, Tags, Token};
use crate::effect::{AsyncAction, AsyncActionJob, Effect, EffectValue};
use crate::reducer::Reducer;
use crate::state_provider::BorrowedState;

/// How many actions deep a chain of `Effect::send`s may run before it is
/// taken for a cycle and cut. Without this, two reducers that send to each
/// other would spin forever while holding the state write lock.
const MAX_SYNC_DEPTH: usize = 128;

/// How many actions already waiting in the queue are reduced in one turn of
/// the loop, before observers are told and other tasks are let in.
const TURN: usize = 16;

/// How much room the loop's buffers keep between turns. One huge fan-out
/// should not hold its memory for as long as the store lives.
const KEPT: usize = 256;

/// The part of a store every handle shares.
///
/// The queue's receiving end and the sending end of the change channel are
/// not here: the loop task owns them. So however the loop ends — the store
/// quits, its last handle is dropped, a reducer panics — both close with it,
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
    /// Starts the loop on the current Tokio runtime. The handle aborts it.
    pub(crate) fn start<R>(reducer: R, state: State) -> (Arc<Self>, AbortHandle)
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (queue, queued) = mpsc::unbounded_channel();
        let (changed, changes) = watch::channel(0u64);

        let engine = Arc::new(Self {
            state: parking_lot::RwLock::new(state),
            reducer: Box::new(reducer),
            queue,
            changes,
            refusal_logged: AtomicBool::new(false),
        });
        let run_loop = tokio::spawn(run(engine.clone(), queued, changed)).abort_handle();
        (engine, run_loop)
    }
}

impl<State, Action: Send + 'static> Engine<State, Action> {
    pub(crate) fn state(&self) -> BorrowedState<'_, State> {
        // `read_recursive` rather than `read`: parking_lot's RwLock is
        // task-fair, so a waiting writer would block a second read taken on a
        // thread that already holds one. UI code routinely does exactly that,
        // holding a guard while nested draw calls take their own.
        parking_lot::RwLockReadGuard::map(self.state.read_recursive(), |state| state)
    }

    pub(crate) fn send(&self, action: Action) {
        if self.queue.send(Queued { action, from: None }).is_err()
            && !self.refusal_logged.swap(true, Ordering::Relaxed)
        {
            log::warn!(
                "action sent to a store that is no longer running; dropping it, and \
                 any sent from now on"
            );
        }
    }

    pub(crate) fn observe(&self) -> watch::Receiver<u64> {
        let mut changes = self.changes.clone();
        // A clone has seen what the original has, which is nothing at all.
        // Start it from now, so it wakes only for what happens next.
        changes.mark_unchanged();
        changes
    }

    /// Reduces `action` and everything it synchronously sends, depth first,
    /// under one hold of the state lock. What must wait for the lock to be
    /// released is left in `pass.after`, in order.
    fn reduce(&self, action: Action, pass: &mut Pass<Action>) {
        let mut state = self.state.write();
        let mut effect = self.reducer.reduce(&mut state, action);

        // Nearly every action ends in nothing, a lone job, or a short chain
        // of sends. None of those needs the stack.
        let mut depth = 0;
        loop {
            match effect.value {
                EffectValue::None => return,
                EffectValue::Async(job) => {
                    pass.after.push(After::Start(job, None));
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
                        effect: Effect { value: other },
                        depth,
                        tags: None,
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
            match effect.value {
                EffectValue::None => {}
                EffectValue::Send(next) => {
                    if depth >= MAX_SYNC_DEPTH {
                        cut_short();
                        continue;
                    }
                    // What this action leads to comes off the stack next,
                    // ahead of whatever was sent beside it.
                    let effect = self.reducer.reduce(&mut state, next);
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
                EffectValue::Cancellable { inner, id } => pass.walk.push(Walk {
                    effect: *inner,
                    depth,
                    tags: Tags::with(id, tags),
                }),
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
}

impl<Action: Send + 'static> Pass<Action> {
    fn new() -> Self {
        Self {
            walk: Vec::new(),
            after: Vec::new(),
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
    }

    /// Does what the pass left for after the lock, in the order the effects
    /// asked for it. Breaks if one of them was a quit.
    fn finish(
        &mut self,
        queue: &mpsc::UnboundedSender<Queued<Action>>,
        effects: &mut JoinSet<Option<Arc<Token>>>,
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
                    let running = effects.spawn(Running {
                        work: job(sender),
                        token: token.clone(),
                    });
                    if let Some(token) = &token {
                        registry.register(token, &running);
                    }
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

async fn run<State, Action>(
    engine: Arc<Engine<State, Action>>,
    mut queued: mpsc::UnboundedReceiver<Queued<Action>>,
    changed: watch::Sender<u64>,
) where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    // Dropped with the loop, which aborts whatever is still running.
    let mut effects: JoinSet<Option<Arc<Token>>> = JoinSet::new();
    let mut registry = Registry::default();
    let mut pass = Pass::new();
    let mut generation = 0u64;

    loop {
        tokio::select! {
            next = queued.recv() => {
                // A turn: this action, and up to `TURN` in all if more are
                // already waiting behind it.
                let told = generation;
                let mut taken = 0;
                let mut quit = false;
                let mut next = next;
                while let Some(Queued { action, from }) = next.take() {
                    if registry.admits(from) {
                        engine.reduce(action, &mut pass);
                        generation += 1;
                        // Observers hear of the first change at once, so they
                        // can be on their way while the rest are reduced.
                        if generation == told + 1 {
                            changed.send_replace(generation);
                        }
                        if pass
                            .finish(&engine.queue, &mut effects, &mut registry)
                            .is_break()
                        {
                            quit = true;
                            break;
                        }
                    }
                    taken += 1;
                    if taken < TURN {
                        next = queued.try_recv().ok();
                    }
                }
                // And of the last, if others followed. They could not have
                // told the ones in between apart: `watch` keeps only the
                // latest, and telling them costs more than most reducers do.
                if generation > told + 1 {
                    changed.send_replace(generation);
                }
                if quit || taken == 0 {
                    // Quit, or every sender is gone.
                    break;
                }
                pass.trim();
                if taken == TURN {
                    // More may be waiting. Reading the queue with `try_recv`
                    // spends none of the task's budget, so make way here.
                    tokio::task::yield_now().await;
                }
            }
            // Without this, finished tasks would pile up in the set for as
            // long as the store lives.
            Some(finished) = effects.join_next(), if !effects.is_empty() => {
                match finished {
                    // Still cancellable if it has actions in the queue.
                    Ok(Some(effect)) => registry.release(effect),
                    Ok(None) => {}
                    // Cancelled, and forgotten when it was.
                    Err(err) if err.is_cancelled() => {}
                    Err(err) => log::error!("effect task failed: {err}"),
                }
            }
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
/// it runs, and hands it back when it ends, for the registry to release.
///
/// A panic in the work ends it like any other ending. Left to unwind, it
/// would take the token with it unreleased, and the registry would know of
/// the effect until its next sweep.
struct Running {
    work: AsyncAction,
    token: Option<Arc<Token>>,
}

impl Future for Running {
    type Output = Option<Arc<Token>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let work = self.work.as_mut();
        match catch_unwind(AssertUnwindSafe(|| work.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(())) => Poll::Ready(self.token.take()),
            Err(panic) => {
                let said = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("a panic that was not a string");
                log::error!("effect panicked: {said}");
                Poll::Ready(self.token.take())
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    struct Id;

    fn poll_once(running: &mut Running) -> Poll<Option<Arc<Token>>> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        Pin::new(running).poll(&mut cx)
    }

    fn token() -> Arc<Token> {
        let tags = Tags::with(CancelKey::new(Id), None).expect("one id");
        Registry::default().token(tags)
    }

    #[test]
    fn work_that_ends_hands_its_token_back() {
        let mut running = Running {
            work: Box::pin(async {}),
            token: Some(token()),
        };
        assert!(matches!(poll_once(&mut running), Poll::Ready(Some(_))));
    }

    #[test]
    fn work_that_waits_keeps_its_token() {
        let mut running = Running {
            work: Box::pin(std::future::pending()),
            token: Some(token()),
        };
        assert!(poll_once(&mut running).is_pending());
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

    /// The token must come back even from work that panics, or its effect is
    /// never forgotten.
    #[test]
    fn work_that_panics_hands_its_token_back() {
        let mut running = Running {
            work: Box::pin(async { panic!("a bug in an effect") }),
            token: Some(token()),
        };
        assert!(matches!(poll_once(&mut running), Poll::Ready(Some(_))));
    }
}
