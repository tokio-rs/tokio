//! Shared by the native and the Emscripten event loop tests.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::runtime::Builder;

/// The one event loop test that waits on the real clock: every other timer
/// test pauses it. A timer fires for a host that sleeps for `next_sleep` by
/// itself, and another for a host that waits in `park`.
pub fn timers_fire_on_the_real_clock() {
    let mut el = Builder::new_current_thread()
        .enable_time()
        .build_local_event_loop(Default::default())
        .unwrap();
    let fired = Rc::new(Cell::new(0));
    for ms in [5, 10] {
        let fired = fired.clone();
        el.spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            fired.set(fired.get() + 1);
        });
    }
    let start = Instant::now();

    loop {
        el.tick(64);
        if fired.get() == 1 {
            break;
        }
        match el.next_sleep() {
            Some(Duration::ZERO) => {}
            Some(timeout) => std::thread::sleep(timeout),
            None => panic!("a pending timer bounds next_sleep"),
        }
    }
    assert!(start.elapsed() >= Duration::from_millis(5));

    while fired.get() < 2 {
        el.park_and_tick(None, 64);
    }
    assert!(start.elapsed() >= Duration::from_millis(10));
}
