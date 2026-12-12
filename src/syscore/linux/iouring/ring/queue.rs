//! Userspace views of the two shared rings.
//!
//! [`Sq`] is the producer side of the submission ring: it caches the tail locally, writes
//! entries into the SQE array and publishes the tail with a release store. [`Cq`] is the
//! consumer side of the completion ring: [`Cq::completions`] reads the tail once with acquire,
//! yields copies of the entries and releases the head when the iterator is dropped. Both hold
//! raw pointers into mappings owned by the [`Ring`](super::Ring) that built them and must not
//! outlive it.
//!
//! Both are generic over a [`Stride`], the distance between two slots of their array. [`Narrow`]
//! is the layout of a plain ring and is a zero-sized type whose step is the constant 1, so the
//! runtime's own rings (`Sq`, `Cq` and [`Completions`] with the default parameter) compile to
//! the code of a ring that has no stride at all. [`Wide`] carries its step as a value, for the
//! rings made with 128-byte entries or 32-byte completions.

use std::{
    error::Error,
    fmt, ptr,
    sync::atomic::{AtomicU32, Ordering, fence},
};

use super::{
    sqe::Sqe,
    sys::{
        IORING_SQ_CQ_OVERFLOW, IORING_SQ_NEED_WAKEUP, IORING_SQ_TASKRUN, IoCqringOffsets,
        IoSqringOffsets, IoUringCqe, IoUringSqe,
    },
};

/// The submission queue has no free slot; submit and try again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqFull;

impl fmt::Display for SqFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the submission queue is full")
    }
}

impl Error for SqFull {}

/// Why a 128-byte entry was not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Push128Error {
    /// The submission queue has no free slot; submit and try again. Nothing was queued.
    SqFull,
    /// The ring was made with 64-byte slots, which cannot hold a 128-byte entry. Nothing was queued.
    NotSqe128,
}

impl fmt::Display for Push128Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SqFull => SqFull.fmt(f),
            Self::NotSqe128 => f.write_str("the ring was not made with 128-byte entries"),
        }
    }
}

impl Error for Push128Error {}

/// The distance between two slots of a queue array, in entries of the plain layout (64-byte
/// submission entries, 16-byte completions): 1 for a plain ring, 2 for a wide one.
pub(crate) trait Stride: Copy + fmt::Debug {
    /// The stride of a ring whose slots are `wide`, or `None` when this type cannot describe one.
    fn for_slots(wide: bool) -> Option<Self>;

    /// Plain entries from one slot to the next.
    fn step(self) -> usize;
}

/// The stride of a plain ring: zero-sized, and its step is the constant 1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Narrow;

impl Stride for Narrow {
    fn for_slots(wide: bool) -> Option<Self> {
        (!wide).then_some(Narrow)
    }

    #[inline(always)]
    fn step(self) -> usize {
        1
    }
}

/// The stride of a ring that may be wide: 1 or 2, held as a value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wide(usize);

impl Stride for Wide {
    fn for_slots(wide: bool) -> Option<Self> {
        Some(Wide(if wide { 2 } else { 1 }))
    }

    #[inline(always)]
    fn step(self) -> usize {
        self.0
    }
}

/// Producer side of the submission ring.
#[derive(Debug)]
pub(crate) struct Sq<S: Stride = Narrow> {
    khead: *const AtomicU32,
    ktail: *const AtomicU32,
    kflags: *const AtomicU32,
    sqes: *mut IoUringSqe,
    mask: u32,
    entries: u32,
    /// Distance between two slots of the SQE array, in 64-byte entries.
    step: S,
    /// Tail as this thread sees it: the slot the next push fills. Equal to the kernel-visible
    /// tail after every [`Sq::publish`].
    tail: u32,
}

