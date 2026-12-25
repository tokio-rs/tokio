#![warn(rust_2018_idioms)]
#![cfg(all(feature = "full", tokio_unstable, not(target_family = "wasm")))]

//! `EventLoop` and `LocalEventLoop` driven the way a host would: a wait on
//! `event_fd` (`poll(2)`) or in `park`, bounded by `next_sleep`, then `tick`
//! until `next_sleep` is no longer zero. The descriptor, the callback and
//! the timeout are the whole contract, so the tests pin when the host is and
//! is not notified as much as what a tick does.

use std::cell::Cell;
use std::future::Future;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::event_loop::{EventLoop, LocalEventLoop};
use tokio::runtime::{Builder, LocalOptions};
use tokio::sync::oneshot;

mod support {
    pub mod event_loop;
}

const ZERO: Option<Duration> = Some(Duration::ZERO);

/// The two event loop types, for tests that apply to both.
trait Loop {
    fn handle(&self) -> &tokio::runtime::Handle;
    fn tick(&mut self, max_tasks: usize) -> usize;
    fn next_sleep(&self) -> Option<Duration>;
    fn park_and_tick(&mut self, timeout: Option<Duration>, max_tasks: usize) -> usize;
    #[cfg(unix)]
    fn event_fd(&self) -> Option<RawFd>;
}

macro_rules! impl_loop {
    ($t:ty) => {
        impl Loop for $t {
            fn handle(&self) -> &tokio::runtime::Handle {
                <$t>::handle(self)
            }
            fn tick(&mut self, max_tasks: usize) -> usize {
                <$t>::tick(self, max_tasks)
            }
            fn next_sleep(&self) -> Option<Duration> {
                <$t>::next_sleep(self)
            }
            fn park_and_tick(&mut self, timeout: Option<Duration>, max_tasks: usize) -> usize {
                <$t>::park_and_tick(self, timeout, max_tasks)
            }
            #[cfg(unix)]
            fn event_fd(&self) -> Option<RawFd> {
                <$t>::event_fd(self)
            }
        }
    };
}
impl_loop!(EventLoop);
impl_loop!(LocalEventLoop);

/// The host's side of the contract.
trait Host {
    /// Ticks until no work is ready. Returns the number of tasks polled.
    fn drain(&mut self) -> usize;

    /// Waits up to `timeout` for `event_fd` to be readable.
    #[cfg(unix)]
    fn readable(&self, timeout: Duration) -> bool;

    #[cfg(unix)]
    fn readable_now(&self) -> bool {
        self.readable(Duration::ZERO)
    }

    /// A host loop over `event_fd` with `next_sleep` as the timeout.
    #[cfg(unix)]
    fn pump_fd(&mut self, done: impl FnMut() -> bool);

    /// A host loop that blocks in `park_and_tick`.
    fn pump_park(&mut self, done: impl FnMut() -> bool);
}

/// Waits on several loops' descriptors at once, as one host does. Returns
/// which are readable.
#[cfg(unix)]
fn wait_any(fds: &[RawFd], timeout: Duration) -> Vec<bool> {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout = timeout.as_millis().try_into().unwrap_or(i32::MAX);
    // SAFETY: a valid pollfd array.
    let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, timeout) };
    assert!(n >= 0, "{}", std::io::Error::last_os_error());
    pfds.iter().map(|fd| fd.revents != 0).collect()
}

/// `poll` has millisecond resolution; round up so the deadline has passed.
#[cfg(unix)]
fn bound(next: Option<Duration>, limit: Duration) -> Duration {
    next.map_or(limit, |t| t.min(limit)) + Duration::from_millis(1)
}

impl<L: Loop> Host for L {
    fn drain(&mut self) -> usize {
        let mut ran = 0;
        for _ in 0..10_000 {
            ran += self.tick(4);
            if self.next_sleep() != ZERO {
                return ran;
            }
        }
        panic!("the loop never ran out of work");
    }

    #[cfg(unix)]
    fn readable(&self, timeout: Duration) -> bool {
        wait_any(&[self.event_fd().expect("event_fd")], timeout)[0]
    }

    #[cfg(unix)]
    fn pump_fd(&mut self, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(5), "pump stalled");
            self.readable(bound(self.next_sleep(), Duration::from_millis(100)));
            self.drain();
        }
    }

    fn pump_park(&mut self, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(5), "pump stalled");
            self.park_and_tick(Some(Duration::from_millis(100)), 4);
        }
    }
}

fn event_loop() -> EventLoop {
    Builder::new_current_thread()
        .enable_all()
        .build_event_loop()
        .unwrap()
}

fn local_event_loop() -> LocalEventLoop {
    Builder::new_current_thread()
        .enable_all()
        .build_local_event_loop(LocalOptions::default())
        .unwrap()
}

fn paused_builder() -> Builder {
    let mut builder = Builder::new_current_thread();
    builder.enable_all().start_paused(true);
    builder
}

fn paused_event_loop() -> EventLoop {
    paused_builder().build_event_loop().unwrap()
}

fn paused_local_event_loop() -> LocalEventLoop {
    paused_builder()
        .build_local_event_loop(LocalOptions::default())
        .unwrap()
}

/// Registers a timer through `Handle::block_on` on another thread, held
/// there until the sender is dropped.
#[cfg(unix)]
fn remote_timer(
    el: &impl Loop,
    duration: Duration,
) -> (oneshot::Sender<()>, std::thread::JoinHandle<()>) {
    let (release, released) = oneshot::channel::<()>();
    let handle = el.handle().clone();
    let thread = std::thread::spawn(move || {
        handle.block_on(async {
            tokio::select! {
                _ = tokio::time::sleep(duration) => {}
                _ = released => {}
            }
        });
    });
    (release, thread)
}

fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + Sync + 'static) {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    (n, move || {
        n2.fetch_add(1, SeqCst);
    })
}

// ===== event_fd =====

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn idle_is_not_readable() {
    let mut el = event_loop();
    assert!(!el.readable_now());
    assert_eq!(el.next_sleep(), None);
    assert_eq!(el.tick(64), 0, "a tick without a wakeup is harmless");
    assert_eq!(el.next_sleep(), None);
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn spawn_is_readable_and_queues_until_ticked() {
    let mut el = local_event_loop();
    let ran = Arc::new(AtomicUsize::new(0));

    let ran2 = ran.clone();
    let jh = el.spawn_local(async move {
        ran2.fetch_add(1, SeqCst);
        3
    });
    assert_eq!(
        ran.load(SeqCst),
        0,
        "spawn must not run on the caller's stack"
    );
    assert!(el.readable_now());
    assert_eq!(el.next_sleep(), ZERO);

    assert_eq!(el.tick(64), 1);
    assert_eq!(ran.load(SeqCst), 1);
    assert!(jh.is_finished());
    assert_eq!(el.next_sleep(), None);
    assert!(!el.readable_now(), "idle after the tick");
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn timer_is_a_timeout_not_a_readiness() {
    let mut el = event_loop();
    el.handle().spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    assert_eq!(el.next_sleep(), ZERO, "the spawn is ready work");
    el.drain();
    let timeout = el.next_sleep().expect("timer registered");
    assert!(
        timeout > Duration::ZERO && timeout <= Duration::from_secs(60),
        "{timeout:?}"
    );
    assert!(
        !el.readable_now(),
        "a pending timer does not make the descriptor readable"
    );
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn nearer_timer_from_another_thread_is_readable() {
    let mut el = event_loop();
    el.handle().spawn(async {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    el.drain();
    let far = el.next_sleep().unwrap();
    assert!(far > Duration::from_secs(60), "{far:?}");
    assert!(
        !el.readable_now(),
        "a timer registered from within a tick does not wake the driver"
    );

    // Nearer than the one the host last read: the host must get to re-read.
    let (release, t) = remote_timer(&el, Duration::from_secs(60));
    assert!(
        el.readable(Duration::from_secs(10)),
        "a nearer timer wakes the host"
    );
    el.drain();
    let near = el.next_sleep().unwrap();
    assert!(near <= Duration::from_secs(60), "{near:?}");
    drop(release);
    t.join().unwrap();
}

/// The driver only announces a remote timer nearer than the wheel's next
/// expiration as of the last park. A timer cancelled since then moves the
/// host's `next_sleep` later than that, and a remote timer in between must
/// still wake the host.
#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn nearer_timer_after_a_cancel_is_readable() {
    let mut el = event_loop();
    let (release, released) = oneshot::channel::<()>();
    el.handle().spawn(async move {
        let sleep = tokio::time::sleep(Duration::from_secs(50));
        tokio::pin!(sleep);
        // Registers the timer, then holds it until released.
        std::future::poll_fn(|cx| {
            let _ = sleep.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        released.await.unwrap();
    });
    el.drain();
    // A turn of the driver with the timer registered: it records it as its
    // next expiration.
    el.tick(0);
    assert!(el.next_sleep().is_some());

    // The task drops the timer; the host now sees nothing to wait for.
    release.send(()).unwrap();
    el.drain();
    assert_eq!(el.next_sleep(), None);

    let (release, t) = remote_timer(&el, Duration::from_secs(75));
    assert!(
        el.readable(Duration::from_secs(10)),
        "a timer nearer than the host's wait wakes the host"
    );
    el.drain();
    assert!(el.next_sleep().is_some());
    drop(release);
    t.join().unwrap();
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn cancelled_timer_disarms() {
    let mut el = event_loop();
    let (tx, rx) = oneshot::channel::<()>();
    let jh = el.handle().spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(10)) => false,
            _ = rx => true,
        }
    });
    el.drain();
    assert!(el.next_sleep().is_some());
    tx.send(()).unwrap();
    assert!(el.readable_now(), "the oneshot wake");
    el.pump_fd(|| jh.is_finished());
    assert_eq!(el.next_sleep(), None, "the cancelled timer is gone");
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn wake_from_another_thread_is_readable() {
    let mut el = event_loop();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    el.drain();
    assert!(!el.readable_now());

    std::thread::spawn(move || tx.send(7).unwrap())
        .join()
        .unwrap();
    assert!(el.readable_now());
    el.pump_fd(|| jh.is_finished());
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn wake_on_hosts_thread_after_a_tick_is_readable() {
    fn check(mut el: impl Loop) {
        let (tx, rx) = oneshot::channel::<u32>();
        let jh = el.handle().spawn(async move { rx.await.unwrap() });
        assert_eq!(el.tick(64), 1);
        tx.send(7).unwrap();
        assert!(el.readable_now());
        assert_eq!(el.next_sleep(), ZERO);
        el.pump_fd(|| jh.is_finished());
    }

    check(event_loop());
    check(local_event_loop());
}

/// A task that completes once its socket is readable, and the peer to write.
#[cfg(unix)]
fn reader(el: &EventLoop) -> (tokio::task::JoinHandle<()>, std::os::unix::net::UnixStream) {
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let _enter = el.enter();
    let a = tokio::net::UnixStream::from_std(a).unwrap();
    let jh = el
        .handle()
        .spawn(async move { a.readable().await.unwrap() });
    (jh, b)
}

#[cfg(unix)]
#[test]
fn every_tick_turns_the_driver_while_tasks_stay_ready() {
    use std::io::Write;

    let mut el = event_loop();
    el.handle().spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (jh, mut peer) = reader(&el);
    assert_eq!(el.tick(64), 2);
    peer.write_all(b"x").unwrap();
    // Two tasks have run since the driver's last turn.
    assert_eq!(el.tick(64), 2);
    assert!(jh.is_finished());
}

/// A tick turns the driver whatever the last turn left ready.
#[cfg(unix)]
#[test]
fn tick_after_a_park_that_woke_tasks_turns_the_driver() {
    use std::io::Write;

    let mut el = event_loop();
    let (first, mut first_peer) = reader(&el);
    let (second, mut second_peer) = reader(&el);
    el.drain();
    first_peer.write_all(b"x").unwrap();
    el.park(None);
    second_peer.write_all(b"x").unwrap();
    assert_eq!(el.tick(64), 2);
    assert!(first.is_finished() && second.is_finished());
}

/// One turn of the driver, which waits, and then the batch it woke.
#[cfg(unix)]
#[test]
fn park_and_tick_runs_what_its_wait_woke() {
    use std::io::Write;

    let mut el = event_loop();
    let (jh, mut peer) = reader(&el);
    el.drain();
    let t = std::thread::spawn(move || peer.write_all(b"x").unwrap());
    // A park may return spuriously.
    while el.park_and_tick(None, 64) == 0 {}
    assert!(jh.is_finished());
    t.join().unwrap();

    // With a task ready it does not wait, and an unpark ends its wait.
    let jh = el.handle().spawn(async {});
    assert_eq!(el.park_and_tick(None, 64), 1);
    assert!(jh.is_finished());
    el.unparker().unpark();
    assert_eq!(el.park_and_tick(None, 64), 0);
}

/// A turn that fills the driver's event batch may have left more, so
/// `next_sleep` is zero and a park does not wait.
#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)] // poll grows the event batch.
#[test]
fn park_does_not_wait_with_events_left_to_poll() {
    use std::io::Write;

    let mut el = Builder::new_current_thread()
        .enable_all()
        .max_io_events_per_tick(1)
        .build_event_loop()
        .unwrap();
    let (jh, mut peer) = reader(&el);
    el.drain();
    peer.write_all(b"x").unwrap();
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());
    assert_eq!(el.next_sleep(), ZERO, "the batch was full");

    let start = Instant::now();
    el.park(Some(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(el.next_sleep(), None, "nothing was left");
}

/// An unpark carries no task: the tick after the park it ends turns the
/// driver as any other does.
#[cfg(unix)]
#[test]
fn io_is_ready_after_an_unpark() {
    use std::io::Write;

    let mut el = event_loop();
    let (jh, mut peer) = reader(&el);
    el.drain();
    el.unparker().unpark();
    el.park(None);
    peer.write_all(b"x").unwrap();
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());
}

/// A host that watches `event_fd` edge-triggered in its own `epoll` set.
#[cfg(target_os = "linux")]
struct EdgeHost {
    epoll: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl EdgeHost {
    fn new(el: &EventLoop) -> EdgeHost {
        use std::os::fd::FromRawFd;

        // SAFETY: a new descriptor, owned from here.
        let epoll = unsafe {
            let fd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            std::os::fd::OwnedFd::from_raw_fd(fd)
        };
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLET) as u32,
            u64: 0,
        };
        let fd = el.event_fd().expect("event_fd");
        // SAFETY: both descriptors are open, and `event` is valid.
        let ret =
            unsafe { libc::epoll_ctl(epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) };
        assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());
        EdgeHost { epoll }
    }

    /// Whether the descriptor raised an edge within `timeout`.
    fn wait(&self, timeout: Duration) -> bool {
        let mut event = libc::epoll_event { events: 0, u64: 0 };
        let timeout = timeout.as_millis().try_into().unwrap_or(i32::MAX);
        // SAFETY: room for the one event asked for.
        let n = unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), &mut event, 1, timeout) };
        assert!(n >= 0, "{}", std::io::Error::last_os_error());
        n > 0
    }
}

