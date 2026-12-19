use std::sync::Arc;
use std::time::Instant;

use criterion::{criterion_group, criterion_main, Criterion};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::Barrier;
use tokio::task;

fn single_rt() -> Runtime {
    Builder::new_current_thread().build().unwrap()
}

fn multi_rt(workers: usize) -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(workers)
        .build()
        .unwrap()
}

const PARTICIPANTS: usize = 4;

async fn task(barrier: Arc<Barrier>, iters: u64) {
    for _ in 0..iters {
        barrier.wait().await;
    }
}

fn bench_barrier_single(c: &mut Criterion) {
    let mut group = c.benchmark_group("single");
    let rt = single_rt();
    let barrier = Arc::new(Barrier::new(PARTICIPANTS));

    group.bench_function("wait", |b| {
        b.iter_custom(|iters| {
            let start = Instant::now();

            rt.block_on(async {
                tokio::join!(
                    task(barrier.clone(), iters),
                    task(barrier.clone(), iters),
                    task(barrier.clone(), iters),
                    task(barrier.clone(), iters),
                );
            });

            start.elapsed()
        });
    });
    group.finish();
}

fn bench_barrier_multi(c: &mut Criterion) {
    let mut group = c.benchmark_group("multi");
    for workers in [1, 2, 4] {
        let rt = multi_rt(workers);
        let barrier = Arc::new(Barrier::new(PARTICIPANTS));
        group.bench_function(format!("workers_{workers}"), |b| {
            b.iter_custom(|iters| {
                let start = Instant::now();

                rt.block_on(async {
                    tokio::try_join!(
                        task::spawn(task(barrier.clone(), iters)),
                        task::spawn(task(barrier.clone(), iters)),
                        task::spawn(task(barrier.clone(), iters)),
                        task::spawn(task(barrier.clone(), iters)),
                    )
                    .unwrap();
                });

                start.elapsed()
            });
        });
    }
    group.finish();
}

criterion_group!(single, bench_barrier_single);
criterion_group!(multi, bench_barrier_multi);

criterion_main!(single, multi);
