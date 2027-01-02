use crate::loom::thread::AccessError;
use crate::task::coop;

use std::cell::Cell;

#[cfg(any(feature = "rt", feature = "macros"))]
use crate::util::rand::FastRand;

cfg_rt! {
    mod blocking;
    pub(crate) use blocking::{disallow_block_in_place, try_enter_blocking_region, BlockingRegionGuard};

    mod current;
    pub(crate) use current::{with_current, try_set_current, SetCurrentGuard};

    mod runtime;
    pub(crate) use runtime::{EnterRuntime, enter_runtime};

    mod scoped;
    use scoped::Scoped;

    use crate::runtime::{scheduler, task::Id};

    use std::task::Waker;

    cfg_taskdump! {
        use crate::runtime::task::trace;
    }
}

cfg_rt_multi_thread! {
    mod runtime_mt;
    pub(crate) use runtime_mt::{current_enter_context, exit_runtime};
}

struct Context {
    /// Uniquely identifies the current thread
    #[cfg(feature = "rt")]
    thread_id: Cell<Option<ThreadId>>,

    /// Handle to the runtime scheduler running on the current thread.
    #[cfg(feature = "rt")]
    current: current::HandleCell,

    /// Handle to the scheduler's internal "context"
    #[cfg(feature = "rt")]
    scheduler: Scoped<scheduler::Context>,

    #[cfg(feature = "rt")]
    current_task_id: Cell<Option<Id>>,

    /// Tracks if the current thread is currently driving a runtime.
    /// Note, that if this is set to "entered", the current scheduler
    /// handle may not reference the runtime currently executing. This
    /// is because other runtime handles may be set to current from
    /// within a runtime.
    #[cfg(feature = "rt")]
    runtime: Cell<EnterRuntime>,

    /// Waker the runtime is currently polling a future with, if any.
    #[cfg(all(
        feature = "rt",
        target_os = "wasi",
        not(any(target_env = "p1", target_env = "p2"))
    ))]
    poll_waker: Cell<*const Waker>,

    #[cfg(any(feature = "rt", feature = "macros"))]
    rng: Cell<Option<FastRand>>,

    /// Tracks the amount of "work" a task may still do before yielding back to
    /// the scheduler
    budget: Cell<coop::Budget>,

    #[cfg(all(
        tokio_unstable,
        feature = "taskdump",
        feature = "rt",
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "s390x"
        )
    ))]
    trace: trace::Context,
}

tokio_thread_local! {
    static CONTEXT: Context = const {
        Context {
            #[cfg(feature = "rt")]
            thread_id: Cell::new(None),

            // Tracks the current runtime handle to use when spawning,
            // accessing drivers, etc...
            #[cfg(feature = "rt")]
            current: current::HandleCell::new(),

            // Tracks the current scheduler internal context
            #[cfg(feature = "rt")]
            scheduler: Scoped::new(),

            #[cfg(feature = "rt")]
            current_task_id: Cell::new(None),

            // Tracks if the current thread is currently driving a runtime.
            // Note, that if this is set to "entered", the current scheduler
            // handle may not reference the runtime currently executing. This
            // is because other runtime handles may be set to current from
            // within a runtime.
            #[cfg(feature = "rt")]
            runtime: Cell::new(EnterRuntime::NotEntered),
            #[cfg(all(feature = "rt", target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
            poll_waker: Cell::new(std::ptr::null()),

            #[cfg(any(feature = "rt", feature = "macros"))]
            rng: Cell::new(None),

            budget: Cell::new(coop::Budget::unconstrained()),

            #[cfg(all(
                tokio_unstable,
                feature = "taskdump",
                feature = "rt",
                target_os = "linux",
                any(
                    target_arch = "aarch64",
                    target_arch = "x86",
                    target_arch = "x86_64",
                    target_arch = "s390x"
                )
            ))]
            trace: trace::Context::new(),
        }
    }
}

#[cfg(any(feature = "macros", feature = "rt"))]
pub(crate) fn thread_rng_n(n: u32) -> u32 {
    CONTEXT.with(|ctx| {
        let mut rng = ctx.rng.get().unwrap_or_else(FastRand::new);
        let ret = rng.fastrand_n(n);
        ctx.rng.set(Some(rng));
        ret
    })
}

pub(crate) fn budget<R>(f: impl FnOnce(&Cell<coop::Budget>) -> R) -> Result<R, AccessError> {
    CONTEXT.try_with(|ctx| f(&ctx.budget))
}

