#![warn(rust_2018_idioms)]
#![cfg(any(
    all(feature = "full", not(target_os = "wasi")), // Wasi doesn't support panic recovery
    all(target_os = "emscripten", feature = "rt", feature = "macros", feature = "time")
))]
#![cfg(panic = "unwind")]

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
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

fn check_no_leak(f: impl FnOnce(&tokio::runtime::Runtime)) {
    let marker = Arc::new(());
    let m = marker.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(move || {
            let _ = &m;
        })
        .build()
        .unwrap();
    f(&rt);
    drop(rt);
    assert_eq!(Arc::strong_count(&marker), 1);
}

struct PanickingWaker {
    panic_on_wake: bool,
    panic_on_drop: bool,
    join_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PanickingWaker {
    fn new(panic_on_wake: bool, panic_on_drop: bool) -> Arc<Self> {
        Arc::new(Self {
            panic_on_wake,
            panic_on_drop,
            join_handle: Mutex::new(None),
        })
    }
}

impl Wake for PanickingWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let jh = self.join_handle.lock().unwrap().take();
        drop(jh);
        if self.panic_on_wake {
            panic!("join waker panics on wake");
        }
    }
}

impl Drop for PanickingWaker {
    fn drop(&mut self) {
        if self.panic_on_drop {
            panic!("join waker panics on drop");
        }
    }
}

fn poll_pending(join: &mut tokio::task::JoinHandle<()>, waker: &Arc<PanickingWaker>) {
    let waker = Waker::from(waker.clone());
    assert!(Pin::new(join)
        .poll(&mut Context::from_waker(&waker))
        .is_pending());
}

#[test]
fn join_waker_panics_on_drop_before_completion() {
    check_no_leak(|rt| {
        let mut join = rt.spawn(std::future::pending::<()>());
        poll_pending(&mut join, &PanickingWaker::new(false, true));
        assert!(panic::catch_unwind(AssertUnwindSafe(move || drop(join))).is_err());
    });
}

#[test]
fn join_waker_panics_on_drop_after_completion() {
    check_no_leak(|rt| {
        let mut join = rt.spawn(async {});
        poll_pending(&mut join, &PanickingWaker::new(false, true));
        rt.block_on(tokio::task::yield_now());
        rt.block_on(&mut join).unwrap();
        assert!(panic::catch_unwind(AssertUnwindSafe(move || drop(join))).is_err());
    });
}

#[test]
fn join_waker_panics_on_wake_then_drop() {
    check_no_leak(|rt| {
        let mut join = rt.spawn(async {});
        let abort = join.abort_handle();
        poll_pending(&mut join, &PanickingWaker::new(true, true));
        rt.block_on(tokio::task::yield_now());
        assert!(panic::catch_unwind(AssertUnwindSafe(move || drop(join))).is_err());
        drop(abort);
    });
}

#[test]
fn join_waker_panics_on_drop_during_complete() {
    check_no_leak(|rt| {
        let mut join = rt.spawn(async {});
        let waker = PanickingWaker::new(false, true);
        poll_pending(&mut join, &waker);
        *waker.join_handle.lock().unwrap() = Some(join);
        drop(waker);
        rt.block_on(tokio::task::yield_now());
    });
}

#[test]
fn join_waker_panics_on_wake_and_drops_during_complete() {
    check_no_leak(|rt| {
        let mut join = rt.spawn(async {});
        let abort = join.abort_handle();
        let waker = PanickingWaker::new(true, false);
        let weak = Arc::downgrade(&waker);
        poll_pending(&mut join, &waker);
        *waker.join_handle.lock().unwrap() = Some(join);
        drop(waker);
        rt.block_on(tokio::task::yield_now());
        assert!(weak.upgrade().is_none());
        drop(abort);
    });
}
