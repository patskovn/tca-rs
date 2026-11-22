use std::any::Any;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use tokio::task::AbortHandle;

/// Anything usable as an effect cancellation identifier.
///
/// Blanket-implemented, so any `#[derive(Hash, PartialEq, Eq)]` type qualifies.
/// Ids of different types never collide, even if they hash identically.
///
/// ```rust
/// #[derive(Hash, PartialEq, Eq)]
/// struct StreamId(u32);
/// ```
pub trait CancelId: Hash + Eq + Send + Sync + 'static {}
impl<T: Hash + Eq + Send + Sync + 'static> CancelId for T {}

/// Object-safe view of a [`CancelId`], so ids of different concrete types can
/// live in one registry.
trait AnyCancelId: Send + Sync {
    fn dyn_hash(&self, state: &mut dyn Hasher);
    fn dyn_eq(&self, other: &dyn AnyCancelId) -> bool;
    fn as_any(&self) -> &dyn Any;
    fn type_name(&self) -> &'static str;
}

impl<T: CancelId> AnyCancelId for T {
    fn dyn_hash(&self, mut state: &mut dyn Hasher) {
        // Mix in the type id so that, say, `StreamId(1)` and `TimerId(1)`
        // land in different buckets rather than relying on `dyn_eq` alone.
        std::any::TypeId::of::<T>().hash(&mut state);
        self.hash(&mut state);
    }

    fn dyn_eq(&self, other: &dyn AnyCancelId) -> bool {
        other
            .as_any()
            .downcast_ref::<T>()
            .is_some_and(|other| self == other)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn type_name(&self) -> &'static str {
        std::any::type_name::<T>()
    }
}

/// A type-erased, cheaply cloneable cancellation id.
#[derive(Clone)]
pub struct CancelKey(Arc<dyn AnyCancelId>);

impl CancelKey {
    pub(crate) fn new(id: impl CancelId) -> Self {
        Self(Arc::new(id))
    }
}

impl Hash for CancelKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.dyn_hash(state);
    }
}

impl PartialEq for CancelKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.dyn_eq(other.0.as_ref())
    }
}

impl Eq for CancelKey {}

impl std::fmt::Debug for CancelKey {
    /// Ids need not be `Debug`, so this names the type and no more.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CancelKey({})", self.0.type_name())
    }
}

/// The ids an effect runs under, innermost first: its own, then those of
/// every `cancellable` effect it sits inside.
///
/// A chain rather than a list, so the effects merged under one id share it.
pub(crate) struct Tags {
    id: CancelKey,
    outer: Option<Arc<Tags>>,
}

impl Tags {
    /// `outer` with `id` added, unless it is in there already.
    pub(crate) fn with(id: CancelKey, outer: Option<Arc<Tags>>) -> Option<Arc<Tags>> {
        if outer.as_ref().is_some_and(|outer| outer.contains(&id)) {
            return outer;
        }
        Some(Arc::new(Tags { id, outer }))
    }

    pub(crate) fn contains(&self, id: &CancelKey) -> bool {
        self.ids().any(|known| known == id)
    }

    fn ids(&self) -> impl Iterator<Item = &CancelKey> {
        let mut next = Some(self);
        std::iter::from_fn(move || {
            let tags = next?;
            next = tags.outer.as_deref();
            Some(&tags.id)
        })
    }
}

/// One started effect that can be cancelled.
///
/// It travels with every action the effect sends. That is what makes
/// cancelling final: aborting the task stops what it has yet to do, but not
/// an action it has already queued, nor one sent later by something it handed
/// its sender to. Those are recognised by their token and dropped.
///
/// The token lives for as long as something may still come from the effect:
/// its work holds it while it runs, each of its senders holds it, and so does
/// each of its actions in the queue.
pub(crate) struct Token {
    cancelled: AtomicBool,
    tags: Arc<Tags>,
    /// Where it stands in the order effects were started.
    order: u64,
}

impl Token {
    /// Whether the effect has been cancelled.
    ///
    /// The store cancels and checks on one task, so it always sees its own
    /// cancellation. A sender on another thread may see it late, and queue an
    /// action the store then drops.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// An effect the registry knows of. The token is held weakly: once it is
/// gone, nothing more can come from the effect and there is nothing to cancel.
struct Known {
    order: u64,
    token: Weak<Token>,
    abort: AbortHandle,
}

/// The effects that can still be cancelled, by id.
///
/// That is more than the ones still running. An effect whose work has ended
/// may have an action waiting in the queue, and cancelling its id must still
/// stop that action: a reply that arrives just as it stops being wanted is
/// the commonest race there is. So an effect is forgotten only when its token
/// is, and until then stays known under every id it has.
#[derive(Default)]
pub(crate) struct Registry {
    /// Under each id, its effects in the order they were started.
    known: HashMap<CancelKey, Vec<Known>>,
    started: u64,
    /// When `started` reaches this, effects whose tokens are gone are swept.
    sweep_at: u64,
}

impl Registry {
    /// A token for an effect about to be started under `tags`.
    pub(crate) fn token(&mut self, tags: Arc<Tags>) -> Arc<Token> {
        self.started += 1;
        Arc::new(Token {
            cancelled: AtomicBool::new(false),
            tags,
            order: self.started,
        })
    }

