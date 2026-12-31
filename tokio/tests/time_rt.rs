#![warn(rust_2018_idioms)]
#![cfg(feature = "full")]

use tokio::runtime::Runtime;
use tokio::time::*;

use std::sync::mpsc;

fn rt_combinations() -> Vec<Runtime> {
    let mut rts = vec![];

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rts.push(rt);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rts.push(rt);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rts.push(rt);

    #[cfg(tokio_unstable)]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_alt_timer()
            .enable_all()
            .build()
            .unwrap();
        rts.push(rt);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_alt_timer()
            .enable_all()
            .build()
            .unwrap();
        rts.push(rt);
    }

    rts
}

#[cfg(all(feature = "rt-multi-thread", not(target_os = "wasi")))] // Wasi doesn't support threads
#[test]
fn timer_with_threaded_runtime() {
    use tokio::runtime::Runtime;

    {
        let rt = Runtime::new().unwrap();
        let (tx, rx) = mpsc::channel();

        rt.spawn(async move {
            let when = Instant::now() + Duration::from_millis(10);

            sleep_until(when).await;
            assert!(Instant::now() >= when);

            tx.send(()).unwrap();
        });

        rx.recv().unwrap();
    }

    #[cfg(tokio_unstable)]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_alt_timer()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel();

        rt.block_on(async move {
            let when = Instant::now() + Duration::from_millis(10);

            sleep_until(when).await;
            assert!(Instant::now() >= when);

            tx.send(()).unwrap();
        });

        rx.recv().unwrap();
    }
}

#[test]
fn timer_with_current_thread_scheduler() {
    use tokio::runtime::Builder;

    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    let (tx, rx) = mpsc::channel();

    rt.block_on(async move {
        let when = Instant::now() + Duration::from_millis(10);

        sleep_until(when).await;
        assert!(Instant::now() >= when);

        tx.send(()).unwrap();
    });

    rx.recv().unwrap();
}

#[test]
fn starving() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct Starve<T: Future<Output = ()> + Unpin>(T, u64);

    impl<T: Future<Output = ()> + Unpin> Future for Starve<T> {
        type Output = u64;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u64> {
            if Pin::new(&mut self.0).poll(cx).is_ready() {
                return Poll::Ready(self.1);
            }

            self.1 += 1;

            cx.waker().wake_by_ref();

            Poll::Pending
        }
    }

    for rt in rt_combinations() {
        rt.block_on(async {
            let when = Instant::now() + Duration::from_millis(10);
            let starve = Starve(Box::pin(sleep_until(when)), 0);

            starve.await;
            assert!(Instant::now() >= when);
        });
    }
}

#[test]
fn timeout_value() {
    use tokio::sync::oneshot;

    for rt in rt_combinations() {
        rt.block_on(async {
            let (_tx, rx) = oneshot::channel::<()>();

            let now = Instant::now();
            let dur = Duration::from_millis(10);

            let res = timeout(dur, rx).await;
            assert!(res.is_err());
            assert!(Instant::now() >= now + dur);
        });
    }
}

#[test]
#[cfg(feature = "test-util")]
fn tickspace() {
    use futures::task::noop_waker_ref;
    use std::future::Future as _;
    use std::task::Context;
    use std::thread;
    use tokio_test::assert_pending;

    let rt = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
    };

    let rt_past = rt();
    thread::sleep(Duration::from_millis(1));
    let rt = rt();

    let _guard = rt_past.enter();
    let mut sleep = std::pin::pin!(sleep(Duration::from_millis(1)));
    assert_pending!(sleep
        .as_mut()
        .poll(&mut Context::from_waker(noop_waker_ref())));

    let deadline = sleep.deadline();
    rt.block_on(async { sleep.as_mut().reset(deadline + Duration::from_millis(1)) });

    let now = Instant::now();
    rt_past.block_on(sleep);
    assert_eq!(now.elapsed(), Duration::from_millis(2));
}

#[cfg(all(panic = "unwind", not(target_os = "wasi")))]
mod waker_panic {
    use super::*;

    use std::future::Future;
    use std::panic::{catch_unwind, panic_any, AssertUnwindSafe};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    use tokio::net::TcpListener;
    use tokio::runtime::Builder;
    use tokio_test::{assert_pending, assert_ready, assert_ready_err, task};

