#![cfg(all(not(target_os = "wasi"), not(target_os = "emscripten")))]

use std::task::Context;

#[cfg(not(loom))]
use futures::task::noop_waker_ref;

use crate::loom::sync::atomic::{AtomicBool, Ordering};
use crate::loom::sync::Arc;
use crate::loom::thread;

use super::TimerEntry;

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    #[cfg(loom)]
    return loom::future::block_on(f);

    #[cfg(not(loom))]
    {
        let rt = crate::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(f)
    }
}

fn model(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    loom::model(f);

    #[cfg(not(loom))]
    f();
}

fn rt(start_paused: bool) -> crate::runtime::Runtime {
    crate::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(start_paused)
        .build()
        .unwrap()
}

/// `advance()` from another thread must wake a driver parked while auto-advance
/// is inhibited. Loom never expires a park timeout, so a missing wake shows up
/// as a deadlock.
#[test]
#[cfg(feature = "test-util")]
fn advance_wakes_parked_driver() {
    use std::time::Duration;

    model(|| {
        let rt = rt(true);
        let clock = rt.handle().inner.driver().clock();
        clock.inhibit_auto_advance();
        // An absolute deadline, so the sleep still completes if the advance
        // lands before it is registered.
        let deadline = clock.now() + Duration::from_millis(10);
        let handle = rt.handle().clone();
        let advancer = thread::spawn(move || {
            handle.block_on(crate::time::advance(Duration::from_millis(10)));
        });
        rt.block_on(async move { crate::time::sleep_until(deadline).await });
        advancer.join().unwrap();
    });
}

/// `resume()` from another thread must wake a driver that is parked without a
/// timeout while auto-advance is inhibited.
#[test]
#[cfg(all(feature = "test-util", not(loom)))]
fn resume_wakes_parked_driver() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (done_tx, done_rx) = mpsc::channel();
    thread::spawn(move || {
        let (parked_tx, parked_rx) = mpsc::channel();
        let rt = crate::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .on_thread_park(move || {
                let _ = parked_tx.send(());
            })
            .build()
            .unwrap();
        let clock = rt.handle().inner.driver().clock();
        clock.inhibit_auto_advance();
        let deadline = clock.now() + Duration::from_millis(10);
        let handle = rt.handle().clone();
        let resumer = thread::spawn(move || {
            parked_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("driver did not park");
            let _enter = handle.enter();
            crate::time::resume();
        });
        rt.block_on(async move { crate::time::sleep_until(deadline).await });
        resumer.join().unwrap();
        done_tx.send(()).unwrap();
    });

    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver did not wake when time was resumed");
}

/// A paused timer held back by a blocking task must not wake the driver
/// repeatedly while the clock cannot advance.
#[test]
#[cfg(all(feature = "test-util", not(loom)))]
fn paused_inhibited_park_does_not_repeat_until_released() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let parks = Arc::new(AtomicUsize::new(0));
    let parked = parks.clone();
    let rt = crate::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .on_thread_park(move || {
            parked.fetch_add(1, Ordering::Relaxed);
        })
        .build()
        .unwrap();

    rt.block_on(async {
        let blocking = crate::task::spawn_blocking(|| {
            std::thread::sleep(Duration::from_millis(50));
        });
        crate::time::sleep(Duration::from_millis(1)).await;
        blocking.await.unwrap();
    });

    let count = parks.load(Ordering::Relaxed);
    assert!(
        count < 10,
        "driver parked {count} times while the paused timer could not advance"
    );
}

/// `pause()` from another thread must wake a driver that is parked on a
/// real-time timeout, so it can auto-advance to the timer. Loom never times
/// out a park, so a missing wake shows up as a deadlock.
#[test]
#[cfg(feature = "test-util")]
fn pause_wakes_parked_driver() {
    use std::time::Duration;

    model(|| {
        // Start paused, then resume. Pausing sets the process-wide
        // `DID_PAUSE_CLOCK` flag, which changes how `Instant::now()` reads the
        // clock. Starting with time running would leave the flag unset until
        // the first execution's `pause()`, so later executions would read the
        // clock differently and loom would reject the model.
        let rt = rt(true);
        let sleep = {
            let _enter = rt.enter();
            crate::time::resume();
            crate::time::sleep(Duration::from_secs(1))
        };
        let handle = rt.handle().clone();
        let pauser = thread::spawn(move || {
            let _enter = handle.enter();
            crate::time::pause();
        });
        rt.block_on(sleep);
        pauser.join().unwrap();
    });
}

#[test]
fn single_timer() {
    model(|| {
        let rt = rt(false);
        let handle = rt.handle();

        let inner = handle.inner.clone();
        let jh = thread::spawn(move || {
            let entry = TimerEntry::new(inner.clone());
            pin!(entry);
            entry.as_mut().init(inner.driver().now() + 1000);

            block_on(std::future::poll_fn(|cx| entry.as_mut().poll_elapsed(cx))).unwrap();
        });

        thread::yield_now();

        let time = handle.inner.driver().time();
        let clock = handle.inner.driver().clock();

        // advance 2s
        time.process_at_time(time.time_source().now(clock) + 2_000_000_000);

        jh.join().unwrap();
    })
}

