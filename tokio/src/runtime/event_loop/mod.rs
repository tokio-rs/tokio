//! A manually driven `current_thread` runtime.
//!
//! Unlike a standard [`Runtime`], an [`EventLoop`] (or [`LocalEventLoop`]) does
//! not park a thread on its own. Instead, you drive it explicitly by calling
//! [`EventLoop::tick`], which makes it possible to embed Tokio inside an
//! existing event loop such as libuv, a GUI toolkit, or a custom reactor.
//!
//! Use [`Builder::build_event_loop`] for a `Send + Sync` event loop, or
//! [`Builder::build_local_event_loop`] for a `!Send` [`LocalEventLoop`] that
//! supports [`spawn_local`](LocalEventLoop::spawn_local).
//!
//! # Driving the event loop
//!
//! There are three ways to wait until the event loop has work:
//!
//! 1. **Wait on a file descriptor (Unix):** Add [`EventLoop::event_fd`] to your
//!    host's `poll`, `epoll`, or `kqueue` set and use [`EventLoop::next_sleep`]
//!    as the timeout. This wakes on all events except timers.
//! 2. **Wait on a callback (without I/O):** Register [`on_work_available`] to
//!    wake your host loop, and sleep for [`EventLoop::next_sleep`]. This works
//!    on all platforms, but does not report I/O readiness.
//! 3. **Block in Tokio:** Call [`EventLoop::park_and_tick`] to let Tokio wait
//!    for I/O, timers, and wakeups. This works on all platforms.
//!
//! When driving with `tick`, keep calling it until [`EventLoop::next_sleep`] is
//! no longer `Some(Duration::ZERO)`. Wakeups that arrive *while* `tick` is
//! running are reported through `next_sleep` rather than `event_fd` or
//! `on_work_available`.
//!
//! [`Builder::build_event_loop`]: crate::runtime::Builder::build_event_loop
//! [`Builder::build_local_event_loop`]: crate::runtime::Builder::build_local_event_loop
//! [`on_work_available`]: crate::runtime::Builder::on_work_available
//!
//! # Examples
//!
//! ## Waiting on `event_fd` (Unix)
//!
//! A host that integrates with `poll(2)`, `epoll`, or `kqueue` adds
//! [`EventLoop::event_fd`] to its wait set and uses [`EventLoop::next_sleep`]
//! as its timeout. Positive timeouts should be rounded up to the poller's
//! resolution so a sub-millisecond wait does not spin.
//!
//! ```no_run
//! # #[cfg(unix)]
//! # fn main() -> std::io::Result<()> {
//! use std::time::Duration;
//! use tokio::runtime::Builder;
//!
//! let mut el = Builder::new_current_thread()
//!     .enable_all()
//!     .build_event_loop()?;
//!
//! let done = el.handle().spawn(async {
//!     tokio::time::sleep(Duration::from_millis(10)).await;
//! });
//!
//! let fd = el.event_fd().expect("the I/O driver is enabled");
//! while !done.is_finished() {
//!     let timeout = el.next_sleep().map_or(-1, |t| {
//!         t.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
//!     });
//!     if timeout != 0 {
//!         let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
//!         unsafe { libc::poll(&mut pfd, 1, timeout) };
//!     }
//!     loop {
//!         el.tick(64);
//!         if el.next_sleep() != Some(Duration::ZERO) {
//!             break;
//!         }
//!     }
//! }
//! # Ok(()) }
//! # #[cfg(not(unix))]
//! # fn main() {}
//! ```
//!
//! ## Waiting on a callback without the I/O driver
//!
//! A host without a descriptor-based wait can post to its own queue from
//! [`on_work_available`] and sleep on it for [`EventLoop::next_sleep`].
//!
//! ```
//! use std::sync::mpsc;
//! use std::time::Duration;
//! use tokio::runtime::Builder;
//!
//! # fn main() -> std::io::Result<()> {
//! let (tx, host_queue) = mpsc::channel();
//! let mut el = Builder::new_current_thread()
//!     .enable_time()
//!     .on_work_available(move || { let _ = tx.send(()); })
//!     .build_event_loop()?;
//!
//! let done = el.handle().spawn(async {
//!     tokio::time::sleep(Duration::from_millis(10)).await;
//! });
//!
//! while !done.is_finished() {
//!     match el.next_sleep() {
//!         Some(Duration::ZERO) => {}
//!         Some(timeout) => { let _ = host_queue.recv_timeout(timeout); }
//!         None => { let _ = host_queue.recv(); }
//!     }
//!     while host_queue.try_recv().is_ok() {}
//!     el.tick(64);
//! }
//! # Ok(()) }
//! ```
//!
//! ## Blocking in `park_and_tick`
//!
//! When Tokio owns the thread's wait, [`EventLoop::park_and_tick`] blocks until
//! I/O, a timer, or a wakeup arrives, and can be interrupted from another
//! thread with an [`Unparker`].
//!
//! ```
//! # #[cfg(not(target_family = "wasm"))]
//! # fn main() -> std::io::Result<()> {
//! use std::sync::atomic::{AtomicBool, Ordering};
//! use std::sync::Arc;
//! use tokio::runtime::Builder;
//!
//! let mut el = Builder::new_current_thread()
//!     .enable_all()
//!     .build_event_loop()?;
//!
//! let stop = Arc::new(AtomicBool::new(false));
//! let stop_bg = stop.clone();
//! let unparker = el.unparker();
//! let handle = std::thread::spawn(move || {
//!     stop_bg.store(true, Ordering::Release);
//!     unparker.unpark();
//! });
//!
//! while !stop.load(Ordering::Acquire) {
//!     el.park_and_tick(None, 64);
//! }
//! handle.join().unwrap();
//! # Ok(()) }
//! # #[cfg(target_family = "wasm")]
//! # fn main() {}
//! ```
//!
//! ## `!Send` tasks and delivering host events with `tick_with`
//!
//! Use [`Builder::build_local_event_loop`] to spawn `!Send` futures with
//! [`LocalEventLoop::spawn_local`]. When the host itself needs to wake or
//! spawn tasks right before ticking, [`LocalEventLoop::tick_with`] runs that
//! closure inside the turn so wakeups queue directly without triggering
//! `event_fd` or [`on_work_available`].
//!
//! ```
//! use std::cell::Cell;
//! use std::rc::Rc;
//! use tokio::runtime::{Builder, LocalOptions};
//! use tokio::sync::oneshot;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut el = Builder::new_current_thread()
//!     .enable_all()
//!     .build_local_event_loop(LocalOptions::default())?;
//!
//! let count = Rc::new(Cell::new(0));
//! let count_task = count.clone();
//! let (tx, rx) = oneshot::channel();
//!
//! let done = el.spawn_local(async move {
//!     let val = rx.await.unwrap();
//!     count_task.set(val);
//! });
//!
//! // Advance the task until it awaits `rx`.
//! el.tick(64);
//! assert!(!done.is_finished());
//!
//! // Deliver the host event and run the woken task in the same turn.
//! el.tick_with(64, || { let _ = tx.send(42); });
//! assert!(done.is_finished());
//! assert_eq!(count.get(), 42);
//! # Ok(()) }
//! ```

