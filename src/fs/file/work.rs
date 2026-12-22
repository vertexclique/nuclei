//! A file's calls in flight and how they are made: a job of the blocking
//! pool, or an operation on the ring of the shard whose thread asks; and the
//! buffers of the pool they read into and write from.
//!
//! Every call names exactly the bytes it moves: a read the range of its
//! buffer it fills, a write the bytes its buffer holds. A call into a buffer
//! of the pool for a task's own memory (a positional call, or any call on a
//! file opened for direct IO) mirrors that memory's place in its page, so
//! the kernel finds the alignment the task's memory has.

use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::future::Future;
use std::io;

use super::FileIo;
use crate::buf::owned::OwnedBuf;
use crate::buf::{LARGEST, PoolBuf, with_pool};
use crate::fs::call::{self, FileOutcome, KeptAppendEnd, KeptWriteEnd, SlotJob};
use crate::io::raw::Raw;
use crate::io::side::After;
use crate::io::sys;
use crate::rt::counters::tally;
use crate::rt::task::Task;

/// The page a task's memory is mirrored within, for the kernel's alignment
/// rules of direct IO (which never ask for more than a page of memory).
pub(super) const PAGE: usize = 4096;

/// A file's call in flight: a job of the blocking pool, or a call that ends
/// in a slot (an operation on the ring of the shard whose thread issued it,
/// or a write the pool makes).
///
/// Its IO is counted for `stats` where its end is taken: a read the pool made
/// by its job's poll, a write the pool made by the write's own count (see
/// [`Writing`]), and a ring's call as the kernel completes it.
pub(super) enum Work<T> {
    Pool(Task<T>),
    Slot(SlotJob<T>),
}

impl<T> Work<T>
where
    T: Ended + call::End,
{
    /// The call's end once it came, its error counted for `stats`. Kept out of line: inlined, its
    /// size costs a read the page cache answers, which makes no call, registers and spills.
    #[inline(never)]
    pub(super) fn poll(&mut self, waker: &Waker) -> Poll<T> {
        let end = match self {
            Work::Pool(task) => poll_task(task, waker),
            Work::Slot(job) => job.poll(waker),
        };
        if let Poll::Ready(end) = &end
            && let Some(err) = end.error()
        {
            crate::rt::counters::io_error(err);
        }
        end
    }

    /// Whether the blocking pool makes the call, whose bytes its poll counts.
    #[inline(always)]
    pub(super) fn pooled(&self) -> bool {
        matches!(self, Work::Pool(_))
    }
}

/// The bytes a write the pool makes takes, kept for `stats`: none, and no
/// room, without the `io-stats` feature.
#[cfg(feature = "io-stats")]
pub(super) type Counted = usize;
#[cfg(not(feature = "io-stats"))]
#[derive(Clone, Copy)]
pub(super) struct Counted;

/// What a write of `bytes` keeps for `stats`: 0 for a ring's, whose bytes are
/// counted as the kernel completes it.
#[inline(always)]
pub(super) fn counted(bytes: usize) -> Counted {
    #[cfg(feature = "io-stats")]
    return bytes;
    #[cfg(not(feature = "io-stats"))]
    {
        let _ = bytes;
        Counted
    }
}

/// A write the pool made ended, `bytes` its count: counted, unless it failed.
#[inline(always)]
pub(super) fn tally_write(bytes: Counted, ok: bool) {
    #[cfg(feature = "io-stats")]
    if bytes > 0 && ok && tally::counting() {
        tally::add_write(bytes);
    }
    #[cfg(not(feature = "io-stats"))]
    let _ = (bytes, ok);
}

/// A read the pool made (`pooled`) ended with `result`, of the `bytes` it
/// holds: counted. A ring's read is counted as the kernel completed it.
#[inline(always)]
pub(super) fn tally_read<T>(pooled: bool, result: &io::Result<T>, bytes: fn(&T) -> usize) {
    if pooled
        && tally::counting()
        && let Ok(read) = result
    {
        tally::add_read(bytes(read));
    }
}

