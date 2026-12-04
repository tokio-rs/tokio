use crate::{
    io::{interest::Interest, PollEvented},
    process::{
        imp::{orphan::Wait, OrphanQueue},
        kill::Kill,
    },
};

use libc::{kevent, kqueue, ESRCH, EVFILT_PROC, EV_ADD, EV_ENABLE, EV_ONESHOT, NOTE_EXIT};
use mio::{event::Source, unix::SourceFd};
use std::{
    fs::File,
    future::Future,
    io,
    marker::Unpin,
    mem::MaybeUninit,
    ops::Deref,
    os::unix::io::{AsRawFd, FromRawFd, RawFd},
    pin::Pin,
    process::ExitStatus,
    ptr,
    task::{Context, Poll},
};

/// A `kqueue` file descriptor watching a single process for exit.
///
/// Unlike the `SIGCHLD` based reaper, `EVFILT_PROC` is not affected by the
/// calling thread's signal mask. This matters on macOS: `libdispatch`, `XPC` and Swift
/// Concurrency threads block `SIGCHLD`, and a child spawned from such a thread
/// never produces a signal handler invocation, so `Child::wait` would hang.
#[derive(Debug)]
struct Kqueue {
    fd: File,
}

impl Kqueue {
    /// Creates a `kqueue` and watches `pid` for `NOTE_EXIT`.
    ///
    /// Returns `Ok(None)` if the process already exited (and can therefore be
    /// reaped with `try_wait` by the caller) or if `kqueue` cannot watch it.
    fn new(pid: u32) -> io::Result<Option<Kqueue>> {
        // Safety: kqueue() returns a new owned file descriptor or -1.
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        // Safety: `fd` is a valid, freshly created kqueue descriptor and we
        // take ownership of it.
        let kqueue = Kqueue {
            fd: unsafe { File::from_raw_fd(fd) },
        };

        match kqueue.watch(pid) {
            Ok(()) => Ok(Some(kqueue)),
            // The child exited before the filter was registered. It is still a
            // zombie (we have not called wait), so the caller can reap it with
            // `try_wait`.
            Err(err) if err.raw_os_error() == Some(ESRCH) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Registers a one-shot `NOTE_EXIT` filter for `pid`.
    fn watch(&self, pid: u32) -> io::Result<()> {
        let change = kevent {
            ident: pid as libc::uintptr_t,
            filter: EVFILT_PROC,
            flags: EV_ADD | EV_ENABLE | EV_ONESHOT,
            fflags: NOTE_EXIT,
            data: 0,
            udata: ptr::null_mut(),
        };

        // Safety: the kqueue descriptor is valid and `change` points to one
        // initialized `kevent` structure.
        let ret = unsafe {
            kevent(
                self.as_raw_fd(),
                &change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        };

        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Consumes the pending exit notification, making the descriptor
    /// non-readable again.
    fn drain(&self) -> io::Result<()> {
        let mut event = MaybeUninit::<kevent>::uninit();
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };

        // Safety: the kqueue descriptor is valid and `event` is writable for
        // one `kevent` structure.
        let ret = unsafe {
            kevent(
                self.as_raw_fd(),
                ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                &timeout,
            )
        };

        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl AsRawFd for Kqueue {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Source for Kqueue {
    fn register(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interest: mio::Interest,
    ) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).register(registry, token, interest)
    }

    fn reregister(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interest: mio::Interest,
    ) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).reregister(registry, token, interest)
    }

    fn deregister(&mut self, registry: &mio::Registry) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).deregister(registry)
    }
}

#[derive(Debug)]
struct KqueueReaperInner<W>
where
    W: Unpin,
{
    inner: W,
    kqueue: PollEvented<Kqueue>,
    exited: bool,
}