use crate::loom::sync::Arc;
use crate::runtime::local_runtime::LocalRuntime;
use crate::runtime::scheduler::current_thread::{self, CurrentThread};
use crate::runtime::{context, EnterGuard, Handle, Runtime};
use crate::task::JoinHandle;

use std::future::Future;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::time::Duration;

// Under JSPI a zero-duration park yields to the host by suspending, but a
// tick runs from the host's own loop, with nothing to suspend.
#[cfg(all(target_os = "emscripten", not(target_feature = "atomics")))]
use crate::runtime::jspi::host_turn;

#[cfg(not(all(target_os = "emscripten", not(target_feature = "atomics"))))]
fn host_turn<R>(f: impl FnOnce() -> R) -> R {
    f()
}

// A park's wait is a suspension there. Without JSPI it could only spin,
// holding the host loop that delivers the events it waits for.
#[cfg(all(target_os = "emscripten", not(target_feature = "atomics")))]
fn assert_can_park() {
    assert!(
        crate::runtime::jspi::jspi_enabled(),
        "cannot park an event loop on wasm32-unknown-emscripten: it suspends \
         on the host event loop, which needs the build to link `-sJSPI`. \
         Call `tick` from a host callback instead"
    );
}

#[cfg(not(all(target_os = "emscripten", not(target_feature = "atomics"))))]
fn assert_can_park() {}

