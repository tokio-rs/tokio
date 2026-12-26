#![cfg(all(feature = "time", feature = "sync", feature = "io-util"))]

use futures::stream::{self, FusedStream};
use tokio::time::{self, sleep, Duration};
use tokio_stream::StreamExt;
use tokio_test::*;

async fn maybe_sleep(idx: i32) -> i32 {
    if idx % 2 == 0 {
        sleep(ms(200)).await;
    }
    idx
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[tokio::test]
async fn basic_usage() {
    time::pause();

    // Items 2 and 4 time out. If we run the stream until it completes,
    // we end up with the following items:
    //
    // [Ok(1), Err(Elapsed), Ok(2), Ok(3), Err(Elapsed), Ok(4)]

    let stream = stream::iter(1..=4).then(maybe_sleep).timeout(ms(100));
    let mut stream = task::spawn(stream);

    // First item completes immediately
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));

    // Second item is delayed 200ms, times out after 100ms
    assert_pending!(stream.poll_next());

    time::advance(ms(150)).await;
    let v = assert_ready!(stream.poll_next());
    assert!(v.unwrap().is_err());

    assert_pending!(stream.poll_next());

    time::advance(ms(100)).await;
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));

    // Third item is ready immediately
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));

    // Fourth item is delayed 200ms, times out after 100ms
    assert_pending!(stream.poll_next());

    time::advance(ms(60)).await;
    assert_pending!(stream.poll_next()); // nothing ready yet

    time::advance(ms(60)).await;
    let v = assert_ready!(stream.poll_next());
    assert!(v.unwrap().is_err()); // timeout!

    time::advance(ms(120)).await;
    assert_ready_eq!(stream.poll_next(), Some(Ok(4)));

    // Done.
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test]
async fn return_elapsed_errors_only_once() {
    time::pause();

    let stream = stream::iter(1..=3).then(maybe_sleep).timeout(ms(50));
    let mut stream = task::spawn(stream);

    // First item completes immediately
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));

    // Second item is delayed 200ms, times out after 50ms. Only one `Elapsed`
    // error is returned.
    assert_pending!(stream.poll_next());
    //
    time::advance(ms(51)).await;
    let v = assert_ready!(stream.poll_next());
    assert!(v.unwrap().is_err()); // timeout!

    // deadline elapses again, but no error is returned
    time::advance(ms(50)).await;
    assert_pending!(stream.poll_next());

    time::advance(ms(100)).await;
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));

    // Done
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test(start_paused = true)]
async fn repeating_timeout_cancels_tick_at_end_of_stream() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let interval = time::interval_at(time::Instant::now() + ms(100), ms(100));
    let stream =
        tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout_repeating(interval);
    let mut stream = task::spawn(stream);

    assert_pending!(stream.poll_next());

    drop(tx);
    assert_ready_eq!(stream.poll_next(), None);
    assert!(!stream.is_woken());

    sleep(ms(200)).await;
    assert!(!stream.is_woken(), "the old tick woke the completed stream");
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test]
async fn no_timeouts() {
    let stream = stream::iter(vec![1, 3, 5])
        .then(maybe_sleep)
        .timeout(ms(100));

    let mut stream = task::spawn(stream);

    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(5)));
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test]
async fn duration_max_does_not_overflow() {
    let stream = stream::iter([1]).timeout(Duration::MAX);
    let mut stream = task::spawn(stream);

    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));
}

#[tokio::test(start_paused = true)]
async fn cancels_deadline_at_end_of_stream() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100));
    let mut stream = task::spawn(stream);

    assert_pending!(stream.poll_next());

    drop(tx);
    assert_ready_eq!(stream.poll_next(), None);
    assert!(!stream.is_woken());

    sleep(ms(200)).await;
    assert!(!stream.is_woken());
}

#[test]
fn timeout_can_be_created_outside_runtime() {
    let _stream = stream::iter([1, 2]).timeout(ms(100));
}

