//! Regression for re-entrant cancellation while dispatching an io_uring completion.

#![cfg(all(
    tokio_unstable,
    feature = "io-uring",
    feature = "rt",
    feature = "fs",
    feature = "time",
    target_os = "linux"
))]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;
use tokio::runtime::Builder;

type OpenFuture = Pin<Box<dyn Future<Output = io::Result<tokio::fs::File>> + Send>>;

struct CancelOnDrop {
    other: Mutex<Option<OpenFuture>>,
    dropped: Arc<AtomicBool>,
}

impl Wake for CancelOnDrop {
    fn wake(self: Arc<Self>) {
        drop(self);
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
        // The other operation's destructor re-locks the io_uring mutex.
        drop(self.other.get_mut().unwrap().take());
    }
}

#[test]
fn completion_waker_drop_can_cancel_another_op() {
    if io_uring::IoUring::new(2).is_err() {
        return;
    }

    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    runtime
        .block_on(tokio::fs::File::open("/dev/null"))
        .unwrap();

    let enter = runtime.enter();
    let mut other: OpenFuture = Box::pin(tokio::fs::File::open("/dev/null"));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(other.as_mut().poll(&mut cx), Poll::Pending));

    let dropped = Arc::new(AtomicBool::new(false));
    let waker = Waker::from(Arc::new(CancelOnDrop {
        other: Mutex::new(Some(other)),
        dropped: dropped.clone(),
    }));

    // Register an operation whose completion waker owns the other operation.
    // The slab must hold the last reference when completion is dispatched.
    let mut first = Box::pin(tokio::fs::File::open("/dev/null"));
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(first.as_mut().poll(&mut cx), Poll::Pending));
    drop(waker);
    drop(enter);

    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        runtime.block_on(async {
            tokio::time::sleep(Duration::from_millis(250)).await;
        });
        drop(first);
        let _ = tx.send(());
    });

    // Before the fix, dropping the completion waker would re-enter cancel_op
    // with the io_uring lock held, preventing the runtime from progressing.
    assert!(
        rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "io_uring driver deadlocked while dropping a completion waker"
    );
    worker.join().unwrap();
    assert!(dropped.load(Ordering::SeqCst));
}
