use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

/// Hands out revisions. One counter for the whole process, so that no two
/// values ever carry the same one: see [`Tracked::revision`].
static REVISIONS: AtomicU64 = AtomicU64::new(1);

fn next_revision() -> u64 {
    REVISIONS.fetch_add(1, Ordering::Relaxed)
}

/// A part of the state that knows when it may have changed.
///
/// It wraps a value and keeps a [`revision`](Tracked::revision) beside it,
/// which moves on every time the value is borrowed mutably. That makes "has
/// this changed?" a comparison of two numbers, whatever the size of the
/// value, which is what [`Store::observe_map`] needs to watch something too
/// big to clone and compare after every action:
///
/// ```rust
/// # use tca::{Effect, Store, Tracked, reducer_fn};
/// #[derive(Default)]
/// struct State {
///     messages: Tracked<Vec<String>>,
///     typing: bool,
/// }
/// # enum Action { Received(String), Typing(bool) }
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// # let store = Store::new(
/// #     reducer_fn(|state: &mut State, action: Action| {
/// #         match action {
/// #             Action::Received(message) => state.messages.push(message),
/// #             Action::Typing(typing) => state.typing = typing,
/// #         }
/// #         Effect::none()
/// #     }),
/// #     State::default(),
/// # );
///
/// // Told when the list is touched, and not when `typing` flips.
/// let mut messages = store.observe_map(|state: &State| state.messages.revision());
/// # store.send(Action::Typing(true));
/// # store.send(Action::Received("hello".into()));
/// # messages.changed().await.unwrap();
/// # assert_eq!(store.state().messages.len(), 1);
/// # }
/// ```
///
/// Reducers use it as they would the value itself: it dereferences to it.
///
/// # What counts as a change
///
/// Any mutable borrow, whether or not it went on to change anything. So an
/// action routed to a child through `|s| &mut s.child` moves the revision of
/// a tracked `child` even if the child ignores it. That errs on the side of
/// telling: a view may draw once more than it needed to, and never once
/// fewer.
///
/// # Equality
///
/// Two tracked values are equal when their values are. The revision is left
/// out, so [`TestStore`](crate::TestStore) expectations compare what the
/// state holds and not how many times it was touched on the way there.
///
/// [`Store::observe_map`]: crate::Store::observe_map
pub struct Tracked<T> {
    value: T,
    revision: u64,
}

impl<T> Tracked<T> {
    pub fn new(value: T) -> Self {
        Self {
            value,
            revision: next_revision(),
        }
    }

    /// A number that differs whenever the value may.
    ///
    /// It is unique to this value at this point in its history: it changes
    /// with every mutable borrow, and a freshly made `Tracked` never repeats
    /// the revision of another. So replacing the whole field with a new one
    /// is seen as a change too. A clone starts out with the revision of its
    /// original, being the same value.
    ///
    /// The numbers mean nothing beyond being different: do not read an order
    /// or a count into them.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Unwraps the value.
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.revision = next_revision();
        &mut self.value
    }
}

impl<T> From<T> for Tracked<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: Default> Default for Tracked<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Clone> Clone for Tracked<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            revision: self.revision,
        }
    }
}

impl<T: PartialEq> PartialEq for Tracked<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Eq> Eq for Tracked<T> {}

impl<T: fmt::Debug> fmt::Debug for Tracked<T> {
    /// Shows the value alone, so a failed [`TestStore`](crate::TestStore)
    /// expectation prints the state as it was written.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(f)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn reading_leaves_the_revision_alone() {
        let list = Tracked::new(vec![1, 2, 3]);
        let before = list.revision();

        assert_eq!(list.len(), 3);
        assert_eq!(list[0], 1);

        assert_eq!(list.revision(), before);
    }

    #[test]
    fn a_mutable_borrow_moves_the_revision() {
        let mut list = Tracked::new(vec![1]);
        let before = list.revision();

        list.push(2);

        assert_ne!(list.revision(), before);
        assert_eq!(*list, [1, 2]);
    }

    /// A field replaced outright must not look like the one it replaced,
    /// though neither was ever borrowed mutably.
    #[test]
    fn a_new_value_never_repeats_the_revision_of_another() {
        let first = Tracked::new(Vec::<u8>::new());
        let second = Tracked::new(Vec::<u8>::new());
        let third: Tracked<Vec<u8>> = Tracked::default();

        assert_ne!(first.revision(), second.revision());
        assert_ne!(second.revision(), third.revision());
    }

    #[test]
    fn a_clone_is_the_same_value_until_one_of_them_changes() {
        let original = Tracked::new(String::from("a"));
        let mut copy = original.clone();
        assert_eq!(copy.revision(), original.revision());

        copy.push('b');

        assert_ne!(copy.revision(), original.revision());
    }

    #[test]
    fn equality_is_of_the_values() {
        let mut touched = Tracked::new(5);
        *touched += 0;

        assert_eq!(touched, Tracked::new(5));
        assert_ne!(touched, Tracked::new(6));
    }

    #[test]
    fn debug_shows_the_value_alone() {
        assert_eq!(format!("{:?}", Tracked::new(vec![1, 2])), "[1, 2]");
    }
}
