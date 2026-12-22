//! The unbounded channel's queue (and a bounded one's past the ring's size):
//! leaves of cells found through a radix directory, wait-free for the senders
//! and the receiver both, with kovan reclaiming what the receiver passed.
//!
//! Position `p` is cell `p % CELLS` of leaf `p / CELLS`. The leaves hang under
//! a tree of inner nodes of `FAN` children each; the root's level says how
//! many leaves it spans (`FAN.pow(level)`). A send claims its position with one
//! fetch-add, grows the root by a level while the position lies past it (a new
//! root whose first child is the old one, swapped in once), then descends one
//! level at a time to its leaf, making a missing node with one
//! compare-and-swap: a swap it loses was won by another send, whose node it
//! takes. So a send takes at most `MAX_LEVEL` growths and `MAX_LEVEL` levels,
//! whatever other threads do. It writes its value and marks the cell ready.
//!
//! The receiver reads its cell's ready mark and nothing else another thread
//! writes. When that cell is not ready and the next one is (a send stopped
//! between its claim and its write, another past it done), it takes the
//! first ready value past it, within `WINDOW` positions, so a stalled send
//! holds back no one else's value unless the position right after it is
//! stalled too: having read that one ready, it looks at the positions it
//! passed once more and takes the earliest that is ready now. (Looking at the
//! next cell, and only then at the tail's word, keeps a queue run down to its
//! head from reading the word every send writes.) One sender's
//! later value is claimed only after its earlier one is written, so a sender's
//! values still come out in its order. A value taken past the head is marked
//! in the receiver's own window, and the head moves past marks as it moves.
//! Done with a leaf (the head past it), the receiver finds the next one the
//! same way (without making anything: a leaf no send made yet means nothing
//! is there), then retires the leaf it leaves and every inner node whose span
//! ended with it. A leaf holding a stalled position is never left before it.
//! No send ever descends into a span the receiver finished: its own position
//! is in no such span, and a root that span is no longer the root. So every
//! node a send loads was reachable when it loaded it, which is what kovan's
//! guard protects (`kovan::Atomic::load`). A retired node holds no value and
//! is freed through a type-erased header that knows only its layout, so the
//! queue needs no `T: 'static`.
//!
//! The ready mark's store and the receiver's loads are sequentially
//! consistent: this queue's half of the channel's wake handshake (see `chan`).
//! proofs/tla/radix checks these steps, the root's growth and the
//! reclamation.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ptr;

use kovan::{
    Atomic, CachePadded, Guard, Reclaimable, RetiredNode, Shared as Ptr, alloc_node_uninit,
    free_node, pin, retire_reclaimable,
};

use super::{Popped, Stash};
use crate::sync::internal::{AtomicBool, AtomicU64, Ordering};

/// Cells per leaf.
pub(super) const CELLS: u64 = 32;
/// Children per inner node, as bits of a leaf's number.
const FAN_BITS: u32 = 6;
const FAN: usize = 1 << FAN_BITS;
/// The highest level a root reaches: `FAN.pow(MAX_LEVEL)` leaves span every
/// 64-bit position.
const MAX_LEVEL: u32 = 10;
/// How far past its head the receiver looks for a ready value: the bits of
/// its window of values taken ahead.
const WINDOW: u64 = 64;

/// The cached leaf number while a put-back value waits: no leaf has it (a
/// position is below 2^64 and a leaf holds 32 of them), so the next pop
/// leaves the cached path and finds the stash.
const DIVERTED: u64 = u64::MAX;

/// Leaves spanned by a node of `level`.
const fn span(level: u32) -> u64 {
    if level >= MAX_LEVEL {
        u64::MAX
    } else {
        1 << (FAN_BITS * level)
    }
}

/// Where the receiver's head stands.
enum Reached<'a, T> {
    /// The head's cell.
    Cell(&'a Cell<T>),
    /// The put-back value.
    Stashed(T),
    /// The next leaf is not made yet.
    Missing,
}

#[repr(C)]
struct Cell<T> {
    /// The value is written: stored once by its send.
    ready: AtomicBool,
    value: UnsafeCell<MaybeUninit<T>>,
}

/// The type-erased head of every node, the one kovan retires: kovan's
/// [`RetiredNode`] and the function, made for the node's type, that frees
/// its memory and touches nothing else (see the module).
#[repr(C)]
struct Header {
    retired: RetiredNode,
    free: unsafe fn(*mut Header),
}

// SAFETY: `RetiredNode` is the first field of the `#[repr(C)]` `Header`, and
// `Header` the first of `Leaf<T>` and `Inner`, both `#[repr(C)]`, so a node's
// address is its retired node's. `dealloc` only frees memory and cannot panic.
unsafe impl Reclaimable for Header {
    fn retired_node(&self) -> &RetiredNode {
        &self.retired
    }

    fn retired_node_mut(&mut self) -> &mut RetiredNode {
        &mut self.retired
    }

    unsafe fn dealloc(node: *mut Self) {
        // SAFETY: kovan calls this once, when no thread can reach the node;
        // `free` was set for its type when it was made.
        unsafe { ((*node).free)(node) }
    }
}

#[repr(C)]
struct Leaf<T> {
    header: Header,
    cells: [Cell<T>; CELLS as usize],
}

#[repr(C)]
struct Inner {
    header: Header,
    /// 1: the children are leaves; above, inner nodes of the level below.
    level: u32,
    children: [Atomic<Header>; FAN],
}