#[test]
fn timeout_ready_stream_does_not_require_time_driver() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    rt.block_on(async {
        let stream = stream::iter([1, 2, 3]).timeout(ms(100));
        tokio::pin!(stream);

        assert!(!stream.is_terminated());
        assert_eq!(stream.next().await, Some(Ok(1)));
        assert_eq!(stream.next().await, Some(Ok(2)));
        assert_eq!(stream.next().await, Some(Ok(3)));
        assert_eq!(stream.next().await, None);
        assert!(stream.is_terminated());
        assert_eq!(stream.next().await, None);
    });
}

#[tokio::test(start_paused = true)]
async fn timeout_respects_initial_deadline_before_first_poll() {
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100));
    let mut stream = task::spawn(stream);

    time::advance(ms(80)).await;
    assert_pending!(stream.poll_next());

    time::advance(ms(19)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(2)).await;
    assert!(stream.is_woken());
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn timeout_respects_deadline_when_caller_delays_after_ready_item() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100));
    let mut stream = task::spawn(stream);

    tx.send(1).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));

    time::advance(ms(80)).await;
    assert_pending!(stream.poll_next());

    time::advance(ms(19)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(2)).await;
    assert!(stream.is_woken());
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());

    tx.send(2).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));

    time::advance(ms(150)).await;
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
    assert_pending!(stream.poll_next());
}

#[tokio::test(start_paused = true)]
async fn timeout_rearms_after_elapsed_and_ready_burst() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100));
    let mut stream = task::spawn(stream);

    assert_pending!(stream.poll_next());
    time::advance(ms(101)).await;
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
    assert_pending!(stream.poll_next());

    tx.send(1).unwrap();
    tx.send(2).unwrap();
    tx.send(3).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));

    time::advance(ms(60)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(39)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(2)).await;
    assert!(stream.is_woken());
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());

    drop(tx);
    assert_ready_eq!(stream.poll_next(), None);
    time::advance(ms(200)).await;
    assert!(!stream.is_woken());
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test(start_paused = true)]
async fn timeout_armed_ready_item_extends_and_handles_raced_expiry() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100));
    let mut stream = task::spawn(stream);

    assert_pending!(stream.poll_next());

    // Ready at the exact same instant keeps the armed deadline without reset.
    tx.send(0).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(0)));
    assert_pending!(stream.poll_next());

    // Ready before expiry extends the armed deadline and cancels the earlier wakeup.
    time::advance(ms(50)).await;
    tx.send(1).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));

    time::advance(ms(60)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(39)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(2)).await;
    assert!(stream.is_woken());
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());

    // Item arrives after the armed timer already fired before the next poll.
    tx.send(2).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));
    assert_pending!(stream.poll_next());

    time::advance(ms(101)).await;
    assert!(stream.is_woken());
    tx.send(3).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));

    time::advance(ms(60)).await;
    assert!(!stream.is_woken());
    assert_pending!(stream.poll_next());

    time::advance(ms(41)).await;
    assert!(stream.is_woken());
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn timeout_zero_duration() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(Duration::ZERO);
    let mut stream = task::spawn(stream);

    tx.send(1).unwrap();
    tx.send(2).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));

    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
    assert_pending!(stream.poll_next());

    tx.send(3).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(3)));
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
    assert_pending!(stream.poll_next());

    drop(tx);
    assert_ready_eq!(stream.poll_next(), None);
}

#[tokio::test(start_paused = true)]
async fn timeout_duration_max_across_items() {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(Duration::MAX);
    let mut stream = task::spawn(stream);

    tx.send(1).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));
    assert_pending!(stream.poll_next());

    time::advance(Duration::from_secs(86400 * 365 * 29)).await;
    assert_pending!(stream.poll_next());

    tx.send(2).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(2)));
    assert_pending!(stream.poll_next());

    time::advance(Duration::from_secs(86400 * 365 * 31)).await;
    assert!(assert_ready!(stream.poll_next()).unwrap().is_err());
    assert_pending!(stream.poll_next());
}

