# Changelog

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
