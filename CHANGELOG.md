# Changelog

## 0.4.0 — 2026-12-27

Two things: what a store needs to drive a GUI rather than a terminal, and a
second pass over what it costs, this time under the load an application
gives it rather than one cost at a time.

Nothing public was removed, and code written against 0.3.0 compiles as it
is but for one type: `observe` and `observe_map` return an `Observer` where
they returned Tokio's `watch::Receiver`. Some behaviour did change too, `send`
above all. Both are under "Behaviour to know about".

### Added

- **`Store::observe_map`**: watch one part of the state, and be told only
  when it changes. The store works the value out after each action and wakes
  an observer only if its value moved, so an action costs the wake-up of the
  views it concerns, however many views there are. On a scoped store the
  projection is given the child's state.
- **`Tracked<T>`**: a part of the state with a revision that moves whenever
  it is borrowed mutably. It makes "has this list changed?" a comparison of
  two numbers, which is what `observe_map` needs to watch something too big
  to clone and compare after every action.
- **`ForEach`**: runs a child reducer on whichever element of a collection
  an action names, with `on_delegate` as `Scope` has it. The collection can
  be anything a lookup by id can be written for.
- **`case!` for cases with several fields**: `case!(Action::Row(id, action))`
  and `case!(Action::Moved { from, to })` are paths to a tuple of the fields.
- **`KeyPath` and `path!`**: `path!(State.child)` is a path to a part of
  the state, as `case!(Action::Child)` is to a case of the action. The two
  place a child in its parent, and the same pair scopes the reducer,
  `Scope::at(path, case, child)`, and the store, `store.scope_at(path, case)`.
  A path leads through any number of fields, those of tuples included, and
  can be kept in a constant. `Scope::new` and `Store::scope` are as they
  were, for a child reached by more than a field.
- **`Store::new_on`**: starts a store on a runtime from outside it, for an
  application whose main thread is not Tokio's.
- **`Store::new_with_executor` and `Executor`**: runs a store on an executor
  that is not Tokio's, with no Tokio runtime anywhere. An executor is
  anything that can be handed a task: a closure, or a type that sends the
  store's loop one way (`spawn_loop`) and its effects another (`spawn`), as a
  GUI wants, with reducers on the main thread and effects on a pool.
  Cancelling, quitting, dropping the last handle and a reducer's panic do
  there what they do on Tokio; the store ends its own tasks rather than
  asking the executor to. `examples/gpui` runs a store on GPUI 0.3 this way,
  and `examples/gpui-counter` is a small application on top of it: a text
  field, a counter and a button. `examples/gpui-split` is two screens with
  separate states in one window, each view woken only by its own.
- **`Reader`**: `store.reader()` reads the state for a view and tells when
  what it read has changed. Nothing says what the view depends on: reading
  does. It notes each `Tracked` value read while the state is borrowed from
  it, and `changed()` waits for one of them to be written, so a view is
  woken by the fields it drew and by no others, with no projection to write
  and nothing to clone and compare.
- **`#[tca::state]`**: put above a state struct, it keeps every field in a
  `Tracked`, which is what a `Reader` goes by. A field marked `#[untracked]`
  is left as written. It is a macro of the new crate `tca-rs-macros`, which
  `tca-rs` exports: depend on `tca-rs` alone.
- **`Tracked` as the value it holds**: comparison with a bare value, `+=`
  and its kin, indexing, iteration and `From`, so a reducer written for
  plain fields reads the same once they are tracked. `get`, `set` (which
  wakes no one when it changes nothing), `replace` and `take` beside them.
- `tests/allocations.rs` counts what the store allocates on each path and
  fails if a path starts allocating more. `benches/workloads.rs` measures the
  store as something grows: views watching, effects in flight, the rate one
  effect sends at, the runtime it is on.

### Fixed

- **An id did not cover what its effect's actions started.** `cancellable`
  is documented to cover everything an effect leads to: its work, the
  actions it sends, and the effects those start in turn. `TestStore` did
  that. The store stopped at the actions: an effect started by an action
  that a cancellable effect had sent from its task ran under no id, so
  cancelling the id left it running, and a test could pass on something the
  application never did. The store now starts it under the ids of the effect
  that sent the action. See "Behaviour to know about".

