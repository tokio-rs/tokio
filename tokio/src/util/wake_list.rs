use core::mem::MaybeUninit;
use core::ptr;
use std::any::Any;
use std::task::Waker;

const NUM_WAKERS: usize = 32;

/// A list of wakers to be woken.
///
/// # Invariants
///
/// The first `curr` elements of `inner` are initialized.
pub(crate) struct WakeList {
    inner: [MaybeUninit<Waker>; NUM_WAKERS],
    curr: usize,
}

fn drop_panic_safely(panic: Box<dyn Any + Send>) {
    // Drop any extra or unresumed panic payload inside `catch_unwind` to
    // avoid aborting if its `Drop` impl also panics.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(panic)));
}

/// Captures the first waker panic across multiple [`WakeList`] batches so
/// remaining batches still run before unwinding.
#[derive(Default)]
pub(crate) struct WakePanic(Option<Box<dyn Any + Send>>);

impl WakePanic {
    #[inline]
    pub(crate) fn new() -> Self {
        Self(None)
    }

    #[inline]
    pub(crate) fn resume(mut self) {
        if let Some(panic) = self.0.take() {
            std::panic::resume_unwind(panic);
        }
    }

    fn record(&mut self, panic: Box<dyn Any + Send>) {
        if self.0.is_none() {
            self.0 = Some(panic);
        } else {
            drop_panic_safely(panic);
        }
    }
}

impl Drop for WakePanic {
    fn drop(&mut self) {
        if let Some(panic) = self.0.take() {
            drop_panic_safely(panic);
        }
    }
}

impl WakeList {
    pub(crate) fn new() -> Self {
        const UNINIT_WAKER: MaybeUninit<Waker> = MaybeUninit::uninit();

        Self {
            inner: [UNINIT_WAKER; NUM_WAKERS],
            curr: 0,
        }
    }

    #[inline]
    pub(crate) fn can_push(&self) -> bool {
        self.curr < NUM_WAKERS
    }

    pub(crate) fn push(&mut self, val: Waker) {
        debug_assert!(self.can_push());

        self.inner[self.curr] = MaybeUninit::new(val);
        self.curr += 1;
    }

    #[allow(dead_code)]
    pub(crate) fn wake_all(&mut self) {
        let mut panic = WakePanic::new();
        self.wake_all_collecting_panic(&mut panic);
        panic.resume();
    }

    pub(crate) fn wake_all_collecting_panic(&mut self, first_panic: &mut WakePanic) {
        struct DropGuard {
            start: *mut Waker,
            end: *mut Waker,
        }

        impl Drop for DropGuard {
            fn drop(&mut self) {
                // SAFETY: Both pointers are part of the same object, with `start <= end`.
                let len = unsafe { self.end.offset_from(self.start) } as usize;
                let slice = ptr::slice_from_raw_parts_mut(self.start, len);
                // SAFETY: All elements in `start..len` are initialized, so we can drop them.
                unsafe { ptr::drop_in_place(slice) };
            }
        }

        debug_assert!(self.curr <= NUM_WAKERS);

        let mut guard = {
            let start = self.inner.as_mut_ptr().cast::<Waker>();
            // SAFETY: The resulting pointer is in bounds or one after the length of the same object.
            let end = unsafe { start.add(self.curr) };
            // Transfer ownership of the wakers in `inner` to `DropGuard`.
            self.curr = 0;
            DropGuard { start, end }
        };
        while !ptr::eq(guard.start, guard.end) {
            // SAFETY: `start` is always initialized if `start != end`.
            let waker = unsafe { ptr::read(guard.start) };
            // SAFETY: The resulting pointer is in bounds or one after the length of the same object.
            guard.start = unsafe { guard.start.add(1) };
            // Wake every remaining entry even if an earlier waker panics so
            // already-dequeued waiters are not stranded without a wakeup.
            if let Err(panic) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waker.wake()))
            {
                first_panic.record(panic);
            }
        }
    }
}

impl Drop for WakeList {
    fn drop(&mut self) {
        let slice =
            ptr::slice_from_raw_parts_mut(self.inner.as_mut_ptr().cast::<Waker>(), self.curr);
        // SAFETY: The first `curr` elements are initialized, so we can drop them.
        unsafe { ptr::drop_in_place(slice) };
    }
}