impl<T> Work<T> {
    /// Lets the call run to its end with nobody to take it: a job of the
    /// pool is detached (dropped, one not started would be cancelled), a
    /// call that ends in a slot goes on by itself.
    pub(super) fn let_go(self) {
        match self {
            Work::Pool(task) => task.detach(),
            Work::Slot(job) => drop(job),
        }
    }
}

/// The end of a file's call: its result, alone or with the task's buffer.
pub(super) trait Ended {
    fn error(&self) -> Option<&io::Error>;
}

impl<T> Ended for io::Result<T> {
    fn error(&self) -> Option<&io::Error> {
        self.as_ref().err()
    }
}

impl<T> Ended for (io::Result<T>, OwnedBuf) {
    fn error(&self) -> Option<&io::Error> {
        self.0.as_ref().err()
    }
}

impl<T> Ended for (io::Result<T>, Option<PoolBuf>) {
    fn error(&self) -> Option<&io::Error> {
        self.0.as_ref().err()
    }
}

/// A read job at the cursor, into a buffer of the pool.
pub(super) struct Job<T> {
    pub(super) task: Work<io::Result<T>>,
    /// Where it reads, the epoch and the generation it read in.
    pub(super) at: u64,
    pub(super) epoch: u64,
    pub(super) generation: u64,
}

/// A read job at the cursor into a task's own buffer, which comes back
/// with the result.
pub(super) struct LentRead {
    pub(super) task: Work<(io::Result<usize>, OwnedBuf)>,
    pub(super) at: u64,
    pub(super) epoch: u64,
    pub(super) generation: u64,
    /// What the buffer held before: the read's bytes come after.
    pub(super) from: usize,
}

/// The cursor write in flight.
///
/// Each carries the bytes it writes when the blocking pool makes the call, 0
/// for a ring's, whose bytes are counted as the kernel completes it.
pub(super) enum Writing {
    /// From a buffer of the pool.
    Pool(Work<io::Result<()>>, Counted),
    /// From a task's own buffer, which comes back with the result.
    Lent(Work<(io::Result<()>, OwnedBuf)>, Counted),
    /// At the end of a file opened to append, ending with the file's offset
    /// after it.
    Append(Work<io::Result<u64>>, Counted),
    /// As `Append`, from a task's own buffer.
    AppendLent(Work<(io::Result<u64>, OwnedBuf)>, Counted),
    /// From a buffer of the pool, which comes back with the result (see
    /// `landed`).
    Kept(Work<KeptWriteEnd>, Counted),
    /// As `Append`, from a buffer of the pool that comes back.
    AppendKept(Work<KeptAppendEnd>, Counted),
}

/// A write from a task's own buffer, from its submission until its task
/// takes the buffer back.
#[derive(Default)]
pub(super) enum Lent {
    #[default]
    None,
    /// In flight, its task waiting.
    Out,
    /// Done, for its task to take.
    Done(io::Result<()>, OwnedBuf),
    /// In flight, its task gone: the buffer is dropped when it lands.
    Orphan,
}

