use io_uring::{squeue::Entry, IoUring, Probe};
use mio::unix::SourceFd;
use slab::Slab;

use crate::runtime::driver::op::CancelData;
use crate::runtime::driver::op::CqeResult;
use crate::runtime::driver::op::{Cancellable, Lifecycle};
use crate::{io::Interest, loom::sync::Mutex};

use super::{Handle, TOKEN_WAKEUP};

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::{io, mem, task::Waker};

/// Number of submission queue entries the ring is created with.
///
/// The ring's mappings are page aligned, so the memory it costs is a step
/// function of this value rather than a linear one. Measured on `x86_64` with
/// 4 KiB pages, by summing the `anon_inode:[io_uring]` extents in
/// `/proc/self/maps`:
///
/// | entries | mapped |
/// |---------|--------|
/// | <= 64   | 8 KiB  |
/// | 128     | 16 KiB |
/// | 256     | 28 KiB |
///
/// 64 is therefore the deepest queue that still fits in the smallest possible
/// mapping: dropping to 32 or 16 gives up queue depth and saves nothing.
///
/// Going shallower does not cost submission syscalls, because `register_op`
/// submits every entry as soon as it is pushed instead of batching, so the
/// number of `io_uring_enter` calls tracks the number of operations and not
/// the depth of the queue. A queue that does fill up is not an error either:
/// the push loop flushes to the kernel and retries, and completions are
/// drained before the queue can overflow.
const DEFAULT_RING_SIZE: u32 = 64;

fn shutdown_error() -> io::Error {
    io::Error::other(crate::util::error::RUNTIME_SHUTTING_DOWN_ERROR)
}

/// The io_uring setup step that failed.
#[derive(Debug, Clone, Copy)]
enum SetupStep {
    CreateRing,
    ProbeOpcodes,
    RegisterRing,
}

/// An io_uring setup error, with the step that failed and a hint about the
/// likely cause.
struct UringSetupError {
    step: SetupStep,
    source: io::Error,
}

impl UringSetupError {
    /// Wraps `source` into an `io::Error` that keeps its `ErrorKind`.
    fn into_io_error(step: SetupStep, source: io::Error) -> io::Error {
        io::Error::new(source.kind(), UringSetupError { step, source })
    }

    fn hint(&self) -> Option<&'static str> {
        match (self.step, self.source.raw_os_error()?) {
            (SetupStep::CreateRing, libc::EPERM) => Some(
                "io_uring may be disabled by the `kernel.io_uring_disabled` sysctl \
                 or blocked by a seccomp filter (for example, Docker's default profile)",
            ),
            (SetupStep::CreateRing, libc::ENOSYS) => {
                Some("the kernel doesn't support io_uring (requires Linux 5.6+)")
            }
            (SetupStep::CreateRing, libc::ENOMEM) => {
                Some("the ring may exceed RLIMIT_MEMLOCK (on kernels before 5.12)")
            }
            (SetupStep::CreateRing, libc::EMFILE | libc::ENFILE) => {
                Some("the file descriptor limit has been reached")
            }
            (SetupStep::ProbeOpcodes, libc::EINVAL) => {
                Some("the kernel is too old to probe io_uring opcodes (requires Linux 5.6+)")
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for UringSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let step = match self.step {
            SetupStep::CreateRing => "creating the ring",
            SetupStep::ProbeOpcodes => "probing supported opcodes",
            SetupStep::RegisterRing => "registering the ring with the I/O driver",
        };
        write!(f, "failed to set up io_uring ({step}): {}", self.source)?;
        if let Some(hint) = self.hint() {
            write!(f, "; {hint}")?;
        }
        f.write_str(
            ". Fix the cause, or build the runtime without `enable_io_uring()` to use the \
             blocking thread pool for file system operations",
        )
    }
}

impl std::fmt::Debug for UringSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for UringSetupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Outcome of registering an op with the io_uring.
pub(crate) enum RegisterResult {
    /// In-flight at this slab index.
    Submitted(usize),

