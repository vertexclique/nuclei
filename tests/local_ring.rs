//! `nuclei::uring::LocalRing` against the real kernel, in a binary that never starts a runtime:
//! every test ends by checking that no shard exists. A machine without io_uring (or one that
//! refuses a feature a test needs) skips the test with a line on stderr, unless
//! `NUCLEI_REQUIRE_IO_URING=1`, which makes it a failure.

#![cfg(all(target_os = "linux", feature = "iouring"))]

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::FileExt,
    },
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};

use nuclei::uring::{
    Completion, Entry, Entry128, LocalRing, LocalRingConfig, Push128Error, SqFull,
};

/// Panics when io_uring is required, otherwise prints a skip line.
fn skip<T>(why: &str) -> Option<T> {
    if env::var("NUCLEI_REQUIRE_IO_URING").as_deref() == Ok("1") {
        panic!("io_uring is required but unavailable: {why}");
    }
    eprintln!("skipping: {why}");
    None
}

/// A ring made as `cfg` says, or `None` to skip the calling test.
fn ring_cfg(cfg: LocalRingConfig) -> Option<LocalRing> {
    match LocalRing::new(&cfg) {
        Ok(ring) => Some(ring),
        Err(e) => skip(&format!("a ring of {cfg:?}: {e}")),
    }
}

/// A ring of `entries` slots, or `None` to skip the calling test.
fn ring(entries: u32, sqe128: bool) -> Option<LocalRing> {
    ring_cfg(LocalRingConfig::new(entries).sqe128(sqe128))
}

/// A byte that differs from its neighbours, so a misplaced byte shows.
fn byte(i: usize) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 8)) as u8
}

/// A temporary file, removed on drop.
struct Temp {
    path: PathBuf,
    file: File,
}

impl Temp {
    fn new(tag: &str, contents: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "nuclei-local-ring-{}-{tag}-{n}",
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("the temporary file is made");
        file.write_all(contents).expect("the contents are written");
        Self { path, file }
    }

    fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// No runtime was started by anything in this binary.
fn assert_no_runtime() {
    assert!(
        nuclei::stats().shards.is_empty(),
        "a shard exists: something started the runtime"
    );
}

/// The most `submit_and_wait` rounds a test makes for its completions before it fails.
const MAX_ROUNDS: usize = 64;

/// Submits what is queued and calls `submit_and_wait` until `n` completions have been taken,
/// asking for no more at once than the completion queue holds. Returns how many entries the
/// kernel took in all and the completions.
fn collect(ring: &mut LocalRing, n: usize) -> (usize, Vec<Completion>) {
    let (mut took, mut done) = (0usize, Vec::with_capacity(n));
    for _ in 0..MAX_ROUNDS {
        let want = (n - done.len()).min(ring.completion_entries() as usize);
        match ring.submit_and_wait(want as u32) {
            Ok(t) => took += t as usize,
            // A signal ended the wait: what arrived is taken below, and the loop asks again.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => panic!("submit_and_wait: {e}"),
        }
        done.extend(ring.completions());
        if done.len() >= n {
            assert_eq!(done.len(), n, "more completions than operations");
            assert_eq!(ring.completions().len(), 0, "every completion was taken");
            return (took, done);
        }
    }
    panic!(
        "{} of {n} completions after {MAX_ROUNDS} rounds",
        done.len()
    );
}

/// Submits what is queued and waits for `n` completions, as `(user_data, result)` sorted by
/// `user_data`.
fn reap(ring: &mut LocalRing, n: usize) -> Vec<(u64, i32)> {
    let (took, done) = collect(ring, n);
    assert_eq!(took, n, "the kernel took every queued entry");
    let mut done: Vec<_> = done.iter().map(|c| (c.user_data(), c.result())).collect();
    done.sort_unstable();
    done
}

/// Fills `ring` with one-byte reads until it answers `SqFull`, checks that the refusal queued
/// nothing and lost nothing, drains it, and does so `laps` times over (the queue wraps).
fn fill_to_full_and_drain(ring: &mut LocalRing, file: &Temp, laps: usize) {
    let n = ring.entries() as usize;
    let mut slots = vec![0u8; n];
    for lap in 0..laps {
        slots.fill(0xEE);
        let base = slots.as_mut_ptr();
        let mut pushed = 0usize;
        loop {
            let slot = base.wrapping_add(pushed % n);
            let e = Entry::read(file.fd(), slot, 1, (pushed % 256) as u64).user_data(pushed as u64);
            // SAFETY: the slot lies inside `slots`, which is not touched, and `file` stays open,
            // until the completions are taken below.
            if unsafe { ring.push(&e) } == Err(SqFull) {
                break;
            }
            pushed += 1;
            assert!(pushed <= n, "a push past the queue's size was taken");
        }
        assert_eq!(pushed, n, "lap {lap}: the queue held its whole size");

        // The refused entry, and a second try: still refused, nothing was queued.
        let again = Entry::read(file.fd(), base, 1, 0).user_data(u64::MAX);
        // SAFETY: as above; a refused push starts no operation.
        assert_eq!(unsafe { ring.push(&again) }, Err(SqFull));
        assert_eq!(unsafe { ring.push(&again) }, Err(SqFull));

        let done = reap(ring, n);
        let ids: Vec<u64> = done.iter().map(|d| d.0).collect();
        assert_eq!(
            ids,
            (0..n as u64).collect::<Vec<_>>(),
            "lap {lap}: one each"
        );
        assert!(done.iter().all(|d| d.1 == 1), "lap {lap}: {done:?}");
        for (i, b) in slots.iter().enumerate() {
            assert_eq!(*b, byte(i % 256), "lap {lap}: slot {i}");
        }

        // The refused entry goes in after the drain and completes.
        // SAFETY: as above; `slots` and `file` outlive the `reap` that follows.
        unsafe { ring.push(&again) }.expect("a drained queue has room");
        assert_eq!(reap(ring, 1), [(u64::MAX, 1)]);
    }
}

fn file_256() -> Temp {
    let contents: Vec<u8> = (0..256).map(byte).collect();
    Temp::new("256", &contents)
}

#[test]
fn a_registered_buffer_round_trips_through_write_fixed_and_read_fixed() {
    let Some(mut ring) = ring(8, false) else {
        return;
    };
    const LEN: usize = 4096;
    let file = Temp::new("fixed", b"");
    let mut a: Vec<u8> = (0..LEN).map(byte).collect();
    let mut b: Vec<u8> = (0..LEN).map(|i| byte(i + 7777)).collect();
    let (a_at, b_at) = (a.as_mut_ptr(), b.as_mut_ptr());
    let iovs = [
        libc::iovec {
            iov_base: a_at.cast(),
            iov_len: LEN,
        },
        libc::iovec {
            iov_base: b_at.cast(),
            iov_len: LEN,
        },
    ];
    // SAFETY: `a` and `b` are not resized or dropped before the ring is, and are accessed only
    // through their pointers while an operation is in flight.
    match unsafe { ring.register_buffers(&iovs) } {
        Ok(()) => {}
        Err(e) => {
            skip::<()>(&format!("registering buffers: {e}"));
            return;
        }
    }
    // SAFETY: as above; a second registration is refused, and an empty one is too.
    assert!(unsafe { ring.register_buffers(&iovs) }.is_err());
    assert!(unsafe { ring.register_buffers(&[]) }.is_err());

    // Buffer 0 to the first block of the file, buffer 1 to the second.
    let writes = [
        Entry::write_fixed(file.fd(), a_at, LEN as u32, 0, 0).user_data(1),
        Entry::write_fixed(file.fd(), b_at, LEN as u32, LEN as u64, 1).user_data(2),
    ];
    for e in &writes {
        // SAFETY: each buffer lies inside the registered buffer of its index, `file` stays open,
        // and the buffers are not touched until the completions are taken below.
        unsafe { ring.push(e) }.expect("room");
    }
    assert_eq!(reap(&mut ring, 2), [(1, LEN as i32), (2, LEN as i32)]);

    // Cross over: block 1 into buffer 0, block 0 into buffer 1.
    // SAFETY: as above; the buffers are not touched until the completions are taken.
    unsafe {
        a_at.write_bytes(0, LEN);
        b_at.write_bytes(0, LEN);
        for e in [
            Entry::read_fixed(file.fd(), a_at, LEN as u32, LEN as u64, 0).user_data(3),
            Entry::read_fixed(file.fd(), b_at, LEN as u32, 0, 1).user_data(4),
        ] {
            ring.push(&e).expect("room");
        }
    }
    assert_eq!(reap(&mut ring, 2), [(3, LEN as i32), (4, LEN as i32)]);

    let want_a: Vec<u8> = (0..LEN).map(|i| byte(i + 7777)).collect();
    let want_b: Vec<u8> = (0..LEN).map(byte).collect();
    assert!(a == want_a, "buffer 0 holds block 1");
    assert!(b == want_b, "buffer 1 holds block 0");
    let on_disk = fs::read(&file.path).expect("read back");
    assert_eq!(on_disk.len(), 2 * LEN);
    assert!(on_disk[..LEN] == want_b[..] && on_disk[LEN..] == want_a[..]);
    assert_no_runtime();
}

#[test]
fn a_batch_of_64_reads_lands_every_byte_in_one_wait() {
    let Some(mut ring) = ring(64, false) else {
        return;
    };
    const BLOCK: usize = 512;
    const N: usize = 64;
    let contents: Vec<u8> = (0..N * BLOCK).map(byte).collect();
    let file = Temp::new("batch", &contents);
    let mut got = vec![0u8; N * BLOCK];
    let base = got.as_mut_ptr();
    for i in 0..N {
        // Slot `i` reads the block `N - 1 - i`, so a block that lands in the wrong place shows.
        let e = Entry::read(
            file.fd(),
            base.wrapping_add(i * BLOCK),
            BLOCK as u32,
            ((N - 1 - i) * BLOCK) as u64,
        )
        .user_data(i as u64);
        // SAFETY: the slot lies inside `got`, which is not touched until the completions are
        // taken, and `file` stays open.
        unsafe { ring.push(&e) }.expect("a ring of 64 holds 64");
    }
    let done = reap(&mut ring, N);
    assert!(done.iter().all(|d| d.1 == BLOCK as i32), "{done:?}");
    for i in 0..N {
        let from = (N - 1 - i) * BLOCK;
        assert!(
            got[i * BLOCK..(i + 1) * BLOCK] == contents[from..from + BLOCK],
            "slot {i}"
        );
    }
    assert_no_runtime();
}

#[test]
fn a_vectored_read_fills_three_iovecs_in_order() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let contents: Vec<u8> = (0..400).map(byte).collect();
    let file = Temp::new("readv", &contents);
    let mut parts = [vec![0u8; 100], vec![0u8; 60], vec![0u8; 140]];
    let iov: Vec<libc::iovec> = parts
        .iter_mut()
        .map(|p| libc::iovec {
            iov_base: p.as_mut_ptr().cast(),
            iov_len: p.len(),
        })
        .collect();
    let e = Entry::readv(file.fd(), iov.as_ptr(), 3, 50).user_data(9);
    // SAFETY: `iov` and the parts it names are not touched, and `file` stays open, until the
    // completion is taken.
    unsafe { ring.push(&e) }.expect("room");
    assert_eq!(reap(&mut ring, 1), [(9, 300)]);
    assert!(parts[0][..] == contents[50..150]);
    assert!(parts[1][..] == contents[150..210]);
    assert!(parts[2][..] == contents[210..350]);
    assert_no_runtime();
}

