# The Composable Architecture

> Note: that is currently a prototype developed for my own learning Rust sake and couple of terminal-UI apps.

The Composable Architecture (TCA, for short) is a library for building applications in a consistent and understandable way, with composition, testing, and ergonomics in mind.

This library is heavily inspired by [TCA implementation for Swift language](https://github.com/pointfreeco/swift-composable-architecture).

## Usage

First, define your `State`, `Action` and `Feature`.

```rust
#[derive(Default, Clone, PartialEq, Debug)]
struct State {
    counter: i32,
}

#[derive(Debug)]
enum Action {
    UpdateCounter(i32),
}

struct Feature;
```

Then implement `Reducer` for `Feature`. Reducers are values, not just types, so
they can carry dependencies and be composed:

```rust
impl tca::Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        match action {
            Action::UpdateCounter(counter) => {
                state.counter = counter;
                Effect::none()
            }
        }
    }
}
```

Now create a `Store` to drive your main event loop. Using [ratatui](https://ratatui.rs/) as the UI library:

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut terminal = /* create and prepare the terminal */;

    // Instantiate the root store.
    let store = tca::Store::new(Feature, State::default());

    // Fires once the store has reduced an action. Closes when the store stops.
    let mut redraw_events = store.observe();
    let mut terminal_events = crossterm::event::EventStream::new();

    loop {
        tokio::select! {
            redraw = redraw_events.changed() => {
                // `watch` coalesces updates and never lags, so the only
                // outcome to handle besides a redraw is termination.
                if redraw.is_err() { break }
                terminal.draw(|f| ui(f, &store.state()))?;
            }
            maybe_event = terminal_events.next() => {
                match maybe_event {
                    Some(Ok(evt)) => store.send(Action::Event(evt)),
                    Some(Err(err)) => return Err(err.into()),
                    None => continue,
                }
            }
        }
    }

    Ok(())
}
```

## Composing features

A parent embeds its children with `Scope`, and handles its own actions in the
tail of the chain. `case!` derives the extract/embed pair from a variant path:

```rust
use tca::{case, Effect, Reducer, ReducerExt, Scope};

impl Reducer for AppFeature {
    type State = AppState;
    type Action = AppAction;

    fn reduce(&self, state: &mut AppState, action: AppAction) -> Effect<AppAction> {
        Scope::new(|s: &mut AppState| &mut s.activity, case!(AppAction::Activity), activity::Feature)
            // React to the child's delegate actions without the child ever
            // seeing them. Handled inline, with no round trip through the store.
            .on_delegate(case!(activity::Action::Delegated), |state: &mut AppState, delegated| {
                match delegated {
                    activity::Delegated::Finished => Effect::none(),
                }
            })
            .or_else(|state: &mut AppState, action| match action {
                // only the parent's own actions reach here
                AppAction::Activity(_) => unreachable!("claimed by the scope"),
            })
            .reduce(state, action)
    }
}
```

Note that state projections are `fn` pointers, not closures. A closure such as
`|s: &mut State| &mut s.child` infers a signature tied to one concrete lifetime
rather than the higher-ranked one the bound needs, and fails to compile at the
call site. Projections never capture anything, so this costs nothing.

Composition **routes** rather than broadcasts: each action goes to the first
reducer in the chain that claims it. Rust ownership makes this the only option —
an owned action cannot be handed to two reducers.

### Optional and enum-shaped child state

When a child's state may be absent, `Scope::optional` logs and no-ops instead of
panicking. An action arriving while the state is gone means an in-flight effect
raced a state transition, which is normal:

```rust
Scope::optional(
    |s: &mut State| match s { State::Loaded(c) => Some(c), State::Loading => None },
    case!(Action::Child),
    child::Feature,
)
```

`Store::scope_if_some` is the read-side counterpart, for views:

```rust
store.scope_if_some(
    |s| match s { State::Loaded(c) => Some(c), State::Loading => None },
    Action::Child,
    |child| child::ui(frame, child),
);
```

## Effects

Everything an action sets off with `Effect::send` is reduced there and then,
inside a single state lock, so parent/child dispatch does not round-trip
through the event queue. What an action sends is followed all the way through
before the next thing sent beside it, and observers are told once, when the
state has settled.

```rust
Effect::none()
Effect::send(action)
Effect::send_all([a, b, c])
Effect::merge([one, two])          // run concurrently
Effect::run(|send| async move { }) // async work that can emit many actions
Effect::quit()                     // stop the store
```

Long-running work can be tagged and later aborted:

```rust
#[derive(Hash, PartialEq, Eq)]
struct StreamId(Uuid);

// start it
Effect::run(|send| async move { /* stream tokens */ }).cancellable(StreamId(id))

// abort it — e.g. when the user navigates away
Effect::cancel(StreamId(id))
```

Cancelling is final. The effect's task is aborted, and nothing it sent is
reduced afterwards: not an action it had already queued, and not one sent later
by a task or thread it handed its sender to. A reply that arrives just as it
stops being wanted is dropped, so it cannot write into whatever replaced it.

An effect can carry more than one id — a parent may tag what a child already
tagged — and answers to each. An id also covers what its effect leads to:
actions it sends, and the effects those start.

## When the store stops

A store stops when a reducer returns `Effect::quit()`, when its last handle is
dropped, or if a reducer panics. Whichever it is, the same things happen: its
effects are ended, `observe()` closes so an event loop falls out of its
`while changes.changed().await.is_ok()`, and actions sent afterwards are
dropped rather than queued.

A panic inside an effect is logged and ends that effect only.

A reducer that sends to itself in a circle does not hang the store: the chain
is cut after 128 actions and logged.

## Testing

`TestStore` drives a reducer synchronously — no spawning, no sleeping, no
flakiness — and assertions are exhaustive: every action an effect emits must be
accounted for, or `finish()` fails.

```rust
use tca::TestStore;

#[test]
fn increments_then_doubles() {
    let mut store = TestStore::new(Feature, State::default());

    // Assert the state each action produces. The closure mutates a copy of the
    // previous state into what you expect.
    store.send(Action::Increment, |s| s.count = 1);

    // Assert that an effect emitted this action, and what it did.
    store.receive(Action::Doubled, |s| s.count = 2);

    // Fails if any emitted action went unasserted.
    store.finish();
}
```

Note where the `Clone + PartialEq + Debug` bounds live: on the test harness,
which needs them to diff state — not on the runtime.

Actions are received in the order the real store reduces them, cancelled
effects are not heard from, and `has_quit()` says whether a reducer asked to
quit. `tests/parity.rs` runs the store and the test store over the same
scenarios and requires the same order from both.

## What it costs

`cargo bench` measures it. On an M-series laptop, an action costs about 35 ns
when others are queued behind it, and about 190 ns from `send` to the observer
being woken when it is on its own. Reading state, cloning a store and routing
an action through a `Scope` are a few nanoseconds each; deriving a scoped store
is one allocation.

The store runs on a task of its own. On a multi-threaded runtime that puts it
on another thread from the caller, and each action then costs two thread
wake-ups — about 8 µs — which dwarfs everything above. It is still nothing
at the rate a person presses keys; if it matters, a current-thread runtime
avoids it.
