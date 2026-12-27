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

### Key paths

Where the child's state is a field of the parent's, `path!` names it as
`case!` names the action's case. The pair says where the child sits, and it
scopes both the reducer and the store:

```rust
use tca::{case, path, Scope};

// In the parent's reducer.
Scope::at(path!(AppState.activity), case!(AppAction::Activity), activity::Feature)

// In the parent's view.
let activity = store.scope_at(path!(AppState.activity), case!(AppAction::Activity));
```

A path leads through as many fields as it takes, `path!(AppState.panels.left)`,
those of tuples included, and both it and the case can be kept in constants, so
that a child's place is written once. For a child that is not simply a field,
`Scope::new` and `Store::scope` take the functions themselves.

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

### Collections

`ForEach` runs a child on whichever element of a collection an action names.
The action carries the element's id beside the child's action, and the first
argument finds the element:

```rust
use tca::{case, Effect, ForEach, Reducer, ReducerExt};

enum Action {
    Row(RowId, row::Action),
    Add(RowId),
}

impl Reducer for Feature {
    type State = State;
    type Action = Action;

    fn reduce(&self, state: &mut State, action: Action) -> Effect<Action> {
        ForEach::new(
            |state: &mut State, id: &RowId| state.rows.get_mut(id),
            case!(Action::Row(id, action)),
            row::Feature,
        )
        // A row asks to be removed; the parent removes it, in the same pass.
        .on_delegate(case!(row::Action::Delegated), |state: &mut State, id, delegated| {
            match delegated {
                row::Delegated::Deleted => {
                    state.rows.remove(&id);
                    Effect::cancel(row::LoadId(id))
                }
            }
        })
        .or_else(|state: &mut State, action| match action {
            Action::Add(id) => { /* ... */ Effect::none() }
            Action::Row(..) => unreachable!("claimed by the rows"),
        })
        .reduce(state, action)
    }
}
```

What a row's effects send comes back as that row's actions. An action for a
row that has gone is logged and dropped: its effect was still in flight when
the row was removed.

Every row runs the same child, so a cancellation id the child uses is shared
by all of them. Put the row's own id into it — `LoadId(row.id)` — to keep
them apart.

On the view's side, `Store::scope` takes closures, so a store for one row is
derived by capturing its id:

```rust
store.scope_if_some(
    move |state| state.rows.get(&id),
    move |action| Action::Row(id, action),
    |row| row::ui(frame, row),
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

## Watching part of the state

`observe()` tells of every action, which is what a terminal UI that redraws
the whole screen wants. A view that draws one part of the state wants to hear
only when that part changes. `observe_map` gives it a channel of its own:

```rust
let mut unread = store.observe_map(|state: &State| state.inbox.unread);

while unread.changed().await.is_ok() {
    badge.set(*unread.borrow_and_update());
}
```

The store works the value out after an action and compares it with the
last. Only a change wakes the observer, so an action costs the wake-up of the
views it concerns however many views there are, and a view can draw from the
value it was sent without reading the store.

The value is worked out each time observers are told, so keep it small. For a part of the
state too big to clone and compare each time, wrap it in `Tracked` and watch
its revision, which moves whenever the value is borrowed mutably:

```rust
struct State {
    messages: Tracked<Vec<Message>>,
    typing: bool,
}

// Told when the list is touched, and not when `typing` flips.
let mut messages = store.observe_map(|state: &State| state.messages.revision());
```

Reducers use a `Tracked<T>` as they would the `T`: it dereferences to it.

## In a GUI

A GUI's main thread belongs to its UI framework, not to Tokio. There are two
ways to give the store somewhere to run.

**On the framework's own executor.** `Store::new_with_executor` takes anything
that can be handed a task to run, and needs no Tokio runtime at all. A closure
will do, and a type of your own can put the store's loop in one place and its
effects in another. With GPUI, that is reducers on the main thread, beside the
views, and effects on the background pool:

```rust
struct Gpui {
    main: gpui::SendForegroundExecutor,
    background: gpui::BackgroundExecutor,
}

impl tca::Executor for Gpui {
    fn spawn(&self, task: tca::Task) {
        self.background.spawn(task).detach();
    }
    fn spawn_loop(&self, task: tca::Task) {
        self.main.spawn(task).detach();
    }
}

