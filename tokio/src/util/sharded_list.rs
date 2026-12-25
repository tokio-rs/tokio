use std::ptr::NonNull;
use std::sync::atomic::Ordering;

use crate::loom::sync::{Mutex, MutexGuard};
use crate::util::cacheline::CachePadded;
#[cfg(all(tokio_unstable, target_has_atomic = "64"))]
use crate::util::metric_atomics::MetricAtomicU64;
use crate::util::metric_atomics::MetricAtomicUsize;

use super::linked_list::{Link, LinkedList};

/// An intrusive linked list supporting highly concurrent updates.
///
/// It currently relies on `LinkedList`, so it is the caller's
/// responsibility to ensure the list is empty before dropping it.
///
/// Note: Due to its inner sharded design, the order of nodes cannot be guaranteed.
pub(crate) struct ShardedList<L: ShardedListItem> {
    lists: Box<[CachePadded<Shard<L>>]>,
    shard_mask: usize,
}

struct Shard<L: Link> {
    list: Mutex<LinkedList<L>>,
    count: MetricAtomicUsize,
    #[cfg(all(tokio_unstable, target_has_atomic = "64"))]
    added: MetricAtomicU64,
}

impl<L: Link> Shard<L> {
    fn increment_count(&self) {
        let count = self.count.load(Ordering::Relaxed);
        self.count.store(count + 1, Ordering::Relaxed);
    }

    fn decrement_count(&self) {
        let count = self.count.load(Ordering::Relaxed);
        self.count.store(count - 1, Ordering::Relaxed);
    }

    fn increment_added(&self) {
        #[cfg(all(tokio_unstable, target_has_atomic = "64"))]
        {
            let added = self.added.load(Ordering::Relaxed);
            self.added.store(added + 1, Ordering::Relaxed);
        }
    }
}

/// Determines which linked list an item should be stored in.
///
/// # Safety
///
/// Implementations must guarantee that the id of an item does not change from
/// call to call.
pub(crate) unsafe trait ShardedListItem: Link {
    /// # Safety
    ///
    /// The provided pointer must point at a valid list item.
    unsafe fn get_shard_id(target: NonNull<Self::Target>) -> usize;
}

/// Used to get the lock of shard.
pub(crate) struct ShardGuard<'a, L: Link> {
    lock: MutexGuard<'a, LinkedList<L>>,
    shard: &'a Shard<L>,
    id: usize,
}

impl<L: ShardedListItem> ShardedList<L> {
    /// Creates a new and empty sharded linked list with the specified size.
    pub(crate) fn new(sharded_size: usize) -> Self {
        assert!(sharded_size.is_power_of_two());

        let shard_mask = sharded_size - 1;
        let lists = std::iter::repeat_with(|| {
            CachePadded::new(Shard {
                list: Mutex::new(LinkedList::new()),
                count: MetricAtomicUsize::new(0),
                #[cfg(all(tokio_unstable, target_has_atomic = "64"))]
                added: MetricAtomicU64::new(0),
            })
        });
        Self {
            lists: lists.take(sharded_size).collect(),
            shard_mask,
        }
    }

    /// Removes the last element from a list specified by `shard_id` and returns it, or None if it is
    /// empty.
    pub(crate) fn pop_back(&self, shard_id: usize) -> Option<L::Handle> {
        let shard = self.shard_inner(shard_id);
        let mut lock = shard.list.lock();
        let node = lock.pop_back();
        if node.is_some() {
            shard.decrement_count();
        }
        node
    }

    /// Removes the specified node from the list.
    ///
    /// # Safety
    ///
    /// The caller **must** ensure that exactly one of the following is true:
    /// - `node` is currently contained by `self`,
    /// - `node` is not contained by any list,
    /// - `node` is currently contained by some other `GuardedLinkedList`.
    pub(crate) unsafe fn remove(&self, node: NonNull<L::Target>) -> Option<L::Handle> {
        let id = unsafe { L::get_shard_id(node) };
        let shard = self.shard_inner(id);
        let mut lock = shard.list.lock();
        // SAFETY: Since the shard id cannot change, it's not possible for this node
        // to be in any other list of the same sharded list.
        let node = unsafe { lock.remove(node) };
        if node.is_some() {
            shard.decrement_count();
        }
        node
    }

    /// Gets the lock of `ShardedList`, makes us have the write permission.
    pub(crate) fn lock_shard(&self, val: &L::Handle) -> ShardGuard<'_, L> {
        let id = unsafe { L::get_shard_id(L::as_raw(val)) };
        let shard = self.shard_inner(id);
        ShardGuard {
            lock: shard.list.lock(),
            shard,
            id,
        }
    }

    /// Gets the count of elements in this list.
    pub(crate) fn len(&self) -> usize {
        self.lists
            .iter()
            .map(|shard| shard.count.load(Ordering::Relaxed))
            .sum()
    }

    cfg_unstable_metrics! {
        cfg_64bit_metrics! {
            /// Gets the total number of elements added to this list.
            pub(crate) fn added(&self) -> u64 {
                self.lists
                    .iter()
                    .map(|shard| shard.added.load(Ordering::Relaxed))
                    .sum()
            }
        }
    }

    /// Returns whether the linked list does not contain any node.
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Gets the shard size of this `ShardedList`.
    ///
    /// Used to help us to decide the parameter `shard_id` of the `pop_back` method.
    pub(crate) fn shard_size(&self) -> usize {
        self.shard_mask + 1
    }

    #[inline]
    fn shard_inner(&self, id: usize) -> &Shard<L> {
        // Safety: This modulo operation ensures that the index is not out of bounds.
        unsafe { self.lists.get_unchecked(id & self.shard_mask) }
    }
}

impl<'a, L: ShardedListItem> ShardGuard<'a, L> {
    /// Push a value to this shard.
    pub(crate) fn push(mut self, val: L::Handle) {
        let id = unsafe { L::get_shard_id(L::as_raw(&val)) };
        assert_eq!(id, self.id);
        self.lock.push_front(val);
        self.shard.increment_count();
        self.shard.increment_added();
    }
}

cfg_taskdump! {
    impl<L: ShardedListItem> ShardedList<L> {
        pub(crate) fn for_each<F>(&self, mut f: F)
        where
            F: FnMut(&L::Handle),
        {
            let mut guards = Vec::with_capacity(self.lists.len());
            for shard in self.lists.iter() {
                guards.push(shard.list.lock());
            }
            for g in &mut guards {
                g.for_each(&mut f);
            }
        }
    }
}
