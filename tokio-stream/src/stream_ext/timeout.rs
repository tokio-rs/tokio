use crate::stream_ext::{safe_delay, Fuse};
use crate::Stream;
use tokio::time::{sleep_until, Instant, Sleep};

use core::future::Future;
use core::pin::Pin;
use core::task::{ready, Context, Poll};
use futures_core::FusedStream;
use pin_project_lite::pin_project;
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadlineState {
    /// A deadline is pending registration; `deadline` is either `None` or
    /// already elapsed, so it is not registered with the time driver.
    Deferred(Instant),
    /// `deadline` is `Some` and registered with the time driver for the
    /// current item.
    Armed,
    /// `Elapsed` has already been yielded for the current item.
    Elapsed,
    /// The inner stream has terminated.
    Terminated,
}

pin_project! {
    /// Stream returned by the [`timeout`](super::StreamExt::timeout) method.
    #[must_use = "streams do nothing unless polled"]
    #[derive(Debug)]
    pub struct Timeout<S> {
        #[pin]
        stream: Fuse<S>,
        #[pin]
        deadline: Option<Sleep>,
        duration: Duration,
        state: DeadlineState,
    }
}

/// Error returned by `Timeout` and `TimeoutRepeating`.
#[derive(Debug, PartialEq, Eq)]
pub struct Elapsed(());

impl<S: Stream> Timeout<S> {
    pub(super) fn new(stream: S, duration: Duration) -> Self {
        let duration = safe_delay(duration);
        let initial_deadline = Instant::now() + duration;

        Timeout {
            stream: Fuse::new(stream),
            deadline: None,
            duration,
            state: DeadlineState::Deferred(initial_deadline),
        }
    }
}

impl<S: Stream> Stream for Timeout<S> {
    type Item = Result<S::Item, Elapsed>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut me = self.project();
        if *me.state == DeadlineState::Terminated {
            return Poll::Ready(None);
        }

        match me.stream.poll_next(cx) {
            Poll::Ready(Some(item)) => {
                let next = Instant::now() + *me.duration;
                match *me.state {
                    DeadlineState::Armed => {
                        let delay = me.deadline.as_mut().as_pin_mut().unwrap();
                        if delay.is_elapsed() {
                            *me.state = DeadlineState::Deferred(next);
                        } else if delay.deadline() != next {
                            delay.reset(next);
                        }
                    }
                    DeadlineState::Deferred(_) | DeadlineState::Elapsed => {
                        *me.state = DeadlineState::Deferred(next);
                    }
                    DeadlineState::Terminated => unreachable!(),
                }
                return Poll::Ready(Some(Ok(item)));
            }
            Poll::Ready(None) => {
                me.deadline.set(None);
                *me.state = DeadlineState::Terminated;
                return Poll::Ready(None);
            }
            Poll::Pending => {}
        }

        let delay = match *me.state {
            DeadlineState::Elapsed => return Poll::Pending,
            DeadlineState::Deferred(when) => {
                let delay = match me.deadline.as_mut().as_pin_mut() {
                    Some(mut delay) => {
                        delay.as_mut().reset(when);
                        delay
                    }
                    None => {
                        me.deadline.set(Some(sleep_until(when)));
                        me.deadline.as_mut().as_pin_mut().unwrap()
                    }
                };
                *me.state = DeadlineState::Armed;
                delay
            }
            DeadlineState::Armed => me.deadline.as_mut().as_pin_mut().unwrap(),
            DeadlineState::Terminated => unreachable!(),
        };

        ready!(delay.poll(cx));
        *me.state = DeadlineState::Elapsed;
        Poll::Ready(Some(Err(Elapsed::new())))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lower, upper) = self.stream.size_hint();

        // The timeout stream may insert an error before and after each message
        // from the underlying stream, but no more than one error between each
        // message. Hence the upper bound is computed as 2x+1.

        // Using a helper function to enable use of question mark operator.
        fn twice_plus_one(value: Option<usize>) -> Option<usize> {
            value?.checked_mul(2)?.checked_add(1)
        }

        (lower, twice_plus_one(upper))
    }
}

impl<S: Stream> FusedStream for Timeout<S> {
    fn is_terminated(&self) -> bool {
        self.stream.is_terminated()
    }
}

// ===== impl Elapsed =====

impl Elapsed {
    pub(crate) fn new() -> Self {
        Elapsed(())
    }
}

impl fmt::Display for Elapsed {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        "deadline has elapsed".fmt(fmt)
    }
}

impl std::error::Error for Elapsed {}

impl From<Elapsed> for std::io::Error {
    fn from(_err: Elapsed) -> std::io::Error {
        std::io::ErrorKind::TimedOut.into()
    }
}
