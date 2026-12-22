//! Tasks: a spawned future, the [`Runnable`] a run queue holds for it, and
//! the [`Task`] handle that awaits its output.
//!
//! A task is one allocation (see `raw`) with one state word. Spawning
//! returns its `Runnable`, already scheduled, and its handle. Running the
//! runnable polls the future once; a waker that fires makes a new runnable
//! and hands it to the task's [`Schedule`], which puts it in a run queue. A
//! wake during the poll only marks the task, and the run hands it to the
//! schedule once the poll is over, so a task is never polled twice at once
//! and never re-polled from inside its own poll.
//!
//! The semantics are those of the established task crate the old executor
//! was built on:
//!
//! - A poll that panics completes the task with the panic, and awaiting the
//!   handle resumes it. So does a hook around the poll that panics, and a
//!   future that panics as it is dropped, whether the task completed or was
//!   cancelled: the panic stays for the handle even after a cancel. A panic
//!   nobody can take (the handle is gone), and a panic of an output's drop
//!   or of the task's memory as it is freed, are logged at error. No panic
//!   of the task's own code unwinds out of a run or aborts.
//! - Dropping the handle cancels the task: its future is dropped by the next
//!   run, or right away by the runnable's drop. [`Task::detach`] lets it run
//!   to the end instead, and [`Task::cancel`] cancels and returns the output
//!   if the task had completed.
//! - Dropping a runnable without running it cancels the task and drops its
//!   future there; awaiting the handle then panics, and a
//!   [`FallibleTask`] returns `None`.
//!
//! Two fixes the established crate has not released are part of this one:
//! the poll's waker is the task's canonical waker (`will_wake` holds between
//! it and its clones), and the state is read again after the poll, so the
//! exchange after a poll that woke the task or cloned its waker does not
//! start from a value it is sure to miss.

mod header;
mod join;
pub(crate) mod list;
#[cfg(all(test, loom))]
mod loom_tests;
pub(crate) mod names;
mod raw;
mod state;
#[cfg(all(test, not(loom)))]
mod tests;

use core::future::Future;
use core::mem::ManuallyDrop;
use core::ptr::NonNull;
use core::task::{RawWaker, Waker};

use self::header::Header;
pub use self::join::{AbortHandle, FallibleTask, Join, JoinError, Task};
use crate::sync::internal::Ordering;

/// A task's id: unique among the tasks of the process, never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(pub(super) core::num::NonZeroU64);

impl core::fmt::Display for Id {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

/// The id of the task being polled on this thread, `None` outside a task (in
/// `block_on`'s own future, on a blocking-pool thread).
pub(crate) fn current_id() -> Option<Id> {
    crate::coop::current_task()
}

use self::raw::RawTask;
pub(crate) use self::raw::{DetachedComplete, RawSched, RawSchedOps, concrete_raw_sched_ops};

/// How a task came to be scheduled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScheduleInfo {
    /// The task woke itself during its own poll (a yield, an IO operation
    /// that completed at once): a run queue gives other tasks a turn first.
    pub(crate) woken_while_running: bool,
}

impl ScheduleInfo {
    pub(crate) const fn new(woken_while_running: bool) -> Self {
        Self {
            woken_while_running,
        }
    }
}

/// Where a woken task goes.
///
/// # Safety
///
/// `schedule` is called with `self` borrowed from the memory of `runnable`'s
/// own task, which an implementation may rely on to find `self` again.
/// Once it has handed the runnable to a place another thread takes it from,
/// that thread may run the task to its end and free it, `self` included: an
/// implementation then must not touch `self` again unless it took a
/// reference to the task before the handoff (a [`Runnable::waker`]).
pub(crate) unsafe trait Schedule: Sized {
    /// Concrete `F`-independent transition entry points for this schedule.
    const RAW_OPS: RawSchedOps = RawSched::<Self>::OPS;

    fn schedule(&self, runnable: Runnable, info: ScheduleInfo);

    /// Drops the task's future (`drop` does), where and as the schedule
    /// wants it dropped. `links` is the task's place in its list, if it is
    /// on one.
    fn drop_future(&self, _links: &list::Links, drop: impl FnOnce()) {
        drop();
    }

    /// [`drop_future`](Self::drop_future) for a runnable dropped without running, which may be
    /// on any thread: one that is not the list's owner decides nothing from `links`.
    fn drop_future_off(&self, links: &list::Links, drop: impl FnOnce()) {
        self.drop_future(links, drop);
    }

    /// A poll of the task returned pending, the run's reference still held:
    /// a schedule that lists its tasks lists it now, if it is not.
    fn pending(&self, _links: &list::Links) {}

    /// Just before each poll of the task's future, inside the poll's catch:
    /// a panic here is the poll's.
    fn before_poll(&self, _id: Id) {}

