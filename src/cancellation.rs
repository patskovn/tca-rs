use std::any::Any;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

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
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CancelKey")
    }
}

/// Tracks in-flight effect tasks by cancellation id.
///
/// Finished handles are pruned opportunistically rather than tracked
/// precisely: the run loop reaps tasks without knowing which id they belonged
/// to, so a stale handle simply aborts nothing.
#[derive(Default)]
pub(crate) struct CancellationRegistry {
    handles: HashMap<CancelKey, Vec<AbortHandle>>,
}

impl CancellationRegistry {
    pub(crate) fn register(&mut self, id: CancelKey, handle: AbortHandle) {
        let entry = self.handles.entry(id).or_default();
        entry.retain(|h| !h.is_finished());
        entry.push(handle);
    }

    /// Aborts every in-flight effect registered under `id`. Returns how many
    /// tasks were still running.
    pub(crate) fn cancel(&mut self, id: &CancelKey) -> usize {
        let Some(handles) = self.handles.remove(id) else {
            return 0;
        };
        let mut aborted = 0;
        for handle in handles {
            if !handle.is_finished() {
                handle.abort();
                aborted += 1;
            }
        }
        aborted
    }

    /// Drops bookkeeping for tasks that have already completed.
    pub(crate) fn prune(&mut self) {
        self.handles.retain(|_, handles| {
            handles.retain(|h| !h.is_finished());
            !handles.is_empty()
        });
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
        assert_eq!(hash(CancelKey::new(StreamId(1))), hash(CancelKey::new(StreamId(1))));
    }
}
