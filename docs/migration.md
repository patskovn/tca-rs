# Migrating to the new tca-rs API

This is a breaking rewrite of tca-rs, and a record of migrating its only consumer (`tgpt`, ~4.6k LoC,
13 features) onto it. Everything here was actually applied — the before/after snippets are real code, not
sketches.

Motivation and the findings that drove each change are in [`api-review.md`](./api-review.md).

**Headline:** reducers became values, so composition and dependency injection became possible; the engine
stopped deep-cloning the entire application state on every action, so the workarounds that existed to defeat
that cloning could be deleted.

---

## Quick reference

| Old | New |
|---|---|
| `trait Reducer<State, Action>` with `fn reduce(state, action)` | `trait Reducer` with `type State`, `type Action`, `fn reduce(&self, state, action)` |
| `struct Feature {}` (never instantiated) | `struct Feature;` — a value, may hold dependencies |
| `Store::new::<Feature>(state)` | `Store::new(Feature, state)` |
| `Reducer::store(s)` / `Reducer::default_store()` | removed — use `Store::new` |
| `State: PartialEq + Clone` required | no bounds beyond `Send + Sync + 'static` |
| `Action: Debug` required | no bound |
| `store.observe() -> broadcast::Receiver<()>` | `store.observe() -> watch::Receiver<u64>` |
| `recv().await` + handle `Lagged` | `changed().await`, no lag case |
| `use tca::ActionSender` to call `store.send` | inherent `send` / `state` / `observe` |
| `Child::reduce(&mut s.child, a).map(Action::Child)` | `Scope::new(\|s\| &mut s.child, case!(Action::Child), Child)` |
| `panic!` when child state is absent | `Scope::optional(..)` / `Store::scope_if_some(..)` |
| manual `Action::Child(Delegated(..))` interception arms | `.on_delegate(case!(..), handler)` |
| — | `Effect::merge` / `concat` / `send_all` |
| — | `Effect::cancellable(id)` / `Effect::cancel(id)` |
| — | `TestStore` |
| `Effect.value` public, `EffectValue` unnameable | both private |

Also: the crate moved to **edition 2024**, and `Store` lost its stray `#[doc(hidden)]`.

---

## 1. The `Reducer` trait

State and Action became associated types, and `reduce` takes `&self`.

```rust
// before
pub struct Feature {}

impl tca::Reducer<State<'_>, Action> for Feature {
    fn reduce(state: &mut State, action: Action) -> Effect<Action> { ... }
}

// after
pub struct Feature;

impl tca::Reducer for Feature {
    type State = State<'static>;
    type Action = Action;

    fn reduce(&self, state: &mut Self::State, action: Action) -> Effect<Action> { ... }
}
```

Two consequences worth knowing before you start:

**Generic features need their own type parameter.** With `State` as an associated type it can no longer be
introduced by the trait, so it has to appear in the self type:

```rust
// before
pub struct ListFeature {}
impl<T> tca::Reducer<State<T>, Action> for ListFeature where T: ... { ... }

// after
pub struct ListFeature<T> { _phantom: std::marker::PhantomData<fn() -> T> }
impl<T> tca::Reducer for ListFeature<T> where T: ... {
    type State = State<T>;
    type Action = Action;
}
```

Call sites then name the parameter: `list::ListFeature::<ConversationListEntry>::default()`.

**Lifetimes get pinned to `'static`.** `type State = State<'static>` is what an owned, store-held state
actually is. tgpt's `State<'a>` types were already only ever instantiated as `'static`.

### `try_reduce`, and why composition routes

The trait has a second method you usually don't implement:

```rust
fn try_reduce(&self, state: &mut Self::State, action: Self::Action)
    -> Result<Effect<Self::Action>, Self::Action>
```

It returns `Err(action)` to hand an action back so the next reducer in a chain can claim it. It defaults to
claiming everything, which is right for leaf features; only the combinators override it.