    /// Records a started effect under each of its ids.
    pub(crate) fn register(&mut self, token: &Arc<Token>, abort: &AbortHandle) {
        if self.started >= self.sweep_at {
            self.sweep();
        }
        for id in token.tags.ids() {
            // Tokens are registered in the order they were made, so each
            // list stays sorted and `forget` can search it.
            self.known.entry(id.clone()).or_default().push(Known {
                order: token.order,
                token: Arc::downgrade(token),
                abort: abort.clone(),
            });
        }
    }

    /// Whether an action that has come off the queue is still wanted: it is
    /// not if the effect that sent it has since been cancelled.
    ///
    /// Asked here, off the queue, because an effect can be cancelled with
    /// its actions already queued behind the action that cancels it.
    pub(crate) fn admits(&mut self, from: Option<Arc<Token>>) -> bool {
        let Some(effect) = from else {
            return true;
        };
        if effect.is_cancelled() {
            return false;
        }
        self.release(effect);
        true
    }

    /// Takes back a reference to a token that is done with: the one an
    /// effect's work held until it ended, or the one that came off the queue
    /// with an action. If it was the last, the effect is forgotten.
    pub(crate) fn release(&mut self, token: Arc<Token>) {
        // Only this registry can make new references, and it is not doing so
        // now, so the count cannot rise behind this check.
        if Arc::strong_count(&token) > 1 {
            return;
        }
        for id in token.tags.ids() {
            self.forget(id, token.order);
        }
    }

    /// Cancels every effect known under `id`, and returns how many.
    pub(crate) fn cancel(&mut self, id: &CancelKey) -> usize {
        let Some(known) = self.known.remove(id) else {
            return 0;
        };
        let mut cancelled = 0;
        for Known {
            order,
            token,
            abort,
        } in &known
        {
            abort.abort();
            let Some(token) = token.upgrade() else {
                continue;
            };
            token.cancelled.store(true, Ordering::Relaxed);
            cancelled += 1;
            // Nothing reports back for a cancelled effect, so it is
            // forgotten under its other ids here.
            for other in token.tags.ids().filter(|other| *other != id) {
                self.forget(other, *order);
            }
        }
        cancelled
    }

    fn forget(&mut self, id: &CancelKey, order: u64) {
        let Entry::Occupied(mut under_id) = self.known.entry(id.clone()) else {
            return;
        };
        let known = under_id.get_mut();
        if let Ok(at) = known.binary_search_by_key(&order, |known| known.order) {
            known.remove(at);
        }
        if known.is_empty() {
            under_id.remove();
        }
    }

    /// Drops effects whose tokens are gone.
    ///
    /// `release` forgets an effect when it is handed the last reference, but
    /// the last reference can also be a sender the effect gave away, dropped
    /// somewhere out of sight. Those are found here. It runs once the number
    /// of effects started has doubled, so its cost per effect stays constant.
    fn sweep(&mut self) {
        let mut left = 0;
        self.known.retain(|_, known| {
            known.retain(|known| known.token.strong_count() > 0);
            left += known.len() as u64;
            !known.is_empty()
        });
        self.sweep_at = self.started + left.max(64);
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.known.is_empty()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Hash, PartialEq, Eq)]
    struct StreamId(u32);

    #[derive(Hash, PartialEq, Eq)]
    struct TimerId(u32);

    #[test]
    fn same_id_is_equal() {
        assert_eq!(CancelKey::new(StreamId(1)), CancelKey::new(StreamId(1)));
    }

    #[test]
    fn different_values_differ() {
        assert_ne!(CancelKey::new(StreamId(1)), CancelKey::new(StreamId(2)));
    }

    #[test]
    fn same_value_of_different_types_does_not_collide() {
        assert_ne!(CancelKey::new(StreamId(1)), CancelKey::new(TimerId(1)));
    }