#[tokio::test(start_paused = true)]
async fn timeout_randomized_state_machine_oracle() {
    const TIMEOUT_MS: u64 = 50;

    let next_u64 = |state: &mut u64| -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state
    };

    for seed in [1u64, 42, 0xdead_beef] {
        let mut rng = seed;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let mut tx = Some(tx);
        let stream =
            tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(TIMEOUT_MS));
        let mut stream = task::spawn(stream);

        let mut now_ms: u64 = 0;
        let mut deadline_ms: u64 = TIMEOUT_MS;
        let mut elapsed_emitted = false;
        let mut queued = std::collections::VecDeque::new();
        let mut closed = false;
        let mut terminated = false;
        let mut next_item: u64 = 0;

        for step in 0..250 {
            if step == 220 && !closed {
                tx.take();
                closed = true;
            }

            let op = next_u64(&mut rng) % 10;

            if op < 3 && !closed {
                let count = (next_u64(&mut rng) % 3) + 1;
                for _ in 0..count {
                    tx.as_ref().unwrap().send(next_item).unwrap();
                    queued.push_back(next_item);
                    next_item += 1;
                }
            } else if op < 7 {
                // Advance time, avoiding landing exactly on the 1ms timer boundary.
                let mut delta = ((next_u64(&mut rng) % 9) * 10) + 5;
                if now_ms + delta == deadline_ms {
                    delta += 2;
                }
                now_ms += delta;
                time::advance(ms(delta)).await;
                if op == 6 {
                    // Occasionally skip polling so multiple time advances or sends
                    // happen before the next poll.
                    continue;
                }
            }

            let actual = stream.poll_next();

            let expected = if terminated {
                std::task::Poll::Ready(None)
            } else if let Some(v) = queued.pop_front() {
                deadline_ms = now_ms + TIMEOUT_MS;
                elapsed_emitted = false;
                std::task::Poll::Ready(Some(Ok(v)))
            } else if closed {
                terminated = true;
                std::task::Poll::Ready(None)
            } else if !elapsed_emitted && now_ms > deadline_ms {
                elapsed_emitted = true;
                std::task::Poll::Ready(Some(Err(())))
            } else {
                std::task::Poll::Pending
            };

            match (actual, expected) {
                (std::task::Poll::Pending, std::task::Poll::Pending) => {}
                (std::task::Poll::Ready(None), std::task::Poll::Ready(None)) => {}
                (std::task::Poll::Ready(Some(Ok(a))), std::task::Poll::Ready(Some(Ok(e)))) => {
                    assert_eq!(a, e, "seed={seed} step={step}")
                }
                (std::task::Poll::Ready(Some(Err(_))), std::task::Poll::Ready(Some(Err(())))) => {}
                (a, e) => panic!("seed={seed} step={step}: actual={a:?} expected={e:?}"),
            }

            assert_eq!(
                stream.enter(|_, s| s.is_terminated()),
                terminated,
                "seed={seed} step={step}"
            );
        }
    }
}

#[cfg(all(not(target_os = "wasi"), panic = "unwind"))]
#[test]
fn timeout_panics_when_pending_after_runtime_shutdown() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
    let mut stream = rt.block_on(async {
        let mut stream =
            task::spawn(tokio_stream::wrappers::UnboundedReceiverStream::new(rx).timeout(ms(100)));
        assert_pending!(stream.poll_next());
        stream
    });

    drop(rt);

    // An immediately ready item still yields even after the runtime shuts down,
    // while the next Pending poll panics.
    tx.send(1).unwrap();
    assert_ready_eq!(stream.poll_next(), Some(Ok(1)));

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = stream.poll_next();
    }));
    assert!(res.is_err());
}
