#![warn(rust_2018_idioms)]
#![cfg(all(feature = "full", not(target_os = "wasi")))]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime;
use tokio::sync::oneshot;
use tokio_test::{assert_err, assert_ok, assert_pending};

use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, Poll, Waker};

macro_rules! cfg_metrics {
    ($($t:tt)*) => {
        #[cfg(all(tokio_unstable, target_has_atomic = "64"))]
        {
            $( $t )*
        }
    }
}

#[test]
fn single_thread() {
    // No panic when starting a runtime w/ a single thread
    let _ = runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(1)
        .build()
        .unwrap();
}

#[test]
#[cfg(not(target_family = "wasm"))]
#[cfg_attr(miri, ignore)]
fn build_returns_error_if_worker_thread_cannot_be_spawned() {
    let spawn_result = std::thread::Builder::new()
        .stack_size(usize::MAX)
        .spawn(|| ());
    assert!(spawn_result.is_err());

    let tracker = Arc::new(());
    let mut builder = runtime::Builder::new_multi_thread();
    builder
        .worker_threads(4)
        .thread_stack_size(usize::MAX)
        .on_thread_start({
            let tracker = tracker.clone();
            move || {
                let _tracker = tracker.clone();
            }
        });
    assert!(builder.build().is_err());
    drop(builder);
    assert_eq!(Arc::strong_count(&tracker), 1);
}

#[test]
#[cfg_attr(miri, ignore)] // Too slow on miri.
fn many_oneshot_futures() {
    // used for notifying the main thread
    const NUM: usize = 1_000;

    for _ in 0..5 {
        let (tx, rx) = mpsc::channel();

        let rt = rt();
        let cnt = Arc::new(AtomicUsize::new(0));

        for _ in 0..NUM {
            let cnt = cnt.clone();
            let tx = tx.clone();

            rt.spawn(async move {
                let num = cnt.fetch_add(1, Relaxed) + 1;

                if num == NUM {
                    tx.send(()).unwrap();
                }
            });
        }

        rx.recv().unwrap();

        // Wait for the pool to shutdown
        drop(rt);
    }
}

#[test]
fn spawn_two() {
    let rt = rt();

    let out = rt.block_on(async {
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            tokio::spawn(async move {
                tx.send("ZOMG").unwrap();
            });
        });

        assert_ok!(rx.await)
    });

    assert_eq!(out, "ZOMG");

    cfg_metrics! {
        let metrics = rt.metrics();
        drop(rt);
        assert_eq!(1, metrics.remote_schedule_count());

        let mut local = 0;
        for i in 0..metrics.num_workers() {
            local += metrics.worker_local_schedule_count(i);
        }

        assert_eq!(1, local);
    }
}

#[test]
#[cfg_attr(miri, ignore)] // Too slow on miri
fn many_multishot_futures() {
    const CHAIN: usize = 200;
    const CYCLES: usize = 5;
    const TRACKS: usize = 50;

    for _ in 0..50 {
        let rt = rt();
        let mut start_txs = Vec::with_capacity(TRACKS);
        let mut final_rxs = Vec::with_capacity(TRACKS);

        for _ in 0..TRACKS {
            let (start_tx, mut chain_rx) = tokio::sync::mpsc::channel(10);

            for _ in 0..CHAIN {
                let (next_tx, next_rx) = tokio::sync::mpsc::channel(10);

                // Forward all the messages
                rt.spawn(async move {
                    while let Some(v) = chain_rx.recv().await {
                        next_tx.send(v).await.unwrap();
                    }
                });

                chain_rx = next_rx;
            }

            // This final task cycles if needed
            let (final_tx, final_rx) = tokio::sync::mpsc::channel(10);
            let cycle_tx = start_tx.clone();
            let mut rem = CYCLES;

            rt.spawn(async move {
                for _ in 0..CYCLES {
                    let msg = chain_rx.recv().await.unwrap();

                    rem -= 1;

                    if rem == 0 {
                        final_tx.send(msg).await.unwrap();
                    } else {
                        cycle_tx.send(msg).await.unwrap();
                    }
                }
            });

            start_txs.push(start_tx);
            final_rxs.push(final_rx);
        }

        {
            rt.block_on(async move {
                for start_tx in start_txs {
                    start_tx.send("ping").await.unwrap();
                }

                for mut final_rx in final_rxs {
                    final_rx.recv().await.unwrap();
                }
            });
        }
    }
}

