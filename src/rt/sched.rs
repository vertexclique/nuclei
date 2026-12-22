//! Where a task of a shard goes when it is woken, and the counts of live
//! tasks placement reads (a shard's) and a detached thread waits on (a
//! home's).

use core::mem::ManuallyDrop;
use std::sync::Arc;

use super::caught::{self, Panic};
use super::context::{self, Bracketed};
use super::handoff::home::Home;
use super::shard::{IoOp, ListOp, Shared};
use super::task::list::Links;
use super::task::{RawSched, Runnable, Schedule, ScheduleInfo};
use crate::sync::internal::Ordering;

/// The schedule of a task placed on a shard. `BOUND`: the task is bound to its home's thread,
/// known at compile time so the paths of one kind carry nothing of the other's. Its fields are let go of in
/// its own drop, inline in the task's destroy, rather than in a drop glue
/// called there.
pub(crate) struct Sched<const BOUND: bool> {
    shard: ManuallyDrop<Arc<Shared>>,
    /// The home of a task whose future is not `Send`: it runs on its home's
    /// thread only, whichever shard that thread runs.
    home: ManuallyDrop<Option<Arc<Home>>>,
    /// Its runtime's task hooks, if it has any.
    hooks: ManuallyDrop<Option<Arc<super::tuning::TaskHooks>>>,
    /// Whether the task counts in its shard's live tasks (and, bound, in its home's) until its
    /// future is dropped, which happens inside the shard's runtime wherever that is
    /// (proofs/tla/going/Linger.tla), or, a visitor's, inside the runtime it visits for.
    kind: Kind,
}

/// What a schedule's task is, for the drop of its future: one test on the common kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Counted,
    Uncounted,
    /// Counted, and its hooks name the runtime it visits for ([`Visiting`]).
    Visitor,
}

impl<const BOUND: bool> Sched<BOUND> {
    /// What every constructor ends in; `home` is `Some` for `BOUND` only, as the two `counted`
    /// and `uncounted` give it.
    #[inline(always)]
    fn new(
        shard: Arc<Shared>,
        home: Option<Arc<Home>>,
        hooks: Option<Arc<super::tuning::TaskHooks>>,
        kind: Kind,
    ) -> Self {
        if kind != Kind::Uncounted {
            shard.load.fetch_add(1, Ordering::Relaxed);
        }
        Self::made(shard, home, hooks, kind)
    }

    /// [`new`](Self::new) without the count: for a task counted already.
    #[inline(always)]
    fn made(
        shard: Arc<Shared>,
        home: Option<Arc<Home>>,
        hooks: Option<Arc<super::tuning::TaskHooks>>,
        kind: Kind,
    ) -> Self {
        Self {
            shard: ManuallyDrop::new(shard),
            home: ManuallyDrop::new(home),
            hooks: ManuallyDrop::new(hooks),
            kind,
        }
    }

    /// The runtime a visitor's future is dropped inside: the one it visits for.
    #[cold]
    #[inline(never)]
    fn visited_runtime(&self) -> Option<context::RuntimeSet> {
        let visiting = self.hooks.as_ref().as_ref()?.visiting.as_deref()?;
        Some(context::set_runtime(&visiting.inner))
    }
}

impl Sched<true> {
    /// The schedule of a task bound to `home` on `shard`, counted in the
    /// shard's live tasks (and the home's) from now on.
    pub(crate) fn counted(
        shard: Arc<Shared>,
        home: Arc<Home>,
        hooks: Option<Arc<super::tuning::TaskHooks>>,
    ) -> Self {
        Self::new(shard, Some(home), hooks, Kind::Counted)
    }
}

impl Sched<false> {
    /// The schedule of a task of `shard` that is bound to no thread, counted
    /// in the shard's live tasks from now on: a visitor's if its `hooks` name
    /// the runtime it visits for.
    #[inline(always)]
    pub(crate) fn counted(
        shard: Arc<Shared>,
        hooks: Option<Arc<super::tuning::TaskHooks>>,
    ) -> Self {
        Self::count(&shard);
        Self::counted_already(shard, hooks)
    }

    /// Counts a task about to be made on `shard` in its live tasks: what
    /// [`counted`](Self::counted) does first, for a spawn that takes the task's memory next and
    /// builds the schedule in it ([`counted_already`](Self::counted_already)).
    #[inline(always)]
    pub(crate) fn count(shard: &Shared) {
        shard.load.fetch_add(1, Ordering::Relaxed);
    }

