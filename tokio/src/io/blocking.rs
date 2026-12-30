use crate::io::sys;
use crate::io::{AsyncRead, AsyncWrite, ReadBuf};

use std::cmp;
use std::future::Future;
use std::io;
use std::io::prelude::*;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

/// `T` should not implement _both_ Read and Write.
#[derive(Debug)]
pub(crate) struct Blocking<T> {
    inner: Option<T>,
    state: State<T>,
    /// `true` if the lower IO layer needs flushing.
    need_flush: bool,
    /// `true` if operations are spawned with `spawn_mandatory_blocking`.
    mandatory: bool,
}

#[derive(Debug)]
pub(crate) struct Buf {
    buf: Vec<u8>,
    pos: usize,
}

pub(crate) const DEFAULT_MAX_BUF_SIZE: usize = 2 * 1024 * 1024;

#[derive(Debug)]
enum State<T> {
    /// Holds `None` if an operation could not be spawned or failed with a
    /// `JoinError` (for example, because the runtime is shutting down).
    /// `inner` is gone in that case, so all further operations fail.
    Idle(Option<Buf>),
    Busy(sys::Blocking<(io::Result<usize>, Buf, T)>),
}

cfg_io_blocking! {
    impl<T> Blocking<T> {
        /// # Safety
        ///
        /// The `Read` implementation of `inner` must never read from the buffer
        /// it is borrowing and must correctly report the length of the data
        /// written into the buffer.
        #[cfg_attr(feature = "fs", allow(dead_code))]
        pub(crate) unsafe fn new(inner: T) -> Blocking<T> {
            Blocking {
                inner: Some(inner),
                state: State::Idle(Some(Buf::with_capacity(0))),
                need_flush: false,
                mandatory: false,
            }
        }

        /// Like `new`, but operations are spawned with
        /// `spawn_mandatory_blocking`, so an operation that was started before
        /// the runtime began shutting down still runs.
        ///
        /// # Safety
        ///
        /// Same as `new`.
        #[cfg_attr(not(feature = "io-std"), allow(dead_code))]
        pub(crate) unsafe fn new_mandatory(inner: T) -> Blocking<T> {
            Blocking {
                inner: Some(inner),
                state: State::Idle(Some(Buf::with_capacity(0))),
                need_flush: false,
                mandatory: true,
            }
        }
    }
}

/// Runs `f` on the blocking pool.
///
/// Returns `None` if `mandatory` is set and the operation could not be
/// spawned, normally because the runtime is shutting down.
fn spawn<F, R>(mandatory: bool, f: F) -> Option<sys::Blocking<R>>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    if mandatory {
        sys::spawn_mandatory_blocking(f)
    } else {
        Some(sys::run(f))
    }
}

impl<T> AsyncRead for Blocking<T>
where
    T: Read + Unpin + Send + 'static,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            match self.state {
                State::Idle(ref mut buf_cell) => {
                    let Some(mut buf) = buf_cell.take() else {
                        return Poll::Ready(Err(gone()));
                    };

                    if !buf.is_empty() {
                        buf.copy_to(dst);
                        *buf_cell = Some(buf);
                        return Poll::Ready(Ok(()));
                    }

                    let mut inner = self.inner.take().unwrap();

                    let max_buf_size = cmp::min(dst.remaining(), DEFAULT_MAX_BUF_SIZE);
                    let rx = spawn(self.mandatory, move || {
                        // SAFETY: the caller of `Blocking::new` or `Blocking::new_mandatory`
                        // promised that `inner` meets the requirements of `read_from`.
                        let res = unsafe { buf.read_from(&mut inner, max_buf_size) };
                        (res, buf, inner)
                    });

                    let Some(rx) = rx else {
                        return Poll::Ready(Err(gone()));
                    };
                    self.state = State::Busy(rx);
                }
                State::Busy(ref mut rx) => {
                    let (res, mut buf, inner) = match ready!(Pin::new(rx).poll(cx)) {
                        Ok(val) => val,
                        Err(e) => {
                            self.state = State::Idle(None);
                            return Poll::Ready(Err(e.into()));
                        }
                    };
                    self.inner = Some(inner);

                    match res {
                        Ok(_) => {
                            buf.copy_to(dst);
                            self.state = State::Idle(Some(buf));
                            return Poll::Ready(Ok(()));
                        }
                        Err(e) => {
                            assert!(buf.is_empty());

                            self.state = State::Idle(Some(buf));
                            return Poll::Ready(Err(e));
                        }
                    }
                }
            }
        }
    }
}

