use super::super::{Driver, Handle};
use super::RegisterResult;
use crate::runtime::driver::op::{Lifecycle, Op};

use futures::task::noop_waker;
use futures_test::task::new_count_waker;
use io_uring::{opcode, types, Probe};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::task::Waker;
use std::time::{Duration, Instant};

// Builds a driver whose io_uring context is stored and registered, or returns
// `None` when io_uring is unavailable on the host.
fn ready_handle() -> Option<(Driver, Handle)> {
    let (driver, handle) = Driver::new(1024, None).ok()?;
    init_uring(&handle)?;
    Some((driver, handle))
}

// Stores and registers the io_uring context of `handle`, or returns `None` when
// io_uring is unavailable on the host.
fn init_uring(handle: &Handle) -> Option<()> {
    let mut probe = Probe::new();
    handle.try_init(&mut probe).ok()?;
    handle.get_uring().lock().uring.as_ref()?;
    handle.uring_probe.set(Some(probe)).unwrap();
    Some(())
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

// Queues a no-op entry, which the driver submits on its next turn.
fn register_nop(handle: &Handle, waker: Waker) -> usize {
    let entry = opcode::Nop::new().build();
    // SAFETY: the no-op entry does not reference any buffer.
    match unsafe { handle.register_op(entry, waker) } {
        RegisterResult::Submitted(index) => index,
        RegisterResult::NotPushed(err) => panic!("entry was not queued: {err}"),
    }
}

// If the driver fails to submit, the waiting ops must be woken with the error, but
// their slots must be kept: the entries still point at their buffers.
#[test]
#[cfg_attr(miri, ignore)]
fn turn_fails_waiting_ops_on_submit_failure() {
    let Some((mut driver, handle)) = ready_handle() else {
        return;
    };
    let is_failed = |index| {
        matches!(
            handle.get_uring().lock().ops.get(index),
            Some(Lifecycle::Failed(_))
        )
    };
    let is_completed = |index| {
        matches!(
            handle.get_uring().lock().ops.get(index),
            Some(Lifecycle::Completed(_))
        )
    };

    // This op is in the kernel before the ring breaks. It fails too, but it still
    // gets its result if it completes before the failure is seen.
    let (reader, writer) = UnixStream::pair().unwrap();
    let entry = opcode::PollAdd::new(types::Fd(reader.as_raw_fd()), libc::POLLIN as _).build();
    // SAFETY: the entry does not reference any buffer, and `reader` outlives it.
    let res = unsafe { handle.register_op(entry, noop_waker()) };
    let RegisterResult::Submitted(in_flight) = res else {
        panic!("expected the entry to be queued");
    };
    driver.turn(&handle, Some(Duration::ZERO));

    let broken = BrokenRing::new(&handle);

    let (waker, wakes) = new_count_waker();
    let first = register_nop(&handle, waker);
    driver.turn(&handle, Some(Duration::ZERO));
    assert!(is_failed(first));
    assert_eq!(wakes.get(), 1);
    assert_eq!(handle.get_uring().lock().sq().len(), 1);
    assert!(is_failed(in_flight));

    // The queue isn't empty, but a new op must still wake the driver.
    let second = register_nop(&handle, noop_waker());
    let start = Instant::now();
    driver.turn(&handle, Some(Duration::from_secs(10)));
    assert!(start.elapsed() < Duration::from_secs(5), "missing wakeup");
    assert!(is_failed(second));
    assert_eq!(wakes.get(), 1);

    drop(broken);

    // The ring works again, so the next turn submits everything that was left.
    driver.turn(&handle, Some(Duration::ZERO));
    assert!(handle.get_uring().lock().sq().is_empty());
    assert!(is_completed(first));
    assert!(is_completed(second));

    // Let the poll complete, as dropping the driver waits for it.
    drop(writer);
    driver.turn(&handle, Some(Duration::ZERO));
    assert!(is_completed(in_flight));
}

// The future of a failed op returns the error through `complete_after_cancel`,
// while the driver keeps the buffer and the file until the entry completes.
#[test]
#[cfg_attr(miri, ignore)]
fn failed_op_completes_after_cancel() {
    let rt = crate::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let io = rt.handle().inner.driver().io();
    if init_uring(io).is_none() {
        return;
    }

    let broken = BrokenRing::new(io);
    let (err, fd, buf) = rt.block_on(async {
        let file = std::fs::File::open("/dev/zero").unwrap();
        Op::read_at(file.into(), Vec::with_capacity(16), 16, 0).await
    });
    err.expect_err("submission against /dev/null");
    // `complete_with_error` would have returned these.
    assert!(fd.is_none());
    assert!(buf.is_none());

    {
        let ctx = io.get_uring().lock();
        assert_eq!(ctx.ops.len(), 1);
        let (_, lifecycle) = ctx.ops.iter().next().unwrap();
        assert!(matches!(lifecycle, Lifecycle::Cancelled(_)));
    }

    drop(broken);

    // Once the entry completes, the driver releases the resources.
    let start = Instant::now();
    while !io.get_uring().lock().ops.is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "op was leaked");
        // SAFETY: the ring is initialized.
        unsafe { io.turn_uring() };
    }
}

