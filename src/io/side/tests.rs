//! The contended set: more tasks than slots, and a slot being taken.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Wake, Waker};

use super::{After, Side, Unwound, WAITING, WakerSet};

struct Count(AtomicUsize);

impl Wake for Count {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counted() -> (Arc<Count>, Waker) {
    let count = Arc::new(Count(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    (count, waker)
}

/// Six tasks in a set of four: each is woken by the take, or at once when
/// a later one displaced it from the shared slot; none is left unwoken.
#[test]
fn every_task_is_woken_even_past_the_slots() {
    let set = WakerSet::<4>::new();
    let tasks: Vec<_> = (0..6).map(|_| counted()).collect();
    for (_, waker) in &tasks {
        assert!(set.register(waker));
    }
    let mut after = After::default();
    set.take_all(&mut after);
    after.run();
    for (i, (count, _)) in tasks.iter().enumerate() {
        assert!(
            count.0.load(Ordering::SeqCst) >= 1,
            "task {i} was never woken"
        );
    }
}

/// A task that registers again keeps one slot: a take wakes it once.
#[test]
#[cfg_attr(miri, ignore = "under Miri `will_wake` misses a waker's clone")]
fn a_task_registering_again_keeps_its_slot() {
    let set = WakerSet::<4>::new();
    let (count, waker) = counted();
    for _ in 0..10 {
        assert!(set.register(&waker));
    }
    let mut after = After::default();
    set.take_all(&mut after);
    after.run();
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    // The slots are free again: another take wakes nobody.
    let mut after = After::default();
    set.take_all(&mut after);
    after.run();
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
}

/// A side with one waker in its contended set and `WAITING` raised, so a
/// guard's drop wakes it.
fn contended_side() -> (Arc<Count>, Side<()>) {
    let side = Side::new(());
    let (count, waker) = counted();
    assert!(side.contended().register(&waker));
    side.state.fetch_or(WAITING, Ordering::SeqCst);
    (count, side)
}

/// A guard dropped while not unwinding wakes the contended polls at once.
#[test]
fn a_guard_dropped_normally_wakes_at_once() {
    let (count, side) = contended_side();
    drop(side.try_hold().expect("the side is free"));
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
}

/// A guard dropped by unwinding parks its wakes; the guard declared before
/// the view runs them once the view is gone, and not before.
#[test]
fn a_guard_dropped_by_unwinding_parks_its_wakes_for_the_draining_guard() {
    use std::cell::Cell;

    /// Records the wake count when it drops: the view's place.
    struct View<'a>(&'a Count, &'a Cell<Option<usize>>);
    impl Drop for View<'_> {
        fn drop(&mut self) {
            self.1.set(Some(self.0.0.load(Ordering::SeqCst)));
        }
    }

    let (count, side) = contended_side();
    let at_view_drop = Cell::new(None);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _unwound = Unwound::enter();
        let _view = View(&count, &at_view_drop);
        let _held = side.try_hold().expect("the side is free");
        panic!("a panic under the guard");
    }));
    assert!(unwound.is_err());
    assert_eq!(at_view_drop.get(), Some(0), "woken while the view was live");
    assert_eq!(
        count.0.load(Ordering::SeqCst),
        1,
        "the draining guard ran the wake"
    );
}

/// A panic under a guard outside a live view parks nothing: the wake runs
/// during unwinding, as before.
#[test]
fn unwinding_outside_a_view_wakes_at_once() {
    let (count, side) = contended_side();
    let at_catch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = side.try_hold().expect("the side is free");
        panic!("a panic under the guard, no view");
    }));
    assert!(at_catch.is_err());
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    super::run_unwound();
    assert_eq!(count.0.load(Ordering::SeqCst), 1, "nothing was parked");
}

/// A side's state that records the work its holders did for others.
#[derive(Default)]
struct Done {
    deferred: u8,
}

struct Records;

impl super::Hooks<Done> for Records {
    fn serve(&self, _: &mut Done, _: &mut After) {}

    fn deferred(&self, st: &mut Done, bits: u8, _: &mut After) {
        st.deferred |= bits;
    }
}

/// Work another thread left for a holder whose step panicked (a user's waker clone under the
/// guard) stays in the word, and the next holder does it (proofs/tla/side/Side.tla, the
/// `unwind_clears` mutation).
#[test]
fn work_left_for_a_holder_that_panics_is_done_by_the_next() {
    let mut side = Side::new(Done::default());
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut after = After::default();
        let _: core::task::Poll<()> = side.poll(&mut after, Waker::noop(), &Records, |_, _| {
            // While the step holds the side, another call leaves work for its holder.
            let mut other = After::default();
            side.defer(0b100, &mut other, &Records);
            panic!("a waker's clone panicked under the guard");
        });
    }));
    assert!(unwound.is_err());
    let mut after = After::default();
    let polled = side.poll(&mut after, Waker::noop(), &Records, |_, _| {
        core::task::Poll::Ready(())
    });
    after.run();
    assert!(polled.is_ready(), "the side was left held");
    assert_eq!(
        side.get_mut().deferred,
        0b100,
        "the work left for the holder that panicked was lost"
    );
}

/// A hold of a free side (`Side::with_free`) does the work others left as it ran, and does not
/// run on a side that is held or has a flag in its word, which it leaves as it was.
#[test]
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn a_free_side_s_hold_does_the_work_left_and_passes_a_held_side_over() {
    let mut side = Side::new(Done::default());
    // SAFETY: `Side::new` makes a side held through its word alone, here and below.
    let ran = unsafe {
        side.with_free(&Records, |_| {
            assert!(side.with_free(&Records, |_| ()).is_none(), "held twice");
            let mut other = After::default();
            side.defer(0b100, &mut other, &Records);
        })
    };
    assert!(ran.is_some());
    assert_eq!(side.words(), (0, 0), "the side was left held");
    assert_eq!(side.get_mut().deferred, 0b100, "the work left was lost");
    side.state.fetch_or(WAITING, Ordering::SeqCst);
    // SAFETY: as above.
    assert!(unsafe { side.with_free(&Records, |_| ()) }.is_none());
    assert_eq!(side.words(), (WAITING, 0));
}