impl<T> AsyncWrite for Blocking<T>
where
    T: Write + Unpin + Send + 'static,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        src: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            match self.state {
                State::Idle(ref mut buf_cell) => {
                    let Some(mut buf) = buf_cell.take() else {
                        return Poll::Ready(Err(gone()));
                    };

                    assert!(buf.is_empty());

                    let n = buf.copy_from(src, DEFAULT_MAX_BUF_SIZE);
                    let mut inner = self.inner.take().unwrap();

                    let rx = spawn(self.mandatory, move || {
                        let n = buf.len();
                        let res = buf.write_to(&mut inner).map(|()| n);

                        (res, buf, inner)
                    });

                    let Some(rx) = rx else {
                        return Poll::Ready(Err(gone()));
                    };
                    self.state = State::Busy(rx);
                    self.need_flush = true;

                    return Poll::Ready(Ok(n));
                }
                State::Busy(ref mut rx) => {
                    let (res, buf, inner) = match ready!(Pin::new(rx).poll(cx)) {
                        Ok(val) => val,
                        Err(e) => {
                            self.state = State::Idle(None);
                            return Poll::Ready(Err(e.into()));
                        }
                    };
                    self.state = State::Idle(Some(buf));
                    self.inner = Some(inner);

                    // If error, return
                    res?;
                }
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        loop {
            let need_flush = self.need_flush;
            match self.state {
                // The buffer is not used here
                State::Idle(ref mut buf_cell) => {
                    if buf_cell.is_none() {
                        return Poll::Ready(Err(gone()));
                    }
                    if need_flush {
                        let buf = buf_cell.take().unwrap();
                        let mut inner = self.inner.take().unwrap();

                        let rx = spawn(self.mandatory, move || {
                            let res = inner.flush().map(|()| 0);
                            (res, buf, inner)
                        });

                        let Some(rx) = rx else {
                            return Poll::Ready(Err(gone()));
                        };
                        self.state = State::Busy(rx);

                        self.need_flush = false;
                    } else {
                        return Poll::Ready(Ok(()));
                    }
                }
                State::Busy(ref mut rx) => {
                    let (res, buf, inner) = match ready!(Pin::new(rx).poll(cx)) {
                        Ok(val) => val,
                        Err(e) => {
                            self.state = State::Idle(None);
                            return Poll::Ready(Err(e.into()));
                        }
                    };
                    self.state = State::Idle(Some(buf));
                    self.inner = Some(inner);

                    // If error, return
                    res?;
                }
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.poll_flush(cx)
    }
}

/// Repeats operations that are interrupted.
macro_rules! uninterruptibly {
    ($e:expr) => {{
        loop {
            match $e {
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                res => break res,
            }
        }
    }};
}

impl Buf {
    pub(crate) fn with_capacity(n: usize) -> Buf {
        Buf {
            buf: Vec::with_capacity(n),
            pos: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(crate) fn copy_to(&mut self, dst: &mut ReadBuf<'_>) -> usize {
        let n = cmp::min(self.len(), dst.remaining());
        dst.put_slice(&self.bytes()[..n]);
        self.pos += n;

        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }

        n
    }

    pub(crate) fn copy_from(&mut self, src: &[u8], max_buf_size: usize) -> usize {
        assert!(self.is_empty());

        let n = cmp::min(src.len(), max_buf_size);

        self.buf.extend_from_slice(&src[..n]);
        n
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// # Safety
    ///
    /// `rd` must not read from the buffer `read` is borrowing and must correctly
    /// report the length of the data written into the buffer.
    pub(crate) unsafe fn read_from<T: Read>(
        &mut self,
        rd: &mut T,
        max_buf_size: usize,
    ) -> io::Result<usize> {
        assert!(self.is_empty());
        self.buf.reserve(max_buf_size);

        let buf = &mut self.buf.spare_capacity_mut()[..max_buf_size];
        // SAFETY: The memory may be uninitialized, but `rd.read` will only write to the buffer.
        let buf = unsafe { &mut *(buf as *mut [MaybeUninit<u8>] as *mut [u8]) };
        let res = uninterruptibly!(rd.read(buf));

        if let Ok(n) = res {
            // SAFETY: the caller promises that `rd.read` initializes
            // a section of `buf` and correctly reports that length.
            // The `self.is_empty()` assertion verifies that `n`
            // equals the length of the `buf` capacity that was written
            // to (and that `buf` isn't being shrunk).
            unsafe { self.buf.set_len(n) }
        } else {
            self.buf.clear();
        }

        assert_eq!(self.pos, 0);

        res
    }

    pub(crate) fn write_to<T: Write>(&mut self, wr: &mut T) -> io::Result<()> {
        assert_eq!(self.pos, 0);

        // `write_all` already ignores interrupts
        let res = wr.write_all(&self.buf);
        self.buf.clear();
        res
    }
}

cfg_io_uring! {
    impl Buf {
        /// Prepare the internal buffer for an io-uring read operation.
        ///
        /// Returns a pointer to the spare capacity and the length available
        /// for the kernel to write into.
        pub(crate) fn prepare_uring_read(&mut self, max_buf_size: usize) -> (*mut u8, u32) {
            assert!(self.is_empty());
            let max_buf_size = cmp::min(max_buf_size, u32::MAX as usize);
            self.buf.reserve(max_buf_size);
            let spare = self.buf.spare_capacity_mut();
            let len = cmp::min(spare.len(), max_buf_size);
            let ptr = spare.as_mut_ptr().cast::<u8>();
            (ptr, len as u32)
        }

        /// Complete an io-uring read operation.
        ///
        /// # Safety
        ///
        /// The caller must ensure that the kernel wrote exactly `n` bytes
        /// into the buffer that was returned by `prepare_uring_read`.
        pub(crate) unsafe fn complete_uring_read(&mut self, n: usize) {
            assert_eq!(self.pos, 0);
            // SAFETY: `prepare_uring_read` handed out a pointer to
            // `self.buf.spare_capacity_mut()` after asserting it's empty.
            // The caller guarantees the kernel initialised exactly `n` bytes
            // starting at that pointer, so bytes `0..n` are now initialised and
            // it is sound to set the Vec length to `n`.
            unsafe { self.buf.set_len(n) };
        }
    }
}

cfg_fs! {
    impl Buf {
        pub(crate) fn discard_read(&mut self) -> i64 {
            let ret = -(self.bytes().len() as i64);
            self.pos = 0;
            self.buf.clear();
            ret
        }

        pub(crate) fn copy_from_bufs(&mut self, bufs: &[io::IoSlice<'_>], max_buf_size: usize) -> usize {
            assert!(self.is_empty());

            let mut rem = max_buf_size;
            for buf in bufs {
                if rem == 0 {
                    break
                }

                let len = buf.len().min(rem);
                self.buf.extend_from_slice(&buf[..len]);
                rem -= len;
            }

            max_buf_size - rem
        }
    }
}

fn gone() -> io::Error {
    io::Error::other(crate::util::error::RUNTIME_SHUTTING_DOWN_ERROR)
}
#[cfg(all(
    test,
    not(loom),
    not(target_family = "wasm"),
    feature = "rt",
    feature = "io-util"
))]
mod tests {
    use super::Blocking;
    use crate::io::AsyncWriteExt;
    use std::io::{self, Write};
    use std::sync::{Arc, Barrier};
    use tokio_test::assert_pending;

