//! A synchronous io_uring ring that belongs to the thread that made it (Linux, feature `iouring`).
//!
//! [`LocalRing`] is for a caller that owns a thread and wants to drive a ring itself: it queues
//! operations with [`LocalRing::push`], hands them to the kernel and waits for completions with
//! one [`LocalRing::submit_and_wait`], and reads the results with [`LocalRing::completions`]. There
//! is no executor, no task, no waker and no thread parked on the caller's behalf: nothing of the
//! runtime is started or needed, and a program that never starts one can use it. After
//! [`LocalRing::new`] no call allocates or locks, and the only system call is the one
//! `io_uring_enter` of each `submit_and_wait` (and the one registration of
//! [`LocalRing::register_buffers`], a setup call).
//!
//! The ring is created for a single submitting thread (`IORING_SETUP_SINGLE_ISSUER`) whose
//! completion work runs inside its own `submit_and_wait` (`IORING_SETUP_DEFER_TASKRUN`), so
//! [`LocalRing`] is neither `Send` nor `Sync`: use it only on the thread that created it. It
//! asks the kernel for those two flags and `IORING_SETUP_SUBMIT_ALL`, and requires the features
//! `IORING_FEAT_SINGLE_MMAP`, `IORING_FEAT_NODROP`, `IORING_FEAT_EXT_ARG` and
//! `IORING_FEAT_FAST_POLL`; a kernel without any of them refuses [`LocalRing::new`] with
//! `ErrorKind::Unsupported`.
//!
//! An [`Entry`] is one 64-byte operation: a positional read or write, a vectored read, a read or
//! write into a buffer registered with [`LocalRing::register_buffers`], or an `fsync`. A ring made
//! with `sqe128` also takes an [`Entry128`], the 128-byte entry of `IORING_OP_URING_CMD`, through
//! [`LocalRing::push128`]; a driver that answers with 32 bytes needs a ring made with `cqe32`
//! too, and [`Completion::big_cqe`] reads the extra 16 bytes. Operations point at memory the
//! caller owns, and the kernel reads or writes it until the operation's completion is taken, so
//! [`LocalRing::push`] and [`LocalRing::push128`] are `unsafe`: each push is an operation, and
//! the memory it names must stay valid until its completion is taken.
//!
//! ```no_run
//! use std::{io, os::fd::AsRawFd};
//! use nuclei::uring::{Entry, LocalRing, LocalRingConfig};
//!
//! # fn main() -> io::Result<()> {
//! let file = std::fs::File::open("data.bin")?;
//! let mut ring = LocalRing::new(&LocalRingConfig::new(8))?;
//!
//! let mut buf = [0u8; 4096];
//! let read = Entry::read(file.as_raw_fd(), buf.as_mut_ptr(), 4096, 0).user_data(1);
//! // SAFETY: `buf` and `file` outlive the completion, which is taken below, and `buf` is not
//! // touched until then.
//! unsafe { ring.push(&read) }.map_err(io::Error::other)?;
//!
//! ring.submit_and_wait(1)?;
//! for done in ring.completions() {
//!     println!("operation {} gave {}", done.user_data(), done.result());
//! }
//! # Ok(())
//! # }
//! ```

use std::{
    io,
    mem::{offset_of, size_of},
    os::fd::RawFd,
};

pub use crate::syscore::linux::iouring::ring::queue::{Push128Error, SqFull};
use crate::syscore::linux::iouring::ring::{
    Completions, IoUringCqe, IoUringSqe, Opcode, Ring, RingConfig, Sqe, queue::Wide,
};

#[cfg(test)]
mod tests;

/// How a [`LocalRing`] is made. Start from [`LocalRingConfig::new`]; more options may follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LocalRingConfig {
    /// Submission queue slots. The kernel rounds this up to a power of two and clamps it to its
    /// own limit; [`LocalRing::entries`] says what the ring got. The completion queue gets twice
    /// as many. Zero is refused.
    pub entries: u32,
    /// Make every submission slot 128 bytes, so [`LocalRing::push128`] works. A kernel that cannot
    /// refuses the ring with an error of kind `Unsupported`.
    pub sqe128: bool,
    /// Make every completion 32 bytes, so [`Completion::big_cqe`] carries the driver's extra 16
    /// bytes. A kernel that cannot refuses the ring with an error of kind `Unsupported`.
    pub cqe32: bool,
}