#[test]
fn lifo_slot_budget() {
    async fn my_fn() {
        spawn_another();
    }

    fn spawn_another() {
        tokio::spawn(my_fn());
    }

    let rt = runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(1)
        .build()
        .unwrap();

    let (send, recv) = oneshot::channel();

    rt.spawn(async move {
        tokio::spawn(my_fn());
        let _ = send.send(());
    });

    let _ = rt.block_on(recv);
}

#[test]
fn spawn_shutdown() {
    let rt = rt();
    let (tx, rx) = mpsc::channel();

    rt.block_on(async {
        tokio::spawn(client_server(tx.clone()));
    });

    // Use spawner
    rt.spawn(client_server(tx));

    assert_ok!(rx.recv());
    assert_ok!(rx.recv());

    drop(rt);
    assert_err!(rx.try_recv());
}

async fn client_server(tx: mpsc::Sender<()>) {
    let server = assert_ok!(TcpListener::bind("127.0.0.1:0").await);

    // Get the assigned address
    let addr = assert_ok!(server.local_addr());

    // Spawn the server
    tokio::spawn(async move {
        // Accept a socket
        let (mut socket, _) = server.accept().await.unwrap();

        // Write some data
        socket.write_all(b"hello").await.unwrap();
    });

    let mut client = TcpStream::connect(&addr).await.unwrap();

    let mut buf = vec![];
    client.read_to_end(&mut buf).await.unwrap();

    assert_eq!(buf, b"hello");
    tx.send(()).unwrap();
}

#[test]
#[cfg_attr(miri, ignore)] // Too slow on miri
fn drop_threadpool_drops_futures() {
    for _ in 0..1_000 {
        let num_inc = Arc::new(AtomicUsize::new(0));
        let num_dec = Arc::new(AtomicUsize::new(0));
        let num_drop = Arc::new(AtomicUsize::new(0));

        struct Never(Arc<AtomicUsize>);

        impl Future for Never {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
                Poll::Pending
            }
        }

        impl Drop for Never {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }

        let a = num_inc.clone();
        let b = num_dec.clone();

        let rt = runtime::Builder::new_multi_thread()
            .enable_all()
            .on_thread_start(move || {
                a.fetch_add(1, Relaxed);
            })
            .on_thread_stop(move || {
                b.fetch_add(1, Relaxed);
            })
            .build()
            .unwrap();

        rt.spawn(Never(num_drop.clone()));

        // Wait for the pool to shutdown
        drop(rt);

        // Assert that only a single thread was spawned.
        let a = num_inc.load(Relaxed);
        assert!(a >= 1);

        // Assert that all threads shutdown
        let b = num_dec.load(Relaxed);
        assert_eq!(a, b);

        // Assert that the future was dropped
        let c = num_drop.load(Relaxed);
        assert_eq!(c, 1);
    }
}

#[test]
fn start_stop_callbacks_called() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let after_start = Arc::new(AtomicUsize::new(0));
    let before_stop = Arc::new(AtomicUsize::new(0));

    let after_inner = after_start.clone();
    let before_inner = before_stop.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(move || {
            after_inner.clone().fetch_add(1, Ordering::Relaxed);
        })
        .on_thread_stop(move || {
            before_inner.clone().fetch_add(1, Ordering::Relaxed);
        })
        .build()
        .unwrap();

    let (tx, rx) = oneshot::channel();

    rt.spawn(async move {
        assert_ok!(tx.send(()));
    });

    assert_ok!(rt.block_on(rx));

    drop(rt);

    assert!(after_start.load(Ordering::Relaxed) > 0);
    assert!(before_stop.load(Ordering::Relaxed) > 0);
}

