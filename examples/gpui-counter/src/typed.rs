//! Text that a field and a reducer both have a say in.

/// The text of a field, as the store holds it.
///
/// A text field keeps its own text: it has to, to take a keystroke without
/// waiting for anyone. The store is told of each edit with an action, and
/// that action is reduced a moment later. So for that moment the field is
/// ahead of the store, and a view that copied the store's text back into
/// the field whenever the two differed would undo what was just typed.
///
/// What the view needs to know is whether the store has caught up. This
/// counts the edits the store has reduced, the view counts the edits it has
/// sent, and while the store's count is the lower one its text is old news.
/// Once they agree, the store's text is the text: if a reducer has set it
/// to something else, the field follows.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Typed {
    text: String,
    edits: u64,
}

impl Typed {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// How many edits made in the field have been reduced.
    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// The field was edited, and holds `text` now. For the action the view
    /// sends on every change.
    pub fn typed(&mut self, text: String) {
        self.text = text;
        self.edits += 1;
    }

    /// The reducer's own change to the text. The field will follow.
    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
    }
}
