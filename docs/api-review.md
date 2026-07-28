# tca-rs — API & Ergonomics Review

**Status:** proposal, no code changes made
**Reviewed:** `tca-rs` @ `src/` (2,056 LoC) against its only real consumer, `tgpt` (4,627 LoC)
**Assumption:** breaking changes are acceptable (0.1.0, one consumer)

Line references are to the state of both repos at review time.

---

## 1. Summary

tca-rs faithfully ports TCA's *shape* — `State` / `Action` / `Reducer` / `Effect` / `Store::scope` — but not
its *composition layer* (`Scope`, `ifLet`, `forEach`, reducer `body`) or its *test layer* (`TestStore`). Those
two omissions account for nearly all of tgpt's friction, and one engine design decision accounts for its
performance profile.

| # | Severity | Finding | Location | tgpt symptom |
|---|---|---|---|---|
| 2.2 | **Critical** | Raw-pointer state write aliasing a live reference (UB) | `engine.rs:109-118` | — |
| 2.3 | **Critical** | Reentrant mutex lets that write race a live render | `state_provider.rs:1`, `main.rs:94-96` | — |
| 3 | **High** | Deep clone + deep `PartialEq` of *entire* app state per action | `engine.rs:109-113`, `store.rs:107` | 10 whole-state clones per keypress |
| 2.1 | **High** | Effect tasks never reaped; effect panics swallowed | `engine.rs:66,87` | Unbounded growth while streaming |
| 4.1 | **High** | `Reducer::reduce` is an associated fn — no composition, no DI | `reducer.rs:5-7` | 15 manual `reduce().map()` sites |
| 4.4 | **High** | No `ifLet`/`ifCaseLet` for enum/`Option` child state | `store.rs:196-198` | 3 `panic!`s on live paths |
| 2.7 | **High** | No effect cancellation | `effect.rs` | Stale stream writes into replaced conversation |
| 4.6 | Medium | Delegation has no first-class support | — | `Delegated::Noop` chain in all 13 features |
| 2.4 | Medium | Post-`quit` sends silently swallowed | `engine.rs:80-84` | Races on shutdown |
| 2.6 | Medium | Root-store drop silently disables live child stores | `store.rs:311-318` | — |
| 8 | Medium | No `TestStore` | — | Zero tests |
| 2.5 | Low | Latent `.unwrap()` panic on a narrow race | `event_sender_holder.rs:24` | — |
| 7 | Low | Crate-surface warts (`#[doc(hidden)]` on `Store`, unnameable `EffectValue`, …) | various | — |

### The central finding

**The ergonomics problem and the performance problem are the same problem.**

Parent→child dispatch and child→parent delegation are both expressed as `Effect::send`. Every `Effect::send`
costs a fresh `process()` call, and `process()` deep-clones and deep-compares the entire app state. Nested
direct calls (`chat::Feature::reduce(..).map(..)`) are free by comparison — only `Effect::send` hops cost a
clone.

So the `Delegated::Noop(Event)` responder chain, replicated across all 13 features, does not merely add
boilerplate: it maximizes the single most expensive operation in the runtime. A traced, unhandled keypress in
tgpt (§3) performs **10 deep clones and 10 deep `PartialEq`s of `entry::State`** — which transitively owns the
whole conversation as parsed, styled markdown — plus 11 unbounded-channel round trips.

Fixing the composition layer (§4) and the engine (§5) fixes both at once. A working prototype (§10) reduces a
handled keypress from **6 store hops to a single reduce pass with zero hops**.

### Notes on method

Findings marked **verified** were confirmed by compiling and running a prototype rather than by inspection.
Three proposals changed materially as a result — see §10, which also records what the prototype *disproved*.

---

## 2. Correctness bugs

### 2.1 Effect tasks are never reaped — **verified**

`engine.rs:61-101` spawns effects into a `JoinSet` inside a `tokio::select!` that has exactly one branch:

```rust
// engine.rs:68
'run_loop: loop {
    tokio::select! {
        Some(event) = event_receiver.recv() => {
            // ...
            EffectValue::Async(job) => {
                let any_sender = AnyActionSender::new(Box::new(data.event_sender.clone()));
                join_set.spawn(job(any_sender));       // engine.rs:87 — spawned, never reaped
            }
        }
    }
}
```

`JoinSet` retains completed tasks until they are polled out. Measured directly:

```
after 1000 completed tasks, never reaped: len = 1000
after reaping:                            len = 0
```

Every async effect leaks an entry for the process lifetime — in tgpt, one per streamed token, plus one per
`ScheduleTooltip` and per history save.

**Fix** — and it recovers effect panics, which are currently swallowed entirely:

```rust
'run_loop: loop {
    tokio::select! {
        Some(event) = event_receiver.recv() => { /* ... */ }
        Some(res) = join_set.join_next(), if !join_set.is_empty() => {
            if let Err(e) = res && !e.is_cancelled() {
                log::error!("effect task panicked: {e}");
            }
        }
    }
}
```

### 2.2 Raw-pointer write aliasing a live reference (UB)

`engine.rs:109-118`:

