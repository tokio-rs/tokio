use crate::runtime::task::catch_unwind;

use std::marker::PhantomData;
use std::mem::{self, MaybeUninit};
use std::task::{RawWaker, RawWakerVTable, Waker};

const INLINE_CAPACITY: usize = 32;
// Leave headroom so a single completion can defer a few callbacks without
// spilling to the heap.
const RESERVE: usize = 4;

/// A one-shot callback to run after releasing the ring lock.
trait Deferred {
    /// Takes ownership of `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must satisfy this implementation's requirements. Call `run` at
    /// most once per entry queued with [`DeferQueue::push_deferred`].
    unsafe fn run(ptr: *const ());
}

/// Wakes and callbacks queued while holding the ring lock. Both `run_all`
/// and dropping the queue can run user code, so release the lock first.
///
/// # Invariants
///
/// * The first `inline_len` slots of `inline` are initialized.
/// * `overflow` is empty unless `inline_len == INLINE_CAPACITY`.
pub(crate) struct DeferQueue {
    inline: [MaybeUninit<Waker>; INLINE_CAPACITY],
    inline_len: usize,
    overflow: Vec<Waker>,
}

impl DeferQueue {
    pub(crate) const fn new() -> Self {
        Self {
            inline: [const { MaybeUninit::uninit() }; INLINE_CAPACITY],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    /// Whether another completion can defer up to `RESERVE` entries without
    /// allocating. Pushing more than this is allowed but may spill to the heap.
    pub(crate) fn has_headroom(&self) -> bool {
        INLINE_CAPACITY - self.inline_len >= RESERVE
    }

    pub(crate) fn push_waker(&mut self, waker: Waker) {
        if self.inline_len < INLINE_CAPACITY {
            self.inline[self.inline_len].write(waker);
            self.inline_len += 1;
        } else {
            self.push_overflow(waker);
        }
    }

    #[cold]
    fn push_overflow(&mut self, waker: Waker) {
        self.overflow.push(waker);
    }

    /// Transfers ownership of `ptr` to the queue.
    ///
    /// # Safety
    ///
    /// It must be safe to call `D::run(ptr)` once, at any later time and
    /// on any thread, including if the queue is dropped without being run.
    unsafe fn push_deferred<D: Deferred>(&mut self, ptr: *const ()) {
        unsafe fn clone(_: *const ()) -> RawWaker {
            unreachable!("deferred callbacks are never cloned")
        }

        unsafe fn wake_by_ref(_: *const ()) {
            unreachable!("deferred callbacks are never woken by reference")
        }

        // Store callbacks in the same two words as a normal waker, with no tag.
        let vtable = const { &RawWakerVTable::new(clone, D::run, wake_by_ref, D::run) };
        // SAFETY: The waker never escapes this queue. We only wake by value
        // or drop it, both of which consume it and invoke `D::run` exactly
        // once. The caller guarantees this is safe even on another thread.
        self.push_waker(unsafe { Waker::from_raw(RawWaker::new(ptr, vtable)) });
    }

    /// Queues a box to be dropped after releasing the ring lock.
    pub(crate) fn push_drop_box<T: Send + 'static>(&mut self, value: Box<T>) {
        struct DropBox<T>(PhantomData<T>);

        impl<T> Deferred for DropBox<T> {
            unsafe fn run(ptr: *const ()) {
                // SAFETY: The caller transfers ownership of a `Box<T>`.
                drop(unsafe { Box::from_raw(ptr.cast_mut().cast::<T>()) });
            }
        }

        let ptr = Box::into_raw(value);
        // SAFETY: We own the box and `T: Send + 'static` lets us drop it later
        // on any thread.
        unsafe { self.push_deferred::<DropBox<T>>(ptr.cast()) };
    }

    /// Drains the queue in FIFO order after releasing the `UringContext`
    /// mutex. Panics are caught and discarded so that later entries still run.
    pub(crate) fn run_all(&mut self) {
        self.drain(Waker::wake);
    }

    fn drain(&mut self, consume: impl Fn(Waker)) {
        let len = mem::take(&mut self.inline_len);
        for slot in &self.inline[..len] {
            // SAFETY: We took ownership of the initialized prefix above and
            // visit each slot exactly once.
            let waker = unsafe { slot.assume_init_read() };
            let _ = catch_unwind(|| consume(waker));
        }
        for waker in self.overflow.drain(..) {
            let _ = catch_unwind(|| consume(waker));
        }
    }
}

impl Drop for DeferQueue {
    fn drop(&mut self) {
        // Release real wakers without waking them. Deferred callbacks still run.
        self.drain(drop);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};
    use std::task::Wake;