#[test]
fn drop_timer() {
    model(|| {
        let rt = rt(false);
        let handle = rt.handle();

        let inner = handle.inner.clone();
        let jh = thread::spawn(move || {
            let entry = TimerEntry::new(inner.clone());
            pin!(entry);
            entry.as_mut().init(inner.driver().now() + 1000);

            let _ = entry
                .as_mut()
                .poll_elapsed(&mut Context::from_waker(futures::task::noop_waker_ref()));
            let _ = entry
                .as_mut()
                .poll_elapsed(&mut Context::from_waker(futures::task::noop_waker_ref()));
        });

        thread::yield_now();

        let time = handle.inner.driver().time();
        let clock = handle.inner.driver().clock();

        // advance 2s in the future.
        time.process_at_time(time.time_source().now(clock) + 2_000_000_000);

        jh.join().unwrap();
    })
}

#[test]
fn change_waker() {
    model(|| {
        let rt = rt(false);
        let handle = rt.handle();

        let inner = handle.inner.clone();
        let jh = thread::spawn(move || {
            let entry = TimerEntry::new(inner.clone());
            pin!(entry);
            entry.as_mut().init(inner.driver().now() + 1000);

            let _ = entry
                .as_mut()
                .poll_elapsed(&mut Context::from_waker(futures::task::noop_waker_ref()));

            block_on(std::future::poll_fn(|cx| entry.as_mut().poll_elapsed(cx))).unwrap();
        });

        thread::yield_now();

        let time = handle.inner.driver().time();
        let clock = handle.inner.driver().clock();

        // advance 2s
        time.process_at_time(time.time_source().now(clock) + 2_000_000_000);

        jh.join().unwrap();
    })
}

#[test]
fn reset_future() {
    model(|| {
        let finished_early = Arc::new(AtomicBool::new(false));

        let rt = rt(false);
        let handle = rt.handle();

        let inner = handle.clone().inner;
        let finished_early_ = finished_early.clone();
        let start = handle.inner.driver().now();

        let jh = thread::spawn(move || {
            let entry = TimerEntry::new(inner.clone());
            pin!(entry);
            entry.as_mut().init(start + 1000);

            let _ = entry
                .as_mut()
                .poll_elapsed(&mut Context::from_waker(futures::task::noop_waker_ref()));

            entry.as_mut().reset(start + 2000);

            // shouldn't complete before 2s
            block_on(std::future::poll_fn(|cx| entry.as_mut().poll_elapsed(cx))).unwrap();

            finished_early_.store(true, Ordering::Relaxed);
        });

        thread::yield_now();

        let handle = handle.inner.driver().time();

        handle.process_at_time(start + 1500);

        assert!(!finished_early.load(Ordering::Relaxed));

        handle.process_at_time(start + 2500);

        jh.join().unwrap();

        assert!(finished_early.load(Ordering::Relaxed));
    })
}

#[test]
fn interval_poll_tick_races_with_fire() {
    model(|| {
        let rt = rt(false);
        let handle = rt.handle().clone();

        let jh = thread::spawn(move || {
            let _guard = handle.enter();
            let mut interval = crate::time::interval_at(
                crate::time::Instant::now() + crate::time::Duration::from_secs(1),
                crate::time::Duration::from_secs(1),
            );
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let _ = interval.poll_tick(&mut cx);
            let _ = interval.poll_tick(&mut cx);
        });

        let time = rt.handle().inner.driver().time();
        let clock = rt.handle().inner.driver().clock();
        time.process_at_time(time.time_source().now(clock) + 2_000_000_000);

        jh.join().unwrap();
    })
}

#[cfg(not(loom))]
fn normal_or_miri<T>(normal: T, miri: T) -> T {
    if cfg!(miri) {
        miri
    } else {
        normal
    }
}

#[test]
#[cfg(not(loom))]
fn poll_process_levels() {
    let rt = rt(true);
    let handle = rt.handle();

    let mut entries = vec![];

    for i in 0..normal_or_miri(1024, 64) {
        let mut entry = Box::pin(TimerEntry::new(handle.inner.clone()));
        entry.as_mut().init(handle.inner.driver().now() + i);

        let _ = entry
            .as_mut()
            .poll_elapsed(&mut Context::from_waker(noop_waker_ref()));

        entries.push(entry);
    }

    for t in 1..normal_or_miri(1024, 64) {
        handle.inner.driver().time().process_at_time(t as u64);

        for (deadline, future) in entries.iter_mut().enumerate() {
            let mut context = Context::from_waker(noop_waker_ref());
            if deadline <= t {
                assert!(future.as_mut().poll_elapsed(&mut context).is_ready());
            } else {
                assert!(future.as_mut().poll_elapsed(&mut context).is_pending());
            }
        }
    }
}

#[test]
#[cfg(not(loom))]
fn poll_process_levels_targeted() {
    let mut context = Context::from_waker(noop_waker_ref());

    let rt = rt(true);
    let handle = rt.handle();

    let e1 = TimerEntry::new(handle.inner.clone());
    pin!(e1);
    e1.as_mut().init(handle.inner.driver().now() + 193);

    let handle = handle.inner.driver().time();

    handle.process_at_time(62);
    assert!(e1.as_mut().poll_elapsed(&mut context).is_pending());
    handle.process_at_time(192);
    handle.process_at_time(192);
}

#[test]
#[cfg(not(loom))]
fn instant_to_tick_max() {
    use crate::runtime::time::entry::MAX_SAFE_MILLIS_DURATION;

    let rt = rt(true);
    let handle = rt.handle().inner.driver().time();

    let start_time = handle.time_source.start_time();
    let long_future = start_time + std::time::Duration::from_millis(MAX_SAFE_MILLIS_DURATION + 1);

    assert!(handle.time_source.instant_to_tick(long_future) <= MAX_SAFE_MILLIS_DURATION);
}
