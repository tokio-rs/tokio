use super::{Inject, Pop};
#[cfg(tokio_unstable)]
use super::{Shared, Synced};

#[cfg(tokio_unstable)]
use crate::runtime::metrics::StallTime;
use crate::runtime::task;

use std::sync::atomic::Ordering::Release;

/// Reconciles the global queue's stall state with its length while holding
/// `Inject::synced`, serializing stall state updates with queue mutations so a
/// racing drain cannot leave the timer stuck open on an empty queue.
#[cfg(tokio_unstable)]
#[inline]
fn sync_stall_locked<T: 'static>(
    shared: &Shared<T>,
    stall: Option<&StallTime>,
    _synced: &Synced,
) {
    if let Some(stall) = stall {
        if shared.is_empty() {
            stall.close_if(|| shared.is_empty());
        } else {
            stall.open();
        }
    }
}

/// The multi-thread scheduler's inject queue. Each variant owns its queue and
/// lock topology.
pub(crate) enum InjectQueue<T: 'static> {
    /// A single queue behind a single mutex.
    Locked {
        inject: Inject<T>,
        #[cfg(tokio_unstable)]
        stall: Option<StallTime>,
    },
}

impl<T: 'static> InjectQueue<T> {
    #[cfg(not(tokio_unstable))]
    pub(crate) fn new() -> InjectQueue<T> {
        InjectQueue::Locked {
            inject: Inject::new(),
        }
    }

    #[cfg(tokio_unstable)]
    pub(crate) fn with_stall(stall: Option<StallTime>) -> InjectQueue<T> {
        InjectQueue::Locked {
            inject: Inject::new(),
            stall,
        }
    }

    #[cfg(tokio_unstable)]
    pub(crate) fn stall(&self) -> Option<&StallTime> {
        match self {
            InjectQueue::Locked { stall, .. } => stall.as_ref(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        match self {
            InjectQueue::Locked { inject, .. } => inject.is_empty(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            InjectQueue::Locked { inject, .. } => inject.len(),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        match self {
            InjectQueue::Locked { inject, .. } => inject.is_closed(),
        }
    }

    /// Closes the queue, returns `true` if the queue was open when the
    /// transition was made.
    pub(crate) fn close(&self) -> bool {
        match self {
            InjectQueue::Locked { inject, .. } => inject.close(),
        }
    }

    /// Pushes a value into the queue.
    ///
    /// This does nothing if the queue is closed.
    pub(crate) fn push(&self, task: task::Notified<T>) {
        match self {
            #[cfg(tokio_unstable)]
            InjectQueue::Locked { inject, stall } => {
                let mut synced = inject.synced.lock();
                if synced.is_closed {
                    return;
                }
                // safety: passing correct `Synced`
                unsafe { inject.shared.push(&mut synced, task) }
                sync_stall_locked(&inject.shared, stall.as_ref(), &synced);
            }
            #[cfg(not(tokio_unstable))]
            InjectQueue::Locked { inject } => inject.push(task),
        }
    }

    pub(crate) fn pop(&self) -> Option<task::Notified<T>> {
        match self {
            #[cfg(tokio_unstable)]
            InjectQueue::Locked { inject, stall } => {
                if inject.shared.is_empty() {
                    return None;
                }

                let mut synced = inject.synced.lock();
                // safety: passing correct `Synced`
                let task = unsafe { inject.shared.pop(&mut synced) };
                sync_stall_locked(&inject.shared, stall.as_ref(), &synced);
                task
            }
            #[cfg(not(tokio_unstable))]
            InjectQueue::Locked { inject } => inject.pop(),
        }
    }

    /// Pushes several values into the queue.
    ///
    /// This does nothing if the queue is closed.
    pub(crate) fn push_batch<I>(&self, iter: I)
    where
        I: Iterator<Item = task::Notified<T>>,
    {
        match self {
            #[cfg(tokio_unstable)]
            InjectQueue::Locked { inject, stall } => {
                inject.push_batch_with_stall(iter, stall.as_ref())
            }
            #[cfg(not(tokio_unstable))]
            InjectQueue::Locked { inject } => inject.push_batch(iter),
        }
    }

    /// Pops up to `n` values from the queue, passing an iterator over them to
    /// `f`. Any values `f` does not consume are removed from the queue and
    /// dropped.
    pub(crate) fn pop_n<R>(&self, n: usize, f: impl FnOnce(Pop<'_, T>) -> R) -> R {
        match self {
            #[cfg(tokio_unstable)]
            InjectQueue::Locked { inject, stall } => {
                let mut synced = inject.synced.lock();
                // safety: passing correct `Synced`
                let ret = f(unsafe { inject.shared.pop_n(&mut synced, n) });
                sync_stall_locked(&inject.shared, stall.as_ref(), &synced);
                ret
            }
            #[cfg(not(tokio_unstable))]
            InjectQueue::Locked { inject } => inject.pop_n(n, f),
        }
    }

    /// Pops every task from the queue into `dst`, atomically with respect to
    /// concurrent pushes.
    #[cfg(all(tokio_unstable, feature = "taskdump"))]
    pub(crate) fn drain_into(&self, dst: &mut Vec<task::Notified<T>>) {
        match self {
            InjectQueue::Locked { inject, stall } => {
                let mut synced = inject.synced.lock();
                // safety: passing correct `Synced`
                while let Some(task) = unsafe { inject.shared.pop(&mut synced) } {
                    dst.push(task);
                }
                sync_stall_locked(&inject.shared, stall.as_ref(), &synced);
            }
        }
    }
}

impl<T: 'static> Inject<T> {
    /// Pushes several values into the queue.
    #[cfg_attr(tokio_unstable, allow(dead_code))]
    #[inline]
    pub(crate) fn push_batch<I>(&self, iter: I)
    where
        I: Iterator<Item = task::Notified<T>>,
    {
        self.push_batch_with_stall(
            iter,
            #[cfg(tokio_unstable)]
            None,
        );
    }

    #[inline]
    fn push_batch_with_stall<I>(
        &self,
        mut iter: I,
        #[cfg(tokio_unstable)] stall: Option<&StallTime>,
    ) where
        I: Iterator<Item = task::Notified<T>>,
    {
        let first = match iter.next() {
            Some(first) => first.into_raw(),
            None => return,
        };

        // Link up all the tasks.
        let mut prev = first;
        let mut counter = 1;

        // We are going to be called with an `std::iter::Chain`, and that
        // iterator overrides `for_each` to something that is easier for the
        // compiler to optimize than a loop.
        iter.for_each(|next| {
            let next = next.into_raw();

            // safety: Holding the Notified for a task guarantees exclusive
            // access to the `queue_next` field.
            unsafe { prev.set_queue_next(Some(next)) };
            prev = next;
            counter += 1;
        });

        // Now that the tasks are linked together, insert them into the
        // linked list.
        //
        // safety: the batch was linked just above from `Notified`s this
        // function took ownership of, satisfying both obligations.
        unsafe {
            self.push_batch_inner(
                first,
                prev,
                counter,
                #[cfg(tokio_unstable)]
                stall,
            )
        };
    }

    /// Inserts several tasks that have been linked together into the queue.
    ///
    /// The provided head and tail may be the same task. In this case, a
    /// single task is inserted.
    ///
    /// # Safety
    ///
    /// The caller must own the `Notified` for each of the `num` tasks, and
    /// the tasks must be linked from `batch_head` to `batch_tail` through
    /// their `queue_next` fields, with `batch_tail`'s `queue_next` unset.
    #[inline]
    unsafe fn push_batch_inner(
        &self,
        batch_head: task::RawTask,
        batch_tail: task::RawTask,
        num: usize,
        #[cfg(tokio_unstable)] stall: Option<&StallTime>,
    ) {
        debug_assert!(unsafe { batch_tail.get_queue_next().is_none() });

        let mut synced = self.synced.lock();

        if synced.is_closed {
            // Drop the lock before dropping the tasks: dropping a task can
            // run arbitrary user `Drop` code, which may reentrantly acquire
            // this lock by scheduling a task.
            drop(synced);

            let mut curr = Some(batch_head);

            while let Some(task) = curr {
                // safety: per this function's contract, the caller owns each
                // task's `Notified` and linked the batch through `queue_next`;
                // reconstituting the `Notified` here takes that ownership.
                curr = unsafe { task.get_queue_next() };

                let _ = unsafe { task::Notified::<T>::from_raw(task) };
            }

            return;
        }

        if let Some(tail) = synced.tail {
            unsafe {
                tail.set_queue_next(Some(batch_head));
            }
        } else {
            synced.head = Some(batch_head);
        }

        synced.tail = Some(batch_tail);

        // Increment the count.
        //
        // safety: All updates to the len atomic are guarded by the mutex. As
        // such, a non-atomic load followed by a store is safe.
        let len = unsafe { self.shared.len.unsync_load() };

        self.shared.len.store(len + num, Release);
        #[cfg(tokio_unstable)]
        sync_stall_locked(&self.shared, stall, &synced);
    }

    /// Pops up to `n` values from the queue, passing an iterator over them to
    /// `f`. The queue lock is held while `f` runs, so any values `f` does not
    /// consume are removed from the queue and dropped before the lock is
    /// released.
    #[cfg_attr(tokio_unstable, allow(dead_code))]
    pub(crate) fn pop_n<R>(&self, n: usize, f: impl FnOnce(Pop<'_, T>) -> R) -> R {
        let mut synced = self.synced.lock();
        // safety: passing correct `Synced`
        f(unsafe { self.shared.pop_n(&mut synced, n) })
    }
}