### Faster

| Benchmark | Before | After | |
|---|---|---|---|
| An effect sending 10 000 actions, multi-threaded runtime with drivers | 7.45 ms | 198 µs | 38× |
| 1000 actions in a burst, the same runtime | 659 µs | 37.0 µs | 18× |
| 100 000 actions in a burst, the same runtime | 76.6 ms | 9.54 ms | 8.0× |
| 1000 actions in a burst, one thread, with drivers | 47.0 µs | 16.0 µs | 2.9× |
| 1000 plain actions in a burst, store on another thread | 73.3 µs | 36.8 µs | 2.0× |
| 1000 cancellable effects finishing, 1000 more registered | 517 µs | 352 µs | 1.5× |
| 1000 actions in a burst, one thread, no drivers | 22.1 µs | 15.6 µs | 1.4× |
| 1000 plain actions in a burst | 24.9 µs | 17.9 µs | 1.4× |
| 1000 searches, each cancelling the one before | 250 µs | 183 µs | 1.4× |
| An effect sending 10 000 actions, one thread | 246 µs | 185 µs | 1.3× |
| 1000 round trips through an async effect | 157 µs | 120 µs | 1.3× |
| The same, cancellable | 251 µs | 196 µs | 1.3× |
| 1000 async effects started two scopes down | 194 µs | 159 µs | 1.2× |
| 1000 nested dispatches, three levels | 52.0 µs | 45.1 µs | 1.2× |
| 1000 actions one at a time, each waited for | 130 µs | 119 µs | 1.1× |
| The same, store on another thread | 5.25 ms | 5.22 ms | same |
| One action fanning out into 1000 sends | 5.73 µs | 5.68 µs | same |
| Routing an action to the last of sixteen siblings | 108 ns | 113 ns | same |

And what only `observe_map` could change, 1000 actions one at a time with each
view drawing one part of the state:

| Views | `observe` | `observe_map` | |
|---|---|---|---|
| 1 | 148 µs | 183 µs | 0.8× |
| 10 | 633 µs | 196 µs | 3.2× |
| 100 | 4.95 ms | 329 µs | 15× |

Measured on an Apple-silicon laptop, old and new run alternately, the best of
two rounds each. Timings on it move by a few percent from run to run, and
the smallest differences in the table are within that.

Where the gains came from:

- **A turn is bounded by time, not by a count.** The loop used to make way
  for other tasks, and tell observers, every sixteen actions. For quick
  reducers that is every few hundred nanoseconds, and making way costs more
  than that: on a runtime with drivers it polls them, and each notification
  wakes the thread that is watching. A turn now runs until the queue is
  empty or 100 µs have passed. This is most of the difference on a
  multi-threaded runtime.
- **Effects that have ended are no longer waited for.** They were kept in a
  `JoinSet`, which the loop polled on every turn and which woke it once for
  each effect that ended. They are now kept in a list that is cleared of
  ended ones each time it doubles. The loop waits on one thing, its queue.
- **A cancellation id is hashed once**, when it is made, rather than through
  a `dyn Hasher` each time it is looked up; and the one effect an id usually
  has is kept in place rather than in a list of its own.
- **`cancellable` no longer boxes the effect it tags.** The ids are kept
  beside the effect. A cancellable effect is six allocations where it was
  seven; an effect that cannot be cancelled is three, and an action that
  starts nothing is none, as before.
- **`observe_map`** is itself the gain for a window of many views: with
  `observe` every action wakes every view.

### Behaviour to know about

- **`send` reduces at once on the loop's thread.** Called where the store's
  loop runs, `send` now reduces the action before it returns: the state read
  back straight afterwards shows it, and observers have been told. That is
  what a user interface needs, with the store on its main thread, to keep a
  control and the state it shows in step. From any other thread, before the
  loop has first run, while this thread holds what `state()` returned, and
  from inside a reducer, the action is queued as before. Either way actions
  are reduced one at a time, in the order they were sent.