```rust
let locked_state = data.state.lock();           // ReentrantMutexGuard<State> — a live &State
let mut new_state = locked_state.clone();
let effect = (data.reducer)(&mut new_state, action);
let has_changes = *locked_state != new_state;   // read through the guard
unsafe {
    *data.state.data_ptr() = new_state;         // write through a raw pointer, guard still alive
}
drop(locked_state);
```

Writing through a raw pointer that aliases a live shared reference is undefined behaviour under both Stacked
Borrows and Tree Borrows, independent of whether it currently miscompiles. Worth running the existing test
suite under `cargo +nightly miri test` to confirm.

The fix falls out of §5: reduce in place through `&mut State`, so there is no clone, no comparison, and no
`unsafe`.

### 2.3 Reentrancy makes 2.2 reachable in practice

`state()` hands out a `MappedReentrantMutexGuard` (`state_provider.rs:1`), and tgpt holds one across an entire
render:

```rust
// main.rs:94-96
let state = store.state();                       // guard acquired
terminal.draw(|f| ui(f, &state, store.clone()))?; // ...held for the whole frame
```

A reentrant mutex by definition permits the *same* thread to re-acquire. An action processed on that thread
therefore executes 2.2's write while the render's `&State` is alive — 2.2 goes from theoretical to reachable.

There is also a plain design consequence, independent of soundness: because the engine's `data.state.lock()`
blocks for the duration of a frame, **rendering stalls state processing**. §5's read/write split fixes both.

### 2.4 Post-`quit` sends are silently swallowed — **verified**

`Effect::quit` breaks the run loop (`engine.rs:80-84`), but the receiver is owned by `EngineData`
(`engine.rs:24`), not by the loop task. Breaking the loop drops only the `MutexGuard`; the channel stays open.
Measured against a replica of that ownership structure:

```
send after loop exit -> is_err = false
```

So subsequent `store.send(..)` calls enqueue into a queue nobody drains: no error, no panic, no signal. tgpt
can hit this by racing a terminal event against the `Closed` redraw (`main.rs:98` vs `main.rs:109`).

**Fix:** have `send` return a `Result`, or track a `terminated` flag and log. Silence is the wrong default for
"your action was discarded."

### 2.5 Latent `.unwrap()` panic on a narrow race

`event_sender_holder.rs:24` unwraps the mpsc send. Per 2.4 this is unreachable on the normal shutdown path,
but a window exists, and it hinges on a subtle ownership detail worth spelling out:

An effect task receives a **clone of `Arc<EventSenderHolder>`** (`engine.rs:86`), *not* an `Arc<EngineData>`.
Keeping the sender alive therefore does **not** keep the receiver alive. If all stores drop, `EngineData` (and
with it the receiver) drops; an aborted-but-not-yet-polled effect task that sends in that window panics.

**Fix:** the same `Result`-returning `send` as 2.4.

### 2.6 Dropping the root store silently disables live child stores

`store.rs:311-318` aborts the engine only for the `EngineHolder::Engine` variant. Scoped children
(`EngineHolder::Parent`) hold `Arc`s into the engine data and keep accepting `send` — which now goes nowhere,
per 2.4. §7's `Arc<Inner>` refactor fixes this by giving every handle one shared lifetime.

### 2.7 No effect cancellation — a live tgpt bug

There is no way to cancel an in-flight effect. `chat.rs:146-163` replaces the conversation when the user
selects a different one:

```rust
chat_sidebar::Delegated::Select(history) => {
    state.conversation = conversation::State::new(
        history.0, state.conversation.config.clone(), state.current_focus.clone(), history.1.history,
    );
    Effect::none()
}
```

…but the streaming effect started at `conversation.rs:503-559` keeps running and keeps emitting
`UpdatePartial` and `CommitMessage` — now into the *replacement* conversation. §6 proposes the fix.

---

## 3. Performance: the clone-per-`Effect::send` pipeline

`Store` requires `State: PartialEq + Clone` (`store.rs:107`), and `process` (`engine.rs:109-113`) deep-clones
the entire app state and deep-compares it, **per action processed**. Only `Effect::send` hops trigger a new
`process` call; nested `Feature::reduce(..)` calls within one action are free.

### Traced: pressing `x` (unhandled) with focus on the conversation

| # | Reducer | Action in | Returns |
|---|---|---|---|
| 1 | `entry.rs:58` | `Event(x)` | `send(Chat(loader::Event))` |
| 2 | `chat_loader.rs:47` | `Event` | `send(Chat(chat::Event))` |
| 3 | `chat.rs:124` | `Event` | `send(Conversation(Event))` |
| 4 | `conversation.rs:604` | `Event` | `send(Move(Event))` |
| 5 | `moves.rs:52` | `Event` | `send(Delegated::Noop)` |
| 6 | `conversation.rs:459` | `Move(Delegated::Noop)` | `send(Delegated::Noop)` |
| 7 | `chat.rs:141,257` | `Conversation(Delegated::Noop)` | `send(Delegated::Noop)` |
| 8 | `chat_loader.rs:52` | `Chat(Delegated::Noop)` | `send(Delegated::Noop)` |
| 9 | `entry.rs:44-51` | `Chat(Delegated::Noop)` | `send(Navigation(Delegated::Noop))` |
| 10 | `entry.rs:76` | `Navigation(Delegated::Noop)` | `none()` |

