//! Shared by the native and the Emscripten event loop tests.

use std::time::{Duration, Instant};

use tokio::runtime::Builder;

/// The one event loop test that waits on the real clock: every other timer
/// test pauses it. `park` is whether the target can wait in a park.
pub fn timers_fire_on_the_real_clock(park: bool) {
    const SLEEP: Duration = Duration::from_millis(5);

    let mut el = Builder::new_current_thread()
        .enable_time()
        .build_local_event_loop(Default::default())
        .unwrap();

    // A host that sleeps for `next_sleep` by itself.
    let start = Instant::now();
    let jh = el.spawn_local(async { tokio::time::sleep(SLEEP).await });
    loop {
        el.tick(64);
        if jh.is_finished() {
            break;
        }
        match el.next_sleep() {
            Some(Duration::ZERO) => {}
            Some(timeout) => std::thread::sleep(timeout),
            None => panic!("a pending timer bounds next_sleep"),
        }
    }
    assert!(start.elapsed() >= SLEEP);
    if !park {
        return;
    }

    // A host that waits in `park_and_tick`.
    let start = Instant::now();
    let jh = el.spawn_local(async { tokio::time::sleep(SLEEP).await });
    while !jh.is_finished() {
        el.park_and_tick(None, 64);
    }
    assert!(start.elapsed() >= SLEEP);
}