- **`observe` and `observe_map` return an `Observer`.** It wraps the Tokio
  `watch` receiver they returned and has its methods: `changed`, `borrow`,
  `borrow_and_update`, `has_changed`. Only code that names the type has to
  change. It is there for the next point.
- **Sending while holding a value borrowed from an observer panics.** With
  `send` reducing at once, telling observers under that borrow would lock
  the thread against itself for good. The panic says so, and the store goes
  on; let the borrowed value go before sending.

- **Cancelling reaches further.** With the fix above, cancelling an id also
  ends the effects started by actions the cancelled effect sent. A search
  under an id whose results start a save now takes the save with it when the
  search is cancelled. Work that has to outlive the id should be started by
  an action that does not come from the effect, or the cancel should be
  narrower. Effects that are not cancellable, and the actions you send
  yourself, are as they were.
- **Notifications under load.** An action on its own is told of at once, as
  before. A run of them used to be told of twice in every sixteen; it is now
  told of at the first and at the end of each turn, and a turn lasts up to
  100 µs. Every action is still followed by a notification, and the
  generation still counts every action.
- **Making way.** Other tasks on the store's thread used to be let in every
  sixteen actions; now they are let in when a turn has run for 100 µs with
  more still waiting.
- **Effects that end quietly are forgotten later.** An effect whose work has
  ended, and which has nothing left in the queue, used to be forgotten at
  once. It is now forgotten when the list is next cleared. Nothing about
  cancelling changes: an ended effect has nothing to cancel.
- **`Effect::map` asks for `Clone` where it asked for `Copy`.** Everything
  that was accepted still is.
- **A store dropped before its loop first ran** is cleaned up like any
  other. Nothing could be seen of this before; it matters now that watchers
  hold on to scoped stores.

### Not faster

- Routing an action past a sibling that does not claim it costs about a
  third of a nanosecond more than it did (108 ns to 113 ns past fifteen of
  them). An `Effect` is as big as it was, but laid out differently.
- Deriving a scoped store costs a nanosecond or so more (two of them, 18 ns
  to 21 ns): a store is now two reference counts, one for what it reads and
  sends through and one for keeping the loop running.
- With a single view that every action concerns, `observe_map` is slower
  than `observe`, by about 35 ns an action: the value is worked out, compared
  and sent, where `observe` sends a number. It pays from the second view on.
- A thousand actions on a multi-threaded runtime, each waited for, still
  cost two thread wake-ups apiece: about 5 ms, as in 0.3.0.
- On an executor of your own an effect is two allocations more than on
  Tokio, five where Tokio has three: the switch that ends it, and the box
  that holds the two together, about 10 ns (128 µs against 119 µs for a
  thousand round trips on the same runtime). Tokio ends a task itself;
  another executor is not asked to. Actions cost the same on both.
- An effect started by an action that a cancellable effect sent can now be
  cancelled, and costs what a cancellable effect does: about 50 ns more than
  it did, for its token and its place under the id (283 ns to 333 ns for a
  cancellable request whose reply starts another). Nothing else on the
  effect paths moved with that fix.

## 0.3.0 — 2026-11-22

A review of the engine for what happens when things go wrong, and for what
it costs. No public item was removed or changed, so code written against
0.2.0 compiles as it is. Some behaviour did change, all of it listed under
"Behaviour to know about" below.

### Fixed

- **A reducer panic left a dead store looking alive.** The engine's task
  ended but `observe()` stayed open, so an event loop waited on it for ever
  while actions piled up unread. The store now stops as it does for
  `Effect::quit`: observers are told, effects are ended, later actions are
  dropped.
- **A cycle of sends could hang the engine.** The guard only counted a bare
  `Effect::send`. A reducer that sent to itself from inside a `merge` or a
  `cancellable` span for ever, with memory growing. Every send is counted now.
