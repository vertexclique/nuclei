//! The two queues over plain memory, with no kernel: how large the plain ones are and where
//! entry `i` of a ring of `N` slots lands for each stride.

use std::{
    mem::{align_of, size_of},
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};

use super::{
    Sqe,
    queue::{Completions, Cq, Narrow, Push128Error, Sq, Stride, Wide},
    sys::{IoCqringOffsets, IoSqringOffsets, IoUringCqe, IoUringSqe},
};

/// Slots in each ring under test (a power of two, as the kernel's are).
const N: u32 = 8;

/// The words of a submission ring's header: head at byte 0, tail at 4, flags at 8.
fn header() -> [AtomicU32; 4] {
    std::array::from_fn(|_| AtomicU32::new(0))
}

fn sq_offsets() -> IoSqringOffsets {
    IoSqringOffsets {
        head: 0,
        tail: 4,
        flags: 8,
        ..IoSqringOffsets::default()
    }
}

/// A completion ring's header (head at byte 0, tail at 4, overflow count at 8) is followed by
/// the array at byte 16.
fn cq_offsets() -> IoCqringOffsets {
    IoCqringOffsets {
        head: 0,
        tail: 4,
        overflow: 8,
        cqes: 16,
        ..IoCqringOffsets::default()
    }
}

/// Memory for a completion ring of `N` slots of `step` 16-byte entries.
fn cq_map(step: usize) -> Vec<u64> {
    vec![0; 2 + N as usize * step * 2]
}

fn put_head_tail(ring: *mut u8, head: u32, tail: u32) {
    // SAFETY: `ring` is the base of a `cq_map`, whose header is 16 bytes aligned for `u32`.
    unsafe {
        ring.cast::<u32>().write(head);
        ring.add(4).cast::<u32>().write(tail);
    }
}

fn head_of(ring: *mut u8) -> u32 {
    // SAFETY: as in `put_head_tail`.
    unsafe { ring.cast::<u32>().read() }
}

/// Writes `cqe` as the 16-byte entry number `at` of the array of a `cq_map`.
fn put_cqe(ring: *mut u8, at: usize, cqe: IoUringCqe) {
    // SAFETY: the caller keeps `at` inside the array of the `cq_map` that `ring` is the base of.
    unsafe { ring.add(16).cast::<IoUringCqe>().add(at).write(cqe) };
}

/// Writes `big` as the 16-byte entry number `at` of the array of a `cq_map`.
fn put_big(ring: *mut u8, at: usize, big: [u64; 2]) {
    // SAFETY: as in `put_cqe`; the array is 8-byte aligned, as `[u64; 2]` needs.
    unsafe {
        ring.add(16)
            .cast::<IoUringCqe>()
            .add(at)
            .cast::<[u64; 2]>()
            .write(big);
    }
}

fn cqe(user_data: u64) -> IoUringCqe {
    IoUringCqe {
        user_data,
        res: 1,
        flags: 2,
    }
}

/// The user data of every entry of the SQE array after `N` plain pushes into a ring of stride
/// `step`.
fn pushed<S: Stride>(step: S) -> Vec<u64> {
    let hdr = header();
    let mut sqes = vec![IoUringSqe::default(); N as usize * step.step()];
    let base = sqes.as_mut_ptr();
    let ring = hdr.as_ptr().cast_mut().cast::<u8>();
    // SAFETY: `hdr` and `sqes` outlive `sq`, and `sqes` holds `N` slots of `step` entries.
    let mut sq = unsafe { Sq::new(ring, &sq_offsets(), base, N, false, step) };
    for i in 0..N {
        let id = 100 + u64::from(i);
        let sqe = Sqe::read(-1, ptr::null_mut(), 0, 0).user_data(id);
        sq.push(&sqe).expect("room");
    }
    sqes.iter().map(|e| e.user_data).collect()
}