This exists because **composition routes rather than broadcasts**. Swift's TCA runs every reducer in a `body`
against the same action; Rust ownership forbids handing one owned action to two reducers without
`Action: Clone`, which is not an acceptable bound on actions carrying `crossterm::Event`. So `.then()` is
first-match-wins. In practice this matches how feature `match` arms were already written — mutually exclusive.

---

## 2. Store construction and the event loop

```rust
// before
let store = tca::Store::new::<Feature>(State::default());

// after
let store = tca::Store::new(Feature, State::default());
```

`observe()` now yields a `watch::Receiver<u64>` carrying a generation counter instead of a
`broadcast::Receiver<()>`. `watch` coalesces by construction and never lags, so the whole `Lagged` branch
disappears:

```rust
// before
let mut redraw_events = store.observe();
loop {
    tokio::select! {
        maybe_redraw = redraw_events.recv().fuse() => {
            match maybe_redraw {
                Ok(()) => { let state = store.state(); terminal.draw(|f| ui(f, &state, store.clone()))?; }
                Err(broadcast::error::RecvError::Closed) => break,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
        // ...
    }
}

// after
let mut redraw_events = store.observe();
loop {
    tokio::select! {
        maybe_redraw = redraw_events.changed().fuse() => {
            // The only outcome besides a redraw is the store having quit.
            if maybe_redraw.is_err() { break }
            terminal.draw(|f| ui(f, store.clone()))?;
        }
        // ...
    }
}
```

`send`, `state` and `observe` are inherent on `Store` now, so `use tca::ActionSender` and
`use tca::ChangeObserver` can go. Same for `AnyActionSender::send` inside effect bodies.

> ### ⚠️ Behaviour change: a notification means "an action was processed", not "state changed"
>
> The engine can no longer tell a no-op action from a real one — comparing state is exactly the deep clone we
> removed — so it notifies for both. There is a characterisation test for this
> (`an_action_that_changes_nothing_still_notifies`).
>
> Per *external* action this is usually a win: the notification fires once per `process()` call, outside the
> synchronous drain loop, whereas the old engine could fire once per changed hop. The cost lands entirely on
> inputs that reduce to nothing.
>
> **That is not hypothetical for a TUI.** `EnableMouseCapture` turns on any-motion tracking, so the terminal
> reports every pointer movement. tgpt reduces no mouse events at all, yet measured 20 renders for 20
> synthetic motion events after the migration — where the old `has_changes` check had silently absorbed them.
>
> **Fix it at the edge**, by not feeding the store input the app will ignore:
>
> ```rust
> // main.rs
> fn is_actionable(event: &Event) -> bool {
>     match event {
>         Event::Key(_) | Event::Paste(_) | Event::Resize(..) => true,
>         Event::Mouse(_) | Event::FocusGained | Event::FocusLost => false,
>     }
> }
>
> match maybe_event {
>     Some(Ok(evt)) if is_actionable(&evt) => store.send(Action::Event(fixup_event(evt))),
>     Some(Ok(_)) => continue,
>     // ...
> }
> ```
>
> That took the same measurement to 0 renders for 20 motion events, and 1 render per real keypress. Keep the
> match exhaustive so adding mouse support later fails to compile rather than silently dropping events.
>
> This is better than the behaviour it replaces, incidentally: the old engine still ran the entire reducer
> chain for every mouse move and only skipped the *redraw*. Filtering skips both.
>
> If your app genuinely needs redraw suppression on high-frequency actions it *does* reduce, you need to
> reintroduce it yourself — the library will not do it for you at the price of a per-action clone.

---

## 3. Replacing manual routing with `Scope`

`case!(Action::Child)` builds a `CasePath` — an extract/embed pair derived from one variant path, so the two
halves can't drift apart.

```rust
// before — repeated at 15 sites across tgpt
Action::Sidebar(action) => {
    chat_sidebar::Feature::reduce(&mut state.sidebar, action).map(Action::Sidebar)
}

// after
Scope::new(|s: &mut State| &mut s.sidebar, case!(Action::Sidebar), chat_sidebar::Feature)
```

