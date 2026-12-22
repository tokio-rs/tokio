use super::super::{Driver, Handle};
use super::{RegisterResult, SetupStep, UringContext, UringSetupError};
use crate::runtime::driver::op::Lifecycle;
use crate::runtime::{is_rt_shutdown_err, Builder};

use io_uring::{opcode, Probe};
use std::io;
use std::os::fd::AsRawFd;

// Builds a driver whose io_uring context is stored and registered, or returns
// `None` when io_uring can't be set up on the host.
fn ready_handle() -> Option<(Driver, Handle)> {
    let (driver, mut handle) = Driver::new(1024, None).ok()?;
    handle.setup_uring().ok()?;
    Some((driver, handle))
}

// Returns `true` if `UringContext` can set up io_uring on this host.
fn host_supports_uring() -> bool {
    ready_handle().is_some()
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

// A failed reactor registration is returned as a setup error (build
// fails), and no half set up ring or probe is stored.
#[test]
#[cfg_attr(miri, ignore)]
fn register_failure_does_not_store_the_ring() {
    // Skip on hosts without io_uring: setup would fail before reaching the
    // registration step.
    if !host_supports_uring() {
        return;
    }

    let (_driver, mut handle) = Driver::new(1024, None).unwrap();
    let _broken = BrokenRegistry::new(&handle);

    // `try_init` fails at the registration and doesn't store the ring.
    let mut context = UringContext::new();
    let Err(err) = context.try_init(&handle.registry, &mut Probe::new()) else {
        panic!("registration against /dev/null should fail");
    };
    // Setup must have failed at the registration step, not earlier.
    let setup_err = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<UringSetupError>())
        .expect("setup error should be a `UringSetupError`");
    assert!(
        matches!(setup_err.step, SetupStep::RegisterRing),
        "unexpected setup error: {err}"
    );
    assert!(
        context.uring.is_none(),
        "failed registration stored the ring"
    );

    assert!(
        UringContext::setup(&handle.registry).is_err(),
        "setup should return the registration error"
    );

    handle
        .setup_uring()
        .expect_err("setup_uring should return the registration error");
    assert!(
        handle.get_uring().lock().uring.is_none(),
        "setup_uring stored a ring after a failed registration"
    );
    assert!(
        handle.uring_probe.is_none(),
        "setup_uring stored a probe after a failed registration"
    );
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

// `setup_uring` sets up the ring and probe before any operation is submitted.
#[test]
#[cfg_attr(miri, ignore)]
fn driver_with_uring_sets_up_ring() {
    let Some((_driver, handle)) = ready_handle() else {
        return;
    };

    assert!(handle.get_uring().lock().uring.is_some());
    assert!(handle.is_uring_ready(opcode::Read::CODE));
}

// Without `setup_uring`, the driver doesn't create a ring.
#[test]
#[cfg_attr(miri, ignore)]
fn driver_without_uring_has_no_ring() {
    let (_driver, handle) = Driver::new(1024, None).unwrap();

    assert!(handle.uring_probe.is_none());
    assert!(handle.get_uring().lock().uring.is_none());
    assert!(!handle.is_uring_ready(opcode::Read::CODE));
}

// A runtime built with only `enable_io` doesn't set up io_uring.
#[test]
#[cfg_attr(miri, ignore)]
fn runtime_with_enable_io_has_no_uring() {
    let rt = Builder::new_current_thread().enable_io().build().unwrap();

    rt.block_on(async {
        assert!(!super::uring_supports(opcode::Read::CODE));
    });
}

// For a builder that requests io_uring: the runtime uses io_uring if the host
// supports it, and `build()` fails otherwise.
fn assert_uring_used_or_build_fails(builder: &mut Builder) {
    let result = builder.build();

    if !host_supports_uring() {
        let err = result.expect_err("build() should fail when io_uring can't be set up");
        // `build()` returns the wrapped setup error, not the bare OS error.
        assert!(
            err.get_ref()
                .is_some_and(|e| e.downcast_ref::<UringSetupError>().is_some()),
            "build() should return a `UringSetupError`, got: {err:?}"
        );
        return;
    }

    let rt = result.expect("build() failed although io_uring is available");
    rt.block_on(async {
        assert!(super::uring_supports(opcode::Read::CODE));
    });
}

// A runtime built with `enable_io_uring` uses io_uring, or fails to build if
// io_uring can't be set up.
#[test]
#[cfg_attr(miri, ignore)]
fn runtime_with_enable_io_uring_requires_uring() {
    assert_uring_used_or_build_fails(Builder::new_current_thread().enable_io_uring());
}

// `enable_all` doesn't include `enable_io_uring`, so io_uring is only set up
// when requested explicitly.
#[test]
#[cfg_attr(miri, ignore)]
fn runtime_with_enable_all_has_no_uring() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();

    rt.block_on(async {
        assert!(!super::uring_supports(opcode::Read::CODE));
    });
}

