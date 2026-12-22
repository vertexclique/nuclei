//! A task's memory and every transition of its life, behind type-erased
//! function pointers.
//!
//! One allocation holds the [`Header`], the task's [`Schedule`] and a union
//! of its future and its output: the output is written where the future was
//! once the future is gone. The header comes first, followed immediately by
//! the schedule in [`CellHead`], so the task pointer is a header pointer and
//! every transition that does not touch the future or its output is
//! parameterized only over the schedule `S` ([`RawSched`]) rather than
//! monomorphized per future `F`. The [`TaskVTable`] in the header reaches the
//! typed code from a `Runnable`, a `Waker` or a `Task` that know only the
//! pointer.
//!
//! # Invariants
//!
//! - **One poll at a time.** Only the holder of the `Runnable` polls, and it
//!   sets [`RUNNING`] first; a wake during the poll only sets [`SCHEDULED`],
//!   and the run reschedules the task after the poll.
//! - **The future is dropped once, by the side that owns it.** A `Runnable`
//!   (or the run) drops it, or the run that finds [`CLOSED`] after its poll,
//!   or the run whose reference turns out the last of a task with no handle
//!   (its last waker went during or just after the poll). A cancel, or the
//!   last waker, that finds the task idle schedules it once more instead, so
//!   the future of a task bound to one thread is dropped on that thread.
//! - **No transition unwinds.** The task's own code that runs outside its
//!   poll's catch (its future's drop, a hook, an output nobody takes, the
//!   drop of what the memory holds) has its panic caught where it happens.
//!   A panic of the poll, a hook or the future's drop is the task's outcome
//!   for its handle, even a handle that cancelled: a cancel whose future's
//!   drop panicked ends as a completion with that panic, closed no more
//!   ([`settle`](RawSched::settle)). With no handle left, a panic is logged
//!   at error (`proofs/tla/task/Task.tla`).
//! - **The memory lives while anything refers to it.** The count holds the
//!   `Runnable` and every `Waker`, the [`TASK`] flag the handle; the last of
//!   them to go frees the memory, after the future and the output are gone.
//! - **One waker for one task.** Every waker of a task points at the waker
//!   table inside its header's `TaskVTable`, so wakers of one task compare
//!   equal under `will_wake`, the poll's own included.

use core::alloc::Layout;
use core::future::Future;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::pin::Pin;
use core::ptr::NonNull;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::header::Header;
use super::header::wake_caught;
use super::state::{
    AWAITER, CLOSED, COMPLETED, HELD, NOTIFYING, REFERENCE, REGISTERING, RUNNING, SCHEDULED, TASK,
};
use super::{Id, Runnable, Schedule, ScheduleInfo};
pub(crate) use crate::rt::caught::Panic;
use crate::rt::caught::{self, Thin};
use crate::sync::internal::{Ordering, UnsafeCell};

/// The typed functions of one kind of task, reached through its header.
pub(super) struct TaskVTable {
    /// Hands a `Runnable` the caller made for the task to its schedule.
    pub(super) schedule: unsafe fn(*const (), ScheduleInfo),
    /// Drops a runnable that is not run: the task closes, its future goes.
    pub(super) drop_runnable: unsafe fn(*const ()),
    /// Moves the output out, into the `Result<T, Panic>` the second pointer
    /// points to.
    pub(super) read_output: unsafe fn(*const (), *mut ()),
    /// Frees the memory.
    pub(super) destroy: unsafe fn(*const ()),
    /// Polls the future once; true when the task woke itself and was
    /// scheduled again.
    pub(super) run: unsafe fn(*const ()) -> bool,
    /// The table of every waker of the task.
    pub(super) waker: RawWakerVTable,
    /// Allocation layout of `Cell<F, S>`, used by [`RawSched::destroy_uncached`]
    /// for tasks larger than the thread-local cache.
    layout: Layout,
    /// Drops `(*cell.core).future` in place (a no-op when `!needs_drop::<F>()`).
    drop_future_core: unsafe fn(*const ()),
    /// Takes `(*cell.core).output` and drops it via [`drop_unclaimed`].
    drop_output_core: unsafe fn(*const ()),
    /// Writes `Err(panic)` into `(*cell.core).output`.
    write_panic_core: unsafe fn(*const (), Panic),
    /// Takes `Err(panic)` back out of `(*cell.core).output`.
    take_panic_core: unsafe fn(*const ()) -> Option<Panic>,
}

/// The `F`-independent prefix of every task cell. `repr(C)` keeps `header` at
/// offset 0 and `schedule` at a fixed offset that depends only on `S`.
#[repr(C)]
struct CellHead<S> {
    header: Header,
    schedule: S,
}

/// The memory of a task. `repr(C)` keeps `head` (and so `header` and
/// `schedule`) at the same offsets for every future `F`.
#[repr(C)]
struct Cell<F: Future, S> {
    head: CellHead<S>,
    core: UnsafeCell<Core<F>>,
}

/// The future until it completes, then its output.
union Core<F: Future> {
    future: ManuallyDrop<F>,
    output: ManuallyDrop<Result<F::Output, Panic>>,
}

/// State handed back from [`RawSched::complete_value_checked`] when a task
/// with a `Drop` output has no handle left (`TASK == 0`): the caller takes
/// the output onto its stack before the final exchange frees the task block,
/// then drops the output after `destroy` (`fs::call::Ending`).
pub(crate) struct DetachedComplete {
    awaiter: Option<Waker>,
    claimed: bool,
    state: usize,
}

/// Concrete `F`-independent task transition entry points for one [`Schedule`]
/// implementation. Production schedules ([`Sched<false>`], [`Sched<true>`],
/// `PoolSched`) populate this with non-generic functions compiled once inside
/// `nuclei`, so downstream crates never re-instantiate `RawSched<S>`.
#[derive(Clone, Copy)]
pub(crate) struct RawSchedOps {
    pub(crate) schedule: unsafe fn(*const (), ScheduleInfo),
    pub(crate) drop_runnable: unsafe fn(*const ()),
    pub(crate) destroy_classes: [unsafe fn(*const ()); crate::mem::CLASSES],
    pub(crate) destroy_uncached: unsafe fn(*const ()),
    pub(crate) wake: unsafe fn(*const ()),
    pub(crate) wake_by_ref: unsafe fn(*const ()),
    pub(crate) drop_waker: unsafe fn(*const ()),
    pub(crate) end_queued: unsafe fn(*const ()) -> bool,
    pub(crate) finish_pending_slow: unsafe fn(*const (), usize) -> bool,
    pub(crate) finish_panicked: unsafe fn(*const (), Panic) -> bool,
    pub(crate) finish_drop_panicked: unsafe fn(*const (), Panic) -> bool,
    pub(crate) ended_with_drop: unsafe fn(*const (), Option<Panic>) -> Option<Panic>,
    pub(crate) complete_value_trivial: unsafe fn(*const ()),
    pub(crate) complete_value_checked: unsafe fn(*const ()) -> Option<DetachedComplete>,
    pub(crate) commit_detached: unsafe fn(*const (), DetachedComplete) -> Option<Waker>,
}

