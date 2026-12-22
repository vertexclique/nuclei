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
/// `inner` panicked. The caller's future ends with the poll that finds it
/// ready, that panics, or that it panics in: dropped there, inside the shard,
/// and not with the frame of the `block_on` that holds it.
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
            // Any way out of this poll but a pending future is the future's last.
            let ending = Ending(&mut *state.poll);
            if state.inner.panicked.load(Ordering::Acquire) {
                shut_down();
            }
            if ending.0.poll(cx) {
                return true;
            }
            if state.notified.as_mut().poll(cx).is_ready() {
                shut_down();
            }
            core::mem::forget(ending);
            false
        }
        /// Drops the caller's future as the poll that holds this returns or unwinds.
        struct Ending<'a, 'b>(&'a mut ErasedPoll<'b>);
        impl Drop for Ending<'_, '_> {
            fn drop(&mut self) {
                // SAFETY: the poll that drops this answered that the future is ready, or
                // unwinds out of its `block_on`: nothing polls the future again.
                unsafe { self.0.end() };
            }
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

#[cfg(all(test, not(loom)))]
mod tests {
    use core::future::Future;
    use core::pin::Pin;
    use core::task::{Context, Poll};
    use std::cell::Cell;
    use std::rc::Rc;

    use crate::rt::context;
    use crate::runtime::{Builder, UnhandledPanic};

    /// Ready at once; says as it drops whether the thread ran a shard then.
    struct Seen(Rc<Cell<Option<bool>>>);

    impl Future for Seen {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            Poll::Ready(())
        }
    }

    impl Drop for Seen {
        fn drop(&mut self) {
            self.0.set(Some(context::current(|shard| shard.is_some())));
        }
    }

    /// A runtime that shuts down on a panic drops a `block_on`'s future in the poll that ends
    /// it, the thread's shard still running; one that does not, with the frame of the call.
    #[test]
    fn a_watched_block_on_drops_its_future_inside_the_shard() {
        for (on_panic, inside) in [
            (UnhandledPanic::ShutdownRuntime, true),
            (UnhandledPanic::Ignore, false),
        ] {
            let rt = Builder::new()
                .worker_threads(0)
                .unhandled_panic(on_panic)
                .build()
                .unwrap();
            let seen = Rc::new(Cell::new(None));
            rt.block_on(Seen(Rc::clone(&seen)));
            assert_eq!(seen.get(), Some(inside), "{on_panic:?}");
        }
    }

    /// The same of a future a watched `block_on` unwinds out of: its own panic.
    #[test]
    fn a_watched_block_on_drops_a_future_that_panicked_inside_the_shard() {
        struct Fails {
            _seen: Seen,
        }
        impl Future for Fails {
            type Output = ();

            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                panic!("the future fails")
            }
        }
        let rt = Builder::new()
            .worker_threads(0)
            .unhandled_panic(UnhandledPanic::ShutdownRuntime)
            .build()
            .unwrap();
        let seen = Rc::new(Cell::new(None));
        let future = Fails {
            _seen: Seen(Rc::clone(&seen)),
        };
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(future)));
        assert!(ran.is_err());
        assert_eq!(seen.get(), Some(true));
    }

    /// The same of a future that waited first: the loop's poll ends it as the first one does.
    #[test]
    fn a_watched_block_on_drops_a_future_that_waited_inside_the_shard() {
        /// Pending once, woken as it answers.
        struct Waits {
            waited: bool,
            _seen: Seen,
        }
        impl Future for Waits {
            type Output = ();

            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.waited {
                    return Poll::Ready(());
                }
                self.waited = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
        let rt = Builder::new()
            .worker_threads(0)
            .unhandled_panic(UnhandledPanic::ShutdownRuntime)
            .build()
            .unwrap();
        let seen = Rc::new(Cell::new(None));
        rt.block_on(Waits {
            waited: false,
            _seen: Seen(Rc::clone(&seen)),
        });
        assert_eq!(seen.get(), Some(true));
    }

    /// The same of a call a task's panic ends: the poll that hears of it drops the future.
    #[test]
    fn a_watched_block_on_a_task_ends_drops_its_future_inside_the_shard() {
        let rt = Builder::new()
            .worker_threads(0)
            .unhandled_panic(UnhandledPanic::ShutdownRuntime)
            .build()
            .unwrap();
        let seen = Rc::new(Cell::new(None));
        let held = Seen(Rc::clone(&seen));
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async move {
                let _held = held;
                crate::spawn(async { panic!("a task fails") }).detach();
                core::future::pending::<()>().await
            });
        }));
        assert!(ran.is_err());
        assert_eq!(seen.get(), Some(true));
    }
}
