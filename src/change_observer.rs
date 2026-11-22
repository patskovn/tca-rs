use tokio::sync::watch;

/// Something that reports when the store has processed an action.
///
/// The payload is a monotonically increasing generation counter. A `watch`
/// channel coalesces updates and never lags, so an observer that falls behind
/// simply sees the latest generation rather than an error — there is no
/// "lagged" case to handle.
///
/// # A notification does not promise the state changed
///
/// Telling a no-op action from a real one would mean comparing states, which
/// costs a deep clone on every action. The engine does not pay that, so it
/// notifies once per processed action either way.
///
/// For most inputs this is cheaper than the alternative — one notification per
/// external action, rather than one per internal dispatch hop. But it means an
/// action that reduces to nothing still wakes observers, so avoid sending the
/// store input it will certainly ignore. In a terminal UI the usual culprit is
/// mouse-motion events under `EnableMouseCapture`: filter those at the event
/// loop rather than letting them reach the reducer.
///
/// The channel closes when the store quits, which is how an event loop learns
/// to shut down:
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
