//! A runtime that shuts down when one of its tasks panics
//! ([`UnhandledPanic::ShutdownRuntime`](crate::runtime::UnhandledPanic)):
//! the panic sets the runtime's flag, stops its workers and wakes every
//! `block_on` of the runtime, each of which then panics, as every later one
//! does. A runtime that ignores panics pays nothing for this: its tasks
//! carry no link back to it, and its `block_on` runs the caller's future
//! as it is.

use core::future::Future;
use core::pin::Pin;
use core::task::Context;
use std::sync::atomic::Ordering;

use super::Inner;
use crate::rt::shard::run::ErasedPoll;
use crate::sync::Notified;

impl Inner {
    /// A task of this runtime panicked, and the runtime shuts down on that.
    pub(crate) fn shut_down_on_panic(&self) {
        // The flag before the wake: a `block_on` reads it once its wait is
        // made, so it either sees the flag or hears the wake.
        if !self.panicked.swap(true, Ordering::AcqRel) {
            self.workers.stop_all();
            self.on_panic.notify_waiters();
        }
    }
}

/// Non-generic wrapper around an [`ErasedPoll`] that panics once a task of
/// `inner` panicked.
pub(super) struct Watched<'a, 'b, 'c> {
    inner: &'a Inner,
    notified: Pin<&'b mut Notified<'a>>,
    poll: &'b mut ErasedPoll<'c>,
}

impl<'a, 'b, 'c> Watched<'a, 'b, 'c> {
    pub(super) fn new(
        inner: &'a Inner,
        notified: Pin<&'b mut Notified<'a>>,
        poll: &'b mut ErasedPoll<'c>,
    ) -> Self {
        Self {
            inner,
            notified,
            poll,
        }
    }

    pub(super) fn erased(&mut self) -> ErasedPoll<'_> {
        unsafe fn poll_watched(data: *mut (), cx: &mut Context<'_>) -> bool {
            // SAFETY: `data` points to `Watched` alive for the run.
            let state = unsafe { &mut *data.cast::<Watched<'_, '_, '_>>() };
            if state.inner.panicked.load(Ordering::Acquire) {
                shut_down();
            }
            if state.poll.poll(cx) {
                return true;
            }
            if state.notified.as_mut().poll(cx).is_ready() {
                shut_down();
            }
            false
        }
        // SAFETY: `self` stays valid for `'_` and matches `poll_watched`.
        unsafe { ErasedPoll::from_raw(core::ptr::from_mut(self).cast(), poll_watched) }
    }
}

#[cold]
#[expect(
    clippy::panic,
    reason = "`UnhandledPanic::ShutdownRuntime`: every `block_on` of the runtime panics, as documented"
)]
fn shut_down() -> ! {
    panic!("the runtime shut down because one of its tasks panicked")
}