#[cfg(target_os = "linux")]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn edge_triggered_host_is_told_of_events_a_turn_left() {
    use std::io::Write;

    let mut el = Builder::new_current_thread()
        .enable_all()
        .max_io_events_per_tick(4)
        .build_event_loop()
        .unwrap();
    let (tasks, peers): (Vec<_>, Vec<_>) = (0..16).map(|_| reader(&el)).unzip();
    let host = EdgeHost::new(&el);
    el.drain();
    while host.wait(Duration::ZERO) {
        el.drain();
    }

    // One edge for all of them, and a turn of the driver takes four:
    // `next_sleep` has the host tick for the rest.
    for mut peer in &peers {
        peer.write_all(b"x").unwrap();
    }
    assert!(host.wait(Duration::from_secs(10)));
    el.drain();
    assert!(tasks.iter().all(|task| task.is_finished()));
    assert_eq!(el.next_sleep(), None);
}

/// The host's wait takes the descriptor's edge, and the tick that answers it
/// turns the driver, whatever the last turn left ready.
#[cfg(target_os = "linux")]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn edge_taken_by_the_host_is_answered_by_a_tick() {
    use std::io::Write;

    let mut el = event_loop();
    let (task, mut peer) = reader(&el);
    el.drain();
    let host = EdgeHost::new(&el);

    let queued = el.handle().spawn(async {});
    assert_eq!(el.tick(0), 0);
    assert_eq!(el.next_sleep(), ZERO);
    assert!(!host.wait(Duration::ZERO));
    peer.write_all(b"x").unwrap();
    assert!(host.wait(Duration::from_secs(10)));

    el.drain();
    assert!(queued.is_finished() && task.is_finished());
    assert_eq!(el.next_sleep(), None);
    assert!(!host.wait(Duration::ZERO));
}