    /// Submit failed before reaching the kernel; the slot was removed.
    NotPushed(io::Error),

    /// Submit failed after reaching the kernel; the slot is kept and the caller
    /// must cancel it to keep its resources alive until completion.
    Pushed { index: usize, error: io::Error },
}

pub(crate) struct UringContext {
    pub(crate) uring: Option<io_uring::IoUring>,
    pub(crate) ops: Slab<Lifecycle>,
    is_shutdown: bool,
}

impl UringContext {
    pub(crate) fn new() -> Self {
        Self {
            ops: Slab::new(),
            uring: None,
            is_shutdown: false,
        }
    }

    /// Sets up io_uring for an IO driver, returning the context and the
    /// opcodes supported by the kernel.
    ///
    /// Any setup error is returned.
    pub(crate) fn setup(registry: &mio::Registry) -> io::Result<(Self, Probe)> {
        let mut context = Self::new();
        let mut probe = Probe::new();
        context.try_init(registry, &mut probe)?;

        // `try_init` succeeded: the ring is stored in `context` and registered
        // with mio, and `probe` is filled.
        Ok((context, probe))
    }

    /// Creates the ring, fills `probe` with the opcodes supported by the
    /// kernel, and registers the ring's file descriptor with mio so
    /// completions wake the driver.
    ///
    /// The ring is stored only after the registration succeeds, so a failure
    /// drops the ring and leaves nothing half set up.
    fn try_init(&mut self, registry: &mio::Registry, probe: &mut Probe) -> io::Result<()> {
        let uring = IoUring::new(DEFAULT_RING_SIZE)
            .map_err(|e| UringSetupError::into_io_error(SetupStep::CreateRing, e))?;
        uring
            .submitter()
            .register_probe(probe)
            .map_err(|e| UringSetupError::into_io_error(SetupStep::ProbeOpcodes, e))?;

        let fd = uring.as_raw_fd();
        registry
            .register(
                &mut SourceFd(&fd),
                TOKEN_WAKEUP,
                Interest::READABLE.to_mio(),
            )
            .map_err(|e| UringSetupError::into_io_error(SetupStep::RegisterRing, e))?;
        self.uring = Some(uring);
        Ok(())
    }

    pub(crate) fn ring(&self) -> &io_uring::IoUring {
        self.uring.as_ref().expect("io_uring not initialized")
    }

    pub(crate) fn ring_mut(&mut self) -> &mut io_uring::IoUring {
        self.uring.as_mut().expect("io_uring not initialized")
    }

    pub(crate) fn dispatch_completions(&mut self) {
        let ops = &mut self.ops;
        let Some(uring) = self.uring.as_mut() else {
            // Uring is not initialized yet.
            return;
        };

        let cq = uring.completion();

        for cqe in cq {
            let idx = cqe.user_data() as usize;

            match ops.get_mut(idx) {
                Some(lifecycle @ Lifecycle::Waiting(_)) => {
                    let Lifecycle::Waiting(waker) =
                        mem::replace(lifecycle, Lifecycle::Completed(cqe))
                    else {
                        unreachable!()
                    };
                    let _ = crate::runtime::task::catch_unwind(|| waker.wake());
                }
                Some(Lifecycle::Cancelled(cancel_data)) => {
                    if let CancelData::Open(_) = cancel_data {
                        if let Ok(fd) = CqeResult::from(cqe).result {
                            // SAFETY: the successful CQE result provides
                            // a non-negative integer, and the event is
                            // related to an open operation.
                            unsafe { OwnedFd::from_raw_fd(fd as i32) };
                        }
                    }
                    // Op future was cancelled, so we discard the result.
                    let lifecycle = ops.remove(idx);
                    let _ = crate::runtime::task::catch_unwind(|| drop(lifecycle));
                }
                Some(other) => {
                    panic!("unexpected lifecycle for slot {idx}: {other:?}");
                }
                None => {
                    panic!("no op at index {idx}");
                }
            }
        }

        // `cq`'s drop gets called here, updating the latest head pointer
    }