**10 deep clones + 10 deep `PartialEq`s of `entry::State` for one keypress.** A *handled* cursor move (`j`)
traces to 6. Steps 5–9 are entirely the `Delegated::Noop` responder chain.

`entry::State` transitively owns `conversation::State.history: Vec<DisplayableMessage>`
(`conversation.rs:101-102`) — every message's fully parsed, styled markdown paragraphs — so the per-keystroke
cost scales with conversation length.

### Compounding costs

- **Doubled channel traffic.** `process` re-enqueues `StoreEvent::Effect(effect)` (`engine.rs:130`) even for
  `EffectValue::None`, the overwhelmingly common case: 11 channel messages for the trace above.
- **Streaming.** One action per token (`conversation.rs:538`). These arrive pre-mapped through the
  `ActionMapper` chain, so they cost 1 clone each rather than 4 — but `UpdatePartial`
  (`conversation.rs:405-417`) also re-parses the *entire* partial message on every token.
- **`textfield::State`'s hand-written `PartialEq`** (`textfield.rs:33-45`) compares lines, cursor, and
  alignment — paid on every one of those 10 hops.

### `SharedFocus` is a workaround, not a design choice

`chat.rs:61-81`:

```rust
impl Clone for State<'_> {
    fn clone(&self) -> Self {
        let current_focus = SharedFocus::new(self.current_focus.value());  // a *fresh* Arc
        Self {
            sidebar:            chat_sidebar::State      { current_focus: current_focus.clone(), ..self.sidebar.clone() },
            conversation:       conversation::State      { current_focus: current_focus.clone(), ..self.conversation.clone() },
            conversation_input: conversation_input::State{ current_focus: current_focus.clone(), ..self.conversation_input.clone() },
            current_focus,
        }
    }
}
```

This exists *because* the engine clones state in order to diff it. A genuinely shared `Arc<RwLock>` would
mutate the original too, `has_changes` would be `false`, and the redraw would be suppressed. So every action
allocates a fresh `Arc<RwLock<CurrentFocus>>` and re-links it into three children.

Under §5 the whole type collapses to a plain `CurrentFocus` field on `chat::State`, read by children through
`Store::scope`. This also unblocks testing (§8): with `Arc<RwLock>`, expected-vs-actual state comparison is
meaningless because both sides alias.

### Minor

`Store::clone` is implemented as `self.scope(|s| s, |a| a)` (`store.rs:243-245`) — three `Arc`s and two boxed
mappers per call — and tgpt clones once per frame (`main.rs:96`) plus one `scope` per child per frame. Each
`scope` also adds a dyn-dispatch hop to every later `state()` walk; `chat_sidebar.rs:111,117` takes the lock
and walks the chain twice in a single draw.

---

## 4. Composition: the missing reducer layer

### 4.1 `Reducer::reduce` is an associated fn

```rust
// reducer.rs:5-7
pub trait Reducer<State, Action: Send> {
    fn reduce(state: &mut State, action: Action) -> Effect<Action>;
}
```

No `self`. Three consequences:

1. **Reducers cannot be values**, so `Scope` / `ifLet` / `forEach` / `Combine` are inexpressible. Hence 15
   hand-written routing sites: `entry.rs:53,56`, `chat_loader.rs:57`, `chat.rs:166,188,200`,
   `chat_sidebar.rs:88,102`, `auth.rs:77,98`, `conversation.rs:461`, `conversation_input.rs:61`,
   `conversation_list.rs:178`, `single_line_input.rs:59`, `chat_gpt_configuration.rs:79`.
2. **No dependency injection.** Reducers reach for globals directly: `ChatGPTConfiguration::open()`
   (`chat_loader.rs:63`), `dirs::home_dir()` + `std::fs` (`conversation_list.rs:124-146`), a live OpenAI
   client (`conversation.rs:495`), the system clipboard (`conversation.rs:592`), `tokio::time::sleep`
   (`conversation.rs:464`). None of it is substitutable, so none of it is testable (§8).
3. **Dead API.** The `#[derive(Default)] pub struct Feature {}` markers in 13 files are never instantiated.

**Proposed:**

```rust
pub trait Reducer {
    type State;
    type Action: Send + 'static;

    /// Returns `Err(action)` if this reducer does not own the action, so the
    /// next reducer in a `.then()` chain can claim it. See 4.3 for why.
    fn try_reduce(&self, state: &mut Self::State, action: Self::Action)
        -> Result<Effect<Self::Action>, Self::Action>;

    fn reduce(&self, state: &mut Self::State, action: Self::Action) -> Effect<Self::Action> {
        match self.try_reduce(state, action) {
            Ok(effect) => effect,
            Err(unhandled) => {
                log::debug!("unhandled action");
                Effect::none()
            }
        }
    }
}
```

### 4.2 Case paths — **verified**

Rust has no case paths, so `Scope` needs an extract/embed pair. Use fn pointers: `CasePath` stays `Copy`, the
generics don't explode, and `embed` can be handed straight to `Effect::map`.