/// Frees a leaf of `T`s without touching any `T`.
///
/// # Safety
///
/// `header` heads a `Leaf<T>` from [`Leaf::alloc`] that no thread can reach
/// any more and whose cells hold no value.
unsafe fn free_leaf<T>(header: *mut Header) {
    // SAFETY: the caller's contract; the values sit in `MaybeUninit`s, so the
    // leaf has no drop glue of its own, and `free_node` drops nothing.
    unsafe { free_node(header.cast::<Leaf<T>>()) }
}

/// Frees an inner node, its children left alone.
///
/// # Safety
///
/// `header` heads an `Inner` from [`Inner::alloc`] that no thread can reach.
unsafe fn free_inner(header: *mut Header) {
    // SAFETY: the caller's contract; the children are pointers, not owned.
    unsafe { free_node(header.cast::<Inner>()) }
}

impl<T> Leaf<T> {
    fn alloc() -> *mut Header {
        let p = alloc_node_uninit::<Self>().cast::<Self>();
        // SAFETY: a fresh allocation; every field but the values is written,
        // and a value is a `MaybeUninit`, valid uninitialised.
        unsafe {
            (&raw mut (*p).header).write(Header {
                retired: RetiredNode::new(),
                free: free_leaf::<T>,
            });
            let cells = (&raw mut (*p).cells).cast::<Cell<T>>();
            for i in 0..CELLS as usize {
                (&raw mut (*cells.add(i)).ready).write(AtomicBool::new(false));
            }
        }
        p.cast()
    }
}

impl Inner {
    fn alloc(level: u32) -> *mut Header {
        let p = alloc_node_uninit::<Self>().cast::<Self>();
        // SAFETY: a fresh allocation, every field written.
        unsafe {
            (&raw mut (*p).header).write(Header {
                retired: RetiredNode::new(),
                free: free_inner,
            });
            (&raw mut (*p).level).write(level);
            let children = (&raw mut (*p).children).cast::<Atomic<Header>>();
            for i in 0..FAN {
                children.add(i).write(Atomic::null());
            }
        }
        p.cast()
    }
}

/// The receiver's end.
struct Head<T> {
    /// The lowest position not taken: written by the receiver only, read by
    /// [`Radix::len`].
    pos: AtomicU64,
    /// The leaf of that position (stored as its `Header` prefix) and its
    /// number; the receiver's alone.
    leaf: UnsafeCell<(*mut Header, u64)>,
    /// The values taken past the head: bit `k` for position `pos + k` (bit 0
    /// is never set); the receiver's alone, read by [`Radix::len`] as a count.
    ahead: AtomicU64,
    /// The value the receiver put back, taken by the next pop.
    stash: Stash<T>,
    /// The leaf number the cache held while it is [`DIVERTED`]; the
    /// receiver's alone.
    saved: UnsafeCell<u64>,
}

/// The queue.
pub(in crate::sync::mpsc) struct Radix<T> {
    /// The next position a send claims.
    tail: CachePadded<AtomicU64>,
    /// The root: an inner node, replaced only by a higher one.
    root: CachePadded<Atomic<Header>>,
    head: CachePadded<Head<T>>,
    /// The queue owns the values in its cells.
    _values: PhantomData<T>,
}

// SAFETY: values move between threads through the queue, which is all
// `T: Send` allows; the receiver's end is reached by one thread at a time
// (`try_pop`'s contract), and every shared word is an atomic.
unsafe impl<T: Send> Send for Radix<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for Radix<T> {}

/// Initializes the root inner node and first leaf for a queue starting at
/// `start`, without monomorphizing tree setup per `T`.
#[inline(never)]
fn init_tree(start: u64, make_leaf: fn() -> *mut Header) -> (*mut Header, *mut Header) {
    let level = (1..MAX_LEVEL)
        .find(|&level| start / CELLS < span(level))
        .unwrap_or(MAX_LEVEL);
    let root_raw = Inner::alloc(level);
    let root = Atomic::new(root_raw);
    let guard = pin();
    let first = leaf_header(&root, start / CELLS, Some(make_leaf), &guard).cast_mut();
    // SAFETY: nobody else reaches `root`; extract its raw pointer without
    // retiring it.
    let root_ptr = unsafe { root.load_unprotected(Ordering::Relaxed, &guard) }.as_raw();
    drop(guard);
    (root_ptr, first)
}

/// The leaf of number `n` as its `Header` prefix, made via `make_leaf` where
/// missing when `Some`, else `null` when a node on its path is not there yet.
fn leaf_header(
    root: &Atomic<Header>,
    n: u64,
    make_leaf: Option<fn() -> *mut Header>,
    guard: &Guard,
) -> *const Header {
    let Some(mut node) = root_for(root, n, make_leaf.is_some(), guard) else {
        return ptr::null();
    };
    loop {
        // SAFETY: an inner node loaded while reachable (the root, or a
        // child on the path of a leaf the receiver has not passed).
        let inner = unsafe { &*node.cast::<Inner>() };
        let level = inner.level;
        let index = ((n >> (FAN_BITS * (level - 1))) as usize) & (FAN - 1);
        let child = child_node(&inner.children[index], level - 1, make_leaf, guard);
        if child.is_null() || level == 1 {
            return child;
        }
        node = child;
    }
}

/// The root, grown (if `make`) until it spans leaf `n`; `None` when it
/// does not and `make` is false.
fn root_for(root: &Atomic<Header>, n: u64, make: bool, guard: &Guard) -> Option<*const Header> {
    loop {
        let cur = root.load(Ordering::SeqCst, guard);
        // SAFETY: the root is never retired while it is the root, and the
        // guard keeps one it loaded as the root.
        let level = unsafe { (*cur.as_raw().cast::<Inner>()).level };
        if n < span(level) {
            return Some(cur.as_raw());
        }
        if !make {
            return None;
        }
        grow_root(root, cur, level, guard);
    }
}

