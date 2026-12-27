use crate::fs::read_uring::read_to_end_uring;
use crate::io::uring::batch::{self, Batch, InFlight};
use crate::io::uring::utils::ArcFd;
use crate::io::uring::{read, write};
use crate::runtime::driver::op::{CancelData, Cancellable, Completable, CqeResult};
use crate::util::as_ref::OwnedBuf;

use io_uring::squeue::Flags;
use io_uring::{opcode, types};
use std::fmt;
use std::future::Future;
use std::io;
use std::mem;
use std::os::fd::BorrowedFd;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

/// The completion of one operation: its result, and the buffer of a read or
/// a write.
type Completion = (io::Result<usize>, Option<Vec<u8>>);

/// A read to end in progress.
type ReadToEndFuture = Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send>>;

/// Operations to submit to the io_uring instance of a Tokio runtime.
///
/// Add operations with [`read_at`], [`write_at`], [`read_to_end`],
/// [`sync_all`], [`sync_data`] and [`nop`], or one per item of an iterator
/// with [`batch`], then submit all of them at once with [`submit`]. They are
/// submitted to the runtime that polls the [`Submit`] future.
///
/// Operations don't depend on each other: they may run in parallel and
/// complete in any order. [`link`] and [`hard_link`] link the last operation to
/// the next one, so the next one starts only after the last one completed.
///
/// An operation keeps its buffer and file descriptor until the kernel is done
/// with them, even if the future is dropped before the operation completes.
///
/// [`read_at`]: Ring::read_at
/// [`write_at`]: Ring::write_at
/// [`read_to_end`]: Ring::read_to_end
/// [`sync_all`]: Ring::sync_all
/// [`sync_data`]: Ring::sync_data
/// [`nop`]: Ring::nop
/// [`batch`]: Ring::batch
/// [`submit`]: Ring::submit
/// [`link`]: Ring::link
/// [`hard_link`]: Ring::hard_link
///
/// # Examples
///
/// Read four chunks of a file at once:
///
/// ```no_run
/// use std::sync::Arc;
/// use tokio::io::uring::Ring;
///
/// # async fn dox() -> std::io::Result<()> {
/// const CHUNK: usize = 64 * 1024;
///
/// let file = Arc::new(std::fs::File::open("data.bin")?);
/// let mut ring = Ring::new();
/// for i in 0..4 {
///     ring.read_at(file.clone(), Vec::with_capacity(CHUNK), i * CHUNK as u64);
/// }
///
/// for (read, buf) in ring.submit().await {
///     read?;
///     println!("read {} bytes", buf.unwrap().len());
/// }
/// # Ok(())
/// # }
/// ```
///
/// Write to a file, and flush it to disk only if the write succeeded:
///
/// ```no_run
/// use std::sync::Arc;
/// use tokio::io::uring::Ring;
///
/// # async fn dox() -> std::io::Result<()> {
/// let file = Arc::new(std::fs::File::create("log.txt")?);
///
/// let done = Ring::new()
///     .write_at(file.clone(), b"hello\n".to_vec(), 0)
///     .link()
///     .sync_all(file)
///     .submit()
///     .await;
///
/// for (res, _) in done {
///     res?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct Ring {
    /// The operations of one entry to submit next, in order.
    entries: Batch<RingOp>,
    /// The reads to end to start next, in order. Each one takes as many
    /// entries as it needs, so they run outside of `entries`.
    reads: Vec<ReadToEnd>,
}

/// A read to end added to a [`Ring`].
struct ReadToEnd {
    /// The number of operations added before it, which is its position among
    /// the completions.
    at: usize,
    fd: ArcFd,
    buf: Vec<u8>,
}

impl Ring {
    /// Creates a ring with no operations.
    ///
    /// This doesn't need a runtime. The operations are submitted to the
    /// runtime that polls the [`Submit`] future.
    pub fn new() -> Ring {
        Ring::default()
    }

