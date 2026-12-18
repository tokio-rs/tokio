//! `LocalEventLoop` driven the way an Emscripten host would: ticked from
//! host callbacks, with a host timer armed from `next_sleep`.

#![cfg(all(
    tokio_unstable,
    target_os = "emscripten",
    not(target_feature = "atomics"),
    feature = "rt",
    feature = "time",
    feature = "sync"
))]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use tokio::runtime::event_loop::{LocalEventLoop, Unparker};
use tokio::runtime::Builder;
use tokio::sync::oneshot;

mod support {
    pub mod event_loop;
}

extern "C" {
    /// Emscripten's `ASYNCIFY` build mode; 2 is JSPI.
    fn emscripten_has_asyncify() -> i32;
    fn emscripten_async_call(func: extern "C" fn(*mut c_void), arg: *mut c_void, millis: i32);
    /// Suspends the calling activation under JSPI.
    fn emscripten_sleep(ms: u32);
}

fn jspi_linked() -> bool {
    // SAFETY: an Emscripten libc query with no arguments and no side effects.
    unsafe { emscripten_has_asyncify() == 2 }
}

thread_local! {
    static HOSTED: RefCell<Option<LocalEventLoop>> = const { RefCell::new(None) };
}

/// The host's tick: a plain host callback, with no promising activation.
extern "C" fn host_tick(_: *mut c_void) {
    HOSTED.with(|hosted| {
        let mut hosted = hosted.borrow_mut();
        let Some(el) = hosted.as_mut() else { return };
        loop {
            el.tick(64);
            match el.next_sleep() {
                Some(Duration::ZERO) => {}
                Some(timeout) => return post_tick(timeout),
                None => return,
            }
        }
    })
}

fn post_tick(after: Duration) {
    // SAFETY: schedules `host_tick` on the host loop; it takes no argument.
    unsafe { emscripten_async_call(host_tick, std::ptr::null_mut(), after.as_millis() as i32) }
}

/// Hands the loop to the host and yields to it, suspended without any
/// runtime entered, until a task on it has run.
fn run_hosted(builder: &mut Builder) {
    let el = builder
        .on_work_available(|| post_tick(Duration::ZERO))
        .build_local_event_loop(Default::default())
        .unwrap();
    let done = Rc::new(Cell::new(false));
    let d = done.clone();
    el.spawn_local(async move {
        tokio::task::yield_now().await;
        d.set(true);
    });
    HOSTED.with(|hosted| *hosted.borrow_mut() = Some(el));
    post_tick(Duration::ZERO);

    let start = Instant::now();
    while !done.get() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the hosted loop stalled"
        );
        // SAFETY: an Emscripten API; under JSPI it suspends this activation
        // for a turn of the host loop.
        unsafe { emscripten_sleep(0) };
    }
    HOSTED.with(|hosted| hosted.borrow_mut().take());
}

// A tick begins with a zero-duration turn of the time driver's park, which
// must not suspend: a host callback has nothing to suspend.
#[test]
fn tick_from_host_callback() {
    if !jspi_linked() {
        return;
    }
    run_hosted(Builder::new_current_thread().enable_time());
}

// The same through the I/O driver's zero-timeout `epoll_wait`.
#[cfg(feature = "net")]
#[test]
fn tick_from_host_callback_with_io_driver() {
    if !jspi_linked() {
        return;
    }
    run_hosted(Builder::new_current_thread().enable_all());
}

thread_local! {
    static UNPARKER: RefCell<Option<Unparker>> = const { RefCell::new(None) };
}

extern "C" fn host_unpark(_: *mut c_void) {
    if let Some(unparker) = UNPARKER.with(|unparker| unparker.borrow_mut().take()) {
        unparker.unpark();
    }
}

/// Parks straight after a tick, with an unpark posted to the host loop: a
/// host callback is another activation on the park's own thread.
fn unpark_from_host_callback(builder: &mut Builder) {
    let mut el = builder.build_local_event_loop(Default::default()).unwrap();
    el.tick(64);
    UNPARKER.with(|unparker| *unparker.borrow_mut() = Some(el.unparker()));
    // SAFETY: schedules `host_unpark` on the host loop; it takes no argument.
    unsafe { emscripten_async_call(host_unpark, std::ptr::null_mut(), 0) };

    let start = Instant::now();
    el.park(Some(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_secs(1));
}

// The park is suspended on the parker's promise, which the unpark settles.
#[test]
fn host_callback_unparks_a_park() {
    if !jspi_linked() {
        return;
    }
    unpark_from_host_callback(Builder::new_current_thread().enable_time());
}

// The park is suspended in `epoll_wait`, which the driver's waker ends.
#[cfg(feature = "net")]
#[test]
fn host_callback_unparks_a_park_with_io_driver() {
    if !jspi_linked() {
        return;
    }
    unpark_from_host_callback(Builder::new_current_thread().enable_all());
}

// The reactor is an epoll set, whose descriptor the host listens on.
#[cfg(feature = "net")]
#[test]
fn io_driver_exposes_event_fd() {
    let el = Builder::new_current_thread()
        .enable_all()
        .build_local_event_loop(Default::default())
        .unwrap();
    assert!(el.event_fd().is_some());
}

/// The only test in this file that waits.
#[test]
fn timers_fire_on_the_real_clock() {
    support::event_loop::timers_fire_on_the_real_clock(jspi_linked());
}

// A park's wait is a suspension. Without JSPI it would hold the host loop
// that delivers its events instead.
#[test]
fn park_panics_without_jspi() {
    if jspi_linked() || cfg!(not(panic = "unwind")) {
        return;
    }
    let mut el = Builder::new_current_thread()
        .enable_time()
        .build_local_event_loop(Default::default())
        .unwrap();
    el.spawn_local(async {});
    assert!(catch_unwind(AssertUnwindSafe(|| el.park(Some(Duration::ZERO)))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| el.park_and_tick(None, 64))).is_err());
    assert_eq!(el.tick(64), 1);
}

#[test]
fn wake_while_idle_notifies_the_host() {
    static NOTIFIED: AtomicUsize = AtomicUsize::new(0);
    let mut el = Builder::new_current_thread()
        .enable_time()
        .on_work_available(|| {
            NOTIFIED.fetch_add(1, SeqCst);
        })
        .build_local_event_loop(Default::default())
        .unwrap();
    let (tx, rx) = oneshot::channel::<u32>();
    let got = Rc::new(Cell::new(None));
    let g = got.clone();
    el.spawn_local(async move { g.set(Some(rx.await.unwrap())) });

    el.tick(64);
    assert_eq!(el.next_sleep(), None);
    let before = NOTIFIED.load(SeqCst);
    tx.send(7).unwrap();
    assert_eq!(NOTIFIED.load(SeqCst), before + 1);

    el.tick(64);
    assert_eq!(got.get(), Some(7));
}
