//! Running the `current_thread` scheduler from a host event loop: a turn
//! of the driver, which waits in a park, then a batch, which a park alone
//! leaves out. See `runtime::event_loop`.
//!
//! The host's idle time is the scheduler's park: `parked` is set while the
//! loop is neither ticked nor parked, so that the first remote wakeup of an
//! idle period unparks the driver, which makes the reactor's descriptor
//! readable, and runs `on_work_available`. As in `Context::park`, `parked`
//! is set before the host re-checks for work in `next_sleep`, and both sides
//! swap, so either the wakeup observes `parked` or the host observes the
//! work queued before it.
//!
//! The exception is a wakeup on the thread of a `LocalEventLoop` between a
//! turn and the host's next `next_sleep` or park, typically from the host's
//! own work completing a task's I/O: the host cannot be asleep, and it must
//! re-check for work before it sleeps, so the wakeup only queues, leaving
//! `parked` for the first wakeup from elsewhere. An `EventLoop` may move
//! between a turn and its `next_sleep`, so no thread is the host's there.

use super::{Context, Core, CoreGuard, CurrentThread, Handle};
use crate::loom::sync::Arc;
use crate::runtime::context;

use std::sync::atomic::Ordering::{AcqRel, Relaxed};
use std::thread;
use std::time::Duration;

impl CurrentThread {
    /// Runs `f` inside the turn, then a zero-timeout driver turn and up to
    /// `max_tasks` tasks. Returns how many ran, `f`'s result, and whether
    /// tasks remain in the local queue, or `None` if a task panicked and the
    /// runtime is configured to shut down. Must be called inside
    /// `enter_runtime`.
    pub(crate) fn tick_with<R>(
        &self,
        handle: &Arc<Handle>,
        max_tasks: usize,
        f: impl FnOnce() -> R,
    ) -> Option<((usize, R), bool)> {
        self.host_core(handle).tick_with(max_tasks, f)
    }

    /// Waits in the driver for a wakeup, a timer, or `timeout`, without
    /// running tasks; with work already ready, the driver's turn does not
    /// wait. Returns whether tasks are in the local queue. Must be called
    /// inside `enter_runtime`.
    pub(crate) fn park(&self, handle: &Arc<Handle>, timeout: Option<Duration>) -> Option<bool> {
        self.host_core(handle).park(timeout)
    }

    /// A park, then up to `max_tasks` tasks, with no driver turn in
    /// between. Returns how many ran and whether tasks remain in the local
    /// queue, or `None` if a task panicked and the runtime is configured to
    /// shut down. Must be called inside `enter_runtime`.
    pub(crate) fn park_and_tick(
        &self,
        handle: &Arc<Handle>,
        timeout: Option<Duration>,
        max_tasks: usize,
    ) -> Option<(usize, bool)> {
        self.host_core(handle).park_and_tick(timeout, max_tasks)
    }

    fn host_core(&self, handle: &Arc<Handle>) -> CoreGuard<'_> {
        // `enter_runtime` has rejected a nested tick already.
        let core = self.take_core(handle).expect("core checked out");
        // `thread::current()` and the metrics' lock cost more than a turn's
        // other bookkeeping, and an event loop is rarely moved.
        let id = context::thread_id().map_or(0, |id| id.as_u64());
        if id == 0 || self.host_thread.load(Relaxed) != id {
            self.host_thread.store(id, Relaxed);
            handle
                .shared
                .worker_metrics
                .set_thread_id(thread::current().id());
        }
        core
    }
}

impl Handle {
    /// The host is idle: the next remote wakeup notifies it.
    pub(crate) fn set_host_idle(&self) {
        self.shared.parked.swap(true, AcqRel);
    }

    /// The host may sleep from here: a wakeup on any thread notifies it.
    pub(crate) fn end_host_busy(&self) {
        if self.local_tid.is_some() {
            self.shared.host_busy_on.store(0, Relaxed);
        }
    }

    /// Whether this is the thread of a `LocalEventLoop` between a turn and
    /// its next `next_sleep` or park. The loop never leaves its thread, so
    /// a relaxed load there is current, and no other thread's id is stored.
    pub(crate) fn is_host_busy_here(&self) -> bool {
        self.local_tid.is_some() && {
            let busy = self.shared.host_busy_on.load(Relaxed);
            busy != 0 && context::thread_id().is_ok_and(|id| id.as_u64() == busy)
        }
    }

    /// `Unparker::unpark`. It carries no task, so `woken` records it for
    /// `next_sleep` and the next park.
    pub(crate) fn unpark_host(&self) {
        // A swap rather than a store: loom only tracks a total modification
        // order between RMWs (tokio-rs/loom#282), and a turn's own swap of
        // `woken` must be ordered before this write.
        self.shared.woken.swap(true, AcqRel);
        self.unpark();
    }
}

