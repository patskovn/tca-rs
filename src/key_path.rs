use crate::tracked::Tracked;

/// A path to one part of a value: it can borrow the part out of the whole,
/// shared or mutably.
///
/// Rust has no key paths, so a `KeyPath` is a pair of function pointers, as
/// a [`CasePath`](crate::CasePath) is. Between them the two say where a
/// child feature sits in its parent: the key path finds its state, and the
/// case path its actions. The reducer needs the state mutably
/// ([`Scope::at`](crate::Scope::at)) and the store needs it shared
/// ([`Store::scope_at`](crate::Store::scope_at)); one key path serves both.
///
/// Build one with the [`path!`](crate::path) macro:
///
/// ```rust
/// # use tca::{path, KeyPath};
/// #[derive(Default)]
/// struct Settings { volume: u8 }
///
/// #[derive(Default)]
/// struct State { settings: Settings }
///
/// let volume: KeyPath<State, u8> = path!(State.settings.volume);
///
/// let mut state = State::default();
/// *volume.get_mut(&mut state) = 7;
/// assert_eq!(*volume.get(&state), 7);
/// ```
pub struct KeyPath<Root, Value> {
    get: fn(&Root) -> &Value,
    get_mut: fn(&mut Root) -> &mut Value,
}

impl<Root, Value> KeyPath<Root, Value> {
    /// Builds a key path from the two borrows.
    ///
    /// Prefer the [`path!`](crate::path) macro, which writes both from one
    /// path, so that they cannot lead to different places.
    pub const fn new(get: fn(&Root) -> &Value, get_mut: fn(&mut Root) -> &mut Value) -> Self {
        Self { get, get_mut }
    }

    /// Borrows the part out of `root`.
    pub fn get<'a>(&self, root: &'a Root) -> &'a Value {
        (self.get)(root)
    }

    /// Borrows the part out of `root`, to change it.
    pub fn get_mut<'a>(&self, root: &'a mut Root) -> &'a mut Value {
        (self.get_mut)(root)
    }

    /// The shared borrow as a function, for what takes one:
    /// [`Store::scope`](crate::Store::scope), or
    /// [`Store::observe_map`](crate::Store::observe_map) after a clone.
    pub const fn get_fn(&self) -> fn(&Root) -> &Value {
        self.get
    }

    /// The mutable borrow as a function, for what takes one:
    /// [`Scope::new`](crate::Scope::new).
    pub const fn get_mut_fn(&self) -> fn(&mut Root) -> &mut Value {
        self.get_mut
    }
}

impl<Root, Value> Clone for KeyPath<Root, Value> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Root, Value> Copy for KeyPath<Root, Value> {}

impl<Root, Value> std::fmt::Debug for KeyPath<Root, Value> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyPath")
    }
}

/// A key path to a child's state, as [`Scope::at`](crate::Scope::at) and
/// [`Store::scope_at`](crate::Store::scope_at) take one.
///
/// There are two: a path to the child's state itself, and a path to the
/// child's state held in a [`Tracked`], as every field of a
/// [`state`](macro@crate::state) is. Both give a reducer and a store for
/// the child's own state type: the `Tracked` is seen through.
///
/// It cannot be implemented outside this crate.
pub trait ChildPath<Parent, Child>: sealed::Sealed + Copy + Send + Sync + 'static {
    /// Borrows the child's state out of its parent's.
    #[doc(hidden)]
    fn child<'a>(&self, parent: &'a Parent) -> &'a Child;

    /// How a reducer reaches the child's state.
    #[doc(hidden)]
    fn child_mut(self) -> ChildMut<Parent, Child>;
}

/// How a reducer reaches a child's state: see [`ChildPath`].
#[doc(hidden)]
pub enum ChildMut<Parent, Child> {
    Plain(fn(&mut Parent) -> &mut Child),
    Tracked(fn(&mut Parent) -> &mut Tracked<Child>),
}

mod sealed {
    pub trait Sealed {}
    impl<Root, Value> Sealed for super::KeyPath<Root, Value> {}
}

impl<Parent: 'static, Child: 'static> ChildPath<Parent, Child> for KeyPath<Parent, Child> {
    fn child<'a>(&self, parent: &'a Parent) -> &'a Child {
        (self.get)(parent)
    }

    fn child_mut(self) -> ChildMut<Parent, Child> {
        ChildMut::Plain(self.get_mut)
    }
}

impl<Parent: 'static, Child: 'static> ChildPath<Parent, Child> for KeyPath<Parent, Tracked<Child>> {
    fn child<'a>(&self, parent: &'a Parent) -> &'a Child {
        (self.get)(parent)
    }

    fn child_mut(self) -> ChildMut<Parent, Child> {
        ChildMut::Tracked(self.get_mut)
    }
}

