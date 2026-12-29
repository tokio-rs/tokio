//! Uring file operations tests.

#![cfg(all(
    tokio_unstable,
    feature = "io-uring",
    feature = "rt",
    feature = "fs",
    target_os = "linux"
))]

use futures::future::FutureExt;
use libc::PATH_MAX;
use std::future::{pending, poll_fn};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::task::Poll;
use std::time::Duration;
use tempfile::{tempdir, NamedTempFile};
use tokio::fs::{rename, try_exists};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;
use tokio_test::assert_pending;

use crate::support::io_uring::{
    io_uring_supported, uring_op_supported, uring_rt, EnableIoUringIfSupported,
};

mod support {
    pub(crate) mod io_uring;
}

fn multi_rt(n: usize) -> Box<dyn Fn() -> Runtime> {
    Box::new(move || {
        Builder::new_multi_thread()
            .worker_threads(n)
            .enable_all()
            .enable_io_uring_if_supported()
            .build()
            .unwrap()
    })
}

fn current_rt() -> Box<dyn Fn() -> Runtime> {
    Box::new(|| {
        Builder::new_current_thread()
            .enable_all()
            .enable_io_uring_if_supported()
            .build()
            .unwrap()
    })
}

fn rt_combinations() -> Vec<Box<dyn Fn() -> Runtime>> {
    vec![
        current_rt(),
        multi_rt(1),
        multi_rt(2),
        multi_rt(8),
        multi_rt(64),
        multi_rt(256),
    ]
}

#[test]
fn shutdown_runtime_while_performing_io_uring_ops() {
    if !uring_op_supported(io_uring::opcode::RenameAt::CODE) {
        return;
    }

    fn run(rt: Runtime) {
        let (done_tx, done_rx) = mpsc::channel();
        let (_tmp, path) = create_tmp_files(1);
        // keep 100 permits
        const N: i32 = 100;
        rt.block_on(async move {
            let path = path[0].clone();
            let dst = path.with_extension("renamed");

            // spawning a bunch of uring operations.
            let mut futs = vec![];

            // spawning a bunch of uring operations.
            for _ in 0..N {
                let mut fut = Box::pin(rename(path.clone(), dst.clone()));

                assert_pending!(futures::poll!(fut.as_mut()));

                futs.push(fut);
            }

            tokio::spawn(async move {
                let _futs = futs;
                pending::<()>().await;
            });
        });

        std::thread::spawn(move || {
            rt.shutdown_timeout(Duration::from_millis(300));
            done_tx.send(()).unwrap();
        });

        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    for rt in rt_combinations() {
        run(rt());
    }
}

#[test]
fn rename_many_files() {
    fn run(rt: Runtime) {
        const NUM_FILES: usize = 512;

        let dir = tempdir().unwrap();

        rt.block_on(async move {
            let mut tasks = JoinSet::new();

            for i in 0..NUM_FILES {
                let src = dir.path().join(format!("src-{i}"));
                let dst = dir.path().join(format!("dst-{i}"));
                tokio::fs::write(&src, b"contents").await.unwrap();

                tasks.spawn(async move {
                    rename(&src, &dst).await.unwrap();

                    assert!(!try_exists(&src).await.unwrap());
                    assert!(try_exists(&dst).await.unwrap());
                });
            }
            tasks.join_all().await;
        });
    }

    for rt in rt_combinations() {
        run(rt());
    }
}

#[test]
fn rename_file() {
    uring_rt().block_on(rename_file_body());
}

async fn rename_file_body() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.txt");
    let dst = dir.path().join("dst.txt");

    tokio::fs::write(&src, b"Hello File!").await.unwrap();

    rename(&src, &dst).await.unwrap();

    assert!(!try_exists(&src).await.unwrap());
    assert!(try_exists(&dst).await.unwrap());
    assert_eq!(tokio::fs::read(&dst).await.unwrap(), b"Hello File!");
}

#[test]
fn rename_replaces_destination() {
    uring_rt().block_on(rename_replaces_destination_body());
}

async fn rename_replaces_destination_body() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.txt");
    let dst = dir.path().join("dst.txt");

    tokio::fs::write(&src, b"source").await.unwrap();
    tokio::fs::write(&dst, b"destination").await.unwrap();

    rename(&src, &dst).await.unwrap();

    assert!(!try_exists(&src).await.unwrap());
    assert_eq!(tokio::fs::read(&dst).await.unwrap(), b"source");
}

#[test]
fn rename_directory() {
    uring_rt().block_on(rename_directory_body());
}

async fn rename_directory_body() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src_dir");
    let dst = dir.path().join("dst_dir");

    tokio::fs::create_dir(&src).await.unwrap();
    tokio::fs::write(src.join("file.txt"), b"contents")
        .await
        .unwrap();

    rename(&src, &dst).await.unwrap();

    assert!(!try_exists(&src).await.unwrap());
    assert!(try_exists(&dst).await.unwrap());
    assert_eq!(
        tokio::fs::read(dst.join("file.txt")).await.unwrap(),
        b"contents"
    );
}

#[test]
fn rename_nonexistent_source() {
    uring_rt().block_on(rename_nonexistent_source_body());
}

async fn rename_nonexistent_source_body() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("nonexistent");
    let dst = dir.path().join("dst");

    let result = rename(&src, &dst).await;
    assert_eq!(result.err().unwrap().raw_os_error().unwrap(), libc::ENOENT);
}

#[test]
fn rename_path_name_too_long() {
    uring_rt().block_on(rename_path_name_too_long_body());
}

async fn rename_path_name_too_long_body() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src.txt");
    tokio::fs::write(&src, b"Hello File!").await.unwrap();

    // if the destination name is above PATH_MAX (4096 bytes on Linux), the
    // kernel returns `ENAMETOOLONG` (`io::ErrorKind::InvalidFilename` since
    // Rust 1.87, above our MSRV, so we check the raw errno instead).
    let long_dst = dir.path().join(vec!["a"; (PATH_MAX + 1) as usize].join(""));
    let err = rename(&src, &long_dst).await.unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG));
}

#[test]
fn cancel_op_future() {
    uring_rt().block_on(cancel_op_future_body());
}

async fn cancel_op_future_body() {
    if !io_uring_supported() {
        return;
    }

    let (_tmp_file, path): (Vec<NamedTempFile>, Vec<PathBuf>) = create_tmp_files(1);
    let path = path[0].clone();
    let dst = path.with_extension("renamed");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let handle = tokio::spawn(async move {
        poll_fn(|cx| {
            let fut = rename(path.clone(), dst.clone());

            // the first poll should return Pending.
            assert_pending!(Box::pin(fut).poll_unpin(cx));
            tx.send(true).unwrap();

            Poll::<()>::Pending
        })
        .await;
    });

    // Wait for the first poll
    let val = rx.recv().await;
    assert!(val.unwrap());

    handle.abort();

    let res = handle.await.unwrap_err();
    assert!(res.is_cancelled());
}

fn create_tmp_files(num_files: usize) -> (Vec<NamedTempFile>, Vec<PathBuf>) {
    let mut files = Vec::with_capacity(num_files);
    for _ in 0..num_files {
        let mut tmp = NamedTempFile::new().unwrap();
        let buf = vec![20; 1023];
        tmp.write_all(&buf).unwrap();
        let path = tmp.path().to_path_buf();
        files.push((tmp, path));
    }

    files.into_iter().unzip()
}