/// A `current_thread` [`Runtime`] driven manually by a host event loop.
///
/// Created with [`Builder::build_event_loop`]. Call [`tick`](Self::tick) (or
/// [`park_and_tick`](Self::park_and_tick)) to poll the runtime's drivers and
/// run up to `max_tasks` ready tasks. [`Builder::event_interval`] does not
/// apply; instead, `max_tasks` controls how many tasks run between driver
/// polls.
///
/// Like [`Runtime`], `EventLoop` is `Send + Sync`, and tasks can be spawned
/// from any thread via [`Handle`]. For `!Send` futures, see [`LocalEventLoop`].
///
/// Dropping an `EventLoop` shuts down the underlying runtime, just like
/// dropping a [`Runtime`]. If you registered [`event_fd`](Self::event_fd) with
/// a host poller, remove it before dropping the loop.
///
/// See the [module-level documentation](self) for the driving contract and
/// examples.
///
/// [`Builder::build_event_loop`]: crate::runtime::Builder::build_event_loop
/// [`Builder::event_interval`]: crate::runtime::Builder::event_interval
#[derive(Debug)]
pub struct EventLoop {
    core: Core<Runtime>,
}

/// A manually driven [`LocalRuntime`] that supports `!Send` futures.
///
/// Created with [`Builder::build_local_event_loop`]. This provides the same API
/// as [`EventLoop`], plus [`spawn_local`](Self::spawn_local) for spawning
/// `!Send` futures. Like [`LocalRuntime`], it is `!Send` and must remain on the
/// thread that created it.
///
/// See the [module-level documentation](self) for the driving contract and
/// examples.
///
/// [`Builder::build_local_event_loop`]: crate::runtime::Builder::build_local_event_loop
#[derive(Debug)]
pub struct LocalEventLoop {
    core: Core<LocalRuntime>,
}

/// What both event loops share.
#[derive(Debug)]
struct Core<R> {
    runtime: R,
    /// Whether the last tick or park left tasks in the local queue. The
    /// local queue only changes while the loop is ticked or parked.
    local_ready: bool,
}

/// `Runtime` or `LocalRuntime`, built `current_thread`.
trait Scheduler {
    fn handle(&self) -> &Handle;
    fn current_thread(&self) -> &CurrentThread;
}

impl Scheduler for Runtime {
    fn handle(&self) -> &Handle {
        Runtime::handle(self)
    }
    fn current_thread(&self) -> &CurrentThread {
        Runtime::current_thread(self)
    }
}

impl Scheduler for LocalRuntime {
    fn handle(&self) -> &Handle {
        LocalRuntime::handle(self)
    }
    fn current_thread(&self) -> &CurrentThread {
        LocalRuntime::current_thread(self)
    }
}

impl<R: Scheduler> Core<R> {
    fn new(runtime: R) -> Core<R> {
        runtime.handle().inner.as_current_thread().set_host_idle();
        Core {
            runtime,
            local_ready: false,
        }
    }

    fn handle(&self) -> &Handle {
        self.runtime.handle()
    }

    fn tick(&mut self, max_tasks: usize) -> usize {
        self.tick_with(max_tasks, || {}).0
    }

    fn tick_with<T>(&mut self, max_tasks: usize, f: impl FnOnce() -> T) -> (usize, T) {
        host_turn(|| self.turn(|scheduler, handle| scheduler.tick_with(handle, max_tasks, f)))
    }

    fn park(&mut self, timeout: Option<Duration>) {
        assert_can_park();
        self.turn(|scheduler, handle| scheduler.park(handle, timeout).map(|local| ((), local)))
    }