/// Swaps in a root one level above `cur`, of `level`, unless another
/// send grew it first. Rare, so out of line.
#[cold]
#[inline(never)]
fn grow_root(root: &Atomic<Header>, cur: Ptr<'_, Header>, level: u32, guard: &Guard) {
    let higher = Inner::alloc(level + 1);
    // SAFETY: unpublished; its first child is the root it would replace,
    // which spans leaves 0 to `span(level)`.
    unsafe { (*higher.cast::<Inner>()).children[0].store(cur, Ordering::Relaxed) };
    // SAFETY: a fresh node, swapped in once.
    let higher_ptr = unsafe { Ptr::from_raw(higher) };
    if root
        .compare_exchange(cur, higher_ptr, Ordering::SeqCst, Ordering::SeqCst, guard)
        .is_err()
    {
        // Another send grew it: this one was never seen.
        // SAFETY: unpublished; its child is not its own.
        unsafe { free_inner(higher) };
    }
}

/// The child in `slot`, a node of `level` (0: a leaf), made if missing
/// and `make_leaf` is `Some`; null if missing and `None`.
fn child_node(
    slot: &Atomic<Header>,
    level: u32,
    make_leaf: Option<fn() -> *mut Header>,
    guard: &Guard,
) -> *const Header {
    let found = slot.load(Ordering::SeqCst, guard);
    if !found.is_null() {
        return found.as_raw();
    }
    let Some(make_leaf) = make_leaf else {
        return ptr::null();
    };
    make_child_node(slot, level, make_leaf, guard)
}

/// The missing child in `slot`, a node of `level`, made now (or the one
/// another send made first): once per node, so out of line.
#[cold]
#[inline(never)]
fn make_child_node(
    slot: &Atomic<Header>,
    level: u32,
    make_leaf: fn() -> *mut Header,
    guard: &Guard,
) -> *const Header {
    let fresh = if level == 0 {
        make_leaf()
    } else {
        Inner::alloc(level)
    };
    // SAFETY: a fresh node, and the null pointer the swap expects.
    let (fresh_ptr, none) = unsafe { (Ptr::from_raw(fresh), Ptr::from_raw(ptr::null_mut())) };
    if slot
        .compare_exchange(none, fresh_ptr, Ordering::SeqCst, Ordering::SeqCst, guard)
        .is_err()
    {
        // SAFETY: unpublished, and empty.
        unsafe { ((*fresh).free)(fresh) };
    }
    // Loaded, not taken from the swap, so the guard protects it.
    slot.load(Ordering::SeqCst, guard).as_raw()
}

/// Moves the head's leaf on from leaf `number` to the head's, retiring
/// the leaves it leaves; `None` while the next leaf is not made yet.
///
/// # Safety
///
/// The caller is the receiver.
#[inline(never)]
unsafe fn move_head_leaf_erased(
    root: &Atomic<Header>,
    cache: &UnsafeCell<(*mut Header, u64)>,
    head: u64,
    mut number: u64,
) -> Option<*mut Header> {
    let guard = pin();
    let mut leaf = ptr::null_mut();
    while head / CELLS != number {
        let next = leaf_header(root, number + 1, None, &guard);
        if next.is_null() {
            return None;
        }
        // SAFETY: the head is past every position of leaf `number`, each
        // taken, and leaf `number + 1` exists.
        unsafe { leave_leaf(root, number, &guard) };
        (leaf, number) = (next.cast_mut(), number + 1);
        // SAFETY: the caller's contract.
        unsafe { *cache.get() = (leaf, number) };
    }
    Some(leaf)
}

/// The receiver is done with leaf `number`: retires that leaf and every
/// inner node whose span ends with it.
///
/// # Safety
///
/// The caller is the receiver, every value of leaf `number` is taken, and
/// leaf `number + 1` exists.
unsafe fn leave_leaf(root: &Atomic<Header>, number: u64, guard: &Guard) {
    let mut node = root.load(Ordering::SeqCst, guard).as_raw();
    let mut ended: [*mut Header; MAX_LEVEL as usize + 1] =
        [ptr::null_mut(); MAX_LEVEL as usize + 1];
    let mut count = 0;
    loop {
        // SAFETY: on the path of a leaf not retired yet: linked, and
        // retired by this end alone.
        let inner = unsafe { &*node.cast::<Inner>() };
        let level = inner.level;
        let index = ((number >> (FAN_BITS * (level - 1))) as usize) & (FAN - 1);
        // SAFETY: as above; this end alone retires these nodes.
        let child =
            unsafe { inner.children[index].load_unprotected(Ordering::Acquire, guard) }.as_raw();
        if level == 1 {
            ended[count] = child;
            count += 1;
            break;
        }
        // The child of `level - 1` ends with this leaf when the leaf is the
        // last of its span.
        if (number + 1).is_multiple_of(span(level - 1)) {
            ended[count] = child;
            count += 1;
        }
        node = child;
    }
    for &node in &ended[..count] {
        // SAFETY: every value under it is taken and every send into it
        // returned; no send descends into its span from now on. Retired
        // once: a span ends once.
        unsafe { retire_reclaimable(node) };
    }
}

/// Updates the receiver's `pos` and `ahead` after taking position `pos`.
///
/// # Safety
///
/// The caller is the receiver.
unsafe fn taken_pos(head_pos: &AtomicU64, head_ahead: &AtomicU64, head: u64, pos: u64) {
    let mut ahead = head_ahead.load(Ordering::Relaxed);
    if pos != head {
        head_ahead.store(ahead | (1 << (pos - head)), Ordering::Relaxed);
        return;
    }
    let mut next = head + 1;
    ahead >>= 1;
    while ahead & 1 != 0 {
        next += 1;
        ahead >>= 1;
    }
    head_ahead.store(ahead, Ordering::Relaxed);
    head_pos.store(next, Ordering::Relaxed);
}