impl<S: Stride> Sq<S> {
    /// Builds the view over a mapped submission ring.
    ///
    /// # Safety
    /// `ring` must be the base of a live ring mapping whose layout `off` describes, and `sqes`
    /// the base of the live SQE array of `entries` slots (a power of two), each `step` 64-byte
    /// entries long (2 for a ring made with `IORING_SETUP_SQE128`). Both mappings must
    /// outlive the returned value. When `off.array` is non-zero the index array is filled with
    /// the identity map, so the caller must not share it with another writer.
    pub(crate) unsafe fn new(
        ring: *mut u8,
        off: &IoSqringOffsets,
        sqes: *mut IoUringSqe,
        entries: u32,
        has_array: bool,
        step: S,
    ) -> Self {
        let at = |o: u32| -> *const AtomicU32 {
            // SAFETY: the caller guarantees `o` is an offset inside the live ring mapping.
            unsafe { ring.add(o as usize) }.cast::<AtomicU32>()
        };
        if has_array {
            let array = at(off.array).cast_mut().cast::<u32>();
            for i in 0..entries {
                // SAFETY: the array holds `entries` u32 slots inside the mapping, per the contract.
                unsafe { array.add(i as usize).write(i) };
            }
        }
        let ktail = at(off.tail);
        Self {
            khead: at(off.head),
            ktail,
            kflags: at(off.flags),
            sqes,
            mask: entries - 1,
            entries,
            step,
            // SAFETY: `ktail` points into the live mapping.
            // Relaxed: the ring is fresh, no other thread or kernel writer exists yet.
            tail: unsafe { &*ktail }.load(Ordering::Relaxed),
        }
    }

    fn head(&self) -> &AtomicU32 {
        // SAFETY: `khead` points into the ring mapping, which outlives `self` (see `new`).
        unsafe { &*self.khead }
    }

    fn flags(&self) -> &AtomicU32 {
        // SAFETY: `kflags` points into the ring mapping, which outlives `self` (see `new`).
        unsafe { &*self.kflags }
    }

    /// The slot of the SQE array that queue position `at` maps to. The pointer is in bounds of
    /// the array: `at & mask` is below `entries` and a slot spans `step` 64-byte entries.
    fn slot(&self, at: u32) -> *mut IoUringSqe {
        // SAFETY: the offset is below `entries * step` entries, inside the live SQE mapping.
        unsafe { self.sqes.add((at & self.mask) as usize * self.step.step()) }
    }

    /// Entries pushed since the kernel last consumed any (includes unpublished ones).
    pub(crate) fn ready(&self) -> u32 {
        // Acquire: pairs with the kernel's release store of head, so a slot it freed is no longer read.
        self.tail.wrapping_sub(self.head().load(Ordering::Acquire))
    }

    /// Hands `f` the user data of each entry pushed that the kernel has not consumed yet. Only
    /// for a ring with no kernel submission thread, which consumes them only at an enter.
    pub(crate) fn pending(&self, mut f: impl FnMut(u64)) {
        // Acquire, as in `ready`: a slot the kernel freed is not read.
        let head = self.head().load(Ordering::Acquire);
        for at in 0..self.tail.wrapping_sub(head) {
            // SAFETY: the slot is inside the SQE array and the kernel has not consumed it, so this
            // thread's own write of it is the last.
            f(unsafe { (*self.slot(head.wrapping_add(at))).user_data });
        }
    }

    /// Free slots left.
    pub(crate) fn space(&self) -> u32 {
        self.entries - self.ready()
    }

    /// Copies `sqe` into the next slot; it reaches the kernel at the next [`Sq::publish`] plus enter.
    pub(crate) fn push(&mut self, sqe: &Sqe) -> Result<(), SqFull> {
        if self.ready() >= self.entries {
            return Err(SqFull);
        }
        // SAFETY: `tail & mask` is below `entries`, inside the SQE array, and the free-slot check
        // above says the kernel has finished reading that slot.
        unsafe { ptr::write(self.slot(self.tail), sqe.0) };
        self.tail = self.tail.wrapping_add(1);
        Ok(())
    }

    /// Makes every pushed entry visible to the kernel.
    pub(crate) fn publish(&mut self) {
        // SAFETY: `ktail` points into the ring mapping, which outlives `self` (see `new`).
        // Release: the entry writes above must be visible before the kernel can see the new tail.
        unsafe { &*self.ktail }.store(self.tail, Ordering::Release);
    }

