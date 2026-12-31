#![cfg(all(
    tokio_unstable,
    feature = "full",
    target_has_atomic = "64",
    not(target_os = "wasi"),
    not(miri)
))]

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// If a timer is created outside of the runtime while a worker is searching, it
/// does not wake a worker. If the searching worker then finds a task, it must
/// wake another worker to register the timer.
#[test]
fn wakes_a_worker_for_a_remote_timer() {
    let armed = Arc::new(AtomicBool::new(false));
    let searching = Arc::new(Barrier::new(2));
    let timer_created = Arc::new(Barrier::new(2));

    let rt = {
        let armed = armed.clone();
        let searching = searching.clone();
        let timer_created = timer_created.clone();
        Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .enable_all()
            .enable_alt_timer()
            .disable_speculative_wakeups()
            // This runs when the worker already counts as searching, but did not
            // look for a task yet.
            .on_thread_unpark(move || {
                if armed.swap(false, Ordering::SeqCst) {
                    searching.wait();
                    timer_created.wait();
                }
            })
            .build()
            .unwrap()
    };

    wait_until_parked(&rt);
    armed.store(true, Ordering::SeqCst);

    // Wake a worker for a task that blocks it until the end of the test.
    let (release, blocked) = mpsc::channel::<()>();
    rt.spawn(async move {
        let _ = blocked.recv();
    });

    // The first poll creates the timer.
    searching.wait();
    let mut sleep = {
        let _enter = rt.enter();
        Box::pin(tokio::time::sleep(Duration::from_millis(1)))
    };
    let _ = sleep.as_mut().poll(&mut futures_test::task::noop_context());
    timer_created.wait();

    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        futures::executor::block_on(sleep);
        let _ = done_tx.send(());
    });
    let result = done_rx.recv_timeout(Duration::from_secs(10));

    drop(release);
    result.expect("no worker registered the timer");
}

/// The eager driver handoff wakes nobody if there is a searching worker. If that
/// worker then finds a task, it must wake another worker for the driver.
///
/// 1. An I/O event wakes two tasks on the worker that holds the driver.
/// 2. This worker wakes a second one for one of the tasks, and runs the other.
///    The driver handoff does nothing, because the second worker is searching.
/// 3. The second worker takes the remaining task. Now no task is queued, but a
///    third worker must take over the driver.
///
/// The second worker may also be so fast that the handoff in step 2 wakes the
/// third worker, so this needs more than one round to be a useful test.
#[test]
#[cfg(unix)]
fn wakes_a_worker_for_the_driver() {
    use std::io::Write;
    use std::os::unix::net::UnixStream as StdUnixStream;
    use tokio::net::UnixStream;

    let rt = Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .enable_eager_driver_handoff()
        .disable_speculative_wakeups()
        .build()
        .unwrap();

    let pair = || {
        let (tx, rx) = StdUnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let _enter = rt.enter();
        (tx, Arc::new(UnixStream::from_std(rx).unwrap()))
    };

    for _ in 0..100 {
        let (mut first_tx, first_rx) = pair();
        let (mut second_tx, second_rx) = pair();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (running_tx, running_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let mut release = vec![];

        // Both tasks wait for the same event, and then block their workers.
        for _ in 0..2 {
            let first_rx = first_rx.clone();
            let waiting_tx = waiting_tx.clone();
            let running_tx = running_tx.clone();
            let (release_tx, blocked) = mpsc::channel::<()>();
            release.push(release_tx);
            rt.spawn(async move {
                waiting_tx.send(()).unwrap();
                first_rx.readable().await.unwrap();
                running_tx.send(()).unwrap();
                let _ = blocked.recv();
            });
        }
        rt.spawn(async move {
            waiting_tx.send(()).unwrap();
            second_rx.readable().await.unwrap();
            let _ = done_tx.send(());
        });

        for _ in 0..3 {
            waiting_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        wait_until_parked(&rt);

        first_tx.write_all(b"x").unwrap();
        for _ in 0..2 {
            running_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }

        // The other workers are idle, so one of them must see this event.
        second_tx.write_all(b"x").unwrap();
        let result = done_rx.recv_timeout(Duration::from_secs(10));

        drop(release);
        result.expect("no worker took over the driver");
    }
}
