#![warn(rust_2018_idioms)]
#![cfg(all(feature = "full", panic = "unwind", not(target_family = "wasm")))]

use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::task::{Context, Poll};
use std::time::Duration;

struct PayloadPanicsOnDrop {
    payload_drops: Arc<AtomicUsize>,
}

impl Drop for PayloadPanicsOnDrop {
    fn drop(&mut self) {
        self.payload_drops.fetch_add(1, Ordering::SeqCst);
        panic!("the panic payload panics on drop");
    }
}

struct OutputPanicsOnDrop {
    output_drops: Arc<AtomicUsize>,
    payload_drops: Arc<AtomicUsize>,
}

impl Drop for OutputPanicsOnDrop {
    fn drop(&mut self) {
        self.output_drops.fetch_add(1, Ordering::SeqCst);
        panic::panic_any(PayloadPanicsOnDrop {
            payload_drops: self.payload_drops.clone(),
        });
    }
}

struct FuturePanicsOnDrop {
    future_drops: Arc<AtomicUsize>,
    payload_drops: Arc<AtomicUsize>,
}

impl Future for FuturePanicsOnDrop {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(())
    }
}

impl Drop for FuturePanicsOnDrop {
    fn drop(&mut self) {
        self.future_drops.fetch_add(1, Ordering::SeqCst);
        panic::panic_any(PayloadPanicsOnDrop {
            payload_drops: self.payload_drops.clone(),
        });
    }
}

#[test]
fn drop_join_handle_before_complete_current_thread() {
    let marker = Arc::new(());
    let output_drops = Arc::new(AtomicUsize::new(0));
    let payload_drops = Arc::new(AtomicUsize::new(0));

    let m = marker.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(move || {
            let _ = &m;
        })
        .build()
        .unwrap();

    let output = OutputPanicsOnDrop {
        output_drops: output_drops.clone(),
        payload_drops: payload_drops.clone(),
    };
    drop(rt.spawn(async move { output }));

    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        rt.block_on(tokio::task::yield_now());
    }));
    assert!(ran.is_ok(), "payload drop panic escaped block_on");
    assert_eq!(rt.metrics().num_alive_tasks(), 0);
    assert_eq!(output_drops.load(Ordering::SeqCst), 1);
    assert_eq!(payload_drops.load(Ordering::SeqCst), 1);

    drop(rt);
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[test]
fn drop_join_handle_after_complete_current_thread() {
    let marker = Arc::new(());
    let output_drops = Arc::new(AtomicUsize::new(0));
    let payload_drops = Arc::new(AtomicUsize::new(0));

    let m = marker.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(move || {
            let _ = &m;
        })
        .build()
        .unwrap();

    let output = OutputPanicsOnDrop {
        output_drops: output_drops.clone(),
        payload_drops: payload_drops.clone(),
    };
    let handle = rt.spawn(async move { output });
    rt.block_on(tokio::task::yield_now());

    let dropped = panic::catch_unwind(AssertUnwindSafe(|| {
        drop(handle);
    }));
    assert!(
        dropped.is_ok(),
        "payload drop panic escaped JoinHandle::drop"
    );
    assert_eq!(rt.metrics().num_alive_tasks(), 0);
    assert_eq!(output_drops.load(Ordering::SeqCst), 1);
    assert_eq!(payload_drops.load(Ordering::SeqCst), 1);

    drop(rt);
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[test]
fn drop_join_handle_before_complete_multi_thread() {
    let marker = Arc::new(());
    let output_drops = Arc::new(AtomicUsize::new(0));
    let payload_drops = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();

    let m = marker.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .on_thread_start(move || {
            let _ = &m;
        })
        .build()
        .unwrap();

    let output = OutputPanicsOnDrop {
        output_drops: output_drops.clone(),
        payload_drops: payload_drops.clone(),
    };
    drop(rt.spawn(async move {
        let _ = tx.send(());
        output
    }));

    rx.recv().unwrap();

    for _ in 0..100 {
        if rt.metrics().num_alive_tasks() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(rt.metrics().num_alive_tasks(), 0);
    assert_eq!(output_drops.load(Ordering::SeqCst), 1);
    assert_eq!(payload_drops.load(Ordering::SeqCst), 1);

    rt.shutdown_timeout(Duration::from_secs(5));
    for _ in 0..100 {
        if Arc::strong_count(&marker) == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[test]
fn future_drop_panics_with_panicking_payload_when_join_handle_dropped() {
    let marker = Arc::new(());
    let future_drops = Arc::new(AtomicUsize::new(0));
    let payload_drops = Arc::new(AtomicUsize::new(0));

    let m = marker.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .on_thread_start(move || {
            let _ = &m;
        })
        .build()
        .unwrap();

    let fut = FuturePanicsOnDrop {
        future_drops: future_drops.clone(),
        payload_drops: payload_drops.clone(),
    };
    drop(rt.spawn(fut));

    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        rt.block_on(tokio::task::yield_now());
    }));
    assert!(ran.is_ok(), "payload drop panic escaped block_on");
    assert_eq!(rt.metrics().num_alive_tasks(), 0);
    assert_eq!(future_drops.load(Ordering::SeqCst), 1);
    assert_eq!(payload_drops.load(Ordering::SeqCst), 1);

    drop(rt);
    assert_eq!(Arc::strong_count(&marker), 1);
}
