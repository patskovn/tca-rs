//! Which tracked values are read, and which are written.
//!
//! A [`Tracked`](crate::Tracked) says so here each time it is borrowed. A
//! [`Reader`](crate::Reader) keeps what was read while it lent the state
//! out, and the engine keeps what a reducer wrote, so that after an action
//! it wakes the readers of what was written and no others.
//!
//! Both are kept by thread: a reader reads on one thread, and a reducer
//! runs on one.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once any reader has been made, and never unset. Until then no write
/// is kept: a store no one reads this way pays one load an action.
static READERS: AtomicBool = AtomicBool::new(false);

thread_local! {
    static READING: Cell<bool> = const { Cell::new(false) };
    /// A list for each [`Reads`] that is open, the latest last. A read goes
    /// to the latest.
    static READS: RefCell<Vec<(u64, Vec<u64>)>> = const { RefCell::new(Vec::new()) };
    static NEXT_READS: Cell<u64> = const { Cell::new(0) };
    static WRITING: Cell<bool> = const { Cell::new(false) };
    static WRITES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn a_reader_was_made() {
    READERS.store(true, Ordering::Relaxed);
}

/// Called by a tracked value when it is borrowed.
#[inline]
pub(crate) fn read(id: u64) {
    // `try_with`: a value may be read as its thread is ending.
    if READING.try_with(Cell::get).unwrap_or(false) {
        let _ = READS.try_with(|reads| {
            if let Some((_, reads)) = reads.borrow_mut().last_mut()
                && reads.last() != Some(&id)
            {
                reads.push(id);
            }
        });
    }
}

/// Called by a tracked value when it is borrowed to be changed, and when it
/// is dropped: what read it is to hear that it has gone.
#[inline]
pub(crate) fn wrote(id: u64) {
    if WRITING.try_with(Cell::get).unwrap_or(false) {
        let _ = WRITES.try_with(|writes| {
            let mut writes = writes.borrow_mut();
            if writes.last() != Some(&id) {
                writes.push(id);
            }
        });
    }
}

/// Keeps what this thread reads until it is finished.
pub(crate) struct Reads(u64);

impl Reads {
    pub(crate) fn begin(with: Option<u64>) -> Self {
        let token = NEXT_READS.with(|next| next.replace(next.get() + 1));
        READS.with(|reads| reads.borrow_mut().push((token, with.into_iter().collect())));
        READING.with(|reading| reading.set(true));
        Self(token)
    }

    /// What was read, in the order it was read.
    pub(crate) fn finish(self) -> Vec<u64> {
        self.take()
    }

    fn take(&self) -> Vec<u64> {
        READS
            .try_with(|reads| {
                let mut reads = reads.borrow_mut();
                // Not always the latest: two may be open, and the first
                // finished first.
                let at = reads.iter().position(|(token, _)| *token == self.0);
                let read = at.map(|at| reads.remove(at).1).unwrap_or_default();
                let _ = READING.try_with(|reading| reading.set(!reads.is_empty()));
                read
            })
            .unwrap_or_default()
    }
}

impl Drop for Reads {
    fn drop(&mut self) {
        self.take();
    }
}

/// Keeps what this thread writes until it is finished: the engine, around a
/// reducer.
pub(crate) struct Writes {
    on: bool,
}

impl Writes {
    pub(crate) fn begin() -> Self {
        let on = READERS.load(Ordering::Relaxed);
        if on {
            WRITING.with(|writing| writing.set(true));
        }
        Self { on }
    }

    /// Moves what was written onto the end of `written`.
    pub(crate) fn finish(self, written: &mut Vec<u64>) {
        if self.on {
            WRITES.with(|writes| written.append(&mut writes.borrow_mut()));
        }
    }
}

impl Drop for Writes {
    fn drop(&mut self) {
        if self.on {
            let _ = WRITING.try_with(|writing| writing.set(false));
            let _ = WRITES.try_with(|writes| writes.borrow_mut().clear());
        }
    }
}

/// Whether two sorted lists have a number in common.
pub(crate) fn overlap(mut left: &[u64], mut right: &[u64]) -> bool {
    while let (Some(first), Some(second)) = (left.first(), right.first()) {
        match first.cmp(second) {
            std::cmp::Ordering::Less => left = &left[1..],
            std::cmp::Ordering::Greater => right = &right[1..],
            std::cmp::Ordering::Equal => return true,
        }
    }
    false
}