impl<W> Future for KqueueReaperInner<W>
where
    W: Wait + Unpin,
{
    type Output = io::Result<ExitStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = Pin::into_inner(self);

        if !this.exited {
            match this.kqueue.registration().poll_read_ready(cx) {
                Poll::Ready(Ok(evt)) => {
                    this.kqueue.drain()?;
                    this.kqueue.registration().clear_readiness(evt);
                    this.exited = true;
                }
                Poll::Ready(Err(err)) if crate::runtime::is_rt_shutdown_err(&err) => {
                    // The child may have been spawned on a runtime that has
                    // since been shut down. Re-register with the current
                    // runtime so its I/O driver watches the kqueue again.
                    this.kqueue.reregister(Interest::READABLE)?;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }

        // The exit notification fired, but it can arrive before the child is
        // waitable. The filter is one-shot, so keep polling `try_wait`.
        match this.inner.try_wait()? {
            Some(exit_code) => Poll::Ready(Ok(exit_code)),
            None => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct KqueueReaper<W, Q>
where
    W: Wait + Unpin,
    Q: OrphanQueue<W> + Unpin,
{
    inner: Option<KqueueReaperInner<W>>,
    orphan_queue: Q,
}

impl<W, Q> Deref for KqueueReaper<W, Q>
where
    W: Wait + Unpin,
    Q: OrphanQueue<W> + Unpin,
{
    type Target = W;

    fn deref(&self) -> &Self::Target {
        &self.inner.as_ref().expect("inner has gone away").inner
    }
}

impl<W, Q> KqueueReaper<W, Q>
where
    W: Wait + Unpin,
    Q: OrphanQueue<W> + Unpin,
{
    pub(crate) fn new(inner: W, orphan_queue: Q) -> Result<Self, (Option<io::Error>, W)> {
        match Kqueue::new(inner.id()) {
            Ok(Some(kqueue)) => match PollEvented::new_with_interest(kqueue, Interest::READABLE) {
                Ok(kqueue) => Ok(Self {
                    inner: Some(KqueueReaperInner {
                        kqueue,
                        inner,
                        exited: false,
                    }),
                    orphan_queue,
                }),
                Err(io_error) => Err((Some(io_error), inner)),
            },
            Ok(None) => Err((None, inner)),
            Err(io_error) => Err((Some(io_error), inner)),
        }
    }

    pub(crate) fn inner_mut(&mut self) -> &mut W {
        &mut self.inner.as_mut().expect("inner has gone away").inner
    }
}

impl<W, Q> Future for KqueueReaper<W, Q>
where
    W: Wait + Unpin,
    Q: OrphanQueue<W> + Unpin,
{
    type Output = io::Result<ExitStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(
            Pin::into_inner(self)
                .inner
                .as_mut()
                .expect("inner has gone away"),
        )
        .poll(cx)
    }
}

impl<W, Q> Kill for KqueueReaper<W, Q>
where
    W: Wait + Unpin + Kill,
    Q: OrphanQueue<W> + Unpin,
{
    fn kill(&mut self) -> io::Result<()> {
        self.inner_mut().kill()
    }
}

impl<W, Q> Drop for KqueueReaper<W, Q>
where
    W: Wait + Unpin,
    Q: OrphanQueue<W> + Unpin,
{
    fn drop(&mut self) {
        let mut orphan = self.inner.take().expect("inner has gone away").inner;
        if let Ok(Some(_)) = orphan.try_wait() {
            return;
        }

        self.orphan_queue.push_orphan(orphan);
    }
}

#[cfg(all(test, not(loom), not(miri)))]
mod test {
    use super::*;
    use crate::{
        process::unix::orphan::test::MockQueue,
        runtime::{Builder as RuntimeBuilder, Runtime},
    };
    use std::process::Command;

    fn create_runtime() -> Runtime {
        RuntimeBuilder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
    }

    fn run_test(fut: impl Future<Output = ()>) {
        create_runtime().block_on(fut)
    }

    #[test]
    fn test_kqueue_reaper_poll() {
        let queue = MockQueue::new();

        run_test(async {
            let child = Command::new("true").spawn().unwrap();
            let kqueue_reaper = KqueueReaper::new(child, &queue).unwrap();

            let exit_status = kqueue_reaper.await.unwrap();
            assert!(exit_status.success());
        });

        assert!(queue.all_enqueued.borrow().is_empty());
    }

    #[test]
    fn test_kqueue_reaper_kill() {
        let queue = MockQueue::new();

        run_test(async {
            let child = Command::new("sleep").arg("1800").spawn().unwrap();
            let mut kqueue_reaper = KqueueReaper::new(child, &queue).unwrap();

            kqueue_reaper.kill().unwrap();

            let exit_status = kqueue_reaper.await.unwrap();
            assert!(!exit_status.success());
        });

        assert!(queue.all_enqueued.borrow().is_empty());
    }

    #[test]
    fn test_kqueue_reaper_drop() {
        let queue = MockQueue::new();

        let mut child = Command::new("sleep").arg("1800").spawn().unwrap();

        run_test(async {
            let _kqueue_reaper = KqueueReaper::new(&mut child, &queue).unwrap();
        });

        assert_eq!(queue.all_enqueued.borrow().len(), 1);

        child.kill().unwrap();
        child.wait().unwrap();
    }
}