```rust
pub struct CasePath<Parent, Child> {
    extract: fn(Parent) -> Result<Child, Parent>,
    embed:   fn(Child) -> Parent,
}

impl<P, C> CasePath<P, C> {
    pub const fn new(extract: fn(P) -> Result<C, P>, embed: fn(C) -> P) -> Self { /* ... */ }
}

#[macro_export]
macro_rules! case {
    ($variant:path) => {
        $crate::CasePath::new(
            |action| match action { $variant(inner) => Ok(inner), other => Err(other) },
            $variant,
        )
    };
}
```

Three facts the whole design rests on, all confirmed by compiling:

- a `$variant:path` fragment is usable in **pattern** position;
- a tuple-variant constructor used as an **expression** (`Action::Chat`) coerces to `fn(chat::Action) -> Action`;
- fn pointers satisfy `Effect::map`'s `Fn(A) -> B + Send + Sync + 'static` bound (`effect.rs:28`).

`case!` also works in `const` position, so a future `Reducer` could expose its delegate path as an associated
const.

### 4.3 `Scope`, and why `.then()` is a router — **verified**

**State projections must be `fn` pointers, not a generic `F: Fn(&mut PS) -> &mut CS`.** The generic form fails
to compile: closures like `|s: &mut State| &mut s.moves` infer a signature bound to one specific lifetime
rather than the higher-ranked `for<'a> Fn(&'a mut PS) -> &'a mut CS` the bound requires, producing an opaque
`trait bounds were not satisfied` error at the call site. This is the exact point where ports of Swift's
`Scope` usually stall. Since these projections never capture, fn pointers coerce cleanly and are also cheaper.

**`.then()` must be a router (first match wins), not a broadcaster.** Swift's `body` runs every reducer
against the same action; Rust ownership forbids handing one owned action to two reducers without
`Action: Clone` — an unacceptable bound on `crossterm::Event`-carrying actions. The `try_reduce` signature in
4.1 resolves this: an unmatched action is handed back for the next reducer to claim. This matches tgpt's
actual semantics, whose match arms are already mutually exclusive.

```rust
pub struct Scope<PS, PA, R: Reducer> {
    to_child: fn(&mut PS) -> &mut R::State,
    case:     CasePath<PA, R::Action>,
    child:    R,
}

impl<PS, PA, R> Reducer for Scope<PS, PA, R>
where R: Reducer, PA: Send + 'static
{
    type State = PS;
    type Action = PA;

    fn try_reduce(&self, state: &mut PS, action: PA) -> Result<Effect<PA>, PA> {
        let child_action = (self.case.extract)(action)?;   // `?` hands unmatched actions back
        Ok(self.child
            .reduce((self.to_child)(state), child_action)
            .map(self.case.embed))
    }
}

pub struct Combine<A, B> { first: A, second: B }

impl<A, B> Reducer for Combine<A, B>
where A: Reducer, B: Reducer<State = A::State, Action = A::Action>
{
    type State = A::State;
    type Action = A::Action;

    fn try_reduce(&self, state: &mut Self::State, action: Self::Action)
        -> Result<Effect<Self::Action>, Self::Action>
    {
        match self.first.try_reduce(state, action) {
            Ok(effect)     => Ok(effect),
            Err(action)    => self.second.try_reduce(state, action),
        }
    }
}
```

**Before** — `entry.rs:41-93`, 53 lines of hand-written routing. **After:**

```rust
impl Reducer for Feature {
    type State = State<'static>;
    type Action = Action;

    fn try_reduce(&self, state: &mut Self::State, action: Action) -> Result<Effect<Action>, Action> {
        Scope::new(|s: &mut State| &mut s.chat, case!(Action::Chat), chat_loader::Feature)
            .on_delegate(case!(chat_loader::Action::Delegated), |_, d| match d {
                chat_loader::Delegated::Noop(e) =>
                    Effect::send(Action::Navigation(navigation::Action::Event(e))),
                chat_loader::Delegated::Quit => Effect::quit(),
            })
            .then(Scope::new(|s: &mut State| &mut s.auth,       case!(Action::Config),     auth::Feature))
            .then(Scope::new(|s: &mut State| &mut s.navigation, case!(Action::Navigation), navigation::Feature))
            .then(EntryCore)   // Event routing + Resize, the only genuinely local logic
            .try_reduce(state, action)
    }
}
```

### 4.4 `Scope::optional` deletes three `panic!`s — **verified**

`Store::scope` accepts only `Fn(&State) -> &ChildState` (`store.rs:196-198`), so enum or `Option` child state
has no route. tgpt's three workarounds, all on reachable paths:

```rust
// chat_loader.rs:19-24
fn chat(&self) -> &chat::State<'a> {
    match &self { State::Loading => panic!("Wrong"), State::Chat(c) => c }
}

// chat_loader.rs:59  and  auth.rs:80-83
_ => panic!("Attempted to send {:#?} for {:#?} state", action, state),
```

Each fires when an action arrives while the child state is absent — i.e. exactly when an in-flight effect
races a state transition, which is normal and should not be fatal.