/// Defines a `const $name: RawSchedOps` backed by non-generic functions
/// compiled once in `nuclei` for schedule type `$sched`.
macro_rules! concrete_raw_sched_ops {
    ($name:ident, $sched:ty) => {
        const $name: crate::rt::task::RawSchedOps = {
            unsafe fn schedule(ptr: *const (), info: crate::rt::task::ScheduleInfo) {
                // SAFETY: delegates to `RawSched<$sched>::schedule` with identical contract.
                unsafe { crate::rt::task::RawSched::<$sched>::schedule(ptr, info) }
            }
            unsafe fn drop_runnable(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::drop_runnable`.
                unsafe { crate::rt::task::RawSched::<$sched>::drop_runnable(ptr) }
            }
            unsafe fn destroy_class<const CLASS: usize>(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::destroy_class::<CLASS>`.
                unsafe { crate::rt::task::RawSched::<$sched>::destroy_class::<CLASS>(ptr) }
            }
            #[cold]
            unsafe fn destroy_uncached(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::destroy_uncached`.
                unsafe { crate::rt::task::RawSched::<$sched>::destroy_uncached(ptr) }
            }
            unsafe fn wake(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::wake`.
                unsafe { crate::rt::task::RawSched::<$sched>::wake(ptr) }
            }
            unsafe fn wake_by_ref(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::wake_by_ref`.
                unsafe { crate::rt::task::RawSched::<$sched>::wake_by_ref(ptr) }
            }
            unsafe fn drop_waker(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::drop_waker_body`.
                unsafe { crate::rt::task::RawSched::<$sched>::drop_waker_body(ptr) }
            }
            #[cold]
            unsafe fn end_queued(ptr: *const ()) -> bool {
                // SAFETY: delegates to `RawSched<$sched>::end_queued`.
                unsafe { crate::rt::task::RawSched::<$sched>::end_queued(ptr) }
            }
            unsafe fn finish_pending_slow(ptr: *const (), state: usize) -> bool {
                // SAFETY: delegates to `RawSched<$sched>::finish_pending_slow`.
                unsafe { crate::rt::task::RawSched::<$sched>::finish_pending_slow(ptr, state) }
            }
            #[cold]
            unsafe fn finish_panicked(ptr: *const (), panic: crate::rt::caught::Panic) -> bool {
                // SAFETY: delegates to `RawSched<$sched>::finish_panicked`.
                unsafe { crate::rt::task::RawSched::<$sched>::finish_panicked(ptr, panic) }
            }
            #[cold]
            unsafe fn finish_drop_panicked(
                ptr: *const (),
                panic: crate::rt::caught::Panic,
            ) -> bool {
                // SAFETY: delegates to `RawSched<$sched>::finish_drop_panicked`.
                unsafe { crate::rt::task::RawSched::<$sched>::finish_drop_panicked(ptr, panic) }
            }
            #[cold]
            unsafe fn ended_with_drop(
                ptr: *const (),
                dropped: Option<crate::rt::caught::Panic>,
            ) -> Option<crate::rt::caught::Panic> {
                // SAFETY: delegates to `RawSched<$sched>::ended_with_drop`.
                unsafe { crate::rt::task::RawSched::<$sched>::ended_with_drop(ptr, dropped) }
            }
            unsafe fn complete_value_trivial(ptr: *const ()) {
                // SAFETY: delegates to `RawSched<$sched>::complete_value_trivial`.
                unsafe { crate::rt::task::RawSched::<$sched>::complete_value_trivial(ptr) }
            }
            unsafe fn complete_value_checked(
                ptr: *const (),
            ) -> Option<crate::rt::task::DetachedComplete> {
                // SAFETY: delegates to `RawSched<$sched>::complete_value_checked`.
                unsafe { crate::rt::task::RawSched::<$sched>::complete_value_checked(ptr) }
            }
            #[cold]
            unsafe fn commit_detached(
                ptr: *const (),
                detached: crate::rt::task::DetachedComplete,
            ) -> Option<core::task::Waker> {
                // SAFETY: delegates to `RawSched<$sched>::commit_detached`.
                unsafe { crate::rt::task::RawSched::<$sched>::commit_detached(ptr, detached) }
            }
            crate::rt::task::RawSchedOps {
                schedule,
                drop_runnable,
                destroy_classes: [
                    destroy_class::<0>,
                    destroy_class::<1>,
                    destroy_class::<2>,
                    destroy_class::<3>,
                    destroy_class::<4>,
                    destroy_class::<5>,
                    destroy_class::<6>,
                    destroy_class::<7>,
                    destroy_class::<8>,
                    destroy_class::<9>,
                    destroy_class::<10>,
                    destroy_class::<11>,
                    destroy_class::<12>,
                    destroy_class::<13>,
                    destroy_class::<14>,
                    destroy_class::<15>,
                ],
                destroy_uncached,
                wake,
                wake_by_ref,
                drop_waker,
                end_queued,
                finish_pending_slow,
                finish_panicked,
                finish_drop_panicked,
                ended_with_drop,
                complete_value_trivial,
                complete_value_checked,
                commit_detached,
            }
        };
    };
}
pub(crate) use concrete_raw_sched_ops;

/// Clones any task's waker without depending on `F` or `S`.
unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
    // SAFETY: a waker refers to a live task whose header sits at offset 0.
    let header = unsafe { &*ptr.cast::<Header>() };
    // Relaxed, as for any reference count: the clone holds a reference
    // already, so nothing it reads is new.
    let state = header.state.fetch_add(REFERENCE, Ordering::Relaxed);
    if state > isize::MAX as usize {
        std::process::abort();
    }
    RawWaker::new(ptr, &header.vtable.waker)
}

/// Shared no-op future drop for futures where `!core::mem::needs_drop::<F>()`.
unsafe fn noop_drop_future(_ptr: *const ()) {}

/// The `F`-independent transitions of every task using schedule `S`.
///
/// Compiled once per `Schedule` implementation rather than once per future.
pub(crate) struct RawSched<S>(PhantomData<S>);

impl<S: Schedule> RawSched<S> {
    pub(crate) const OPS: RawSchedOps = RawSchedOps {
        schedule: Self::schedule,
        drop_runnable: Self::drop_runnable,
        destroy_classes: [
            Self::destroy_class::<0>,
            Self::destroy_class::<1>,
            Self::destroy_class::<2>,
            Self::destroy_class::<3>,
            Self::destroy_class::<4>,
            Self::destroy_class::<5>,
            Self::destroy_class::<6>,
            Self::destroy_class::<7>,
            Self::destroy_class::<8>,
            Self::destroy_class::<9>,
            Self::destroy_class::<10>,
            Self::destroy_class::<11>,
            Self::destroy_class::<12>,
            Self::destroy_class::<13>,
            Self::destroy_class::<14>,
            Self::destroy_class::<15>,
        ],
        destroy_uncached: Self::destroy_uncached,
        wake: Self::wake,
        wake_by_ref: Self::wake_by_ref,
        drop_waker: Self::drop_waker_body,
        end_queued: Self::end_queued,
        finish_pending_slow: Self::finish_pending_slow,
        finish_panicked: Self::finish_panicked,
        finish_drop_panicked: Self::finish_drop_panicked,
        ended_with_drop: Self::ended_with_drop,
        complete_value_trivial: Self::complete_value_trivial,
        complete_value_checked: Self::complete_value_checked,
        commit_detached: Self::commit_detached,
    };
    /// # Safety
    ///
    /// `ptr` is a live task whose schedule type is `S`.
    #[inline(always)]
    unsafe fn head<'a>(ptr: *const ()) -> &'a CellHead<S> {
        // SAFETY: `Cell<F, S>` is `#[repr(C)]` with `head: CellHead<S>` first.
        unsafe { &*ptr.cast::<CellHead<S>>() }
    }

