//! Inject queue used to send wakeups to a work-stealing scheduler

use crate::loom::sync::Mutex;
#[cfg(tokio_unstable)]
use crate::runtime::metrics::StallTime;
use crate::runtime::task;

mod pop;
pub(crate) use pop::Pop;

mod shared;
pub(crate) use shared::Shared;

mod synced;
pub(crate) use synced::Synced;

cfg_rt_multi_thread! {
    mod rt_multi_thread;
    pub(crate) use rt_multi_thread::InjectQueue;
}

mod metrics;

/// Growable, MPMC queue used to inject new tasks into the scheduler and as an
/// overflow queue when the local, fixed-size, array queue overflows.
pub(crate) struct Inject<T: 'static> {
    shared: Shared<T>,
    synced: Mutex<Synced>,
    #[cfg(tokio_unstable)]
    stall: Option<StallTime>,
}

impl<T: 'static> Inject<T> {
    pub(crate) fn new() -> Inject<T> {
        let (shared, synced) = Shared::new();

        Inject {
            shared,
            synced: Mutex::new(synced),
            #[cfg(tokio_unstable)]
            stall: None,
        }
    }

    #[cfg(all(tokio_unstable, feature = "rt-multi-thread"))]
    pub(crate) fn with_stall(stall: Option<StallTime>) -> Inject<T> {
        let (shared, synced) = Shared::new();

        Inject {
            shared,
            synced: Mutex::new(synced),
            stall,
        }
    }

    #[cfg(all(tokio_unstable, feature = "rt-multi-thread"))]
    pub(crate) fn stall(&self) -> Option<&StallTime> {
        self.stall.as_ref()
    }

    /// Reconciles the queue's stall state with its length while holding
    /// `self.synced`, serializing stall state updates with queue mutations so
    /// a racing drain cannot leave the timer stuck open on an empty queue.
    #[inline]
    pub(super) fn sync_stall_locked(&self, _synced: &Synced) {
        #[cfg(tokio_unstable)]
        if let Some(stall) = &self.stall {
            if self.shared.is_empty() {
                stall.close_if(|| self.shared.is_empty());
            } else {
                stall.open();
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.shared.is_empty()
    }

    // Kind of annoying to have to include the cfg here
    #[cfg(any(all(tokio_unstable, feature = "taskdump"), feature = "rt-multi-thread"))]
    pub(crate) fn is_closed(&self) -> bool {
        let synced = self.synced.lock();
        self.shared.is_closed(&synced)
    }

    /// Closes the injection queue, returns `true` if the queue is open when the
    /// transition is made.
    pub(crate) fn close(&self) -> bool {
        let mut synced = self.synced.lock();
        self.shared.close(&mut synced)
    }

    /// Pushes a value into the queue.
    ///
    /// This does nothing if the queue is closed.
    pub(crate) fn push(&self, task: task::Notified<T>) {
        let mut synced = self.synced.lock();
        // safety: passing correct `Synced`
        unsafe { self.shared.push(&mut synced, task) }
        self.sync_stall_locked(&synced);
    }

    pub(crate) fn pop(&self) -> Option<task::Notified<T>> {
        if self.shared.is_empty() {
            return None;
        }

        let mut synced = self.synced.lock();
        // safety: passing correct `Synced`
        let task = unsafe { self.shared.pop(&mut synced) };
        self.sync_stall_locked(&synced);
        task
    }
}
