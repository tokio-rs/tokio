#![warn(rust_2018_idioms)]
#![cfg(all(
    target_os = "linux",
    feature = "full",
    not(miri),
    not(tokio_no_tuning_tests),
    panic = "unwind",
))]

use std::sync::mpsc;
use std::time::Duration;

use tokio::runtime::Builder;
use tokio::time::timeout;

#[test]
fn block_in_place_keeps_worker_when_thread_spawn_fails() {
    // Regression test for https://github.com/tokio-rs/tokio/issues/8970.
    //
    // If the OS refuses to start the replacement blocking thread for
    // `block_in_place`, the panicking task used to leave its worker core
    // behind in the shared slot. The worker then had no core to return to and
    // could never run another task.
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let rt = Builder::new_multi_thread()
        .worker_threads(1)
        .on_thread_start(move || {
            let _ = started_tx.send(());
        })
        .enable_all()
        .build()
        .unwrap();

    started_rx.recv().unwrap();

    let threads = std::fs::read_dir("/proc/self/task").unwrap().count();
    let lim = libc::rlimit {
        rlim_cur: threads as libc::rlim_t,
        rlim_max: threads as libc::rlim_t,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &lim) }, 0);

    match std::thread::Builder::new()
        .name("probe".into())
        .spawn(|| {})
    {
        Ok(h) => {
            let _ = h.join();
            eprintln!("skip: setrlimit did not prevent thread creation");
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(e) => panic!("unexpected thread-spawn error: {e}"),
    }

    rt.block_on(async {
        let first = tokio::spawn(async { tokio::task::block_in_place(|| ()) }).await;
        assert!(first.is_err(), "block_in_place should have panicked");

        let second = tokio::spawn(async { 42u32 });
        let result = timeout(Duration::from_secs(5), second)
            .await
            .expect("worker stopped running tasks after block_in_place panicked")
            .unwrap();
        assert_eq!(result, 42);
    });
}