impl LocalRingConfig {
    /// A ring of `entries` submission slots with 64-byte entries and 16-byte completions.
    pub fn new(entries: u32) -> Self {
        Self {
            entries,
            sqe128: false,
            cqe32: false,
        }
    }

    /// This configuration with 128-byte submission slots on or off.
    pub fn sqe128(self, on: bool) -> Self {
        Self { sqe128: on, ..self }
    }

    /// This configuration with 32-byte completions on or off.
    pub fn cqe32(self, on: bool) -> Self {
        Self { cqe32: on, ..self }
    }
}

/// An io_uring ring driven synchronously by the one thread that made it.
///
/// See the [module](self) for what it does and does not do. It is neither `Send` nor `Sync`.
/// Dropping it closes the ring but does not end an operation: before the ring is dropped,
/// [`LocalRing::in_flight`] must be 0, since the kernel may still be writing into the buffers of
/// an operation that has not completed.
#[derive(Debug)]
pub struct LocalRing {
    ring: Ring<Wide>,
    in_flight: u32,
}

impl LocalRing {
    /// Creates a ring as `cfg` says.
    ///
    /// Fails with `ErrorKind::Unsupported` when the kernel has no io_uring, lacks a feature the
    /// ring needs, or (with `sqe128` or `cqe32`) has no 128-byte entries or 32-byte completions,
    /// and with `ErrorKind::InvalidInput` when `entries` is zero.
    pub fn new(cfg: &LocalRingConfig) -> io::Result<Self> {
        Ring::<Wide>::new_strided(&RingConfig {
            sqe128: cfg.sqe128,
            cqe32: cfg.cqe32,
            ..RingConfig::new(cfg.entries)
        })
        .map(|ring| Self { ring, in_flight: 0 })
    }

    /// Submission queue slots the ring has, after the kernel rounded and clamped the request.
    pub fn entries(&self) -> u32 {
        self.ring.sq_entries()
    }

    /// Completion queue slots; keep at most this many operations unreaped, or the kernel holds
    /// the excess until the next [`LocalRing::submit_and_wait`].
    pub fn completion_entries(&self) -> u32 {
        self.ring.cq_entries()
    }

    /// Completions the kernel had to drop since the ring was made (wrapping): it had no room and
    /// no memory for them. `submit_and_wait` reports such a loss once as `EBADR`.
    pub fn completions_dropped(&self) -> u32 {
        self.ring.completions_dropped()
    }

    /// Operations pushed whose completion has not been taken yet (saturating at `u32::MAX`).
    /// It counts a push when it is accepted and a completion when [`LocalRing::completions`]
    /// yields it.
    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Registers `iovs` as fixed buffers, numbered from 0 in the order given, for
    /// [`Entry::read_fixed`] and [`Entry::write_fixed`]. The kernel pins their pages once, and
    /// keeps them until the ring is dropped. A ring takes one registration: a second is refused.
    /// Pinned pages count against `RLIMIT_MEMLOCK`; above it the kernel answers `ENOMEM`.
    /// The iovec type is `libc::iovec`.
    ///
    /// # Safety
    /// Every region must stay valid, and where it is, until the ring is dropped. While an
    /// operation on a region is in flight the caller must not access it, as for any buffer given
    /// to an operation.
    pub unsafe fn register_buffers(&self, iovs: &[libc::iovec]) -> io::Result<()> {
        // SAFETY: forwarded from the caller.
        unsafe { self.ring.register_buffers(iovs) }
    }

    /// Queues `entry`; it reaches the kernel at the next [`LocalRing::submit_and_wait`].
    ///
    /// Answers [`SqFull`] when every slot is taken, and then nothing is queued and nothing already
    /// queued is lost: submit, take the completions and push again.
    ///
    /// # Safety
    /// Every buffer, iovec array and descriptor `entry` names must stay valid (and a buffer the
    /// kernel writes untouched by anything else) until the completion of this push is taken. Each
    /// push is its own operation: pushing an entry again starts a second one with the same
    /// obligation. Dropping the ring does not end an operation (see [`LocalRing`]). A fixed
    /// buffer entry must name a buffer registered on this ring.
    pub unsafe fn push(&mut self, entry: &Entry) -> Result<(), SqFull> {
        self.ring.push(&entry.0)?;
        self.in_flight = self.in_flight.saturating_add(1);
        Ok(())
    }