#[test]
fn the_plain_queues_are_no_larger_than_they_were_without_a_stride() {
    let (word, align) = (size_of::<usize>(), align_of::<usize>());
    assert_eq!(size_of::<Narrow>(), 0);
    // Four pointers (head, tail, flags, array) and three `u32` (mask, entries, tail).
    let sq = 4 * word + 3 * 4;
    assert_eq!(size_of::<Sq>(), sq.next_multiple_of(align));
    // Four pointers (head, tail, dropped, array) and one `u32` (mask).
    let cq = 4 * word + 4;
    assert_eq!(size_of::<Cq>(), cq.next_multiple_of(align));
    // One reference and three `u32` (start, head, tail).
    let done = (word + 3 * 4).next_multiple_of(align);
    let found = size_of::<Completions<'static>>();
    assert_eq!(found, done);
}

#[test]
fn a_narrow_stride_serves_only_plain_slots() {
    assert!(Narrow::for_slots(false).is_some());
    assert!(Narrow::for_slots(true).is_none());
    assert_eq!(Narrow.step(), 1);
    assert_eq!(Wide::for_slots(false).map(Stride::step), Some(1));
    assert_eq!(Wide::for_slots(true).map(Stride::step), Some(2));
}

#[test]
fn a_narrow_submission_queue_places_entry_i_at_slot_i() {
    let step = Narrow::for_slots(false).expect("a plain stride");
    let want: Vec<u64> = (0..u64::from(N)).map(|i| 100 + i).collect();
    assert_eq!(pushed(step), want);
}

#[test]
fn a_wide_submission_queue_places_a_plain_entry_i_at_slot_2i() {
    let step = Wide::for_slots(true).expect("a wide stride");
    let want: Vec<u64> = (0..2 * u64::from(N))
        .map(|k| if k % 2 == 0 { 100 + k / 2 } else { 0 })
        .collect();
    assert_eq!(pushed(step), want);
}

#[test]
fn a_wide_submission_queue_places_a_wide_entry_i_at_slot_2i_and_wraps() {
    let hdr = header();
    let mut sqes = vec![IoUringSqe::default(); 2 * N as usize];
    let base = sqes.as_mut_ptr();
    let ring = hdr.as_ptr().cast_mut().cast::<u8>();
    let step = Wide::for_slots(true).expect("a wide stride");
    // SAFETY: `hdr` and `sqes` outlive `sq`, and `sqes` holds `N` slots of two entries.
    let mut sq = unsafe { Sq::new(ring, &sq_offsets(), base, N, false, step) };
    let at = |user_data: u64| IoUringSqe {
        user_data,
        ..IoUringSqe::default()
    };
    for i in 0..N {
        let head = at(100 + u64::from(i));
        sq.push_wide(&head, &[i as u8 + 1; 64]).expect("room");
    }
    assert_eq!(sq.push_wide(&at(0), &[0; 64]), Err(Push128Error::SqFull));
    let mut seen = Vec::new();
    sq.pending(|user_data| seen.push(user_data));
    assert_eq!(seen, (100..100 + u64::from(N)).collect::<Vec<_>>());
    // The kernel consumed every entry: the next push wraps to slot 0.
    hdr[0].store(N, Ordering::Relaxed);
    assert_eq!(sq.ready(), 0);
    sq.push_wide(&at(200), &[0xEE; 64]).expect("room");
    assert_eq!(sq.ready(), 1);
    for i in 0..N as usize {
        let (head, tail) = (&sqes[2 * i], &sqes[2 * i + 1]);
        let (id, fill) = if i == 0 {
            (200, 0xEE)
        } else {
            (100 + i as u64, i as u8 + 1)
        };
        assert_eq!(head.user_data, id, "head half of entry {i}");
        // SAFETY: `IoUringSqe` is 64 bytes with no padding, and `push_wide` wrote all of them.
        let bytes = unsafe {
            std::slice::from_raw_parts(ptr::from_ref(tail).cast::<u8>(), size_of::<IoUringSqe>())
        };
        assert!(bytes.iter().all(|b| *b == fill), "tail half of entry {i}");
    }
}