#[test]
fn fsync_and_fdatasync_complete_with_zero() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let file = Temp::new("sync", b"some bytes to flush");
    for (id, datasync) in [(1, true), (2, false)] {
        // SAFETY: the entry names no memory, and `file` stays open until the `reap` below.
        unsafe { ring.push(&Entry::fsync(file.fd(), datasync).user_data(id)) }.expect("room");
        assert_eq!(reap(&mut ring, 1), [(id, 0)]);
    }
    assert_no_runtime();
}

#[test]
fn a_full_queue_answers_sq_full_and_loses_nothing_at_any_size() {
    let file = file_256();
    // One slot, a few, and the most the kernel gives (the request is clamped to it).
    for entries in [1, 2, 3, 8, 64, u32::MAX] {
        for sqe128 in [false, true] {
            let Some(mut ring) = ring(entries, sqe128) else {
                continue;
            };
            assert!(
                ring.entries().is_power_of_two(),
                "{entries}: {}",
                ring.entries()
            );
            assert!(entries == u32::MAX || ring.entries() >= entries);
            fill_to_full_and_drain(&mut ring, &file, 3);
        }
    }
    assert_no_runtime();
}

#[test]
fn a_ring_of_zero_entries_is_refused() {
    let e = LocalRing::new(&LocalRingConfig::new(0)).expect_err("zero entries");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn a_64_byte_ring_refuses_a_128_byte_entry_and_queues_nothing() {
    let file = file_256();
    let Some(mut ring) = ring(8, false) else {
        return;
    };
    let cmd = Entry128::uring_cmd(file.fd(), 0, [0; 80]);
    // SAFETY: a refused push starts no operation, and the command holds no addresses.
    assert_eq!(unsafe { ring.push128(&cmd) }, Err(Push128Error::NotSqe128));
    assert_eq!(unsafe { ring.push128(&cmd) }, Err(Push128Error::NotSqe128));
    assert_eq!(ring.in_flight(), 0, "a refused push is not in flight");
    // Every slot is still free, and the ring works.
    fill_to_full_and_drain(&mut ring, &file, 2);
    assert_no_runtime();
}

#[test]
fn a_128_byte_ring_takes_uring_cmd_on_a_regular_file_and_completes_with_an_errno() {
    let file = file_256();
    let Some(mut ring) = ring(8, true) else {
        return;
    };
    let mut cmd = [0u8; 80];
    cmd.iter_mut().enumerate().for_each(|(i, b)| *b = i as u8);
    let e = Entry128::uring_cmd(file.fd(), 0xC0DE, cmd).user_data(77);
    // SAFETY: the command holds no addresses, and `file` stays open until the `reap` below.
    unsafe { ring.push128(&e) }.expect("room");
    let done = reap(&mut ring, 1);
    assert_eq!(done[0].0, 77);
    assert!(
        done[0].1 < 0,
        "a regular file has no commands: {}",
        done[0].1
    );
    assert_no_runtime();
}

#[test]
fn a_128_byte_ring_mixes_both_entry_sizes_across_many_wraps() {
    let file = file_256();
    let Some(mut ring) = ring(4, true) else {
        return;
    };
    let n = ring.entries() as usize;
    let mut slots = vec![0u8; n];
    for lap in 0..25 {
        slots.fill(0xEE);
        let base = slots.as_mut_ptr();
        for i in 0..n {
            if i % 2 == 0 {
                let e = Entry::read(file.fd(), base.wrapping_add(i), 1, (i + lap) as u64)
                    .user_data(i as u64);
                // SAFETY: the slot lies inside `slots`, untouched until the completions are taken.
                unsafe { ring.push(&e) }.expect("room");
            } else {
                let e =
                    Entry128::uring_cmd(file.fd(), lap as u32, [i as u8; 80]).user_data(i as u64);
                // SAFETY: the command holds no addresses.
                unsafe { ring.push128(&e) }.expect("room");
            }
        }
        let done = reap(&mut ring, n);
        for (i, (id, res)) in done.into_iter().enumerate() {
            assert_eq!(id, i as u64, "lap {lap}");
            if i % 2 == 0 {
                assert_eq!(res, 1, "lap {lap}: read {i}");
                assert_eq!(slots[i], byte(i + lap), "lap {lap}: read {i}");
            } else {
                assert!(res < 0, "lap {lap}: command {i} gave {res}");
            }
        }
    }
    assert_no_runtime();
}

#[test]
fn a_write_lands_at_an_offset_past_four_gibibytes() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let file = Temp::new("far", b"");
    let at = (1u64 << 33) + 5;
    let word = *b"far away";
    let e = Entry::write(file.fd(), word.as_ptr(), word.len() as u32, at).user_data(1);
    // SAFETY: `word` and `file` outlive the operation, which is reaped below.
    unsafe { ring.push(&e) }.expect("room");
    let done = reap(&mut ring, 1);
    if done[0].1 == -libc::EFBIG {
        skip::<()>("the file system has no files this large");
        return;
    }
    assert_eq!(done, [(1, word.len() as i32)]);
    let mut got = [0u8; 8];
    file.file.read_exact_at(&mut got, at).expect("read back");
    assert_eq!(got, word);
    assert_no_runtime();
}