    #[derive(Default)]
    struct MockWriter {
        written: Vec<u8>,
        flush_count: usize,
        barrier: Option<Arc<Barrier>>,
    }

    impl Write for MockWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(barrier) = self.barrier.take() {
                barrier.wait();
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_count += 1;
            Ok(())
        }
    }

    #[test]
    fn shutdown_flushes_in_flight_write() {
        let rt = crate::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let mock = MockWriter {
            barrier: Some(barrier.clone()),
            ..Default::default()
        };

        // SAFETY: `MockWriter` does not implement `Read`.
        let mut writer = unsafe { Blocking::new(mock) };

        rt.block_on(async {
            // No writes yet: shutdown should not flush.
            writer.shutdown().await.unwrap();
            assert_eq!(writer.inner.as_ref().unwrap().flush_count, 0);

            writer.write_all(b"hello").await.unwrap();

            let mut shutdown = tokio_test::task::spawn(writer.shutdown());
            assert_pending!(shutdown.poll());
            drop(shutdown);

            barrier.wait();
            writer.shutdown().await.unwrap();
        });

        let inner = writer.inner.unwrap();
        assert_eq!(inner.written, b"hello");
        assert_eq!(inner.flush_count, 1);
    }

    #[test]
    fn poll_after_join_error_does_not_panic() {
        use crate::io::AsyncReadExt;
        use std::task::Poll;

        let rt = crate::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        rt.shutdown_timeout(std::time::Duration::ZERO);
        let _enter = handle.enter();

        // SAFETY: `&[u8]` meets `read_from` requirements.
        let mut reader = unsafe { Blocking::new(&b"hello"[..]) };
        let mut buf = [0u8; 8];
        assert!(matches!(
            tokio_test::task::spawn(reader.read(&mut buf)).poll(),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            tokio_test::task::spawn(reader.read(&mut buf)).poll(),
            Poll::Ready(Err(_))
        ));

        // SAFETY: `MockWriter` does not implement `Read`.
        let mut writer = unsafe { Blocking::new(MockWriter::default()) };
        assert!(matches!(
            tokio_test::task::spawn(writer.write(b"a")).poll(),
            Poll::Ready(Ok(1))
        ));
        assert!(matches!(
            tokio_test::task::spawn(writer.write(b"b")).poll(),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            tokio_test::task::spawn(writer.write(b"c")).poll(),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            tokio_test::task::spawn(writer.flush()).poll(),
            Poll::Ready(Err(_))
        ));

        // Cover `poll_flush` observing a `JoinError` directly, including when
        // `need_flush` was already cleared before spawning the flush task.
        let mut writer = unsafe { Blocking::new(MockWriter::default()) };
        writer.need_flush = true;
        assert!(matches!(
            tokio_test::task::spawn(writer.flush()).poll(),
            Poll::Ready(Err(_))
        ));
        assert!(matches!(
            tokio_test::task::spawn(writer.flush()).poll(),
            Poll::Ready(Err(_))
        ));
    }
}
