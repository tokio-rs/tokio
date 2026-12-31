use super::{BlockingRegionGuard, SetCurrentGuard, CONTEXT};

use crate::runtime::scheduler;
use crate::util::rand::{FastRand, RngSeed};

use std::fmt;

#[derive(Debug, Clone, Copy)]
#[must_use]
pub(crate) enum EnterRuntime {
    /// Currently in a runtime context.
    #[cfg_attr(not(feature = "rt"), allow(dead_code))]
    Entered { allow_block_in_place: bool },

    /// Not in a runtime context **or** a blocking region.
    NotEntered,
}

/// Guard tracking that a caller has entered a runtime context.
#[must_use]
pub(crate) struct EnterRuntimeGuard {
    /// Tracks that the current thread has entered a blocking function call.
    pub(crate) blocking: BlockingRegionGuard,

    #[allow(dead_code)] // Only tracking the guard.
    pub(crate) handle: SetCurrentGuard,

    // Tracks the previous random number generator seed
    old_seed: RngSeed,

    // The state to restore when the guard drops. Differs from `NotEntered`
    // only for a nested entry on wasip3.
    prev_runtime: EnterRuntime,
}

/// Marks the current thread as being within the dynamic extent of an
/// executor.
#[track_caller]
pub(crate) fn enter_runtime<F, R>(handle: &scheduler::Handle, allow_block_in_place: bool, f: F) -> R
where
    F: FnOnce(&mut BlockingRegionGuard) -> R,
{
    let maybe_guard = CONTEXT.with(|c| {
        let prev_runtime = c.runtime.get();

        // On wasip3 another driver can run a nested `block_on` on the thread
        // that is already driving this runtime, so nesting is allowed. A
        // multi-thread worker stays excluded: blocking it strands the tasks in
        // its local queue, which deadlocks the nested call.
        #[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
        let nested_allowed = !c.scheduler.with(|s| s.is_some_and(is_multi_thread_worker));
        #[cfg(not(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2")))))]
        let nested_allowed = false;

        if prev_runtime.is_entered() && !nested_allowed {
            None
        } else {
            if !prev_runtime.is_entered() {
                c.runtime.set(EnterRuntime::Entered {
                    allow_block_in_place,
                });
            }

            // Generate a new seed
            let rng_seed = handle.seed_generator().next_seed();

            // Swap the RNG seed
            let mut rng = c.rng.get().unwrap_or_else(FastRand::new);
            let old_seed = rng.replace_seed(rng_seed);
            c.rng.set(Some(rng));

            Some(EnterRuntimeGuard {
                blocking: BlockingRegionGuard::new(),
                handle: c.set_current(handle),
                old_seed,
                prev_runtime,
            })
        }
    });

    if let Some(mut guard) = maybe_guard {
        return f(&mut guard.blocking);
    }

    panic!(
        "Cannot start a runtime from within a runtime. This happens \
            because a function (like `block_on`) attempted to block the \
            current thread while the thread is being used to drive \
            asynchronous tasks. If you are in an async function, use \
            `.await` on the future instead of blocking on it."
    );
}

#[cfg(all(target_os = "wasi", not(any(target_env = "p1", target_env = "p2"))))]
fn is_multi_thread_worker(context: &scheduler::Context) -> bool {
    match context {
        scheduler::Context::CurrentThread(_) => false,
        #[cfg(feature = "rt-multi-thread")]
        scheduler::Context::MultiThread(_) => true,
    }
}

impl fmt::Debug for EnterRuntimeGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enter").finish()
    }
}

impl Drop for EnterRuntimeGuard {
    fn drop(&mut self) {
        CONTEXT.with(|c| {
            assert!(c.runtime.get().is_entered());
            c.runtime.set(self.prev_runtime);
            // Replace the previous RNG seed
            let mut rng = c.rng.get().unwrap_or_else(FastRand::new);
            rng.replace_seed(self.old_seed.clone());
            c.rng.set(Some(rng));
        });
    }
}

impl EnterRuntime {
    pub(crate) fn is_entered(self) -> bool {
        matches!(self, EnterRuntime::Entered { .. })
    }
}