    fn park_and_tick(&mut self, timeout: Option<Duration>, max_tasks: usize) -> usize {
        assert_can_park();
        self.turn(|scheduler, handle| scheduler.park_and_tick(handle, timeout, max_tasks))
    }

    /// A tick or park, which returns its result and whether it left tasks in
    /// the local queue, or `None` if a task panicked and the runtime is
    /// configured to shut down.
    fn turn<T>(
        &mut self,
        f: impl FnOnce(&CurrentThread, &Arc<current_thread::Handle>) -> Option<(T, bool)>,
    ) -> T {
        // A turn that unwinds may have queued tasks.
        self.local_ready = true;
        let handle = self.runtime.handle();
        let ret = context::enter_runtime(&handle.inner, false, |_| {
            f(
                self.runtime.current_thread(),
                handle.inner.as_current_thread(),
            )
        });
        self.local_ready = matches!(ret, Some((_, true)));
        match ret {
            Some((ret, _)) => ret,
            None => panic!(
                "a spawned task panicked and the runtime is configured to shut down on unhandled panic"
            ),
        }
    }

    fn next_sleep(&self) -> Option<Duration> {
        let handle = self.handle().inner.as_current_thread();
        let driver = &handle.driver;
        if handle.has_work(self.local_ready) || driver.has_io_backlog() {
            return Some(Duration::ZERO);
        }
        #[cfg(feature = "time")]
        {
            let timeout = driver.time.as_ref()?.next_timeout(&driver.clock)?;
            #[cfg(feature = "test-util")]
            match driver.clock.state() {
                // The next tick advances a paused clock to the timer, which
                // leaves the host no wait to take.
                crate::time::ClockState::Paused => return Some(Duration::ZERO),
                // Auto-advance is inhibited, so the timer cannot expire until
                // the runtime wakes for another reason.
                crate::time::ClockState::PausedInhibited => return None,
                crate::time::ClockState::Running => {}
            }
            Some(timeout)
        }
        #[cfg(not(feature = "time"))]
        {
            None
        }
    }

    #[cfg(unix)]
    fn event_fd(&self) -> Option<RawFd> {
        self.handle().inner.driver().event_fd()
    }
}

/// Wakes a parked [`EventLoop`] or [`LocalEventLoop`] from any thread.
///
/// Obtained from [`EventLoop::unparker`] or [`LocalEventLoop::unparker`].
///
/// Calling [`unpark`](Self::unpark) wakes a thread blocked in
/// [`park`](EventLoop::park) or [`park_and_tick`](EventLoop::park_and_tick). If
/// the loop is not currently parked, the wakeup is stored and consumed by the
/// next `tick`, `park`, or `park_and_tick` call (so a subsequent `park` returns
/// without blocking). Because `tick` also consumes a stored unpark, check your
/// wakeup condition after your last `tick` and before calling `park`.
///
/// While the loop is idle, `unpark` also triggers [`event_fd`](EventLoop::event_fd)
/// and [`on_work_available`], and causes [`next_sleep`](EventLoop::next_sleep)
/// to return `Some(Duration::ZERO)` until the wakeup is consumed.
///
/// [`on_work_available`]: crate::runtime::Builder::on_work_available
#[derive(Clone, Debug)]
pub struct Unparker {
    handle: Handle,
}

impl Unparker {
    /// Wakes the associated event loop. See [`Unparker`] for details.
    pub fn unpark(&self) {
        self.handle.inner.as_current_thread().unpark_host();
    }
}

