//! Tests for task instrumentation.
//!
//! These tests ensure that the instrumentation for task spawning and task
//! lifecycles is correct.
#![warn(rust_2018_idioms)]
#![cfg(all(tokio_unstable, feature = "tracing", target_has_atomic = "64"))]

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::task;
use tracing_mock::{expect, span::NewSpan, subscriber};

static TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_test<F: std::future::Future>(f: impl FnOnce() -> F) -> F::Output {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f())
}

#[test]
fn task_spawn_creates_span() {
    run_test(|| async {
        let task_span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task");

        let (subscriber, handle) = subscriber::mock()
            .new_span(&task_span)
            .enter(&task_span)
            .exit(&task_span)
            // The task span is entered once more when it gets dropped
            .enter(&task_span)
            .exit(&task_span)
            .drop_span(task_span)
            .run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);
            tokio::spawn(futures::future::ready(()))
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

#[test]
fn task_spawn_loc_file_recorded() {
    run_test(|| async {
        let task_span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task")
            .with_fields(expect::field("loc.file").with_value(&file!()));

        let (subscriber, handle) = subscriber::mock().new_span(task_span).run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);

            tokio::spawn(futures::future::ready(()))
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

#[test]
fn task_builder_name_recorded() {
    run_test(|| async {
        let task_span = expect_task_named("test-task");

        let (subscriber, handle) = subscriber::mock().new_span(task_span).run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);
            task::Builder::new()
                .name("test-task")
                .spawn(futures::future::ready(()))
                .unwrap()
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

#[test]
fn task_builder_loc_file_recorded() {
    run_test(|| async {
        let task_span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task")
            .with_fields(expect::field("loc.file").with_value(&file!()));

        let (subscriber, handle) = subscriber::mock().new_span(task_span).run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);

            task::Builder::new()
                .spawn(futures::future::ready(()))
                .unwrap()
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

#[test]
fn task_spawn_sizes_recorded() {
    run_test(|| async {
        let future = futures::future::ready(());
        let size = size_of_val(&future) as u64;

        let task_span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task")
            // TODO(hds): check that original_size.bytes is NOT recorded when this can be done in
            // tracing-mock without listing every other field.
            .with_fields(expect::field("size.bytes").with_value(&size));

        let (subscriber, handle) = subscriber::mock().new_span(task_span).run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);

            task::Builder::new()
                .spawn(future)
                .unwrap()
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

#[test]
fn task_big_spawn_sizes_recorded() {
    run_test(|| async {
        let future = {
            async fn big<const N: usize>() {
                let mut a = [0_u8; N];
                for (idx, item) in a.iter_mut().enumerate() {
                    *item = (idx % 256) as u8;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
                for (idx, item) in a.iter_mut().enumerate() {
                    assert_eq!(*item, (idx % 256) as u8);
                }
            }

            // This is larger than the release auto-boxing threshold
            big::<20_000>()
        };

        let size = size_of_val(&future) as u64;
        let boxed_size = if cfg!(debug_assertions) {
            size_of::<Pin<Box<dyn Future<Output = ()> + Send>>>()
        } else {
            size_of::<Pin<Box<()>>>()
        };

        let task_span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task")
            .with_fields(
                expect::field("size.bytes")
                    .with_value(&boxed_size)
                    .and(expect::field("original_size.bytes").with_value(&size)),
            );

        let (subscriber, handle) = subscriber::mock().new_span(task_span).run_with_handle();

        {
            let _guard = tracing::subscriber::set_default(subscriber);

            task::Builder::new()
                .spawn(future)
                .unwrap()
                .await
                .expect("failed to await join handle");
        }

        handle.assert_finished();
    });
}

/// Expect a task with name
///
/// This is a convenience function to create the expectation for a new task
/// with the `task.name` field set to the provided name.
fn expect_task_named(name: &str) -> NewSpan {
    expect::span()
        .named("runtime.spawn")
        .with_target("tokio::task")
        .with_fields(
            expect::field("task.name").with_value(&tracing::field::debug(format_args!("{name}"))),
        )
}

fn expect_task_loc_file(target: &'static str) -> NewSpan {
    expect::span()
        .named("runtime.spawn")
        .with_target(target)
        .with_fields(expect::field("loc.file").with_value(&file!()))
}

// Blocking tasks run on a worker thread that can enter the span before the
// caller queues the next `new_span`, so each blocking spawn needs its own
// mock subscriber (tracing-mock rejects `enter` while a `new_span` is pending).
#[cfg(not(target_os = "wasi"))]
fn expect_blocking_loc_file<R>(spawn: impl FnOnce() -> R) -> R {
    let (subscriber, handle) = subscriber::mock()
        .new_span(expect_task_loc_file("tokio::task::blocking"))
        .run_with_handle();
    let res = tracing::subscriber::with_default(subscriber, spawn);
    handle.assert_finished();
    res
}

#[test]
fn task_spawn_loc_recorded() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // rt.spawn, tokio::spawn, h.spawn, Builder::spawn, Builder::spawn_on
    let mut mock = subscriber::mock();
    for _ in 0..5 {
        mock = mock.new_span(expect_task_loc_file("tokio::task"));
    }
    let (subscriber, handle) = mock.run_with_handle();

    let handles = {
        let _guard = tracing::subscriber::set_default(subscriber);
        let h1 = rt.spawn(async {});

        let _enter = rt.enter();
        let h = tokio::runtime::Handle::current();

        let h2 = tokio::spawn(async {});
        let h3 = h.spawn(async {});
        let h4 = task::Builder::new().spawn(async {}).unwrap();
        let h5 = task::Builder::new().spawn_on(async {}, &h).unwrap();
        [h1, h2, h3, h4, h5]
    };

    handle.assert_finished();

    rt.block_on(async {
        for h in handles {
            h.await.unwrap();
        }
    });
}

#[test]
fn task_spawn_local_loc_recorded() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = task::LocalSet::new();
    let local_rt = tokio::runtime::LocalRuntime::new().unwrap();

    // local.spawn_local, Builder::spawn_local_on,
    // task::spawn_local, Builder::spawn_local (in LocalSet),
    // local_rt.spawn_local,
    // task::spawn_local, Builder::spawn_local (in LocalRuntime)
    let mut mock = subscriber::mock();
    for _ in 0..7 {
        mock = mock.new_span(expect_task_loc_file("tokio::task"));
    }
    let (subscriber, handle) = mock.run_with_handle();

    let (local_handles, local_rt_handles) = {
        let _guard = tracing::subscriber::set_default(subscriber);

        let local_handles = {
            let _enter = rt.enter();
            let h1 = local.spawn_local(async {});
            let h2 = task::Builder::new()
                .spawn_local_on(async {}, &local)
                .unwrap();

            let _local_enter = local.enter();
            let h3 = task::spawn_local(async {});
            let h4 = task::Builder::new().spawn_local(async {}).unwrap();
            [h1, h2, h3, h4]
        };

        let local_rt_handles = {
            let h1 = local_rt.spawn_local(async {});
            let _enter = local_rt.enter();
            let h2 = task::spawn_local(async {});
            let h3 = task::Builder::new().spawn_local(async {}).unwrap();
            [h1, h2, h3]
        };

        (local_handles, local_rt_handles)
    };

    handle.assert_finished();

    rt.block_on(local.run_until(async {
        for h in local_handles {
            h.await.unwrap();
        }
    }));
    local_rt.block_on(async {
        for h in local_rt_handles {
            h.await.unwrap();
        }
    });
}

#[test]
fn task_join_set_loc_recorded() {
    run_test(|| async {
        // spawn, spawn_on, spawn_local_on (direct and via build_task),
        // spawn_local (direct and via build_task),
        // FromIterator::from_iter (2), Extend::extend (2)
        let mut mock = subscriber::mock();
        for _ in 0..12 {
            mock = mock.new_span(expect_task_loc_file("tokio::task"));
        }
        let (subscriber, handle) = mock.run_with_handle();

        let h = tokio::runtime::Handle::current();
        let local = task::LocalSet::new();
        let mut set = task::JoinSet::new();

        let from_iter_set = {
            let _guard = tracing::subscriber::set_default(subscriber);

            set.spawn(async {});
            set.spawn_on(async {}, &h);
            set.spawn_local_on(async {}, &local);
            set.build_task().spawn(async {}).unwrap();
            set.build_task().spawn_on(async {}, &h).unwrap();
            set.build_task().spawn_local_on(async {}, &local).unwrap();

            {
                let _local_enter = local.enter();
                set.spawn_local(async {});
                set.build_task().spawn_local(async {}).unwrap();
            }

            let futs = [futures::future::ready(()), futures::future::ready(())];
            let mut from_iter_set: task::JoinSet<()> = std::iter::FromIterator::from_iter(futs);
            let futs = [futures::future::ready(()), futures::future::ready(())];
            from_iter_set.extend(futs);
            from_iter_set
        };

        handle.assert_finished();

        #[cfg(not(target_os = "wasi"))]
        {
            expect_blocking_loc_file(|| set.spawn_blocking(|| {}));
            expect_blocking_loc_file(|| set.spawn_blocking_on(|| {}, &h));
            expect_blocking_loc_file(|| set.build_task().spawn_blocking(|| {}).unwrap());
            expect_blocking_loc_file(|| set.build_task().spawn_blocking_on(|| {}, &h).unwrap());
        }

        local
            .run_until(async {
                while let Some(res) = set.join_next().await {
                    res.unwrap();
                }
            })
            .await;

        let mut from_iter_set = from_iter_set;
        while let Some(res) = from_iter_set.join_next().await {
            res.unwrap();
        }
    });
}

#[cfg(not(target_os = "wasi"))]
#[test]
fn task_spawn_blocking_loc_recorded() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local_rt = tokio::runtime::LocalRuntime::new().unwrap();

    let h1 = expect_blocking_loc_file(|| rt.spawn_blocking(|| {}));
    let handles = {
        let _enter = rt.enter();
        let h = tokio::runtime::Handle::current();

        let h2 = expect_blocking_loc_file(|| task::spawn_blocking(|| {}));
        let h3 = expect_blocking_loc_file(|| h.spawn_blocking(|| {}));
        let h4 = expect_blocking_loc_file(|| task::Builder::new().spawn_blocking(|| {}).unwrap());
        let h5 =
            expect_blocking_loc_file(|| task::Builder::new().spawn_blocking_on(|| {}, &h).unwrap());
        [h1, h2, h3, h4, h5]
    };
    let local_h = expect_blocking_loc_file(|| local_rt.spawn_blocking(|| {}));

    rt.block_on(async {
        for h in handles {
            h.await.unwrap();
        }
    });
    local_rt.block_on(async {
        local_h.await.unwrap();
    });
}

#[test]
fn block_on_loc_recorded() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = task::LocalSet::new();
    let local_rt = tokio::runtime::LocalRuntime::new().unwrap();

    // rt.block_on, handle.block_on, local.block_on, local_rt.block_on
    let mut mock = subscriber::mock();
    for _ in 0..4 {
        let span = expect::span()
            .named("runtime.spawn")
            .with_target("tokio::task");
        mock = mock
            .new_span(expect_task_loc_file("tokio::task"))
            .enter(&span)
            .exit(&span)
            // The task span is entered once more when it gets dropped
            .enter(&span)
            .exit(&span)
            .drop_span(span);
    }
    let (subscriber, handle) = mock.run_with_handle();

    {
        let _guard = tracing::subscriber::set_default(subscriber);

        rt.block_on(async {});
        rt.handle().block_on(async {});
        local.block_on(&rt, async {});
        local_rt.block_on(async {});
    }

    handle.assert_finished();
}
