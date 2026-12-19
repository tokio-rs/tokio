//! Multi-threaded runtime

mod counters;
use counters::Counters;

mod handle;
pub(crate) use handle::Handle;

mod overflow;
pub(crate) use overflow::Overflow;

mod idle;
use self::idle::Idle;

mod stats;
pub(crate) use stats::Stats;

mod park;
pub(crate) use park::{Parker, Unparker};

pub(crate) mod queue;

mod worker;
pub(crate) use worker::{Context, Launch, Shared};

cfg_taskdump! {
    mod trace;
    use trace::TraceStatus;
}

cfg_not_taskdump! {
    mod trace_mock;
    use trace_mock::TraceStatus;
}

pub(crate) use worker::block_in_place;

use crate::loom::sync::Arc;
use crate::runtime::{
    blocking,
    driver::{self, Driver},
    scheduler, Config, TimerFlavor,
};
use crate::util::RngSeedGenerator;

use std::fmt;
use std::future::Future;

/// Work-stealing based thread pool for executing futures.
pub(crate) struct MultiThread;

// ===== impl MultiThread =====

impl MultiThread {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        size: usize,
        driver: Driver,
        driver_handle: driver::Handle,
        blocking_spawner: blocking::Spawner,
        seed_generator: RngSeedGenerator,
        config: Config,
        timer_flavor: TimerFlavor,
        name: Option<String>,
    ) -> (MultiThread, Arc<Handle>, Launch) {
        let parker = Parker::new(driver);
        let (handle, launch) = worker::create(
            size,
            parker,
            driver_handle,
            blocking_spawner,
            seed_generator,
            config,
            timer_flavor,
            name,
        );

        (MultiThread, handle, launch)
    }

    /// Blocks the current thread waiting for the future to complete.
    ///
    /// The future will execute on the current thread, but all spawned tasks
    /// will be executed on the thread pool.
    pub(crate) fn block_on<F>(&self, handle: &scheduler::Handle, future: F) -> F::Output
    where
        F: Future,
    {
        #[cfg(tokio_unstable)]
        if let scheduler::Handle::MultiThread(mt_handle) = handle {
            if mt_handle.is_unhandled_panic_shutdown_runtime() {
                return self.block_on_unhandled_panic(handle, mt_handle, future);
            }
        }

        crate::runtime::context::enter_runtime(handle, true, |blocking| {
            blocking.block_on(future).expect("failed to park thread")
        })
    }

    #[cfg(tokio_unstable)]
    fn block_on_unhandled_panic<F>(
        &self,
        handle: &scheduler::Handle,
        mt_handle: &Handle,
        future: F,
    ) -> F::Output
    where
        F: Future,
    {
        struct WaiterGuard<'a> {
            handle: &'a Handle,
            id: Option<usize>,
        }

        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.id.take() {
                    self.handle.unregister_unhandled_panic_waker(id);
                }
            }
        }

        let res = crate::runtime::context::enter_runtime(handle, true, |blocking| {
            let mut fut = std::pin::pin!(future);
            let mut guard = WaiterGuard {
                handle: mt_handle,
                id: None,
            };

            blocking
                .block_on(std::future::poll_fn(|cx| {
                    if mt_handle.is_unhandled_panic() {
                        return std::task::Poll::Ready(None);
                    }

                    if let std::task::Poll::Ready(v) = fut.as_mut().poll(cx) {
                        return std::task::Poll::Ready(Some(v));
                    }

                    if mt_handle.is_unhandled_panic() {
                        return std::task::Poll::Ready(None);
                    }

                    if guard.id.is_none() {
                        match mt_handle.register_unhandled_panic_waker(cx.waker().clone()) {
                            Some(id) => guard.id = Some(id),
                            None => return std::task::Poll::Ready(None),
                        }
                    }

                    std::task::Poll::Pending
                }))
                .expect("failed to park thread")
        });

        match res {
            Some(v) => v,
            None => panic!(
                "a spawned task panicked and the runtime is configured to shut down on unhandled panic"
            ),
        }
    }

    pub(crate) fn shutdown(&mut self, handle: &scheduler::Handle) {
        match handle {
            scheduler::Handle::MultiThread(handle) => handle.shutdown(),
            _ => panic!("expected MultiThread scheduler"),
        }
    }
}

impl fmt::Debug for MultiThread {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("MultiThread").finish()
    }
}