    /// Whether the kernel flags task work for the ring's submitter to run; needs
    /// `IORING_SETUP_TASKRUN_FLAG`.
    pub(crate) fn taskrun_pending(&self) -> bool {
        // Relaxed: a hint; the enter that runs the work synchronises with the kernel.
        self.flags().load(Ordering::Relaxed) & IORING_SQ_TASKRUN != 0
    }

    /// For a ring with a kernel submission thread, after [`Sq::publish`]: whether the thread has
    /// gone to sleep and needs `IORING_ENTER_SQ_WAKEUP`.
    pub(crate) fn sqpoll_needs_wakeup(&self) -> bool {
        // SeqCst fence: orders the tail store before the flags load, matching the barrier the
        // polling thread runs between setting the flag and re-checking the tail, so a wakeup is not missed.
        fence(Ordering::SeqCst);
        self.sqpoll_asleep()
    }

    /// Whether the kernel holds completions that did not fit the completion ring.
    pub(crate) fn cq_overflow_pending(&self) -> bool {
        // Relaxed: only a hint; the enter that flushes the backlog synchronises with the kernel.
        self.flags().load(Ordering::Relaxed) & IORING_SQ_CQ_OVERFLOW != 0
    }

    /// Whether the polling thread has set its sleeping flag (no fence: a status read, not a handshake).
    pub(crate) fn sqpoll_asleep(&self) -> bool {
        // Relaxed: ordering, where it matters, comes from the fence in `sqpoll_needs_wakeup`.
        self.flags().load(Ordering::Relaxed) & IORING_SQ_NEED_WAKEUP != 0
    }
}

impl Sq<Wide> {
    /// Copies a 128-byte entry, `head` and the 64 bytes after it, into the next slot; only a ring
    /// made with 128-byte slots takes one. Nothing is queued on an error.
    pub(crate) fn push_wide(
        &mut self,
        head: &IoUringSqe,
        tail: &[u8; 64],
    ) -> Result<(), Push128Error> {
        if self.step.0 != 2 {
            return Err(Push128Error::NotSqe128);
        }
        if self.ready() >= self.entries {
            return Err(Push128Error::SqFull);
        }
        let slot = self.slot(self.tail);
        // SAFETY: with 128-byte slots the slot spans two 64-byte entries, the second of which
        // `tail` fills byte for byte, and the free-slot check above says the kernel has finished
        // reading that slot.
        unsafe {
            ptr::write(slot, *head);
            ptr::copy_nonoverlapping(tail.as_ptr(), slot.add(1).cast::<u8>(), tail.len());
        }
        self.tail = self.tail.wrapping_add(1);
        Ok(())
    }
}

/// Consumer side of the completion ring.
#[derive(Debug)]
pub(crate) struct Cq<S: Stride = Narrow> {
    khead: *const AtomicU32,
    ktail: *const AtomicU32,
    kdropped: *const AtomicU32,
    cqes: *const IoUringCqe,
    mask: u32,
    /// Distance between two slots of the CQE array, in 16-byte entries.
    step: S,
}

impl<S: Stride> Cq<S> {
    /// Builds the view over a mapped completion ring.
    ///
    /// # Safety
    /// `ring` must be the base of a live ring mapping whose layout `off` describes, with
    /// `entries` completion slots (a power of two), each `step` 16-byte entries long (2 for a
    /// ring made with `IORING_SETUP_CQE32`); the mapping must outlive the returned value.
    pub(crate) unsafe fn new(ring: *mut u8, off: &IoCqringOffsets, entries: u32, step: S) -> Self {
        let at = |o: u32| -> *const AtomicU32 {
            // SAFETY: the caller guarantees `o` is an offset inside the live ring mapping.
            unsafe { ring.add(o as usize) }.cast::<AtomicU32>()
        };
        Self {
            khead: at(off.head),
            ktail: at(off.tail),
            kdropped: at(off.overflow),
            // SAFETY: `cqes` is an offset inside the live ring mapping.
            cqes: unsafe { ring.add(off.cqes as usize) }.cast::<IoUringCqe>(),
            mask: entries - 1,
            step,
        }
    }

