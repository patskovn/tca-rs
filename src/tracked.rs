use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::recording;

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
    mark: Mark,
}

/// What a tracked value is known by. Apart from the value, so that the
/// value can be moved out of a `Tracked` while this is dropped.
struct Mark {
    /// The same for as long as the value lives, and for its clones: what a
    /// [`Reader`](crate::Reader) notes it by.
    id: u64,
    revision: u64,
}

impl Mark {
    fn new() -> Self {
        Self {
            id: next_revision(),
            revision: next_revision(),
        }
    }
}

impl Drop for Mark {
    /// A value that is replaced or removed is gone without being borrowed.
    /// What read it is to hear of that too.
    fn drop(&mut self) {
        recording::wrote(self.id);
    }
}

impl<T> Tracked<T> {
    pub fn new(value: T) -> Self {
        Self {
            value,
            mark: Mark::new(),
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
        self.mark.revision
    }

    /// Unwraps the value.
    /// The value, to hand on to what will write to parts of it that are
    /// tracked themselves: a child's reducer. The revision moves, and
    /// readers are not told that this was written.
    pub(crate) fn pass_through(&mut self) -> &mut T {
        self.mark.revision = next_revision();
        &mut self.value
    }

    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        recording::read(self.mark.id);
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.mark.revision = next_revision();
        recording::wrote(self.mark.id);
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
            mark: Mark {
                id: self.mark.id,
                revision: self.mark.revision,
            },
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

impl<T> Tracked<T> {
    /// A copy of the value: `state.count.get()` for `*state.count`.
    pub fn get(&self) -> T
    where
        T: Copy,
    {
        **self
    }

    /// Makes the value `value`, if it is not already. Whether it was
    /// changed.
    ///
    /// Unlike `*tracked = value`, this leaves the revision alone when there
    /// is nothing to change, so nothing watching is woken for it.
    pub fn set(&mut self, value: T) -> bool
    where
        T: PartialEq,
    {
        if self.value == value {
            return false;
        }
        **self = value;
        true
    }

    /// Puts `value` in the value's place, and gives back what was there.
    pub fn replace(&mut self, value: T) -> T {
        std::mem::replace(&mut **self, value)
    }

    /// Takes the value, leaving its default behind.
    pub fn take(&mut self) -> T
    where
        T: Default,
    {
        std::mem::take(&mut **self)
    }
}

/// Compared with a bare value: `state.tab == Tab::Notes`.
impl<T: PartialEq> PartialEq<T> for Tracked<T> {
    fn eq(&self, other: &T) -> bool {
        **self == *other
    }
}

impl<T: PartialOrd> PartialOrd for Tracked<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        (**self).partial_cmp(&**other)
    }
}

impl<T: PartialOrd> PartialOrd<T> for Tracked<T> {
    fn partial_cmp(&self, other: &T) -> Option<std::cmp::Ordering> {
        (**self).partial_cmp(other)
    }
}

impl<T: Ord> Ord for Tracked<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (**self).cmp(&**other)
    }
}

impl<T: std::hash::Hash> std::hash::Hash for Tracked<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

impl<T: fmt::Display> fmt::Display for Tracked<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<T> AsRef<T> for Tracked<T> {
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T> AsMut<T> for Tracked<T> {
    fn as_mut(&mut self) -> &mut T {
        self
    }
}

/// `for item in &state.items`.
impl<'a, T> IntoIterator for &'a Tracked<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (**self).into_iter()
    }
}

/// `for item in &mut state.items`. It counts as a change, as any mutable
/// borrow does.
impl<'a, T> IntoIterator for &'a mut Tracked<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&mut **self).into_iter()
    }
}

/// `state.count += 1`, and the like: an assigning operator does not look
/// through to the value by itself.
macro_rules! assigning {
    ($($operator:ident $method:ident),* $(,)?) => {$(
        impl<T, Rhs> std::ops::$operator<Rhs> for Tracked<T>
        where
            T: std::ops::$operator<Rhs>,
        {
            fn $method(&mut self, rhs: Rhs) {
                (**self).$method(rhs);
            }
        }
    )*};
}

assigning! {
    AddAssign add_assign,
    SubAssign sub_assign,
    MulAssign mul_assign,
    DivAssign div_assign,
    RemAssign rem_assign,
    BitAndAssign bitand_assign,
    BitOrAssign bitor_assign,
    BitXorAssign bitxor_assign,
    ShlAssign shl_assign,
    ShrAssign shr_assign,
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

    #[test]
    fn an_assigning_operator_reaches_the_value() {
        let mut count = Tracked::new(5i64);
        let before = count.revision();

        count += 2;
        count *= 3;
        count -= 1;

        assert_eq!(count, 20);
        assert_ne!(count.revision(), before);
    }

    #[test]
    fn it_is_compared_and_ordered_with_a_bare_value() {
        let count = Tracked::new(5);

        assert!(count == 5 && count != 6);
        assert!(count > 4 && count < Tracked::new(6));
        assert_eq!(count.get(), 5);
        assert_eq!(count.to_string(), "5");
    }

    #[test]
    fn setting_a_value_to_what_it_is_leaves_the_revision_alone() {
        let mut name = Tracked::new(String::from("a"));
        let before = name.revision();

        assert!(!name.set("a".into()));
        assert_eq!(name.revision(), before);

        assert!(name.set("b".into()));
        assert_ne!(name.revision(), before);
        assert_eq!(name, String::from("b"));
    }

    #[test]
    fn a_value_can_be_taken_and_replaced() {
        let mut name = Tracked::new(String::from("a"));

        assert_eq!(name.replace("b".into()), "a");
        assert_eq!(name.take(), "b");
        assert_eq!(*name, "");
    }

    #[test]
    fn it_is_looped_over_as_the_value_is() {
        let mut list = Tracked::new(vec![1, 2, 3]);
        let before = list.revision();

        let mut sum = 0;
        for item in &list {
            sum += item;
        }
        assert_eq!((sum, list.revision()), (6, before));

        for item in &mut list {
            *item *= 2;
        }
        assert_eq!(*list, [2, 4, 6]);
        assert_ne!(list.revision(), before);
    }
}