/// Non-generic core of [`Radix::take_past`]: inspects `Cell<T>::ready` at
/// offset 0 of each `#[repr(C)] Cell<T>` without monomorphizing per `T`,
/// calls `read_cell` to move the value into `out` while `guard` is pinned,
/// and updates `head_pos`/`head_ahead`.
///
/// # Safety
///
/// The caller is the receiver; `cells_offset` and `cell_stride` match
/// `Leaf<T>` and `#[repr(C)] Cell<T>`; `read_cell` reads a ready `Cell<T>`
/// into `out`.
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "type-erased radix search takes fields and layout directly to avoid monomorphizing per T"
)]
unsafe fn take_past_erased(
    tail: &AtomicU64,
    root: &Atomic<Header>,
    head_pos: &AtomicU64,
    head_ahead: &AtomicU64,
    head_leaf: (*mut Header, u64),
    head: u64,
    cells_offset: usize,
    cell_stride: usize,
    read_cell: unsafe fn(*const u8, *mut ()),
    out: *mut (),
) -> bool {
    let cell_at = |leaf: *const Header, pos: u64| -> *const u8 {
        let idx = (pos % CELLS) as usize;
        // SAFETY: `leaf` is a live `Leaf<T>` with `cells` at `cells_offset`
        // and `idx < CELLS`.
        unsafe { leaf.cast::<u8>().add(cells_offset + idx * cell_stride) }
    };
    let is_ready = |cell: *const u8| -> bool {
        // SAFETY: `ready: AtomicBool` is at offset 0 of `#[repr(C)] Cell<T>`.
        unsafe { (*cell.cast::<AtomicBool>()).load(Ordering::SeqCst) }
    };

    let ahead = head_ahead.load(Ordering::Relaxed);
    if ahead & 0b10 == 0 {
        let next = head + 1;
        let next_leaf = if next / CELLS == head_leaf.1 {
            head_leaf.0.cast_const()
        } else {
            leaf_header(root, next / CELLS, None, &pin())
        };
        if next_leaf.is_null() || !is_ready(cell_at(next_leaf, next)) {
            return false;
        }
    }
    // SeqCst: in the wake handshake, as the cells' marks (see `push`).
    let tail = tail.load(Ordering::SeqCst);
    if tail <= head + 1 {
        return false;
    }
    let guard = pin();
    let ready = |pos: u64| -> Option<*const u8> {
        let leaf = leaf_header(root, pos / CELLS, None, &guard);
        if leaf.is_null() {
            return None;
        }
        let cell = cell_at(leaf, pos);
        is_ready(cell).then_some(cell)
    };
    let end = tail.min(head + WINDOW);
    let Some(found) =
        (head + 1..end).find(|&pos| ahead & (1 << (pos - head)) == 0 && ready(pos).is_some())
    else {
        return false;
    };
    // Read ready, it makes visible every value its sender wrote before:
    // one that came ready before it in claim order comes out first.
    let pos = (head..found)
        .find(|&pos| (pos == head || ahead & (1 << (pos - head)) == 0) && ready(pos).is_some())
        .unwrap_or(found);
    let Some(cell) = ready(pos) else {
        return false;
    };
    // SAFETY: ready, and not taken: marked below, so moved out once.
    unsafe { read_cell(cell, out) };
    drop(guard);
    // SAFETY: the caller's contract.
    unsafe { taken_pos(head_pos, head_ahead, head, pos) };
    true
}

impl<T> Radix<T> {
    pub(in crate::sync::mpsc) fn new() -> Self {
        Self::starting_at(0)
    }

    /// A queue whose first position is `start` (tests reach the root's
    /// growth this way without sending billions of values). Its root is made
    /// at the level that spans `start`: grown there from level 1, the first
    /// roots would hang on, spanning only leaves before `start`, which no
    /// receiver passes and so none retires.
    pub(super) fn starting_at(start: u64) -> Self {
        let (root, first) = init_tree(start, Leaf::<T>::alloc);
        Self {
            tail: CachePadded::new(AtomicU64::new(start)),
            root: CachePadded::new(Atomic::new(root)),
            head: CachePadded::new(Head {
                pos: AtomicU64::new(start),
                leaf: UnsafeCell::new((first, start / CELLS)),
                ahead: AtomicU64::new(0),
                stash: Stash::new(),
                saved: UnsafeCell::new(0),
            }),
            _values: PhantomData,
        }
    }

    /// Appends `value`. Wait-free: see the module.
    #[inline]
    pub(in crate::sync::mpsc) fn push(&self, value: T) {
        let guard = pin();
        // SeqCst: the receiver reads the tail in its look past a stalled cell,
        // part of the wake handshake as the cell's mark is.
        let pos = self.tail.fetch_add(1, Ordering::SeqCst);
        self.write(pos, value, &guard);
    }

    /// Writes `value` into position `pos`, which this send claimed.
    fn write(&self, pos: u64, value: T, guard: &Guard) {
        let leaf =
            leaf_header(&self.root, pos / CELLS, Some(Leaf::<T>::alloc), guard).cast::<Leaf<T>>();
        // SAFETY: `leaf` was made or found on this position's path, which the
        // receiver has not passed (this position is not written yet), so it
        // was reachable when loaded and the guard keeps it.
        let cell = unsafe { &(*leaf).cells[(pos % CELLS) as usize] };
        // SAFETY: the position is this send's alone, and the receiver reads
        // the value only after it reads the mark stored below.
        unsafe { cell.value.get().write(MaybeUninit::new(value)) };
        // SeqCst: the first half of the channel's wake handshake.
        cell.ready.store(true, Ordering::SeqCst);
    }

