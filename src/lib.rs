//! The Composable Architecture — a library for building applications in a
//! consistent and understandable way, with composition, testing, and
//! ergonomics in mind.
//!
//! Heavily inspired by [TCA for Swift](https://github.com/pointfreeco/swift-composable-architecture).
//!
//! # The pieces
//!
//! * [`Reducer`] evolves `State` given an `Action`, returning an [`Effect`].
//! * [`Effect`] describes work for the store to run: async jobs, further
//!   actions, cancellation.
//! * [`Store`] owns the state and runs the loop; [`Store::scope`] derives
//!   child stores for subviews, and [`Store::observe_map`] tells a view when
//!   its part of the state has changed.
//! * [`Executor`] is where the loop and the effects run when that is not
//!   Tokio: [`Store::new_with_executor`].
//! * [`Scope`], [`ForEach`] and [`ReducerExt`] compose reducers.
//! * [`TestStore`] drives a reducer synchronously with exhaustive assertions.
//!
//! # Composing features
//!
//! Reducers are values, so a parent embeds its children with [`Scope`] and
//! handles its own actions in the tail:
//!
//! ```rust ignore
//! Scope::new(|s: &mut State| &mut s.child, case!(Action::Child), child::Feature)
//!     .on_delegate(case!(child::Action::Delegated), |state, delegated| {
//!         // the parent reacts; the child never sees its own delegates
//!     })
//!     .or_else(|state, action| match action {
//!         // only the parent's own actions reach here
//!     })
//!     .reduce(state, action)
//! ```
//!
//! Where the child's state is a field of the parent's, [`path!`] names it
//! once for both the reducer and the store:
//!
//! ```rust ignore
//! Scope::at(path!(State.child), case!(Action::Child), child::Feature)
//!
//! let child = store.scope_at(path!(State.child), case!(Action::Child));
//! ```
//!
//! Composition **routes** rather than broadcasts: each action goes to the first
//! reducer in the chain that claims it. Rust ownership makes this the only
//! option — an owned action cannot be handed to two reducers — and it matches
//! how feature `match` arms are written anyway.

mod action_sender;
mod cancellation;
mod case_path;
mod change_observer;
mod effect;
mod engine;
mod executor;
mod for_each;
mod key_path;
mod observer;
mod reader;
mod recording;
mod reducer;
mod scope;
mod state_provider;
mod store;
mod test_store;
mod tracked;

pub use action_sender::{ActionSender, AnyActionSender};
pub use cancellation::CancelId;
pub use case_path::CasePath;
pub use change_observer::ChangeObserver;
pub use effect::Effect;
pub use executor::{Executor, Task};
pub use for_each::{ForEach, ForEachWithDelegate};
pub use key_path::{ChildMut, ChildPath, KeyPath};
pub use observer::{Borrowed, Observer, RecvError};
pub use reader::{Reader, Reading};
pub use reducer::{Combine, Reducer, ReducerExt, ReducerFn, reducer_fn};
pub use scope::{Scope, ScopeWithDelegate};
pub use state_provider::{BorrowedState, StateProvider};
pub use store::Store;
pub use test_store::TestStore;
pub use tracked::Tracked;

/// Keeps every field of a state struct in a [`Tracked`], so that a
/// [`Reader`] can tell which of them a view read and which a reducer wrote.
///
/// ```rust
/// # use tca::Tracked;
/// #[tca::state]
/// #[derive(Debug, Default, Clone, PartialEq)]
/// struct State {
///     count: i64,
///     names: Vec<String>,
/// }
///
/// let mut state = State::default();
/// state.count += 1;
/// state.names.push("a".into());
/// assert_eq!(state.count, 1);
///
/// let _: &Tracked<i64> = &state.count;
/// ```
///
/// Put it above the derives: they are then derived for the fields as it
/// leaves them.
///
/// # Using the fields
///
/// A `Tracked` is used as the value it holds, for the most part: methods,
/// indexing, `+=`, `==` with a bare value, `for` loops. Where the value
/// itself is wanted, write `*state.count`, or `state.count.get()` for a
/// copy. To build the struct field by field, give each as
/// `value.into()`.
///
/// Write `state.count.set(value)` where the value may already be what it
/// is set to: unlike an assignment, it wakes no one when it changes
/// nothing.
///
/// # Leaving a field out
///
/// A field marked `#[untracked]` is left as it is written. Nothing is
/// woken by a change to it. A field written as a `Tracked` is left alone
/// too.
///
/// # Children
///
/// A child feature's state is a field like any other, and so is tracked.
/// [`path!`] to it gives [`Scope::at`] and [`Store::scope_at`] what they
/// take: both see through the `Tracked` to the child's own state.
pub use tca_rs_macros::state;
