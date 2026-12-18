//! A `current_thread` runtime whose wait belongs to a host event loop.
//!
//! The scheduler drives to a fixed point, then waits. A native runtime waits
//! by parking its thread in the driver; an event loop leaves the wait to the
//! host. It exposes what the host needs to wait on its behalf, a descriptor
//! that becomes readable when the loop has work, a callback for its wakeups
//! other than I/O, and the time until the soonest timer, and the host calls [`EventLoop::tick`]
//! when either fires, for one zero-timeout turn of the driver and one batch
//! of tasks. A host that would rather block can do so in
//! [`EventLoop::park_and_tick`], whose turn of the driver waits, or in
//! [`EventLoop::park`], which waits in the driver without running tasks.
//!
//! Everything that would unpark a native runtime's thread notifies the host:
//! I/O readiness and signals through the reactor's descriptor, and spawns,
//! wakes from other threads, nearer timers and [`Unparker::unpark`] through
//! the driver's waker, which is registered in the same set, and through the
//! [`on_work_available`] callback. The host's idle time is the runtime's
//! park, so as on a native runtime only the first wakeup of an idle period
//! unparks; one that arrives during a tick is reported by
//! [`EventLoop::next_sleep`]. Nothing is polled and no thread is owned.
//!
//! [`on_work_available`]: crate::runtime::Builder::on_work_available

use crate::loom::sync::Arc;
use crate::runtime::local_runtime::LocalRuntime;
use crate::runtime::scheduler::current_thread::{self, CurrentThread};
use crate::runtime::{context, AutoBox, EnterGuard, Handle, Runtime};
use crate::task::JoinHandle;
use crate::util::trace::SpawnMeta;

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

/// A runtime driven by a host event loop instead of by parking a thread.
///
/// Built with [`Builder::build_event_loop`] from a `current_thread` builder.
/// The host waits on [`event_fd`](Self::event_fd) (or for
/// [`on_work_available`]) with [`next_sleep`](Self::next_sleep) as its
/// timeout, and on either calls [`tick`](Self::tick) until `next_sleep` is
/// no longer `Some(ZERO)`:
///
/// ```ignore
/// loop {
///     el.tick(64);
///     if el.next_sleep() != Some(Duration::ZERO) {
///         break;
///     }
/// }
/// ```
///
/// A tick turns the driver and then runs one batch, bounded by the host's
/// `max_tasks`. The builder's `event_interval` does not apply: the host
/// chooses how many tasks run between turns of the driver.
///
/// Tasks are submitted through the [`Handle`] from any thread, and run in
/// batches from those ticks. [`Handle::block_on`] from another thread works
/// as on a native runtime. The event loop is `Send`: like a [`Runtime`] it
/// may be ticked from any thread, one at a time. [`LocalEventLoop`] is the
/// `!Send` counterpart with [`spawn_local`](LocalEventLoop::spawn_local).
///
/// Dropping the `EventLoop` shuts the runtime down as dropping a `Runtime`
/// does. The descriptor may be closed with it, so the host must remove it
/// from its set first.
///
/// # Examples
///
/// For a host that waits in `poll(2)`:
///
/// ```no_run
/// # #[cfg(unix)]
/// # fn main() -> std::io::Result<()> {
/// use std::time::Duration;
/// use tokio::runtime::Builder;
///
/// let mut el = Builder::new_current_thread()
///     .enable_all()
///     .build_event_loop()?;
///
/// let done = el.handle().spawn(async {
///     tokio::time::sleep(Duration::from_millis(10)).await;
/// });
///
/// while !done.is_finished() {
///     let fd = el.event_fd().expect("the I/O driver is enabled");
///     let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
///     // Rounded up: a timeout truncated to zero would spin until the timer.
///     let timeout = el.next_sleep().map_or(-1, |t| {
///         t.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
///     });
///     unsafe { libc::poll(&mut pfd, 1, timeout) };
///     loop {
///         el.tick(64);
///         if el.next_sleep() != Some(Duration::ZERO) {
///             break;
///         }
///     }
/// }
/// # Ok(()) }
/// # #[cfg(not(unix))]
/// # fn main() {}
/// ```
///
/// For a host with no descriptor-based wait, on any platform, the event loop
/// posts to the host's own queue through [`on_work_available`], and the
/// host sleeps on that queue with `next_sleep` as the timeout. This suffices
/// without the I/O driver, as here; with it, I/O readiness reaches neither
/// the callback nor the queue, so where `event_fd` is `None` the host waits
/// in `park_and_tick` instead.
///
/// ```
/// use std::sync::mpsc;
/// use std::time::Duration;
/// use tokio::runtime::Builder;
///
/// # fn main() -> std::io::Result<()> {
/// let (tx, host_queue) = mpsc::channel();
/// let mut el = Builder::new_current_thread()
///     .enable_time()
///     .on_work_available(move || { let _ = tx.send(()); })
///     .build_event_loop()?;
///
/// let done = el.handle().spawn(async {
///     tokio::time::sleep(Duration::from_millis(10)).await;
/// });
///
/// while !done.is_finished() {
///     match el.next_sleep() {
///         Some(Duration::ZERO) => {}
///         Some(timeout) => { let _ = host_queue.recv_timeout(timeout); }
///         None => { let _ = host_queue.recv(); }
///     }
///     el.tick(64);
/// }
/// # Ok(()) }
/// ```
///
/// For a host that gives tokio the thread's wait,
/// [`park_and_tick`](Self::park_and_tick) blocks in the driver for I/O, a
/// timer, or a wakeup, and is the way to wait for I/O where `event_fd` is
/// `None`. An [`Unparker`] interrupts it.
///
/// ```
/// use tokio::runtime::Builder;
///
/// # fn main() -> std::io::Result<()> {
/// let mut el = Builder::new_current_thread()
///     .enable_all()
///     .build_event_loop()?;
///
/// let done = el.handle().spawn(async { 1 + 1 });
///
/// while !done.is_finished() {
///     el.park_and_tick(None, 64);
/// }
/// # Ok(()) }
/// ```
///
/// [`Builder::build_event_loop`]: crate::runtime::Builder::build_event_loop
/// [`on_work_available`]: crate::runtime::Builder::on_work_available
/// [`Handle::block_on`]: crate::runtime::Handle::block_on
#[derive(Debug)]
pub struct EventLoop {
    core: Core<Runtime>,
}

