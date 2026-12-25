use super::super::{Driver, Handle};
use crate::runtime::driver::op::Lifecycle;

use io_uring::{opcode, Probe};

// Builds a driver whose io_uring context is stored and registered, or returns
// `None` when io_uring is unavailable on the host.
fn ready_handle() -> Option<(Driver, Handle)> {
    let (driver, handle) = Driver::new(1024).ok()?;

    let mut probe = Probe::new();
    handle.try_init(&mut probe).ok()?;
    handle.get_uring().lock().uring.as_ref()?;
    handle.uring_probe.set(Some(probe)).unwrap();

    Some((driver, handle))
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
        unsafe { handle.register_op(opcode::Nop::new().build(), waker) }
            .expect("expected the no-op to be submitted")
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