#[test]
fn tick_zero_turns_the_driver_with_ready_work() {
    let mut el = paused_event_loop();
    el.handle().spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    el.tick(1);
    let mut sleep = {
        let _enter = el.enter();
        tokio_test::task::spawn(tokio::time::sleep(Duration::from_millis(1)))
    };
    assert!(sleep.poll().is_pending());
    el.handle()
        .block_on(tokio::time::advance(Duration::from_millis(1)));
    assert_eq!(el.tick(0), 0);
    assert!(
        sleep.is_woken(),
        "the due timer fired without running tasks"
    );
}

#[test]
fn park_with_ready_work_returns_without_waiting() {
    let mut el = local_event_loop();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.spawn_local(async move { rx.await.unwrap() });
    el.drain();
    tx.send(3).unwrap();
    let start = Instant::now();
    el.park(Some(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn cross_loop_wake() {
    let mut a = local_event_loop();
    let mut b = local_event_loop();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh_a = a.spawn_local(async move { rx.await.unwrap() });
    let jh_b = b.spawn_local(async move { tx.send(5).unwrap() });
    a.drain();
    assert!(!a.readable_now());
    b.drain();
    assert!(jh_b.is_finished());
    assert!(a.readable_now(), "woken by a task on the other loop");
    a.pump_fd(|| jh_a.is_finished());
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn tcp_round_trip() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let mut server = event_loop();
    let mut client = local_event_loop();
    let (addr_tx, addr_rx) = oneshot::channel();

    let jh_s = server.handle().spawn(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 5];
        sock.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        sock.write_all(b"world").await.unwrap();
    });
    let jh_c = client.spawn_local(async move {
        let addr = addr_rx.await.unwrap();
        let mut sock = TcpStream::connect(addr).await.unwrap();
        sock.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        sock.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");
    });

    // One host, two descriptors.
    let start = Instant::now();
    while !(jh_s.is_finished() && jh_c.is_finished()) {
        assert!(start.elapsed() < Duration::from_secs(5));
        let timeout = bound(
            server
                .next_sleep()
                .into_iter()
                .chain(client.next_sleep())
                .min(),
            Duration::from_millis(100),
        );
        let ready = wait_any(
            &[server.event_fd().unwrap(), client.event_fd().unwrap()],
            timeout,
        );
        if ready[0] || server.next_sleep() == ZERO {
            server.drain();
        }
        if ready[1] || client.next_sleep() == ZERO {
            client.drain();
        }
    }
}

#[cfg(unix)]
#[cfg_attr(mio_unsupported_force_poll_poll, ignore)]
#[test]
fn io_readiness_is_readable() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let mut el = event_loop();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let jh = el.handle().spawn(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 5];
        sock.read_exact(&mut buf).await.unwrap();
        buf
    });
    el.drain();
    let addr = addr_rx.recv().unwrap();
    assert!(!el.readable_now(), "nothing pending");

    let mut sock = std::net::TcpStream::connect(addr).unwrap();
    assert!(
        el.readable(Duration::from_secs(1)),
        "accept readiness, with no thread involved"
    );
    el.drain();
    // The accepted socket's own registration reports it writable.
    while el.readable_now() {
        el.drain();
    }
    assert!(!jh.is_finished());

    std::io::Write::write_all(&mut sock, b"hello").unwrap();
    assert!(el.readable(Duration::from_secs(1)));
    el.pump_fd(|| jh.is_finished());
}

#[cfg(unix)]
#[test]
fn without_io_driver_event_fd_is_none() {
    let el = Builder::new_current_thread()
        .enable_time()
        .build_event_loop()
        .unwrap();
    assert!(el.event_fd().is_none());
}

// ===== tick =====

#[cfg(target_has_atomic = "64")]
#[test]
fn metrics_include_the_completed_batch() {
    let mut el = event_loop();
    let metrics = el.handle().metrics();
    el.handle().spawn(tokio::task::yield_now());

    assert_eq!(el.tick(1), 1);
    assert_eq!(metrics.worker_poll_count(0), 1);
    assert_eq!(metrics.worker_local_schedule_count(0), 1);
    assert_eq!(el.park_and_tick(None, 1), 1);
    assert_eq!(metrics.worker_poll_count(0), 2);
}

#[test]
fn max_tasks_bounds_the_batch() {
    let mut el = event_loop();
    let ran = Arc::new(AtomicUsize::new(0));
    for _ in 0..6 {
        let r = ran.clone();
        el.handle().spawn(async move {
            r.fetch_add(1, SeqCst);
        });
    }
    assert_eq!(el.tick(0), 0, "turns the driver without running tasks");
    assert_eq!(ran.load(SeqCst), 0);
    assert_eq!(el.next_sleep(), ZERO);
    assert_eq!(el.tick(4), 4);
    assert_eq!(ran.load(SeqCst), 4);
    assert_eq!(el.next_sleep(), ZERO, "two remain");
    assert_eq!(el.tick(4), 2);
    assert_eq!(ran.load(SeqCst), 6);
    assert_eq!(el.next_sleep(), None);
}

#[test]
fn yields_report_ready_work() {
    let mut el = local_event_loop();
    let turns = Rc::new(Cell::new(0));
    let t = turns.clone();
    let jh = el.spawn_local(async move {
        for _ in 0..10 {
            t.set(t.get() + 1);
            tokio::task::yield_now().await;
        }
    });
    let mut ticks = 0;
    while !jh.is_finished() {
        assert_eq!(el.next_sleep(), ZERO, "ready while the task is yielding");
        assert_eq!(el.tick(64), 1, "one poll per yield");
        ticks += 1;
        assert!(ticks <= 11);
    }
    assert_eq!(turns.get(), 10);
    assert_eq!(el.next_sleep(), None);
}

#[test]
fn spawn_from_another_thread_via_handle() {
    let mut el = event_loop();
    let handle = el.handle().clone();
    let jh = std::thread::spawn(move || handle.spawn(async { 11 }))
        .join()
        .unwrap();
    assert_eq!(el.next_sleep(), ZERO);
    el.pump_park(|| jh.is_finished());
}

