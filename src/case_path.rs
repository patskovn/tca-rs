/// A bidirectional path to a single case of an enum: it can `extract` the
/// payload out of a parent value, and `embed` a payload back into one.
///
/// Rust has no first-class case paths, so a `CasePath` is a pair of function
/// pointers. Function pointers (rather than generic closures) keep `CasePath`
/// `Copy`, keep it usable in `const` position, and let [`embed`] be handed
/// straight to [`crate::Effect::map`], which requires
/// `Fn(A) -> B + Send + Sync + 'static`.
///
/// You will almost always build one with the [`case!`](crate::case) macro
/// rather than by hand:
///
/// ```rust
/// # use tca::{case, CasePath};
/// #[derive(Debug)]
/// enum ChildAction { Tick }
///
/// #[derive(Debug)]
/// enum Action {
///     Child(ChildAction),
///     Other(u32),
/// }
///
/// let path: CasePath<Action, ChildAction> = case!(Action::Child);
///
/// // Matching payloads are extracted...
/// assert!(path.extract(Action::Child(ChildAction::Tick)).is_ok());
/// // ...and non-matching values are handed back untouched.
/// assert!(path.extract(Action::Other(7)).is_err());
/// ```
///
/// [`embed`]: CasePath::embed
pub struct CasePath<Parent, Child> {
    extract: fn(Parent) -> Result<Child, Parent>,
    embed: fn(Child) -> Parent,
}

impl<Parent, Child> CasePath<Parent, Child> {
    /// Builds a case path from an extract/embed pair.
    ///
    /// Prefer the [`case!`](crate::case) macro, which derives both halves from
    /// a single variant path and cannot get them out of sync.
    pub const fn new(
        extract: fn(Parent) -> Result<Child, Parent>,
        embed: fn(Child) -> Parent,
    ) -> Self {
        Self { extract, embed }
    }

    /// Pulls the child payload out of `parent`, handing `parent` back
    /// unchanged if it is a different case.
    ///
    /// The `Err` arm is what makes routing possible: a reducer that does not
    /// own an action must be able to return it so the next one can try.
    pub fn extract(&self, parent: Parent) -> Result<Child, Parent> {
        (self.extract)(parent)
    }

    /// Wraps a child payload back up into the parent case.
    pub fn embed(&self, child: Child) -> Parent {
        (self.embed)(child)
    }

    /// The raw embed function, for passing to [`crate::Effect::map`].
    pub fn embed_fn(&self) -> fn(Child) -> Parent {
        self.embed
    }
}

impl<Parent, Child> Clone for CasePath<Parent, Child> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Parent, Child> Copy for CasePath<Parent, Child> {}

impl<Parent, Child> std::fmt::Debug for CasePath<Parent, Child> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CasePath")
    }
}