    /// The schedule [`counted`](Self::counted) makes, of a task [`count`](Self::count)ed
    /// already.
    #[inline(always)]
    pub(crate) fn counted_already(
        shard: Arc<Shared>,
        hooks: Option<Arc<super::tuning::TaskHooks>>,
    ) -> Self {
        let kind = match &hooks {
            Some(hooks) if hooks.visiting.is_some() => Kind::Visitor,
            _ => Kind::Counted,
        };
        Self::made(shard, None, hooks, kind)
    }

    /// The schedule of a task of the runtime's own on `shard`: left out of
    /// the shard's count, it keeps no worker from draining, and has no hooks.
    pub(crate) fn uncounted(shard: Arc<Shared>) -> Self {
        Self::new(shard, None, None, Kind::Uncounted)
    }
}

impl<const BOUND: bool> Drop for Sched<BOUND> {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: each field is dropped once, here, and never used again.
        // An unbound schedule is made without a home (`Sched::<false>::counted`), a bound one
        // with it (`Sched::<true>::counted`).
        unsafe {
            ManuallyDrop::drop(&mut self.shard);
            if BOUND {
                core::ptr::drop_in_place(self.home.as_mut().unwrap_unchecked());
            }
            ManuallyDrop::drop(&mut self.hooks);
        }
    }
}

crate::rt::task::concrete_raw_sched_ops!(UNBOUND_OPS, Sched<false>);
crate::rt::task::concrete_raw_sched_ops!(BOUND_OPS, Sched<true>);

// SAFETY: the remote path holds a waker of the task across the push, so
// `self` (in the task's memory) stays alive until it is done with it.
unsafe impl<const BOUND: bool> Schedule for Sched<BOUND> {
    const RAW_OPS: crate::rt::task::RawSchedOps = if BOUND { BOUND_OPS } else { UNBOUND_OPS };

    #[inline(always)]
    fn schedule(&self, runnable: Runnable, info: ScheduleInfo) {
        // Each way out is a call in tail position, and one off the shard is handed the task alone,
        // so a wake into the LIFO slot keeps no register but the task's.
        match context::unbracketed(context::local()) {
            Ok(Some(current)) if self.runs_on(current) => {
                current.push_local_from(runnable, info, context::in_task());
            }
            // SAFETY: `self` is the schedule of the runnable's task.
            Ok(_) => unsafe { Self::schedule_elsewhere(runnable) },
            // SAFETY: as above.
            Err(Bracketed) => unsafe { Self::schedule_bracketed(runnable, info) },
        }
    }

    #[inline(always)]
    fn pending(&self, links: &Links) {
        // SAFETY: this is the task's poll, which has posted nothing yet.
        if !BOUND && !unsafe { links.is_listed_in_poll() } {
            self.list(links);
        }
    }

    #[inline(always)]
    fn drop_future(&self, links: &Links, drop: impl FnOnce()) {
        if BOUND {
            // SAFETY: a bound task is listed from its spawn until its future is dropped, which
            // happens on its home's thread only.
            unsafe { links.unlink_home() };
            // SAFETY: as above, and a bound schedule is made with its home
            // (`Sched::<true>::counted`).
            unsafe { self.home.as_ref().unwrap_unchecked().task_ended() };
        } else if links.is_listed() {
            self.unlist(links);
        }
        self.dropped(drop);
    }

    #[cold]
    #[inline(never)]
    fn drop_future_off(&self, links: &Links, drop: impl FnOnce()) {
        if BOUND {
            self.drop_future(links, drop);
            return;
        }
        self.unlist_off(links);
        self.dropped(drop);
    }

    #[inline]
    fn before_poll(&self, id: super::task::Id) {
        if let Some(hooks) = &*self.hooks {
            before_poll_hooked(hooks, id);
        }
    }

    #[inline(always)]
    fn has_hooks(&self) -> bool {
        self.hooks.is_some()
    }

    #[inline]
    fn after_poll(&self, id: super::task::Id) -> Option<Panic> {
        match &*self.hooks {
            Some(hooks) => after_poll_hooked(hooks, id),
            None => None,
        }
    }

    #[inline]
    fn terminated(&self, id: super::task::Id) -> Option<Panic> {
        match &*self.hooks {
            Some(hooks) => super::tuning::call_task_caught(hooks.terminate.as_ref(), id),
            None => None,
        }
    }