    /// The schedule of `runnable`'s task, which the runnable (or another reference) keeps for as
    /// long as the caller uses it.
    ///
    /// # Safety
    ///
    /// The task's schedule type is `S`, and a reference keeps the task for `'a`.
    #[inline(always)]
    pub(crate) unsafe fn schedule_of<'a>(runnable: &Runnable) -> &'a S {
        // SAFETY: the caller's contract.
        unsafe { &Self::head(runnable.ptr.as_ptr()).schedule }
    }

    /// Wakes the task, spending the waker's reference. An idle task, the common one, takes one
    /// test and one exchange; any other goes to [`wake_general`](Self::wake_general).
    ///
    /// # Safety
    ///
    /// `ptr` is the task of a waker whose reference this takes.
    #[inline(always)]
    pub(crate) unsafe fn wake(ptr: *const ()) {
        // SAFETY: a waker refers to a live task, and this one's reference is
        // spent below exactly once.
        unsafe {
            let header = &Self::head(ptr).header;
            let state = header.state.load(Ordering::Acquire);
            if state & (SCHEDULED | RUNNING | COMPLETED | CLOSED) != 0 {
                return Self::wake_general(ptr, state);
            }
            match header.state.compare_exchange_weak(
                state,
                state | SCHEDULED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // The waker's reference becomes the runnable's.
                Ok(_) => Self::schedule(ptr, ScheduleInfo::new(false)),
                Err(actual) => Self::wake_general(ptr, actual),
            }
        }
    }

