//! A handle's owned calls at the cursor: a read into the caller's buffer and
//! a write from it, each giving the buffer back with its result. The kernel
//! reads into or writes from the caller's memory itself; only bytes read
//! ahead are copied in.

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
use core::any::TypeId;
use core::future::{Future, poll_fn};
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
use core::mem::MaybeUninit;
use core::pin::Pin;
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
use core::sync::atomic::Ordering;
use core::task::{Context, Poll, Waker};
use std::io;
use std::sync::Arc;

use super::work::{LentRead, tally_read};
use super::{FileHooks, FileIo, deferred};
use crate::buf::owned::{IoBuf, IoBufMut, OwnedBuf};
use crate::io::side::After;

/// What [`FileIo::read_now`] did.
#[cfg_attr(
    not(all(target_os = "linux", target_pointer_width = "64")),
    allow(dead_code, reason = "only a page cache asked first is tried")
)]
pub(crate) enum ReadNow {
    /// The read ended with `.0` bytes in the buffer.
    Read(usize),
    /// It is [`FileIo::read_owned`]'s to make, which does not ask the page
    /// cache for it again.
    Tried,
    /// It is [`FileIo::read_owned`]'s to make.
    Not,
}

impl FileIo {
    /// A read at the cursor into the spare capacity of `buf` that needs
    /// nothing of the file's state but its cursor, made before anything is
    /// built to wait with: the state is free, no write goes before the read,
    /// nothing was read ahead, and the page cache has the bytes.
    #[inline(always)]
    pub(crate) fn read_now<B>(self: &Arc<Self>, buf: &mut B) -> ReadNow
    where
        B: IoBufMut,
    {
        let (init, total) = (buf.bytes_init(), buf.bytes_total());
        if init == total {
            return ReadNow::Read(0);
        }
        // The runtime's own form may be the buffers of a vectored call, whose
        // room is not one slice.
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        if init < total && TypeId::of::<B>() != TypeId::of::<OwnedBuf>() {
            // SAFETY: the buffer's memory holds `total` bytes, writable past
            // the `init` that hold data, and is not used otherwise meanwhile.
            let spare = unsafe {
                core::slice::from_raw_parts_mut(
                    buf.stable_mut_ptr().add(init).cast::<MaybeUninit<u8>>(),
                    total - init,
                )
            };
            let now = self.read_spare(spare);
            if let ReadNow::Read(n) = now {
                // SAFETY: the kernel wrote `n` bytes of the spare capacity,
                // after the `init` that hold data.
                unsafe { buf.set_init(init + n) };
            }
            return now;
        }
        ReadNow::Not
    }

    /// [`read_now`](Self::read_now) into `spare`: one function for every type
    /// of buffer.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[inline(never)]
    fn read_spare(self: &Arc<Self>, spare: &mut [MaybeUninit<u8>]) -> ReadNow {
        if !self.reads_cached() {
            return ReadNow::Not;
        }
        let hooks = FileHooks { io: self };
        let read = |st: &mut super::FileState| {
            // A cache not to be asked now leaves the read as it was: asked again by then, it
            // may answer.
            if !st.writes_idle() || st.ahead.is_some() || st.cache != super::cached::Cache::Try {
                return ReadNow::Not;
            }
            // Read before the call, as in `poll_read_owned`.
            let generation = self.generation();
            let super::cached::Now::Read(n) =
                super::cached::read_spare(self.fd.raw(), spare, st.cursor, &mut st.cache)
            else {
                return ReadNow::Tried;
            };
            let result = Ok(n);
            tally_read(true, &result, |n| *n);
            // The state was held all along: only the generation may have
            // moved on. The bytes do not count then.
            if generation != self.generation() {
                return ReadNow::Not;
            }
            st.cursor += n as u64;
            // What `FileHooks::releasing` publishes: the cursor moved, and
            // whether bytes are unsent did not change.
            self.cursor.store(st.cursor, Ordering::Release);
            ReadNow::Read(n)
        };
        // SAFETY: the state is a side every hold of which goes through its word, from the
        // file's making on (`FileIo::new`: `Side::new`).
        let now = unsafe { self.state.with_free(&hooks, read) };
        now.unwrap_or(ReadNow::Not)
    }