/// Builds a [`CasePath`] from a single-payload enum variant.
///
/// `case!(Action::Child)` expands to a `CasePath<Action, ChildAction>` whose
/// `extract` matches the variant and whose `embed` is the variant's tuple
/// constructor. Deriving both halves from one path means they cannot disagree.
///
/// ```rust
/// # use tca::case;
/// #[derive(Debug, PartialEq)]
/// enum ChildAction { Tick }
///
/// #[derive(Debug, PartialEq)]
/// enum Action { Child(ChildAction) }
///
/// let path = case!(Action::Child);
/// assert_eq!(path.embed(ChildAction::Tick), Action::Child(ChildAction::Tick));
/// ```
///
/// The macro is `const`-compatible, so a case path can be stored in an
/// associated constant.
///
/// # Cases with more than one field
///
/// Name the fields, and the path is to a tuple of them. This is the shape
/// [`ForEach`](crate::ForEach) asks for, where an action carries the id of
/// the element it is meant for:
///
/// ```rust
/// # use tca::{case, CasePath};
/// # #[derive(Debug, PartialEq)]
/// # enum RowAction { Toggle }
/// #[derive(Debug, PartialEq)]
/// enum Action {
///     Row(u32, RowAction),
///     Renamed { row: u32, name: String },
/// }
///
/// let row: CasePath<Action, (u32, RowAction)> = case!(Action::Row(id, action));
/// assert_eq!(row.embed((7, RowAction::Toggle)), Action::Row(7, RowAction::Toggle));
///
/// let renamed: CasePath<Action, (u32, String)> = case!(Action::Renamed { row, name });
/// assert!(renamed.extract(Action::Row(7, RowAction::Toggle)).is_err());
/// ```
///
/// The names in a tuple case are only there to count the fields; those of a
/// struct case must be its fields, in the order the tuple should have them.
#[macro_export]
macro_rules! case {
    ($($segment:ident)::+ ( $($field:ident),+ $(,)? )) => {
        $crate::CasePath::new(
            |action| match action {
                $($segment)::+($($field),+) => ::core::result::Result::Ok(($($field),+)),
                #[allow(unreachable_patterns)]
                other => ::core::result::Result::Err(other),
            },
            |($($field),+)| $($segment)::+($($field),+),
        )
    };
    ($($segment:ident)::+ { $($field:ident),+ $(,)? }) => {
        $crate::CasePath::new(
            |action| match action {
                $($segment)::+ { $($field),+ } => ::core::result::Result::Ok(($($field),+)),
                #[allow(unreachable_patterns)]
                other => ::core::result::Result::Err(other),
            },
            |($($field),+)| $($segment)::+ { $($field),+ },
        )
    };
    ($variant:path) => {
        $crate::CasePath::new(
            |action| match action {
                $variant(inner) => ::core::result::Result::Ok(inner),
                // Unreachable when the enum has a single variant, which is a
                // perfectly ordinary shape for a child action type.
                #[allow(unreachable_patterns)]
                other => ::core::result::Result::Err(other),
            },
            $variant,
        )
    };
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum ChildAction {
        Tick,
    }

    #[derive(Debug, PartialEq)]
    enum Action {
        Child(ChildAction),
        Other(u32),
    }

    #[test]
    fn extracts_matching_case() {
        let path = case!(Action::Child);
        assert_eq!(
            path.extract(Action::Child(ChildAction::Tick)),
            Ok(ChildAction::Tick)
        );
    }

    #[test]
    fn returns_non_matching_value_untouched() {
        let path = case!(Action::Child);
        assert_eq!(path.extract(Action::Other(7)), Err(Action::Other(7)));
    }

    #[test]
    fn embed_round_trips() {
        let path = case!(Action::Child);
        let embedded = path.embed(ChildAction::Tick);
        assert_eq!(embedded, Action::Child(ChildAction::Tick));
        assert_eq!(path.extract(embedded), Ok(ChildAction::Tick));
    }

    #[derive(Debug, PartialEq)]
    enum Listed {
        Row(u32, ChildAction),
        Moved { from: u32, to: u32 },
        Cleared,
    }

    #[test]
    fn a_case_with_two_fields_is_a_path_to_their_tuple() {
        let path = case!(Listed::Row(id, action));
        assert_eq!(
            path.extract(Listed::Row(3, ChildAction::Tick)),
            Ok((3, ChildAction::Tick))
        );
        assert_eq!(path.extract(Listed::Cleared), Err(Listed::Cleared));
        assert_eq!(
            path.embed((3, ChildAction::Tick)),
            Listed::Row(3, ChildAction::Tick)
        );
    }

    #[test]
    fn a_case_with_named_fields_is_a_path_to_their_tuple() {
        let path = case!(Listed::Moved { from, to });
        assert_eq!(path.extract(Listed::Moved { from: 1, to: 2 }), Ok((1, 2)));
        assert_eq!(path.embed((1, 2)), Listed::Moved { from: 1, to: 2 });
        assert!(path.extract(Listed::Cleared).is_err());
    }

    #[test]
    fn a_case_with_fields_is_usable_in_const_position() {
        const ROW: CasePath<Listed, (u32, ChildAction)> = case!(Listed::Row(id, action));
        assert!(ROW.extract(Listed::Cleared).is_err());
    }

    #[test]
    fn usable_in_const_position() {
        const PATH: CasePath<Action, ChildAction> = case!(Action::Child);
        assert_eq!(
            PATH.embed(ChildAction::Tick),
            Action::Child(ChildAction::Tick)
        );
    }
}