    /// Takes the oldest value ready, without waiting: the put-back value
    /// first, then [`Popped::Nothing`] when there is none. A position still
    /// being written is passed over for the first ready one behind it (see
    /// the module).
    ///
    /// # Safety
    ///
    /// The caller is the queue's one receiver: no two calls of this function
    /// on one queue run at once.
    #[inline]
    pub(in crate::sync::mpsc) unsafe fn try_pop(&self) -> Popped<T> {
        let head = self.head.pos.load(Ordering::Relaxed);
        // SAFETY: the caller's contract.
        match unsafe { self.head_cell(head) } {
            Reached::Stashed(value) => return Popped::Stashed(value),
            Reached::Cell(cell) => {
                // SeqCst: the receiver's look in the channel's wake handshake.
                if cell.ready.load(Ordering::SeqCst) {
                    // SAFETY: ready: its send wrote the value first; the head
                    // moves past it below, so it is moved out once.
                    let value = unsafe { cell.value.get().read().assume_init() };
                    // SAFETY: the caller's contract.
                    unsafe { taken_pos(&self.head.pos, &self.head.ahead, head, head) };
                    return Popped::Value(value);
                }
            }
            Reached::Missing => {}
        }
        // SAFETY: the caller's contract.
        unsafe { self.take_past(head) }.map_or(Popped::Nothing, Popped::Value)
    }

    /// Keeps `value`, which [`try_pop`](Self::try_pop) answered, for the next
    /// pop: the head's leaf cache is diverted, so that pop leaves the cached
    /// path and answers the stash.
    ///
    /// # Safety
    ///
    /// As for [`try_pop`](Self::try_pop).
    pub(in crate::sync::mpsc) unsafe fn put_back(&self, value: T) {
        // SAFETY: the caller's contract.
        unsafe { self.head.stash.put(value) };
        // SAFETY: as above: the cache is the receiver's.
        unsafe {
            let cache = &mut *self.head.leaf.get();
            *self.head.saved.get() = cache.1;
            cache.1 = DIVERTED;
        }
    }

    /// The head's cell, the head's leaf moved on (and the leaves it left
    /// retired) while the head is past it; the put-back value when the cache
    /// is diverted; `Missing` while the next leaf is not made yet.
    ///
    /// # Safety
    ///
    /// The caller is the receiver.
    #[inline]
    unsafe fn head_cell(&self, head: u64) -> Reached<'_, T> {
        // SAFETY: the caller's contract: the head's leaf is ours.
        let (leaf, number) = unsafe { *self.head.leaf.get() };
        if head / CELLS != number {
            // SAFETY: the caller's contract.
            return unsafe { self.off_leaf(head, number) };
        }
        // SAFETY: the head's leaf is retired by this end alone, and not yet.
        Reached::Cell(unsafe { &(*leaf.cast::<Leaf<T>>()).cells[(head % CELLS) as usize] })
    }

    /// The head is off the cached leaf: the cache is diverted for a put-back
    /// value, or the head moved on. Once per leaf, so out of line.
    ///
    /// # Safety
    ///
    /// The caller is the receiver.
    #[inline(never)]
    unsafe fn off_leaf(&self, head: u64, mut number: u64) -> Reached<'_, T> {
        if number == DIVERTED {
            // SAFETY: the caller's contract: the cache is the receiver's.
            number = unsafe { *self.head.saved.get() };
            // SAFETY: as above.
            unsafe { (*self.head.leaf.get()).1 = number };
            // SAFETY: as above.
            if let Some(value) = unsafe { self.head.stash.take() } {
                return Reached::Stashed(value);
            }
        }
        let leaf = if head / CELLS == number {
            // SAFETY: as above: the cache is the receiver's.
            unsafe { (*self.head.leaf.get()).0 }
        } else {
            // SAFETY: the caller's contract.
            match unsafe { move_head_leaf_erased(&self.root, &self.head.leaf, head, number) } {
                Some(leaf) => leaf,
                None => return Reached::Missing,
            }
        };
        // SAFETY: the head's leaf is retired by this end alone, and not yet.
        Reached::Cell(unsafe { &(*leaf.cast::<Leaf<T>>()).cells[(head % CELLS) as usize] })
    }

    /// The head's cell is not ready: takes the first ready value past it,
    /// within the window, or the earliest one that came ready before it.
    ///
    /// # Safety
    ///
    /// The caller is the receiver.
    #[inline(never)]
    unsafe fn take_past(&self, head: u64) -> Option<T> {
        unsafe fn read_cell<T>(cell: *const u8, out: *mut ()) {
            // SAFETY: `cell` points to a ready `Cell<T>` protected by the
            // caller's guard, and `out` is uninitialized `T` storage.
            let cell = unsafe { &*cell.cast::<Cell<T>>() };
            // SAFETY: the value is written and moved out once.
            unsafe { out.cast::<T>().write(cell.value.get().read().assume_init()) };
        }
        let mut out = MaybeUninit::<T>::uninit();
        // SAFETY: the caller is the receiver; layout constants match `Leaf<T>`.
        let head_leaf = unsafe { *self.head.leaf.get() };
        // SAFETY: as above.
        let found = unsafe {
            take_past_erased(
                &self.tail,
                &self.root,
                &self.head.pos,
                &self.head.ahead,
                head_leaf,
                head,
                core::mem::offset_of!(Leaf<T>, cells),
                core::mem::size_of::<Cell<T>>(),
                read_cell::<T>,
                out.as_mut_ptr().cast(),
            )
        };
        // SAFETY: `take_past_erased` returns `true` only after `read_cell` initialized `out`.
        found.then(|| unsafe { out.assume_init() })
    }

    /// How many values are queued, as a snapshot: a push in progress counts,
    /// a pop in progress does not.
    pub(in crate::sync::mpsc) fn len(&self) -> usize {
        let front = self.head.pos.load(Ordering::Acquire);
        let ahead = u64::from(self.head.ahead.load(Ordering::Acquire).count_ones());
        let back = self.tail.load(Ordering::Acquire);
        usize::try_from(back.saturating_sub(front).saturating_sub(ahead))
            .unwrap_or(usize::MAX)
            .saturating_add(usize::from(self.head.stash.is_held()))
    }
}

