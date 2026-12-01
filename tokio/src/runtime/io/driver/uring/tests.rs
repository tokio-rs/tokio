use super::super::{Driver, Handle};
use super::RegisterResult;
use crate::runtime::driver::op::Lifecycle;

use io_uring::{opcode, Probe};
use std::io;
use std::os::fd::AsRawFd;

// Builds a driver whose io_uring context is stored and registered, or returns
// `None` when io_uring is unavailable on the host.
fn ready_handle() -> Option<(Driver, Handle)> {
    let (driver, handle) = Driver::new(1024, None).ok()?;

    let mut probe = Probe::new();
    handle.try_init(&mut probe).ok()?;
    handle.get_uring().lock().uring.as_ref()?;
    handle.uring_probe.set(Some(probe)).unwrap();

    Some((driver, handle))
}

fn unsupported_uring(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EPERM))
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

// Points the reactor registration fd at `/dev/null` for the duration of a
// `try_init`, then puts the original epoll fd back.
struct BrokenRegistry {
    ep: i32,
    saved: i32,
}

impl BrokenRegistry {
    fn new(handle: &Handle) -> Self {
        let ep = handle.registry.as_raw_fd();
        // SAFETY: `dup` and `dup2` are valid for this open epoll descriptor.
        let saved = unsafe { libc::dup(ep) };
        assert!(saved >= 0);
        let null = std::fs::File::open("/dev/null").unwrap();
        let rc = unsafe { libc::dup2(null.as_raw_fd(), ep) };
        assert_eq!(rc, ep);
        Self { ep, saved }
    }
}

impl Drop for BrokenRegistry {
    fn drop(&mut self) {
        // SAFETY: `saved` is the epoll descriptor duplicated above.
        unsafe {
            libc::dup2(self.saved, self.ep);
            libc::close(self.saved);
        }
    }
}

// A failed reactor registration must not leave the ring stored. The next
// `try_init` would otherwise see a stored ring and skip registration.
// A later call fills a new probe from that ring and does not replace it.
#[test]
#[cfg_attr(miri, ignore)]
fn register_failure_does_not_store_the_ring() {
    let (_driver, handle) = Driver::new(1024, None).unwrap();
    match io_uring::IoUring::new(super::DEFAULT_RING_SIZE) {
        Ok(_) => {}
        Err(err) if unsupported_uring(&err) => return,
        Err(err) => panic!("unexpected setup error: {err}"),
    }

    {
        let _broken = BrokenRegistry::new(&handle);
        let mut probe = Probe::new();
        let err = handle
            .try_init(&mut probe)
            .expect_err("registration against /dev/null");
        assert_ne!(err.raw_os_error(), Some(libc::ENOSYS));
        assert!(
            handle.get_uring().lock().uring.is_none(),
            "failed registration stored the ring"
        );
    }

    let mut probe = Probe::new();
    handle
        .try_init(&mut probe)
        .expect("retry after a registration failure");
    let fd = handle.get_uring().lock().ring().as_raw_fd();

    let mut probe = Probe::new();
    handle.try_init(&mut probe).expect("existing ring");
    assert!(
        probe.is_supported(opcode::Nop::CODE),
        "stored ring did not fill the probe"
    );
    assert_eq!(handle.get_uring().lock().ring().as_raw_fd(), fd);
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
    let res = unsafe { handle.register_op(entry, futures::task::noop_waker(), |_| {}) };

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

// A full completion queue is drained while the next op is registered. If one of
// those completion wakers panics, the new op has already queued its SQE. Drop
// must cancel that slot; otherwise the op frees buffers the kernel may still
// read. See #8777.
#[cfg(panic = "unwind")]
#[test]
#[cfg_attr(miri, ignore)]
fn dropped_op_cancels_when_register_waker_panics() {
    use std::future::Future;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    use crate::runtime::driver::op::Op;
    use crate::runtime::Builder;

    struct PanicWaker;

    impl Wake for PanicWaker {
        fn wake(self: Arc<Self>) {
            panic!("completion waker panic");
        }

        fn wake_by_ref(self: &Arc<Self>) {
            panic!("completion waker panic");
        }
    }

    let rt = Builder::new_current_thread().enable_all().build().unwrap();

    rt.block_on(async {
        let handle = crate::runtime::Handle::current();
        let io = handle.inner.driver().io();
        let supported = match io.check_and_init(opcode::Nop::CODE).await {
            Ok(supported) => supported,
            Err(err) if unsupported_uring(&err) => return,
            Err(err) => panic!("io_uring init failed: {err}"),
        };
        if !supported {
            return;
        }

        let panic_waker = Waker::from(Arc::new(PanicWaker));
        let noop = Waker::noop();
        let mut submitted = 0usize;
        loop {
            let full = {
                let mut guard = io.get_uring().lock();
                let full = guard.ring_mut().completion().is_full();
                full
            };
            if full {
                break;
            }
            let waker = if submitted == 0 {
                panic_waker.clone()
            } else {
                noop.clone()
            };
            let entry = opcode::Nop::new().build();
            // SAFETY: a nop does not reference a buffer.
            let res = unsafe { io.register_op(entry, waker, |_| {}) };
            assert!(
                matches!(res, RegisterResult::Submitted(_)),
                "filling the completion queue failed after {submitted} nops"
            );
            submitted += 1;
            assert!(submitted < 100_000, "completion queue never filled");
        }

        let indices_before: Vec<usize> = io
            .get_uring()
            .lock()
            .ops
            .iter()
            .map(|(idx, _)| idx)
            .collect();

        let from =
            std::env::temp_dir().join(format!("tokio-uring-panic-from-{}", std::process::id()));
        let to = std::env::temp_dir().join(format!("tokio-uring-panic-to-{}", std::process::id()));
        let mut op = Op::rename(&from, &to).expect("rename op");
        let poll_result = catch_unwind(AssertUnwindSafe(|| {
            let mut cx = Context::from_waker(noop);
            let _ = Pin::new(&mut op).poll(&mut cx);
        }));
        assert!(
            poll_result.is_err(),
            "expected a completion waker to panic while registering"
        );
        drop(op);

        let guard = io.get_uring().lock();
        let cancelled = guard.ops.iter().any(|(idx, lifecycle)| {
            !indices_before.contains(&idx) && matches!(lifecycle, Lifecycle::Cancelled(_))
        });
        assert!(
            cancelled,
            "op dropped without cancelling the queued submission"
        );
    });
}