    /// Adds a read from `fd` at `offset` into the spare capacity of `buf`.
    ///
    /// The read reads at most `buf.capacity() - buf.len()` bytes. It completes
    /// with the number of bytes read, and gives back `buf` with those bytes
    /// appended. An `offset` of `u64::MAX` reads from, and advances, the
    /// file's current position.
    pub fn read_at(&mut self, fd: ArcFd, buf: Vec<u8>, offset: u64) -> &mut Ring {
        let len = buf.capacity() - buf.len();
        let mut read = read::Read::new(fd, buf);
        let entry = read.sqe(len, offset);
        // SAFETY: the entry uses the heap memory of the buffer and the
        // descriptor, which `read` owns.
        unsafe { self.entries.push(RingOp::Read(read), entry) };
        self
    }

    /// Adds a write of `buf` to `fd` at `offset`.
    ///
    /// The write completes with the number of bytes written, which may be less
    /// than `buf.len()`, and gives back `buf`. An `offset` of `u64::MAX` writes
    /// at, and advances, the file's current position.
    pub fn write_at(&mut self, fd: ArcFd, buf: Vec<u8>, offset: u64) -> &mut Ring {
        let write = write::Write::new(fd, OwnedBuf::Vec(buf));
        let entry = write.sqe(0, offset);
        // SAFETY: the entry uses the heap memory of the buffer and the
        // descriptor, which `write` owns.
        unsafe { self.entries.push(RingOp::Write(write), entry) };
        self
    }

    /// Adds a read of all of `fd`, from its start to its end, appended to
    /// `buf`.
    ///
    /// The read completes with the number of bytes read, and gives back `buf`
    /// with those bytes appended. If the read fails, `buf` is dropped. It
    /// doesn't use or move the file's current position. Reserve capacity in
    /// `buf` beforehand, such as the length of the file, to read it with fewer
    /// operations.
    ///
    /// Unlike the other operations, it takes as many io_uring operations as
    /// the file needs, through a duplicate of `fd`. So it can't be linked: a
    /// link to it or from it is ignored.
    pub fn read_to_end(&mut self, fd: ArcFd, buf: Vec<u8>) -> &mut Ring {
        // It runs outside of the entries, so none can link to or from it.
        self.entries.break_chain();
        let at = self.len();
        self.reads.push(ReadToEnd { at, fd, buf });
        self
    }

    /// Adds a flush of the data and metadata of `fd` to disk, like
    /// [`File::sync_all`].
    ///
    /// [`File::sync_all`]: std::fs::File::sync_all
    pub fn sync_all(&mut self, fd: ArcFd) -> &mut Ring {
        self.fsync(fd, types::FsyncFlags::empty())
    }

    /// Adds a flush of the data of `fd` to disk, and of the metadata needed to
    /// read it back, like [`File::sync_data`].
    ///
    /// [`File::sync_data`]: std::fs::File::sync_data
    pub fn sync_data(&mut self, fd: ArcFd) -> &mut Ring {
        self.fsync(fd, types::FsyncFlags::DATASYNC)
    }

    /// Adds an operation that does nothing and completes successfully.
    pub fn nop(&mut self) -> &mut Ring {
        // SAFETY: the entry uses no resources.
        unsafe { self.entries.push(RingOp::Nop, opcode::Nop::new().build()) };
        self
    }

    /// Links the last operation to the next one, which then runs only if the
    /// last one succeeded.
    ///
    /// If the last operation fails, the next one and every operation linked
    /// after it complete with an `ECANCELED` error. A read or write that
    /// transfers fewer bytes than requested counts as a failure.
    ///
    /// Does nothing if no operation was added yet, or if the last one is a
    /// [`read_to_end`]. A link to a read to end, or from the last operation of
    /// a submission, is ignored.
    ///
    /// [`read_to_end`]: Ring::read_to_end
    pub fn link(&mut self) -> &mut Ring {
        self.entries.link(Flags::IO_LINK);
        self
    }

