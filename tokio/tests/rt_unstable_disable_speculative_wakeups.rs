#![cfg(all(
    tokio_unstable,
    feature = "full",
    target_has_atomic = "64",
    not(target_os = "wasi"),
    not(miri)
))]

use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};

const WORKERS: usize = 4;
const TASKS: u64 = 200;

fn rt() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .disable_speculative_wakeups()
        .build()
        .unwrap()
}

/// Waits until every worker is parked.
fn wait_until_parked(rt: &Runtime) {
    let metrics = rt.metrics();
    let deadline = Instant::now() + Duration::from_secs(10);
    while (0..WORKERS).any(|w| metrics.worker_park_unpark_count(w) % 2 == 0) {
        assert!(Instant::now() < deadline, "workers did not park");
        std::thread::yield_now();
    }
}

/// Runs one task at a time, and returns how often workers were unparked.
fn unparks_for_single_tasks(rt: &Runtime) -> u64 {
    let unparks = || {
        let metrics = rt.metrics();
        (0..WORKERS)
            .map(|w| metrics.worker_park_unpark_count(w) / 2)
            .sum::<u64>()
    };

    wait_until_parked(rt);
    let before = unparks();
    for _ in 0..TASKS {
        let (tx, rx) = mpsc::channel();
        rt.spawn(async move { tx.send(()).unwrap() });
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        wait_until_parked(rt);
    }
    unparks() - before
}

/// If there is only ever one task, only one worker needs to wake up for it.
#[test]
fn does_not_wake_workers_without_work() {
    // Leave some room for spurious wakeups.
    let unparks = unparks_for_single_tasks(&rt());
    assert!(
        unparks < TASKS * 5 / 4,
        "{TASKS} tasks unparked workers {unparks} times"
    );
}

/// Every task blocks its worker until all of them run, so this only completes if
/// a worker is woken for each of them.
#[test]
fn wakes_a_worker_for_every_queued_task() {
    let rt = rt();

    for round in 0..1_000 {
        let barrier = Arc::new(Barrier::new(WORKERS));
        let (tx, rx) = mpsc::channel();
        let spawn_all = {
            let handle = rt.handle().clone();
            move || {
                for _ in 0..WORKERS {
                    let barrier = barrier.clone();
                    let tx = tx.clone();
                    handle.spawn(async move {
                        barrier.wait();
                        tx.send(()).unwrap();
                    });
                }
            }
        };

        // Schedule from outside of the runtime, and from one of the workers.
        if round % 2 == 0 {
            spawn_all();
        } else {
            rt.spawn(async move { spawn_all() });
        }

        for _ in 0..WORKERS {
            rx.recv_timeout(Duration::from_secs(10))
                .expect("a queued task did not wake a worker");
        }
    }
}