- **Cancelling did not stop what an effect had already sent.** The task was
  aborted, but an action it had queued a moment earlier was still reduced,
  and so was anything sent later through a sender it had handed to another
  task or thread. A reply arriving just as it stops being wanted is the usual
  way a cancelled request writes into whatever replaced it. Every action now
  carries its effect's token, and is dropped once the effect is cancelled —
  whether or not the effect's own work had already ended.
- **An effect tagged twice answered to one id only.**
  `effect.cancellable(Inner).cancellable(Outer)` was registered under `Inner`
  alone, so a parent could not cancel what a child had already tagged.
- **A store that had quit went on queueing** whatever effect senders sent it,
  with nothing left to read the queue.
- **`TestStore` showed an order the store never runs in.** It received merged
  sends backwards (the same bug `5153b99` fixed in the store) and breadth
  first, and it ignored `cancel` and `quit`. See "Order" in its docs.
- **The generation was not stored while no one observed**, so a late observer
  read a stale one.
- `TestStore::receive_next` documented a return value it does not have.

### Faster

Measured with `cargo bench`, before and after, on the same machine.

| Benchmark | Before | After | |
|---|---|---|---|
| One action fanning out into 1000 sends | 50.9 µs | 8.4 µs | 6.1× |
| Deriving two scoped stores | 192 ns | 35 ns | 5.6× |
| 1000 cancellable effects finishing, 1000 more registered | 2.72 ms | 0.77 ms | 3.6× |
| 1000 plain actions in a burst | 80.1 µs | 32.6 µs | 2.5× |
| The same, store on another thread | 163 µs | 75 µs | 2.2× |
| 1000 async effects started two scopes down | 506 µs | 284 µs | 1.8× |
| 1000 nested dispatches, three levels | 131 µs | 82 µs | 1.6× |
| 1000 round trips through an async effect | 343 µs | 220 µs | 1.6× |
| 1000 actions one at a time, each waited for | 189 µs | 185 µs | same |
| The same, store on another thread | 7.74 ms | 7.75 ms | same |

Reading state, cloning a store and routing through `Scope` were already a
few nanoseconds and are unchanged.

The last two rows are how an application actually uses a store, and they did
not move: one action at a time costs what it costs to hand it to the store's
task and wake the observer. On a multi-threaded runtime that is two thread
wake-ups, about 8 µs.

Where the gains came from:

- Everything an action sets off is reduced under one hold of the state lock,
  and the loop's buffers are kept between actions, so a pass allocates
  nothing once warm.
- Actions already waiting in the queue share notifications. Telling observers
  was most of what an action cost.
- A scoped store is one allocation instead of nine.
- Mapping an async effect hands its future through instead of wrapping it in
  another at every scope.
- A finished effect is forgotten by its own id rather than by searching every
  id in flight.

### Behaviour to know about

- **Notifications.** One action sent from outside is one notification,
  however many actions it sets off. Actions already waiting when the store
  gets to them may share one: observers are told after the first and after
  the last of up to sixteen. Every action is still followed by a
  notification, and the generation still counts every action.
- **Cancellation is final**, as described above. A reducer that relied on
  seeing an action from an effect it had just cancelled no longer will.
- **`TestStore` order.** What an action sends is received before what was
  sent beside it earlier; what async effects send comes after all of that.
  Tests that asserted the old order of merged sends need the new one, which
  is the store's. Actions from a cancelled effect are not received, and a
  quit drops what was pending.
- **A reducer panic stops the store** rather than leaving it half alive.

### Added

- `TestStore::has_quit`, so a test can assert that an action quits.
- `Reducer` for `&R`, `Box<R>` and `Arc<R>`. A parent can keep its children
  and lend them to `Scope` for each action (`Scope::new(.., .., &self.child)`)
  instead of building them, and cloning their dependencies, every time.
- `tests/robustness.rs` and `tests/parity.rs`. The second runs the store and
  the test store on the same scenarios and requires the same order from both.

### Removed

- The `futures` dependency. The library now depends on `log`, `parking_lot`
  and `tokio` only.
- `Store::scope` and `Store::scope_if_some` no longer ask for `Clone` on the
  state projection.