#[test]
fn enter_binds_tokio_spawn() {
    let mut el = event_loop();
    let jh = {
        let _guard = el.enter();
        tokio::spawn(async { 2 })
    };
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());
}

#[test]
fn unhandled_panic_shutdown_panics_tick() {
    let mut el = Builder::new_current_thread()
        .unhandled_panic(tokio::runtime::UnhandledPanic::ShutdownRuntime)
        .build_event_loop()
        .unwrap();
    el.handle().spawn(async { panic!("task panicked") });
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| el.tick(64)));
    assert!(res.is_err(), "tick reports the shutdown as a panic");
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| el.park_and_tick(None, 64)));
    assert!(
        res.is_err(),
        "and so does every turn after it, without waiting"
    );
    let start = Instant::now();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        el.park(Some(Duration::from_secs(5)))
    }));
    assert!(res.is_err(), "a park included");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn work_queued_by_a_tick_that_unwinds_is_reported() {
    let mut el = Builder::new_current_thread()
        .on_after_task_poll(|_| {
            tokio::spawn(async {});
            panic!("hook panicked");
        })
        .build_event_loop()
        .unwrap();
    el.handle().spawn(async {});
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| el.tick(1)));
    assert!(res.is_err());
    assert_eq!(el.next_sleep(), ZERO);
}

#[test]
fn tick_inside_a_runtime_panics() {
    let mut el = event_loop();
    let rt = Builder::new_current_thread().build().unwrap();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async { el.tick(1) })
    }));
    assert!(res.is_err());
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async { el.park(ZERO) })
    }));
    assert!(res.is_err());
    assert_eq!(el.tick(1), 0, "the loop is intact");
}

// ===== park =====