    struct TimerWaker(&'static str);

    impl Wake for TimerWaker {
        fn wake(self: Arc<Self>) {
            panic_any(self.0);
        }
    }

    fn register_panicking_timer(deadline: Instant, message: &'static str) -> Pin<Box<Sleep>> {
        let mut timer = Box::pin(sleep_until(deadline));
        let waker = Waker::from(Arc::new(TimerWaker(message)));
        assert_pending!(timer.as_mut().poll(&mut Context::from_waker(&waker)));
        timer
    }

    fn assert_timer_panic(result: std::thread::Result<()>) {
        let payload = result.expect_err("timer waker panic should propagate");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"timer waker panicked")
        );
    }

    fn register_timer_batch(deadline: Instant) -> (Pin<Box<Sleep>>, Vec<task::Spawn<Sleep>>) {
        let panicking_timer = register_panicking_timer(deadline, "timer waker panicked");
        let timers = (0..32)
            .map(|_| {
                let mut timer = task::spawn(sleep_until(deadline));
                assert_pending!(timer.poll());
                timer
            })
            .collect();
        (panicking_timer, timers)
    }

    fn runtime_with_panicking_timer_and_listener() -> (Runtime, Pin<Box<Sleep>>, TcpListener) {
        let rt = Builder::new_current_thread().enable_all().build().unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let timer = {
            let _enter = rt.enter();
            register_panicking_timer(
                Instant::now() + Duration::from_secs(60),
                "timer waker panicked",
            )
        };
        (rt, timer, listener)
    }

    #[test]
    fn time_shutdown_waker_panic_still_shuts_down_io_driver() {
        let (rt, _timer, listener) = runtime_with_panicking_timer_and_listener();
        let mut accept = task::spawn(listener.accept());
        assert_pending!(accept.poll());

        assert_timer_panic(catch_unwind(AssertUnwindSafe(|| drop(rt))));
        assert!(accept.is_woken());
        let error = assert_ready_err!(accept.poll());
        assert_eq!(
            error.to_string(),
            "A Tokio 1.x context was found, but it is being shutdown."
        );
    }

    #[test]
    fn time_shutdown_preserves_timer_panic_when_io_waker_also_panics() {
        struct IoWaker(Arc<AtomicBool>);

        impl Wake for IoWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(!std::thread::panicking(), Ordering::Relaxed);
                panic!("I/O waker panicked");
            }
        }

        let (rt, _timer, listener) = runtime_with_panicking_timer_and_listener();
        let mut accept = std::pin::pin!(listener.accept());
        let woken_outside_unwind = Arc::new(AtomicBool::new(false));
        let waker = Waker::from(Arc::new(IoWaker(woken_outside_unwind.clone())));
        assert_pending!(accept.as_mut().poll(&mut Context::from_waker(&waker)));

        assert_timer_panic(catch_unwind(AssertUnwindSafe(|| drop(rt))));
        assert!(woken_outside_unwind.load(Ordering::Relaxed));
    }

    #[test]
    fn time_shutdown_propagates_first_panic_across_wake_list_batches() {
        let rt = Builder::new_current_thread().enable_time().build().unwrap();
        let mut panicking_timers = Vec::new();
        let mut timers = Vec::new();
        {
            let _enter = rt.enter();
            let deadline = Instant::now() + Duration::from_secs(60);
            for index in 0..65 {
                let message = match index {
                    31 => "first batch",
                    63 => "second batch",
                    64 => "last batch",
                    _ => {
                        let mut timer = task::spawn(sleep_until(deadline));
                        assert_pending!(timer.poll());
                        timers.push(timer);
                        continue;
                    }
                };
                panicking_timers.push(register_panicking_timer(deadline, message));
            }
        }

        let payload = catch_unwind(AssertUnwindSafe(|| drop(rt))).unwrap_err();
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"first batch"));
        assert!(timers.iter().all(|timer| timer.is_woken()));
    }

    #[test]
    #[should_panic(expected = "A Tokio 1.x context was found, but it is being shutdown.")]
    fn time_shutdown_waker_panic_still_fires_timers_beyond_wake_list_batch() {
        let rt = Builder::new_current_thread().enable_time().build().unwrap();
        let (_timer, mut timers) = {
            let _enter = rt.enter();
            register_timer_batch(Instant::now() + Duration::from_secs(60))
        };

        assert_timer_panic(catch_unwind(AssertUnwindSafe(|| drop(rt))));
        let last = timers.last_mut().unwrap();
        assert!(last.is_woken());
        let _ = last.poll();
    }

    #[test]
    fn time_process_at_time_waker_panic_fires_later_batch_and_timer() {
        let rt = Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let step = Duration::from_millis(10);
        let (_timer, mut timers, mut later) = {
            let _enter = rt.enter();
            let now = Instant::now();
            let (timer, timers) = register_timer_batch(now + step);
            let mut later = task::spawn(sleep_until(now + step * 2));
            assert_pending!(later.poll());
            (timer, timers, later)
        };

        assert_timer_panic(catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(advance(step))
        })));
        let last = timers.last_mut().unwrap();
        assert!(last.is_woken());
        assert_ready!(last.poll());
        assert!(!later.is_woken());

        rt.block_on(advance(step));
        assert!(later.is_woken());
        assert_ready!(later.poll());
    }
}