```rust
impl<PS, PA, R> Reducer for ScopeOptional<PS, PA, R>
where R: Reducer, PA: Send + 'static
{
    fn try_reduce(&self, state: &mut PS, action: PA) -> Result<Effect<PA>, PA> {
        let child_action = (self.case.extract)(action)?;
        Ok(match (self.to_child)(state) {
            Some(child) => self.child.reduce(child, child_action).map(self.case.embed),
            None => {
                log::warn!("action received while child state was absent; dropping");
                Effect::none()
            }
        })
    }
}
```

Usage, replacing `chat_loader.rs:44-87` wholesale:

```rust
ScopeOptional::new(
    |s: &mut State| match s { State::Chat(c) => Some(c), State::Loading => None },
    case!(Action::Chat),
    chat::Feature,
)
```

Confirmed in the prototype: an action delivered against `State::Loading` logs and returns `Effect::none()`
instead of aborting. The same treatment applies to `auth.rs:75-84`'s `Option<Configuration<'a>>`.

### 4.5 `Store::scope_if_some` for the UI side

The reducer-side fix is only half of it — `chat_loader::ui` still needs a *store* for enum-variant state.

A naive `scope_optional(..) -> Option<Store<CS, CA>>` does not work cleanly. `state()` returns a mapped guard;
`parking_lot`'s `try_map` exists, but the projection can begin failing *after* the store is created, so the
returned store's `state()` would itself have to return `Option` — a second `Store` type with a divergent API.

Recommend the closure form instead. It sidesteps the lifetime problem and reads better at the call site:

```rust
impl<S, A> Store<S, A> {
    pub fn scope_if_some<CS, CA, R>(
        &self,
        state:  impl Fn(&S) -> Option<&CS> + Clone + Send + Sync + 'static,
        action: impl Fn(CA) -> A + Send + Sync + 'static,
        body:   impl FnOnce(Store<CS, CA>) -> R,
    ) -> Option<R>;
}
```

```rust
// chat_loader.rs:89-100 becomes
pub fn ui(ctx: &mut DrawingContext, store: tca::Store<State, Action>) {
    store.scope_if_some(
        |s| match s { State::Chat(c) => Some(c), State::Loading => None },
        Action::Chat,
        |child| chat::ui(ctx, child),
    );
}
```

This removes `State::chat()` entirely and lets `auth::ui` (`auth.rs:111-124`) pass a real store into the modal
closure instead of cloning config state into it.

> **Unresolved.** `body` borrows `ctx` mutably while the guard is live. This was not prototyped. If it
> conflicts, the fallback is to have `scope_if_some` return `Option<Store<CS, CA>>` computed against a
> presence check, and accept that a later absence is a logged no-op inside `state()`.

### 4.6 Delegation, and what `on_delegate` actually buys — **verified**

The `Delegated::Noop(Event)` responder chain is a genuine pattern the library should absorb, not a mistake.
All 13 features carry it — `moves.rs:16-25`, `textfield.rs`, `single_line_input.rs:27-32`, `list.rs:65-70`,
`conversation_list.rs:84-89`, `conversation_input.rs:37-42`, `chat_gpt_configuration.rs:42-47`,
`auth.rs:48-51`, `chat_sidebar.rs:50-55`, `conversation.rs:207-211`, `chat.rs:113-117`, `chat_loader.rs:35-39`,
`navigation.rs:57-62` — each with a dead `Action::Delegated(_) => Effect::none()` arm, and each parent with an
interception arm, including the three-way multi-pattern ones at `entry.rs:44-51` and `chat.rs:135-141`.

```rust
impl<PS, PA, R: Reducer> Scope<PS, PA, R> {
    pub fn on_delegate<D, H>(self, delegate: CasePath<R::Action, D>, handler: H)
        -> ScopeWithDelegate<PS, PA, R, D, H>
    where H: Fn(&mut PS, D) -> Effect<PA>;
}
```

**Before** — `chat.rs:135-198`, four delegate arms plus a shared multi-pattern arm. **After:**

```rust
Scope::new(|s: &mut State| &mut s.conversation, case!(Action::Conversation), conversation::Feature)
    .on_delegate(case!(conversation::Action::Delegated), |state: &mut State, d| match d {
        conversation::Delegated::Noop(e) => try_toggle_focus(state, e),
        conversation::Delegated::ConversationTitleUpdated => Effect::send(
            Action::Sidebar(chat_sidebar::Action::ConversationList(conversation_list::Action::Reload)),
        ),
    })
```

Children no longer *receive* delegate actions, so the `Action::Delegated(_) => Effect::none()` arm becomes
dead — but it cannot actually be deleted, because Rust still requires the `match` to be exhaustive while the
variant exists on the enum. What the parent side saves is real: the interception arms, including the
multi-pattern ones, all go.

#### The inline-interception optimization

By itself, `on_delegate` is an ergonomics win only: the child still *returns* the delegate as
`Effect::send(..)`, which round-trips through the store before the parent sees it. The prototype confirmed
this — after one pass, the cursor had not yet moved.

But `ScopeWithDelegate` can also inspect the effect the child just returned, and if it is a synchronous
`EffectValue::Send` matching the delegate case, run the handler **in the same pass**:

```rust
let effect = self.inner.child.reduce((self.inner.to_child)(state), child_action);

