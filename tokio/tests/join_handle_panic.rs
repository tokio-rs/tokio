#![warn(rust_2018_idioms)]
#![cfg(any(
    all(feature = "full", not(target_os = "wasi")), // Wasi doesn't support panic recovery
    all(target_os = "emscripten", feature = "rt", feature = "macros", feature = "time")
))]
#![cfg(panic = "unwind")]

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, RawWaker, RawWakerVTable, Wake, Waker};

struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        panic!("I told you so");
    }
}

#[tokio::test]
async fn test_panics_do_not_propagate_when_dropping_join_handle() {
    let join_handle = tokio::spawn(async move { PanicsOnDrop });

    // only drop the JoinHandle when the task has completed
    // (which is difficult to synchronize precisely)
    tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    drop(join_handle);
}

struct PanicsOnDropWaker;

impl Wake for PanicsOnDropWaker {
    fn wake(self: Arc<Self>) {}
}

impl Drop for PanicsOnDropWaker {
    fn drop(&mut self) {
        panic!("replaced join waker panics on drop");
    }
}

struct NoopWaker;

impl Wake for NoopWaker {
    fn wake(self: Arc<Self>) {}
}

fn panicking_clone_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        panic!("join waker panics on clone");
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

fn poll_replace_panics(first: Waker, second: Waker) {
    let mut join = tokio::spawn(std::future::pending::<()>());
    assert!(Pin::new(&mut join)
        .poll(&mut Context::from_waker(&first))
        .is_pending());
    drop(first);

    assert!(panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = Pin::new(&mut join).poll(&mut Context::from_waker(&second));
    }))
    .is_err());
    drop(second);
    drop(join);
}

#[tokio::test]
async fn join_waker_replace_panics_on_drop() {
    let tracker = Arc::new(NoopWaker);
    let weak = Arc::downgrade(&tracker);
    poll_replace_panics(
        Waker::from(Arc::new(PanicsOnDropWaker)),
        Waker::from(tracker),
    );
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn join_waker_replace_panics_on_clone() {
    let tracker = Arc::new(NoopWaker);
    let weak = Arc::downgrade(&tracker);
    poll_replace_panics(Waker::from(tracker), panicking_clone_waker());
    assert!(weak.upgrade().is_none());
}