// Temporary errors must be retried, and other ones must reach the caller.
#[test]
#[cfg_attr(miri, ignore)]
fn submit_errors_are_classified() {
    let Some((_driver, handle)) = ready_handle() else {
        return;
    };
    let error = io::Error::from_raw_os_error;

    let mut ctx = handle.get_uring().lock();
    assert!(ctx.handle_submit_result(Ok(0)).unwrap());
    for retry in [libc::EBUSY, libc::EINTR] {
        assert!(!ctx.handle_submit_result(Err(error(retry))).unwrap());
    }
    for fail in [libc::EAGAIN, libc::EBADF] {
        let err = ctx.handle_submit_result(Err(error(fail))).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(fail));
    }
}

// Turns the whole driver stack by hand on a paused clock, one tick at a time, and
// checks the state of an operation after each turn. The operation polls a socket,
// so the test decides on which turn it completes.
#[test]
#[cfg(all(feature = "time", feature = "test-util"))]
#[cfg_attr(miri, ignore)]
fn op_state_is_kept_across_time_driver_turns() {
    use crate::runtime::{driver, TimerFlavor};
    use std::io::Write;

    const TICK: Duration = Duration::from_millis(1);

    let (mut driver, handle) = driver::Driver::new(driver::Cfg {
        enable_io: true,
        enable_time: true,
        enable_pause_time: true,
        start_paused: true,
        nevents: 1024,
        nevents_busy: None,
        timer_flavor: TimerFlavor::Traditional,
    })
    .unwrap();
    let io = handle.io();
    if init_uring(io).is_none() {
        return;
    }

    // One turn of the I/O driver, which moves the paused clock by exactly one tick.
    let mut turn = || {
        let before = handle.clock().now();
        driver.park_timeout(&handle, TICK);
        assert_eq!(handle.clock().now() - before, TICK);
    };

    let is_waiting = |index| {
        matches!(
            io.get_uring().lock().ops.get(index),
            Some(Lifecycle::Waiting(_))
        )
    };
    let completed_events = |index| match io.get_uring().lock().ops.get(index) {
        Some(Lifecycle::Completed(cqe)) => Some(cqe.result()),
        _ => None,
    };

    let (reader, mut writer) = UnixStream::pair().unwrap();
    let (waker, wakes) = new_count_waker();

    let entry = opcode::PollAdd::new(types::Fd(reader.as_raw_fd()), libc::POLLIN as _).build();
    // SAFETY: the entry does not reference any buffer, and `reader` outlives it.
    let res = unsafe { io.register_op(entry, waker) };
    let RegisterResult::Submitted(index) = res else {
        panic!("expected the entry to be queued");
    };

    // Registering only queues the entry.
    assert_eq!(io.get_uring().lock().sq().len(), 1);
    assert!(is_waiting(index));

    // The first turn submits it, and the later ones find nothing to complete.
    for _ in 0..5 {
        turn();
        assert!(io.get_uring().lock().sq().is_empty());
        assert!(is_waiting(index));
        assert_eq!(wakes.get(), 0);
    }

    // The socket becomes readable, but the state only changes on the next turn.
    writer.write_all(b"x").unwrap();
    assert!(is_waiting(index));
    assert_eq!(wakes.get(), 0);

    // The completion is stored, wakes the task once, and is kept until it is taken.
    for _ in 0..5 {
        turn();
        let events = completed_events(index).expect("operation did not complete");
        assert_ne!(events & i32::from(libc::POLLIN), 0);
        assert_eq!(wakes.get(), 1);
    }
}
