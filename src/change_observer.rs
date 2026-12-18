use tokio::sync::watch;

/// Something that reports when the store has processed an action.
///
/// The payload is the generation: how many actions sent to the store, by
/// `send` or by an effect, it has reduced so far. A `watch` channel coalesces
/// updates and never lags, so an observer that falls behind simply sees the
/// latest generation rather than an error — there is no "lagged" case to
/// handle.
///
/// # When observers are told
///
/// Once an action has been reduced along with everything it set off through
/// [`Effect::send`](crate::Effect::send), so what an observer reads has
/// settled: it never sees an action half followed through.
///
/// Every action is followed by a notification, but not always one of its own.
/// An action sent on its own is told of at once. Actions that arrive faster
/// than they are reduced are worked through in turns: a turn goes on until
/// the queue is empty or a tenth of a millisecond has passed, and observers
/// are told after its first action and after its last. So however fast
/// actions pour in, an observer is woken a few thousand times a second at
/// most, and always once more when they stop.
///
/// # A notification does not promise the state changed
///
/// Telling a no-op action from a real one would mean comparing states, which
/// costs a deep clone on every action. The engine does not pay that, so it
/// notifies for both.
///
/// It means an action that reduces to nothing still wakes observers, so avoid
/// sending the store input it will certainly ignore. In a terminal UI the
/// usual culprit is mouse-motion events under `EnableMouseCapture`: filter
/// those at the event loop rather than letting them reach the reducer.
///
/// An observer that cares for one part of the state can ask to be told of
/// that part alone, with [`Store::observe_map`](crate::Store::observe_map).
/// There the comparison is of the part, which is cheap, and an action that
/// leaves it as it was wakes no one.
///
/// # When the store stops
///
/// The channel closes when the store quits, or stops for any other reason —
/// its last handle dropped, a reducer panicking. That is how an event loop
/// learns to shut down:
///
/// ```rust ignore
/// let mut changes = store.observe();
/// while changes.changed().await.is_ok() {
///     terminal.draw(|f| ui(f, &store.state()))?;
/// }
/// ```
pub trait ChangeObserver {
    fn observe(&self) -> watch::Receiver<u64>;
}

impl<T> ChangeObserver for std::sync::Arc<T>
where
    T: ChangeObserver,
{
    fn observe(&self) -> watch::Receiver<u64> {
        T::observe(self)
    }
}