/// A [`LocalRuntime`] driven by a host event loop instead of by parking a
/// thread.
///
/// Built with [`Builder::build_local_event_loop`]. The same as
/// [`EventLoop`], with [`spawn_local`](Self::spawn_local) for `!Send`
/// futures; like `LocalRuntime` it is `!Send`, so the host drives it on the
/// thread that built it.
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
        handle.end_host_busy();
        if handle.has_work(self.local_ready) || driver.has_io_backlog() {
            return Some(Duration::ZERO);
        }
        #[cfg(feature = "time")]
        {
            let timeout = driver.time.as_ref()?.next_timeout(&driver.clock)?;
            // The next tick advances a paused clock to the timer, which
            // leaves the host no wait to take.
            #[cfg(feature = "test-util")]
            if driver.clock.state() == crate::time::ClockState::Paused {
                return Some(Duration::ZERO);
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
/// Obtained from [`EventLoop::unparker`]. An `unpark` ends the current
/// [`park`](EventLoop::park), or is taken by the next tick or park to begin,
/// and a park that takes it does not wait. It notifies the host as a wakeup
/// that carries work does: through [`event_fd`](EventLoop::event_fd) and
/// [`on_work_available`] if the host is idle, and through
/// [`next_sleep`](EventLoop::next_sleep), which reports `Some(ZERO)` until
/// that tick or park. A tick takes it as a park does, so a host checks what
/// it is unparked for after its last tick and before it parks.
///
/// [`on_work_available`]: crate::runtime::Builder::on_work_available
#[derive(Clone, Debug)]
pub struct Unparker {
    handle: Handle,
}

impl Unparker {
    /// Wakes the event loop: the current `park` returns, or the next tick or
    /// park takes the unpark, and a park that takes it does not wait.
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

        /// Enters the runtime context, so that `tokio::spawn` and runtime
        /// aware types resolve to this event loop.
        pub fn enter(&self) -> EnterGuard<'_> {
            self.core.handle().enter()
        }

        /// Polls the I/O driver without blocking, then polls up to
        /// `max_tasks` ready tasks. Returns the number of tasks polled.
        /// `max_tasks == 0` polls the driver, and runs no tasks.
        ///
        /// On a paused clock (`test-util`), a tick with nothing to run
        /// advances the clock to the next timer, as a `park` does, and
        /// [`next_sleep`](Self::next_sleep) is `Some(ZERO)` while a timer is
        /// pending. A `spawn_blocking` task holds the clock back, and
        /// `next_sleep` is then the time to the timer.
        ///
        /// Call this on a wakeup or when [`next_sleep`](Self::next_sleep) has
        /// elapsed, and again while `next_sleep` is `Some(ZERO)`. A wakeup
        /// does not guarantee work (a cancelled timer, a cancelled
        /// registration), so a tick that polls nothing is normal, and a tick
        /// without a wakeup is harmless.
        ///
        /// # Panics
        ///
        /// Panics if called from within a runtime, including from one of this
        /// loop's own tasks, or if a task panicked and the runtime is
        /// configured to [shut down on unhandled panics]; the loop is then
        /// unusable, and every further tick panics the same way.
        ///
        /// [shut down on unhandled panics]: crate::runtime::Builder::unhandled_panic
        pub fn tick(&mut self, max_tasks: usize) -> usize {
            self.core.tick(max_tasks)
        }

        /// Runs `f` inside the turn and then ticks, as [`tick`](Self::tick)
        /// does. Returns the number of tasks polled and `f`'s result.
        ///
        /// This lets a host deliver its own events (waking a task, or spawning
        /// with `tokio::spawn` or, on [`LocalEventLoop`],
        /// `tokio::task::spawn_local`) and tick at once without notifying
        /// itself through [`event_fd`](Self::event_fd) or
        /// [`on_work_available`]: wakeups made inside `f` queue straight onto
        /// the loop and are polled in the same turn, up to `max_tasks`.
        /// As in [`tick`](Self::tick), the driver polls for I/O and processes
        /// due timers before running tasks, even if `f` queued work.
        ///
        /// `f` runs with this runtime entered, so operations forbidden inside
        /// a runtime (such as [`Handle::block_on`], `blocking_recv`, ticking
        /// another event loop, or dropping a `Runtime`) panic as they would
        /// inside a task.
        ///
        /// # Panics
        ///
        /// Panics as [`tick`](Self::tick) does, or if `f` calls an operation
        /// forbidden inside a runtime. If `f` panics, the loop remains usable
        /// and any work `f` queued is reported by
        /// [`next_sleep`](Self::next_sleep).
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        pub fn tick_with<F, R>(&mut self, max_tasks: usize, f: F) -> (usize, R)
        where
            F: FnOnce() -> R,
        {
            self.core.tick_with(max_tasks, f)
        }

        /// How long the host may sleep before calling [`tick`](Self::tick)
        /// again.
        ///
        /// * `Some(ZERO)`: work is ready now, an [`Unparker`] woke the loop
        ///   since the last tick or park, or the driver has more events than
        ///   its last poll took; tick again.
        /// * `Some(d)`: nothing until a timer fires in `d`, unless woken.
        /// * `None`: nothing scheduled; wait for a wakeup.
        ///
        /// Timers do not notify the host, so this is the timeout of its wait
        /// on [`event_fd`](Self::event_fd). It is not rounded to the wait's
        /// resolution: round it up, as a positive timeout truncated to zero
        /// spins until the timer is due. Re-read it after every tick and
        /// wakeup: a tick may register a nearer timer, and a nearer timer
        /// registered from another thread, or by a `Handle::block_on`
        /// elsewhere, wakes the host so that it does.
        ///
        /// A wakeup that arrives while the loop is being ticked is reported
        /// here only, not by the descriptor or [`on_work_available`]. So is
        /// one made on the thread of a [`LocalEventLoop`] after a tick or
        /// park and before this is next called, by the host's own work:
        /// that thread cannot be asleep. The host must call this after its
        /// own work and tick until it is no longer `Some(ZERO)` before
        /// waiting.
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        pub fn next_sleep(&self) -> Option<Duration> {
            self.core.next_sleep()
        }

        /// A file descriptor that becomes readable when the loop has work
        /// other than a timer, for the host to add to its own wait set.
        ///
        /// The descriptor is backed by the I/O driver (for example, an `epoll`,
        /// `kqueue`, or `io_uring` descriptor, though the exact kind is not
        /// guaranteed). It is readable whenever the runtime has pending events
        /// of any kind except for timers.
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
        /// It is `None` without the I/O driver, and on a targets whose reactor
        /// has no descriptor to expose. For such cases, [`on_work_available`]
        /// can be used instead.
        ///
        /// Timers never make it readable, so sleep on it with
        /// [`next_sleep`](Self::next_sleep) as the timeout.
        ///
        /// [`on_work_available`]: crate::runtime::Builder::on_work_available
        #[cfg(unix)]
        #[cfg_attr(docsrs, doc(cfg(unix)))]
        pub fn event_fd(&self) -> Option<RawFd> {
            self.core.event_fd()
        }

        /// Blocks until the loop has work, a timer expires, `timeout`
        /// elapses, or [`Unparker::unpark`] is called. May return spuriously.
        ///
        /// Waits in the driver for `min(timeout, next_sleep())`, dispatching
        /// I/O readiness, signals and due timers to the tasks that wait on
        /// them, but running none: the next [`tick`](Self::tick) does. With
        /// tasks ready or a zero timeout, it polls the driver without
        /// waiting or running the thread park and unpark hooks. A
        /// `timeout` of `None` waits indefinitely for a wakeup or a timer;
        /// with neither pending (no tasks, no I/O driver) only an `Unparker`
        /// can end it.
        ///
        /// This is for a host that owns the thread's wait but has no
        /// descriptor-based wait to add [`event_fd`](Self::event_fd) to, and
        /// where the I/O driver is enabled on a target that exposes no
        /// descriptor, the only way to wait for I/O.
        ///
        /// On Emscripten a park suspends the calling JSPI activation, for a
        /// turn of the host loop even when it does not wait. A host callback
        /// has none to suspend, and calls [`tick`](Self::tick) instead.
        ///
        /// On a paused clock (`test-util`) a park advances the clock by the
        /// time it would have waited, to the next timer or by `timeout` if
        /// that is nearer, and waits only with neither.
        ///
        /// # Panics
        ///
        /// Panics as [`tick`](Self::tick) does, and on Emscripten if the
        /// build does not link `-sJSPI`.
        pub fn park(&mut self, timeout: Option<Duration>) {
            self.core.park(timeout);
        }

        /// Waits as [`park`](Self::park) does, then polls up to `max_tasks`
        /// ready tasks. Returns the number of tasks polled.
        ///
        /// The wait is the driver's poll, so the tasks it wakes run without
        /// a second one. A `park` followed by a [`tick`](Self::tick) polls
        /// the driver twice: the host may have waited on
        /// [`event_fd`](Self::event_fd) in between. A paused clock advances
        /// as it does in a `park` and then a `tick`.
        ///
        /// # Panics
        ///
        /// Panics as [`tick`](Self::tick) and [`park`](Self::park) do.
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

        /// Shuts down the runtime, without waiting for any spawned work to
        /// stop.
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

    /// Spawns a future onto the runtime. It is queued for a tick, and
    /// never runs before `spawn_local` returns.
    ///
    /// Unlike [`Handle::spawn`], the future may be `!Send`: the event loop is
    /// `!Send`, so it is only ever polled on this thread.
    #[track_caller]
    pub fn spawn_local<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let meta = SpawnMeta::new_unnamed(std::mem::size_of::<F>());
        let handle = self.core.handle();
        // SAFETY: `LocalEventLoop` is `!Send`, so this is the thread that
        // built the runtime, and `tick` polls only on that thread.
        unsafe {
            if AutoBox::<F>::SHOULD_BOX {
                handle.spawn_local_named(Box::pin(future), meta)
            } else {
                handle.spawn_local_named(future, meta)
            }
        }
    }

    event_loop_methods!();
}