#[test]
fn a_plain_ring_on_the_wide_stride_refuses_a_wide_push() {
    let hdr = header();
    let mut sqes = vec![IoUringSqe::default(); N as usize];
    let base = sqes.as_mut_ptr();
    let ring = hdr.as_ptr().cast_mut().cast::<u8>();
    let step = Wide::for_slots(false).expect("a wide stride");
    // SAFETY: `hdr` and `sqes` outlive `sq`, and `sqes` holds `N` plain slots.
    let mut sq = unsafe { Sq::new(ring, &sq_offsets(), base, N, false, step) };
    assert_eq!(
        sq.push_wide(&IoUringSqe::default(), &[0; 64]),
        Err(Push128Error::NotSqe128)
    );
    assert_eq!(sq.ready(), 0);
}

#[test]
fn a_narrow_completion_queue_reads_entry_i_at_slot_i_and_wraps() {
    let mut map = cq_map(1);
    let ring = map.as_mut_ptr().cast::<u8>();
    for p in 6..10u32 {
        put_cqe(ring, (p & (N - 1)) as usize, cqe(1000 + u64::from(p)));
    }
    put_head_tail(ring, 6, 10);
    let step = Narrow::for_slots(false).expect("a plain stride");
    // SAFETY: `map` holds a header and `N` slots of 16 bytes, and outlives `cq`.
    let mut cq = unsafe { Cq::new(ring, &cq_offsets(), N, step) };
    let mut it = cq.completions();
    assert_eq!(it.len(), 4);
    for p in 6..10u64 {
        assert_eq!(it.next(), Some(cqe(1000 + p)));
    }
    assert_eq!(it.next(), None);
    drop(it);
    assert_eq!(head_of(ring), 10, "head released on drop");
}

#[test]
fn a_wide_completion_queue_reads_entry_i_at_slot_2i_with_its_extra_bytes() {
    let mut map = cq_map(2);
    let ring = map.as_mut_ptr().cast::<u8>();
    for p in 6..10u32 {
        let at = (p & (N - 1)) as usize * 2;
        put_cqe(ring, at, cqe(1000 + u64::from(p)));
        put_big(ring, at + 1, [u64::from(p) * 10, u64::from(p) * 10 + 1]);
    }
    put_head_tail(ring, 6, 10);
    let step = Wide::for_slots(true).expect("a wide stride");
    // SAFETY: `map` holds a header and `N` slots of 32 bytes, and outlives `cq`.
    let mut cq = unsafe { Cq::new(ring, &cq_offsets(), N, step) };
    let mut it = cq.completions();
    assert_eq!(it.len(), 4);
    for p in 6..10u64 {
        let want = (cqe(1000 + p), [p * 10, p * 10 + 1]);
        assert_eq!(it.next_wide(), Some(want));
    }
    assert_eq!(it.next_wide(), None);
    drop(it);
    assert_eq!(head_of(ring), 10, "head released on drop");
}

#[test]
fn a_plain_ring_on_the_wide_stride_reads_no_extra_bytes() {
    let mut map = cq_map(1);
    let ring = map.as_mut_ptr().cast::<u8>();
    put_cqe(ring, 3, cqe(7));
    // The next slot holds a completion, which a plain ring must not read as extra bytes.
    put_cqe(ring, 4, cqe(9));
    put_head_tail(ring, 3, 4);
    let step = Wide::for_slots(false).expect("a wide stride");
    // SAFETY: `map` holds a header and `N` slots of 16 bytes, and outlives `cq`.
    let mut cq = unsafe { Cq::new(ring, &cq_offsets(), N, step) };
    let mut it = cq.completions();
    assert_eq!(it.next_wide(), Some((cqe(7), [0, 0])));
    assert_eq!(it.next_wide(), None);
}