    /// Reads at the cursor into the spare capacity of `buf`, after the bytes
    /// it holds, and gives it back with the read's result. The job reads
    /// into `buf` itself (bytes read ahead are copied in instead). `tried`:
    /// the page cache was asked for this read already.
    pub(crate) fn read_owned<B>(self: &Arc<Self>, buf: B, tried: bool) -> ReadOwned<'_, B>
    where
        B: IoBufMut,
    {
        ReadOwned {
            io: self,
            held: Some(OwnedBuf::filled(buf)),
            job: ManuallyDrop::new(None),
            tried,
            buf: PhantomData,
        }
    }

    /// The read's own end wakes its task (the ring's slot or the pool's job
    /// holds the task's waker), so the task waits with the file's waiters,
    /// woken as any job ends, only while a write it waits for is in flight.
    fn poll_read_owned(
        self: &Arc<Self>,
        cx: &mut Context<'_>,
        held: &mut Option<OwnedBuf>,
        job: &mut Option<LentRead>,
        tried: &mut bool,
    ) -> Poll<io::Result<usize>> {
        if held.as_ref().is_some_and(|b| b.len() == b.capacity()) {
            return Poll::Ready(Ok(0));
        }
        // Only a file whose page cache is asked first looks at it.
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let _ = tried;
        let waker = cx.waker();
        let mut after = After::default();
        let hooks = FileHooks { io: self };
        let out = self.state.poll(&mut after, waker, &hooks, |st, after| {
            loop {
                if let Some(lent) = job.as_mut() {
                    let pooled = lent.task.pooled();
                    let (result, mut buf) = match lent.task.poll(waker) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(out) => out,
                    };
                    tally_read(pooled, &result, |n| *n);
                    let (at, epoch, generation, from) =
                        (lent.at, lent.epoch, lent.generation, lent.from);
                    *job = None;
                    if !st.counts(self, at, epoch, generation) {
                        // Another read, a write, a seek or a positional
                        // write's end moved on meanwhile: read again where
                        // the cursor is.
                        buf.truncate(from);
                        *held = Some(buf);
                        continue;
                    }
                    *held = Some(buf);
                    if let Ok(n) = result {
                        st.cursor += n as u64;
                        // Bytes read ahead at the old cursor.
                        if let Some(ahead) = st.ahead.take() {
                            after.drop_buf(ahead);
                        }
                        // The job read ahead into the cache: the next read
                        // tries it again.
                        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                        if st.cache == super::cached::Cache::Cold {
                            st.cache = super::cached::Cache::Try;
                        }
                    }
                    return Poll::Ready(result);
                }
                // A read sees every byte written before it: a write in flight
                // wakes the file's waiters as it ends, and the task waits with
                // them, registered before the write is looked at.
                if !st.writes_idle() {
                    self.waiters.register(waker);
                    let file = Waker::from(Arc::clone(self));
                    if st.poll_writes(self, &file, after).is_pending() {
                        return Poll::Pending;
                    }
                }
                let Some(buf) = held.as_mut() else {
                    return Poll::Ready(Err(io::Error::other("the read lost its buffer")));
                };
                st.drop_stale_ahead(self, after);
                if let Some(ahead) = st.ahead.as_mut().filter(|a| !a.is_empty()) {
                    let n = crate::buf::append_spare(ahead.filled(), buf);
                    ahead.consume(n);
                    st.consumed(n, after);
                    return Poll::Ready(Ok(n));
                }
                let (at, from) = (st.cursor, buf.len());
                // Read before the call, so a positional write that ends
                // while it runs is seen to have.
                let generation = self.generation();
                // Bytes the page cache has go into the buffer at once, with
                // no job; they count as a job's would.
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                if !core::mem::take(tried)
                    && self.reads_cached()
                    && let super::cached::Now::Read(n) =
                        super::cached::read(self.fd.raw(), buf, at, &mut st.cache)
                {
                    let result = Ok(n);
                    tally_read(true, &result, |n| *n);
                    if !st.counts(self, at, st.epoch, generation) {
                        buf.truncate(from);
                        continue;
                    }
                    st.cursor += n as u64;
                    if let Some(ahead) = st.ahead.take() {
                        after.drop_buf(ahead);
                    }
                    return Poll::Ready(result);
                }
                let task = self.submit_read_owned(held, at, waker);
                let pooled = task.pooled();
                *job = Some(LentRead {
                    task,
                    at,
                    epoch: st.epoch,
                    generation,
                    from,
                });
                // A ring's call has its waker already, which its end wakes
                // however soon it comes: only the pool's job is polled now.
                if !pooled {
                    return Poll::Pending;
                }
            }
        });
        after.run();
        out
    }

    /// Writes all of `buf` at the cursor, after the writes before it, and
    /// gives it back with its length. The job writes from `buf` itself.
    pub(crate) async fn write_owned<B>(self: &Arc<Self>, buf: B) -> (io::Result<usize>, B)
    where
        B: IoBuf,
    {
        let mut op = WriteOwned {
            io: self,
            held: Some(OwnedBuf::written(buf)),
            out: false,
        };
        let result = poll_fn(|cx| op.poll(cx)).await;
        (result, op.held.take().unwrap_or_default().into_written())
    }
}