    /// [`wake`](Self::wake) for any word, `state` the last seen: a task that is not idle, or whose
    /// word changed under the first exchange.
    ///
    /// # Safety
    ///
    /// As [`wake`](Self::wake)'s.
    #[inline(never)]
    unsafe fn wake_general(ptr: *const (), mut state: usize) {
        // SAFETY: a waker refers to a live task, and this one's reference is
        // spent below exactly once.
        unsafe {
            let header = &Self::head(ptr).header;
            loop {
                if state & (COMPLETED | CLOSED) != 0 {
                    Self::drop_waker_cold(ptr);
                    return;
                }
                let new = state | SCHEDULED;
                // Already scheduled, the exchange changes nothing but still
                // publishes what the waker wrote before to the run.
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) if state & (SCHEDULED | RUNNING) == 0 => {
                        // The waker's reference becomes the runnable's.
                        Self::schedule(ptr, ScheduleInfo::new(false));
                        return;
                    }
                    // Already scheduled, or running: the run reschedules it.
                    Ok(_) => {
                        Self::drop_waker_cold(ptr);
                        return;
                    }
                    Err(actual) => state = actual,
                }
            }
        }
    }

    /// Wakes the task, the waker keeping its reference, as [`wake`](Self::wake) does.
    ///
    /// # Safety
    ///
    /// `ptr` is the task of a live waker.
    #[inline(always)]
    pub(crate) unsafe fn wake_by_ref(ptr: *const ()) {
        // SAFETY: a waker refers to a live task, which it keeps alive while
        // the schedule runs.
        unsafe {
            let header = &Self::head(ptr).header;
            let state = header.state.load(Ordering::Acquire);
            if state & (SCHEDULED | RUNNING | COMPLETED | CLOSED) != 0 {
                return Self::wake_by_ref_general(ptr, state);
            }
            match header.state.compare_exchange_weak(
                state,
                // An idle task gets a reference for its new runnable.
                (state | SCHEDULED) + REFERENCE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if state > isize::MAX as usize {
                        std::process::abort();
                    }
                    Self::schedule(ptr, ScheduleInfo::new(false));
                }
                Err(actual) => Self::wake_by_ref_general(ptr, actual),
            }
        }
    }

    /// [`wake_by_ref`](Self::wake_by_ref) for any word, as [`wake_general`](Self::wake_general).
    ///
    /// # Safety
    ///
    /// As [`wake_by_ref`](Self::wake_by_ref)'s.
    #[inline(never)]
    unsafe fn wake_by_ref_general(ptr: *const (), mut state: usize) {
        // SAFETY: a waker refers to a live task, which it keeps alive while
        // the schedule runs.
        unsafe {
            let header = &Self::head(ptr).header;
            loop {
                if state & (COMPLETED | CLOSED) != 0 {
                    return;
                }
                let idle = state & (SCHEDULED | RUNNING) == 0;
                // An idle task gets a reference for its new runnable.
                let new = if idle {
                    (state | SCHEDULED) + REFERENCE
                } else {
                    state | SCHEDULED
                };
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        if idle {
                            if state > isize::MAX as usize {
                                std::process::abort();
                            }
                            Self::schedule(ptr, ScheduleInfo::new(false));
                        }
                        return;
                    }
                    Err(actual) => state = actual,
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn drop_waker_cold(ptr: *const ()) {
        // SAFETY: the caller's contract.
        unsafe { Self::drop_waker_body(ptr) }
    }

    #[inline(always)]
    pub(crate) unsafe fn drop_waker_body(ptr: *const ()) {
        // SAFETY: a waker refers to a live task; its reference goes here.
        unsafe {
            let header = &Self::head(ptr).header;
            let new = header.state.fetch_sub(REFERENCE, Ordering::AcqRel) - REFERENCE;
            if new & HELD == 0 {
                if new & (COMPLETED | CLOSED) == 0 {
                    // Nothing can wake the task any more and nobody awaits it:
                    // it is closed and scheduled once more, so its future is
                    // dropped where it runs. No reference is left to race.
                    header
                        .state
                        .store(SCHEDULED | CLOSED | REFERENCE, Ordering::Release);
                    Self::schedule(ptr, ScheduleInfo::new(false));
                } else {
                    (header.vtable.destroy)(ptr);
                }
            }
        }
    }

    /// Drops a reference held by a run, or by a `Runnable` that closed the
    /// task; the last reference with no handle frees the task.
    ///
    /// Called on a runner whenever the task is still open: a run that ends
    /// Pending and finds its reference the last one, with no handle, holds a
    /// task nothing can wake or await again (its last waker went during the
    /// poll, or just after it). The future is dropped here, on the runner,
    /// rather than left behind when the memory goes.
    unsafe fn drop_ref(ptr: *const ()) {
        // SAFETY: the caller holds the reference it drops; with none left and
        // no handle, nobody else reaches the task.
        unsafe {
            let header = &Self::head(ptr).header;
            let new = header.state.fetch_sub(REFERENCE, Ordering::AcqRel) - REFERENCE;
            if new & HELD == 0 {
                if new & (COMPLETED | CLOSED) == 0 {
                    Self::end_unawaited(ptr);
                } else {
                    (header.vtable.destroy)(ptr);
                }
            }
        }
    }

    /// Ends an open task whose last reference was just dropped, with no handle: closed, with a
    /// reference of its own while its future is dropped, so one a list edit posted in the drop
    /// takes keeps the task (its last drop finds it closed and frees it), and the future is not
    /// dropped twice. The task is freed here only if that reference is the last.
    ///
    /// # Safety
    ///
    /// The task is open with no reference left and no handle: nothing else touches it.
    #[cold]
    #[inline(never)]
    unsafe fn end_unawaited(ptr: *const ()) {
        // SAFETY: the caller's contract; the reference added here keeps the task meanwhile.
        unsafe {
            let header = &Self::head(ptr).header;
            header.state.fetch_add(REFERENCE + CLOSED, Ordering::AcqRel);
            Self::drop_unawaited(ptr);
            let new = header.state.fetch_sub(REFERENCE, Ordering::AcqRel) - REFERENCE;
            if new & HELD == 0 {
                (header.vtable.destroy)(ptr);
            }
        }
    }

    /// Hands a `Runnable` for the task to its schedule. The caller made the
    /// reference the runnable takes over.
    #[inline(always)]
    pub(crate) unsafe fn schedule(ptr: *const (), info: ScheduleInfo) {
        // SAFETY: the reference handed over keeps the task alive until the
        // runnable is run or dropped; the schedule's own contract covers
        // what it does after a handoff to another thread.
        unsafe {
            let runnable = Runnable::from_raw(NonNull::new_unchecked(ptr.cast_mut()));
            Self::head(ptr).schedule.schedule(runnable, info);
        }
    }

    /// Drops the future of a task nobody can wake or await any more: a
    /// panic of the drop is logged.
    ///
    /// # Safety
    ///
    /// The caller owns the live future.
    unsafe fn drop_unawaited(ptr: *const ()) {
        // SAFETY: the caller's contract, and its reference keeps the task.
        unsafe {
            if let Some(panic) = Self::drop_future_here(ptr) {
                lost_ending(Self::head(ptr).header.id, panic);
            }
        }
    }

    /// Drops the future, then tells the schedule. A panic of the drop, or of
    /// the terminate hook after it, is caught and returned: the drop's, the
    /// hook's then logged.
    ///
    /// # Safety
    ///
    /// The caller owns the live future.
    unsafe fn drop_future_here(ptr: *const ()) -> Option<Panic> {
        // SAFETY: the caller owns the live future.
        unsafe {
            let head = Self::head(ptr);
            let mut dropped = None;
            let drop_core = head.header.vtable.drop_future_core;
            head.schedule.drop_future(&head.header.links, || {
                dropped = caught::catch(|| drop_core(ptr));
            });
            if dropped.is_none() && !head.schedule.has_hooks() {
                return None;
            }
            ended_with(&head.schedule, head.header.id, dropped)
        }
    }

    /// Runs the terminate hook (if any) and merges its panic with `dropped`.
    ///
    /// # Safety
    ///
    /// `ptr` is a live task whose future was just dropped.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn ended_with_drop(ptr: *const (), dropped: Option<Panic>) -> Option<Panic> {
        // SAFETY: the caller's contract.
        unsafe {
            let head = Self::head(ptr);
            ended_with(&head.schedule, head.header.id, dropped)
        }
    }

    /// [`drop_future_here`](Self::drop_future_here) for a runnable dropped on any thread.
    ///
    /// # Safety
    ///
    /// The caller owns the live future.
    #[cold]
    #[inline(never)]
    unsafe fn drop_future_off(ptr: *const ()) -> Option<Panic> {
        // SAFETY: the caller owns the live future.
        unsafe {
            let head = Self::head(ptr);
            let mut dropped = None;
            let drop_core = head.header.vtable.drop_future_core;
            head.schedule.drop_future_off(&head.header.links, || {
                dropped = caught::catch(|| drop_core(ptr));
            });
            if dropped.is_none() && !head.schedule.has_hooks() {
                return None;
            }
            ended_with(&head.schedule, head.header.id, dropped)
        }
    }

    /// The exchange that ends a cancel once the future is gone: clears
    /// `clear` from the word and returns the word before. `panic`: the
    /// future's drop panicked, and [`settle_panicked`](Self::settle_panicked)
    /// hands the panic on.
    ///
    /// # Safety
    ///
    /// The caller holds a reference and dropped the future.
    #[inline(always)]
    unsafe fn settle(ptr: *const (), clear: usize, panic: Option<Panic>) -> usize {
        // SAFETY: the caller's contract.
        unsafe {
            match panic {
                None => Self::head(ptr)
                    .header
                    .state
                    .fetch_and(!clear, Ordering::AcqRel),
                Some(panic) => Self::settle_panicked(ptr, clear, panic),
            }
        }
    }

    /// [`settle`](Self::settle) after a drop that panicked: the one exchange
    /// also completes the task with the panic, closed no more, while its
    /// handle is there, so whoever awaits the handle resumes it. With no
    /// handle left the panic is logged.
    ///
    /// # Safety
    ///
    /// As [`settle`](Self::settle).
    #[cold]
    #[inline(never)]
    unsafe fn settle_panicked(ptr: *const (), clear: usize, panic: Panic) -> usize {
        // SAFETY: the caller's reference keeps the task. The future is gone,
        // and nothing reads the cell until the exchange says it holds an
        // output, or after the exchange if it does not.
        unsafe {
            let header = &Self::head(ptr).header;
            (header.vtable.write_panic_core)(ptr, panic);
            let mut state = header.state.load(Ordering::Acquire);
            loop {
                let new = if state & TASK != 0 {
                    (state & !clear & !CLOSED) | COMPLETED
                } else {
                    state & !clear
                };
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => state = actual,
                }
            }
            if state & TASK == 0
                && let Some(panic) = (header.vtable.take_panic_core)(ptr)
            {
                lost_ending(header.id, panic);
            }
            state
        }
    }

    /// A runnable dropped without running (`Runnable`'s drop): the task
    /// closes unless it completed, the future the runnable owns goes, and so
    /// does the runnable's reference.
    ///
    /// # Safety
    ///
    /// `ptr` is the task of the runnable, whose reference this takes.
    pub(crate) unsafe fn drop_runnable(ptr: *const ()) {
        // SAFETY: the runnable's reference keeps the task until `drop_ref`.
        unsafe {
            let header = &Self::head(ptr).header;
            let mut state = header.state.load(Ordering::Acquire);
            loop {
                if state & (COMPLETED | CLOSED) != 0 {
                    break;
                }
                match header.state.compare_exchange_weak(
                    state,
                    state | CLOSED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => state = actual,
                }
            }
            // A runnable exists only for a task that has not completed, so
            // its future is there, and the runnable owns it now.
            let panic = Self::drop_future_off(ptr);
            let state = Self::settle(ptr, SCHEDULED, panic);
            if state & AWAITER != 0 {
                header.notify(None);
            }
            Self::drop_ref(ptr);
        }
    }

    /// Drops what a task's memory holds, the schedule and a stored waker, before it is freed:
    /// either may panic as it goes, and the memory is freed all the same.
    ///
    /// # Safety
    ///
    /// Nothing refers to the task any more.
    #[inline(always)]
    unsafe fn drop_head(head: *mut CellHead<S>) {
        // SAFETY: the caller's contract.
        unsafe {
            // With no waker stored the header has nothing to drop, so the schedule goes alone:
            // one drop, with no other to run if it panics.
            if (*head).header.keeps_awaiter() {
                Self::drop_head_awaited(head);
            } else if let Some(panic) =
                caught::catch(|| core::ptr::drop_in_place(&raw mut (*head).schedule))
            {
                lost_freeing(panic);
            }
        }
    }

    /// [`drop_head`](Self::drop_head) for a task whose header still stores a waker.
    ///
    /// # Safety
    ///
    /// As [`drop_head`](Self::drop_head)'s.
    #[cold]
    #[inline(never)]
    unsafe fn drop_head_awaited(head: *mut CellHead<S>) {
        // SAFETY: the caller's contract.
        if let Some(panic) = caught::catch(|| unsafe { core::ptr::drop_in_place(head) }) {
            lost_freeing(panic);
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn destroy_class<const CLASS: usize>(ptr: *const ()) {
        // SAFETY: nothing refers to the task any more; its future and output
        // are gone, and the union has no drop glue of its own, so dropping
        // `CellHead<S>` drops every live field of `Cell<F, S>`.
        unsafe {
            let head = ptr.cast_mut().cast::<CellHead<S>>();
            let header = &(*head).header;
            super::names::forget(&header.id);
            Self::drop_head(head);
            // Read only now, so no register keeps it over the drop: it has no
            // drop of its own, and is there until the memory goes.
            let owner = (*head).header.owner;
            // SAFETY: the memory came from `mem::alloc` with class `CLASS`
            // and `owner`, and nothing uses it now.
            crate::mem::free_class_const::<CLASS>(NonNull::new_unchecked(head.cast()), owner);
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn destroy_uncached(ptr: *const ()) {
        // SAFETY: as `destroy_class`, for a layout outside the cache classes.
        unsafe {
            let head = ptr.cast_mut().cast::<CellHead<S>>();
            let header = &(*head).header;
            super::names::forget(&header.id);
            let layout = header.vtable.layout;
            Self::drop_head(head);
            // SAFETY: allocated with `layout` itself, and nothing uses it now.
            crate::mem::free_uncached(NonNull::new_unchecked(head.cast()), layout);
        }
    }

    /// Takes the awaiter, drops the run's reference, then wakes the awaiter:
    /// the end of a run that leaves the task completed or closed.
    #[inline(always)]
    unsafe fn finish(ptr: *const (), state: usize) {
        // SAFETY: the run's reference is live until `drop_ref`, and the
        // awaiter taken first does not need the task.
        unsafe {
            let header = &Self::head(ptr).header;
            let awaiter = if state & AWAITER != 0 {
                header.take(None)
            } else {
                None
            };
            Self::drop_ref(ptr);
            if let Some(waker) = awaiter {
                wake_caught(waker);
            }
        }
    }

    /// Contended, rescheduled, closed, or last-reference path after a poll
    /// returned `Poll::Pending` (`schedule.pending` already ran).
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference with `RUNNING` set, already left
    /// the coop task, and already called `schedule.pending(&header.links)`.
    #[inline(never)]
    pub(crate) unsafe fn finish_pending_slow(ptr: *const (), mut state: usize) -> bool {
        // SAFETY: the caller's contract.
        unsafe {
            let header = &Self::head(ptr).header;
            loop {
                if state & CLOSED != 0 {
                    return Self::end_closed(ptr);
                }
                // Neither woken nor closed: the run's reference goes in
                // the same exchange, so no later run of the task (woken
                // meanwhile on another thread) is followed by this one's
                // drop.
                let new = if state & SCHEDULED != 0 {
                    state & !RUNNING
                } else {
                    (state & !RUNNING) - REFERENCE
                };
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) if state & SCHEDULED != 0 => {
                        // Woken during the poll: the run's reference goes
                        // to the new runnable.
                        Self::schedule(ptr, ScheduleInfo::new(true));
                        return true;
                    }
                    Ok(_) => {
                        // The last reference, with no handle: nothing can
                        // wake or await the task again.
                        if new & HELD == 0 {
                            Self::end_unawaited(ptr);
                        }
                        return false;
                    }
                    Err(actual) => state = actual,
                }
            }
        }
    }

    /// The end of a run whose poll (or after-poll hook) panicked.
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference with `RUNNING` set, the future is
    /// still live, and the coop task has been left.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn finish_panicked(ptr: *const (), panic: Panic) -> bool {
        // SAFETY: the caller's contract.
        unsafe {
            let head = Self::head(ptr);
            let header = &head.header;
            if let Some(drop_panic) = Self::drop_future_here(ptr) {
                lost_again(header.id, drop_panic);
            }
            Self::finish_drop_panicked(ptr, panic)
        }
    }

    /// Completes a task with `panic` once the future is already dropped.
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference with `RUNNING` set, the future is
    /// gone, and the coop task has been left.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn finish_drop_panicked(ptr: *const (), panic: Panic) -> bool {
        // SAFETY: the caller's contract.
        unsafe {
            let head = Self::head(ptr);
            let header = &head.header;
            (header.vtable.write_panic_core)(ptr, panic);
            head.schedule.panicked(header.id);
            let state = header.state.load(Ordering::Acquire);
            Self::complete_panicked(ptr, state)
        }
    }

    /// Completes a run whose `Ok(value)` has no destructor
    /// (`!core::mem::needs_drop::<F::Output>()`).
    ///
    /// With no awaiter stored, one exchange and no register kept over a call: the other two
    /// ways are calls in tail position.
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference, `Ok(value)` is written in the
    /// cell, and `!core::mem::needs_drop::<F::Output>()`.
    #[inline(always)]
    pub(crate) unsafe fn complete_value_trivial(ptr: *const ()) {
        // SAFETY: the run's reference is live until the exchange drops it,
        // and `Ok(value)` needs no drop if unclaimed or cancelled.
        unsafe {
            let header = &Self::head(ptr).header;
            let state = header.state.load(Ordering::Acquire);
            if state & AWAITER != 0 {
                return Self::complete_awaited(ptr, state);
            }
            let done = (state & !RUNNING & !SCHEDULED) | COMPLETED;
            if state & TASK != 0 {
                // The handle keeps the task.
                if let Err(actual) = header.state.compare_exchange_weak(
                    state,
                    done - REFERENCE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Self::complete_contended(ptr, actual);
                }
                return;
            }
            let new = (done | CLOSED) - REFERENCE;
            match header.state.compare_exchange_weak(
                state,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) if new & HELD == 0 => (header.vtable.destroy)(ptr),
                Ok(_) => {}
                Err(actual) => Self::complete_contended(ptr, actual),
            }
        }
    }

    /// [`complete_value_trivial`](Self::complete_value_trivial) for a task whose handle is
    /// awaited: claims the awaiter, completes, then wakes it. Out of line, so a completion
    /// nobody awaits keeps no frame for the waker.
    ///
    /// # Safety
    ///
    /// As [`complete_value_trivial`](Self::complete_value_trivial)'s.
    #[inline(never)]
    unsafe fn complete_awaited(ptr: *const (), state: usize) {
        // SAFETY: the run's reference is live until the exchange drops it.
        unsafe {
            let header = &Self::head(ptr).header;
            // A handle that let go, or the awaiter's cell in use, takes the general way.
            if state & (TASK | NOTIFYING | REGISTERING) != TASK {
                return Self::complete_contended(ptr, state);
            }
            let waker = match header.claim_seen(state) {
                Ok(waker) => waker,
                Err(actual) => return Self::complete_contended(ptr, actual),
            };
            let new = ((state & !RUNNING & !SCHEDULED & !AWAITER) | COMPLETED) - REFERENCE;
            match header.state.compare_exchange_weak(
                state | NOTIFYING,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // The handle keeps the task.
                Ok(_) => {
                    if let Some(waker) = waker {
                        wake_caught(waker);
                    }
                }
                Err(actual) => Self::complete_general(ptr, actual, Some(waker)),
            }
        }
    }

    /// [`complete_value_trivial`](Self::complete_value_trivial) once an exchange found the word
    /// changed, or the awaiter's cell was another's, with nothing claimed yet: a call of its own,
    /// so that nothing of the claim it starts without takes room in its callers' frames.
    ///
    /// # Safety
    ///
    /// As [`complete_value_trivial`](Self::complete_value_trivial)'s.
    #[cold]
    #[inline(never)]
    unsafe fn complete_contended(ptr: *const (), state: usize) {
        // SAFETY: the caller's contract.
        unsafe { Self::complete_general(ptr, state, None) }
    }

    /// The completion for any word: `claimed` is the awaiter, if this completion has claimed it
    /// already.
    ///
    /// # Safety
    ///
    /// As [`complete_value_trivial`](Self::complete_value_trivial)'s.
    #[cold]
    #[inline(never)]
    unsafe fn complete_general(
        ptr: *const (),
        mut state: usize,
        mut claimed: Option<Option<Waker>>,
    ) {
        // SAFETY: the run's reference is live until the exchange drops it,
        // and `Ok(value)` needs no drop if unclaimed or cancelled.
        unsafe {
            let header = &Self::head(ptr).header;
            let last = loop {
                if claimed.is_none()
                    && state & AWAITER != 0
                    && state & (NOTIFYING | REGISTERING) == 0
                {
                    let (waker, ours, now) = header.claim();
                    if ours {
                        claimed = Some(waker);
                    }
                    state = now;
                }
                let mut new = (state & !RUNNING & !SCHEDULED) | COMPLETED;
                if state & TASK == 0 {
                    new |= CLOSED;
                }
                if claimed.is_some() {
                    new &= !(NOTIFYING | AWAITER);
                }
                new -= REFERENCE;
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break new & HELD == 0,
                    Err(actual) => state = actual,
                }
            };
            if last {
                (header.vtable.destroy)(ptr);
            }
            if let Some(Some(waker)) = claimed {
                wake_caught(waker);
            }
        }
    }

    /// Completes a run whose `Ok(value)` has a destructor: handles the awaited
    /// and cancelled cases directly, returning `Some(DetachedComplete)` only
    /// when `TASK == 0` and the value has not yet been taken out, so the typed
    /// caller can move the value onto its stack before `destroy` runs.
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference and `Ok(value)` is written in the
    /// cell.
    #[inline(always)]
    pub(crate) unsafe fn complete_value_checked(ptr: *const ()) -> Option<DetachedComplete> {
        // SAFETY: the run's reference is live until the exchange drops it.
        unsafe {
            let header = &Self::head(ptr).header;
            let mut state = header.state.load(Ordering::Acquire);
            let mut awaiter = None;
            let mut claimed = false;
            let mut dropped_cancelled = false;
            let last = loop {
                if !claimed && state & AWAITER != 0 && state & (NOTIFYING | REGISTERING) == 0 {
                    let (waker, ours, now) = header.claim();
                    if ours {
                        awaiter = waker;
                        claimed = true;
                    }
                    state = now;
                }
                if !dropped_cancelled {
                    if state & TASK == 0 {
                        return Some(DetachedComplete {
                            awaiter,
                            claimed,
                            state,
                        });
                    }
                    if state & CLOSED != 0 {
                        (header.vtable.drop_output_core)(ptr);
                        dropped_cancelled = true;
                    }
                }
                let mut new = (state & !RUNNING & !SCHEDULED) | COMPLETED;
                if state & TASK == 0 {
                    new |= CLOSED;
                }
                if claimed {
                    new &= !(NOTIFYING | AWAITER);
                }
                new -= REFERENCE;
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break new & HELD == 0,
                    Err(actual) => state = actual,
                }
            };
            if last {
                (header.vtable.destroy)(ptr);
            }
            if let Some(waker) = awaiter {
                wake_caught(waker);
            }
            None
        }
    }

    /// Finishes the exchange and optional `destroy` of a detached task whose
    /// output the caller already moved onto its stack. Returns the awaiter to
    /// wake after the caller drops the output.
    ///
    /// # Safety
    ///
    /// The caller holds the run's reference, `TASK == 0`, and the output has
    /// already been moved out of the cell.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn commit_detached(
        ptr: *const (),
        detached: DetachedComplete,
    ) -> Option<Waker> {
        // SAFETY: the run's reference is live until the exchange drops it.
        unsafe {
            let header = &Self::head(ptr).header;
            let mut state = detached.state;
            let mut awaiter = detached.awaiter;
            let mut claimed = detached.claimed;
            let last = loop {
                if !claimed && state & AWAITER != 0 && state & (NOTIFYING | REGISTERING) == 0 {
                    let (waker, ours, now) = header.claim();
                    if ours {
                        awaiter = waker;
                        claimed = true;
                    }
                    state = now;
                }
                let mut new = (state & !RUNNING & !SCHEDULED) | COMPLETED | CLOSED;
                if claimed {
                    new &= !(NOTIFYING | AWAITER);
                }
                new -= REFERENCE;
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break new & HELD == 0,
                    Err(actual) => state = actual,
                }
            };
            if last {
                (header.vtable.destroy)(ptr);
            }
            awaiter
        }
    }

    /// Completes a run whose outcome is a panic in the cell: the panic stays
    /// for a handle, even one that cancelled (closed no more), and is taken
    /// out and logged only with no handle left.
    ///
    /// # Safety
    ///
    /// The run's reference, and `Err(panic)` written in the cell.
    #[cold]
    #[inline(never)]
    unsafe fn complete_panicked(ptr: *const (), mut state: usize) -> bool {
        // SAFETY: the run's reference is live until the exchange drops it,
        // and nothing of the task is touched after it unless it was the last.
        unsafe {
            let header = &Self::head(ptr).header;
            let mut awaiter = None;
            let mut claimed = false;
            let mut unclaimed = None;
            let last = loop {
                if !claimed && state & AWAITER != 0 && state & (NOTIFYING | REGISTERING) == 0 {
                    let (waker, ours, now) = header.claim();
                    if ours {
                        awaiter = waker;
                        claimed = true;
                    }
                    state = now;
                }
                if unclaimed.is_none() && state & TASK == 0 {
                    unclaimed = Some((header.vtable.take_panic_core)(ptr));
                }
                let mut new = (state & !RUNNING & !SCHEDULED) | COMPLETED;
                if state & TASK == 0 {
                    new |= CLOSED;
                } else {
                    new &= !CLOSED;
                }
                if claimed {
                    new &= !(NOTIFYING | AWAITER);
                }
                new -= REFERENCE;
                match header.state.compare_exchange_weak(
                    state,
                    new,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break new & HELD == 0,
                    Err(actual) => state = actual,
                }
            };
            if last {
                (header.vtable.destroy)(ptr);
            }
            if let Some(Some(panic)) = unclaimed {
                lost_unawaited(panic);
            }
            if let Some(waker) = awaiter {
                wake_caught(waker);
            }
            false
        }
    }

    /// The end of a run that finds the task cancelled while it waited in the
    /// queue: the future is dropped, RUNNING cleared, and the run lets go as
    /// `finish` does.
    #[cold]
    #[inline(never)]
    pub(crate) unsafe fn end_queued(ptr: *const ()) -> bool {
        // SAFETY: the run's reference is live until `finish`, and the future
        // is the run's to drop.
        unsafe {
            let panic = Self::drop_future_here(ptr);
            let state = Self::settle(ptr, RUNNING, panic);
            Self::finish(ptr, state);
            false
        }
    }

    /// The end of a Pending run that finds the task cancelled during the
    /// poll: the canceller left the future to the run, which drops it, then
    /// clears RUNNING (and a wake's SCHEDULED) and lets go as `finish` does.
    #[cold]
    #[inline(never)]
    unsafe fn end_closed(ptr: *const ()) -> bool {
        // SAFETY: the run's reference is live until `finish`, and the future
        // is the run's to drop.
        unsafe {
            let panic = Self::drop_future_here(ptr);
            let state = Self::settle(ptr, RUNNING | SCHEDULED, panic);
            Self::finish(ptr, state);
            false
        }
    }
}

