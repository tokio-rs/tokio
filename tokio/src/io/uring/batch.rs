//! The bookkeeping of operations submitted together to the io_uring instance
//! of a runtime.
//!
//! A [`Batch`] collects operations with their entries and submits them at
//! once. The [`InFlight`] it returns tracks each one until it completes, and
//! if it is dropped first, it keeps the operations still in flight alive. Both
//! are generic over the operation, so each kind of ring defines its own
//! operations and builds its API on top of them.

use crate::runtime::driver::op::{Cancellable, Completable, CqeResult};
use crate::runtime::io::{self as driver, PollOp};
use crate::runtime::Handle;

use io_uring::squeue::{Entry, Flags};
use std::io;
use std::mem;
use std::task::{Context, Poll, Waker};

/// The result of a failed submission: the error, and the completion of every
/// operation with it.
pub(crate) type Failed<O> = (io::Error, Vec<O>);

/// Operations to submit together, in order.
///
/// Operations are only appended, then submitted and completed all at once, in
/// order. So vectors indexed by position track them. The driver already keeps
/// the slab that maps each entry in flight to its waker, so a second slab here
/// would only add a free list that nothing uses.
pub(crate) struct Batch<T> {
    /// `ops[i]` owns the memory and file descriptors that `entries[i]` uses.
    ops: Vec<T>,
    entries: Vec<Entry>,
    /// The link from the last operation to the next one. It is set on the
    /// entry of the last operation once the next one is pushed, so a link from
    /// the last operation of a batch is dropped. `None` when no link can start
    /// at the last operation.
    link: Option<Flags>,
    /// Whether an entry links to the next one.
    linked: bool,
}

impl<T> Batch<T> {
    pub(crate) fn len(&self) -> usize {
        self.ops.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.ops.reserve(additional);
        self.entries.reserve(additional);
    }

    /// Adds `op`, whose entry is `entry`.
    ///
    /// # Safety
    ///
    /// `entry` must only use memory and file descriptors owned by `op`, which
    /// stay valid when `op` moves, until `op` is dropped. For example, the heap
    /// memory of a buffer, or a descriptor that `op` keeps open.
    pub(crate) unsafe fn push(&mut self, op: T, entry: Entry) {
        if let (Some(link), Some(last)) = (self.link, self.entries.last_mut()) {
            if !link.is_empty() {
                *last = last.clone().flags(link);
                self.linked = true;
            }
        }
        self.ops.push(op);
        self.entries.push(entry);
        self.link = Some(Flags::empty());
    }

    /// Links the last operation to the next one with `link`, which replaces an
    /// earlier link from it.
    ///
    /// Does nothing if no operation was pushed since the batch was created or
    /// the chain was broken.
    pub(crate) fn link(&mut self, link: Flags) {
        if let Some(last) = &mut self.link {
            *last = link;
        }
    }

    /// Ends the chain at the last operation: drops a link from it, and ignores
    /// links until the next operation is pushed.
    ///
    /// For an operation that runs outside of the batch, which entries can't
    /// link to or from.
    pub(crate) fn break_chain(&mut self) {
        self.link = None;
    }
}

impl<T: Completable + Cancellable> Batch<T> {
    /// Pushes the entries to the io_uring of `handle`, in order, and submits
    /// them. Each operation wakes `waker` when it completes.
    ///
    /// If that fails, every operation completes with the error. The operations
    /// whose entry may have reached the kernel move into the driver until it
    /// is done with them, and the others give back their resources.
    ///
    /// Operations that are linked must fit in the submission queue together,
    /// so a batch with links fails with an `InvalidInput` error if it has more
    /// operations than the queue has entries.
    pub(crate) fn submit(
        self,
        handle: Handle,
        waker: &Waker,
    ) -> Result<InFlight<T>, Failed<T::Output>> {
        let Batch {
            ops,
            entries,
            linked,
            ..
        } = self;

        // The operations are tracked before any entry is pushed, so if this
        // panics midway, dropping `in_flight` still keeps the pushed ones alive.
        let mut in_flight = InFlight {
            handle,
            slots: Vec::with_capacity(ops.len()),
            ops,
        };
        if entries.is_empty() {
            return Ok(in_flight);
        }

        let InFlight { handle, slots, .. } = &mut in_flight;
        // SAFETY: every entry only uses resources owned by its operation (see
        // `push`). The operations stay in `in_flight` until their entries
        // complete, or move into the driver when it is dropped.
        let result = unsafe {
            handle
                .inner
                .driver()
                .io()
                .register_ops(entries.into_iter(), linked, waker, |index| {
                    slots.push(Slot::Pending(index));
                })
        };

        match result {
            Ok(()) => Ok(in_flight),
            Err(error) => {
                let done = in_flight.abort(&error);
                Err((error, done))
            }
        }
    }

    /// Completes every operation with `error` without submitting it, so each
    /// one gives back its resources.
    pub(crate) fn fail(self, error: &io::Error) -> Vec<T::Output> {
        self.ops
            .into_iter()
            .map(|op| op.complete_with_error(copy_error(error)))
            .collect()
    }
}