/// Leaf-teardown callback for [`free_tree_erased`].
type DropLeafFn = unsafe fn(*mut Header, u64, (u64, u64), u64);

/// Drops live values remaining in leaf `child` (whose span starts at leaf
/// `child_base`) and frees the leaf.
///
/// # Safety
///
/// Nothing else reaches the leaf and every position `head..tail` (not in
/// `ahead`) holds an initialized `T`.
unsafe fn drop_leaf_values<T>(
    child: *mut Header,
    child_base: u64,
    (head, ahead): (u64, u64),
    tail: u64,
) {
    // SAFETY: a leaf of `T`s nothing else reaches.
    let leaf = unsafe { &mut *child.cast::<Leaf<T>>() };
    let start = child_base * CELLS;
    for pos in head.max(start)..tail.min(start + CELLS) {
        let cell = &mut leaf.cells[(pos - start) as usize];
        let taken_ahead = pos - head < WINDOW && ahead & (1 << (pos - head)) != 0;
        if *cell.ready.get_mut() && !taken_ahead {
            // SAFETY: written and not taken: dropped once, here.
            unsafe { cell.value.get_mut().assume_init_drop() };
        }
    }
    // SAFETY: no value is left in it and nothing reaches it.
    unsafe { free_leaf::<T>(child) };
}

impl<T> Drop for Radix<T> {
    fn drop(&mut self) {
        // Nothing else reaches the queue: every push returned, so every
        // position claimed holds its value. The receiver retired every node
        // whose span ended before its leaf; what is left is the rest.
        let head = *self.head.pos.get_mut();
        let ahead = *self.head.ahead.get_mut();
        let tail = *self.tail.get_mut();
        let (_, mut from) = *self.head.leaf.get_mut();
        if from == DIVERTED {
            from = *self.head.saved.get_mut();
        }
        let guard = pin();
        // SAFETY: as above, nothing else reaches the tree.
        let root = unsafe { self.root.load_unprotected(Ordering::Relaxed, &guard) }.as_raw();
        drop(guard);
        let drop_leaf: Option<DropLeafFn> = if core::mem::needs_drop::<T>() {
            Some(drop_leaf_values::<T>)
        } else {
            None
        };
        // SAFETY: the root and the nodes below it whose span reaches the
        // receiver's leaf are this queue's, retired by nobody.
        unsafe { free_tree_erased(root, 0, from, (head, ahead), tail, drop_leaf) };
    }
}