    /// Queues the 128-byte `entry`; only a ring made with `sqe128` takes one.
    ///
    /// Answers [`Push128Error::NotSqe128`] on any other ring and [`Push128Error::SqFull`] when
    /// every slot is taken; nothing is queued in either case.
    ///
    /// # Safety
    /// Every buffer, iovec array and descriptor `entry` names, and every address its command
    /// carries, must stay valid for what the driver does with it (and memory the kernel writes
    /// untouched by anything else) until the completion of this push is taken. Each push is its
    /// own operation: pushing an entry again starts a second one with the same obligation.
    /// Dropping the ring does not end an operation (see [`LocalRing`]).
    pub unsafe fn push128(&mut self, entry: &Entry128) -> Result<(), Push128Error> {
        self.ring.push_wide(&entry.head, &entry.cmd_tail)?;
        self.in_flight = self.in_flight.saturating_add(1);
        Ok(())
    }

    /// Hands every queued entry to the kernel, with one `io_uring_enter`, and waits until `want`
    /// completions are ready. Returns how many entries the kernel took; when that is fewer
    /// than were queued the rest stay queued for the next call and the call did not wait. A signal
    /// that ends the wait returns `ErrorKind::Interrupted` when nothing was submitted, and
    /// otherwise the count taken: in either case fewer than `want` completions may be ready, so
    /// read [`LocalRing::completions`] for what arrived and call again. `EBUSY` and `EBADR` (see
    /// [`LocalRing::completions_dropped`]) are passed through.
    ///
    /// A `want` of 0 submits and returns without waiting for any. The ring defers its completion
    /// work to this call, so a completion is not visible to [`LocalRing::completions`] until a
    /// `submit_and_wait` has run.
    pub fn submit_and_wait(&mut self, want: u32) -> io::Result<u32> {
        self.ring.submit_and_wait(want, None)
    }

    /// The completions that are ready, read in place. The count is fixed when the call is made;
    /// the slots go back to the kernel when the iterator is dropped, finished or not, and an
    /// iterator dropped early leaves the rest for the next call.
    pub fn completions(&mut self) -> impl ExactSizeIterator<Item = Completion> + '_ {
        Reaped {
            done: self.ring.completions(),
            in_flight: &mut self.in_flight,
        }
    }
}

/// The completions of one [`LocalRing::completions`] call; each one yielded leaves the count of
/// operations in flight.
struct Reaped<'a> {
    done: Completions<'a, Wide>,
    in_flight: &'a mut u32,
}

impl Iterator for Reaped<'_> {
    type Item = Completion;

    fn next(&mut self) -> Option<Completion> {
        let (cqe, big) = self.done.next_wide()?;
        *self.in_flight = self.in_flight.saturating_sub(1);
        Some(Completion { cqe, big })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.done.size_hint()
    }
}

impl ExactSizeIterator for Reaped<'_> {}

/// One 64-byte operation for [`LocalRing::push`].
///
/// Building an entry only records addresses and touches no memory: the kernel reads or writes
/// there once the entry is pushed and until that operation's completion is taken, which is what
/// [`LocalRing::push`] makes the caller answer for.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub struct Entry(Sqe);

impl Entry {
    /// Reads up to `len` bytes into `buf` from file `offset`; `u64::MAX` reads at the file's
    /// current position. Once pushed, the operation writes up to `len` bytes at `buf`.
    pub fn read(fd: RawFd, buf: *mut u8, len: u32, offset: u64) -> Self {
        Self(Sqe::read(fd, buf, len, offset))
    }

    /// Writes `len` bytes from `buf` at file `offset`; `u64::MAX` writes at the file's current
    /// position. Once pushed, the operation reads `len` bytes at `buf`.
    pub fn write(fd: RawFd, buf: *const u8, len: u32, offset: u64) -> Self {
        Self(Sqe::write(fd, buf, len, offset))
    }

    /// Reads into `count` iovecs at `iov`, in order, from file `offset`. The iovec type is
    /// `libc::iovec`. Once pushed, the operation reads the `count` iovecs at `iov` and writes the
    /// memory each names.
    pub fn readv(fd: RawFd, iov: *const libc::iovec, count: u32, offset: u64) -> Self {
        Self(Sqe::readv(fd, iov, count, offset))
    }

    /// Flushes the file to storage: `fdatasync` when `datasync` is set, `fsync` otherwise.
    /// Completes with 0.
    pub fn fsync(fd: RawFd, datasync: bool) -> Self {
        Self(Sqe::fsync(fd, datasync))
    }