#[test]
fn park_returns_on_unpark_from_another_thread() {
    let mut el = event_loop();
    // Nothing is armed, so only the unpark ends the park, before it or
    // during it.
    let unparker = el.unparker();
    let t = std::thread::spawn(move || unparker.unpark());
    el.park(None);
    t.join().unwrap();

    // An unpark before the park makes it return at once.
    el.unparker().unpark();
    let start = Instant::now();
    el.park(None);
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// An unpark carries no task or timer, but it is work for the host: the
/// contract that `next_sleep` is `Some(ZERO)` whenever the host should tick
/// holds for it too, until a tick or park consumes it.
#[test]
fn unpark_is_reported_by_next_sleep() {
    let mut el = event_loop();
    el.drain();
    assert_eq!(el.next_sleep(), None);

    el.unparker().unpark();
    assert_eq!(el.next_sleep(), ZERO);
    el.tick(0);
    assert_eq!(el.next_sleep(), None);

    el.unparker().unpark();
    assert_eq!(el.next_sleep(), ZERO);
    el.park(None);
    assert_eq!(el.next_sleep(), None);
}

/// An unpark that arrives during `park` or `park_and_tick` is consumed by that
/// turn and does not leave the next one immediately woken.
#[test]
fn unpark_during_park_is_consumed_once() {
    use tokio::runtime::event_loop::Unparker;

    fn check(park_and_tick: bool) {
        let slot: Arc<std::sync::OnceLock<Unparker>> = Arc::new(std::sync::OnceLock::new());
        let hook_slot = slot.clone();
        let mut el = Builder::new_current_thread()
            .enable_all()
            .on_thread_park(move || {
                hook_slot.get().unwrap().unpark();
            })
            .build_event_loop()
            .unwrap();
        slot.set(el.unparker()).unwrap();
        if park_and_tick {
            assert_eq!(el.park_and_tick(Some(Duration::from_secs(5)), 64), 0);
        } else {
            el.park(Some(Duration::from_secs(5)));
        }
        assert_eq!(el.next_sleep(), None);
    }

    check(false);
    check(true);
}

/// An unpark during a tick finds no idle host to wake, so nothing reaches
/// the driver: the park that takes it does not wait.
#[test]
fn unpark_during_a_tick_ends_the_next_park() {
    let mut el = event_loop();
    let unparker = el.unparker();
    el.handle().spawn(async move { unparker.unpark() });
    assert_eq!(el.tick(64), 1);
    assert_eq!(el.next_sleep(), ZERO);

    let start = Instant::now();
    el.park(Some(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(el.next_sleep(), None);
}

#[test]
fn park_returns_at_once_with_ready_work() {
    let mut el = event_loop();
    el.handle().spawn(async {});
    let start = Instant::now();
    el.park(None);
    assert!(start.elapsed() < Duration::from_secs(1), "queued spawn");

    // The driver's wakeup for the spawn was consumed by a tick that did not
    // run the task: the task alone must keep park from blocking.
    assert_eq!(el.tick(0), 0);
    assert_eq!(el.next_sleep(), ZERO);
    let start = Instant::now();
    el.park(None);
    assert!(start.elapsed() < Duration::from_secs(1), "injected task");
    assert_eq!(el.tick(64), 1);

    // Likewise a task left in the local queue by `max_tasks`.
    let mut el = local_event_loop();
    let yielder = el.spawn_local(async {
        tokio::task::yield_now().await;
    });
    el.spawn_local(async {});
    assert_eq!(el.tick(1), 1);
    assert_eq!(el.next_sleep(), ZERO);
    let start = Instant::now();
    el.park(None);
    assert!(start.elapsed() < Duration::from_secs(1), "local task");
    el.drain();
    assert!(yielder.is_finished());
}

#[test]
fn park_hooks_only_run_when_idle() {
    let (parks, on_park) = counter();
    let (unparks, on_unpark) = counter();
    let mut el = Builder::new_current_thread()
        .on_thread_park(move || {
            on_park();
            tokio::spawn(async {});
        })
        .on_thread_unpark(on_unpark)
        .build_event_loop()
        .unwrap();

    let queued = el.handle().spawn(async {});
    el.park(None);
    assert_eq!(el.park_and_tick(None, 1), 1);
    assert!(queued.is_finished(), "the hook must not jump the queue");
    el.park(ZERO);
    assert_eq!(parks.load(SeqCst), 0);
    assert_eq!(unparks.load(SeqCst), 0);

    // Once idle, the hook can supply work for the next batch.
    el.park(Some(Duration::from_secs(1)));
    assert_eq!(el.next_sleep(), ZERO);
    assert_eq!(el.park_and_tick(None, 1), 1);
    assert_eq!(parks.load(SeqCst), 1);
    assert_eq!(unparks.load(SeqCst), 1);
}

#[test]
fn park_returns_on_io() {
    let mut el = event_loop();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let jh = el.handle().spawn(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        listener.accept().await.unwrap();
    });
    el.drain();
    let addr = addr_rx.recv().unwrap();
    let t = std::thread::spawn(move || std::net::TcpStream::connect(addr).unwrap());
    let start = Instant::now();
    el.park(None);
    assert!(start.elapsed() < Duration::from_secs(1));
    el.pump_park(|| jh.is_finished());
    drop(t.join().unwrap());
}

#[test]
fn handle_block_on_from_another_thread() {
    let mut el = paused_local_event_loop();
    let (tx, rx) = oneshot::channel::<u32>();
    let handle = el.handle().clone();
    let t = std::thread::spawn(move || {
        handle.block_on(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            rx.await.unwrap()
        })
    });
    el.spawn_local(async move { tx.send(9).unwrap() });
    // Its timer is served by the host's turns of the driver.
    el.pump_park(|| t.is_finished());
    assert_eq!(t.join().unwrap(), 9);
}

// ===== on_work_available =====

#[test]
fn on_work_available_once_per_tick() {
    let (n, f) = counter();
    let mut el = paused_builder()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();
    assert_eq!(n.load(SeqCst), 0);

    el.handle().spawn(async {});
    assert_eq!(n.load(SeqCst), 1, "a spawn is a wakeup");
    el.handle().spawn(async {});
    assert_eq!(n.load(SeqCst), 1, "coalesced until the tick");
    assert_eq!(el.tick(64), 2);
    assert_eq!(n.load(SeqCst), 1);

    let handle = el.handle().clone();
    std::thread::spawn(move || handle.spawn(async {}))
        .join()
        .unwrap();
    assert_eq!(n.load(SeqCst), 2, "from another thread");
    el.drain();

    el.unparker().unpark();
    assert_eq!(n.load(SeqCst), 3, "an unpark is a wakeup");
    el.drain();

    // A nearer timer registered elsewhere while the host is idle.
    let handle = el.handle().clone();
    let (registered_tx, registered_rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        handle.block_on(async {
            let sleep = tokio::time::sleep(Duration::from_millis(10));
            tokio::pin!(sleep);
            std::future::poll_fn(|cx| {
                assert!(sleep.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            registered_tx.send(()).unwrap();
            sleep.await
        })
    });
    registered_rx.recv().unwrap();
    assert_eq!(n.load(SeqCst), 4, "a nearer timer from elsewhere");
    el.pump_park(|| t.is_finished());
    t.join().unwrap();
    assert_eq!(n.load(SeqCst), 4, "nothing more while the host drives");

    // Timers and wakes from within a tick do not notify the host.
    let before = n.load(SeqCst);
    let jh = el.handle().spawn(async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        tokio::spawn(async {}).await.unwrap();
    });
    assert_eq!(n.load(SeqCst), before + 1);
    el.pump_park(|| jh.is_finished());
    assert_eq!(n.load(SeqCst), before + 1);

    // Nor does a remote wake during a tick: `next_sleep` reports its work.
    // It does not use up the idle period's notification either.
    let before = n.load(SeqCst);
    let handle = el.handle().clone();
    el.handle().spawn(async move {
        std::thread::spawn(move || handle.spawn(async {}))
            .join()
            .unwrap();
    });
    assert_eq!(n.load(SeqCst), before + 1);
    assert_eq!(el.tick(1), 1);
    assert_eq!(n.load(SeqCst), before + 1, "suppressed during the tick");
    assert_eq!(el.next_sleep(), ZERO, "reported here instead");
    el.handle().spawn(async {});
    assert_eq!(n.load(SeqCst), before + 2, "the next idle wakeup notifies");
    el.drain();

    // An explicit unpark carries no work, but one from within a tick is
    // reported the same way.
    let before = n.load(SeqCst);
    let unparker = el.unparker();
    el.handle().spawn(async move { unparker.unpark() });
    assert_eq!(n.load(SeqCst), before + 1);
    assert_eq!(el.tick(1), 1);
    assert_eq!(n.load(SeqCst), before + 1, "suppressed during the tick");
    assert_eq!(el.next_sleep(), ZERO, "reported here instead");
    el.drain();
    assert_eq!(el.next_sleep(), None);
}

#[test]
fn on_work_available_not_for_io() {
    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .enable_all()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let jh = el.handle().spawn(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        listener.accept().await.unwrap();
    });
    el.drain();
    let before = n.load(SeqCst);
    let _sock = std::net::TcpStream::connect(addr_rx.recv().unwrap()).unwrap();
    el.pump_park(|| jh.is_finished());
    assert_eq!(
        n.load(SeqCst),
        before,
        "I/O readiness is the reactor's to report"
    );
}

#[test]
fn on_work_available_without_io_driver() {
    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .enable_time()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    assert_eq!(n.load(SeqCst), 1);
    el.drain();
    std::thread::spawn(move || tx.send(3).unwrap())
        .join()
        .unwrap();
    assert_eq!(n.load(SeqCst), 2);
    el.pump_park(|| jh.is_finished());
}

/// A loop that is shut down has no host to notify, of the wakes between
/// the tasks it drops or of a wakeup after them.
#[test]
fn on_work_available_not_after_shutdown() {
    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    el.handle().spawn(async move {
        let _tx = tx;
        std::future::pending::<()>().await
    });
    el.handle().spawn(async move {
        let _ = rx.await;
    });
    el.drain();
    let unparker = el.unparker();
    let before = n.load(SeqCst);

    drop(el);
    unparker.unpark();
    assert_eq!(n.load(SeqCst), before);
}

// ===== time =====

/// A paused clock has no wait for a timer: `next_sleep` reports none, and a
/// tick with nothing to run advances the clock to the timer.
#[test]
fn paused_clock_advances_in_an_idle_tick() {
    let ms = Duration::from_millis;
    let mut el = paused_event_loop();
    let now = |el: &EventLoop| {
        let _enter = el.enter();
        tokio::time::Instant::now()
    };
    let start = now(&el);

    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(20)).await });
    assert_eq!(el.tick(64), 1);
    assert_eq!(el.next_sleep(), ZERO);

    // Not with a task to run, nor after an unpark.
    el.handle().spawn(async {});
    assert_eq!(el.tick(64), 1);
    el.unparker().unpark();
    assert_eq!(el.tick(64), 0);
    assert_eq!(now(&el) - start, ms(0));

    assert_eq!(el.tick(64), 1);
    assert_eq!(now(&el) - start, ms(20));
    assert!(jh.is_finished());
    assert_eq!(el.next_sleep(), None);
}