/// The typed functions of the tasks of future `F` and schedule `S`.
pub(super) struct RawTask<F, S>(PhantomData<(F, S)>);

impl<F, S> RawTask<F, S>
where
    F: Future,
    S: Schedule,
{
    const VTABLE: TaskVTable = TaskVTable {
        schedule: S::RAW_OPS.schedule,
        drop_runnable: S::RAW_OPS.drop_runnable,
        read_output: Self::read_output,
        destroy: match crate::mem::class_of(Layout::new::<Cell<F, S>>()) {
            Some(class) => S::RAW_OPS.destroy_classes[class],
            None => S::RAW_OPS.destroy_uncached,
        },
        run: Self::run,
        waker: RawWakerVTable::new(
            clone_waker,
            S::RAW_OPS.wake,
            S::RAW_OPS.wake_by_ref,
            S::RAW_OPS.drop_waker,
        ),
        layout: Layout::new::<Cell<F, S>>(),
        // A model sees the drop's access to the cell whatever the future is.
        drop_future_core: if core::mem::needs_drop::<F>() || cfg!(loom) {
            Self::drop_future_core
        } else {
            noop_drop_future
        },
        drop_output_core: Self::drop_output_core,
        write_panic_core: Self::write_panic_core,
        take_panic_core: Self::take_panic_core,
    };

    /// Allocates a task, scheduled, with its handle and its `Runnable`; its
    /// memory comes from the thread's cache of task blocks (see `memory`).
    /// `schedule` makes the task's schedule once the memory is there, so it is
    /// written in place and not copied from the stack.
    #[inline(always)]
    pub(super) fn allocate(future: F, schedule: impl FnOnce() -> S) -> NonNull<()> {
        let (ptr, owner) = crate::mem::alloc(Layout::new::<Cell<F, S>>());
        let ptr = ptr.cast::<Cell<F, S>>();
        // SAFETY: fresh memory of the cell's layout, written once here.
        unsafe {
            ptr.as_ptr().write(Cell {
                head: CellHead {
                    header: Header::new(&Self::VTABLE, owner),
                    schedule: schedule(),
                },
                core: UnsafeCell::new(Core {
                    future: ManuallyDrop::new(future),
                }),
            });
        }
        ptr.cast()
    }

    /// # Safety
    ///
    /// `ptr` is a live task of this kind.
    #[inline(always)]
    unsafe fn cell<'a>(ptr: *const ()) -> &'a Cell<F, S> {
        // SAFETY: the caller's contract.
        unsafe { &*ptr.cast::<Cell<F, S>>() }
    }

    unsafe fn drop_future_core(ptr: *const ()) {
        // SAFETY: the caller owns the live future.
        unsafe {
            Self::cell(ptr)
                .core
                .with_mut(|core| ManuallyDrop::drop(&mut (*core).future));
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn drop_output_core(ptr: *const ()) {
        // SAFETY: the run's reference holds the task, the outcome is in the
        // cell, and nobody else takes it.
        unsafe {
            let output = Self::cell(ptr)
                .core
                .with_mut(|core| ManuallyDrop::take(&mut (*core).output));
            drop_unclaimed(output);
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn write_panic_core(ptr: *const (), panic: Panic) {
        // SAFETY: the future is gone and nobody reads the cell until the
        // caller's exchange publishes the outcome.
        unsafe {
            Self::cell(ptr)
                .core
                .with_mut(|core| (*core).output = ManuallyDrop::new(Err(panic)));
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn take_panic_core(ptr: *const ()) -> Option<Panic> {
        // SAFETY: the outcome is in the cell and nobody else takes it.
        unsafe {
            Self::cell(ptr)
                .core
                .with_mut(|core| ManuallyDrop::take(&mut (*core).output))
                .err()
        }
    }

    unsafe fn read_output(ptr: *const (), out: *mut ()) {
        // SAFETY: the caller closed the completed task, so the output is
        // there and it alone takes it.
        unsafe {
            let cell = Self::cell(ptr);
            cell.core.with_mut(|core| {
                out.cast::<Result<F::Output, Panic>>()
                    .write(ManuallyDrop::take(&mut (*core).output));
            });
        }
    }

    unsafe fn run(ptr: *const ()) -> bool {
        // SAFETY: the runnable's reference is the run's: the task is live
        // and only this thread polls it until RUNNING drops.
        unsafe {
            let cell = Self::cell(ptr);
            let header = &cell.head.header;

            // A runnable's task is scheduled and not running, and nothing
            // clears SCHEDULED while the runnable waits: one addition turns
            // SCHEDULED into RUNNING, whatever else the word holds.
            let state = header
                .state
                .fetch_add(RUNNING - SCHEDULED, Ordering::AcqRel);
            debug_assert_eq!(state & (SCHEDULED | RUNNING), SCHEDULED);
            if state & CLOSED != 0 {
                return (S::RAW_OPS.end_queued)(ptr);
            }

            // The task and a fresh budget are this thread's for the poll, the
            // ones before them put back after it (a `block_on` inside a task
            // polls other tasks in between).
            let entered = crate::coop::enter_task(header.id);
            let mut poll = {
                // The poll's waker borrows the run's reference.
                let waker =
                    ManuallyDrop::new(Waker::from_raw(RawWaker::new(ptr, &header.vtable.waker)));
                let cx = &mut Context::from_waker(&waker);
                // Each schedule's hooks are a check of its own, inline; a hook
                // that panics panics the poll.
                catch_unwind(AssertUnwindSafe(|| {
                    cell.head.schedule.before_poll(cell.head.header.id);
                    cell.core
                        .with_mut(|core| F::poll(Pin::new_unchecked(&mut *(*core).future), cx))
                }))
                .map_err(Box::new)
            };
            if cell.head.schedule.has_hooks()
                && let Some(panic) = cell.head.schedule.after_poll(header.id)
            {
                poll = merge_after_poll_panic(header.id, poll, panic);
            }
            crate::coop::leave_task(entered);

            match poll {
                Ok(Poll::Pending) => {
                    // The poll may have woken the task, cloned its waker, or a
                    // handle may have registered meanwhile: read the word fresh.
                    let mut state = header.state.load(Ordering::Acquire);
                    cell.head.schedule.pending(&header.links);
                    if state & (CLOSED | SCHEDULED) == 0 {
                        let new = (state & !RUNNING) - REFERENCE;
                        if new & HELD != 0 {
                            match header.state.compare_exchange_weak(
                                state,
                                new,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => return false,
                                Err(actual) => state = actual,
                            }
                        }
                    }
                    (S::RAW_OPS.finish_pending_slow)(ptr, state)
                }
                Ok(Poll::Ready(value)) => Self::finish_ready(ptr, value),
                Err(payload) => (S::RAW_OPS.finish_panicked)(ptr, *payload),
            }
        }
    }

    #[inline(always)]
    unsafe fn finish_ready(ptr: *const (), value: F::Output) -> bool {
        // SAFETY: the caller holds the run's reference, `RUNNING` is set, and
        // the poll returned `Ready(value)`.
        unsafe {
            let cell = Self::cell(ptr);
            let mut dropped = None;
            cell.head.schedule.drop_future(
                &cell.head.header.links,
                #[inline(always)]
                || {
                    dropped = caught::catch(|| {
                        cell.core
                            .with_mut(|core| ManuallyDrop::drop(&mut (*core).future))
                    });
                },
            );
            if dropped.is_some() || cell.head.schedule.has_hooks() {
                if let Some(panic) = (S::RAW_OPS.ended_with_drop)(ptr, dropped) {
                    return Self::finish_ready_drop_panicked(ptr, value, panic);
                }
            } else {
                // There is none: said so, no check of it is left for the end.
                core::mem::forget(dropped);
            }
            cell.core
                .with_mut(|core| (*core).output = ManuallyDrop::new(Ok(value)));
            if core::mem::needs_drop::<F::Output>() {
                if let Some(detached) = (S::RAW_OPS.complete_value_checked)(ptr) {
                    return Self::complete_detached(ptr, detached);
                }
                false
            } else {
                (S::RAW_OPS.complete_value_trivial)(ptr);
                false
            }
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn finish_ready_drop_panicked(ptr: *const (), value: F::Output, panic: Panic) -> bool {
        // SAFETY: the caller holds the run's reference and already dropped the future.
        unsafe {
            let id = Self::cell(ptr).head.header.id;
            if let Some(again) = caught::catch(|| drop(value)) {
                lost_again(id, again);
            }
            (S::RAW_OPS.finish_drop_panicked)(ptr, panic)
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn complete_detached(ptr: *const (), detached: DetachedComplete) -> bool {
        // SAFETY: the run's reference holds the task, `TASK == 0`, and
        // `Ok(value)` is in the cell; we move it out before `commit_detached`
        // frees the task block, then drop it after (`fs::call::Ending`).
        unsafe {
            let output = Self::cell(ptr)
                .core
                .with_mut(|core| ManuallyDrop::take(&mut (*core).output));
            let awaiter = (S::RAW_OPS.commit_detached)(ptr, detached);
            drop_unclaimed(output);
            if let Some(waker) = awaiter {
                wake_caught(waker);
            }
            false
        }
    }
}

/// What the task takes from the end of its future: the panic of the future's
/// drop if it had one, else the terminate hook's. The hook runs either way;
/// the hook's panic after the drop's is logged.
#[cold]
#[inline(never)]
fn ended_with<S>(schedule: &S, id: Id, dropped: Option<Panic>) -> Option<Panic>
where
    S: Schedule,
{
    match (dropped, schedule.terminated(id)) {
        (None, hook) => hook,
        (dropped, None) => dropped,
        (Some(dropped), Some(hook)) => {
            lost_again(id, hook);
            Some(dropped)
        }
    }
}

/// Merges a panic from the after-poll hook into the poll's outcome.
#[cold]
#[inline(never)]
fn merge_after_poll_panic<T>(
    id: Id,
    poll: Result<Poll<T>, Thin>,
    panic: Panic,
) -> Result<Poll<T>, Thin> {
    match poll {
        Ok(Poll::Pending) => Err(Box::new(panic)),
        Ok(Poll::Ready(value)) => {
            if let Some(again) = caught::catch(|| drop(value)) {
                lost_again(id, again);
            }
            Err(Box::new(panic))
        }
        Err(first) => {
            lost_again(id, panic);
            Err(first)
        }
    }
}

/// Drops the output of a task nobody awaits: a panic as its outcome, and a
/// panic of a value's drop, are logged.
#[inline(always)]
pub(super) fn drop_unclaimed<T>(output: Result<T, Panic>) {
    match output {
        Ok(value) => {
            if let Some(panic) = caught::catch(|| drop(value)) {
                lost_output(panic);
            }
        }
        Err(panic) => lost_unawaited(panic),
    }
}

/// Logs the panic of a task nobody awaits.
#[cold]
#[inline(never)]
pub(super) fn lost_unawaited(panic: Panic) {
    caught::lost(format_args!("a task panicked and nobody awaited it"), panic);
}

/// Logs the panic of the drop of an output nobody took.
#[cold]
#[inline(never)]
fn lost_output(panic: Panic) {
    caught::lost(
        format_args!("a task's output panicked as it was dropped"),
        panic,
    );
}

/// Logs the panic of task `id`'s future's drop (or its terminate hook) that
/// nobody awaits.
#[cold]
#[inline(never)]
fn lost_ending(id: Id, panic: Panic) {
    caught::lost(format_args!("task {id} panicked as it ended"), panic);
}

/// Logs a panic of task `id` that came after the one its outcome holds.
#[cold]
#[inline(never)]
fn lost_again(id: Id, panic: Panic) {
    caught::lost(format_args!("task {id} panicked again as it ended"), panic);
}

/// Logs the panic of the drop of what a task's memory held as it was freed.
#[cold]
#[inline(never)]
fn lost_freeing(panic: Panic) {
    caught::lost(
        format_args!("a task panicked as its memory was freed"),
        panic,
    );
}