let store = tca::Store::new_with_executor(
    Gpui {
        main: cx.foreground_executor().to_send(),
        background: cx.background_executor().clone(),
    },
    Feature::new(dependencies),
    State::default(),
);
```

`examples/gpui` is this, run against GPUI 0.3: it checks where the reducer
and the effects ran, and that a cancelled effect stays cancelled. An effect
there is polled by the framework, so it waits on what the framework offers,
its timers and its HTTP client, not on Tokio's.

`examples/gpui-counter` is a small application built the same way: a text
field, a counter and a button, with `gpui-component` for the controls. Its
view has both halves of the glue, a task that redraws when the state changes
and controls that send actions, and its tests drive the window through GPUI's
test support. `typed.rs` there is how a text field and a reducer share a
piece of text without the store undoing what was typed a moment ago.

`examples/gpui-split` is two screens side by side, a counter and a list, each
with its own state, actions, reducer and view, under one store. Each view
gets a store scoped to its screen, reads the state through a `Reader`, and is
woken only when something it drew changes.

### Views that are woken by what they drew

`observe_map` asks for a projection of what a view depends on. A `Reader`
finds that out by watching what the view reads:

```rust
#[tca::state]
#[derive(Debug, Default, Clone, PartialEq)]
struct State {
    count: i64,
    names: Vec<String>,
}

let mut reader = store.reader();
loop {
    draw_counter(reader.state().count.get()); // `count` is noted as read
    reader.changed().await?;                  // `count` was written
}
```

`#[tca::state]` keeps every field in a `Tracked`, and a reducer goes on using
them as the values they hold: `state.count += 1`, `state.names.push(name)`.
The reader notes each tracked field read while the state is borrowed from it,
and `changed()` returns when one of them is written. An action that pushes a
name does not wake the view above. Mark a field `#[untracked]` to leave it as
it is written; nothing is woken by a change to it.

### Sending from a view

On the thread the store's loop runs on, `send` reduces the action before it
returns. A control can send and read the state back in the same breath, which
is what keeps a text field and the text in the state from drifting apart.
From any other thread, and from inside a reducer, the action is queued and
reduced in its turn.

Let go of anything borrowed from an observer before sending: observers are
told during the send, and telling them under that borrow would lock the thread
against itself, so `send` panics there instead.

**On a Tokio runtime beside it.** If the effects are written against Tokio,
with `reqwest` or `tokio::time`, keep a runtime for them. `Store::new_on`
starts the store on one from anywhere:

```rust
let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
let store = tca::Store::new_on(runtime.handle(), Feature::new(dependencies), State::default());
```

Either way `send`, `state` and `scope` work from any thread. What `observe`
and `observe_map` return is an `Observer`, a Tokio `watch` receiver, which any
executor can wait on, the UI framework's included. So a view holds a receiver for the part
of the state it draws, waits on it in a task of the framework's, and asks to
be redrawn when it changes.

Two things to keep in mind there. `state()` holds a read lock: copy out what a
frame needs and let it go, rather than holding it while drawing. And what
lives in the framework — the text of an input being typed into, a scroll
position, an animation — stays there; send the store an action when it
changes something the rest of the application should know.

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

`cargo bench` measures it. On an M-series laptop, an action costs about
18 ns when others are queued behind it, and about 120 ns from `send` to the
observer being woken when it is on its own. An effect that sends one action
back is about 120 ns, and about 200 ns if it can be cancelled. Reading state,
cloning a store and routing an action through a `Scope` are a few nanoseconds
each; deriving a scoped store is one allocation.

An action that starts nothing allocates nothing. An effect is three
allocations: its future, its task and its sender. One that can be cancelled
is six. `tests/allocations.rs` holds the store to these.

A view watching through `observe_map` costs each action about a nanosecond
when its value has not changed. With `observe`, a hundred views are a hundred
wake-ups for every action: 4.95 µs an action against 329 ns.

The store runs on a task of its own. On a multi-threaded runtime that puts it
on another thread from the caller, and an action sent on its own then costs
two thread wake-ups — about 5 µs — which dwarfs everything above. It is still
nothing at the rate a person presses keys; if it matters, a current-thread
runtime avoids it. Actions that arrive together do not pay it each: a burst
there costs about 37 ns an action.