A feature's own logic goes in the tail via `or_else`, which takes a plain closure — no second `Reducer` type
needed:

```rust
impl Reducer for Feature {
    type State = State<'static>;
    type Action = Action;

    fn reduce(&self, state: &mut Self::State, action: Action) -> Effect<Action> {
        Scope::new(|s: &mut Self::State| &mut s.sidebar, case!(Action::Sidebar), chat_sidebar::Feature)
            .then(Scope::new(|s: &mut Self::State| &mut s.conversation, case!(Action::Conversation), conversation::Feature))
            .or_else(|state: &mut Self::State, action| match action {
                // only this feature's own actions reach here
                Action::Event(e) => ...,
                Action::Sidebar(_) | Action::Conversation(_) => unreachable!("claimed by a scope"),
            })
            .reduce(state, action)
    }
}
```

### ⚠️ State projections must be `fn` pointers

This is the one thing most likely to cost you an afternoon. `Scope::new` takes
`fn(&mut ParentState) -> &mut ChildState`, **not** a generic `F: Fn(..)`. A closure infers a signature bound
to one concrete lifetime rather than the higher-ranked `for<'a>` one such a bound requires, and the mismatch
surfaces as an opaque *"the method `try_reduce` exists ... but its trait bounds were not satisfied"* at the
call site — nowhere near the actual cause.

Projections never capture anything, so a `fn` pointer costs nothing. Closure literals coerce automatically;
you just can't capture in them. Named functions work too: `Scope::optional(State::chat_mut, ..)`.

### Scoping unit state

If a child reducer has `type State = ()`, the parent still needs a field to point at:

```rust
pub struct State {
    // ...
    /// Where the moves reducer is scoped. Unit state, but `Scope` needs a place to point at.
    pub moves: (),
}
```

---

## 4. Delegates

The `Delegated::Noop(Event)` responder chain is now first-class. `on_delegate` intercepts a child's delegate
case *before* the child ever sees it:

```rust
// before — the parent needed an interception arm placed above the generic one,
// plus a shared multi-pattern arm for the Noop case
Action::Sidebar(chat_sidebar::Action::Delegated(chat_sidebar::Delegated::Noop(e)))
| Action::Conversation(conversation::Action::Delegated(conversation::Delegated::Noop(e)))
| Action::ConversationInput(conversation_input::Action::Delegated(
    conversation_input::Delegated::Noop(e),
)) => try_toggle_focus(state, e),

Action::Sidebar(chat_sidebar::Action::Delegated(delegated)) => match delegated { ... },
Action::Sidebar(action) => chat_sidebar::Feature::reduce(&mut state.sidebar, action).map(Action::Sidebar),

// after
Scope::new(|s: &mut State| &mut s.sidebar, case!(Action::Sidebar), chat_sidebar::Feature)
    .on_delegate(case!(chat_sidebar::Action::Delegated), |state: &mut State, delegated| {
        match delegated {
            chat_sidebar::Delegated::Noop(e) => try_toggle_focus(state, e),
            chat_sidebar::Delegated::Select(h) => switch_conversation(state, h.0, h.1.history),
            chat_sidebar::Delegated::NewConversation => ...,
        }
    })
```

When the child emits a delegate **synchronously**, the handler runs inline in the same reduce pass instead of
round-tripping through the store. Delegates emitted from async effects still take the long way round.

Two caveats:

- The child's `Action::Delegated(_) => Effect::none()` arm becomes unreachable but **cannot be deleted** —
  Rust still requires the `match` to be exhaustive while the variant exists.
- Inline interception collapses the *return* path only. A parent that converts `Event` into `Child(Event)` via
  `Effect::send` still spends one step per level going down. Those are drained inline by the engine under a
  single lock with no cloning, so they're nearly free — but they remain distinct reduce passes, which matters
  when writing tests (see §7).

---

## 5. Optional and enum-shaped child state