    /// Hard links the last operation to the next one, which then runs after
    /// the last one even if it failed.
    ///
    /// This only covers the last operation. If an earlier link was broken, the
    /// next one completes with an `ECANCELED` error too.
    ///
    /// Does nothing if no operation was added yet, or if the last one is a
    /// [`read_to_end`]. A link to a read to end, or from the last operation of
    /// a submission, is ignored.
    ///
    /// [`read_to_end`]: Ring::read_to_end
    pub fn hard_link(&mut self) -> &mut Ring {
        self.entries.link(Flags::IO_HARDLINK);
        self
    }

    /// Calls `add` with each item of `items`, in order, to add its operations.
    ///
    /// The operations don't depend on each other unless `add` links them with
    /// [`link`] or [`hard_link`]. A link from the last operation of an item
    /// reaches the first operation of the next item.
    ///
    /// # Examples
    ///
    /// Read a whole file in parallel chunks:
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use tokio::io::uring::Ring;
    ///
    /// # async fn dox() -> std::io::Result<()> {
    /// const CHUNK: usize = 64 * 1024;
    ///
    /// let file = Arc::new(std::fs::File::open("data.bin")?);
    /// let len = file.metadata()?.len();
    ///
    /// let done = Ring::new()
    ///     .batch((0..len).step_by(CHUNK), |ring, offset| {
    ///         ring.read_at(file.clone(), Vec::with_capacity(CHUNK), offset)
    ///     })
    ///     .submit()
    ///     .await;
    ///
    /// let mut contents = Vec::new();
    /// for (read, buf) in done {
    ///     read?;
    ///     contents.extend_from_slice(&buf.unwrap());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`link`]: Ring::link
    /// [`hard_link`]: Ring::hard_link
    pub fn batch<I, F>(&mut self, items: I, mut add: F) -> &mut Ring
    where
        I: IntoIterator,
        F: FnMut(&mut Ring, I::Item) -> &mut Ring,
    {
        let items = items.into_iter();
        // Most callers add one operation per item.
        self.entries.reserve(items.size_hint().0);
        for item in items {
            add(self, item);
        }
        self
    }

    /// Submits the operations added since the last submission, and waits until
    /// all of them completed.
    ///
    /// The operations are submitted to the io_uring instance of the current
    /// runtime when the returned future is first polled. The output has one
    /// completion per operation, in the order the operations were added.
    ///
    /// # Errors
    ///
    /// If the operations can't be submitted, each one completes with the
    /// error, and gives back its buffer unless the kernel may still use it.
    /// This happens if the future is first polled:
    ///
    /// - outside of a Tokio runtime.
    /// - on a runtime without an io_uring instance, which fails with an
    ///   [`Unsupported`] error. For example, the runtime was built without
    ///   [`enable_io_uring`], or the kernel doesn't support io_uring or blocks
    ///   it.
    ///
    /// Operations that are linked must fit in the io_uring submission queue
    /// together, so a submission with links fails with an [`InvalidInput`]
    /// error if it has more operations than the queue has entries.
    ///
    /// [`Unsupported`]: std::io::ErrorKind::Unsupported
    /// [`enable_io_uring`]: crate::runtime::Builder::enable_io_uring
    /// [`InvalidInput`]: std::io::ErrorKind::InvalidInput
    pub fn submit(&mut self) -> Submit {
        Submit {
            state: State::Idle(mem::take(self)),
        }
    }

    /// The number of operations added since the last submission.
    fn len(&self) -> usize {
        self.entries.len() + self.reads.len()
    }

    fn fsync(&mut self, fd: ArcFd, flags: types::FsyncFlags) -> &mut Ring {
        let entry = opcode::Fsync::new(types::Fd(fd.as_raw_fd()))
            .flags(flags)
            .build();
        // SAFETY: the entry uses the descriptor, which the op owns.
        unsafe { self.entries.push(RingOp::Fsync(fd), entry) };
        self
    }
}

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ring")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

