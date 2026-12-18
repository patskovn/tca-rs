use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::collections::hash_map::{DefaultHasher, Entry};
use std::hash::{BuildHasherDefault, Hash, Hasher};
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
    fn dyn_eq(&self, other: &dyn AnyCancelId) -> bool;
    fn as_any(&self) -> &dyn Any;
    fn type_name(&self) -> &'static str;
}

impl<T: CancelId> AnyCancelId for T {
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
///
/// One pointer and its vtable, with the hash kept beside the id rather than
/// in the key: an [`Effect`](crate::Effect) can hold a key, and every effect
/// is as big as the biggest thing one can hold.
#[derive(Clone)]
pub struct CancelKey(Arc<Hashed<dyn AnyCancelId>>);

struct Hashed<Id: ?Sized> {
    /// The id's hash, worked out once, while its type is still known. An
    /// effect's id is looked up when it starts, when it ends, and when it
    /// is cancelled; hashing it through a `dyn Hasher` each time was most
    /// of what tagging an effect cost.
    hash: u64,
    id: Id,
}

impl CancelKey {
    pub(crate) fn new<T: CancelId>(id: T) -> Self {
        let mut hasher = DefaultHasher::new();
        // The type goes in too, so that, say, `StreamId(1)` and `TimerId(1)`
        // land in different buckets rather than relying on `dyn_eq` alone.
        TypeId::of::<T>().hash(&mut hasher);
        id.hash(&mut hasher);
        Self(Arc::new(Hashed {
            hash: hasher.finish(),
            id,
        }))
    }
}

impl Hash for CancelKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.hash);
    }
}

impl PartialEq for CancelKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.hash == other.0.hash && self.0.id.dyn_eq(&other.0.id)
    }
}

/// Passes on the hash a [`CancelKey`] already carries, rather than hashing
/// it a second time.
#[derive(Default)]
struct Prehashed(u64);

impl Hasher for Prehashed {
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("only a CancelKey is hashed here, and it writes one u64");
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

impl Eq for CancelKey {}

impl std::fmt::Debug for CancelKey {
    /// Ids need not be `Debug`, so this names the type and no more.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CancelKey({})", self.0.id.type_name())
    }
}

/// The ids an effect runs under: its own, and those of every `cancellable`
/// effect it sits inside.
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

    /// The ids of `inner` added to those of `outer`: what an effect tagged
    /// `inner` runs under when it is reached through one tagged `outer`.
    ///
    /// Nearly always one of the two is empty, and the other is passed on as
    /// it is.
    pub(crate) fn under(inner: Option<Arc<Tags>>, outer: Option<Arc<Tags>>) -> Option<Arc<Tags>> {
        match (inner, outer) {
            (None, outer) => outer,
            (inner, None) => inner,
            (Some(inner), outer) => inner
                .ids()
                .fold(outer, |outer, id| Tags::with(id.clone(), outer)),
        }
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

impl std::fmt::Debug for Tags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.ids()).finish()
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

/// The effects known under one id, in the order they were started.
///
/// Nearly always there is one: an id names a request, a stream, a timer. It
/// is kept in place, and a list is only made when a second effect is started
/// under an id that already has one.
enum Under {
    One(Known),
    Many(Vec<Known>),
}

impl Under {
    fn as_slice(&self) -> &[Known] {
        match self {
            Self::One(known) => std::slice::from_ref(known),
            Self::Many(known) => known,
        }
    }

    fn push(&mut self, known: Known) {
        match self {
            Self::Many(list) => list.push(known),
            Self::One(_) => {
                let Self::One(first) = std::mem::replace(self, Self::Many(Vec::new())) else {
                    unreachable!("matched as one just above");
                };
                *self = Self::Many(vec![first, known]);
            }
        }
    }

    /// Forgets the effect started at `order`. True if none are left.
    fn remove(&mut self, order: u64) -> bool {
        match self {
            Self::One(known) => known.order == order,
            Self::Many(list) => {
                if let Ok(at) = list.binary_search_by_key(&order, |known| known.order) {
                    list.remove(at);
                }
                list.is_empty()
            }
        }
    }

    /// Keeps the effects whose tokens are still held somewhere. Returns how
    /// many those are.
    fn retain_live(&mut self) -> usize {
        match self {
            Self::One(known) => usize::from(known.token.strong_count() > 0),
            Self::Many(list) => {
                list.retain(|known| known.token.strong_count() > 0);
                list.len()
            }
        }
    }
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
    known: HashMap<CancelKey, Under, BuildHasherDefault<Prehashed>>,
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
            let known = Known {
                order: token.order,
                token: Arc::downgrade(token),
                abort: abort.clone(),
            };
            // Tokens are registered in the order they were made, so each
            // list stays sorted and `forget` can search it.
            match self.known.entry(id.clone()) {
                Entry::Occupied(mut under) => under.get_mut().push(known),
                Entry::Vacant(free) => {
                    free.insert(Under::One(known));
                }
            }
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

    /// Takes back a reference to a token that is done with: the one that
    /// came off the queue with an action. If it was the last, the effect is
    /// forgotten.
    ///
    /// An effect whose work ends with nothing of its own left in the queue
    /// lets go of the last reference where the registry does not see it.
    /// Those are found by [`sweep`](Self::sweep).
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
        } in known.as_slice()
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
        if self
            .known
            .get_mut(id)
            .is_some_and(|under| under.remove(order))
        {
            self.known.remove(id);
        }
    }

    /// Drops effects whose tokens are gone.
    ///
    /// `release` forgets an effect when it is handed the last reference, but
    /// the last reference is as often let go of out of sight: by the effect's
    /// work as it ends, or with a sender the effect gave away. Those are
    /// found here. It runs once the number of effects started has doubled,
    /// so its cost per effect stays constant.
    fn sweep(&mut self) {
        let mut left = 0;
        self.known.retain(|_, under| {
            let live = under.retain_live();
            left += live as u64;
            live > 0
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
    fn ids_of_an_effect_are_added_to_those_it_is_reached_under() {
        #[derive(Hash, PartialEq, Eq)]
        struct Id(u8);
        let key = |n| CancelKey::new(Id(n));
        let chain = |ids: &[u8]| {
            ids.iter()
                .fold(None, |outer, id| Tags::with(key(*id), outer))
        };

        // Either side alone is passed on as it is, not rebuilt.
        let outer = chain(&[1]);
        let same = Tags::under(None, outer.clone()).expect("the outer ids");
        assert!(Arc::ptr_eq(&same, outer.as_ref().expect("one id")));
        let inner = chain(&[2]);
        let same = Tags::under(inner.clone(), None).expect("the inner ids");
        assert!(Arc::ptr_eq(&same, inner.as_ref().expect("one id")));
        assert!(Tags::under(None, None).is_none());

        // Both: every id of each, and one shared by the two only once.
        let both = Tags::under(chain(&[2, 3]), chain(&[1, 3])).expect("three ids");
        assert_eq!(both.ids().count(), 3);
        for id in 1..=3 {
            assert!(both.contains(&key(id)));
        }
    }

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

        let known: usize = registry
            .known
            .values()
            .map(|under| under.as_slice().len())
            .sum();
        assert!(known <= 128, "{known} dead effects are still known");
    }
}