Previously the only way to scope into an enum variant was an accessor that panicked. All three of tgpt's
`panic!`s were of this kind, and every one sat on a reachable path — an action arriving while child state is
absent just means an in-flight effect raced a state transition.

**Reducer side:**

```rust
// before
Action::Chat(action) => match state {
    State::Chat(chat_state) => chat::Feature::reduce(chat_state, action).map(Action::Chat),
    _ => panic!("Attempted to send {:#?} for {:#?} state", action, state),
},

// after — logs and no-ops when absent
Scope::optional(State::chat_mut, case!(Action::Chat), chat::Feature::default())
```

**View side:**

```rust
// before
fn chat(&self) -> &chat::State<'a> {
    match &self { State::Loading => panic!("Wrong"), State::Chat(c) => c }
}
// ...
chat::ui(ctx, store.scope(|s| s.chat(), Action::Chat));

// after
store.scope_if_some(State::chat, Action::Chat, |chat_store| chat::ui(ctx, chat_store));
```

`scope_if_some` runs `body` only when the state is present, and holds a read guard on the parent for its
duration so the projection cannot stop resolving midway. Consequently `body` must not wait on the reducer
making progress — draw with it, don't await on it.

This also removes the pattern of cloning child state into a closure to satisfy the borrow checker; `auth::ui`
now scopes a real store into its modal.

---

## 6. Effects

New combinators:

```rust
Effect::merge([a, b, c])   // run concurrently
Effect::concat(a, b)
Effect::send_all([x, y, z])
```

`Effect::merge` treats an empty input as `Effect::none()` and unwraps a single effect, so it composes cleanly.
Several places that spawned an async task purely to emit one action collapse:

```rust
// before
Effect::run(|sender| async move {
    sender.send(Action::ScheduleTooltip(Tooltip::new(TooltipKind::Success, "Yanked!".to_string())));
})

// after
Effect::send(Action::ScheduleTooltip(Tooltip::new(TooltipKind::Success, "Yanked!".to_string())))
```

### Cancellation

Long-running effects can be tagged and later aborted. Any `Hash + Eq + Send + Sync + 'static` type is an id;
ids of different types never collide even if they hash alike.

```rust
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct StreamId(pub uuid::Uuid);

// tag the completion stream
Effect::run(|send| async move { /* stream tokens */ }).cancellable(StreamId(conversation_id))

// abort it when the user switches away
fn switch_conversation(state: &mut State, item: ConversationItem, history: Vec<ChatMessage>) -> Effect<Action> {
    let previous = conversation::StreamId(state.conversation.id.id);
    state.conversation = conversation::State::new(item, state.conversation.config.clone(), history);
    Effect::cancel(previous)
}
```

This fixed a real bug: switching conversations mid-stream previously left the old completion writing
`UpdatePartial`/`CommitMessage` into its replacement.

### One tightened bound

`Effect::map` now additionally requires `F: Copy`, because it recurses through `Merge` and `Cancellable`.
Enum tuple constructors (`Action::Chat`) and non-capturing closures satisfy this; a closure capturing a
non-`Copy` value does not.

---

## 7. Testing

`TestStore` drives a reducer synchronously — no spawning, no sleeping — and assertions are exhaustive:
`finish()` fails if any emitted action went unasserted.

```rust
let mut store = TestStore::new(Feature, State::default());
store.send(Action::Increment, |s| s.count = 1);   // assert the state this action produces
store.receive(Action::Doubled, |s| s.count = 2);  // assert an action an effect emitted
store.finish();
```

| Method | Use |
|---|---|
| `send(action, expect)` | apply an action, assert resulting state |
| `receive(action, expect)` | assert a specific emitted action (needs `Action: PartialEq`) |
| `receive_next(expect)` | assert the next emitted action's effect without naming it |
| `settle()` | apply everything queued until drained; returns the step count |
| `skip_receive(n)` | apply without asserting |
| `pending_len()` | how many actions are queued |
| `finish()` | assert nothing was left unasserted |

Practical notes from migrating:

- **`Action: PartialEq` is only required by `receive`.** tgpt's actions carry third-party payloads and can't
  reasonably implement it, so most tests use `settle()` or `receive_next()`.
- **Use `settle()` for end-state tests.** Because downward routing costs one action per level (§4), spelling
  out every hop is tedious and brittle. `settle()` does what the real engine does inline. Its return value is
  itself assertable — tgpt has a test pinning an unclaimed keypress to ≤3 steps.
- **`#[tokio::test]` when effects touch tokio.** `TestStore` needs no runtime of its own, but it polls async
  effects once to capture what they emit up front; an effect calling `tokio::time::sleep` panics with
  *"there is no reactor running"* without one.
- **Dependencies can now be injected**, because reducers are values. tgpt's `chat::Feature` holds
  `new_conversation_id: fn() -> Uuid`, defaulting to `Uuid::new_v4`, so tests get deterministic ids:

  ```rust
  TestStore::new(Feature { new_conversation_id: || NEXT_ID }, State::new(Uuid::nil(), None))
  ```

---

## 8. What dropping `State: Clone + PartialEq` unlocks

The engine used to deep-clone the whole application state and deep-compare it on every action, purely to
decide whether to redraw. It now reduces in place. Beyond the cost, that cloning had shaped the application
code — and those shapes can be deleted.

The clearest case is tgpt's focus handling. Focus needed to be shared between three sibling features, but a
genuinely shared `Arc<RwLock<_>>` would have mutated the original alongside the clone, making the diff compare
equal and suppressing the redraw. The workaround was a hand-written `Clone` that minted a *fresh* `Arc` each
time and re-linked it into every child:

```rust
// before — plus a SharedFocus newtype with a manual PartialEq
impl Clone for State<'_> {
    fn clone(&self) -> Self {
        let current_focus = SharedFocus::new(self.current_focus.value());  // a fresh Arc, every action
        Self {
            sidebar: chat_sidebar::State { current_focus: current_focus.clone(), ..self.sidebar.clone() },
            conversation: conversation::State { current_focus: current_focus.clone(), ..self.conversation.clone() },
            conversation_input: conversation_input::State { current_focus: current_focus.clone(), ..self.conversation_input.clone() },
            current_focus,
        }
    }
}

// after
#[derive(Debug, PartialEq, Clone)]
pub struct State<'a> {
    sidebar: chat_sidebar::State<'a>,
    conversation: conversation::State,
    conversation_input: conversation_input::State<'a>,
    current_focus: CurrentFocus,     // just a field
}
```

Children stopped carrying a focus field at all; their `ui` functions take `is_focused: bool`. This also
unblocked testing focus — while both sides of a comparison aliased the same `RwLock`, asserting on it proved
nothing.

If your state has similar interior mutability that exists to survive cloning, it can probably go too.

---

## Migration order

The order that worked, lowest-friction first:

1. **Bump the dependency** (path dep while iterating) and move to edition 2024.
2. **Leaf features first** — the ones with no children (`moves`, `textfield`, `list`). Just the trait shape.
3. **Widgets that wrap a single child** (`single_line_input`, `conversation_input`) — first use of
   `Scope` + `on_delegate`.
4. **Composites, bottom-up** (`conversation_list`, `conversation`, `chat_sidebar`, `auth`, `chat`,
   `chat_loader`, `entry`).
5. **Root** — `main.rs` event loop.
6. **Delete the workarounds** the old bounds forced (§8).
7. **Add tests** — this is when `TestStore` starts paying.

The tree won't compile until step 5 completes. That's expected; work down the error list.

---

## Result in tgpt

| | Before | After |
|---|---|---|
| Manual `Child::reduce(..).map(..)` sites | 15 | 0 |
| `panic!`s from unscopeable state | 3 | 0 |
| Tests | 0 | 29 |
| Focus sharing | `Arc<RwLock>` + manual `Clone`/`PartialEq` | plain field |
| Whole-state deep clones per unclaimed keypress | ~10 | 0 |
| Stale stream on conversation switch | yes | cancelled |