impl Context {
    /// Runs up to `max_tasks` tasks. `None` if one panicked and the runtime
    /// is configured to shut down.
    fn run_batch(&self, mut core: Box<Core>, max_tasks: usize) -> (Box<Core>, Option<usize>) {
        let handle = &self.handle;
        core.metrics.start_processing_scheduled_tasks();

        let mut ran = 0;
        while ran < max_tasks && !core.unhandled_panic {
            core.tick();
            let Some(task) = core.next_task(handle) else {
                break;
            };
            let task = handle.shared.owned.assert_owner(task);
            core = self.run_task(task, core);
            ran += 1;
        }

        core.metrics.end_processing_scheduled_tasks();
        if core.unhandled_panic {
            return (core, None);
        }
        // Deferred wakers (`yield_now`) are released where a park would; the
        // core must be in the context for their schedules to reach it.
        let (core, ()) = self.enter(core, || self.defer.wake());
        (core, Some(ran))
    }
}

/// A tick or park: the host is not idle from `begin` to drop, a hook or
/// waker panicking out of the turn included.
struct Turn<'a> {
    handle: &'a Handle,
    /// An `Unparker::unpark` since the last turn, consumed by this one.
    unparked: bool,
}

impl<'a> Turn<'a> {
    fn begin(handle: &'a Handle) -> Turn<'a> {
        handle.end_host_busy();
        handle.shared.parked.swap(false, AcqRel);
        let unparked = handle.reset_woken();
        Turn { handle, unparked }
    }

    fn bound(&self, timeout: Option<Duration>) -> Option<Duration> {
        if self.unparked || self.handle.driver.has_io_backlog() {
            Some(Duration::ZERO)
        } else {
            timeout
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.handle.set_host_idle();
        if self.handle.local_tid.is_some() {
            if let Ok(id) = context::thread_id() {
                self.handle.shared.host_busy_on.store(id.as_u64(), Relaxed);
            }
        }
    }
}

impl CoreGuard<'_> {
    fn tick_with<R>(self, max_tasks: usize, f: impl FnOnce() -> R) -> Option<((usize, R), bool)> {
        self.batch(max_tasks, |context, core, _| {
            let (core, out) = context.enter(core, f);
            let core = context.park_internal(core, &context.handle, Some(Duration::ZERO));
            (core, out)
        })
    }

    fn park(self, timeout: Option<Duration>) -> Option<bool> {
        self.turn(|context, core, turn| (context.park(core, turn.bound(timeout)), Some(())))
            .map(|((), local)| local)
    }

    fn park_and_tick(self, timeout: Option<Duration>, max_tasks: usize) -> Option<(usize, bool)> {
        self.batch(max_tasks, |context, core, turn| {
            (context.park(core, turn.bound(timeout)), ())
        })
        .map(|((ran, ()), local)| (ran, local))
    }

    /// The driver's turn, for I/O readiness and due timers, then the batch
    /// that consumes what they wake.
    fn batch<R>(
        self,
        max_tasks: usize,
        driver: impl FnOnce(&Context, Box<Core>, &Turn<'_>) -> (Box<Core>, R),
    ) -> Option<((usize, R), bool)> {
        self.turn(|context, core, turn| {
            let (core, out) = driver(context, core, turn);
            let core = context.auto_advance(core, turn);
            let (core, ran) = context.run_batch(core, max_tasks);
            (core, ran.map(|ran| (ran, out)))
        })
    }

    /// A tick or park. A runtime that an unhandled panic shut down refuses
    /// either, before the driver's turn, which may wait.
    fn turn<R>(
        self,
        f: impl FnOnce(&Context, Box<Core>, &Turn<'_>) -> (Box<Core>, Option<R>),
    ) -> Option<(R, bool)> {
        self.enter(|core, context| {
            if core.unhandled_panic {
                return (core, None);
            }
            let turn = Turn::begin(&context.handle);
            let (mut core, result) = f(context, core, &turn);
            core.submit_metrics(&context.handle);
            let local = !core.tasks.is_empty();
            (core, result.map(|value| (value, local)))
        })
    }
}

impl Context {
    /// With nothing to run, a runtime waits for its next timer, and a paused
    /// clock is advanced to it instead. A park that waits does that in the
    /// driver; a tick has no wait, and neither has a park whose timeout
    /// the paused timer made zero, so it is done here, ahead of the batch.
    #[cfg(feature = "test-util")]
    fn auto_advance(&self, core: Box<Core>, turn: &Turn<'_>) -> Box<Core> {
        if turn.unparked || self.has_pending_work(&core) {
            return core;
        }
        let driver = &self.handle.driver;
        // The timers that fire schedule their tasks into the core.
        let (core, ()) = self.enter(core, || {
            if let Some(time) = &driver.time {
                time.auto_advance(&driver.clock);
            }
        });
        core
    }

    #[cfg(not(feature = "test-util"))]
    fn auto_advance(&self, core: Box<Core>, _turn: &Turn<'_>) -> Box<Core> {
        core
    }
}