if let EffectValue::Send(emitted) = effect.value {
    return Ok(match (self.delegate.extract)(emitted) {
        Ok(d)      => (self.handler)(state, d),                        // handled inline — no store hop
        Err(other) => Effect::send((self.inner.case.embed)(other)),    // not a delegate — bubble as before
    });
}
```

Measured in the prototype, pressing `j`:

```
handled 'j': cursor=1  store_hops_remaining=0  scope_passes=1
```

**One reduce pass, zero store hops** — against 6 hops (and 6 whole-state clones) in tgpt today. Unhandled keys
still bubble correctly (`unhandled 'x' bubbles as: Delegated(Noop('x'))`).

Two caveats to state plainly: it changes ordering semantics (the delegate is handled before the parent's
effect is returned), and it covers only *synchronous* delegates, not ones emitted from async effects. That
limitation happens to be irrelevant here — 100% of tgpt's `Delegated::Noop` chain is synchronous.

### 4.7 `Effect::quit` breaks encapsulation

`effect.rs:32` — `map` preserves `Quit` verbatim, so any leaf feature can terminate the application without
its parent's consent. tgpt routes this politely through `navigation::DelegatedAction::Exit` (`entry.rs:87`),
but nothing enforces that. Either keep the primitive and document the hazard, or gate it behind a root-only
marker so only the store's owner can construct it.

---

## 5. Proposed engine redesign

- **Drop `State: Clone + PartialEq`.** Reduce in place through `&mut State` under the lock: no clone, no
  comparison, no `unsafe`. This removes all of §3's per-hop cost, resolves 2.2, and lets `SharedFocus`
  collapse to a plain field.
- **Replace `ReentrantMutex` with `RwLock`**, so renders take a read lock and the reducer takes a write lock.
  Resolves 2.3 and stops renders from stalling the engine.
- **Replace `broadcast::Sender<()>`** (`engine.rs:46`, capacity 10) with `tokio::sync::watch<u64>` carrying a
  generation counter. `watch` coalesces by construction and never lags, so the `RecvError::Lagged` arm
  disappears from `main.rs:101-104`, from `benches/benchmark.rs:57`, and from the README example.
- **Handle `EffectValue::Send` inline**, draining synchronous sends within one lock acquisition instead of
  re-enqueueing (`engine.rs:130`):

```rust
const MAX_SYNC_DEPTH: usize = 64;

fn process<S, A>(data: &EngineData<S, A>, action: A) -> Effect<A> {
    let mut guard = data.state.write();
    let mut effect = data.reducer.reduce(&mut guard, action);

    let mut depth = 0;
    while let EffectValue::Send(next) = effect.value {
        depth += 1;
        if depth > MAX_SYNC_DEPTH {
            log::error!("synchronous effect chain exceeded {MAX_SYNC_DEPTH}; dropping");
            return Effect::none();
        }
        effect = data.reducer.reduce(&mut guard, next);
    }

    drop(guard);                       // async effects must spawn *after* the lock is released
    let generation = data.generation.fetch_add(1, Ordering::Relaxed) + 1;
    let _ = data.redraw.send(generation);
    effect
}
```

  Two subtleties: async effects must spawn after the guard drops, and the cycle guard becomes mandatory once
  sends are inlined — a reducer pair that sends to each other would otherwise livelock while holding the write
  lock.

- **If change-suppression is still wanted**, make it opt-in — a `changed: bool` hint returned by the reducer,
  or a specialization for `State: PartialEq` — rather than a mandatory bound that costs a deep clone.
  Unconditional redraw is fine here: `watch` coalesces, and tgpt redraws the whole screen regardless.

---

## 6. Effect API additions

### `merge` / `concat`

tgpt fakes both. `conversation.rs:595-599` spawns an entire async task to send one action:

```rust
// before
Effect::run(|sender| async move {
    let tooltip = Tooltip::new(TooltipKind::Success, "Yanked!".to_string());
    sender.send(Action::ScheduleTooltip(tooltip));
})

// after
Effect::send(Action::ScheduleTooltip(Tooltip::new(TooltipKind::Success, "Yanked!".into())))
```

Add `Effect::send_all(iter)` too — `conversation.rs:541-544,555-557` loop `send.send(..)` per message.

### Cancellation — fixes 2.7

```rust
pub trait CancelId: std::hash::Hash + Eq + Send + Sync + 'static {}

impl<A: Send + 'static> Effect<A> {
    pub fn cancellable(self, id: impl CancelId) -> Self;
    pub fn cancel(id: impl CancelId) -> Self;
}
```

`EffectValue` gains a `Cancellable { inner, id }` variant so `map` recurses through it and the id survives
scoping. The engine keeps `HashMap<CancelKey, Vec<AbortHandle>>` — registering on spawn, deregistering on
completion (which 2.1's new `join_next` branch now observes), and aborting on `cancel`.

```rust
#[derive(Hash, PartialEq, Eq)]
struct StreamId(Uuid);

// conversation.rs:503 — tag the stream
Effect::run(|send| async move { /* ... */ }).cancellable(StreamId(conversation_id))