    #[test]
    fn hashes_agree_with_equality() {
        use std::collections::hash_map::DefaultHasher;
        let hash = |key: CancelKey| {
            let mut hasher = DefaultHasher::new();
            key.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(
            hash(CancelKey::new(StreamId(1))),
            hash(CancelKey::new(StreamId(1)))
        );
    }

    #[test]
    fn debug_names_the_type_of_the_id() {
        let shown = format!("{:?}", CancelKey::new(StreamId(1)));
        assert!(shown.ends_with("StreamId)"), "{shown}");
    }

    fn tags(ids: impl IntoIterator<Item = CancelKey>) -> Arc<Tags> {
        ids.into_iter()
            .fold(None, |outer, id| Tags::with(id, outer))
            .expect("at least one id")
    }

    /// A task that never ends.
    fn task() -> AbortHandle {
        tokio::spawn(std::future::pending::<()>()).abort_handle()
    }

    async fn is_aborted(task: &AbortHandle) -> bool {
        for _ in 0..100 {
            if task.is_finished() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    }

    /// An effect under one id, as the registry sees it once started.
    fn started(registry: &mut Registry, id: CancelKey) -> Arc<Token> {
        let token = registry.token(tags([id]));
        registry.register(&token, &task());
        token
    }

    #[test]
    fn an_id_given_twice_is_kept_once() {
        let both = tags([CancelKey::new(StreamId(1)), CancelKey::new(StreamId(1))]);
        assert_eq!(both.ids().count(), 1);
    }

    #[tokio::test]
    async fn cancelling_aborts_and_marks_what_is_known_under_the_id() {
        let mut registry = Registry::default();
        let token = registry.token(tags([CancelKey::new(StreamId(1))]));
        let running = task();
        registry.register(&token, &running);

        assert_eq!(registry.cancel(&CancelKey::new(StreamId(2))), 0);
        assert!(!token.is_cancelled());

        assert_eq!(registry.cancel(&CancelKey::new(StreamId(1))), 1);
        assert!(token.is_cancelled());
        assert!(is_aborted(&running).await);
        assert!(registry.is_empty());
    }

    /// The last reference coming back means nothing more can come from the
    /// effect, under any of its ids.
    #[tokio::test]
    async fn an_effect_is_forgotten_with_its_last_reference() {
        let mut registry = Registry::default();
        let token = registry.token(tags([
            CancelKey::new(StreamId(1)),
            CancelKey::new(TimerId(1)),
        ]));
        registry.register(&token, &task());

        registry.release(token);

        assert!(registry.is_empty());
    }

    /// Its work has ended, but one of its actions is still in the queue:
    /// cancelling must still reach that action.
    #[tokio::test]
    async fn an_effect_with_an_action_still_queued_can_be_cancelled() {
        let mut registry = Registry::default();
        let held_by_work = started(&mut registry, CancelKey::new(StreamId(1)));
        let held_by_queued_action = held_by_work.clone();

        registry.release(held_by_work);
        assert!(
            !registry.is_empty(),
            "forgotten with an action still queued"
        );

        assert_eq!(registry.cancel(&CancelKey::new(StreamId(1))), 1);
        assert!(held_by_queued_action.is_cancelled());
    }

    #[tokio::test]
    async fn the_last_queued_action_coming_off_forgets_the_effect() {
        let mut registry = Registry::default();
        let held_by_work = started(&mut registry, CancelKey::new(StreamId(1)));
        let held_by_queued_action = held_by_work.clone();

        registry.release(held_by_work);
        assert!(registry.admits(Some(held_by_queued_action)));

        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn an_action_is_wanted_unless_its_effect_was_cancelled() {
        let mut registry = Registry::default();
        let effect = started(&mut registry, CancelKey::new(StreamId(1)));

        assert!(registry.admits(None), "an action from no effect at all");
        assert!(registry.admits(Some(effect.clone())));

        registry.cancel(&CancelKey::new(StreamId(1)));
        assert!(!registry.admits(Some(effect)));
    }

    #[tokio::test]
    async fn a_cancelled_effect_is_forgotten_under_its_other_ids() {
        let mut registry = Registry::default();
        let token = registry.token(tags([
            CancelKey::new(StreamId(1)),
            CancelKey::new(TimerId(1)),
        ]));
        registry.register(&token, &task());

        assert_eq!(registry.cancel(&CancelKey::new(TimerId(1))), 1);

        assert!(registry.is_empty());
    }

    /// Effects sharing an id end in any order; each is forgotten on its own
    /// and the rest stay cancellable.
    #[tokio::test]
    async fn effects_sharing_an_id_are_forgotten_one_by_one() {
        let shared = || CancelKey::new(StreamId(7));
        let mut registry = Registry::default();
        let mut tokens: Vec<_> = (0..5)
            .map(|_| Some(started(&mut registry, shared())))
            .collect();

        for ended in [3, 0, 4] {
            registry.release(tokens[ended].take().expect("ended once"));
        }

        assert_eq!(registry.cancel(&shared()), 2);
        assert!(tokens.iter().flatten().all(|token| token.is_cancelled()));
        assert!(registry.is_empty());
    }

    /// A sender given away can be the last reference, and be dropped where
    /// the registry never hears of it. Such effects must not pile up.
    #[tokio::test]
    async fn effects_whose_tokens_were_dropped_elsewhere_do_not_pile_up() {
        let mut registry = Registry::default();
        for i in 0..10_000 {
            let token = started(&mut registry, CancelKey::new(StreamId(i)));
            drop(token);
        }

        let known: usize = registry.known.values().map(Vec::len).sum();
        assert!(known <= 128, "{known} dead effects are still known");
    }
}
