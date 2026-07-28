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
#[macro_export]
macro_rules! case {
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
        assert_eq!(path.extract(Action::Child(ChildAction::Tick)), Ok(ChildAction::Tick));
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

    #[test]
    fn usable_in_const_position() {
        const PATH: CasePath<Action, ChildAction> = case!(Action::Child);
        assert_eq!(PATH.embed(ChildAction::Tick), Action::Child(ChildAction::Tick));
    }
}