// chat.rs:146 — cancel it when the user switches conversations
chat_sidebar::Delegated::Select(history) => {
    let previous = state.conversation.id.id;
    state.conversation = conversation::State::new(/* ... */);
    Effect::cancel(StreamId(previous))
}
```

### Smaller items

- Make `AnyActionSender: Clone` so an effect can fan out to sub-tasks.
- Consider handing a `CancellationToken` to the `Effect::run` closure, for cooperative teardown mid-stream —
  strictly better than aborting at an arbitrary `await` point during a chat completion.

---

## 7. Store & crate-surface polish

- **`Store` carries `#[doc(hidden)]`** (`store.rs:103`). The crate's primary type is hidden from its own docs,
  taking the 80 lines of scoping documentation written directly above it along with it. Near-certainly
  unintentional.
- **`Effect::value` is `pub`** (`effect.rs:8`) but its type `EffectValue` lives in a private module and is not
  re-exported (`lib.rs:13-18`) — accessible but unnameable, so downstream can neither match on it nor name it.
  Make the field private, or export the type.
- **Inherent `send` / `state` / `observe` on `Store`**, so `use tca::ActionSender` / `use tca::ChangeObserver`
  aren't required to call basic methods (`main.rs:8,38`, `conversation.rs:28`, `conversation_list.rs:14`).
- **Cheap `Store: Clone`**: hold `Arc<Inner>` whose `Drop` aborts, rather than routing clone through `scope`
  (`store.rs:243-245`). Also resolves 2.6, since every handle then shares one lifetime.
- **Drop the blanket `Action: Debug` bound** (`store.rs:106`) — it exists for a single `log::debug!`
  (`engine.rs:73`). Feature-gate it, or move it behind a `Reducer`-supplied describe hook.
- **Seal the plumbing traits** (`StateProvider`, `ActionSender`, `ChangeObserver`) or move them into a
  `#[doc(hidden)]` module. They are public API surface today but exist only for scoping internals.
- **`Store::new` requires an ambient tokio runtime** (`store.rs:164` → `tokio::spawn`). Offer
  `Store::with_handle(..)`, or a `(Store, impl Future)` split, for non-tokio embedders.
- **Pick one blessed constructor.** `Reducer::store()` / `default_store()` exist (`reducer.rs:10,21`) but tgpt
  uses `tca::Store::new::<Feature>` (`main.rs:79`).
- **README drift** (`README.md:44-87`): the example `main` does not compile (`#[tokio::main] fn main` with no
  `async`), and the event loop should lose its `Lagged` arm under §5.

---

## 8. `TestStore`

The largest missing piece, and the direct reason tgpt has zero tests.

```rust
pub struct TestStore<R: Reducer> { /* reducer, state, pending: VecDeque<R::Action> */ }

impl<R: Reducer> TestStore<R>
where
    R::State:  Clone + PartialEq + std::fmt::Debug,
    R::Action: std::fmt::Debug + PartialEq,
{
    pub fn new(reducer: R, state: R::State) -> Self;

    /// Send an action. `expect` mutates a copy of the pre-state into the expected post-state.
    pub async fn send(&mut self, action: R::Action, expect: impl FnOnce(&mut R::State));

    /// Assert the next action emitted by an effect, and the state change it causes.
    pub async fn receive(&mut self, action: R::Action, expect: impl FnOnce(&mut R::State));

    pub fn skip_receive(&mut self, count: usize);

    /// Panics if any action or in-flight effect remains unasserted.
    pub async fn finish(self);
}
```

Three design points:

1. **Drive the reducer synchronously** — no `tokio::spawn` — so tests are deterministic.
2. **Assert exhaustivity**, not just state. Every emitted action must be consumed by a `receive` or explicitly
   skipped. This is what makes TCA tests catch regressions that state-only assertions miss.
3. **`State: PartialEq + Debug` belongs here**, in the test harness, where it earns its cost — precisely the
   bounds §5 removes from the runtime. This inversion is the cleanest justification for that breaking change:
   the constraint isn't deleted, it's moved to where it pays for itself.

```rust
#[tokio::test]
async fn tab_cycles_focus() {
    let mut store = TestStore::new(chat::Feature, chat::State::new(Uuid::nil(), None));
    store.send(chat::Action::Event(key(KeyCode::Tab)), |s| s.current_focus = CurrentFocus::Sidebar).await;
    store.send(chat::Action::Event(key(KeyCode::Tab)), |s| s.current_focus = CurrentFocus::Conversation).await;
    store.finish().await;
}
```

This test is impossible today for two independent reasons: `chat::Feature::reduce` cannot be given a
substitute clock or client, and `SharedFocus`'s `Arc<RwLock>` (§3) makes expected-vs-actual comparison
meaningless because both sides alias the same cell.

Pair it with dependency injection, which §4.1's instance reducers unlock: an injected `HistoryStore` trait
replacing `dirs::home_dir()` + `std::fs` in `conversation_list::Action::Reload`
(`conversation_list.rs:123-147`), and an injected clock for `ScheduleTooltip`'s `tokio::time::sleep`
(`conversation.rs:462-466`).

---

## 9. Migration sketch

Ordered lowest-risk first, with the tgpt diff each step unlocks.

