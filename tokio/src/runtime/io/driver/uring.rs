use io_uring::{squeue::Entry, IoUring, Probe};
use mio::unix::SourceFd;
use slab::Slab;

use crate::runtime::driver::op::CancelData;
use crate::runtime::driver::op::CqeResult;
use crate::runtime::driver::op::{Cancellable, Lifecycle};
use crate::{io::Interest, loom::sync::Mutex};

use super::{Handle, TOKEN_WAKEUP};

use io_uring::{CompletionQueue, SubmissionQueue};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::{io, mem, task::Waker};

const DEFAULT_RING_SIZE: u32 = 256;

fn register_probe(uring: &IoUring, probe: &mut Probe) -> io::Result<()> {
    match uring.submitter().register_probe(probe) {
        Ok(_) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
            // The kernel does not support IORING_REGISTER_PROBE.
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        }
        Err(e) => Err(e),
    }
}

/// Outcome of registering an op with the io_uring.
pub(crate) enum RegisterResult {
    /// In-flight at this slab index.
    Submitted(usize),

    /// Submit failed before reaching the kernel; the slot was removed.
    NotPushed(io::Error),
}

pub(crate) struct UringContext {
    pub(crate) uring: Option<Arc<io_uring::IoUring>>,
    pub(crate) ops: slab::Slab<Lifecycle>,

    /// The last submission failed and left entries in the submission queue, with
    /// no wakeup pending to submit them again.
    submit_failed: bool,
}

impl UringContext {
    pub(crate) fn new() -> Self {
        Self {
            ops: Slab::new(),
            uring: None,
            submit_failed: false,
        }
    }

    pub(crate) fn ring(&self) -> &Arc<io_uring::IoUring> {
        self.uring.as_ref().expect("io_uring not initialized")
    }