#[test]
#[cfg_attr(miri, ignore)] // Too slow on miri
fn blocking() {
    // used for notifying the main thread
    const NUM: usize = 1_000;

    for _ in 0..10 {
        let (tx, rx) = mpsc::channel();

        let rt = rt();
        let cnt = Arc::new(AtomicUsize::new(0));

        // there are four workers in the pool
        // so, if we run 4 blocking tasks, we know that handoff must have happened
        let block = Arc::new(std::sync::Barrier::new(5));
        for _ in 0..4 {
            let block = block.clone();
            rt.spawn(async move {
                tokio::task::block_in_place(move || {
                    block.wait();
                    block.wait();
                })
            });
        }
        block.wait();

        for _ in 0..NUM {
            let cnt = cnt.clone();
            let tx = tx.clone();

            rt.spawn(async move {
                let num = cnt.fetch_add(1, Relaxed) + 1;

                if num == NUM {
                    tx.send(()).unwrap();
                }
            });
        }

        rx.recv().unwrap();

        // Wait for the pool to shutdown
        block.wait();
    }
}

#[test]
fn multi_threadpool() {
    use tokio::sync::oneshot;

    let rt1 = rt();
    let rt2 = rt();

    let (tx, rx) = oneshot::channel();
    let (done_tx, done_rx) = mpsc::channel();

    rt2.spawn(async move {
        rx.await.unwrap();
        done_tx.send(()).unwrap();
    });

    rt1.spawn(async move {
        tx.send(()).unwrap();
    });

    done_rx.recv().unwrap();
}

// When `block_in_place` returns, it attempts to reclaim the yielded runtime
// worker. In this case, the remainder of the task is on the runtime worker and
// must take part in the cooperative task budgeting system.
//
// The test ensures that, when this happens, attempting to consume from a
// channel yields occasionally even if there are values ready to receive.
#[test]
fn coop_and_block_in_place() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        // Setting max threads to 1 prevents another thread from claiming the
        // runtime worker yielded as part of `block_in_place` and guarantees the
        // same thread will reclaim the worker at the end of the
        // `block_in_place` call.
        .max_blocking_threads(1)
        .build()
        .unwrap();

    rt.block_on(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);

        // Fill the channel
        for _ in 0..1024 {
            tx.send(()).await.unwrap();
        }

        drop(tx);

        tokio::spawn(async move {
            // Block in place without doing anything
            tokio::task::block_in_place(|| {});

            // Receive all the values, this should trigger a `Pending` as the
            // coop limit will be reached.
            poll_fn(|cx| {
                while let Poll::Ready(v) = {
                    tokio::pin! {
                        let fut = rx.recv();
                    }

                    Pin::new(&mut fut).poll(cx)
                } {
                    if v.is_none() {
                        panic!("did not yield");
                    }
                }

                Poll::Ready(())
            })
            .await
        })
        .await
        .unwrap();
    });
}

#[test]
fn yield_after_block_in_place() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    rt.block_on(async {
        tokio::spawn(async move {
            // Block in place then enter a new runtime
            tokio::task::block_in_place(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();

                rt.block_on(async {});
            });

            // Yield, then complete
            tokio::task::yield_now().await;
        })
        .await
        .unwrap()
    });
}

// Testing this does not panic
#[test]
fn max_blocking_threads() {
    let _rt = tokio::runtime::Builder::new_multi_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
}

#[test]
#[should_panic]
fn max_blocking_threads_set_to_zero() {
    let _rt = tokio::runtime::Builder::new_multi_thread()
        .max_blocking_threads(0)
        .build()
        .unwrap();
}

