#![warn(rust_2018_idioms)]
#![cfg(all(tokio_unstable, feature = "full"))]
#![cfg(not(miri))] // Too slow on Miri.

use tokio::runtime::{Builder, Runtime};
use tokio::time::{self, Duration, Instant};
use tokio_test::{assert_pending, assert_ready, task};

fn paused(resolution: Option<Duration>) -> Runtime {
    let mut builder = Builder::new_current_thread();
    builder.enable_time().start_paused(true);
    if let Some(resolution) = resolution {
        builder.timer_resolution(resolution);
    }
    builder.build().unwrap()
}

fn real(resolution: Duration) -> Runtime {
    Builder::new_current_thread()
        .enable_all()
        .timer_resolution(resolution)
        .build()
        .unwrap()
}

/// The time a sleep of `requested` takes on a paused clock.
fn paused_sleep(resolution: Option<Duration>, requested: Duration) -> Duration {
    paused(resolution).block_on(async {
        let start = Instant::now();
        time::sleep(requested).await;
        start.elapsed()
    })
}

#[test]
fn default_resolution_is_one_millisecond() {
    let requested = Duration::from_micros(10_250);
    assert_eq!(paused_sleep(None, requested), Duration::from_millis(11));
    assert_eq!(
        paused_sleep(Some(Duration::from_millis(1)), requested),
        Duration::from_millis(11)
    );
}

#[test]
fn deadline_rounds_up_to_the_next_tick() {
    let requested = Duration::from_micros(10_250);
    for (resolution, elapsed) in [
        (Duration::from_micros(100), Duration::from_micros(10_300)),
        (Duration::from_micros(250), Duration::from_micros(10_250)),
        (Duration::from_micros(1), Duration::from_micros(10_250)),
        (Duration::from_millis(5), Duration::from_millis(15)),
    ] {
        assert_eq!(
            paused_sleep(Some(resolution), requested),
            elapsed,
            "{resolution:?}"
        );
    }
}

#[test]
fn sub_tick_deadline_elapses_at_the_next_tick() {
    paused(Some(Duration::from_micros(100))).block_on(async {
        let start = Instant::now();
        let mut sleep = task::spawn(time::sleep_until(start + Duration::from_micros(1_050)));
        assert_pending!(sleep.poll());

        time::advance(Duration::from_micros(1_099)).await;
        assert_pending!(sleep.poll());

        time::advance(Duration::from_micros(1)).await;
        assert!(sleep.is_woken());
        assert_ready!(sleep.poll());
    });
}

#[test]
fn interval_ticks_on_schedule() {
    paused(Some(Duration::from_micros(100))).block_on(async {
        let start = Instant::now();
        let mut interval = time::interval(Duration::from_micros(2_500));
        for i in 0..10 {
            let at = interval.tick().await;
            assert_eq!(at - start, Duration::from_micros(2_500) * i);
            assert_eq!(start.elapsed(), Duration::from_micros(2_500) * i);
        }
    });
}

/// The wheel spans 2^36 ticks, about 19 hours at one microsecond; a timer set
/// further ahead still fires at its deadline.
#[test]
fn timer_beyond_the_wheel_span_fires_on_time() {
    let requested = Duration::from_secs(30 * 3600) + Duration::from_micros(7);
    assert_eq!(
        paused_sleep(Some(Duration::from_micros(1)), requested),
        requested
    );
}

#[test]
fn real_sleep_never_ends_early() {
    for resolution in [Duration::from_micros(100), Duration::from_millis(1)] {
        real(resolution).block_on(async {
            for requested in [Duration::from_micros(1_250), Duration::from_micros(2_050)] {
                for _ in 0..10 {
                    let start = std::time::Instant::now();
                    time::sleep(requested).await;
                    let elapsed = start.elapsed();
                    assert!(
                        elapsed >= requested,
                        "{resolution:?}: {elapsed:?} < {requested:?}"
                    );
                }
            }
        });
    }
}

#[test]
#[should_panic(expected = "timer resolution must be between 1 microsecond and 1 second")]
fn resolution_below_one_microsecond_panics() {
    Builder::new_current_thread().timer_resolution(Duration::from_nanos(999));
}

#[test]
#[should_panic(expected = "timer resolution must be between 1 microsecond and 1 second")]
fn resolution_above_one_second_panics() {
    Builder::new_current_thread().timer_resolution(Duration::from_millis(1_001));
}

#[test]
fn multi_thread_sleep_never_ends_early() {
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .timer_resolution(Duration::from_micros(100))
        .build()
        .unwrap();
    let requested = Duration::from_micros(1_250);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            rt.spawn(async move {
                let start = std::time::Instant::now();
                time::sleep(requested).await;
                start.elapsed()
            })
        })
        .collect();
    for task in tasks {
        let elapsed = rt.block_on(task).unwrap();
        assert!(elapsed >= requested, "{elapsed:?} < {requested:?}");
    }
}

/// The alternative timer keeps the tick: a sleep never ends early, and the
/// first of several fires within a generous bound of its deadline.
#[test]
fn alt_timer_sleep_never_ends_early() {
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .enable_alt_timer()
        .timer_resolution(Duration::from_micros(100))
        .build()
        .unwrap();
    for requested in [Duration::from_micros(1_250), Duration::from_micros(2_050)] {
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                rt.spawn(async move {
                    let start = std::time::Instant::now();
                    time::sleep(requested).await;
                    start.elapsed()
                })
            })
            .collect();
        let mut shortest = Duration::MAX;
        for task in tasks {
            let elapsed = rt.block_on(task).unwrap();
            assert!(elapsed >= requested, "{elapsed:?} < {requested:?}");
            shortest = shortest.min(elapsed);
        }
        // Loose enough for a busy machine and an I/O driver that waits in
        // whole milliseconds; a lost or stalled timer would exceed it.
        assert!(
            shortest < requested + Duration::from_millis(50),
            "{shortest:?} for {requested:?}"
        );
    }
}