/// A read into a caller's buffer at the cursor ([`FileIo::read_owned`]).
/// Dropped with a job in flight, the job is cancelled, or its result thrown
/// away: the cursor moves only when a result is taken. A read that ended has
/// no job, and its drop is a look at that and nothing more.
pub(crate) struct ReadOwned<'a, B> {
    io: &'a Arc<FileIo>,
    held: Option<OwnedBuf>,
    job: ManuallyDrop<Option<LentRead>>,
    /// The page cache was asked for the read already, and is not asked again
    /// before the read goes to a job.
    tried: bool,
    buf: PhantomData<fn() -> B>,
}

impl<B> Future for ReadOwned<'_, B>
where
    B: IoBufMut,
{
    type Output = (io::Result<usize>, B);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let result = core::task::ready!(this.io.poll_read_owned(
            cx,
            &mut this.held,
            &mut this.job,
            &mut this.tried,
        ));
        Poll::Ready((result, this.held.take().unwrap_or_default().into_filled()))
    }
}

impl<B> Drop for ReadOwned<'_, B> {
    #[inline]
    fn drop(&mut self) {
        if self.job.is_some() {
            // SAFETY: taken once, here; the field is never used after.
            drop_cold(unsafe { ManuallyDrop::take(&mut self.job) });
        }
    }
}

/// Drops `value` out of line: a read's job, when the read is dropped before
/// it ended.
#[cold]
#[inline(never)]
fn drop_cold<T>(value: T) {
    drop(value);
}

/// A write whose buffer may be out with its job. Dropped while it is, the
/// write still lands and the buffer goes with the job.
struct WriteOwned<'a> {
    io: &'a Arc<FileIo>,
    held: Option<OwnedBuf>,
    out: bool,
}

impl WriteOwned<'_> {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let held = &mut self.held;
        let poll = self.io.with_state(cx, |st, io, waker, after| {
            st.write_owned(io, held, waker, after)
        });
        self.out = self.held.is_none();
        poll
    }
}

impl Drop for WriteOwned<'_> {
    fn drop(&mut self) {
        if self.out {
            let mut after = After::default();
            self.io
                .state
                .defer(deferred::ABANDON, &mut after, &FileHooks { io: self.io });
            after.run();
        }
    }
}
