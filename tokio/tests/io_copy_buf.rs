#![warn(rust_2018_idioms)]
#![cfg(feature = "full")]

use tokio::io::{self, AsyncRead, AsyncReadExt, BufReader, BufWriter, ReadBuf};

use std::pin::Pin;
use std::task::{Context, Poll};

#[tokio::test]
async fn no_read_after_eof() {
    struct Rd {
        data: &'static [u8],
        eof: bool,
    }

    impl AsyncRead for Rd {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            assert!(!self.eof, "read after EOF");
            self.eof = self.data.is_empty();
            buf.put_slice(std::mem::take(&mut self.data));
            Poll::Ready(Ok(()))
        }
    }

    let mut rd = BufReader::new(Rd {
        data: b"abcd",
        eof: false,
    });
    // The final flush is pending until the other half has been read.
    let (tx, mut rx) = io::duplex(1);
    let mut wr = BufWriter::new(tx);
    let mut out = [0; 4];

    let (copied, read) = tokio::join!(io::copy_buf(&mut rd, &mut wr), rx.read_exact(&mut out));
    assert_eq!(copied.unwrap(), 4);
    assert_eq!(read.unwrap(), 4);
    assert_eq!(&out, b"abcd");
}