// `enable_io_uring` on top of `enable_all` sets up io_uring.
#[test]
#[cfg_attr(miri, ignore)]
fn runtime_with_enable_all_and_enable_io_uring_requires_uring() {
    assert_uring_used_or_build_fails(Builder::new_current_thread().enable_all().enable_io_uring());
}

// A setup error keeps the original `ErrorKind` and OS error, and its message
// (both `Display` and `Debug`) names io_uring, the failed step,
// a hint about the cause, and how to opt out.
#[test]
fn setup_error_is_actionable() {
    let err = UringSetupError::into_io_error(
        SetupStep::CreateRing,
        io::Error::from_raw_os_error(libc::EPERM),
    );

    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    let source = err
        .get_ref()
        .and_then(|e| e.source())
        .and_then(|e| e.downcast_ref::<io::Error>())
        .expect("the original OS error should be the source");
    assert_eq!(source.raw_os_error(), Some(libc::EPERM));

    for msg in [err.to_string(), format!("{err:?}")] {
        assert!(
            msg.contains("failed to set up io_uring (creating the ring)"),
            "{msg}"
        );
        assert!(msg.contains("kernel.io_uring_disabled"), "{msg}");
        assert!(msg.contains("without `enable_io_uring()`"), "{msg}");
    }
}

// The probe step has its own hint for kernels too old to probe opcodes.
#[test]
fn probe_einval_error_has_kernel_version_hint() {
    let err = UringSetupError::into_io_error(
        SetupStep::ProbeOpcodes,
        io::Error::from_raw_os_error(libc::EINVAL),
    );

    let msg = err.to_string();
    assert!(msg.contains("probing supported opcodes"), "{msg}");
    assert!(msg.contains("requires Linux 5.6+"), "{msg}");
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
            .enable_io_uring()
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
        assert!(!matches!(
            handle.get_uring().lock().ops.get(index),
            Some(Lifecycle::Cancelled(_))
        ));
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

// Submitting a new op after driver shutdown must fail with `NotPushed`
// instead of submitting to a ring whose completions will never be dispatched.
#[test]
#[cfg_attr(miri, ignore)]
fn register_op_after_shutdown_fails() {
    if !host_supports_uring() {
        return;
    }

    let rt = Builder::new_current_thread()
        .enable_io_uring()
        .build()
        .unwrap();
    let rt_handle = rt.handle().clone();
    let io_handle = rt_handle.inner.driver().io();
    assert!(io_handle.is_uring_ready(opcode::Nop::CODE));

    drop(rt);

    let entry = opcode::Nop::new().build();
    // SAFETY: the no-op entry does not reference any buffer.
    let res = unsafe { io_handle.register_op(entry, futures::task::noop_waker()) };
    let RegisterResult::NotPushed(err) = res else {
        panic!("expected NotPushed when registering after shutdown");
    };
    assert!(is_rt_shutdown_err(&err), "unexpected error: {err}");
    assert!(io_handle.get_uring().lock().ops.is_empty());
}