/// Writes all of a task's `buf` from its `from`th byte at `at` on, every
/// buffer of a vectored write in turn.
pub(crate) fn pwrite_owned(fd: Raw, buf: &mut OwnedBuf, from: usize, at: u64) -> io::Result<()> {
    let Some(bufs) = buf.vectored_mut() else {
        return sys::pwrite_all(fd, buf.rest_from(from), at);
    };
    let (len, mut done) = (bufs.len(), from);
    while done < len {
        let n = sys::pwritev(fd, bufs.write_iovecs(done), at + (done - from) as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        done += n;
    }
    Ok(())
}

/// Reads at `at` into the spare capacity of a task's `buf`, after the bytes
/// it holds (of a vectored read, into each buffer's room in order, in one
/// call), and answers how many bytes came.
pub(crate) fn pread_owned(fd: Raw, buf: &mut OwnedBuf, at: u64) -> io::Result<usize> {
    let result = match buf.vectored_mut() {
        Some(bufs) => sys::preadv(fd, bufs.read_iovecs(), at),
        None => sys::pread_uninit(fd, buf.spare_capacity_mut(), at),
    };
    if let Ok(n) = result {
        // SAFETY: the kernel wrote the first `n` bytes of the spare capacity
        // (of a vectored read, its rooms in order).
        unsafe { buf.add_len(n) };
    }
    result
}

/// Writes all of a task's `buf` at the end of a file opened to append, and
/// answers where the file's offset is after it.
fn append_owned(fd: Raw, buf: &mut OwnedBuf) -> io::Result<u64> {
    let Some(bufs) = buf.vectored_mut() else {
        return sys::append_all(fd, buf);
    };
    #[cfg(unix)]
    {
        // One `writev` a call: each lands whole at the file's end.
        let (len, mut done) = (bufs.len(), 0);
        while done < len {
            let n = sys::writev(fd, bufs.write_iovecs(done))?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            done += n;
        }
        sys::seek(fd, None)
    }
    // A file on Windows has no vectored write: a write each, in order.
    #[cfg(windows)]
    {
        let (len, mut done, mut end) = (bufs.len(), 0, 0);
        while done < len {
            let rest = bufs.rest_from(done);
            end = sys::append_all(fd, rest)?;
            done += rest.len();
        }
        Ok(end)
    }
}

#[inline]
pub(super) fn poll_task<T>(task: &mut Task<T>, waker: &Waker) -> Poll<T> {
    Pin::new(task).poll(&mut Context::from_waker(waker))
}

/// A buffer of this thread's pool of at least `len` bytes (or of its largest
/// class), or the file waits for one.
#[inline]
pub(super) fn buffer(len: usize, after: &mut After) -> Option<PoolBuf> {
    let buf = with_pool(|pool| pool.and_then(|p| p.get(len)));
    if buf.is_none() {
        after.set_starved();
    }
    buf
}

/// The most bytes one call on a file opened for direct IO moves through a
/// buffer of the pool: the largest power of two within a quarter of what
/// the pool may hold, so the buffer always fits beside others.
fn direct_bound(cap: usize) -> usize {
    match cap / 4 {
        0 => LARGEST,
        quarter => (1usize << quarter.ilog2()).max(LARGEST),
    }
}

/// How many of `len` bytes the first call takes when a call may move at most
/// `bound`: all of them when they fit; else the remainder past a multiple of
/// `bound` first, so a length the kernel refuses is refused at once, and
/// every later call moves `bound` bytes from an offset as aligned as the
/// caller's.
fn first_part(len: usize, bound: usize) -> usize {
    if len <= bound {
        return len;
    }
    match len % bound {
        0 => bound,
        rest => rest,
    }
}

/// A buffer of this thread's pool for a call of up to `len` bytes of a
/// task's memory at `addr`, and how many bytes the call moves: with
/// `direct`, the bytes start in the buffer where `addr` lies in its page
/// (see [`PAGE`]) and the call moves all `len` bytes (or a first part of
/// them past what one buffer may hold); else from the buffer's start, up to
/// a buffer of the pool's largest class. `None` while the pool has no room:
/// `waker` is woken once a buffer comes back.
pub(crate) fn bounce(
    len: usize,
    addr: usize,
    direct: bool,
    waker: &Waker,
) -> Option<(PoolBuf, usize, usize)> {
    let shift = if direct { addr % PAGE } else { 0 };
    with_pool(|pool| {
        let pool = pool?;
        let want = if direct {
            first_part(len, direct_bound(pool.cap()))
        } else {
            len.min(LARGEST)
        };
        // Classes below a page are aligned to a cache line only: a mirrored
        // call takes a page-aligned one.
        let size = if direct {
            (want + shift).max(PAGE)
        } else {
            want
        };
        let buf = if pool.could_hold_whole(size) {
            pool.get_whole(size)
        } else {
            pool.get(size)
        };
        let Some(buf) = buf else {
            pool.wait_for_return(waker.clone());
            return None;
        };
        // vertexia: a pool too small to hold a page mirrors nothing; such a
        // pool cannot serve direct IO's alignment anyway.
        let shift = if buf.capacity() > shift { shift } else { 0 };
        let n = want.min(buf.capacity() - shift);
        Some((buf, shift, n))
    })
}

impl FileIo {
    /// Whether this thread's calls go to its shard's ring.
    #[cfg(ring)]
    #[inline]
    pub(super) fn on_ring(&self) -> bool {
        #[cfg(test)]
        return !self.on_pool.load(core::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        true
    }

    /// A read at `at` into `len` bytes of `buf` from `from`.
    #[inline]
    pub(super) fn submit_read(
        &self,
        buf: PoolBuf,
        from: usize,
        len: usize,
        at: u64,
    ) -> Work<io::Result<PoolBuf>> {
        #[cfg(ring)]
        let buf = match self.on_ring() {
            true => match crate::fs::ring::read(&self.fd, at, buf, from, len) {
                Ok(job) => return Work::Slot(job),
                Err(buf) => buf,
            },
            false => buf,
        };
        let fd = self.fd.clone();
        let mut buf = buf;
        Work::Pool(crate::runtime::spawn_blocking(move || {
            let end = (from + len).min(buf.capacity());
            let n = sys::pread(fd.raw(), &mut buf.spare()[from..end], at)?;
            buf.set_filled_at(from, n);
            Ok(buf)
        }))
    }

    /// A write of the bytes `buf` holds at `at`, whole: for a positional
    /// write, and the cursor's on a file not opened to append. A write the
    /// pool makes wakes `waker` when it ends, and comes with its bytes to
    /// count (see [`Writing`]).
    #[inline]
    pub(super) fn submit_pwrite(
        &self,
        buf: PoolBuf,
        at: u64,
        waker: &Waker,
    ) -> (Work<io::Result<()>>, Counted) {
        #[cfg(ring)]
        let buf = match self.on_ring() {
            true => match crate::fs::ring::write(&self.fd, at, buf) {
                Ok(job) => return (Work::Slot(job), counted(0)),
                Err(buf) => buf,
            },
            false => buf,
        };
        let fd = self.fd.clone();
        let bytes = counted(buf.filled().len());
        let work = Work::Slot(call::write_on_pool(
            move || FileOutcome::Write(sys::pwrite_all(fd.raw(), buf.filled(), at)),
            waker,
        ));
        (work, bytes)
    }

    /// The cursor's write of `buf` at `at`, or at the end of a file opened
    /// to append; a write the pool makes wakes `waker` when it ends.
    #[inline]
    pub(super) fn submit_write(&self, buf: PoolBuf, at: u64, waker: &Waker) -> Writing {
        if self.append {
            let fd = self.fd.clone();
            let bytes = counted(buf.filled().len());
            let work = Work::Slot(call::write_on_pool(
                move || FileOutcome::Append(sys::append_all(fd.raw(), buf.filled())),
                waker,
            ));
            return Writing::Append(work, bytes);
        }
        let (work, bytes) = self.submit_pwrite(buf, at, waker);
        Writing::Pool(work, bytes)
    }

    /// As [`submit_write`](Self::submit_write), the buffer coming back with
    /// the write's end.
    pub(super) fn submit_write_kept(&self, buf: PoolBuf, at: u64, waker: &Waker) -> Writing {
        if self.append {
            let fd = self.fd.clone();
            let bytes = counted(buf.filled().len());
            let work = Work::Slot(call::write_on_pool(
                move || {
                    let result = sys::append_all(fd.raw(), buf.filled());
                    FileOutcome::AppendKept(result, buf)
                },
                waker,
            ));
            return Writing::AppendKept(work, bytes);
        }
        #[cfg(ring)]
        let buf = match self.on_ring() {
            true => match crate::fs::ring::write_kept(&self.fd, at, buf) {
                Ok(job) => return Writing::Kept(Work::Slot(job), counted(0)),
                Err(buf) => buf,
            },
            false => buf,
        };
        let fd = self.fd.clone();
        let bytes = counted(buf.filled().len());
        #[cfg(test)]
        let fails = self
            .fail_writes
            .try_update(
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
                |n| n.checked_sub(1),
            )
            .is_ok();
        let work = Work::Slot(call::write_on_pool(
            move || {
                #[cfg(test)]
                if fails {
                    return FileOutcome::WriteKept(Err(io::Error::other("write refused")), buf);
                }
                let result = sys::pwrite_all(fd.raw(), buf.filled(), at);
                FileOutcome::WriteKept(result, buf)
            },
            waker,
        ));
        Writing::Kept(work, bytes)
    }

    /// A read at `at` into the spare capacity of the task's buffer in `held`,
    /// after the bytes it holds; the buffer goes with the call. A ring's call
    /// wakes `waker` when it ends, however soon; the pool's job wakes the
    /// waker it is polled with. Kept out of line for the same reason as [`Work::poll`].
    #[inline(never)]
    pub(super) fn submit_read_owned(
        &self,
        held: &mut Option<OwnedBuf>,
        at: u64,
        waker: &Waker,
    ) -> Work<(io::Result<usize>, OwnedBuf)> {
        #[cfg(ring)]
        if self.on_ring()
            && let Some(job) = crate::fs::ring::read_lent(&self.fd, at, held, waker)
        {
            return Work::Slot(job);
        }
        #[cfg(not(ring))]
        let _ = waker;
        let fd = self.fd.clone();
        // An empty `held` (the caller hands its buffer in) reads into none.
        let mut buf = match held.take().unwrap_or_default() {
            OwnedBuf::Vec(mut vec) => {
                return Work::Pool(crate::runtime::spawn_blocking(move || {
                    let result = sys::pread_uninit(fd.raw(), vec.spare_capacity_mut(), at);
                    if let Ok(n) = result {
                        // SAFETY: the kernel wrote the first `n` bytes of the
                        // spare capacity.
                        unsafe { vec.set_len(vec.len() + n) };
                    }
                    (result, OwnedBuf::Vec(vec))
                }));
            }
            other => other,
        };
        Work::Pool(crate::runtime::spawn_blocking(move || {
            let result = pread_owned(fd.raw(), &mut buf, at);
            (result, buf)
        }))
    }

    /// A write of all of a task's `buf` at `at`: for a positional write, and
    /// the cursor's on a file not opened to append. A write the pool makes
    /// wakes `waker` when it ends, and comes with its bytes to count (see
    /// [`Writing`]).
    #[inline]
    pub(super) fn submit_pwrite_owned(
        &self,
        buf: OwnedBuf,
        at: u64,
        waker: &Waker,
    ) -> (Work<(io::Result<()>, OwnedBuf)>, Counted) {
        #[cfg(ring)]
        let buf = match self.on_ring() {
            true => match crate::fs::ring::write_lent(&self.fd, at, buf) {
                Ok(job) => return (Work::Slot(job), counted(0)),
                Err(buf) => buf,
            },
            false => buf,
        };
        let fd = self.fd.clone();
        let bytes = counted(buf.len());
        let work = Work::Slot(call::write_on_pool(
            move || {
                let mut buf = buf;
                let result = pwrite_owned(fd.raw(), &mut buf, 0, at);
                FileOutcome::WriteLent(result, buf)
            },
            waker,
        ));
        (work, bytes)
    }

    /// The cursor's write of all of a task's `buf` at `at`, or at the end of
    /// a file opened to append; a write the pool makes wakes `waker` when it
    /// ends.
    #[inline]
    pub(super) fn submit_write_owned(&self, buf: OwnedBuf, at: u64, waker: &Waker) -> Writing {
        if self.append {
            let fd = self.fd.clone();
            let bytes = counted(buf.len());
            let work = Work::Slot(call::write_on_pool(
                move || {
                    let mut buf = buf;
                    let result = append_owned(fd.raw(), &mut buf);
                    FileOutcome::AppendLent(result, buf)
                },
                waker,
            ));
            return Writing::AppendLent(work, bytes);
        }
        let (work, bytes) = self.submit_pwrite_owned(buf, at, waker);
        Writing::Lent(work, bytes)
    }
}
