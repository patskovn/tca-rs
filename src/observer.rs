//! What `observe` and `observe_map` return: a Tokio `watch` receiver that
//! keeps count of the values borrowed from it.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::ops::Deref;

use tokio::sync::watch;
pub use tokio::sync::watch::error::RecvError;

thread_local! {
    /// The stores whose observers this thread has a value borrowed from,
    /// once for each borrow.
    static BORROWED: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Whether this thread has a value borrowed from an observer of `store`.
pub(crate) fn borrowed_here(store: u64) -> bool {
    BORROWED.with(|borrowed| borrowed.borrow().contains(&store))
}

/// Tells when a store's state, or a part of it, has changed, and holds the
/// latest value told of.
///
/// It is a Tokio [`watch`] receiver, and is used as one. It coalesces
/// updates and never lags: an observer that falls behind sees the latest
/// value. It needs no Tokio runtime.
///
/// # Do not send while borrowing
///
/// [`Store::send`](crate::Store::send) may reduce its action before it
/// returns, and then tells observers before it returns, which waits for
/// every value borrowed from them to be let go of. Called by the thread
/// that holds one, it would wait for ever. So it panics.
///
/// ```rust ignore
/// let count = counts.borrow();
/// store.send(Action::Seen(*count)); // Panics: `count` is still held.
///
/// let count = *counts.borrow();
/// store.send(Action::Seen(count)); // Fine.
/// ```
#[derive(Debug)]
pub struct Observer<T> {
    changes: watch::Receiver<T>,
    /// The engine it was made by.
    store: u64,
}

impl<T> Clone for Observer<T> {
    fn clone(&self) -> Self {
        Self {
            changes: self.changes.clone(),
            store: self.store,
        }
    }
}

impl<T> Observer<T> {
    pub(crate) fn new(changes: watch::Receiver<T>, store: u64) -> Self {
        Self { changes, store }
    }

    /// The latest value. Let go of it promptly: while it is held the store
    /// cannot tell of the next.
    pub fn borrow(&self) -> Borrowed<'_, T> {
        Borrowed::new(self.changes.borrow(), self.store)
    }

    /// The latest value, marked as seen: [`changed`](Self::changed) then
    /// waits for the next.
    pub fn borrow_and_update(&mut self) -> Borrowed<'_, T> {
        Borrowed::new(self.changes.borrow_and_update(), self.store)
    }

    /// Whether there is a value this has not seen. An error once the store
    /// has stopped.
    pub fn has_changed(&self) -> Result<bool, RecvError> {
        self.changes.has_changed()
    }

    /// Marks the latest value as seen.
    pub fn mark_unchanged(&mut self) {
        self.changes.mark_unchanged();
    }

    /// Waits for a value this has not seen, and marks it as seen. An error
    /// once the store has stopped.
    pub async fn changed(&mut self) -> Result<(), RecvError> {
        self.changes.changed().await
    }

    /// Waits for a value that `wanted` holds for, starting with the latest.
    pub async fn wait_for(
        &mut self,
        wanted: impl FnMut(&T) -> bool,
    ) -> Result<Borrowed<'_, T>, RecvError> {
        let store = self.store;
        let value = self.changes.wait_for(wanted).await?;
        Ok(Borrowed::new(value, store))
    }
}

/// A value borrowed from an [`Observer`].
#[derive(Debug)]
pub struct Borrowed<'a, T> {
    value: watch::Ref<'a, T>,
    store: u64,
    /// Let go of on the thread that borrowed it, which is the one counted.
    here: PhantomData<*const ()>,
}

impl<'a, T> Borrowed<'a, T> {
    fn new(value: watch::Ref<'a, T>, store: u64) -> Self {
        BORROWED.with(|borrowed| borrowed.borrow_mut().push(store));
        Self {
            value,
            store,
            here: PhantomData,
        }
    }
}

impl<T> Deref for Borrowed<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> Drop for Borrowed<'_, T> {
    fn drop(&mut self) {
        // Not there if the thread is ending and its count has gone already.
        let _ = BORROWED.try_with(|borrowed| {
            let mut borrowed = borrowed.borrow_mut();
            if let Some(at) = borrowed.iter().rposition(|store| *store == self.store) {
                borrowed.swap_remove(at);
            }
        });
    }
}