| Step | Change | Unlocks in tgpt | Independent? |
|---|---|---|---|
| 1 | Engine correctness (§2.1, 2.4–2.6) | — (internal only) | yes |
| 2 | Engine redesign (§5) | Deletes `SharedFocus` (`chat.rs:30-81`) and `textfield`'s `PartialEq` | must precede 5 |
| 3 | Effect combinators + cancellation (§6) | Fixes the stale-stream bug (2.7) | yes |
| 4 | Instance reducers, `Scope`, `ScopeOptional`, `case!`, `on_delegate` (§4) | Deletes 3 `panic!`s, 15 routing sites, 13 dead `Delegated` arms | must precede 5 |
| 5 | `TestStore` + DI refactor (§8) | First tests | needs 2 and 4 |
| 6 | Crate-surface polish, README (§7) | — | yes |

Steps 1, 3, and 6 are landable independently and immediately. Step 2 delivers the largest win per unit of
work: it is confined to `engine.rs`/`store.rs` plus the removal of two bounds, and it eliminates §3 entirely.

---

## 10. Prototype: what was verified, and what changed because of it

A working prototype of §4 was compiled and run (~200 LoC, `Reducer` / `CasePath` / `case!` / `Scope` /
`ScopeOptional` / `ScopeWithDelegate` / `Combine`, exercised against a `moves` → `conversation` →
`chat_loader` hierarchy mirroring tgpt's).

**Confirmed:**

- `case!` works in both pattern and expression position, and in `const` position.
- fn pointers satisfy `Effect::map`'s bound, so `embed` passes straight through.
- `ScopeOptional` degrades to a logged no-op when child state is absent — no panic.
- Inline delegate interception collapses a handled keypress to **1 reduce pass, 0 store hops** (from 6).
- Unhandled actions still bubble correctly through the delegate chain.

**Three proposals changed as a direct result:**

1. **State projections must be `fn` pointers.** The natural generic form `F: Fn(&mut PS) -> &mut R::State`
   does not compile — closure inference fails the higher-ranked lifetime requirement, with an error that
   surfaces at the *call site*, not the definition. Anyone implementing this from the "obvious" signature
   would lose time here.
2. **`.then()` is a router, not a broadcaster.** Rust ownership cannot give one owned action to two reducers.
   This forced the `try_reduce -> Result<Effect, Action>` signature in §4.1 — a real, language-driven
   divergence from Swift TCA's `body`, not a simplification.
3. **`on_delegate` alone is not a performance win.** The first prototype showed the cursor unmoved after one
   pass, because the delegate still round-trips. That is what motivated the inline-interception variant in
   §4.6, and why it is presented as the part that actually collapses the hop count.

Two runtime claims were also measured rather than asserted: `JoinSet` retained all 1,000 completed tasks
(§2.1), and a send after loop exit returned `Ok` rather than erroring (§2.4).

**Not prototyped:** §5's engine redesign, §6's cancellation registry, §8's `TestStore`, and §4.5's
`scope_if_some` borrow question — the one open design issue in this document.

---

## 11. Implementation notes

Everything above was subsequently built and tgpt migrated onto it. Five things came out differently from the
proposal; they are recorded here so the document does not read as more prescient than it was.

**`scope_if_some`'s borrow question resolved in favour of the closure form** (§4.5, flagged as open). Holding
a read guard on the parent for the duration of `body` makes the projection unable to stop resolving midway,
which is what lets the scoped store's `state()` be infallible. `ctx` borrows fine. `chat_loader::ui` and
`auth::ui` both use it; the latter no longer clones config state into the modal closure.

**Dead `Delegated(_)` arms cannot be deleted**, per the correction in §4.6 — Rust exhaustiveness keeps them
even once they are unreachable.

**Downward routing still costs one action per level.** Inline interception collapses the *return* path (the
`Delegated::Noop` chain), but a parent that turns `Event` into `Child(Event)` via `Effect::send` still spends
one step per level going down. The engine now drains those inline under a single write lock with no clone, so
they are nearly free — but they are still distinct reduce passes, and a test asserting them sees each one. The
migrated tgpt settles an unclaimed keypress in ≤3 steps, against ~10 whole-state clones before.

**`Reducer` kept `reduce` as the required method**, with `try_reduce` defaulting to claiming everything.
The prototype had `try_reduce` required, which taxed every leaf feature with an `Ok(...)` wrapper for no gain.
Combinators override both.

**`TestStore` grew three methods the sketch lacked**, each forced by real use:
* `settle()` — applies queued actions until the queue drains, for tests about the state a keypress settles
  into rather than each hop. Without it, every test had to spell out the whole downward routing chain.
* `receive_next()` — asserts a state transition without naming the action, and the `Action: PartialEq` bound
  moved off the main impl onto `receive` alone. tgpt's actions carry third-party payloads and cannot
  reasonably be `PartialEq`; requiring it would have made the harness unusable there.
* `pending_len()` — lets a test assert how many actions a change costs.

Also worth noting for anyone writing tests: `TestStore` needs no runtime of its own, but it polls async
effects once to capture what they emit, so a test whose effects touch `tokio::time` must be `#[tokio::test]`.
