use gpui::InteractiveElement;

/// A name for a test to find an element by: where it was drawn is what
/// `debug_bounds(name)` gives.
///
/// It is GPUI's `debug_selector`, for a name that is written out. That one
/// takes a closure, so that a name which has to be worked out is worked
/// out only where it will be read: selectors are kept in tests, and not in
/// the application as it is shipped. A name written out costs nothing to
/// begin with.
///
/// It is not the element's id. That is for GPUI, and comes from `here!()`.
pub trait Named: InteractiveElement + Sized {
    fn named(self, name: &'static str) -> Self {
        self.debug_selector(|| name.into())
    }
}

impl<Element: InteractiveElement> Named for Element {}