    pub(crate) fn submit(&mut self) -> io::Result<()> {
        loop {
            // Errors from io_uring_enter: https://man7.org/linux/man-pages/man2/io_uring_enter.2.html#ERRORS
            match self.ring().submit() {
                Ok(_) => {
                    if self.ring_mut().submission().is_empty() {
                        return Ok(());
                    }
                }

                // If the submission queue is full, we dispatch completions and try again.
                Err(ref e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    self.dispatch_completions();
                }
                Err(ref e) if e.raw_os_error() == Some(libc::EINTR) => {}
                // For other errors, we currently return the error as is.
                Err(e) => {
                    return Err(e);
                }
            }
        }
    }

    pub(crate) fn remove_op(&mut self, index: usize) -> Lifecycle {
        self.ops.remove(index)
    }
}

/// Drop the driver, cancelling any in-progress ops and waiting for them to terminate.
impl Drop for UringContext {
    fn drop(&mut self) {
        if self.uring.is_none() {
            // Uring is not initialized or not supported.
            return;
        }

        // Make sure we flush the submission queue before dropping the driver.
        if !self.ring_mut().submission().is_empty() {
            if let Err(error) = self.submit() {
                // The kernel may still be using resources from previously submitted operations.
                mem::forget(mem::take(&mut self.ops));
                panic!("Internal error when dropping driver: {error:?}");
            }
        }

        let mut ops = std::mem::take(&mut self.ops);

        // Remove all completed ops since we don't need to wait for them.
        ops.retain(|_, lifecycle| !matches!(lifecycle, Lifecycle::Completed(_)));

        while !ops.is_empty() {
            // Wait until at least one completion is available.
            match self.ring_mut().submit_and_wait(1) {
                Ok(_) => {}
                // A failed wait can still leave completions available. Drain them below
                // before retrying, retaining resources for operations that remain pending.
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::EINTR | libc::EBUSY | libc::EAGAIN)
                    ) => {}
                Err(error) => {
                    // The kernel may still be using the resources held by pending operations.
                    mem::forget(ops);
                    panic!("Internal error when dropping driver: {error:?}");
                }
            }

            for cqe in self.ring_mut().completion() {
                let idx = cqe.user_data() as usize;

                if let Some(Lifecycle::Cancelled(CancelData::Open(_))) = ops.get_mut(idx) {
                    if let Ok(fd) = CqeResult::from(cqe).result {
                        // SAFETY: the successful CQE result provides
                        // a non-negative integer, and the event is
                        // related to an open operation.
                        unsafe { OwnedFd::from_raw_fd(fd as i32) };
                    }
                };

                let lifecycle = ops.remove(idx);
                let _ = crate::runtime::task::catch_unwind(|| drop(lifecycle));
            }
        }
    }
}

/// Returns `true` if the current runtime has io_uring set up and `opcode` is
/// supported by the kernel.
///
/// Returns `false` if there is no current runtime, the runtime has no IO
/// driver, the runtime was built without `enable_io_uring`, or the kernel
/// doesn't support `opcode`. In that case the caller should fall back to the
/// blocking implementation.
pub(crate) fn uring_supports(opcode: u8) -> bool {
    crate::runtime::Handle::try_current().is_ok_and(|handle| {
        handle
            .inner
            .driver()
            .io
            .as_ref()
            .is_some_and(|io| io.is_uring_ready(opcode))
    })
}

impl Handle {
    pub(crate) fn get_uring(&self) -> &Mutex<UringContext> {
        &self.uring_context
    }

    pub(super) fn shutdown_uring(&self) {
        self.get_uring().lock().is_shutdown = true;
    }