/// Builds a [`KeyPath`] from a type and the fields that lead to a part of it.
///
/// `path!(State.child)` expands to a `KeyPath<State, ChildState>` that
/// borrows `child` out of a `State`. Both borrows come from the one path, so
/// they cannot disagree.
///
/// ```rust
/// # use tca::path;
/// struct Child { count: u32 }
/// struct State { child: Child, pair: (u8, Child) }
///
/// let state = State { child: Child { count: 1 }, pair: (2, Child { count: 3 }) };
///
/// // One field, several, and the fields of a tuple.
/// assert_eq!(path!(State.child).get(&state).count, 1);
/// assert_eq!(*path!(State.child.count).get(&state), 1);
/// assert_eq!(*path!(State.pair.0).get(&state), 2);
/// assert_eq!(*path!(State.pair.1.count).get(&state), 3);
/// ```
///
/// The type can be a path to one, `path!(app::State.child)`. A type that is
/// more than a path, one with parameters for instance, goes in angle
/// brackets: `path!(<Page<Row>>.rows)`.
///
/// The macro is `const`-compatible, so a key path can be stored in an
/// associated constant, beside the [`case!`](crate::case) it goes with.
///
/// # What it cannot say
///
/// A key path is to something that is always there. For a child that may be
/// absent, an `Option` field or one case of an enum, write the function
/// [`Scope::optional`](crate::Scope::optional) and
/// [`Store::scope_if_some`](crate::Store::scope_if_some) ask for. The same
/// goes for anything worked out rather than borrowed: an element of a
/// collection, a method's result.
#[macro_export]
macro_rules! path {
    (< $root:ty > $(. $field:tt)+) => {
        $crate::KeyPath::<$root, _>::new(
            |root: &$root| &root $(. $field)+,
            |root: &mut $root| &mut root $(. $field)+,
        )
    };
    ($($root:ident)::+ $(. $field:tt)+) => {
        $crate::path!(< $($root)::+ > $(. $field)+)
    };
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Debug, Default, PartialEq)]
    struct Leaf {
        count: u32,
    }

    #[derive(Debug, Default, PartialEq)]
    struct State {
        name: String,
        leaf: Leaf,
        pair: (u8, Leaf),
        nested: ((u8, u16), u32),
    }

    #[derive(Debug, Default, PartialEq)]
    struct Page<T> {
        rows: Vec<T>,
    }

    mod elsewhere {
        #[derive(Default)]
        pub struct Deep {
            pub value: i64,
        }
    }

    #[test]
    fn borrows_a_field() {
        let state = State {
            name: "a".into(),
            ..State::default()
        };
        assert_eq!(path!(State.name).get(&state), "a");
    }

    #[test]
    fn what_is_written_through_it_is_read_back_through_it() {
        let path = path!(State.leaf);
        let mut state = State::default();
        path.get_mut(&mut state).count = 4;
        assert_eq!(path.get(&state), &Leaf { count: 4 });
        assert_eq!(state.leaf.count, 4);
    }

    #[test]
    fn leads_through_several_fields() {
        let path: KeyPath<State, u32> = path!(State.leaf.count);
        let mut state = State::default();
        *path.get_mut(&mut state) += 2;
        assert_eq!(state.leaf.count, 2);
    }

    #[test]
    fn leads_through_the_fields_of_a_tuple() {
        let mut state = State::default();
        *path!(State.pair.0).get_mut(&mut state) = 9;
        path!(State.pair.1).get_mut(&mut state).count = 8;
        *path!(State.pair.1.count).get_mut(&mut state) += 1;
        assert_eq!(state.pair, (9, Leaf { count: 9 }));
    }

    #[test]
    fn leads_through_a_tuple_in_a_tuple() {
        let mut state = State::default();
        *path!(State.nested.0.1).get_mut(&mut state) = 5;
        assert_eq!(state.nested, ((0, 5), 0));
    }

    #[test]
    fn the_type_can_be_a_path_to_one() {
        let mut deep = elsewhere::Deep::default();
        *path!(elsewhere::Deep.value).get_mut(&mut deep) = -1;
        assert_eq!(*path!(self::elsewhere::Deep.value).get(&deep), -1);
    }

    #[test]
    fn a_type_with_parameters_goes_in_angle_brackets() {
        let path = path!(<Page<u8>>.rows);
        let mut page = Page::default();
        path.get_mut(&mut page).push(1);
        assert_eq!(path.get(&page), &[1]);
    }

    #[test]
    fn the_functions_are_those_of_the_path() {
        let path = path!(State.leaf.count);
        let mut state = State::default();
        *(path.get_mut_fn())(&mut state) = 3;
        assert_eq!(*(path.get_fn())(&state), 3);
    }

    #[test]
    fn usable_in_const_position() {
        const COUNT: KeyPath<State, u32> = path!(State.leaf.count);
        let state = State::default();
        assert_eq!(*COUNT.get(&state), 0);
    }

    #[test]
    fn is_copied_rather_than_moved() {
        let path = path!(State.name);
        let copy = path;
        let state = State::default();
        assert_eq!(path.get(&state), copy.get(&state));
    }
}