    fn panicked(&self, _id: super::task::Id) {
        // In the middle of the task's change of state, nothing here may
        // unwind: not the shutdown, nor the drop of the last handle of the
        // runtime that may come with it.
        let shut = caught::catch(|| {
            let runtime = self
                .hooks
                .as_ref()
                .and_then(|hooks| hooks.shutdown.as_ref());
            if let Some(runtime) = runtime.and_then(std::sync::Weak::upgrade) {
                runtime.shut_down_on_panic();
            }
        });
        if let Some(panic) = shut {
            caught::lost(
                format_args!("the runtime's shutdown after a task's panic panicked"),
                panic,
            );
        }
    }
}

/// The hooks before a poll, out of line: a run inlines the check alone, once per task type, and
/// keeps the registers for its future. Not cold: a runtime that has hooks runs them every poll.
#[inline(never)]
fn before_poll_hooked(hooks: &super::tuning::TaskHooks, id: super::task::Id) {
    if let Some(visiting) = &hooks.visiting {
        visiting.enter();
    }
    super::tuning::call(hooks.before_poll.as_ref(), id);
}

/// The hooks after a poll, out of line as [`before_poll_hooked`].
#[inline(never)]
fn after_poll_hooked(hooks: &super::tuning::TaskHooks, id: super::task::Id) -> Option<Panic> {
    let panic = super::tuning::call_task_caught(hooks.after_poll.as_ref(), id);
    if let Some(visiting) = &hooks.visiting {
        visiting.leave();
    }
    panic
}

/// Queues `runnable`, of a task that is not bound to a thread, on its shard, whose `Shared` is at
/// `shard` (kept live by `runnable`'s schedule), if this thread runs it (the common case, a task
/// spawned on its own shard's thread): what [`Sched::schedule`] does then. Hands it back
/// otherwise.
#[inline(always)]
pub(crate) fn queue_here(shard: usize, runnable: Runnable, info: ScheduleInfo) -> Option<Runnable> {
    match context::unbracketed(context::local()) {
        Ok(current) => queue_on(current, shard, runnable, info),
        Err(Bracketed) => queue_here_bracketed(shard, runnable, info),
    }
}

/// [`queue_here`] from a task's code on a shard the monitor watches: the leaf push into an empty
/// LIFO slot (`context::push_lifo_marked`), else the full bracket. Its one call is the full
/// bracket's, in tail position, so the push saves only the registers that call's arguments keep.
#[cold]
#[inline(never)]
fn queue_here_bracketed(shard: usize, runnable: Runnable, info: ScheduleInfo) -> Option<Runnable> {
    match context::push_lifo_marked(runnable, info, |current| current.shared_addr() == shard) {
        Ok(()) => None,
        Err(runnable) => queue_here_held(shard, runnable, info),
    }
}

/// [`queue_here_bracketed`] for any push but the leaf's, in a full bracket.
#[cold]
#[inline(never)]
fn queue_here_held(shard: usize, runnable: Runnable, info: ScheduleInfo) -> Option<Runnable> {
    let held = context::bracketed();
    queue_on(held.shard(), shard, runnable, info)
}

/// [`queue_here`] on `current`, the shard this thread runs as a call into it finds it, for the
/// shard whose `Shared` is at `shard`.
#[inline(always)]
fn queue_on(
    current: Option<&super::shard::Shard>,
    shard: usize,
    runnable: Runnable,
    info: ScheduleInfo,
) -> Option<Runnable> {
    match current {
        Some(current) if current.shared_addr() == shard => {
            current.push_local_from(runnable, info, context::in_task());
            None
        }
        _ => Some(runnable),
    }
}

/// Whether `home` is that of this thread, which runs `current`, or `current`'s own.
#[inline(always)]
fn is_home_of(current: &super::shard::Shard, home: &Home) -> bool {
    context::is_home(home) || current.owns_home(home)
}

/// Queues `runnable`, of a task bound to `home`, on the shard this thread
/// runs if the thread is the home's (or runs the shard whose own home it
/// is): what [`Sched::schedule`] does then, for a task woken or spawned on
/// its home's thread. Hands it back otherwise.
#[inline(always)]
pub(crate) fn queue_home_here(
    home: &Home,
    runnable: Runnable,
    info: ScheduleInfo,
) -> Option<Runnable> {
    match context::unbracketed(context::local()) {
        Ok(current) => queue_home_on(current, home, runnable, info),
        Err(Bracketed) => queue_home_here_bracketed(home, runnable, info),
    }
}

