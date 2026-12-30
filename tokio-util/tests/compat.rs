#![cfg(feature = "compat")]
#![cfg(not(target_os = "wasi"))] // WASI does not support all fs operations
#![warn(rust_2018_idioms)]

use futures_io::SeekFrom;
use futures_util::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use tempfile::NamedTempFile;
use tokio::fs::OpenOptions;
use tokio_util::compat::TokioAsyncWriteCompatExt;

#[tokio::test]
async fn compat_file_seek() -> futures_util::io::Result<()> {
    let temp_file = NamedTempFile::new()?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(temp_file)
        .await?
        .compat_write();

    file.write_all(&[0, 1, 2, 3, 4, 5]).await?;
    file.write_all(&[6, 7]).await?;

    assert_eq!(file.stream_position().await?, 8);

    // Modify elements at position 2.
    assert_eq!(file.seek(SeekFrom::Start(2)).await?, 2);
    file.write_all(&[8, 9]).await?;

    file.flush().await?;

    // Verify we still have 8 elements.
    assert_eq!(file.seek(SeekFrom::End(0)).await?, 8);
    // Seek back to the start of the file to read and verify contents.
    file.seek(SeekFrom::Start(0)).await?;

    let mut buf = Vec::new();
    let num_bytes = file.read_to_end(&mut buf).await?;
    assert_eq!(&buf[..num_bytes], &[0, 1, 8, 9, 4, 5, 6, 7]);

    Ok(())
}

#[derive(Default)]
struct SeekFailsOnce {
    started: Vec<SeekFrom>,
    pending: Option<u64>,
    yielded: bool,
    position: u64,
}

impl tokio::io::AsyncRead for SeekFailsOnce {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        unreachable!("this test only seeks")
    }
}

impl tokio::io::AsyncSeek for SeekFailsOnce {
    fn start_seek(mut self: Pin<&mut Self>, pos: SeekFrom) -> io::Result<()> {
        let SeekFrom::Start(offset) = pos else {
            panic!("expected an absolute seek");
        };
        assert!(self.pending.replace(offset).is_none());
        self.started.push(pos);
        Ok(())
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        if self.pending.is_some() && !self.yielded {
            self.yielded = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if let Some(offset) = self.pending.take() {
            if self.started.len() == 1 {
                return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
            }
            self.position = offset;
        }
        Poll::Ready(Ok(self.position))
    }
}

#[test]
fn tokio_to_futures_retries_seek_after_completion_error() {
    use futures_io::AsyncSeek as _;
    use tokio_test::{assert_pending, assert_ready_err, assert_ready_ok};
    use tokio_util::compat::TokioAsyncReadCompatExt;

    let mut seeker = SeekFailsOnce::default().compat();
    let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
    let pos = SeekFrom::Start(8);

    assert_pending!(Pin::new(&mut seeker).poll_seek(&mut cx, pos));
    // A different seek first finishes the abandoned operation and sees its error.
    let err = assert_ready_err!(Pin::new(&mut seeker).poll_seek(&mut cx, SeekFrom::Start(16)));
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        assert_ready_ok!(Pin::new(&mut seeker).poll_seek(&mut cx, pos)),
        8
    );
    assert_eq!(seeker.get_ref().started, [pos, pos]);
}

struct VectoredWriter {
    bufs: Vec<Vec<u8>>,
    result: Poll<Result<usize, io::ErrorKind>>,
    called: bool,
}

impl tokio::io::AsyncWrite for VectoredWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        panic!("vectored writes should not call poll_write");
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        assert!(bufs
            .iter()
            .map(|buf| &buf[..])
            .eq(self.bufs.iter().map(|buf| &buf[..])));
        self.called = true;
        if self.result.is_pending() {
            cx.waker().wake_by_ref();
        }
        self.result.map(|result| result.map_err(io::Error::from))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn tokio_to_futures_vectored_write() {
    for bufs in [
        vec![],
        vec![IoSlice::new(b""), IoSlice::new(b"")],
        vec![IoSlice::new(b"abc"), IoSlice::new(b"def")],
        vec![
            IoSlice::new(b""),
            IoSlice::new(b"abc"),
            IoSlice::new(b""),
            IoSlice::new(b"def"),
            IoSlice::new(b""),
        ],
    ] {
        let len = bufs.iter().map(|buf| buf.len()).sum::<usize>();
        for result in [
            Poll::Ready(Ok(len)),
            Poll::Ready(Ok(len.min(4))),
            Poll::Ready(Ok(0)),
            Poll::Pending,
            Poll::Ready(Err(io::ErrorKind::BrokenPipe)),
        ] {
            let inner = VectoredWriter {
                bufs: bufs.iter().map(|buf| buf.to_vec()).collect(),
                result,
                called: false,
            };
            let mut writer = inner.compat_write();
            let mut task = tokio_test::task::spawn(());
            let actual = task.enter(|cx, _| {
                futures_io::AsyncWrite::poll_write_vectored(Pin::new(&mut writer), cx, &bufs)
            });
            assert_eq!(
                actual.map(|result| result.map_err(|err| err.kind())),
                result
            );
            assert!(writer.get_ref().called);
            assert_eq!(task.is_woken(), result.is_pending());
        }
    }
}

