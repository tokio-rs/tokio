use io_uring::{squeue::Entry, IoUring, Probe};
use mio::unix::SourceFd;
use slab::Slab;

use crate::io::Interest;
use crate::loom::sync::{Mutex, MutexGuard};
use crate::runtime::driver::op::{CancelData, Cancellable, Lifecycle};

use self::defer::DeferQueue;
use super::{Handle, TOKEN_WAKEUP};

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::{io, mem, task::Waker};

mod defer;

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

/// The maximum number of batches of completions to dispatch in each turn of the
/// driver. This is enough to empty a full completion queue.
const MAX_BATCHES_PER_TURN: usize = 32;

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

    /// Submit failed before reaching the kernel; no slot was allocated.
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

    /// Consume a bounded batch. Nothing that can run user code is dropped here.
    fn dispatch_completions(&mut self, defer: &mut DeferQueue) -> usize {
        let mut cq = self.uring.as_mut().unwrap().completion();
        let mut count = 0;
        while defer.has_headroom() {
            let Some(cqe) = cq.next() else { break };
            let index = cqe.user_data() as usize;
            match &mut self.ops[index] {
                lifecycle @ Lifecycle::Waiting(_) => {
                    let Lifecycle::Waiting(waker) =
                        mem::replace(lifecycle, Lifecycle::Completed(cqe))
                    else {
                        unreachable!()
                    };
                    defer.push_waker(waker);
                }
                Lifecycle::Cancelled(_) => {
                    let cancelled = self.ops.remove(index);
                    let fd = cancelled_fd(&cancelled, cqe);
                    // The slab stores cancellation data inline, so box it
                    // to drop it outside the lock.
                    defer.push_drop_box(Box::new((fd, cancelled)));
                }
                other => panic!("unexpected lifecycle for slot {index}: {other:?}"),
            }
            count += 1;
        }
        // Dropping `cq` publishes the new head before any overflow flush.
        count
    }

    pub(crate) fn remove_op(&mut self, index: usize) -> Lifecycle {
        self.ops.remove(index)
    }
}

// Successful opens transfer ownership of the returned fd, even on cancellation.
fn cancelled_fd(cancelled: &Lifecycle, cqe: io_uring::cqueue::Entry) -> Option<OwnedFd> {
    if matches!(cancelled, Lifecycle::Cancelled(CancelData::Open(_))) && cqe.result() >= 0 {
        // SAFETY: This is the successful result of the cancelled open operation.
        Some(unsafe { OwnedFd::from_raw_fd(cqe.result()) })
    } else {
        None
    }
}

/// Run one batch and report whether the driver needs another turn.
///
/// `#[inline(never)]` keeps `DeferQueue` off the stack of the common
/// submission path.
#[inline(never)]
fn dispatch_batch(guard: MutexGuard<'_, UringContext>) -> io::Result<bool> {
    if guard.uring.is_none() {
        return Ok(false);
    }
    // This variable is large on the stack (32 inline `Waker` slots).
    let mut defer = DeferQueue::new();
    // Declare the guard last so it also drops before `defer` on unwind.
    let mut ctx = guard;
    ctx.dispatch_completions(&mut defer);

    // Under `IORING_FEAT_NODROP`, the kernel buffers overflowed completions
    // internally and won't flush them into the CQ slots we just drained until
    // we enter the kernel with `IORING_ENTER_GETEVENTS`. `ring.submit()` sets
    // that flag when `cq_overflow()` is true (submitting no new work when the
    // SQ is empty). After flushing, take a fresh view of the CQ: epoll is
    // edge-triggered and may not fire another event.
    let ring = ctx.ring_mut();
    let flush = if ring.submission().cq_overflow() {
        ring.submit().map(|_| ())
    } else {
        Ok(())
    };
    let more = match flush {
        Ok(()) => {
            let ready = !ring.completion().is_empty();
            Ok(ready || ring.submission().cq_overflow())
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::EBUSY | libc::EINTR)) => Ok(true),
        Err(e) => Err(e),
    };
    drop(ctx);
    defer.run_all();
    more
}