/// [`queue_home_here`] from a task's code on a shard the monitor watches.
#[cold]
#[inline(never)]
fn queue_home_here_bracketed(
    home: &Home,
    runnable: Runnable,
    info: ScheduleInfo,
) -> Option<Runnable> {
    let held = context::bracketed();
    queue_home_on(held.shard(), home, runnable, info)
}

/// [`queue_home_here`] on `current`, the shard this thread runs as a call into it finds it.
#[inline(always)]
fn queue_home_on(
    current: Option<&super::shard::Shard>,
    home: &Home,
    runnable: Runnable,
    info: ScheduleInfo,
) -> Option<Runnable> {
    match current {
        Some(current) if is_home_of(current, home) => {
            current.push_local_from(runnable, info, context::in_task());
            None
        }
        _ => Some(runnable),
    }
}

impl<const BOUND: bool> Sched<BOUND> {
    /// Puts a task of the shard on its list, at its first poll that returned pending: itself
    /// where this thread still runs the shard (in a bracket, from a poll on a shard the monitor
    /// watches), else by a post to the shard's owner (proofs/tla/listowner/ListOwner.tla).
    #[cold]
    #[inline(never)]
    fn list(&self, links: &Links) {
        let held = context::current_held();
        match held.shard() {
            // SAFETY: this thread runs the shard, held in for the edit: the list's owner.
            current if self.owns(current) => unsafe { self.shard.tasks.push(links) },
            _ => {
                // SAFETY: the task is live: its run holds a reference.
                self.shard
                    .post_io(IoOp::List(unsafe { ListOp::list(links) }));
            }
        }
    }

    /// Whether this thread is the shard's list owner: it runs the shard (`current`, as a call
    /// into it finds it) or lets it go for good as its last holder.
    fn owns(&self, current: Option<&super::shard::Shard>) -> bool {
        current.is_some_and(|current| current.is(&self.shard))
            || context::letting_go_of(|gone| {
                gone.is_some_and(|gone| Arc::ptr_eq(gone, &self.shard))
            })
    }

    /// Takes a task of the shard off its list as its future is dropped: as [`list`](Self::list).
    #[cold]
    #[inline(never)]
    fn unlist(&self, links: &Links) {
        let held = context::current_held();
        match held.shard() {
            current if self.owns(current) => {
                if links.is_listed() {
                    // SAFETY: this thread runs the shard, held in for the edit: the list's owner.
                    unsafe { links.unlink() };
                }
            }
            // SAFETY: the task is live: its future is being dropped.
            _ => self
                .shard
                .post_io(IoOp::List(unsafe { ListOp::unlist(links) })),
        }
    }

    /// The unlisting of a task whose runnable is dropped on any thread: the list's owner does as
    /// [`unlist`](Self::unlist), any other posts it without looking at the task's links, which
    /// the owner may be changing; the owner unlinks the task only if it is listed.
    #[cold]
    #[inline(never)]
    fn unlist_off(&self, links: &Links) {
        let owner = {
            let held = context::current_held();
            let owner = self.owns(held.shard());
            if owner && links.is_listed() {
                // SAFETY: this thread runs the shard, held in for the edit: the list's owner.
                unsafe { links.unlink() };
            }
            owner
        };
        if !owner {
            // SAFETY: the task is live: its runnable is being dropped.
            self.shard
                .post_io(IoOp::List(unsafe { ListOp::unlist(links) }));
        }
    }

    /// Drops the future and counts the task out.
    #[inline(always)]
    fn dropped(&self, drop: impl FnOnce()) {
        {
            // Woken after its shard stopped, a task is dropped on its
            // waker's thread: what its drop hands on (a dropped handle's
            // bytes) still goes to its runtime (proofs/tla/going/Linger.tla).
            // A visitor's goes to the runtime it visits for.
            let _runtime = match self.kind {
                Kind::Counted => self.shard.enter_runtime(),
                Kind::Visitor => self.visited_runtime(),
                Kind::Uncounted => return drop(),
            };
            drop();
        }
        if self.shard.load.fetch_sub(1, Ordering::Release) == 1 {
            self.shard.last_task_done();
        }
    }

    /// Whether a task woken on this thread, which runs `current`, is queued there: an unbound
    /// one's shard is `current`, and a bound one's home is this thread's or `current`'s own.
    /// `BOUND` decides first, so a wake of either kind carries one push: an unbound task's reads
    /// no home, and a bound one's always has its own.
    #[inline(always)]
    fn runs_on(&self, current: &super::shard::Shard) -> bool {
        if BOUND {
            // SAFETY: a bound schedule is made with its home (`Sched::<true>::counted`).
            let home = unsafe { self.home.as_ref().unwrap_unchecked() };
            is_home_of(current, home)
        } else {
            current.shared_addr() == Arc::as_ptr(&self.shard) as usize
        }
    }