    pub(crate) fn cq(&self) -> CompletionQueue<'_> {
        unsafe { self.ring().completion_shared() }
    }

    // SAFETY: Called is responsible for this function's safety
    // if sq_lock is called twice or any other submissionQueue
    // is violation of the underlying function call
    pub(crate) fn sq(&mut self) -> SubmissionQueue<'_> {
        unsafe { self.ring().submission_shared() }
    }

    pub(crate) fn dispatch_completions(&mut self) {
        let ops = &mut self.ops;
        let Some(uring) = self.uring.as_mut() else {
            // Uring is not initialized yet.
            return;
        };

        // SAFETY: Only one CompletionQueue exists in this context
        let cq = unsafe { uring.completion_shared() };

        for cqe in cq {
            let idx = cqe.user_data() as usize;

            match ops.get_mut(idx) {
                Some(lifecycle @ Lifecycle::Waiting(_)) => {
                    let Lifecycle::Waiting(waker) =
                        mem::replace(lifecycle, Lifecycle::Completed(cqe))
                    else {
                        unreachable!()
                    };
                    waker.wake_by_ref();
                }
                // A later submission went through before the op saw the failure, so
                // give it the actual result. It was already woken.
                Some(lifecycle @ Lifecycle::Failed(_)) => {
                    *lifecycle = Lifecycle::Completed(cqe);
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
                    ops.remove(idx);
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

    /// Submits all queued entries, retrying until the submission queue is empty.
    pub(crate) fn submit(&mut self) -> io::Result<()> {
        loop {
            let result = self.ring().submit();
            if self.handle_submit_result(result)? {
                return Ok(());
            }
        }
    }

    /// Handles the result of entering the kernel to submit entries.
    ///
    /// Returns `Ok(true)` once the submission queue is empty, and `Ok(false)` if
    /// the caller has to submit again.
    fn handle_submit_result(&mut self, result: io::Result<usize>) -> io::Result<bool> {
        // Errors from io_uring_enter: https://man7.org/linux/man-pages/man2/io_uring_enter.2.html#ERRORS
        match result {
            Ok(_) => {
                self.submit_failed = false;
                Ok(self.sq().is_empty())
            }
            // The completion queue is full, so make room for more completions.
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                self.dispatch_completions();
                Ok(false)
            }
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => Ok(false),
            // For other errors, we currently return the error as is.
            Err(e) => Err(e),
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

        // SAFETY: Obtaining a single submission queue reference and dropped after use.

        if !self.sq().is_empty() {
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
            match self.ring().submit_and_wait(1) {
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

            let cq = self.cq();

            for cqe in cq {
                let idx = cqe.user_data() as usize;

                if let Some(Lifecycle::Cancelled(CancelData::Open(_))) = ops.get_mut(idx) {
                    if let Ok(fd) = CqeResult::from(cqe).result {
                        // SAFETY: the successful CQE result provides
                        // a non-negative integer, and the event is
                        // related to an open operation.
                        unsafe { OwnedFd::from_raw_fd(fd as i32) };
                    }
                };

                ops.remove(idx);
            }
        }
    }
}

impl Handle {
    pub(crate) fn get_uring(&self) -> &Mutex<UringContext> {
        &self.uring_context
    }

    /// Returns `true` if io_uring has already been initialized and the given
    /// opcode is supported. Returns `false` if io_uring hasn't been
    /// initialized yet or is unsupported. Unlike `check_and_init`, this
    /// doesn't attempt initialization.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn is_uring_ready(&self, opcode: u8) -> bool {
        self.uring_probe
            .get()
            .and_then(|opt| opt.as_ref())
            .is_some_and(|probe| probe.is_supported(opcode))
    }

    /// Returns `true` if the io_uring probe has already been attempted
    /// (regardless of whether io_uring is supported). Returns `false` if
    /// no probe has been attempted yet.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn is_uring_probed(&self) -> bool {
        self.uring_probe.get().is_some()
    }

    /// Check if the io_uring context is initialized. If not, it will try to initialize it.
    /// Then, check if the provided opcode is supported.
    ///
    /// If both the context initialization succeeds and the opcode is supported,
    /// this returns `Ok(true)`.
    /// If either io_uring is unsupported or the opcode is unsupported,
    /// this returns `Ok(false)`.
    /// An error is returned if an io_uring syscall returns an unexpected error value.
    ///
    /// TODO: This would like to be a synchronous function,
    /// but we require `OnceLock::get_or_try_init`.
    /// <https://github.com/rust-lang/rust/issues/109737>
    pub(crate) async fn check_and_init(&self, opcode: u8) -> io::Result<bool> {
        let probe = self
            .uring_probe
            .get_or_try_init(|| async {
                let mut probe = Probe::new();
                match self.try_init(&mut probe) {
                    Ok(()) => Ok(Some(probe)),
                    // If the system doesn't support io_uring, we set the probe to `None`.
                    Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => Ok(None),
                    // If we get EPERM, io-uring syscalls may be blocked (for example, by seccomp).
                    // In this case, we try to fall back to spawn_blocking for this and future operations.
                    // See also: https://github.com/tokio-rs/tokio/issues/7691
                    Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(None),
                    // For other system errors, we just return it.
                    Err(e) => Err(e),
                }
            })
            .await?;

        Ok(probe
            .as_ref()
            .is_some_and(|probe| probe.is_supported(opcode)))
    }

    /// Initialize the io_uring context if it hasn't been initialized yet.
    ///
    /// The ring is stored only after the reactor accepts its fd. A failure
    /// there drops the ring, so the following attempt can create another one.
    /// An existing ring stays stored, and this call fills `probe` from it.
    fn try_init(&self, probe: &mut Probe) -> io::Result<()> {
        let mut guard = self.get_uring().lock();
        if let Some(uring) = guard.uring.as_ref() {
            // The stored ring is already registered. Fill this probe from it.
            return register_probe(uring, probe);
        }

        let uring = IoUring::new(DEFAULT_RING_SIZE)?;
        register_probe(&uring, probe)?;

        let fd = uring.as_raw_fd();
        let mut source = SourceFd(&fd);
        self.registry
            .register(&mut source, TOKEN_WAKEUP, Interest::READABLE.to_mio())?;
        guard.uring = Some(Arc::new(uring));
        Ok(())
    }

    /// Register an operation with the io_uring.
    ///
    /// The Io-Uring and probe should be initialized before calling this function.
    ///
    /// This function pushes the submission queue to the internal ring and drops the lock
    /// on global Uring Context and unparks the waker. To ensure completions are seen
    /// `turn_uring` function is called in driver turn so this function doesn't block
    ///
    /// If io_uring isn't supported, this function returns an `ENOSYS` error, so the caller can
    /// perform custom handling, such as falling back to an alternative mechanism.
    ///
    /// # Safety
    ///
    /// Callers must ensure IoUring and probe are initialized
    ///
    /// Callers must ensure that parameters of the entry (such as buffer) are valid and will
    /// be valid for the entire duration of the operation, otherwise it may cause memory problems.
    pub(crate) unsafe fn register_op(&self, entry: Entry, waker: Waker) -> RegisterResult {
        assert!(self.uring_probe.initialized());

        // Uring is initialized.
        let mut ctx = self.get_uring().lock();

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
        while unsafe { ctx.sq().push(&entry).is_err() } {
            // If the submission queue is full, flush it to the kernel and retry.
            if let Err(e) = submit_before_push(&mut ctx) {
                return RegisterResult::NotPushed(e);
            }
        }

        // Only the empty -> non-empty transition needs a wakeup. If the queue was
        // already non-empty, either a wakeup is pending, or the driver is inside
        // `submit()` and will recheck the queue in `turn_uring` once it relocks.
        // The exception is a failed submission, which leaves entries behind.
        let needs_wakeup = ctx.sq().len() == 1 || ctx.submit_failed;

        // `entry` is now pushed to the submission queue without entering the kernel
        // so other workers submitting operations don't stall
        //
        // If the queue wasn't empty, the driver was already woken to submit
        drop(ctx);

        if needs_wakeup {
            self.unpark();
        }

        RegisterResult::Submitted(index)
    }

    // Lock the UringContext and submit
    pub(super) unsafe fn turn_uring(&self) {
        let mut ctx = self.get_uring().lock();

        if !ctx.sq().is_empty() {
            // Submit without the lock, as the kernel may run whole operations.
            let ring = Arc::clone(ctx.ring());
            drop(ctx);
            let result = ring.submit();
            ctx = self.get_uring().lock();

            match ctx.handle_submit_result(result) {
                Ok(true) => {}
                // Entries were pushed meanwhile, or the submission has to be
                // retried. Do that on the next turn instead of looping here, so
                // that other workers can't keep the driver busy, and make sure
                // that the next turn doesn't block.
                Ok(false) => self.unpark(),
                // The kernel is short on resources, which is temporary.
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => self.unpark(),
                // Retrying could spin forever, so report the error to the ops. Their
                // slots are kept, as the kernel may still use their resources.
                Err(e) => {
                    let errno = e.raw_os_error().unwrap_or(libc::EIO);
                    ctx.submit_failed = true;
                    for (_, lifecycle) in ctx.ops.iter_mut() {
                        if let Lifecycle::Waiting(waker) = lifecycle {
                            waker.wake_by_ref();
                            *lifecycle = Lifecycle::Failed(errno);
                        }
                    }
                }
            }
        }

        ctx.dispatch_completions();

        // There might be some cases where the CQ overflows, so we need to flush
        // the remaining buffered CQEs.
        while ctx.sq().cq_overflow() {
            match ctx.submit() {
                Ok(()) => ctx.dispatch_completions(),
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {
                    self.unpark();
                    break;
                }
                Err(e) => panic!("failed to flush io_uring completion queue overflow: {e:?}"),
            }
        }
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
            previous @ (Lifecycle::Submitted | Lifecycle::Waiting(_) | Lifecycle::Failed(_)) => {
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