impl<T> Default for Batch<T> {
    fn default() -> Self {
        Batch {
            ops: Vec::new(),
            entries: Vec::new(),
            link: None,
            linked: false,
        }
    }
}

/// The operations of a submitted [`Batch`], until each one completed with one
/// result.
///
/// Dropping it doesn't cancel the operations in flight: they move into the
/// driver, which keeps them until the kernel is done with them.
pub(crate) struct InFlight<T: Cancellable> {
    handle: Handle,
    ops: Vec<T>,
    /// `slots[i]` tracks the entry of `ops[i]`. Only the operations that have
    /// a slot were pushed.
    slots: Vec<Slot>,
}

impl<T: Cancellable> InFlight<T> {
    pub(crate) fn len(&self) -> usize {
        self.ops.len()
    }

    /// Takes the results of the operations that completed, and makes the
    /// waker of `cx` the waker of the others. Ready once every operation
    /// completed.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let driver = self.handle.inner.driver().io();
        if self.slots.is_empty() || poll_slots(driver, &mut self.slots, cx.waker()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl<T: Completable + Cancellable> InFlight<T> {
    /// The completions of the operations, in order.
    ///
    /// # Panics
    ///
    /// If an operation is still in flight. [`poll`] is ready once none is.
    ///
    /// [`poll`]: InFlight::poll
    pub(crate) fn complete(mut self) -> Vec<T::Output> {
        // Checked before any operation moves out, so if it fails, dropping
        // `self` keeps the operations in flight alive.
        assert!(
            self.slots.len() == self.ops.len()
                && self.slots.iter().all(|slot| matches!(slot, Slot::Done(_))),
            "an operation is still in flight"
        );

        let slots = mem::take(&mut self.slots);
        mem::take(&mut self.ops)
            .into_iter()
            .zip(slots)
            .map(|(op, slot)| op.complete(CqeResult::from(slot)))
            .collect()
    }

    /// Completes every operation with `error`, after a failed submission. The
    /// operations whose entry was pushed move into the driver, and the others
    /// give back their resources.
    fn abort(mut self, error: &io::Error) -> Vec<T::Output> {
        let driver = self.handle.inner.driver().io();
        let mut slots = mem::take(&mut self.slots).into_iter();
        mem::take(&mut self.ops)
            .into_iter()
            .map(|op| match slots.next() {
                Some(Slot::Pending(index)) => {
                    driver.cancel_op(index, Some(op));
                    T::complete_after_cancel(copy_error(error))
                }
                _ => op.complete_with_error(copy_error(error)),
            })
            .collect()
    }
}

impl<T: Cancellable> Drop for InFlight<T> {
    fn drop(&mut self) {
        // The kernel may still use the resources of the operations in flight,
        // so the driver keeps them until they complete. The operations that
        // completed, or were never pushed, are dropped.
        let driver = self.handle.inner.driver().io();
        for (op, slot) in mem::take(&mut self.ops).into_iter().zip(&self.slots) {
            if let Slot::Pending(index) = *slot {
                driver.cancel_op(index, Some(op));
            }
        }
    }
}

/// The entry of a submitted operation.
enum Slot {
    /// In flight at this slab index.
    Pending(usize),
    /// Completed with this result.
    Done(io::Result<u32>),
}

impl From<Slot> for CqeResult {
    fn from(slot: Slot) -> CqeResult {
        match slot {
            Slot::Done(result) => CqeResult { result },
            Slot::Pending(_) => unreachable!("every operation completed"),
        }
    }
}

/// Returns the handle of the current runtime, if it has io_uring set up.
pub(crate) fn uring_handle() -> io::Result<Handle> {
    let handle = Handle::try_current().map_err(io::Error::other)?;
    let ready = handle.inner.driver().io.as_ref().is_some_and(|io| true);

    if !ready {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "io_uring is not available on this runtime",
        ));
    }

    Ok(handle)
}

/// Takes the results of the operations that completed, and makes `waker` the
/// waker of the others. Returns `true` once every operation completed.
fn poll_slots(driver: &driver::Handle, slots: &mut [Slot], waker: &Waker) -> bool {
    let mut replaced = Vec::new();
    let mut done = true;
    let mut ctx = driver.get_uring().lock();

    for slot in slots.iter_mut() {
        let Slot::Pending(index) = *slot else {
            continue;
        };

        match ctx.poll_op(index, waker) {
            PollOp::Ready(cqe) => *slot = Slot::Done(CqeResult::from(cqe).result),
            PollOp::Pending(prev) => {
                done = false;
                replaced.extend(prev);
            }
        }
    }

    // Drop the replaced wakers after the lock is released, as their
    // destructors may lock the driver again.
    drop(ctx);
    drop(replaced);

    done
}

/// Copies `error`, so each operation of a failed submission gets its own.
pub(crate) fn copy_error(error: &io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(error.kind(), error.to_string()),
    }
}