#[test]
fn completions_dropped_early_stay_for_the_next_call_and_a_bare_wait_is_harmless() {
    let Some(mut ring) = ring(8, false) else {
        return;
    };
    // Nothing queued and nothing wanted: returns at once.
    assert_eq!(ring.submit_and_wait(0).expect("nothing to do"), 0);
    let file = file_256();
    let mut got = [0u8; 4];
    let base = got.as_mut_ptr();
    for i in 0..4 {
        let e = Entry::read(file.fd(), base.wrapping_add(i), 1, i as u64).user_data(i as u64);
        // SAFETY: the slot lies inside `got`, untouched until the completions are taken.
        unsafe { ring.push(&e) }.expect("room");
    }
    assert_eq!(ring.submit_and_wait(4).expect("enter"), 4);
    {
        let mut it = ring.completions();
        assert_eq!(it.len(), 4);
        assert!(it.next().is_some());
    }
    assert_eq!(ring.completions().len(), 3);
    assert_eq!(got, [byte(0), byte(1), byte(2), byte(3)]);
    assert_no_runtime();
}

#[test]
fn a_ring_works_on_a_thread_where_no_runtime_was_ever_started() {
    assert_no_runtime();
    thread::spawn(|| {
        let file = file_256();
        let Some(mut ring) = ring(16, false) else {
            return;
        };
        fill_to_full_and_drain(&mut ring, &file, 2);
        assert_no_runtime();
    })
    .join()
    .expect("the thread did not panic");
    assert_no_runtime();
}