macro_rules! event_loop_methods {
    () => {
        /// Returns a handle to the runtime, for spawning from any thread.
        pub fn handle(&self) -> &Handle {
            self.core.handle()
        }

        /// Enters the runtime context, so that `tokio::spawn` and
        /// runtime-aware types resolve to this event loop.
        pub fn enter(&self) -> EnterGuard<'_> {
            self.core.handle().enter()
        }

        /// Polls the I/O and timer drivers without blocking, then polls up to
        /// `max_tasks` ready tasks.
        ///
        /// Returns the number of tasks polled. Passing `max_tasks == 0` polls
        /// the drivers without running any tasks.
        ///
        /// Call this when woken or when [`next_sleep`](Self::next_sleep)
        /// elapses, and repeat while `next_sleep` returns
        /// `Some(Duration::ZERO)`. Spurious wakeups are normal, so `tick` may
        /// return `0`, and calling it with no pending work is harmless.
        ///
        /// When the clock is paused (`test-util`), calling `tick` with no ready
        /// work advances the clock to the next pending timer, matching
        /// [`Runtime::block_on`].
        ///
        /// # Panics
        ///
        /// Panics if called from within a Tokio runtime (including from one of
        /// this loop's own tasks), or if a spawned task panicked with
        /// [`UnhandledPanic::ShutdownRuntime`]. Once shut down due to an
        /// unhandled panic, the loop is unusable and subsequent calls panic as
        /// well.
        ///
        /// [`UnhandledPanic::ShutdownRuntime`]: crate::runtime::UnhandledPanic::ShutdownRuntime
        pub fn tick(&mut self, max_tasks: usize) -> usize {
            self.core.tick(max_tasks)
        }

        /// Runs `f` inside this runtime context, then ticks as
        /// [`tick`](Self::tick) does.
        ///
        /// Returns the number of tasks polled along with the return value of
        /// `f`.
        ///
        /// Use this when the host needs to wake or spawn tasks right before
        /// ticking. Running `f` inside the turn queues those wakeups directly
        /// without triggering [`event_fd`](Self::event_fd) or
        /// [`on_work_available`], and lets them run in the same turn. As in
        /// [`tick`](Self::tick), the I/O and timer drivers are still polled
        /// before running tasks.
        ///
        /// # Panics
        ///
        /// Panics under the same conditions as [`tick`](Self::tick), or if `f`
        /// performs an operation forbidden inside a runtime (such as calling
        /// [`Handle::block_on`], ticking another event loop, or dropping a
        /// [`Runtime`]). If `f` panics, the loop remains usable and any work
        /// queued before the panic is reported by
        /// [`next_sleep`](Self::next_sleep).
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        pub fn tick_with<F, R>(&mut self, max_tasks: usize, f: F) -> (usize, R)
        where
            F: FnOnce() -> R,
        {
            self.core.tick_with(max_tasks, f)
        }

        /// Returns how long the host may sleep before calling
        /// [`tick`](Self::tick) again.
        ///
        /// * `Some(Duration::ZERO)`: work is ready now. Call `tick` again
        ///   without sleeping.
        /// * `Some(d)`: no work is ready until a timer expires in `d`, unless
        ///   woken earlier.
        /// * `None`: nothing is scheduled; wait indefinitely for a wakeup.
        ///
        /// Timers never trigger [`event_fd`](Self::event_fd) or
        /// [`on_work_available`], so pass this value as your wait timeout.
        /// Round positive durations up to your poller's resolution so a
        /// sub-millisecond timeout is not truncated to zero.
        ///
        /// Wakeups that arrive while the loop is inside `tick` are reported
        /// here rather than through `event_fd` or `on_work_available`, so
        /// always tick until `next_sleep` is no longer `Some(Duration::ZERO)`
        /// before sleeping.
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        pub fn next_sleep(&self) -> Option<Duration> {
            self.core.next_sleep()
        }

        /// Returns a file descriptor that becomes readable when the loop has
        /// work other than a timer, for adding to a host wait set.
        ///
        /// The descriptor is backed by the I/O driver (for example, an `epoll`,
        /// `kqueue`, or `io_uring` descriptor, though the exact kind is not
        /// guaranteed). It is readable whenever the runtime has pending events
        /// of any kind except timers, so pass [`next_sleep`](Self::next_sleep)
        /// as your wait timeout.
        ///
        /// The descriptor is guaranteed to stay valid and not change until the
        /// runtime is shut down. The caller may only use this descriptor to
        /// poll or wait on it for readability. It is illegal to close the
        /// descriptor, consume events from it directly (for example via
        /// `epoll_wait`), or modify its registrations (for example via
        /// `epoll_ctl` or `kevent`). Doing so can violate the runtime's
        /// internal invariants and cause undefined behavior, since the I/O
        /// driver may treat reactor event tokens as internal pointers; for this
        /// reason, this method returns a [`RawFd`] rather than a
        /// [`BorrowedFd`](std::os::fd::BorrowedFd).
        ///
        /// Returns `None` if the I/O driver is disabled, or on targets whose
        /// reactor has no descriptor to expose. In those cases, use
        /// [`on_work_available`] (or [`park_and_tick`](Self::park_and_tick)
        /// when waiting on I/O).
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        #[cfg(unix)]
        #[cfg_attr(docsrs, doc(cfg(unix)))]
        pub fn event_fd(&self) -> Option<RawFd> {
            self.core.event_fd()
        }

        /// Blocks until the loop has work, a timer expires, `timeout` elapses,
        /// or [`Unparker::unpark`] is called. May return spuriously.
        ///
        /// This waits for `min(timeout, next_sleep())` and dispatches I/O
        /// readiness, signals, and due timers, without running any tasks. If
        /// work is already ready or `timeout` is `Some(Duration::ZERO)`, this
        /// polls the drivers for new I/O or timer events without blocking.
        /// Passing `None` waits indefinitely until a wakeup or timer fires.
        ///
        /// When the clock is paused (`test-util`), `park` advances the clock
        /// instead of sleeping whenever a timer or `timeout` is set.
        ///
        /// On Emscripten, `park` suspends the calling JSPI activation for a
        /// turn of the host loop even when it does not wait. Inside a plain
        /// host callback (which cannot suspend), call [`tick`](Self::tick)
        /// instead.
        ///
        /// # Panics
        ///
        /// Panics under the same conditions as [`tick`](Self::tick), and on
        /// Emscripten if the build does not link `-sJSPI`.
        pub fn park(&mut self, timeout: Option<Duration>) {
            self.core.park(timeout);
        }

        /// Waits as [`park`](Self::park) does, then polls up to `max_tasks`
        /// ready tasks.
        ///
        /// Returns the number of tasks polled. Unlike calling `park` followed
        /// by [`tick`](Self::tick), this only polls the drivers once.
        ///
        /// # Panics
        ///
        /// Panics under the same conditions as [`tick`](Self::tick) and
        /// [`park`](Self::park).
        pub fn park_and_tick(&mut self, timeout: Option<Duration>, max_tasks: usize) -> usize {
            self.core.park_and_tick(timeout, max_tasks)
        }

        /// Returns an [`Unparker`] that wakes this loop from any thread.
        pub fn unparker(&self) -> Unparker {
            Unparker {
                handle: self.core.handle().clone(),
            }
        }

        /// Shuts down the runtime, waiting for at most `duration` for all
        /// spawned work to stop.
        ///
        /// See [`Runtime::shutdown_timeout`].
        ///
        /// [`Runtime::shutdown_timeout`]: crate::runtime::Runtime::shutdown_timeout
        pub fn shutdown_timeout(self, duration: Duration) {
            self.core.runtime.shutdown_timeout(duration);
        }

        /// Shuts down the runtime without waiting for any spawned work to stop.
        ///
        /// See [`Runtime::shutdown_background`].
        ///
        /// [`Runtime::shutdown_background`]: crate::runtime::Runtime::shutdown_background
        pub fn shutdown_background(self) {
            self.core.runtime.shutdown_background();
        }
    };
}

impl EventLoop {
    pub(crate) fn new(runtime: Runtime) -> EventLoop {
        EventLoop {
            core: Core::new(runtime),
        }
    }

    event_loop_methods!();
}

impl LocalEventLoop {
    pub(crate) fn new(runtime: LocalRuntime) -> LocalEventLoop {
        LocalEventLoop {
            core: Core::new(runtime),
        }
    }

    /// Spawns a `!Send` future onto the event loop.
    ///
    /// The future is queued and will not be polled until a subsequent tick.
    /// Because `LocalEventLoop` is `!Send`, the future is guaranteed to be
    /// polled only on this thread.
    #[track_caller]
    pub fn spawn_local<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        self.core.runtime.spawn_local(future)
    }

    event_loop_methods!();
}
