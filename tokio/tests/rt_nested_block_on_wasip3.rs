#![cfg(all(
    feature = "rt",
    target_os = "wasi",
    not(any(target_env = "p1", target_env = "p2"))
))]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
#[cfg(feature = "time")]
use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};

fn rt() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

/// Polls `future` in a busy loop, like an executor that is not Tokio.
fn foreign_block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

#[test]
fn nested_handle_block_on_with_yield_now() {
    let out = rt().block_on(async {
        let inner = Handle::current().block_on(async {
            tokio::task::yield_now().await;
            1
        });
        tokio::task::yield_now().await;
        inner + 1
    });

    assert_eq!(out, 2);
}

#[test]
fn nested_runtime_block_on_same_runtime() {
    let rt = rt();
    let out = rt.block_on(async {
        rt.block_on(async {
            tokio::task::yield_now().await;
            3
        })
    });

    assert_eq!(out, 3);
}

#[test]
fn nested_runtime_block_on_other_runtime() {
    let inner = rt();
    let out = rt().block_on(async {
        inner.block_on(async {
            tokio::task::yield_now().await;
            7
        })
    });

    assert_eq!(out, 7);
}

#[test]
fn nested_block_on_restores_entered_state() {
    rt().block_on(async {
        let handle = Handle::current();
        handle.block_on(async {
            handle.block_on(async { tokio::task::yield_now().await });
        });
        tokio::spawn(async { tokio::task::yield_now().await })
            .await
            .unwrap();
    });
}

#[cfg(feature = "time")]
#[test]
fn nested_block_on_drives_timers() {
    rt().block_on(async {
        Handle::current().block_on(tokio::time::sleep(Duration::from_millis(10)));
    });
}

#[test]
fn nested_block_on_runs_spawned_tasks() {
    let out = rt().block_on(async {
        Handle::current().block_on(async { tokio::spawn(async { 5 }).await.unwrap() })
    });

    assert_eq!(out, 5);
}

#[cfg(feature = "time")]
#[test]
fn nested_block_on_from_spawned_task() {
    let out = rt().block_on(async {
        tokio::spawn(async {
            Handle::current().block_on(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                tokio::spawn(async { 9 }).await.unwrap()
            })
        })
        .await
        .unwrap()
    });

    assert_eq!(out, 9);
}

#[cfg(feature = "time")]
#[test]
fn outer_tasks_progress_during_nested_block_on() {
    rt().block_on(async {
        let outer = tokio::spawn(tokio::time::sleep(Duration::from_millis(5)));

        Handle::current().block_on(tokio::time::sleep(Duration::from_millis(20)));

        assert!(outer.is_finished());
        outer.await.unwrap();
    });
}

#[cfg(feature = "time")]
#[test]
fn nested_block_on_under_foreign_executor() {
    let out = rt().block_on(async {
        let handle = Handle::current();
        foreign_block_on(async move {
            tokio::task::yield_now().await;
            handle.block_on(async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                4
            })
        })
    });

    assert_eq!(out, 4);
}