    /// Returns `true` if io_uring is set up and the given opcode is supported.
    pub(crate) fn is_uring_ready(&self, opcode: u8) -> bool {
        self.uring_probe
            .as_ref()
            .is_some_and(|probe| probe.is_supported(opcode))
    }

    /// Register an operation with the io_uring.
    ///
    /// Callers must check `uring_supports` for the entry's opcode first.
    ///
    /// # Safety
    ///
    /// Callers must ensure that parameters of the entry (such as buffer) are valid and will
    /// be valid for the entire duration of the operation, otherwise it may cause memory problems.
    pub(crate) unsafe fn register_op(&self, entry: Entry, waker: Waker) -> RegisterResult {
        assert!(self.uring_probe.is_some());

        let mut guard = self.get_uring().lock();
        let ctx = &mut *guard;
        // The handle can outlive the driver.
        if ctx.is_shutdown {
            // `waker` is a parameter, so it is dropped after unlocking.
            return RegisterResult::NotPushed(shutdown_error());
        }
        let index = ctx.ops.insert(Lifecycle::Waiting(waker));
        let entry = entry.user_data(index as u64);

        // `entry` has not been pushed yet, so a submit error here means it never
        // reached the kernel and we can drop the slot before returning.
        let submit_before_push = |ctx: &mut UringContext| -> io::Result<()> {
            if let Err(e) = ctx.submit() {
                ctx.remove_op(index);
                return Err(e);
            }
            Ok(())
        };

        // SAFETY: entry is valid for the entire duration of the operation
        while unsafe { ctx.ring_mut().submission().push(&entry).is_err() } {
            // If the submission queue is full, flush it to the kernel and retry.
            if let Err(e) = submit_before_push(ctx) {
                return RegisterResult::NotPushed(e);
            }
        }

        // Ensure that the completion queue is not full before submitting the entry.
        while ctx.ring_mut().completion().is_full() {
            ctx.dispatch_completions();
        }

        // Note: For now, we submit the entry immediately without utilizing batching.
        //
        // `entry` is now pushed, so the kernel may already own the buffer it
        // points at. Keep the slot on a submit error: dropping it would let the
        // `Op` free the buffer while it is still in use.
        if let Err(e) = ctx.submit() {
            return RegisterResult::Pushed { index, error: e };
        }

        RegisterResult::Submitted(index)
    }

    pub(crate) fn cancel_op<T: Cancellable>(&self, index: usize, data: Option<T>) {
        let mut guard = self.get_uring().lock();
        let ctx = &mut *guard;
        let ops = &mut ctx.ops;
        let Some(lifecycle) = ops.get_mut(index) else {
            // The corresponding index doesn't exist anymore, so this Op is already complete.
            return;
        };

        // This Op will be cancelled. Here, we don't remove the lifecycle from the slab to keep
        // uring data alive until the operation completes.

        let cancel_data = data.expect("Data should be present").cancel();
        match mem::replace(lifecycle, Lifecycle::Cancelled(cancel_data)) {
            previous @ (Lifecycle::Submitted | Lifecycle::Waiting(_)) => {
                drop(guard);
                // A waker destructor may cancel another filesystem operation.
                drop(previous);
            }
            // The driver saw the completion, but it was never polled.
            Lifecycle::Completed(cqe) => {
                let cancelled = ops.remove(index);
                // `cancelled` drops after this unlock, as the owner of a write's
                // `Bytes` buffer may cancel another operation from its destructor.
                drop(guard);
                if let Lifecycle::Cancelled(CancelData::Open(_)) = &cancelled {
                    if let Ok(fd) = CqeResult::from(cqe).result {
                        // SAFETY: the successful CQE result provides
                        // a non-negative integer, and the event is
                        // related to an open operation.
                        unsafe { OwnedFd::from_raw_fd(fd as i32) };
                    }
                }
            }
            prev => {
                drop(guard);
                panic!("Unexpected state: {prev:?}");
            }
        };
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