/// Each timer fires at its deadline, in deadline order.
#[test]
fn paused_timers_fire_at_their_deadlines() {
    fn check(mut el: impl Loop) {
        let sleeps = [30, 10, 20, 20, 3_600_000].map(Duration::from_millis);
        let fired = Arc::new(std::sync::Mutex::new(Vec::new()));
        for sleep in sleeps {
            let fired = fired.clone();
            el.handle().spawn(async move {
                let start = tokio::time::Instant::now();
                tokio::time::sleep(sleep).await;
                fired.lock().unwrap().push((sleep, start.elapsed()));
            });
        }
        el.drain();

        let mut expected = sleeps.map(|sleep| (sleep, sleep));
        expected.sort();
        assert_eq!(*fired.lock().unwrap(), expected);
        assert_eq!(el.next_sleep(), None);
    }

    check(paused_event_loop());
    check(paused_local_event_loop());
}

/// A `spawn_blocking` task holds a paused clock back, as in `block_on`, and
/// the wait for the timer is then the host's.
#[test]
fn spawn_blocking_holds_a_paused_clock() {
    let ms = Duration::from_millis;
    let mut el = paused_event_loop();
    let (release, released) = std::sync::mpsc::channel::<()>();
    el.handle().spawn_blocking(move || {
        let _ = released.recv();
    });
    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(20)).await });
    el.drain();
    assert_eq!(el.next_sleep(), Some(ms(20)));
    assert_eq!(el.tick(64), 0);
    assert!(!jh.is_finished());

    drop(release);
    el.pump_park(|| jh.is_finished());
}

/// The only test in this file that waits.
#[test]
fn timers_fire_on_the_real_clock() {
    support::event_loop::timers_fire_on_the_real_clock(true);
}

/// A park's wait is the driver's, where a paused clock advances instead, by
/// no more than the park's timeout.
#[test]
fn paused_clock_advances_in_a_park() {
    let ms = Duration::from_millis;
    let mut el = paused_event_loop();
    let now = |el: &EventLoop| {
        let _enter = el.enter();
        tokio::time::Instant::now()
    };
    let start = now(&el);
    el.park(Some(ms(5)));
    assert_eq!(now(&el) - start, ms(5), "with no timer, by the timeout");
    let start = now(&el);

    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(50)).await });
    assert_eq!(el.tick(64), 1);
    el.park(Some(ms(20)));
    assert_eq!(now(&el) - start, ms(20));
    el.park(None);
    assert_eq!(now(&el) - start, ms(50));
    assert!(!jh.is_finished(), "a park runs no tasks");
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());

    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(10)).await });
    assert_eq!(el.tick(64), 1);
    assert_eq!(el.park_and_tick(None, 64), 1, "the wait and its batch");
    assert_eq!(now(&el) - start, ms(60));
    assert!(jh.is_finished());

    // A host that parks for `next_sleep`, which is zero for a paused timer.
    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(10)).await });
    assert_eq!(el.tick(64), 1);
    let mut turns = 0;
    while !jh.is_finished() {
        el.park_and_tick(el.next_sleep(), 64);
        turns += 1;
        assert!(turns < 100, "the clock does not advance");
    }
    assert_eq!(now(&el) - start, ms(70));
    assert!(jh.is_finished());

    // A park with a non-zero timeout advances at most by that timeout,
    // not a second time to the next timer deadline.
    let jh = el
        .handle()
        .spawn(async move { tokio::time::sleep(ms(50)).await });
    assert_eq!(el.tick(64), 1);
    assert_eq!(el.park_and_tick(Some(ms(20)), 64), 0);
    assert_eq!(now(&el) - start, ms(90));
    assert!(!jh.is_finished());
    assert_eq!(el.park_and_tick(Some(ms(30)), 64), 1);
    assert_eq!(now(&el) - start, ms(120));
    assert!(jh.is_finished());
}

// ===== lifecycle =====

#[test]
#[should_panic(expected = "multi_thread is not supported for an event loop")]
fn multi_thread_event_loop_panics() {
    let _ = Builder::new_multi_thread().build_event_loop();
}