    /// Reads up to `len` bytes from file `offset` into `buf`, which must lie inside the buffer
    /// registered as number `buf_index` with [`LocalRing::register_buffers`] on the ring the
    /// entry is pushed to. Once pushed, the operation writes up to `len` bytes at `buf`.
    pub fn read_fixed(fd: RawFd, buf: *mut u8, len: u32, offset: u64, buf_index: u16) -> Self {
        Self(Sqe::read_fixed(fd, buf, len, offset, buf_index))
    }

    /// Writes `len` bytes from `buf` at file `offset`, `buf` lying inside the buffer registered as
    /// number `buf_index` with [`LocalRing::register_buffers`] on the ring the entry is pushed
    /// to. Once pushed, the operation reads `len` bytes at `buf`.
    pub fn write_fixed(fd: RawFd, buf: *const u8, len: u32, offset: u64, buf_index: u16) -> Self {
        Self(Sqe::write_fixed(fd, buf, len, offset, buf_index))
    }

    /// Sets the value this operation's completion carries back.
    pub fn user_data(self, user_data: u64) -> Self {
        Self(self.0.user_data(user_data))
    }
}

/// One 128-byte operation for [`LocalRing::push128`], on a ring made with `sqe128`.
///
/// The layout is the kernel's `io_uring_sqe` of a 128-byte entry: `head` is its first 64 bytes
/// and `cmd_tail` the 64 bytes after them.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Entry128 {
    head: IoUringSqe,
    cmd_tail: [u8; 64],
}

impl Entry128 {
    /// A passthrough command, `IORING_OP_URING_CMD`, on `fd`: the driver behind the descriptor
    /// reads `cmd_op` and the 80 bytes of `cmd`. The file or device decides what they mean, and a
    /// descriptor whose driver has no such commands completes with a negative errno. A driver
    /// that also answers with 32 bytes, as NVMe passthrough does, needs a ring made with both
    /// `sqe128` and `cqe32`; without them it completes with an errno.
    ///
    /// `cmd_op` goes to the entry's `off` field (the kernel's `cmd_op`, its low 32 bits). The 80
    /// command bytes start at byte 48 of the entry, where the 64-byte entry holds `addr3` and its
    /// padding: the first 16 bytes fill the end of `head`, the other 64 are `cmd_tail`.
    ///
    /// The command is copied into the entry. Once pushed, the driver may read or write the memory
    /// any address in `cmd` names (a device command usually carries some).
    pub fn uring_cmd(fd: RawFd, cmd_op: u32, cmd: [u8; 80]) -> Self {
        let word = |at: usize| {
            let mut w = [0u8; 8];
            w.copy_from_slice(&cmd[at..at + 8]);
            u64::from_ne_bytes(w)
        };
        let op = cmd_op.to_ne_bytes();
        let mut cmd_tail = [0u8; 64];
        cmd_tail.copy_from_slice(&cmd[16..]);
        Self {
            head: IoUringSqe {
                opcode: Opcode::UringCmd as u8,
                fd,
                // The kernel's `cmd_op` is the first 32-bit word at byte 8, and byte 12 is padding.
                off: u64::from_ne_bytes([op[0], op[1], op[2], op[3], 0, 0, 0, 0]),
                addr3: word(0),
                pad: word(8),
                ..IoUringSqe::default()
            },
            cmd_tail,
        }
    }

    /// Sets the value this operation's completion carries back.
    pub fn user_data(mut self, user_data: u64) -> Self {
        self.head.user_data = user_data;
        self
    }
}

/// The result of one finished operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    cqe: IoUringCqe,
    big: [u64; 2],
}

impl Completion {
    /// The value the operation's entry carried.
    pub fn user_data(&self) -> u64 {
        self.cqe.user_data
    }

    /// The operation's result: a byte count or descriptor on success, a negated errno on failure.
    pub fn result(&self) -> i32 {
        self.cqe.res
    }

    /// The `IORING_CQE_F_*` flags of the completion.
    pub fn flags(&self) -> u32 {
        self.cqe.flags
    }

    /// The 16 bytes after the first 16 of a 32-byte completion, as two native-endian words, on
    /// a ring made with `cqe32`; `[0, 0]` on any other ring, and for an operation that writes
    /// none.
    pub fn big_cqe(&self) -> [u64; 2] {
        self.big
    }
}

const _: () = {
    assert!(size_of::<Entry>() == 64);
    assert!(size_of::<Entry128>() == 128);
    assert!(offset_of!(Entry128, cmd_tail) == 64);
};