#[test]
fn a_completion_queue_kept_past_its_size_loses_nothing() {
    let Some(mut ring) = ring(1, false) else {
        return;
    };
    let file = file_256();
    // Twice the completion queue's slots, none reaped until all are submitted: the kernel holds
    // the excess in its backlog until a later `submit_and_wait` makes room.
    let total = ring.completion_entries() as usize * 2;
    let mut slots = vec![0u8; total];
    let base = slots.as_mut_ptr();
    for i in 0..total {
        let e = Entry::read(file.fd(), base.wrapping_add(i), 1, i as u64).user_data(i as u64);
        // SAFETY: the slot lies inside `slots`, untouched until the completions are taken.
        unsafe { ring.push(&e) }.expect("the slot was freed by the last submit");
        ring.submit_and_wait(0).expect("submit without waiting");
    }
    let (took, mut done) = collect(&mut ring, total);
    assert_eq!(took, 0, "every entry was taken by the submits above");
    done.sort_by_key(Completion::user_data);
    let ids: Vec<u64> = done.iter().map(Completion::user_data).collect();
    assert_eq!(ids, (0..total as u64).collect::<Vec<_>>());
    assert!(done.iter().all(|c| c.result() == 1), "{done:?}");
    assert_eq!(ring.completions_dropped(), 0);
    assert!(slots.iter().enumerate().all(|(i, b)| *b == byte(i)));
    assert_no_runtime();
}

#[test]
fn a_read_past_the_end_of_a_file_completes_short_with_the_true_count() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let file = file_256();
    let (mut short, mut none) = ([0u8; 512], [0u8; 512]);
    let (a, b) = (
        Entry::read(file.fd(), short.as_mut_ptr(), 512, 200).user_data(1),
        Entry::read(file.fd(), none.as_mut_ptr(), 512, 300).user_data(2),
    );
    // SAFETY: both buffers and `file` outlive the completions, which `reap` takes below.
    unsafe {
        ring.push(&a).expect("room");
        ring.push(&b).expect("room");
    }
    assert_eq!(reap(&mut ring, 2), [(1, 56), (2, 0)]);
    assert!(
        short[..56]
            .iter()
            .enumerate()
            .all(|(i, b)| *b == byte(200 + i))
    );
    assert!(
        short[56..].iter().all(|b| *b == 0),
        "nothing past the count was written"
    );
    assert!(none.iter().all(|b| *b == 0));
    assert_no_runtime();
}

#[test]
fn a_read_on_an_invalid_descriptor_completes_with_the_errno_and_the_ring_stays_usable() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let file = file_256();
    let mut buf = [0u8; 16];
    let bad = Entry::read(-1, buf.as_mut_ptr(), 16, 0).user_data(1);
    // SAFETY: `buf` outlives the completion, which `reap` takes below; the descriptor is invalid.
    unsafe { ring.push(&bad) }.expect("room");
    assert_eq!(reap(&mut ring, 1), [(1, -libc::EBADF)]);
    assert_eq!(buf, [0u8; 16], "a refused read wrote nothing");
    assert_eq!(ring.in_flight(), 0);

    let good = Entry::read(file.fd(), buf.as_mut_ptr(), 16, 0).user_data(2);
    // SAFETY: as above, and `file` stays open until the `reap`.
    unsafe { ring.push(&good) }.expect("room");
    assert_eq!(reap(&mut ring, 1), [(2, 16)]);
    assert!(buf.iter().enumerate().all(|(i, b)| *b == byte(i)));
    assert_no_runtime();
}