cfg_rt! {
    use crate::runtime::ThreadId;

    pub(crate) fn thread_id() -> Result<ThreadId, AccessError> {
        CONTEXT.try_with(|ctx| {
            match ctx.thread_id.get() {
                Some(id) => id,
                None => {
                    let id = ThreadId::next();
                    ctx.thread_id.set(Some(id));
                    id
                }
            }
        })
    }

    pub(crate) fn set_current_task_id(id: Option<Id>) -> Option<Id> {
        CONTEXT.try_with(|ctx| ctx.current_task_id.replace(id)).unwrap_or_default()
    }

    pub(crate) fn current_task_id() -> Option<Id> {
        CONTEXT.try_with(|ctx| ctx.current_task_id.get()).unwrap_or_default()
    }

    pub(crate) fn worker_index() -> Option<usize> {
        with_scheduler(|ctx| ctx.and_then(|c| c.worker_index()))
    }

    /// Restores the previously recorded poll waker on drop.
    #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
    pub(crate) struct PollWakerGuard(*const Waker);

    #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
    impl Drop for PollWakerGuard {
        fn drop(&mut self) {
            let _ = CONTEXT.try_with(|c| c.poll_waker.set(self.0));
        }
    }

    /// Records the waker the runtime polls a future with for the guard's lifetime.
    ///
    /// On `wasm32-wasip3` another driver can poll futures nested inside a
    /// runtime poll. `defer` uses this record to tell the two apart.
    #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
    pub(crate) fn enter_poll(waker: &Waker) -> PollWakerGuard {
        let prev = CONTEXT
            .try_with(|c| c.poll_waker.replace(waker as *const Waker))
            .unwrap_or(std::ptr::null());
        PollWakerGuard(prev)
    }

    #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
    fn is_polled_by_runtime(waker: &Waker) -> bool {
        CONTEXT
            .try_with(|c| {
                let ptr = c.poll_waker.get();
                // SAFETY: the pointer is set by `enter_poll` and restored when
                // its guard drops, so it is valid while non-null.
                !ptr.is_null() && unsafe { &*ptr }.will_wake(waker)
            })
            .unwrap_or(false)
    }

    #[track_caller]
    pub(crate) fn defer(waker: &Waker) {
        // A waker the runtime did not poll with belongs to another driver, which
        // never drains this runtime's deferred list. Wake it immediately.
        #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
        if !is_polled_by_runtime(waker) {
            waker.wake_by_ref();
            return;
        }

        with_scheduler(|maybe_scheduler| {
            if let Some(scheduler) = maybe_scheduler {
                scheduler.defer(waker);
            } else {
                // Called from outside of the runtime, immediately wake the
                // task.
                waker.wake_by_ref();
            }
        });
    }

    pub(super) fn set_scheduler<R>(v: &scheduler::Context, f: impl FnOnce() -> R) -> R {
        CONTEXT.with(|c| c.scheduler.set(v, f))
    }

    #[cfg(all(target_os = "emscripten", not(target_feature = "atomics")))]
    pub(crate) struct ClearSchedulerGuard(*const scheduler::Context);

    #[cfg(all(target_os = "emscripten", not(target_feature = "atomics")))]
    impl Drop for ClearSchedulerGuard {
        fn drop(&mut self) {
            CONTEXT.with(|c| c.scheduler.inner.set(self.0));
        }
    }

    /// Unsets the scheduler context until the guard drops, on unwind too.
    #[cfg(all(target_os = "emscripten", not(target_feature = "atomics")))]
    pub(crate) fn clear_scheduler() -> ClearSchedulerGuard {
        CONTEXT.with(|c| ClearSchedulerGuard(c.scheduler.inner.replace(std::ptr::null())))
    }

    #[track_caller]
    pub(super) fn with_scheduler<R>(f: impl FnOnce(Option<&scheduler::Context>) -> R) -> R {
        let mut f = Some(f);
        CONTEXT.try_with(|c| {
            let f = f.take().unwrap();
            if matches!(c.runtime.get(), EnterRuntime::Entered { .. }) {
                c.scheduler.with(f)
            } else {
                f(None)
            }
        })
            .unwrap_or_else(|_| (f.take().unwrap())(None))
    }

    cfg_taskdump! {
        /// SAFETY: Callers of this function must ensure that trace frames always
        /// form a valid linked list.
        pub(crate) unsafe fn with_trace<R>(f: impl FnOnce(&trace::Context) -> R) -> Option<R> {
            CONTEXT.try_with(|c| f(&c.trace)).ok()
        }
    }
}