    /// The slot of the CQE array that queue position `at` maps to. The pointer is in bounds of
    /// the array: `at & mask` is below `entries` and a slot spans `step` 16-byte entries.
    fn slot(&self, at: u32) -> *const IoUringCqe {
        // SAFETY: the offset is below `entries * step` entries, inside the live CQE mapping.
        unsafe { self.cqes.add((at & self.mask) as usize * self.step.step()) }
    }

    /// The kernel's count of completions it dropped, wrapping, since the ring was made: the ones
    /// it had no room for in the queue and no memory to hold in an overflow entry.
    pub(crate) fn dropped(&self) -> u32 {
        // SAFETY: the pointer points into the ring mapping, which outlives `self` (see `new`).
        // Relaxed: a count read after an enter reported the loss, which synchronised with the kernel.
        unsafe { &*self.kdropped }.load(Ordering::Relaxed)
    }

    /// Drains the completions that have arrived. The tail is read once, with acquire, so entries
    /// that land during iteration wait for the next call. Dropping the iterator, finished or
    /// not, returns the consumed slots to the kernel with a release store of the head.
    pub(crate) fn completions(&mut self) -> Completions<'_, S> {
        // SAFETY: both pointers point into the ring mapping, which outlives `self` (see `new`).
        let (khead, ktail) = unsafe { (&*self.khead, &*self.ktail) };
        // Relaxed: this thread is the only writer of head.
        let head = khead.load(Ordering::Relaxed);
        // Acquire: pairs with the kernel's release store of tail, making the entry contents visible.
        let tail = ktail.load(Ordering::Acquire);
        Completions {
            cq: self,
            start: head,
            head,
            tail,
        }
    }
}

/// Iterator over the completions present when [`Cq::completions`] was called.
#[derive(Debug)]
pub(crate) struct Completions<'a, S: Stride = Narrow> {
    cq: &'a Cq<S>,
    start: u32,
    head: u32,
    tail: u32,
}

impl<S: Stride> Iterator for Completions<'_, S> {
    type Item = IoUringCqe;

    fn next(&mut self) -> Option<IoUringCqe> {
        if self.head == self.tail {
            return None;
        }
        // SAFETY: `head & mask` is inside the CQE array, and the slot lies between the head and
        // the acquired tail, so the kernel has finished writing it and will not touch it until
        // we release the head.
        let cqe = unsafe { ptr::read(self.cq.slot(self.head)) };
        self.head = self.head.wrapping_add(1);
        Some(cqe)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.tail.wrapping_sub(self.head) as usize;
        (n, Some(n))
    }
}

impl Completions<'_, Wide> {
    /// The next completion with the 16 bytes after it that a ring made with `IORING_SETUP_CQE32`
    /// carries; `[0, 0]` on any other ring.
    pub(crate) fn next_wide(&mut self) -> Option<(IoUringCqe, [u64; 2])> {
        if self.head == self.tail {
            return None;
        }
        let big = if self.cq.step.0 == 2 {
            // SAFETY: with 32-byte slots the slot spans two 16-byte entries, the second of which
            // the kernel has finished writing (the slot lies between head and the acquired tail);
            // the array is 8-byte aligned, as `[u64; 2]` needs.
            unsafe { ptr::read(self.cq.slot(self.head).add(1).cast::<[u64; 2]>()) }
        } else {
            [0, 0]
        };
        self.next().map(|cqe| (cqe, big))
    }
}

impl<S: Stride> ExactSizeIterator for Completions<'_, S> {}

impl<S: Stride> Drop for Completions<'_, S> {
    fn drop(&mut self) {
        if self.head != self.start {
            // SAFETY: `khead` points into the ring mapping, which outlives the `Cq` borrowed here.
            // Release: our reads of the consumed entries must finish before the kernel may reuse the slots.
            unsafe { &*self.cq.khead }.store(self.head, Ordering::Release);
        }
    }
}
