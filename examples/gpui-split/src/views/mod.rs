//! The views: one for each feature. The window's lays the two screens side
//! by side, and the right screen's holds the list's.
//!
//! Every view is built the same way. It holds a store scoped to its
//! feature, as a `ViewStore`, and `render` reads the state from it. What
//! `render` reads is what the view is drawn again for: the features keep
//! their fields in `Tracked`, and the store notes which of them were read.
//!
//! Reading it there is free: the store's loop runs on the main thread, as
//! `render` does, so the reducer is never waiting for `render` to finish.

mod app_view;
mod bind_input;
mod counter_view;
mod here;
mod named;
mod notes_view;
mod page_view;
mod root_view;
mod rows_view;
mod sending;
mod text_field;
mod todo_list_view;
mod todos_view;
mod view_store;

pub use app_view::AppView;
pub use counter_view::CounterView;
pub use notes_view::NotesView;
pub use page_view::PageView;
pub use root_view::RootView;
pub use rows_view::RowsView;
pub use todo_list_view::TodoListView;
pub use todos_view::TodosView;