/// Frees `node`, whose span starts at leaf `base`, and the nodes below it
/// that reach leaf `from` (the earlier ones were retired), invoking
/// `drop_leaf` on each leaf (or freeing it directly when `T` needs no drop).
///
/// # Safety
///
/// Nothing else reaches the tree, and every position `head..tail` holds its
/// value.
#[inline(never)]
unsafe fn free_tree_erased(
    node: *mut Header,
    base: u64,
    from: u64,
    (head, ahead): (u64, u64),
    tail: u64,
    drop_leaf: Option<DropLeafFn>,
) {
    // SAFETY: the caller's contract; an inner node.
    let inner = unsafe { &*node.cast::<Inner>() };
    let level = inner.level;
    let child_span = span(level - 1);
    let guard = pin();
    for (i, slot) in inner.children.iter().enumerate() {
        let child_base = base.saturating_add(child_span.saturating_mul(i as u64));
        if child_base.saturating_add(child_span) <= from {
            continue;
        }
        // SAFETY: the caller's contract.
        let child = unsafe { slot.load_unprotected(Ordering::Relaxed, &guard) }.as_raw();
        if child.is_null() {
            continue;
        }
        if level == 1 {
            if let Some(drop_leaf) = drop_leaf {
                // SAFETY: a leaf of `T`s nothing else reaches.
                unsafe { drop_leaf(child, child_base, (head, ahead), tail) };
            } else {
                // SAFETY: `!needs_drop::<T>()`, so freeing the leaf drops nothing.
                unsafe { ((*child).free)(child) };
            }
        } else {
            // SAFETY: the caller's contract, passed on.
            unsafe { free_tree_erased(child, child_base, from, (head, ahead), tail, drop_leaf) };
        }
    }
    drop(guard);
    // SAFETY: nothing reaches it, and its children are freed or retired.
    unsafe { free_inner(node) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn pop<T>(queue: &Radix<T>) -> Option<T> {
        // SAFETY: each test pops from one thread only.
        match unsafe { queue.try_pop() } {
            Popped::Value(value) | Popped::Stashed(value) => Some(value),
            Popped::Nothing => None,
        }
    }

    #[test]
    fn values_come_out_in_order_across_leaves() {
        let queue = Radix::new();
        for i in 0..CELLS * 5 {
            queue.push(i);
        }
        assert_eq!(queue.len(), (CELLS * 5) as usize);
        for i in 0..CELLS * 5 {
            assert_eq!(pop(&queue), Some(i));
        }
        assert_eq!(pop(&queue), None);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn a_queue_drained_at_each_leaf_end_goes_on_into_the_next() {
        let queue = Radix::new();
        for i in 0..CELLS * 3 {
            queue.push(i);
            assert_eq!(pop(&queue), Some(i));
            assert_eq!(pop(&queue), None, "taken once");
        }
    }

    /// Past the root's span (64 leaves at level 1), and again past the
    /// next one's, values still come out in order and the nodes the receiver
    /// passed are retired.
    #[test]
    fn the_root_grows_as_positions_pass_its_span() {
        let leaves_of_level_1 = span(1);
        let start = (leaves_of_level_1 - 2) * CELLS;
        let queue = Radix::starting_at(start);
        let n = CELLS * 6;
        for i in 0..n {
            queue.push(start + i);
        }
        for i in 0..n {
            assert_eq!(pop(&queue), Some(start + i));
        }
        let guard = pin();
        let root = queue.root.load(Ordering::SeqCst, &guard).as_raw();
        // SAFETY: the root is live.
        assert_eq!(unsafe { (*root.cast::<Inner>()).level }, 2);
        drop(guard);
        // From high up: a level well above the first.
        let far = span(4) * CELLS - 3;
        let queue = Radix::starting_at(far);
        for i in 0..8 {
            queue.push(far + i);
        }
        for i in 0..8 {
            assert_eq!(pop(&queue), Some(far + i));
        }
    }

    #[test]
    fn a_value_left_in_the_queue_is_dropped_once_with_it() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let start = (span(1) - 1) * CELLS;
        let queue = Radix::starting_at(start);
        for _ in 0..CELLS * 2 + 6 {
            queue.push(Counted(Arc::clone(&drops)));
        }
        for _ in 0..CELLS + 2 {
            assert!(pop(&queue).is_some());
        }
        assert_eq!(
            drops.load(std::sync::atomic::Ordering::SeqCst),
            (CELLS + 2) as usize
        );
        drop(queue);
        assert_eq!(
            drops.load(std::sync::atomic::Ordering::SeqCst),
            (CELLS * 2 + 6) as usize
        );
    }

    /// A send that claimed its position and has not written it yet: its
    /// position, written later with `finish`.
    fn stall<T>(queue: &Radix<T>) -> u64 {
        queue.tail.fetch_add(1, Ordering::SeqCst)
    }

    fn finish<T>(queue: &Radix<T>, pos: u64, value: T) {
        queue.write(pos, value, &pin());
    }

    #[test]
    fn a_stalled_send_holds_back_no_one_else() {
        let queue = Radix::new();
        let stalled = stall(&queue);
        queue.push(1);
        queue.push(2);
        assert_eq!(pop(&queue), Some(1));
        assert_eq!(pop(&queue), Some(2));
        assert_eq!(pop(&queue), None);
        assert_eq!(queue.len(), 1, "the stalled position counts");
        finish(&queue, stalled, 0);
        assert_eq!(pop(&queue), Some(0));
        assert_eq!(pop(&queue), None);
        assert_eq!(queue.len(), 0);
        // The head moved past the values taken ahead of it.
        queue.push(3);
        assert_eq!(pop(&queue), Some(3));
    }

    /// A stall near a leaf's end, values past it in the next leaves: they come
    /// out, the leaves are left only once the stalled value is taken, and the
    /// queue goes on.
    #[test]
    fn values_past_a_stall_come_out_across_leaves() {
        let queue = Radix::new();
        for i in 0..CELLS - 2 {
            queue.push(i);
            assert_eq!(pop(&queue), Some(i));
        }
        let stalled = stall(&queue);
        for i in 0..40 {
            queue.push(1000 + i);
        }
        for i in 0..40 {
            assert_eq!(pop(&queue), Some(1000 + i));
        }
        assert_eq!(pop(&queue), None);
        finish(&queue, stalled, 7);
        assert_eq!(pop(&queue), Some(7));
        for i in 0..CELLS * 3 {
            queue.push(i);
        }
        for i in 0..CELLS * 3 {
            assert_eq!(pop(&queue), Some(i));
        }
        assert_eq!(pop(&queue), None);
    }

    /// [`values_past_a_stall_come_out_across_leaves`] for values `make` builds.
    fn past_a_stall_with<T: PartialEq + core::fmt::Debug>(make: impl Fn(u64) -> T) {
        let queue = Radix::new();
        for i in 0..CELLS - 2 {
            queue.push(make(i));
            assert_eq!(pop(&queue), Some(make(i)));
        }
        let stalled = stall(&queue);
        for i in 0..40 {
            queue.push(make(1000 + i));
        }
        for i in 0..40 {
            assert_eq!(pop(&queue), Some(make(1000 + i)));
        }
        assert_eq!(pop(&queue), None);
        finish(&queue, stalled, make(7));
        assert_eq!(pop(&queue), Some(make(7)));
        assert_eq!(pop(&queue), None);
    }

    /// The look past a stalled send finds a cell by its offset and the cells' stride, not by
    /// its type: values of no size, of one byte, wider than a cache line or aligned to one
    /// come out whole all the same.
    #[test]
    fn values_past_a_stall_come_out_whole_whatever_their_layout() {
        #[derive(Debug, PartialEq)]
        #[repr(align(64))]
        struct Aligned(u64);
        past_a_stall_with(|_| ());
        past_a_stall_with(|i| i.to_le_bytes()[0]);
        past_a_stall_with(Aligned);
        past_a_stall_with(|i| [i; 33]);
        past_a_stall_with(|i| (i.to_le_bytes()[0], Aligned(i), [i; 3]));
    }

    /// Two stalled positions in a row: the value behind them waits until one
    /// of them is written (the receiver looks past its head only once the next
    /// position is written), then everything comes out, each once.
    #[test]
    fn two_stalls_in_a_row_hold_back_what_is_behind_them_until_one_is_written() {
        let queue = Radix::new();
        let first = stall(&queue);
        let second = stall(&queue);
        queue.push(2);
        assert_eq!(pop(&queue), None, "behind two stalls");
        finish(&queue, second, 1);
        assert_eq!(pop(&queue), Some(1));
        assert_eq!(pop(&queue), Some(2));
        assert_eq!(pop(&queue), None);
        finish(&queue, first, 0);
        assert_eq!(pop(&queue), Some(0));
        assert_eq!(pop(&queue), None);
        assert_eq!(queue.len(), 0);
    }

    /// The receiver looks at most `WINDOW` positions past its head: values
    /// further on wait for the stalled one, then come out in order.
    #[test]
    fn values_past_the_window_wait_for_the_stall() {
        let queue = Radix::new();
        let stalled = stall(&queue);
        for i in 1..100u64 {
            queue.push(i);
        }
        for i in 1..WINDOW {
            assert_eq!(pop(&queue), Some(i));
        }
        assert_eq!(pop(&queue), None, "past the window");
        finish(&queue, stalled, 0);
        assert_eq!(pop(&queue), Some(0));
        for i in WINDOW..100 {
            assert_eq!(pop(&queue), Some(i));
        }
        assert_eq!(pop(&queue), None);
    }

    /// Dropped with values taken ahead of a stall written since: what is left
    /// is dropped once, what was taken not again.
    #[test]
    fn a_drop_after_values_taken_ahead_drops_the_rest_once() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let queue = Radix::new();
        let stalled = stall(&queue);
        for _ in 0..5 {
            queue.push(Counted(Arc::clone(&drops)));
        }
        for _ in 0..3 {
            assert!(pop(&queue).is_some());
        }
        finish(&queue, stalled, Counted(Arc::clone(&drops)));
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 3);
        drop(queue);
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 6);
    }

    /// Values that borrow from the test's frame: no `T: 'static`.
    #[test]
    fn values_that_borrow_go_through() {
        let words = [String::from("a"), String::from("b")];
        let queue = Radix::new();
        for _ in 0..CELLS * 2 + 1 {
            queue.push(&words[0]);
            queue.push(&words[1]);
        }
        let mut got = 0;
        while let Some(w) = pop(&queue) {
            assert!(w == "a" || w == "b");
            got += 1;
        }
        assert_eq!(got, CELLS * 4 + 2);
        drop(queue);
        kovan::flush();
    }

    /// Pushes from several threads while the receiver takes, across leaves
    /// and a growth of the root: every value once, each pusher's in order.
    /// Under Miri few enough to finish, still crossing leaves and the growth.
    #[test]
    fn concurrent_pushes_each_arrive_once_and_in_order() {
        const PUSHERS: u64 = 4;
        let each: u64 = if cfg!(miri) { 3 * CELLS } else { 20_000 };
        let start = (span(1) - 1) * CELLS;
        let queue = Arc::new(Radix::<(u64, u64)>::starting_at(start));
        let pushers: Vec<_> = (0..PUSHERS)
            .map(|p| {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || {
                    for i in 0..each {
                        queue.push((p, i));
                    }
                })
            })
            .collect();
        let mut next = [0u64; PUSHERS as usize];
        let mut got = 0;
        while got < PUSHERS * each {
            match pop(&queue) {
                Some((p, i)) => {
                    assert_eq!(i, next[p as usize], "pusher {p} out of order");
                    next[p as usize] += 1;
                    got += 1;
                }
                None => std::hint::spin_loop(),
            }
        }
        for p in pushers {
            p.join().unwrap();
        }
        assert_eq!(pop(&queue), None);
    }

    #[test]
    fn a_put_back_value_comes_out_first_at_every_leaf_boundary() {
        let queue = Radix::new();
        for i in 0..CELLS * 3 {
            queue.push(i);
        }
        for i in 0..CELLS * 3 {
            // SAFETY: one thread pops.
            let Popped::Value(value) = (unsafe { queue.try_pop() }) else {
                panic!("a value was pushed");
            };
            assert_eq!(value, i);
            // SAFETY: as above.
            unsafe { queue.put_back(value) };
            assert_eq!(queue.len(), (CELLS * 3 - i) as usize, "the stash counts");
            assert!(matches!(
                // SAFETY: as above.
                unsafe { queue.try_pop() },
                Popped::Stashed(v) if v == i
            ));
            assert_eq!(queue.len(), (CELLS * 3 - i - 1) as usize);
        }
        assert_eq!(pop(&queue), None);
    }

    #[test]
    fn a_queue_dropped_with_a_put_back_value_drops_it_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let queue = Radix::new();
        for _ in 0..CELLS + 3 {
            queue.push(Counted(Arc::clone(&drops)));
        }
        for _ in 0..CELLS + 1 {
            // SAFETY: one thread pops.
            let Popped::Value(value) = (unsafe { queue.try_pop() }) else {
                panic!("a value was pushed");
            };
            drop(value);
        }
        // SAFETY: as above.
        let Popped::Value(value) = (unsafe { queue.try_pop() }) else {
            panic!("a value was pushed");
        };
        // SAFETY: as above.
        unsafe { queue.put_back(value) };
        assert_eq!(
            drops.load(std::sync::atomic::Ordering::SeqCst),
            (CELLS + 1) as usize
        );
        drop(queue);
        assert_eq!(
            drops.load(std::sync::atomic::Ordering::SeqCst),
            (CELLS + 3) as usize
        );
    }
}