/// Regression test for #6445.
///
/// After #6445, setting `global_queue_interval` to 1 is now technically valid.
/// This test confirms that there is no regression in `multi_thread_runtime`
/// when global_queue_interval is set to 1.
#[test]
fn global_queue_interval_set_to_one() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .global_queue_interval(1)
        .build()
        .unwrap();

    // Perform a simple work.
    let cnt = Arc::new(AtomicUsize::new(0));
    rt.block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..10 {
            let cnt = cnt.clone();
            set.spawn(async move { cnt.fetch_add(1, Ordering::Relaxed) });
        }

        while let Some(res) = set.join_next().await {
            res.unwrap();
        }
    });
    assert_eq!(cnt.load(Relaxed), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hang_on_shutdown() {
    let (sync_tx, sync_rx) = std::sync::mpsc::channel::<()>();
    tokio::spawn(async move {
        tokio::task::block_in_place(|| sync_rx.recv().ok());
    });

    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        drop(sync_tx);
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
}

/// Demonstrates tokio-rs/tokio#3869
#[test]
fn wake_during_shutdown() {
    struct Shared {
        waker: Option<Waker>,
    }

    struct MyFuture {
        shared: Arc<Mutex<Shared>>,
        put_waker: bool,
    }

    impl MyFuture {
        fn new() -> (Self, Self) {
            let shared = Arc::new(Mutex::new(Shared { waker: None }));
            let f1 = MyFuture {
                shared: shared.clone(),
                put_waker: true,
            };
            let f2 = MyFuture {
                shared,
                put_waker: false,
            };
            (f1, f2)
        }
    }

    impl Future for MyFuture {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let me = Pin::into_inner(self);
            let mut lock = me.shared.lock().unwrap();
            if me.put_waker {
                lock.waker = Some(cx.waker().clone());
            }
            Poll::Pending
        }
    }

    impl Drop for MyFuture {
        fn drop(&mut self) {
            let mut lock = self.shared.lock().unwrap();
            if !self.put_waker {
                lock.waker.take().unwrap().wake();
            }
            drop(lock);
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();

    let (f1, f2) = MyFuture::new();

    rt.spawn(f1);
    rt.spawn(f2);

    rt.block_on(async { tokio::time::sleep(tokio::time::Duration::from_millis(20)).await });
}

#[should_panic]
#[tokio::test]
async fn test_block_in_place1() {
    tokio::task::block_in_place(|| {});
}

#[tokio::test(flavor = "multi_thread")]
async fn test_block_in_place2() {
    tokio::task::block_in_place(|| {});
}

#[should_panic]
#[tokio::main(flavor = "current_thread")]
#[test]
async fn test_block_in_place3() {
    tokio::task::block_in_place(|| {});
}

#[tokio::main]
#[test]
async fn test_block_in_place4() {
    tokio::task::block_in_place(|| {});
}

// Repro for tokio-rs/tokio#5239
#[test]
fn test_nested_block_in_place_with_block_on_between() {
    let rt = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        // Needs to be more than 0
        .max_blocking_threads(1)
        .build()
        .unwrap();

    // Triggered by a race condition, so run a few times to make sure it is OK.
    for _ in 0..100 {
        let h = rt.handle().clone();

        rt.block_on(async move {
            tokio::spawn(async move {
                tokio::task::block_in_place(|| {
                    h.block_on(async {
                        tokio::task::block_in_place(|| {});
                    });
                })
            })
            .await
            .unwrap()
        });
    }
}

#[test]
fn yield_now_in_block_in_place() {
    let rt = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    rt.block_on(async {
        tokio::spawn(async {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(tokio::task::yield_now());
            })
        })
        .await
        .unwrap()
    })
}

#[test]
fn mutex_in_block_in_place() {
    const BUDGET: usize = 128;

    let rt = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    rt.block_on(async {
        let lock = tokio::sync::Mutex::new(0);

        tokio::spawn(async move {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async move {
                    for i in 0..(BUDGET + 1) {
                        let mut guard = lock.lock().await;
                        *guard = i;
                    }
                });
            })
        })
        .await
        .unwrap();
    })
}