#[tokio::test]
async fn tokio_to_futures_vectored_write_scalar_fallback() {
    let inner = tokio_test::io::Builder::new().write(b"abc").build();
    let mut writer = inner.compat_write();
    let bufs = [
        IoSlice::new(b""),
        IoSlice::new(b"abc"),
        IoSlice::new(b"def"),
    ];
    assert_eq!(writer.write_vectored(&bufs).await.unwrap(), 3);
}

struct FuturesVectoredWriter {
    bufs: Vec<Vec<u8>>,
    called: bool,
}

impl futures_io::AsyncWrite for FuturesVectoredWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        panic!("vectored writes should not call poll_write");
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        assert!(bufs
            .iter()
            .map(|buf| &buf[..])
            .eq(self.bufs.iter().map(|buf| &buf[..])));
        self.called = true;
        Poll::Ready(Ok(bufs.iter().map(|buf| buf.len()).sum()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn futures_to_tokio_vectored_write() {
    use tokio::io::AsyncWriteExt as _;
    use tokio_util::compat::FuturesAsyncWriteCompatExt;

    let inner = FuturesVectoredWriter {
        bufs: vec![b"abc".to_vec(), b"def".to_vec()],
        called: false,
    };
    let mut writer = inner.compat_write();
    let bufs = [IoSlice::new(b"abc"), IoSlice::new(b"def")];
    assert_eq!(writer.write_vectored(&bufs).await.unwrap(), 6);
    assert!(writer.get_ref().called);
}

/// Records each read slice's length and fills it from `data`.
struct SliceLenReader {
    data: Vec<u8>,
    slice_lens: Vec<usize>,
}

impl futures_io::AsyncRead for SliceLenReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.slice_lens.push(buf.len());
        let n = buf.len().min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data.drain(..n);
        Poll::Ready(Ok(n))
    }
}

#[tokio::test]
async fn futures_to_tokio_read_bounds_the_zeroed_slice() {
    use tokio::io::AsyncReadExt as _;
    use tokio_util::compat::FuturesAsyncReadCompatExt;

    let inner = SliceLenReader {
        data: vec![7; 16],
        slice_lens: Vec::new(),
    };
    let mut reader = inner.compat();
    let mut buf = bytes::BytesMut::with_capacity(8 * 1024 * 1024);
    assert_eq!(reader.read_buf(&mut buf).await.unwrap(), 16);
    assert_eq!(&buf[..], &[7; 16]);

    let slice_lens = &reader.get_ref().slice_lens;
    assert_eq!(slice_lens.len(), 1);
    assert!(
        slice_lens[0] <= 64 * 1024,
        "zeroed {} bytes for a 16-byte read",
        slice_lens[0]
    );
}

#[tokio::test]
async fn futures_to_tokio_read_passes_an_initialized_buffer_through() {
    use tokio::io::AsyncReadExt as _;
    use tokio_util::compat::FuturesAsyncReadCompatExt;

    const LEN: usize = 1024 * 1024;
    let inner = SliceLenReader {
        data: vec![7; LEN],
        slice_lens: Vec::new(),
    };
    let mut reader = inner.compat();
    let mut buf = vec![0; LEN];
    assert_eq!(reader.read(&mut buf).await.unwrap(), LEN);
    assert_eq!(reader.get_ref().slice_lens, [LEN]);
}

#[tokio::test]
async fn futures_to_tokio_read_to_end_reads_past_the_bound() {
    use tokio::io::AsyncReadExt as _;
    use tokio_util::compat::FuturesAsyncReadCompatExt;

    let data: Vec<u8> = (0..300 * 1024).map(|i| i as u8).collect();
    let mut reader = futures::io::Cursor::new(data.clone()).compat();
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, data);
}