    /// [`Schedule::schedule`] from a task's code on a shard the monitor watches.
    ///
    /// # Safety
    ///
    /// The schedule of `runnable`'s task is a `Self`.
    #[cold]
    #[inline(never)]
    unsafe fn schedule_bracketed(runnable: Runnable, info: ScheduleInfo) {
        // SAFETY: the caller's contract; the runnable keeps the task until it is queued, and
        // nothing of the schedule is read after.
        let this = unsafe { RawSched::<Self>::schedule_of(&runnable) };
        let left = if BOUND {
            // SAFETY: as in `runs_on`.
            let home = unsafe { this.home.as_ref().unwrap_unchecked() };
            queue_home_here_bracketed(home, runnable, info)
        } else {
            queue_here_bracketed(Arc::as_ptr(&this.shard) as usize, runnable, info)
        };
        if let Some(runnable) = left {
            // SAFETY: the caller's contract.
            unsafe { Self::schedule_elsewhere(runnable) };
        }
    }

    /// [`Schedule::schedule`] for a task woken anywhere but on its own
    /// shard's thread, or its home's for a bound one.
    ///
    /// # Safety
    ///
    /// The schedule of `runnable`'s task is a `Self`.
    #[inline(never)]
    unsafe fn schedule_elsewhere(runnable: Runnable) {
        // Once pushed, the shard may run the task to its end and free it,
        // this schedule with it: the waker keeps it until the push and the
        // wake are done.
        let keep = runnable.waker();
        // SAFETY: the caller's contract; the waker keeps the task meanwhile.
        let this = unsafe { RawSched::<Self>::schedule_of(&runnable) };
        match &*this.home {
            Some(home) if BOUND => home.push(runnable),
            _ => this.shard.push_remote(runnable),
        }
        drop(keep);
    }
}

/// The runtime of a visitor: a task that a runtime with no worker spawned onto a shard whose
/// loop serves another runtime. It is current for each poll of the task, what the poll found
/// put back after it, and for the drop of the task's future (`proofs/tla/nested/Nested.tla`,
/// `TaskSeesOwn`). Its sleeps wait in the wheels in place, the loop's (`W_visitor_wheels`).
pub(crate) struct Visiting {
    inner: Arc<super::runtime::Inner>,
    /// What the poll running now found current (`Arc::into_raw`, 0 for none), or `OUT` between
    /// polls: one poll of a task runs at a time.
    found: core::sync::atomic::AtomicUsize,
    /// The poll running now marked the thread's own shard with what it found (`mark_own`).
    marked: core::sync::atomic::AtomicBool,
}

/// [`Visiting::found`] between polls.
const OUT: usize = usize::MAX;

impl Visiting {
    pub(crate) fn new(inner: Arc<super::runtime::Inner>) -> Self {
        Self {
            inner,
            found: core::sync::atomic::AtomicUsize::new(OUT),
            marked: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Makes the visited runtime current for a poll; on a thread's own shard, what it found,
    /// the loop's, is marked as the one the shard serves.
    fn enter(&self) {
        if let Some(found) = context::swap_runtime(&self.inner) {
            let marked = found.as_ref().is_some_and(context::mark_own);
            self.marked
                .store(marked, core::sync::atomic::Ordering::Relaxed);
            let raw = found.map_or(0, |found| Arc::into_raw(found) as usize);
            self.found.store(raw, core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Puts back what the poll found current, and takes back its mark.
    fn leave(&self) {
        if self
            .marked
            .swap(false, core::sync::atomic::Ordering::Relaxed)
        {
            context::unmark_own();
        }
        let raw = self.found.swap(OUT, core::sync::atomic::Ordering::Relaxed);
        if raw != OUT {
            context::put_runtime(Self::taken(raw));
        }
    }

    /// The runtime `enter` kept as `raw`.
    fn taken(raw: usize) -> Option<Arc<super::runtime::Inner>> {
        // SAFETY: a nonzero `raw` came from `Arc::into_raw` in `enter`, taken back once.
        (raw != 0).then(|| unsafe { Arc::from_raw(raw as *const super::runtime::Inner) })
    }
}

impl Drop for Visiting {
    fn drop(&mut self) {
        let raw = *self.found.get_mut();
        if raw != OUT {
            drop(Self::taken(raw));
        }
    }
}