#[test]
fn eight_rings_on_eight_threads_each_write_and_read_back_their_own_file() {
    assert_no_runtime();
    let workers: Vec<_> = (0..8usize)
        .map(|t| {
            thread::spawn(move || {
                let Some(mut ring) = ring(8, false) else {
                    return;
                };
                let file = Temp::new(&format!("t{t}"), b"");
                let data: Vec<u8> = (0..1024).map(|i| byte(i + t * 1000)).collect();
                let w = Entry::write(file.fd(), data.as_ptr(), 1024, 0).user_data(t as u64);
                // SAFETY: `data` and `file` outlive the completion, which `reap` takes below.
                unsafe { ring.push(&w) }.expect("room");
                assert_eq!(reap(&mut ring, 1), [(t as u64, 1024)]);

                let mut back = vec![0u8; 1024];
                let id = 100 + t as u64;
                let r = Entry::read(file.fd(), back.as_mut_ptr(), 1024, 0).user_data(id);
                // SAFETY: `back` and `file` outlive the completion, which `reap` takes below.
                unsafe { ring.push(&r) }.expect("room");
                assert_eq!(reap(&mut ring, 1), [(id, 1024)]);
                assert!(back == data, "thread {t} read back another thread's bytes");
                fill_to_full_and_drain(&mut ring, &file_256(), 4);
            })
        })
        .collect();
    for w in workers {
        w.join().expect("a worker did not panic");
    }
    assert_no_runtime();
}

#[test]
fn in_flight_counts_up_on_push_and_down_on_each_completion() {
    let Some(mut ring) = ring(8, false) else {
        return;
    };
    assert_eq!(ring.in_flight(), 0);
    let file = file_256();
    let mut got = [0u8; 3];
    let base = got.as_mut_ptr();
    for i in 0..3 {
        let e = Entry::read(file.fd(), base.wrapping_add(i), 1, i as u64).user_data(i as u64);
        // SAFETY: the slot lies inside `got`, untouched until the completions are taken.
        unsafe { ring.push(&e) }.expect("room");
        assert_eq!(ring.in_flight(), i as u32 + 1);
    }
    assert_eq!(ring.submit_and_wait(3).expect("enter"), 3);
    assert_eq!(
        ring.in_flight(),
        3,
        "a completion not yet taken is still in flight"
    );
    {
        let mut it = ring.completions();
        assert!(it.next().is_some());
    }
    assert_eq!(ring.in_flight(), 2);
    assert_eq!(ring.completions().count(), 2);
    assert_eq!(ring.in_flight(), 0);
    assert_no_runtime();
}

/// One 16-byte read on `ring`, and its completion.
fn one_read(ring: &mut LocalRing, file: &Temp) -> Completion {
    let mut buf = [0u8; 16];
    let e = Entry::read(file.fd(), buf.as_mut_ptr(), 16, 0).user_data(5);
    // SAFETY: `buf` and `file` outlive the completion, which `collect` takes below.
    unsafe { ring.push(&e) }.expect("room");
    let (_, done) = collect(ring, 1);
    assert!(buf.iter().enumerate().all(|(i, b)| *b == byte(i)));
    done[0]
}

#[test]
fn a_32_byte_completion_ring_reads_results_as_before_and_a_plain_read_has_no_extra_bytes() {
    let file = file_256();
    for sqe128 in [false, true] {
        let cfg = LocalRingConfig::new(4).sqe128(sqe128).cqe32(true);
        let Some(mut ring) = ring_cfg(cfg) else {
            continue;
        };
        // Wraps of the completion queue with 32-byte slots: a wrong stride shows as a wrong
        // user data or result.
        fill_to_full_and_drain(&mut ring, &file, 6);
        let c = one_read(&mut ring, &file);
        assert_eq!((c.user_data(), c.result()), (5, 16));
        assert_eq!(c.big_cqe(), [0, 0]);
    }
    assert_no_runtime();
}

#[test]
fn a_ring_without_32_byte_completions_answers_zero_for_the_extra_bytes() {
    let Some(mut ring) = ring(4, false) else {
        return;
    };
    let file = file_256();
    let c = one_read(&mut ring, &file);
    assert_eq!((c.user_data(), c.result()), (5, 16));
    assert_eq!(c.big_cqe(), [0, 0]);
    assert_no_runtime();
}