    type Log = Arc<Mutex<Vec<usize>>>;

    struct Record {
        log: Log,
        id: usize,
        panics: bool,
    }

    impl Record {
        fn record(&self) {
            self.log.lock().unwrap().push(self.id);
            if self.panics {
                panic!("panic from entry {}", self.id);
            }
        }
    }

    impl Wake for Record {
        fn wake(self: Arc<Self>) {
            self.record();
        }
    }

    impl Deferred for Record {
        unsafe fn run(ptr: *const ()) {
            // SAFETY: `push_mixed` transfers ownership of a `Box<Record>`.
            let record = unsafe { Box::from_raw(ptr.cast_mut().cast::<Record>()) };
            record.record();
        }
    }

    struct RecordDrop(Record);

    impl Drop for RecordDrop {
        fn drop(&mut self) {
            self.0.record();
        }
    }

    fn push_mixed(queue: &mut DeferQueue, log: &Log, count: usize, panics: bool) {
        for id in 0..count {
            assert_eq!(queue.has_headroom(), id <= INLINE_CAPACITY - RESERVE);
            let entry = Record {
                log: log.clone(),
                id,
                // Alternate so every kind of entry can panic.
                panics: panics && id % 2 == 0,
            };
            match id % 3 {
                0 => queue.push_waker(Arc::new(entry).into()),
                1 => {
                    let ptr = Box::into_raw(Box::new(entry));
                    // SAFETY: `Record::run` takes ownership of this box.
                    unsafe { queue.push_deferred::<Record>(ptr.cast()) };
                }
                _ => queue.push_drop_box(Box::new(RecordDrop(entry))),
            }
        }
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(Arc::strong_count(log), count + 1);
    }

    #[test]
    fn fifo_across_spill_and_reuse() {
        let mut queue = DeferQueue::new();
        let log = Log::default();
        for count in [INLINE_CAPACITY, INLINE_CAPACITY + 5, 0, 3] {
            push_mixed(&mut queue, &log, count, false);
            if count == INLINE_CAPACITY {
                assert_eq!(queue.overflow.capacity(), 0);
            }
            assert_eq!(queue.overflow.len(), count.saturating_sub(INLINE_CAPACITY));
            queue.run_all();
            assert!(queue.has_headroom());
            assert!(queue.overflow.is_empty());
            assert_eq!(Arc::strong_count(&log), 1);
            let mut log = log.lock().unwrap();
            assert_eq!(*log, (0..count).collect::<Vec<_>>());
            log.clear();
        }
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn panics_do_not_skip_wakes_or_drops() {
        let mut queue = DeferQueue::new();
        let log = Log::default();
        let count = INLINE_CAPACITY + 10;
        for panics in [true, false] {
            push_mixed(&mut queue, &log, count, panics);
            queue.run_all();
            assert_eq!(*log.lock().unwrap(), (0..count).collect::<Vec<_>>());
            assert_eq!(Arc::strong_count(&log), 1);
            log.lock().unwrap().clear();
        }
    }

    fn check_drop(panics: bool) {
        let log = Log::default();
        let mut queue = DeferQueue::new();
        let count = INLINE_CAPACITY + 10;
        push_mixed(&mut queue, &log, count, panics);
        drop(queue);
        // Entries with id divisible by three are wakers and must not wake.
        let expected: Vec<_> = (0..count).filter(|id| id % 3 != 0).collect();
        assert_eq!(*log.lock().unwrap(), expected);
        assert_eq!(Arc::strong_count(&log), 1);
    }

    #[test]
    fn drop_releases_wakers_and_runs_callbacks() {
        check_drop(false);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn drop_survives_panics() {
        check_drop(true);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn drop_survives_panicking_waker_destructor() {
        struct Panics;

        impl Wake for Panics {
            fn wake(self: Arc<Self>) {
                drop(self);
            }
        }

        impl Drop for Panics {
            fn drop(&mut self) {
                panic!("panicking waker destructor");
            }
        }

        static DROPS: Mutex<usize> = Mutex::new(0);
        struct Zst;

        impl Drop for Zst {
            fn drop(&mut self) {
                *DROPS.lock().unwrap() += 1;
            }
        }

        let mut queue = DeferQueue::new();
        queue.push_waker(Arc::new(Panics).into());
        queue.push_drop_box(Box::new(Zst));
        drop(queue);
        assert_eq!(*DROPS.lock().unwrap(), 1);
    }
}