    /// Whether [`after_poll`](Self::after_poll) or
    /// [`terminated`](Self::terminated) do anything: the one test the normal
    /// path makes.
    fn has_hooks(&self) -> bool {
        false
    }

    /// Just after each poll of the task's future; the panic it caught, which
    /// the task then completes with.
    fn after_poll(&self, _id: Id) -> Option<crate::rt::caught::Panic> {
        None
    }

    /// The task's future was dropped: it completed or was cancelled. The
    /// panic it caught, which goes as a panic of the future's drop does.
    fn terminated(&self, _id: Id) -> Option<crate::rt::caught::Panic> {
        None
    }

    /// The task's outcome is a panic. Never unwinds.
    fn panicked(&self, _id: Id) {}
}

/// A scheduled task: running it polls the task's future once.
///
/// Dropping a runnable without running it cancels the task and drops its
/// future on the dropping thread.
pub(crate) struct Runnable {
    ptr: NonNull<()>,
}

// SAFETY: a runnable is a reference to a task whose future, for a `spawn`ed
// task, is `Send`; for a task of `spawn_unchecked` the caller promised that
// the runnable is run and dropped only where that is sound.
unsafe impl Send for Runnable {}
// SAFETY: `&Runnable` only reads the header or clones a waker.
unsafe impl Sync for Runnable {}

impl Runnable {
    /// # Safety
    ///
    /// `ptr` is a task pointer whose reference the runnable takes over.
    pub(crate) unsafe fn from_raw(ptr: NonNull<()>) -> Self {
        Self { ptr }
    }

    /// The task pointer, keeping the reference: [`from_raw`](Self::from_raw)
    /// makes the runnable again.
    pub(crate) fn into_raw(self) -> NonNull<()> {
        ManuallyDrop::new(self).ptr
    }

    #[inline(always)]
    pub(crate) fn links(&self) -> &list::Links {
        &self.header().links
    }

    fn header(&self) -> &Header {
        // SAFETY: the runnable's reference keeps the task alive.
        unsafe { self.ptr.cast::<Header>().as_ref() }
    }

    /// The task's inbox link, keeping the reference:
    /// [`from_link`](Self::from_link) makes the runnable again.
    pub(crate) fn into_link(self) -> NonNull<crate::rt::inbox::Link> {
        let header = self.into_raw().cast::<Header>();
        // SAFETY: a field of the live header the reference keeps.
        unsafe { NonNull::new_unchecked(&raw mut (*header.as_ptr()).link) }
    }

    /// # Safety
    ///
    /// `link` came from [`into_link`](Self::into_link), whose reference the
    /// runnable takes over.
    pub(crate) unsafe fn from_link(link: NonNull<crate::rt::inbox::Link>) -> Self {
        let offset = core::mem::offset_of!(Header, link);
        Self {
            // SAFETY: the link is the `link` field of a task's header.
            ptr: unsafe { NonNull::new_unchecked(link.as_ptr().cast::<u8>().sub(offset).cast()) },
        }
    }

    /// Polls the task's future once. Returns true when the task woke itself
    /// during the poll and was handed to its schedule again.
    pub(crate) fn run(self) -> bool {
        let ptr = self.into_raw().as_ptr();
        // SAFETY: the runnable's reference goes to the run.
        unsafe { ((*ptr.cast::<Header>()).vtable.run)(ptr) }
    }

    /// Hands the runnable back to the task's schedule.
    pub(crate) fn schedule(self) {
        let ptr = self.into_raw().as_ptr();
        // SAFETY: the runnable's reference goes to the new runnable.
        unsafe { ((*ptr.cast::<Header>()).vtable.schedule)(ptr, ScheduleInfo::new(false)) }
    }

    /// A waker of the task, which holds its own reference.
    pub(crate) fn waker(&self) -> Waker {
        let ptr = self.ptr.as_ptr().cast_const();
        // SAFETY: the borrowed waker is never dropped, so it counts no
        // reference; its clone counts its own.
        let borrowed = ManuallyDrop::new(unsafe {
            Waker::from_raw(RawWaker::new(ptr, &self.header().vtable.waker))
        });
        (*borrowed).clone()
    }
}

impl Drop for Runnable {
    fn drop(&mut self) {
        let ptr = self.ptr.as_ptr().cast_const();
        // SAFETY: the runnable's reference goes to the drop.
        unsafe { (self.header().vtable.drop_runnable)(ptr) };
    }
}

impl core::fmt::Debug for Runnable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Runnable").field("task", &self.ptr).finish()
    }
}