/// Wait for the kernel to release all resources before dropping the driver.
impl Drop for UringContext {
    fn drop(&mut self) {
        if self.uring.is_none() {
            return;
        }

        self.ops
            .retain(|_, op| !matches!(op, Lifecycle::Completed(_)));
        let mut pending = self.ops.len();
        while pending != 0 {
            // Also submit any entries still in the SQ. A failed wait may
            // leave completions available, so drain before retrying.
            match self.ring().submit_and_wait(1) {
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINTR | libc::EBUSY | libc::EAGAIN)
                    ) => {}
                Err(error) => {
                    // The kernel may still be using resources held by pending operations.
                    mem::forget(mem::take(&mut self.ops));
                    panic!("Internal error when dropping driver: {error:?}");
                }
            }
            // The mutex is not held here, and panics are caught, so the rest
            // stay alive. Futures can outlive the driver (e.g. polled on
            // another runtime), so wake their wakers as well as dropping
            // cancelled operations.
            let mut defer = DeferQueue::new();
            pending -= self.dispatch_completions(&mut defer);
            defer.run_all();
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

    pub(super) fn turn_uring(&self) {
        for _ in 0..MAX_BATCHES_PER_TURN {
            let more = dispatch_batch(self.get_uring().lock())
                .expect("failed to flush io_uring completion queue overflow");
            if !more {
                return;
            }
        }

        // Don't starve other event sources, but don't rely on another edge
        // for work that is already visible in the CQ either.
        self.backlog
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.unpark();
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

    /// Flush the SQ, making room for completions if the kernel requests it.
    ///
    /// Making room releases the lock, so this fails if the driver shuts down in
    /// the meantime. Nothing would dispatch the completions after that.
    fn submit<'a>(&'a self, mut ctx: MutexGuard<'a, UringContext>) -> io::Result<()> {
        while !ctx.ring_mut().submission().is_empty() {
            // Errors from io_uring_enter: https://man7.org/linux/man-pages/man2/io_uring_enter.2.html#ERRORS
            match ctx.ring().submit() {
                Ok(_) => {}
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {}
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    dispatch_batch(ctx)?;
                    ctx = self.get_uring().lock();
                    if ctx.is_shutdown {
                        return Err(shutdown_error());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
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

        // Reserve space before inserting the slab entry. Either slow path
        // releases the lock, so recheck all conditions after it returns.
        let mut ctx = loop {
            let mut ctx = self.get_uring().lock();
            // The handle can outlive the driver.
            if ctx.is_shutdown {
                // `waker` is a parameter, so it is dropped after unlocking.
                return RegisterResult::NotPushed(shutdown_error());
            }
            let (must_dispatch, sq_full) = {
                let (_, sq, cq) = ctx.ring_mut().split();
                (cq.is_full() || sq.cq_overflow(), sq.is_full())
            };
            let result = if must_dispatch {
                dispatch_batch(ctx).map(|_| ())
            } else if sq_full {
                self.submit(ctx)
            } else {
                break ctx;
            };
            if let Err(e) = result {
                return RegisterResult::NotPushed(e);
            }
        };

        let index = ctx.ops.insert(Lifecycle::Waiting(waker));
        let entry = entry.user_data(index as u64);
        // SAFETY: The caller keeps the entry's resources alive. There is
        // space, since we haven't released the lock since the last check.
        unsafe { ctx.ring_mut().submission().push(&entry) }.unwrap();

        // Note: For now, we submit the entry immediately without utilizing batching.
        //
        // `entry` is now pushed, so the kernel may already own the buffer it
        // points at. Keep the slot on a submit error: dropping it would let the
        // `Op` free the buffer while it is still in use.
        if let Err(error) = self.submit(ctx) {
            return RegisterResult::Pushed { index, error };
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
                drop(cancelled_fd(&cancelled, cqe));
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