#[test]
/// Deferred tasks should be woken before starting the [`tokio::task::block_in_place`]
// https://github.com/tokio-rs/tokio/issues/7877
fn wake_deferred_tasks_before_block_in_place() {
    let (tx1, rx1) = oneshot::channel::<()>();
    let (tx2, rx2) = oneshot::channel::<()>();

    let deferred_task = tokio_test::task::spawn(tokio::task::yield_now());
    let deferred_task = Arc::new(Mutex::new(deferred_task));

    let rt = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    let jh = {
        let deferred_task = Arc::clone(&deferred_task);
        rt.spawn(async move {
            {
                let mut lock = deferred_task.lock().unwrap();
                assert_pending!(lock.poll());
            }
            tokio::task::block_in_place(|| {
                // signal that the `block_in_place` has started
                tx2.send(()).unwrap();
                // wait for the shutdown signal
                rx1.blocking_recv().unwrap();
            });
        })
    };

    // wait for the `block_in_place` to start
    rx2.blocking_recv().unwrap();

    // check that the deferred task was woken before the `block_in_place` ends
    let is_woken = {
        let lock = deferred_task.lock().unwrap();
        lock.is_woken()
    };

    // signal the `block_in_place` to shutdown
    tx1.send(()).unwrap();

    rt.block_on(jh).unwrap();

    assert!(is_woken);
}

// Tests for `block_in_place` when the blocking pool is at `max_blocking_threads`.
// https://github.com/tokio-rs/tokio/issues/8962
#[cfg(not(target_family = "wasm"))]
mod block_in_place_full_pool {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::runtime::{Handle, Runtime};
    use tokio::sync::Barrier;
    use tokio::task::{block_in_place, spawn_blocking};

    const WORKERS: usize = 2;
    const TASKS: usize = 8;

    fn builder() -> runtime::Builder {
        let mut builder = runtime::Builder::new_multi_thread();
        builder
            .worker_threads(WORKERS)
            .max_blocking_threads(1)
            .enable_all();
        builder
    }

    /// Runs `f` on its own thread, so that a deadlock fails the test instead of
    /// hanging it.
    fn with_timeout(f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        if let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(30)) {
            panic!("deadlocked");
        }
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    /// Spawns tasks that all have to be inside `block_in_place` at the same
    /// time to make progress.
    fn meet_in_block_in_place(rt: &Runtime) {
        let barrier = Arc::new(Barrier::new(TASKS));
        let tasks: Vec<_> = (0..TASKS)
            .map(|_| {
                let barrier = barrier.clone();
                rt.spawn(async move {
                    block_in_place(|| {
                        Handle::current().block_on(barrier.wait());
                    });
                })
            })
            .collect();

        rt.block_on(async {
            for task in tasks {
                task.await.unwrap();
            }
        });
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn worker_is_replaced() {
        with_timeout(|| meet_in_block_in_place(&builder().build().unwrap()));
    }

    // The worker has to run even if the blocking tasks never finish, and even
    // if other blocking tasks were queued before it.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn worker_is_replaced_with_queued_blocking_tasks() {
        with_timeout(|| {
            let rt = builder().build().unwrap();
            let (tx, rx) = mpsc::channel::<()>();

            let busy = rt.spawn_blocking(move || {
                let _ = rx.recv();
            });
            let queued: Vec<_> = (0..TASKS).map(|_| rt.spawn_blocking(|| {})).collect();

            meet_in_block_in_place(&rt);

            assert!(!busy.is_finished());
            drop(tx);
            rt.block_on(async {
                busy.await.unwrap();
                for task in queued {
                    task.await.unwrap();
                }
            });
        });
    }