#[test]
#[should_panic(expected = "multi_thread is not supported for an event loop")]
fn multi_thread_local_event_loop_panics() {
    let _ = Builder::new_multi_thread().build_local_event_loop(LocalOptions::default());
}

#[test]
#[should_panic(expected = "`on_work_available` requires `build_event_loop`")]
fn on_work_available_without_event_loop_panics() {
    let _ = Builder::new_current_thread()
        .on_work_available(|| {})
        .build();
}

#[test]
#[should_panic(expected = "`on_work_available` requires `build_event_loop`")]
fn on_work_available_without_local_event_loop_panics() {
    let _ = Builder::new_current_thread()
        .on_work_available(|| {})
        .build_local(LocalOptions::default());
}

#[test]
fn without_time_driver() {
    let mut el = Builder::new_current_thread()
        .enable_io()
        .build_event_loop()
        .unwrap();
    assert_eq!(el.next_sleep(), None);
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    el.drain();
    assert_eq!(el.next_sleep(), None);
    std::thread::spawn(move || tx.send(3).unwrap())
        .join()
        .unwrap();
    el.pump_park(|| jh.is_finished());
}

#[test]
fn without_any_driver() {
    let mut el = Builder::new_current_thread().build_event_loop().unwrap();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    el.drain();
    std::thread::spawn(move || tx.send(3).unwrap())
        .join()
        .unwrap();
    el.pump_park(|| jh.is_finished());
}

#[test]
fn drop_cancels_tasks() {
    struct Flag(Arc<AtomicUsize>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.fetch_add(1, SeqCst);
        }
    }

    let mut el = event_loop();
    let dropped = Arc::new(AtomicUsize::new(0));
    let flag = Flag(dropped.clone());
    el.handle().spawn(async move {
        let _flag = flag;
        let _listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    el.drain();
    assert_eq!(dropped.load(SeqCst), 0);
    let start = Instant::now();
    drop(el);
    assert_eq!(dropped.load(SeqCst), 1, "drop shuts the runtime down");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn shutdown_methods() {
    let el = event_loop();
    el.handle().spawn(std::future::pending::<()>());
    el.shutdown_background();

    let el = local_event_loop();
    el.spawn_local(std::future::pending::<()>());
    el.shutdown_timeout(Duration::from_millis(10));
}

#[test]
fn spawn_local_with_rc() {
    let mut el = local_event_loop();
    let rc = Rc::new(5);
    let rc2 = rc.clone();
    let jh = el.spawn_local(async move { *rc2 + 1 });
    el.pump_park(|| jh.is_finished());
    assert_eq!(Rc::strong_count(&rc), 1);
}

#[test]
fn event_loop_ticks_on_another_thread() {
    let mut el = event_loop();
    let jh = el.handle().spawn(async { 4 });
    let t = std::thread::spawn(move || {
        el.pump_park(|| jh.is_finished());
        el.handle().block_on(jh).unwrap()
    });
    assert_eq!(t.join().unwrap(), 4);
}

#[test]
fn tick_with_delivers_work_without_notifying_host() {
    fn probe(el: &impl Loop) -> impl Fn() -> bool {
        #[cfg(unix)]
        {
            let fd = el.event_fd();
            move || fd.is_some_and(|fd| wait_any(&[fd], Duration::ZERO)[0])
        }
        #[cfg(not(unix))]
        {
            let _ = el;
            || false
        }
    }

    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .enable_all()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();

    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    el.drain();
    assert_eq!(el.next_sleep(), None);
    let before = n.load(SeqCst);
    let readable = probe(&el);

    let (ran, was_readable) = el.tick_with(64, || {
        tx.send(7).unwrap();
        readable()
    });
    assert_eq!(ran, 1);
    assert!(!was_readable);
    assert!(jh.is_finished());
    assert_eq!(n.load(SeqCst), before);
    assert_eq!(el.next_sleep(), None);

    let (ran, (jh, was_readable)) = el.tick_with(64, || {
        let jh = tokio::spawn(async { 11u32 });
        (jh, readable())
    });
    assert_eq!(ran, 1);
    assert!(!was_readable);
    assert!(jh.is_finished());
    assert_eq!(n.load(SeqCst), before);

    // LocalEventLoop: `spawn_local` also works inside `tick_with`.
    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .enable_all()
        .on_work_available(f)
        .build_local_event_loop(LocalOptions::default())
        .unwrap();
    let rc = Rc::new(5u32);
    let rc2 = rc.clone();
    assert_eq!(el.next_sleep(), None);
    let readable = probe(&el);
    let (ran, (jh, was_readable)) = el.tick_with(64, || {
        let jh = tokio::task::spawn_local(async move { *rc2 + 1 });
        (jh, readable())
    });
    assert_eq!(ran, 1);
    assert!(!was_readable);
    assert!(jh.is_finished());
    assert_eq!(Rc::strong_count(&rc), 1);
    assert_eq!(n.load(SeqCst), 0);
}

#[test]
fn tick_with_panic_leaves_loop_usable() {
    let (n, f) = counter();
    let mut el = Builder::new_current_thread()
        .enable_all()
        .on_work_available(f)
        .build_event_loop()
        .unwrap();
    let (tx, rx) = oneshot::channel::<u32>();
    let jh = el.handle().spawn(async move { rx.await.unwrap() });
    el.drain();
    assert_eq!(el.next_sleep(), None);
    let before = n.load(SeqCst);

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        el.tick_with(64, || {
            tx.send(9).unwrap();
            panic!("boom");
        });
    }));
    assert!(res.is_err());
    assert_eq!(n.load(SeqCst), before);
    assert_eq!(el.next_sleep(), ZERO);
    assert_eq!(el.tick(64), 1);
    assert!(jh.is_finished());
}
