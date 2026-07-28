use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::lock::Mutex;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::action_sender::{ActionSender, AnyActionSender};
use crate::cancellation::CancellationRegistry;
use crate::change_observer::ChangeObserver;
use crate::effect::{Effect, EffectValue};
use crate::event_sender_holder::EventSenderHolder;
use crate::reducer::Reducer;
use crate::state_provider::{BorrowedState, StateProvider};

type EventReceiver<T> = tokio::sync::mpsc::UnboundedReceiver<T>;
type BoxedReducer<State, Action> =
    Box<dyn Reducer<State = State, Action = Action> + Send + Sync + 'static>;

/// How many chained synchronous `Effect::send`s to drain before assuming the
/// reducer graph contains a cycle. Without this, two reducers that send to each
/// other would spin forever while holding the state write lock.
const MAX_SYNC_DEPTH: usize = 128;

pub(crate) struct EngineData<State, Action: Send + 'static> {
    pub(crate) state: parking_lot::RwLock<State>,
    reducer: BoxedReducer<State, Action>,
    event_sender: Arc<EventSenderHolder<Action>>,
    event_receiver: Mutex<EventReceiver<Action>>,
    /// `None` once the engine has quit; dropping the sender is what tells
    /// observers the store is finished.
    redraw_sender: parking_lot::RwLock<Option<watch::Sender<u64>>>,
    generation: AtomicU64,
}

impl<State, Action: Send + 'static> EngineData<State, Action> {
    /// Bumps the state generation, waking anything waiting on [`observe`].
    ///
    /// `watch` coalesces by construction, so a burst of changes between two
    /// renders collapses into a single wake-up and observers can never lag.
    ///
    /// [`observe`]: ChangeObserver::observe
    fn notify_change(&self) {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(sender) = self.redraw_sender.read().as_ref() {
            let _ = sender.send(generation);
        }
    }

    fn close(&self) {
        *self.redraw_sender.write() = None;
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.redraw_sender.read().is_none()
    }
}

pub struct StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    pub(crate) data: Arc<EngineData<State, Action>>,
}

impl<State, Action> Clone for StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
        }
    }
}

impl<State, Action> StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    pub fn new<R>(reducer: R, state: State) -> Self
    where
        R: Reducer<State = State, Action = Action> + Send + Sync + 'static,
    {
        let (event_sender, event_receiver) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let (redraw_sender, _) = watch::channel(0u64);

        Self {
            data: Arc::new(EngineData {
                state: parking_lot::RwLock::new(state),
                reducer: Box::new(reducer),
                event_sender: Arc::new(EventSenderHolder::new(event_sender)),
                event_receiver: Mutex::new(event_receiver),
                redraw_sender: parking_lot::RwLock::new(Some(redraw_sender)),
                generation: AtomicU64::new(0),
            }),
        }
    }

    pub fn run_loop(&self) -> tokio::task::AbortHandle {
        let data = self.data.clone();

        let handle = tokio::spawn(async move {
            let mut event_receiver = data.event_receiver.lock().await;
            let mut join_set: JoinSet<()> = JoinSet::new();
            let mut cancellation = CancellationRegistry::default();

            loop {
                tokio::select! {
                    Some(action) = event_receiver.recv() => {
                        let effect = process(&data, action);
                        if dispatch(&data, effect, &mut join_set, &mut cancellation).is_break() {
                            data.close();
                            break;
                        }
                    }
                    // Without this branch, completed tasks accumulate in the
                    // JoinSet for the lifetime of the process, and panics
                    // inside effects are swallowed entirely.
                    Some(result) = join_set.join_next(), if !join_set.is_empty() => {
                        cancellation.prune();
                        if let Err(err) = result
                            && !err.is_cancelled()
                        {
                            log::error!("effect task panicked: {err}");
                        }
                    }
                }
            }
        });

        handle.abort_handle()
    }
}