    // A blocking task that was queued while the pool was full still runs when
    // the only threads left to run it come back from `block_in_place`.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn blocking_task_awaited_in_block_in_place() {
        with_timeout(|| {
            let rt = builder().build().unwrap();
            let barrier = Arc::new(Barrier::new(TASKS));
            let tasks: Vec<_> = (0..TASKS)
                .map(|_| {
                    let barrier = barrier.clone();
                    rt.spawn(async move {
                        for _ in 0..50 {
                            block_in_place(|| {
                                Handle::current().block_on(async {
                                    barrier.wait().await;
                                    spawn_blocking(|| {}).await.unwrap();
                                });
                            });
                        }
                    })
                })
                .collect();

            rt.block_on(async {
                for task in tasks {
                    task.await.unwrap();
                }
            });
        });
    }

    /// Counts the threads that the runtime started and stopped.
    #[derive(Clone, Default)]
    struct ThreadCount {
        started: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
    }

    impl ThreadCount {
        fn build(&self, builder: &mut runtime::Builder) -> Runtime {
            let ThreadCount { started, stopped } = self.clone();
            builder
                .on_thread_start(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                })
                .on_thread_stop(move || {
                    stopped.fetch_add(1, Ordering::SeqCst);
                })
                .build()
                .unwrap()
        }

        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn live(&self) -> usize {
            // In this order, or a thread that starts and stops in between makes
            // this underflow.
            let stopped = self.stopped.load(Ordering::SeqCst);
            self.started() - stopped
        }
    }

    // The extra threads are reused by later calls, never run more blocking
    // tasks than allowed, and are joined on shutdown.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn extra_threads_are_reused() {
        with_timeout(|| {
            let threads = ThreadCount::default();
            let rt = threads.build(builder().thread_keep_alive(Duration::from_secs(3600)));

            meet_in_block_in_place(&rt);
            assert!(threads.started() >= TASKS);

            let running = Arc::new(AtomicUsize::new(0));
            let tasks: Vec<_> = (0..TASKS)
                .map(|_| {
                    let running = running.clone();
                    rt.spawn_blocking(move || {
                        assert_eq!(0, running.fetch_add(1, Ordering::SeqCst));
                        std::thread::sleep(Duration::from_millis(5));
                        running.fetch_sub(1, Ordering::SeqCst);
                    })
                })
                .collect();
            rt.block_on(async {
                for task in tasks {
                    task.await.unwrap();
                }
            });

            let (tx, rx) = mpsc::channel::<()>();
            let busy = rt.spawn_blocking(move || {
                let _ = rx.recv();
            });
            rt.block_on(rt.spawn(async {
                for _ in 0..1000 {
                    block_in_place(|| {});
                    tokio::task::yield_now().await;
                }
            }))
            .unwrap();
            drop(tx);
            rt.block_on(busy).unwrap();
            assert!(threads.started() < 100, "{} threads", threads.started());

            drop(rt);
            assert_eq!(0, threads.live());
        });
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn extra_threads_exit_when_idle() {
        with_timeout(|| {
            let threads = ThreadCount::default();
            let rt = threads.build(builder().thread_keep_alive(Duration::from_millis(10)));

            meet_in_block_in_place(&rt);
            assert!(threads.started() >= TASKS);

            while threads.live() > WORKERS {
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(rt);
            assert_eq!(0, threads.live());
        });
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn shutdown_with_extra_threads() {
        with_timeout(|| {
            let rt = builder().build().unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let release = Arc::new(Mutex::new(()));
            let guard = release.lock().unwrap();

            for _ in 0..TASKS {
                let entered_tx = entered_tx.clone();
                let release = release.clone();
                rt.spawn(async move {
                    block_in_place(|| {
                        entered_tx.send(()).unwrap();
                        drop(release.lock().unwrap());
                    });
                });
            }
            for _ in 0..TASKS {
                entered_rx.recv().unwrap();
            }

            // The extra threads are still blocked, so this has to time out.
            let now = Instant::now();
            rt.shutdown_timeout(Duration::from_millis(100));
            assert!(now.elapsed() >= Duration::from_millis(100));
            drop(guard);
        });
    }
}

// Testing the tuning logic is tricky as it is inherently timing based, and more
// of a heuristic than an exact behavior. This test checks that the interval
// changes over time based on load factors. There are no assertions, completion
// is sufficient. If there is a regression, this test will hang. In theory, we
// could add limits, but that would be likely to fail on CI.
#[test]
#[cfg(not(tokio_no_tuning_tests))]
#[cfg_attr(miri, ignore)] // Too slow on miri
fn test_tuning() {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    let rt = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();

    fn iter(flag: Arc<AtomicBool>, counter: Arc<AtomicUsize>, stall: bool) {
        if flag.load(Relaxed) {
            if stall {
                std::thread::sleep(Duration::from_micros(5));
            }

            counter.fetch_add(1, Relaxed);
            tokio::spawn(async move { iter(flag, counter, stall) });
        }
    }

    let flag = Arc::new(AtomicBool::new(true));
    let counter = Arc::new(AtomicUsize::new(61));
    let interval = Arc::new(AtomicUsize::new(61));

    {
        let flag = flag.clone();
        let counter = counter.clone();
        rt.spawn(async move { iter(flag, counter, true) });
    }

    // Now, hammer the injection queue until the interval drops.
    let mut n = 0;
    loop {
        let curr = interval.load(Relaxed);

        if curr <= 8 {
            n += 1;
        } else {
            n = 0;
        }

        // Make sure we get a few good rounds. Jitter in the tuning could result
        // in one "good" value without being representative of reaching a good
        // state.
        if n == 3 {
            break;
        }

        if Arc::strong_count(&interval) < 5_000 {
            let counter = counter.clone();
            let interval = interval.clone();

            rt.spawn(async move {
                let prev = counter.swap(0, Relaxed);
                interval.store(prev, Relaxed);
            });

            std::thread::yield_now();
        }
    }

    flag.store(false, Relaxed);

    let w = Arc::downgrade(&interval);
    drop(interval);

    while w.strong_count() > 0 {
        std::thread::sleep(Duration::from_micros(500));
    }

    // Now, run it again with a faster task
    let flag = Arc::new(AtomicBool::new(true));
    // Set it high, we know it shouldn't ever really be this high
    let counter = Arc::new(AtomicUsize::new(10_000));
    let interval = Arc::new(AtomicUsize::new(10_000));

    {
        let flag = flag.clone();
        let counter = counter.clone();
        rt.spawn(async move { iter(flag, counter, false) });
    }

    // Now, hammer the injection queue until the interval reaches the expected range.
    let mut n = 0;
    loop {
        let curr = interval.load(Relaxed);

        if curr <= 1_000 && curr > 32 {
            n += 1;
        } else {
            n = 0;
        }

        if n == 3 {
            break;
        }

        if Arc::strong_count(&interval) <= 5_000 {
            let counter = counter.clone();
            let interval = interval.clone();

            rt.spawn(async move {
                let prev = counter.swap(0, Relaxed);
                interval.store(prev, Relaxed);
            });
        }

        std::thread::yield_now();
    }

    flag.store(false, Relaxed);
}

#[test]
fn default_runtime_name_should_be_none() {
    let rt1 = runtime::Builder::new_multi_thread().build().unwrap();

    assert!(rt1.handle().name().is_none());
}

#[test]
fn different_runtime_names() {
    let rt1 = runtime::Builder::new_multi_thread()
        .name("test-runtime-1")
        .build()
        .unwrap();
    let rt2 = runtime::Builder::new_multi_thread()
        .name("test-runtime-2")
        .build()
        .unwrap();

    assert_ne!(rt1.handle().name().unwrap(), rt2.handle().name().unwrap());
}

#[test]
#[cfg(target_has_atomic = "64")]
#[cfg_attr(miri, ignore)]
fn parked_worker_checks_injected_queue_after_failed_search() {
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    let armed = Arc::new(AtomicBool::new(false));
    let park_held = Arc::new(AtomicBool::new(false));
    let unpark_count = Arc::new(AtomicUsize::new(0));
    let w1_arrived = Arc::new(Barrier::new(2));
    let w1_release = Arc::new(Barrier::new(2));
    let w2_arrived = Arc::new(Barrier::new(2));
    let w2_release = Arc::new(Barrier::new(2));

    let runtime = runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .on_thread_park({
            let armed = armed.clone();
            let park_held = park_held.clone();
            let w1_arrived = w1_arrived.clone();
            let w1_release = w1_release.clone();
            move || {
                if armed.load(Ordering::SeqCst) && !park_held.swap(true, Ordering::SeqCst) {
                    w1_arrived.wait();
                    w1_release.wait();
                }
            }
        })
        .on_thread_unpark({
            let armed = armed.clone();
            let unpark_count = unpark_count.clone();
            let w2_arrived = w2_arrived.clone();
            let w2_release = w2_release.clone();
            move || {
                if armed.load(Ordering::SeqCst) && unpark_count.fetch_add(1, Ordering::SeqCst) == 1
                {
                    w2_arrived.wait();
                    w2_release.wait();
                }
            }
        })
        .build()
        .unwrap();

    // Wait for both workers to park initially.
    let metrics = runtime.metrics();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (0..metrics.num_workers()).any(|w| metrics.worker_park_unpark_count(w) % 2 == 0) {
        assert!(Instant::now() < deadline, "workers did not park");
        thread::sleep(Duration::from_millis(1));
    }
    armed.store(true, Ordering::SeqCst);

    // Wake worker 1. It runs `async {}`, wakes worker 2 (which is held while
    // still searching), fails to become searching, and is held before parking.
    runtime.spawn(async {});
    w1_arrived.wait();
    w2_arrived.wait();

    // Release worker 2 so it picks up a blocking task (leaving 0 searchers).
    let (started_tx, started_rx) = mpsc::channel();
    let (unblock_tx, unblock_rx) = mpsc::channel();
    runtime.spawn(async move {
        started_tx.send(()).unwrap();
        let _ = unblock_rx.recv();
    });
    w2_release.wait();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("blocking task did not start on worker 2");

    // Both workers are still unparked and 0 are searching, so this task is
    // injected without waking either worker.
    let (done_tx, done_rx) = mpsc::channel();
    runtime.spawn(async move {
        let _ = done_tx.send(());
    });

    // Release worker 1 to finish parking; it must still check the injection
    // queue and wake itself to run the injected task.
    w1_release.wait();
    let res = done_rx.recv_timeout(Duration::from_secs(1));

    let _ = unblock_tx.send(());
    runtime.shutdown_timeout(Duration::from_secs(2));

    res.expect("injected task was stranded while one worker was parked");
}

fn rt() -> runtime::Runtime {
    runtime::Runtime::new().unwrap()
}

#[cfg(tokio_unstable)]
mod unstable {
    use super::*;

    #[test]
    fn test_disable_lifo_slot() {
        use std::sync::mpsc::{channel, RecvTimeoutError};

        let rt = runtime::Builder::new_multi_thread()
            .disable_lifo_slot()
            .worker_threads(2)
            .build()
            .unwrap();

        // Spawn a background thread to poke the runtime periodically.
        //
        // This is necessary because we may end up triggering the issue in:
        // <https://github.com/tokio-rs/tokio/issues/4730>
        //
        // Spawning a task will wake up the second worker, which will then steal
        // the task. However, the steal will fail if the task is in the LIFO
        // slot, because the LIFO slot cannot be stolen.
        //
        // Note that this only happens rarely. Most of the time, this thread is
        // not necessary.
        let (kill_bg_thread, recv) = channel::<()>();
        let handle = rt.handle().clone();
        let bg_thread = std::thread::spawn(move || {
            let one_sec = std::time::Duration::from_secs(1);
            while recv.recv_timeout(one_sec) == Err(RecvTimeoutError::Timeout) {
                handle.spawn(async {});
            }
        });

        rt.block_on(async {
            tokio::spawn(async {
                // Spawn another task and block the thread until completion. If the LIFO slot
                // is used then the test doesn't complete.
                futures::executor::block_on(tokio::spawn(async {})).unwrap();
            })
            .await
            .unwrap();
        });

        drop(kill_bg_thread);
        bg_thread.join().unwrap();
    }

    #[test]
    fn runtime_id_is_same() {
        let rt = rt();

        let handle1 = rt.handle();
        let handle2 = rt.handle();

        assert_eq!(handle1.id(), handle2.id());
    }

    #[test]
    fn runtime_ids_different() {
        let rt1 = rt();
        let rt2 = rt();

        assert_ne!(rt1.handle().id(), rt2.handle().id());
    }
}
