use super::super::{Driver, Handle};
use super::RegisterResult;
use crate::runtime::driver::op::Lifecycle;

use io_uring::{opcode, Probe};
use std::os::fd::AsRawFd;

// Builds a driver whose io_uring context is initialized, or returns `None` when
// io_uring is unavailable on the host.
fn ready_handle() -> Option<(Driver, Handle)> {
    let (driver, handle) = Driver::new(1024).ok()?;

    let mut probe = Probe::new();
    {
        let mut guard = handle.get_uring().lock();
        if !guard.try_init(&mut probe).ok()? {
            return None;
        }
    }
    handle.uring_probe.set(Some(probe)).unwrap();

    Some((driver, handle))
}

// Makes the next submission fail with a non-`EBUSY` error by pointing the ring's
// file descriptor at `/dev/null`, then restores it so the driver can shut down.
struct BrokenRing {
    ring_fd: i32,
    saved: i32,
}

impl BrokenRing {
    fn new(handle: &Handle) -> Self {
        let ring_fd = handle.get_uring().lock().ring().as_raw_fd();
        let null = std::fs::File::open("/dev/null").unwrap();
        // SAFETY: `dup` and `dup2` are valid for any open file descriptor.
        let saved = unsafe { libc::dup(ring_fd) };
        assert!(saved >= 0);
        let rc = unsafe { libc::dup2(null.as_raw_fd(), ring_fd) };
        assert_eq!(rc, ring_fd);
        Self { ring_fd, saved }
    }
}

impl Drop for BrokenRing {
    fn drop(&mut self) {
        // SAFETY: `saved` is a live descriptor duplicated from the ring.
        unsafe {
            libc::dup2(self.saved, self.ring_fd);
            libc::close(self.saved);
        }
    }
}

// Once an entry is pushed onto the submission queue the kernel may already own
// the buffer it points at, so a failing submission must keep the slot instead of
// dropping the op and freeing the buffer while it is still in use.
#[test]
#[cfg_attr(miri, ignore)]
fn register_op_keeps_entry_on_submit_failure() {
    let Some((_driver, handle)) = ready_handle() else {
        return;
    };

    let broken = BrokenRing::new(&handle);

    let entry = opcode::Nop::new().build();
    // SAFETY: the no-op entry does not reference any buffer.
    let res = unsafe { handle.register_op(entry, futures::task::noop_waker()) };

    // The entry was pushed before the submit failed, so the slot is kept and its
    // index handed back for the caller to cancel.
    let RegisterResult::Pushed { index, .. } = res else {
        panic!("expected Pushed after a post-push submit failure");
    };
    assert!(matches!(
        handle.get_uring().lock().ops.get(index),
        Some(Lifecycle::Waiting(_))
    ));

    drop(broken);
}

#[cfg(panic = "unwind")]
mod panics {
    use super::*;

    #[cfg(feature = "io-util")]
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    // Panics when the last reference is dropped, which happens inside `wake`
    // if the waker is woken by value.
    struct PanicWaker;

    impl Wake for PanicWaker {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for PanicWaker {
        fn drop(&mut self) {
            panic!("completion waker panic");
        }
    }

    fn register_nop(handle: &Handle, waker: Waker) -> usize {
        // SAFETY: the no-op entry does not reference any buffer.
        match unsafe { handle.register_op(opcode::Nop::new().build(), waker) } {
            RegisterResult::Submitted(index) => index,
            _ => panic!("expected the no-op to be submitted"),
        }
    }

    // Given an op that panics when its completion is dispatched, checks that
    // `register_op` still returns the index of the op it pushed, and that all
    // other completions are dispatched.
    fn check_register_op_with_full_cq(handle: &Handle) {
        let (waker, count) = futures_test::task::new_count_waker();
        let capacity = handle.get_uring().lock().ring_mut().completion().capacity();

        // The op that panics uses one of the entries.
        for _ in 1..capacity {
            register_nop(handle, waker.clone());
        }
        assert!(handle.get_uring().lock().ring_mut().completion().is_full());
        assert_eq!(count.get(), 0);

        // The completion queue is full, so this dispatches the completions
        // after pushing the entry.
        let index = register_nop(handle, waker);
        assert_eq!(count.get(), capacity - 1);

        let mut ctx = handle.get_uring().lock();
        assert!(matches!(ctx.ops.get(index), Some(Lifecycle::Waiting(_))));

        // The ring still works.
        ctx.dispatch_completions();
        assert!(matches!(ctx.ops.get(index), Some(Lifecycle::Completed(_))));
        assert_eq!(count.get(), capacity);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn register_op_catches_completion_waker_panic() {
        let Some((_driver, handle)) = ready_handle() else {
            return;
        };

        let index = register_nop(&handle, Arc::new(PanicWaker).into());
        check_register_op_with_full_cq(&handle);
        assert!(matches!(
            handle.get_uring().lock().ops.get(index),
            Some(Lifecycle::Completed(_))
        ));
    }

    // Registers an op and cancels it, leaving the driver with a write buffer
    // that increments the returned counter and panics when dropped.
    #[cfg(feature = "io-util")]
    fn cancel_op_with_panicking_buffer(handle: &Handle) -> (usize, Arc<AtomicUsize>) {
        use crate::runtime::driver::op::Op;
        use crate::util::as_ref::OwnedBuf;

        struct PanicOwner(Arc<AtomicUsize>);

        impl AsRef<[u8]> for PanicOwner {
            fn as_ref(&self) -> &[u8] {
                b"data"
            }
        }

        impl Drop for PanicOwner {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
                panic!("buffer owner panic");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let buf = OwnedBuf::Bytes(bytes::Bytes::from_owner(PanicOwner(drops.clone())));
        let fd = std::fs::File::open("/dev/null").unwrap().into();

        // Creating an `Op` requires a runtime, but this one is never polled.
        let rt = crate::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _enter = rt.enter();
        let data = Op::write_at(fd, buf, 0, 0).unwrap().take_data();

        let index = register_nop(handle, futures::task::noop_waker());
        handle.cancel_op(index, data);
        assert_eq!(drops.load(Relaxed), 0);
        (index, drops)
    }

    #[cfg(feature = "io-util")]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn register_op_catches_cancelled_buffer_panic() {
        let Some((_driver, handle)) = ready_handle() else {
            return;
        };

        let (index, drops) = cancel_op_with_panicking_buffer(&handle);
        check_register_op_with_full_cq(&handle);
        assert_eq!(drops.load(Relaxed), 1);
        assert!(!handle.get_uring().lock().ops.contains(index));
    }

    #[cfg(feature = "io-util")]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn shutdown_catches_cancelled_buffer_panic() {
        let Some((driver, handle)) = ready_handle() else {
            return;
        };

        let (_, drops1) = cancel_op_with_panicking_buffer(&handle);
        let (_, drops2) = cancel_op_with_panicking_buffer(&handle);
        drop(handle);
        drop(driver);
        assert_eq!(drops1.load(Relaxed), 1);
        assert_eq!(drops2.load(Relaxed), 1);
    }
}
