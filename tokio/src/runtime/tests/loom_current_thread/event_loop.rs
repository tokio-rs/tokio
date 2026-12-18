//! The host notification protocol of an event loop: a remote wakeup that
//! arrives around a tick is never lost. Either the tick runs its work, the
//! host's callback fires for it, or `next_sleep` reports it after the tick.

use crate::loom::sync::atomic::{AtomicBool, AtomicUsize};
use crate::loom::sync::Arc;
use crate::loom::thread;
use crate::runtime::{Builder, LocalOptions};

use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

fn notifying_builder() -> (Builder, Arc<AtomicBool>) {
    let notified = Arc::new(AtomicBool::new(false));
    let mut builder = Builder::new_current_thread();
    builder.on_work_available({
        let notified = notified.clone();
        move || notified.store(true, SeqCst)
    });
    (builder, notified)
}

/// Spawns from another thread around a tick. The second may land in the
/// idle period the first one's tick ends into.
#[test]
fn spawns_around_tick_are_never_lost() {
    loom::model(|| {
        let (mut builder, notified) = notifying_builder();
        let mut event_loop = builder.build_event_loop().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));

        let spawner = {
            let handle = event_loop.handle().clone();
            let ran = ran.clone();
            thread::spawn(move || {
                for _ in 0..2 {
                    let ran = ran.clone();
                    handle.spawn(async move {
                        ran.fetch_add(1, SeqCst);
                    });
                }
            })
        };

        // The tick answers every notification so far.
        notified.store(false, SeqCst);
        event_loop.tick(usize::MAX);
        let reported = event_loop.next_sleep() == Some(Duration::ZERO);

        spawner.join().unwrap();
        assert!(
            ran.load(SeqCst) == 2 || reported || notified.load(SeqCst),
            "a spawn neither run by the tick, nor reported after it, nor notified"
        );
    });
}

/// An unpark racing the end of a tick must be reported or notify the host.
#[test]
fn unpark_racing_tick_exit_is_never_lost() {
    loom::model(|| {
        let (mut builder, notified) = notifying_builder();
        let mut event_loop = builder.build_event_loop().unwrap();
        let unparker = event_loop.unparker();
        let (_, worker) = event_loop.tick_with(0, || thread::spawn(move || unparker.unpark()));

        // Joining first would synchronize the host with the unpark.
        let reported = event_loop.next_sleep() == Some(Duration::ZERO);
        worker.join().unwrap();
        assert!(
            reported || notified.load(SeqCst),
            "lost unpark at tick exit"
        );
    });
}

/// An `Unparker::unpark` around a park ends it.
#[test]
fn unpark_around_park_returns() {
    loom::model(|| {
        let mut event_loop = Builder::new_current_thread().build_event_loop().unwrap();

        let unparker = {
            let unparker = event_loop.unparker();
            thread::spawn(move || unparker.unpark())
        };

        event_loop.park(None);

        unparker.join().unwrap();
    });
}

/// A spawn from another thread around a park ends it.
#[test]
fn spawn_around_park_returns() {
    loom::model(|| {
        let mut event_loop = Builder::new_current_thread().build_event_loop().unwrap();

        let spawner = {
            let handle = event_loop.handle().clone();
            thread::spawn(move || {
                handle.spawn(async {});
            })
        };

        event_loop.park(None);
        assert_eq!(event_loop.next_sleep(), Some(Duration::ZERO));

        spawner.join().unwrap();
    });
}

/// A spawn from the thread that last ticked the loop, after the loop has
/// moved to another host thread.
#[test]
fn spawn_from_previous_host_thread_is_never_lost() {
    loom::model(|| {
        let (mut builder, notified) = notifying_builder();
        let mut event_loop = builder.build_event_loop().unwrap();
        event_loop.tick(usize::MAX);
        notified.store(false, SeqCst);
        let handle = event_loop.handle().clone();
        // The loop outlives the spawn: one into a loop that is shut down is
        // dropped, not lost.
        let next_host = thread::spawn(move || {
            let reported = event_loop.next_sleep() == Some(Duration::ZERO);
            (reported, event_loop)
        });
        handle.spawn(async {});
        let (reported, _event_loop) = next_host.join().unwrap();
        assert!(
            reported || notified.load(SeqCst),
            "spawn from previous host thread was neither reported by next_sleep nor notified"
        );
    });
}

/// A `LocalEventLoop` does not notify for a spawn on its own thread after a
/// tick, which `next_sleep` reports, and still does for one from elsewhere.
#[test]
fn local_spawns_around_tick_are_never_lost() {
    loom::model(|| {
        let (mut builder, notified) = notifying_builder();
        let mut event_loop = builder
            .build_local_event_loop(LocalOptions::default())
            .unwrap();
        let ran = Arc::new(AtomicUsize::new(0));

        let spawner = {
            let handle = event_loop.handle().clone();
            let ran = ran.clone();
            thread::spawn(move || {
                handle.spawn(async move {
                    ran.fetch_add(1, SeqCst);
                });
            })
        };

        event_loop.tick(usize::MAX);
        {
            let ran = ran.clone();
            event_loop.handle().spawn(async move {
                ran.fetch_add(1, SeqCst);
            });
        }
        assert_eq!(event_loop.next_sleep(), Some(Duration::ZERO));

        // The tick answers every notification so far.
        notified.store(false, SeqCst);
        event_loop.tick(usize::MAX);
        let reported = event_loop.next_sleep() == Some(Duration::ZERO);

        spawner.join().unwrap();
        assert!(
            ran.load(SeqCst) == 2 || reported || notified.load(SeqCst),
            "a spawn neither run by the tick, nor reported after it, nor notified"
        );
    });
}