/// Closes a listed task for a walk at shutdown: one idle (its future owned by nobody) gets the
/// right to drop its future, as a runnable the caller drops at once, here; one scheduled or
/// running is only closed, and its runnable's owner drops the future.
///
/// # Safety
///
/// `links` is the `links` of a live task's header, and the caller is its list's owner.
pub(crate) unsafe fn close_listed(links: &list::Links) -> Option<Runnable> {
    let offset = core::mem::offset_of!(Header, links);
    // SAFETY: the links are the `links` field of a task's header, which is the start of its cell.
    let ptr = unsafe { core::ptr::from_ref(links).cast::<u8>().sub(offset) };
    // SAFETY: as above, and a listed task's future is live, so the task is.
    let closed = join::close(unsafe { &*ptr.cast::<Header>() })?;
    // SAFETY: `close` added a reference for the runnable of an idle task.
    closed
        .idle
        .then(|| unsafe { Runnable::from_raw(NonNull::new_unchecked(ptr.cast_mut().cast())) })
}

/// A reference to a task that was listed or is to be, held in an edit of a list posted to its
/// owner: the task's memory stays until the owner applies the edit.
pub(crate) struct TaskRef(Waker);

impl TaskRef {
    /// A reference to the task whose header holds `links`.
    ///
    /// # Safety
    ///
    /// `links` is the `links` of a live task's header.
    pub(crate) unsafe fn new(links: &list::Links) -> Self {
        let offset = core::mem::offset_of!(Header, links);
        // SAFETY: the links are the `links` field of a task's header, which is the start of its cell.
        let ptr = unsafe { core::ptr::from_ref(links).cast::<u8>().sub(offset) };
        // SAFETY: the task is live; the borrowed waker is never dropped, so it counts no
        // reference, and its clone counts its own.
        let borrowed = ManuallyDrop::new(unsafe {
            Waker::from_raw(RawWaker::new(
                ptr.cast(),
                &(*ptr.cast::<Header>()).vtable.waker,
            ))
        });
        Self((*borrowed).clone())
    }

    fn header(&self) -> &Header {
        // SAFETY: the waker's data is the task pointer, kept alive by its reference.
        unsafe { &*self.0.data().cast::<Header>() }
    }

    /// The task's place in its list.
    pub(crate) fn links(&self) -> &list::Links {
        &self.header().links
    }

    /// Whether the task was neither completed nor closed: its future is live.
    pub(crate) fn is_open(&self) -> bool {
        self.header().state.load(Ordering::Acquire) & (state::COMPLETED | state::CLOSED) == 0
    }

    /// How many references the task has, for a test.
    #[cfg(test)]
    pub(crate) fn references(&self) -> usize {
        self.header().state.load(Ordering::Acquire) / state::REFERENCE
    }

    /// [`close_listed`] for the task, which needs no list.
    pub(crate) fn close(&self) -> Option<Runnable> {
        // SAFETY: the links are the task's, live while this reference is.
        unsafe { close_listed(self.links()) }
    }
}

/// Spawns `future` as a task that `schedule` places when it is woken.
/// Returns the task's runnable, scheduled once and not yet handed to
/// `schedule`, and its handle.
#[inline(always)]
pub(crate) fn spawn<F, S>(future: F, schedule: S) -> (Runnable, Task<F::Output>)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    S: Schedule + Send + Sync + 'static,
{
    // SAFETY: everything the task holds may cross threads and lives as long
    // as it needs to.
    unsafe { spawn_unchecked(future, schedule) }
}

/// [`spawn`] without the `Send` and `'static` bounds.
///
/// # Safety
///
/// The future is polled and dropped only on a thread where that is sound
/// (its owner's, for a future that is not `Send`), everything it borrows
/// outlives the task, and the schedule may be called from any thread that
/// holds a waker.
#[inline(always)]
pub(crate) unsafe fn spawn_unchecked<F, S>(future: F, schedule: S) -> (Runnable, Task<F::Output>)
where
    F: Future,
    S: Schedule,
{
    // SAFETY: the caller's contract.
    unsafe { spawn_unchecked_with(future, || schedule) }
}

/// [`spawn_unchecked`] with the schedule that `schedule` makes, which must not
/// panic: made once the task's memory is there, so it is written in place.
///
/// # Safety
///
/// As [`spawn_unchecked`]'s.
#[inline(always)]
pub(crate) unsafe fn spawn_unchecked_with<F, S>(
    future: F,
    schedule: impl FnOnce() -> S,
) -> (Runnable, Task<F::Output>)
where
    F: Future,
    S: Schedule,
{
    let ptr = RawTask::<F, S>::allocate(future, schedule);
    // SAFETY: a new task holds the runnable's reference and the handle's flag.
    unsafe { (Runnable::from_raw(ptr), Task::from_raw(ptr)) }
}

/// Runs `f`, aborting the process if it panics: what a panic inside a run
/// loop's bookkeeping gets, as unwinding there would leave its state half
/// done.
#[inline]
pub(crate) fn abort_on_panic<R>(f: impl FnOnce() -> R) -> R {
    struct Abort;
    impl Drop for Abort {
        fn drop(&mut self) {
            std::process::abort();
        }
    }
    let abort = Abort;
    let out = f();
    core::mem::forget(abort);
    out
}