/// Reduces `action`, then drains any synchronous `Effect::send` chain it
/// produced without releasing the state lock or round-tripping through the
/// event queue. Returns whatever asynchronous work is left for [`dispatch`].
fn process<State, Action>(data: &EngineData<State, Action>, action: Action) -> Effect<Action>
where
    Action: Send + 'static,
{
    let effect = {
        let mut state = data.state.write();
        let mut effect = data.reducer.reduce(&mut state, action);

        let mut depth = 0usize;
        loop {
            match effect.value {
                EffectValue::Send(next) => {
                    depth += 1;
                    if depth > MAX_SYNC_DEPTH {
                        log::error!(
                            "synchronous effect chain exceeded {MAX_SYNC_DEPTH} hops; \
                             dropping the remainder (is there a cycle?)"
                        );
                        effect = Effect::none();
                        break;
                    }
                    effect = data.reducer.reduce(&mut state, next);
                }
                other => {
                    effect = Effect { value: other };
                    break;
                }
            }
        }
        effect
        // The write lock is released here, before any async work is spawned.
    };

    data.notify_change();
    effect
}

/// Executes the non-synchronous parts of an effect tree: spawning async work,
/// registering and honouring cancellation, and handling quit.
fn dispatch<State, Action>(
    data: &Arc<EngineData<State, Action>>,
    effect: Effect<Action>,
    join_set: &mut JoinSet<()>,
    cancellation: &mut CancellationRegistry,
) -> ControlFlow<()>
where
    Action: Send + 'static,
{
    let mut pending = vec![(effect, None)];

    while let Some((effect, cancel_id)) = pending.pop() {
        match effect.value {
            EffectValue::None => {}
            EffectValue::Quit => return ControlFlow::Break(()),
            EffectValue::Send(action) => {
                pending.push((process(data, action), cancel_id));
            }
            EffectValue::Merge(effects) => {
                // `pending` is a stack, so push in reverse to pop in order.
                // `send_all` documents that actions arrive in order.
                pending.extend(effects.into_iter().rev().map(|e| (e, cancel_id.clone())));
            }
            EffectValue::Cancellable { inner, id } => {
                pending.push((*inner, Some(id)));
            }
            EffectValue::Cancel(id) => {
                let aborted = cancellation.cancel(&id);
                log::debug!("cancelled {aborted} in-flight effect(s) for {id:?}");
            }
            EffectValue::Async(job) => {
                let sender = AnyActionSender::new(Box::new(data.event_sender.clone()));
                let handle = join_set.spawn(job(sender));
                if let Some(id) = cancel_id {
                    cancellation.register(id, handle);
                }
            }
        }
    }

    ControlFlow::Continue(())
}

impl<State, Action> ChangeObserver for StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    fn observe(&self) -> watch::Receiver<u64> {
        match self.data.redraw_sender.read().as_ref() {
            Some(sender) => sender.subscribe(),
            None => {
                // Already quit: hand back a receiver that is closed from the
                // outset, so callers observe termination instead of hanging.
                let (sender, receiver) = watch::channel(0);
                drop(sender);
                receiver
            }
        }
    }
}

impl<State, Action> ActionSender for StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    type SendableAction = Action;

    fn send(&self, action: Action) {
        if self.data.is_closed() {
            log::warn!("action sent to a store that has already quit; dropping");
            return;
        }
        self.data.event_sender.send(action);
    }
}

impl<State, Action> StateProvider for StoreEngine<State, Action>
where
    Action: Send + 'static,
    State: Send + Sync + 'static,
{
    type State = State;

    fn state(&self) -> BorrowedState<'_, State> {
        // `read_recursive` rather than `read`: parking_lot's RwLock is
        // task-fair, so a waiting writer would block a second read taken on a
        // thread that already holds one. UI code routinely does exactly that,
        // holding a guard while nested draw calls take their own.
        parking_lot::RwLockReadGuard::map(self.data.state.read_recursive(), |s| s)
    }
}