/// An operation of a [`Ring`]. It owns the memory its entry points into.
pub(crate) enum RingOp {
    Read(read::Read<Vec<u8>, ArcFd>),
    Write(write::Write<ArcFd>),
    // The descriptor is only kept open until the op completes, so the field
    // isn't read.
    Fsync(#[allow(dead_code)] ArcFd),
    Nop,
}

impl Completable for RingOp {
    type Output = Completion;

    fn complete(self, cqe: CqeResult) -> Completion {
        match self {
            RingOp::Read(read) => {
                let (result, _, buf) = read.complete(cqe);
                (widen(result), buf)
            }
            RingOp::Write(write) => {
                let (result, buf, _) = write.complete(cqe);
                (widen(result), buf.map(into_vec))
            }
            RingOp::Fsync(_) | RingOp::Nop => (widen(cqe.result), None),
        }
    }

    fn complete_with_error(self, error: io::Error) -> Completion {
        match self {
            RingOp::Read(read) => {
                let (result, _, buf) = read.complete_with_error(error);
                (widen(result), buf)
            }
            RingOp::Write(write) => {
                let (result, buf, _) = write.complete_with_error(error);
                (widen(result), buf.map(into_vec))
            }
            RingOp::Fsync(_) | RingOp::Nop => (Err(error), None),
        }
    }

    fn complete_after_cancel(error: io::Error) -> Completion {
        (Err(error), None)
    }
}

impl Cancellable for RingOp {
    fn cancel(self) -> CancelData {
        CancelData::Ring(self)
    }
}

impl fmt::Debug for RingOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RingOp::Read(_) => "Read",
            RingOp::Write(_) => "Write",
            RingOp::Fsync(_) => "Fsync",
            RingOp::Nop => "Nop",
        })
    }
}

fn widen(result: io::Result<u32>) -> io::Result<usize> {
    result.map(|n| n as usize)
}

/// The `Vec` that [`Ring::write_at`] wrapped.
fn into_vec(buf: OwnedBuf) -> Vec<u8> {
    match buf {
        OwnedBuf::Vec(vec) => vec,
        #[cfg(feature = "io-util")]
        OwnedBuf::Bytes(_) => unreachable!("`Ring::write_at` only takes a `Vec`"),
    }
}

/// Submits the operations of a [`Ring`] and waits until all of them completed.
///
/// Returned by [`Ring::submit`].
///
/// Dropping it doesn't cancel operations that were already submitted. They
/// keep their buffers and file descriptors until they complete.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Submit {
    state: State,
}

enum State {
    /// Not submitted yet.
    Idle(Ring),
    /// Submitted to the io_uring of the runtime that first polled it.
    Running {
        entries: InFlight<RingOp>,
        /// Each read to end, with its position among the completions.
        reads: Vec<(usize, Reading)>,
    },
    Done,
}

/// A read to end that was started.
enum Reading {
    /// In progress. `start` is the length of the buffer before the read.
    Running {
        start: usize,
        read: ReadToEndFuture,
    },
    Done(Completion),
}

impl Reading {
    /// Starts reading `fd` to its end with the existing io_uring
    /// implementation, which takes an owned descriptor, so it reads from a
    /// duplicate of `fd`.
    fn start(fd: &ArcFd, buf: Vec<u8>) -> Reading {
        // SAFETY: `fd` keeps the descriptor open while it is borrowed.
        let dup = unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }.try_clone_to_owned();
        match dup {
            Ok(fd) => Reading::Running {
                start: buf.len(),
                read: Box::pin(read_to_end_uring(fd, buf)),
            },
            Err(error) => Reading::Done((Err(error), Some(buf))),
        }
    }

    /// Polls the read. Returns `true` once it completed.
    fn poll(&mut self, cx: &mut Context<'_>) -> bool {
        let Reading::Running { start, read } = self else {
            return true;
        };
        let Poll::Ready(result) = read.as_mut().poll(cx) else {
            return false;
        };

        let start = *start;
        *self = Reading::Done(match result {
            Ok(buf) => (Ok(buf.len() - start), Some(buf)),
            Err(error) => (Err(error), None),
        });
        true
    }

    fn into_completion(self) -> Completion {
        match self {
            Reading::Done(completion) => completion,
            Reading::Running { .. } => unreachable!("every read to end completed"),
        }
    }
}

