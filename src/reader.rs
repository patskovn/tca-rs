//! A store read by a view: woken by a change to what it read, and by
//! nothing else.

use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use tokio::sync::watch;

use crate::engine::Watch;
use crate::observer::{Observer, RecvError};
use crate::recording::{self, Reads};
use crate::state_provider::BorrowedState;
use crate::store::Store;

/// What was read through a reader since it last told of a change. Sorted,
/// and each once.
type Read = Arc<parking_lot::Mutex<Vec<u64>>>;

/// Reads a store's state, and tells when what it read has changed.
///
/// It notes every [`Tracked`](crate::Tracked) value that is read while the
/// state is borrowed from it, and [`changed`](Reader::changed) waits for
/// one of them to be written. Nothing says what a view depends on: reading
/// it does.
///
/// ```rust ignore
/// let mut reader = store.reader();
/// loop {
///     draw(&reader.state());           // what `draw` reads is noted
///     reader.changed().await?;         // one of them was written
/// }
/// ```
///
/// # What it is woken by
///
/// Tracked values, and those alone. What is read that is not in a
/// `Tracked` is put down to the nearest `Tracked` it was reached through,
/// the store's own scope included. If there is none, nothing tells of it:
/// keep in a `Tracked` whatever a view is to be woken by.
///
/// A value is written when it is borrowed to be changed, changed or not.
/// [`Tracked::set`](crate::Tracked::set) borrows it only when the new value
/// differs.
///
/// What was read is forgotten each time a change is told of, and noted
/// afresh the next time the state is read. So a view that is not being
/// drawn is told once, and then left alone until it is drawn again.
pub struct Reader<State, Action>
where
    State: Send + Sync + 'static,
    Action: Send + 'static,
{
    store: Store<State, Action>,
    read: Read,
    changes: Observer<u64>,
}

impl<State, Action> Reader<State, Action>
where
    State: Send + Sync + 'static,
    Action: Send + 'static,
{
    pub(crate) fn new(store: Store<State, Action>) -> Self {
        recording::a_reader_was_made();
        let read = Read::default();
        let (changed, changes) = watch::channel(0u64);
        let engine = store.watch_reads(ReadCheck {
            read: read.clone(),
            changed,
        });
        Self {
            store,
            read,
            changes: Observer::new(changes, engine),
        }
    }

    /// Borrows the state, and notes what is read of it for as long as it is
    /// borrowed.
    ///
    /// As with [`Store::state`], let go of it promptly, and never hold it
    /// across an `.await`.
    pub fn state(&self) -> Reading<'_, State> {
        // The way to the store's own part of the state. Of the tracked
        // values on it, the last is the nearest to what will be read.
        let way = Reads::begin(None);
        let state = self.store.state();
        let nearest = way.finish().pop();

        Reading {
            noting: Noting {
                reads: Some(Reads::begin(nearest)),
                read: &self.read,
            },
            state,
            here: PhantomData,
        }
    }

    /// The store this reads.
    pub fn store(&self) -> &Store<State, Action> {
        &self.store
    }

    /// Another end to wait on, for a task apart from whatever reads: as
    /// [`changed`](Reader::changed), on a channel of its own.
    pub fn changes(&self) -> Observer<u64> {
        self.changes.clone()
    }

    /// Waits for something that was read to be written. An error once the
    /// store has stopped.
    pub async fn changed(&mut self) -> Result<(), RecvError> {
        self.changes.changed().await
    }
}

/// The state, borrowed from a [`Reader`]. What is read of it is noted.
pub struct Reading<'a, State> {
    // Before `state`, to be dropped first: what was read is handed over
    // while the state cannot yet be written.
    noting: Noting<'a>,
    state: BorrowedState<'a, State>,
    /// Let go of on the thread that borrowed it, which is the one noted.
    here: PhantomData<*const ()>,
}

impl<State> Deref for Reading<'_, State> {
    type Target = State;

    fn deref(&self) -> &State {
        let _ = &self.noting;
        &self.state
    }
}

struct Noting<'a> {
    reads: Option<Reads>,
    read: &'a Read,
}

impl Drop for Noting<'_> {
    fn drop(&mut self) {
        let Some(reads) = self.reads.take() else {
            return;
        };
        let mut new = reads.finish();
        if new.is_empty() {
            return;
        }
        let mut read = self.read.lock();
        read.append(&mut new);
        read.sort_unstable();
        read.dedup();
    }
}

/// What the engine asks, after each action, on a reader's behalf.
pub(crate) struct ReadCheck {
    read: Read,
    changed: watch::Sender<u64>,
}

impl<State> Watch<State> for ReadCheck {
    fn gone(&self) -> bool {
        self.changed.is_closed()
    }

    fn look(&mut self, _: &State) {}

    fn written(&mut self, written: &[u64]) {
        let told = {
            let mut read = self.read.lock();
            let told = recording::overlap(&read, written);
            if told {
                read.clear();
            }
            told
        };
        if told {
            self.changed.send_modify(|changes| *changes += 1);
        }
    }
}
