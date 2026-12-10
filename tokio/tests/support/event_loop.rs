//! Shared by the native and the Emscripten event loop tests.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::runtime::{Builder, LocalEventLoop};

/// The one event loop test that waits on the real clock: every other timer
/// test pauses it. A timer fires for a host that sleeps for `next_sleep` by
/// itself, and another for a host that waits in `park_and_tick`.
pub fn timers_fire_on_the_real_clock() {
    const SLEEP: Duration = Duration::from_millis(5);

    let mut el = Builder::new_current_thread()
        .enable_time()
        .build_local_event_loop(Default::default())
        .unwrap();
    let fired = Rc::new(Cell::new(false));
    // One timer per host: a host that oversleeps would fire two at once.
    let sleep = |el: &LocalEventLoop| {
        let fired = fired.clone();
        fired.set(false);
        el.spawn_local(async move {
            tokio::time::sleep(SLEEP).await;
            fired.set(true);
        });
        Instant::now()
    };

    let start = sleep(&el);
    loop {
        el.tick(64);
        if fired.get() {
            break;
        }
        match el.next_sleep() {
            Some(Duration::ZERO) => {}
            Some(timeout) => std::thread::sleep(timeout),
            None => panic!("a pending timer bounds next_sleep"),
        }
    }
    assert!(start.elapsed() >= SLEEP);

    let start = sleep(&el);
    while !fired.get() {
        el.park_and_tick(None, 64);
    }
    assert!(start.elapsed() >= SLEEP);
}