impl Submit {
    /// Submits the entries, then starts the reads to end.
    ///
    /// Returns the output if there is nothing to wait for: there is no
    /// operation, or they can't be submitted.
    fn start(&mut self, waker: &Waker) -> Option<Vec<Completion>> {
        let State::Idle(ring) = mem::replace(&mut self.state, State::Done) else {
            unreachable!("only an idle submission starts")
        };
        let Ring { entries, reads } = ring;
        if entries.is_empty() && reads.is_empty() {
            return Some(Vec::new());
        }

        let handle = match batch::uring_handle() {
            Ok(handle) => handle,
            // Nothing was pushed, so every operation gives back its buffer.
            Err(error) => return Some(fail_reads(entries.fail(&error), reads, &error)),
        };
        let entries = match entries.submit(handle, waker) {
            Ok(entries) => entries,
            Err((error, done)) => return Some(fail_reads(done, reads, &error)),
        };

        let reads = reads
            .into_iter()
            .map(|read| (read.at, Reading::start(&read.fd, read.buf)))
            .collect();
        self.state = State::Running { entries, reads };
        None
    }
}

impl Future for Submit {
    type Output = Vec<Completion>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<Completion>> {
        let this = self.get_mut();

        if let State::Idle(_) = this.state {
            if let Some(output) = this.start(cx.waker()) {
                return Poll::Ready(output);
            }
        }

        let State::Running { entries, reads } = &mut this.state else {
            panic!("`Submit` polled after completion");
        };

        let entries_done = entries.poll(cx).is_ready();
        // Poll every read, so that each one makes progress.
        let mut reads_done = true;
        for (_, read) in reads.iter_mut() {
            reads_done &= read.poll(cx);
        }
        if !(entries_done && reads_done) {
            return Poll::Pending;
        }

        let State::Running { entries, reads } = mem::replace(&mut this.state, State::Done) else {
            unreachable!()
        };
        let reads = reads
            .into_iter()
            .map(|(at, read)| (at, read.into_completion()));
        Poll::Ready(merge(entries.complete(), reads))
    }
}

impl fmt::Debug for Submit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (state, len) = match &self.state {
            State::Idle(ring) => ("idle", ring.len()),
            State::Running { entries, reads } => ("submitted", entries.len() + reads.len()),
            State::Done => ("done", 0),
        };
        f.debug_struct("Submit")
            .field("len", &len)
            .field("state", &state)
            .finish_non_exhaustive()
    }
}

/// The completions of a submission that failed with `error`: those of the
/// entries, and the reads to end, which never started, with their buffers.
fn fail_reads(entries: Vec<Completion>, reads: Vec<ReadToEnd>, error: &io::Error) -> Vec<Completion> {
    let reads = reads
        .into_iter()
        .map(|read| (read.at, (Err(batch::copy_error(error)), Some(read.buf))));
    merge(entries, reads)
}

/// Puts the completion of each read to end at its position among the
/// completions of the entries, so they are in the order they were added.
fn merge(
    entries: Vec<Completion>,
    reads: impl ExactSizeIterator<Item = (usize, Completion)>,
) -> Vec<Completion> {
    if reads.len() == 0 {
        return entries;
    }

    let mut all = Vec::with_capacity(entries.len() + reads.len());
    let mut entries = entries.into_iter();
    for (at, read) in reads {
        all.extend(entries.by_ref().take(at - all.len()));
        all.push(read);
    }
    all.extend(entries);
    all
}
