//! A source's operations on its shard's ring (io_uring): how a side's
//! [`Want`] becomes a ring entry, what each operation keeps while it is in
//! flight, and how its completion becomes an [`Outcome`].
//!
//! An operation is submitted on the ring of the source's shard, by that
//! ring's own thread (a side held elsewhere kicks it), and its entry names
//! the source's file by the ring's slot, never by the descriptor (see
//! `rt::shard::ring`). Everything the entry points at (the buffer, the
//! address, the message header) lives in the operation's [`RingMem`] until
//! its completion; a lent buffer moves into it and back. A zero-copy write's
//! buffer is shared instead: each send of it holds it until its completion,
//! a zero-copy one until the kernel's notification after that.

use core::sync::atomic::Ordering;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use super::ops::{Answer, Dial, Done, Outcome, Want};
use super::write::Pinned;
use super::{Addr, Kind, Source, Target};
use crate::buf::PoolBuf;
use crate::buf::owned::OwnedBuf;
use crate::buf::spare::Spare;
use crate::io::side::{After, Hooks};
use crate::io::sys;
use crate::rt::counters::tally;
use crate::rt::shard::ring::ShardRing;
use crate::syscore::linux::iouring::ops::NOT_AN_OP;
use crate::syscore::linux::iouring::ring::Sqe;

/// An operation of a source on its shard's ring.
pub(crate) struct RingOp {
    pub(crate) source: Arc<Source>,
    /// The slot of the source's file its entry names.
    pub(crate) file: u32,
    /// The side's epoch it was submitted in.
    pub(crate) epoch: u32,
    /// The read side's.
    pub(crate) read: bool,
    pub(crate) mem: RingMem,
}

/// What an operation's entry points at, kept until its completion.
pub(crate) enum RingMem {
    Ready,
    /// A multishot poll of a side whose task receives its datagrams itself:
    /// each completion that keeps it armed is an arrival.
    ReadyMulti,
    Accept(Spare<RawAddr>),
    /// A multishot accept: `handed` connections so far; `stopping`: past
    /// the cap, a cancel of it is on its way.
    AcceptMulti {
        handed: usize,
        stopping: bool,
    },
    Recv(PoolBuf),
    /// A multishot receive: its arrivals land in the receive group's
    /// buffers. `held`: the bytes of its arrivals not given back yet;
    /// `stopping`: past the cap, or with the stream's end queued, a cancel
    /// of it is on its way; `looked`: an arrival made after the kernel armed
    /// it found no end queued (see `ShardRing::arrived`).
    RecvMulti {
        held: usize,
        stopping: bool,
        looked: bool,
    },
    /// A multishot receive of datagrams, as `RecvMulti`; its arrivals hold a
    /// header and the sender's address before the payload, the room for
    /// which the message header the kernel reads gives.
    RecvFromMulti {
        held: usize,
        stopping: bool,
        msg: RecvHdr,
    },
    RecvLent(OwnedBuf),
    RecvFrom(Spare<Msg>, PoolBuf),
    RecvLentFrom(Spare<Msg>, OwnedBuf),
    Connect(
        Dial,
        #[expect(dead_code, reason = "the kernel reads it until the completion")] Spare<RawAddr>,
    ),
    Send(PoolBuf),
    SendLent(OwnedBuf),
    SendTo(
        #[expect(dead_code, reason = "the kernel reads it until the completion")] Spare<Msg>,
        PoolBuf,
        Target,
    ),
    SendLentTo(
        #[expect(dead_code, reason = "the kernel reads it until the completion")] Spare<Msg>,
        OwnedBuf,
    ),
    /// A copied send of a zero-copy write's buffer, which it holds until its completion.
    SendPinned(#[expect(dead_code, reason = "the kernel reads it until the completion")] Pinned),
    /// A zero-copy send of a zero-copy write's buffer, before its first completion. `notified`:
    /// its notification came first, so the first completion ends it.
    SendZc {
        buf: Pinned,
        notified: bool,
    },
    /// A zero-copy send whose first completion came: it only holds the buffer, which the kernel
    /// may still read, until its notification.
    ZcHeld(#[expect(dead_code, reason = "the kernel may read it until the notification")] Pinned),
    /// A poll a runner that lost its shard submitted, cancelled by the shard's new runner, which
    /// told its side it ended (`RingMem::adopted`, `ShardRing::adopt`): it is no side's, points at
    /// no memory, and only waits for its own end, which runs on its old thread.
    Zombie,
    /// A multishot receive a runner that lost its shard submitted, cancelled by the shard's new
    /// runner, which told its side it ended (`RingMem::adopted`). Its old thread may still take
    /// bytes into the group's buffers before it sees the cancel; they go to the side as any
    /// arrival does, in order, since the kernel takes and posts each under the ring's lock. Its
    /// end is no side's. `held` and `msg` as in `RecvMulti` and `RecvFromMulti` (`msg`: a
    /// datagram receive's header).
    RecvZombie {
        held: usize,
        msg: Option<RecvHdr>,
    },
}

// Every operation of the table carries a `RingMem`: a variant added to it moves the hot path.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<RingMem>() <= 72);

/// The least a `write_zero_copy` must have left to send for its next chunk to go out zero-copy
/// (on a ring that allows it at all: `ShardRing::zc_stream`), by default: a worker's ring takes
/// its runtime's `Builder::zero_copy_threshold` instead (`ShardRing::zero_copy_min`). A smaller
/// write is copied whole, and its buffer handed back at once. Below it, pinning the
/// pages costs more than the copy it saves: on the development host's loopback (where the receive
/// path copies what a send pinned), a sweep of owned write sizes
/// measured total cycles per write above the copy's from 16 KiB to 512 KiB, level with it at
/// 1 MiB. A datagram never goes zero-copy: the same sweep from 16 KiB to 60 KiB, all UDP carries,
/// cost 30 to 50 percent more kernel cycles.
pub(crate) const SEND_ZC_MIN: usize = 1 << 20;

/// The most one zero-copy entry carries: what the kernel pins at a time is
/// bounded, and a longer write goes in several.
const SEND_ZC_CHUNK: usize = 1 << 20;

/// What a zero-copy send's first completion `res` brings its side, which goes on at once.
pub(crate) fn zc_outcome(res: i32) -> Outcome {
    Outcome::SendPinned(wrote_of(res))
}

/// The kernel's answer `res` (a count, or a negated errno) to an operation
/// that takes bytes or gives a descriptor.
#[inline]
fn answer(res: i32) -> Answer<usize> {
    match res {
        r if r == -libc::ECANCELED => Answer::Undone { not_ready: false },
        r if r == -libc::EAGAIN => Answer::Undone { not_ready: true },
        r if r < 0 => Answer::Done(Err(failed(-r))),
        r => Answer::Done(Ok(r as usize)),
    }
}

/// The [`answer`] `res` is, counted as a read when it brought bytes or the end
/// (a count, which is no error): one look at the flag, on the kernel's word.
#[inline(always)]
fn read_of(res: i32) -> Answer<usize> {
    if tally::counting() && res >= 0 {
        tally::add_read(res as usize);
    }
    answer(res)
}

/// The [`answer`] `res` is, counted as a write when it took bytes.
#[inline(always)]
fn wrote_of(res: i32) -> Answer<usize> {
    if tally::counting() && res > 0 {
        tally::add_write(res as usize);
    }
    answer(res)
}

/// The error of an operation that failed with errno `code`, counted.
fn failed(code: i32) -> io::Error {
    let err = io::Error::from_raw_os_error(code);
    crate::rt::counters::io_error(&err);
    err
}

impl RingMem {
    /// A zero-copy send's first completion came, and a notification follows: from now on the
    /// send only holds its buffer.
    pub(crate) fn hold_for_notification(&mut self) {
        if matches!(self, RingMem::SendZc { .. })
            && let RingMem::SendZc { buf, .. } = core::mem::replace(self, RingMem::Ready)
        {
            *self = RingMem::ZcHeld(buf);
        }
    }

    /// What a shard's new runner makes of this operation of the old runner's, cancelled from the
    /// new one (`ShardRing::adopt`): a poll or a multishot receive gives the zombie that stays in
    /// its place until its own end, and the end its side is told now, so it submits another;
    /// anything else comes back as it is. A one-shot operation that takes or gives bytes cannot be
    /// done again; an accept's poll is an exclusive waiter of its listener, the first of which
    /// takes each connection's wake, so a cancelled one its old thread has not ended would take
    /// them all from the new one (proofs/tla/ring/RingHandoff.tla, `adopt_accepts`).
    pub(crate) fn adopted(self, kind: Kind) -> Result<(RingMem, Outcome), RingMem> {
        // What the side is told of a receive: as its own end with the cancel would say.
        let ended = || Outcome::RecvMultiEnd {
            answer: Answer::Undone { not_ready: false },
            dry: false,
        };
        match self {
            RingMem::Ready | RingMem::ReadyMulti => {
                Ok((RingMem::Zombie, self.complete(-libc::ECANCELED, kind)))
            }
            RingMem::RecvMulti { held, .. } => {
                Ok((RingMem::RecvZombie { held, msg: None }, ended()))
            }
            RingMem::RecvFromMulti { held, msg, .. } => Ok((
                RingMem::RecvZombie {
                    held,
                    msg: Some(msg),
                },
                ended(),
            )),
            other => Err(other),
        }
    }

    /// The completion of an operation of a source of `kind`, whose kernel
    /// answer is `res`. The streams' hot ends are inline here; the rest is
    /// [`complete_rest`](Self::complete_rest).
    #[inline]
    pub(crate) fn complete(self, res: i32, kind: Kind) -> Outcome {
        match self {
            RingMem::Recv(mut buf) => {
                let answer = read_of(res);
                if let Answer::Done(Ok(n)) = answer {
                    buf.set_filled(n);
                }
                Outcome::Recv(buf, answer)
            }
            RingMem::Send(buf) => Outcome::Send(buf, wrote_of(res)),
            RingMem::SendLent(buf) => Outcome::SendLent(buf, wrote_of(res)),
            RingMem::RecvMulti { .. } | RingMem::RecvFromMulti { .. } => {
                // Arrivals were counted as they came: only the end of the stream is none.
                if res == 0 {
                    tally::read(0);
                }
                Outcome::RecvMultiEnd {
                    // A group with no buffer left gives the receive back undone.
                    answer: match res {
                        r if r == -libc::ENOBUFS => Answer::Undone { not_ready: false },
                        r => answer(r),
                    },
                    dry: res == -libc::ENOBUFS,
                }
            }
            rest => rest.complete_rest(res, kind),
        }
    }

    #[inline(never)]
    fn complete_rest(self, res: i32, kind: Kind) -> Outcome {
        match self {
            RingMem::Ready => Outcome::Ready(match answer(res) {
                Answer::Done(result) => Answer::Done(result.map(drop)),
                Answer::Undone { not_ready } => Answer::Undone { not_ready },
            }),
            RingMem::ReadyMulti => Outcome::ReadyMultiEnd(match answer(res) {
                // Its last readiness came as an arrival.
                Answer::Done(result) => Answer::Done(result.map(drop)),
                Answer::Undone { not_ready } => Answer::Undone { not_ready },
            }),
            RingMem::Accept(addr) => Outcome::Accept(match answer(res) {
                Answer::Done(Ok(fd)) => {
                    tally::accepted(1);
                    // SAFETY: the kernel made this descriptor for us.
                    let conn = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
                    Answer::Done(addr.decode(kind).map(|peer| (conn, peer)))
                }
                Answer::Done(Err(err)) => {
                    crate::rt::counters::accept_error(&err);
                    Answer::Done(Err(err))
                }
                Answer::Undone { not_ready } => Answer::Undone { not_ready },
            }),
            RingMem::AcceptMulti { .. } => Outcome::AcceptMultiEnd(match res {
                // Its last connection came as an arrival.
                r if r >= 0 => Answer::Done(Ok(())),
                r => match answer(r) {
                    Answer::Done(result) => Answer::Done(
                        result
                            .map(drop)
                            .inspect_err(crate::rt::counters::accept_error),
                    ),
                    Answer::Undone { not_ready } => Answer::Undone { not_ready },
                },
            }),
            RingMem::RecvLent(mut buf) => {
                let answer = read_of(res);
                if let Answer::Done(Ok(n)) = answer {
                    // SAFETY: the kernel wrote the first `n` bytes of the
                    // buffer's spare capacity.
                    unsafe { buf.set_len(buf.len() + n) };
                }
                Outcome::RecvLent(buf, answer)
            }
            RingMem::RecvFrom(mut msg, mut buf) => {
                let answer = match read_of(res) {
                    Answer::Done(Ok(n)) => {
                        buf.set_filled(n);
                        Answer::Done(msg.sender(kind).map(|from| (n, from)))
                    }
                    Answer::Done(Err(err)) => Answer::Done(Err(err)),
                    Answer::Undone { not_ready } => Answer::Undone { not_ready },
                };
                Outcome::RecvFrom(buf, answer)
            }
            RingMem::RecvLentFrom(mut msg, mut buf) => {
                let cut = msg.hdr.msg_flags & libc::MSG_TRUNC != 0;
                let answer = match read_of(res) {
                    Answer::Done(Ok(n)) => {
                        // SAFETY: the kernel wrote the first `n` bytes of the
                        // buffer's spare capacity.
                        unsafe { buf.set_len(buf.len() + n) };
                        Answer::Done(msg.sender(kind).map(|from| (n, from)))
                    }
                    Answer::Done(Err(err)) => Answer::Done(Err(err)),
                    Answer::Undone { not_ready } => Answer::Undone { not_ready },
                };
                Outcome::RecvLentFrom(buf, answer, cut)
            }
            RingMem::Connect(dial, _) => Outcome::Connect(
                dial,
                match res {
                    // Under way: its end is seen once the socket is ready.
                    r if r == -libc::EALREADY => Answer::Undone { not_ready: true },
                    r if r == -libc::EISCONN => Answer::Done(Ok(())),
                    r if r == -libc::ECANCELED => Answer::Undone { not_ready: false },
                    r if r < 0 => Answer::Done(Err(failed(-r))),
                    _ => Answer::Done(Ok(())),
                },
            ),
            RingMem::SendTo(_, buf, target) => Outcome::SendTo(buf, target, wrote_of(res)),
            RingMem::SendLentTo(_, buf) => Outcome::SendLentTo(buf, wrote_of(res)),
            RingMem::SendPinned(_) => Outcome::SendPinned(wrote_of(res)),
            // A zero-copy send was counted at its first completion.
            RingMem::SendZc { .. } | RingMem::ZcHeld(_) => Outcome::SendPinned(answer(res)),
            // Never a side's: its end is buried (`ShardRing::bury`), and this is what a cancelled
            // poll's would be.
            RingMem::Zombie | RingMem::RecvZombie { .. } => {
                Outcome::Ready(Answer::Undone { not_ready: false })
            }
            RingMem::Recv(_)
            | RingMem::Send(_)
            | RingMem::SendLent(_)
            | RingMem::RecvMulti { .. }
            | RingMem::RecvFromMulti { .. } => self.complete(res, kind),
        }
    }
}

/// A socket address in its raw form, as an entry points at it: on the
/// stack where it is only read, in a [`Spare`] box while the kernel holds it.
#[derive(Clone, Copy)]
pub(crate) struct RawAddr {
    pub(crate) storage: libc::sockaddr_storage,
    pub(crate) len: libc::socklen_t,
}

crate::buf::spare::reused!(RawAddr, Msg);

impl RawAddr {
    /// Room for any address, for the kernel to fill.
    pub(crate) fn empty() -> Self {
        Self {
            // SAFETY: plain data; all zeroes is a valid value.
            storage: unsafe { core::mem::zeroed() },
            len: size_of::<libc::sockaddr_storage>() as libc::socklen_t,
        }
    }

    pub(crate) fn inet(addr: &std::net::SocketAddr) -> Self {
        let (storage, len) = sys::raw_inet(addr);
        Self { storage, len }
    }

    pub(crate) fn unix(addr: &sys::UnixAddr) -> Self {
        let mut raw = Self::empty();
        // SAFETY: `sockaddr_storage` is large and aligned enough for any
        // address; the address is plain data.
        unsafe {
            core::ptr::write(
                (&mut raw.storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_un>(),
                addr.raw,
            )
        };
        raw.len = addr.len;
        raw
    }

    fn of(dial: &Dial) -> Self {
        match dial {
            Dial::Inet(addr) => Self::inet(addr),
            Dial::Unix(addr) => Self::unix(addr),
        }
    }

    pub(crate) fn as_ptr(&self) -> *const libc::sockaddr {
        (&self.storage as *const libc::sockaddr_storage).cast()
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut libc::sockaddr {
        (&mut self.storage as *mut libc::sockaddr_storage).cast()
    }

    /// The address the kernel left, for a source of `kind`.
    pub(crate) fn decode(&self, kind: Kind) -> io::Result<Addr> {
        match kind {
            Kind::UnixListener | Kind::UnixDatagram | Kind::Stream => {
                // SAFETY: an `AF_UNIX` address fits `sockaddr_un`, which the
                // storage is at least as large as.
                let un = unsafe {
                    &*(&self.storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_un>()
                };
                Ok(Addr::Unix(Spare::new(sys::unix_addr(un, self.len)?)))
            }
            _ => Ok(Addr::Inet(sys::inet_addr(&self.storage, self.len)?)),
        }
    }
}

/// A message header with its one buffer and its address, in a [`Spare`]
/// box so the header's pointers into it stay put.
pub(crate) struct Msg {
    pub(crate) hdr: libc::msghdr,
    pub(crate) iov: libc::iovec,
    pub(crate) addr: RawAddr,
}

// SAFETY: the header's pointers point into the message's own box and into
// the buffer the operation holds with it; they move between threads only
// with the operation, which no two threads touch at once.
unsafe impl Send for Msg {}

impl Msg {
    /// A header over `buf` (`len` bytes at `ptr`) and `addr`; for a send
    /// to the connected peer, `addr` is `None`.
    pub(crate) fn new(ptr: *mut u8, len: usize, addr: Option<RawAddr>) -> Spare<Self> {
        let named = addr.is_some();
        let mut msg = Spare::new(Self {
            // SAFETY: plain data; all zeroes is a valid value.
            hdr: unsafe { core::mem::zeroed() },
            iov: libc::iovec {
                iov_base: ptr.cast(),
                iov_len: len,
            },
            addr: addr.unwrap_or_else(RawAddr::empty),
        });
        // The pointers are made once the message is in its box.
        let msg_ref = &mut *msg;
        msg_ref.hdr.msg_iov = &mut msg_ref.iov;
        msg_ref.hdr.msg_iovlen = 1 as _;
        if named {
            msg_ref.hdr.msg_name = msg_ref.addr.as_mut_ptr().cast();
            msg_ref.hdr.msg_namelen = msg_ref.addr.len;
        }
        msg
    }

    /// A header for a receive: room for the sender's address.
    pub(crate) fn receiving(ptr: *mut u8, len: usize) -> Spare<Self> {
        let mut msg = Self::new(ptr, len, None);
        let msg_ref = &mut *msg;
        msg_ref.hdr.msg_name = msg_ref.addr.as_mut_ptr().cast();
        msg_ref.hdr.msg_namelen = msg_ref.addr.len;
        msg
    }

    /// The sender's address the kernel left.
    pub(crate) fn sender(&mut self, kind: Kind) -> io::Result<Addr> {
        self.addr.len = self.hdr.msg_namelen;
        self.addr.decode(kind)
    }
}

/// The ring a source's operations go to, as the thread holding its side
/// sees it.
#[derive(Clone, Copy)]
pub(crate) enum RingIo<'a> {
    /// This thread runs the ring: operations are submitted here.
    Here {
        ring: &'a ShardRing,
        source: &'a Arc<Source>,
        file: u32,
    },
    /// Another thread runs it: that thread submits what the side needs.
    Elsewhere { source: &'a Arc<Source> },
    /// The registration with the ring is under way: the side waits, and is
    /// woken once it is in place.
    NotYet,
}

/// Submits a source's operations on a ring, from the ring's own thread.
pub(crate) struct RingIssuer<'a> {
    ring: &'a ShardRing,
    source: &'a Arc<Source>,
    file: u32,
}

impl RingIo<'_> {
    /// Cancels the side's operation `user_data`; the caller holds that side.
    pub(crate) fn cancel(self, user_data: u64) {
        match self {
            RingIo::Here { source, .. } | RingIo::Elsewhere { source } => {
                source.cancel_op(user_data);
            }
            RingIo::NotYet => {}
        }
    }
}

impl<'a> RingIo<'a> {
    /// What submits operations from this thread; elsewhere the ring's own
    /// thread is kicked to submit what the side wants, and before the
    /// registration nothing is. Always inlined: it is one look, on the way of
    /// every operation, which fat LTO else leaves a call.
    #[inline(always)]
    pub(crate) fn issuer(self, after: &mut After) -> Option<RingIssuer<'a>> {
        match self {
            RingIo::Here { ring, source, file } => Some(RingIssuer { ring, source, file }),
            RingIo::Elsewhere { source } => {
                after.set_kick(source.home_held());
                None
            }
            RingIo::NotYet => None,
        }
    }
}

impl RingIssuer<'_> {
    /// Submits `want` for a side of a source of `kind` in `epoch`, and
    /// returns the operation's user data. A want no entry can carry (an
    /// address no socket can have) completes at once with the reason.
    #[inline]
    pub(crate) fn issue(&self, want: Want, kind: Kind, epoch: u32, _after: &mut After) -> u64 {
        let read = want.of_read();
        match entry(want, kind, self.file as RawFd, self.ring) {
            Ok((mem, sqe)) => self.ring.submit(
                RingOp {
                    source: Arc::clone(self.source),
                    file: self.file,
                    epoch,
                    read,
                    mem,
                },
                sqe,
            ),
            Err(outcome) => {
                self.source.op_out();
                self.source.op_done(
                    Done {
                        outcome: *outcome,
                        epoch,
                        read,
                    },
                    None,
                );
                NOT_AN_OP
            }
        }
    }
}

impl RingIssuer<'_> {
    /// Whether a send of `len` bytes, what is left of a zero-copy write on a source of `kind`,
    /// goes out zero-copy: a TCP stream's, of at least the ring's threshold
    /// (`ShardRing::zero_copy_min`), on a ring whose kernel sends so. The one place it is decided.
    pub(crate) fn zero_copy(&self, kind: Kind, len: usize) -> bool {
        kind == Kind::Tcp && len >= self.ring.zero_copy_min() && self.ring.zc_stream()
    }

    /// Whether a stream read of a source of `kind` goes out as a multishot
    /// receive: a socket's, on a ring with a receive group.
    pub(crate) fn multishot(&self, kind: Kind) -> bool {
        matches!(kind, Kind::Tcp | Kind::Stream) && self.ring.recv_group().is_some()
    }

    /// Whether a datagram receive of a source of `kind` goes out as a
    /// multishot one: a UDP socket's, on a ring whose group's whole buffers
    /// hold any datagram (a Unix datagram may be larger than any buffer, and
    /// a buffer filled in pieces may have less room left than a datagram).
    pub(crate) fn multishot_datagrams(&self, kind: Kind) -> bool {
        kind == Kind::Udp && self.ring.datagrams_ahead()
    }
}

/// What a multishot receive, accept or poll hands the side as it comes.
pub(crate) enum Arrival {
    /// The socket of a side whose task receives its datagrams itself may be
    /// readable: the multishot poll's edge.
    Ready,
    /// A receive's buffer of bytes.
    Chunk(crate::rt::shard::recv::RingChunk),
    /// An accepted connection, whose peer is asked of the kernel when a task
    /// wants it.
    Conn(OwnedFd),
    /// A datagram's payload in a receive's buffer, with its sender.
    Datagram(crate::rt::shard::recv::RingChunk, Addr),
}

/// The room a multishot datagram receive's buffer needs: the kernel's
/// header, the sender's address and the largest datagram, which then always
/// comes whole.
pub(crate) const DATAGRAM_ROOM: u32 = (size_of::<
    crate::syscore::linux::iouring::ring::IoUringRecvmsgOut,
>() + size_of::<libc::sockaddr_storage>()
    + u16::MAX as usize) as u32;

/// The message header of a multishot datagram receive, kept until its last
/// completion: room for the sender, none for control data.
pub(crate) struct RecvHdr(Box<libc::msghdr>);

// SAFETY: the header's pointers are null: the kernel reads only its name and
// control lengths, and nothing writes it while it is out.
unsafe impl Send for RecvHdr {}

impl RecvHdr {
    fn new() -> Self {
        // SAFETY: plain data; all zeroes is a valid value.
        let mut msg: Box<libc::msghdr> = Box::new(unsafe { core::mem::zeroed() });
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        Self(msg)
    }

    fn as_ptr(&self) -> *const libc::msghdr {
        &*self.0
    }
}

/// The payload and the sender of a multishot datagram receive's arrival,
/// from the header the kernel wrote into `chunk`: the chunk narrowed to the
/// payload. `None` for a buffer the kernel did not lay out as it says.
pub(crate) fn datagram_of(
    mut chunk: crate::rt::shard::recv::RingChunk,
    kind: Kind,
) -> Option<(crate::rt::shard::recv::RingChunk, Addr)> {
    use crate::syscore::linux::iouring::ring::IoUringRecvmsgOut;
    let namelen = size_of::<libc::sockaddr_storage>() as u32;
    let (start, len, name) = {
        let parts = IoUringRecvmsgOut::parse(chunk.bytes(), namelen, 0)?;
        // The payload comes after the header and the room for the sender.
        let start = size_of::<IoUringRecvmsgOut>() + namelen as usize;
        let mut name = RawAddr::empty();
        let raw = parts.name;
        // SAFETY: the storage is large enough for any address the kernel
        // writes, and `raw` is at most `namelen` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                raw.as_ptr(),
                (&mut name.storage as *mut libc::sockaddr_storage).cast::<u8>(),
                raw.len(),
            );
        }
        name.len = parts.header.namelen as libc::socklen_t;
        (start, parts.payload.len(), name)
    };
    let from = name.decode(kind).ok()?;
    chunk.narrow(start, start + len);
    Some((chunk, from))
}

/// The peer of `conn`, a connection a listener of `kind` accepted: a
/// multishot accept brings no address, so it is asked of the kernel.
pub(crate) fn peer_of(conn: &OwnedFd, kind: Kind) -> io::Result<Addr> {
    use std::os::fd::AsRawFd;
    let mut addr = RawAddr::empty();
    // SAFETY: the kernel writes at most `len` bytes into the storage.
    if unsafe { libc::getpeername(conn.as_raw_fd(), addr.as_mut_ptr(), &mut addr.len) } < 0 {
        let err = io::Error::last_os_error();
        // The peer went before the connection was taken.
        return Err(match err.raw_os_error() {
            Some(libc::ENOTCONN) => io::ErrorKind::ConnectionAborted.into(),
            _ => err,
        });
    }
    addr.decode(kind)
}

/// The entry for `want` on slot `slot`, with the memory it points at (a
/// multishot receive draws from group `group`); or, for an address no
/// socket can have or a ring with no group, the outcome that says so.
fn entry(
    want: Want,
    kind: Kind,
    slot: RawFd,
    ring: &ShardRing,
) -> Result<(RingMem, Sqe), Box<Outcome>> {
    let group = ring.recv_group();
    Ok(match want {
        Want::Ready { read } => {
            let events = if read { libc::POLLIN } else { libc::POLLOUT };
            (RingMem::Ready, Sqe::poll_add(slot, events as u32))
        }
        Want::ReadyMulti => (
            RingMem::ReadyMulti,
            Sqe::poll_add_multi(slot, libc::POLLIN as u32),
        ),
        Want::Accept => {
            let mut addr = Spare::new(RawAddr::empty());
            let sqe = Sqe::accept(
                slot,
                addr.as_mut_ptr(),
                &mut addr.len,
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            );
            (RingMem::Accept(addr), sqe)
        }
        Want::Recv(mut buf) => {
            let spare = buf.spare();
            let sqe = stream_read(kind, slot, spare.as_mut_ptr(), spare.len());
            (RingMem::Recv(buf), sqe)
        }
        Want::AcceptMulti => (
            RingMem::AcceptMulti {
                handed: 0,
                stopping: false,
            },
            Sqe::accept_multishot(
                slot,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            ),
        ),
        Want::RecvFromMulti => match group {
            Some(group) => {
                let msg = RecvHdr::new();
                let sqe = Sqe::recvmsg_multishot(slot, msg.as_ptr(), group, 0);
                (
                    RingMem::RecvFromMulti {
                        held: 0,
                        stopping: false,
                        msg,
                    },
                    sqe,
                )
            }
            None => {
                return Err(Box::new(Outcome::RecvMultiEnd {
                    answer: Answer::Undone { not_ready: false },
                    dry: true,
                }));
            }
        },
        Want::RecvMulti => match group {
            Some(group) => (
                RingMem::RecvMulti {
                    held: 0,
                    stopping: false,
                    looked: false,
                },
                recv_multishot(slot, group),
            ),
            None => {
                return Err(Box::new(Outcome::RecvMultiEnd {
                    answer: Answer::Undone { not_ready: false },
                    dry: true,
                }));
            }
        },
        Want::RecvLent(OwnedBuf::Vec(mut buf)) => {
            let spare = buf.spare_capacity_mut();
            let sqe = stream_read(kind, slot, spare.as_mut_ptr().cast(), spare.len());
            (RingMem::RecvLent(OwnedBuf::Vec(buf)), sqe)
        }
        Want::RecvLent(buf) => other_read_entry(kind, slot, buf),
        Want::RecvFrom(mut buf) => {
            let spare = buf.spare();
            let mut msg = Msg::receiving(spare.as_mut_ptr(), spare.len());
            let sqe = Sqe::recvmsg(slot, &mut msg.hdr, 0);
            (RingMem::RecvFrom(msg, buf), sqe)
        }
        Want::RecvLentFrom(OwnedBuf::Vec(mut buf)) => {
            let spare = buf.spare_capacity_mut();
            let mut msg = Msg::receiving(spare.as_mut_ptr().cast(), spare.len());
            let sqe = Sqe::recvmsg(slot, &mut msg.hdr, 0);
            (RingMem::RecvLentFrom(msg, OwnedBuf::Vec(buf)), sqe)
        }
        Want::RecvLentFrom(buf) => other_receive_entry(slot, buf),
        Want::Connect(dial) => {
            let addr = Spare::new(RawAddr::of(&dial));
            let sqe = Sqe::connect(slot, addr.as_ptr(), addr.len);
            (RingMem::Connect(dial, addr), sqe)
        }
        Want::Send(buf) => {
            let sqe = stream_write(kind, slot, buf.filled());
            (RingMem::Send(buf), sqe)
        }
        Want::SendLent(OwnedBuf::Vec(buf), from) => {
            let sqe = stream_write(kind, slot, buf.get(from..).unwrap_or_default());
            (RingMem::SendLent(OwnedBuf::Vec(buf)), sqe)
        }
        Want::SendLent(buf, from) => other_write_entry(kind, slot, buf, from),
        Want::SendPinned(buf, from, zero_copy) => {
            let rest = buf.bytes().get(from..).unwrap_or_default();
            if zero_copy {
                let len = rest.len().min(SEND_ZC_CHUNK) as u32;
                let sqe = Sqe::send_zc(slot, rest.as_ptr(), len, sys::SEND_FLAGS);
                (
                    RingMem::SendZc {
                        buf,
                        notified: false,
                    },
                    sqe,
                )
            } else {
                let sqe = stream_write(kind, slot, rest);
                (RingMem::SendPinned(buf), sqe)
            }
        }
        Want::SendTo(buf, target) => {
            let to = raw_target(&target);
            let bytes = buf.filled();
            let msg = Msg::new(bytes.as_ptr().cast_mut(), bytes.len(), to);
            let sqe = Sqe::sendmsg(slot, &msg.hdr, sys::SEND_FLAGS as u32);
            (RingMem::SendTo(msg, buf, target), sqe)
        }
        Want::SendLentTo(OwnedBuf::Vec(buf), target) => {
            let to = raw_target(&target);
            let msg = Msg::new(buf.as_ptr().cast_mut(), buf.len(), to);
            let sqe = Sqe::sendmsg(slot, &msg.hdr, sys::SEND_FLAGS as u32);
            (RingMem::SendLentTo(msg, OwnedBuf::Vec(buf)), sqe)
        }
        Want::SendLentTo(buf, target) => other_send_to_entry(slot, buf, target),
    })
}

/// A stream's multishot receive on slot `slot` into group `group`. A test may have the kernel
/// skip its first receive and arm its poll at once (`IORING_RECVSEND_POLL_FIRST`), as it is
/// armed when bytes and the end come between that receive and the arming.
#[inline]
fn recv_multishot(slot: RawFd, group: u16) -> Sqe {
    let sqe = Sqe::recv_multishot(slot, group, 0);
    #[cfg(test)]
    if POLL_FIRST_FOR_TEST.with(core::cell::Cell::get) {
        return sqe.ioprio(crate::syscore::linux::iouring::ring::sys::IORING_RECVSEND_POLL_FIRST);
    }
    sqe
}

/// A stream read of `len` bytes into `buf` on slot `slot`: `recv` on a
/// socket, `read` at the current position on a pipe or a terminal.
fn stream_read(kind: Kind, slot: RawFd, buf: *mut u8, len: usize) -> Sqe {
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    match kind {
        Kind::Bytes => Sqe::read(slot, buf, len, u64::MAX),
        _ => Sqe::recv(slot, buf, len, 0),
    }
}

/// The entry of a stream read into a task's buffer of another type than a
/// vector: into the rooms of a vectored read's buffers, or the spare
/// capacity of one buffer. Out of the hot `entry`, whose vectors' reads it
/// would otherwise make larger.
#[inline(never)]
fn other_read_entry(kind: Kind, slot: RawFd, mut buf: OwnedBuf) -> (RingMem, Sqe) {
    let sqe = match buf.vectored_mut() {
        Some(bufs) => stream_readv(kind, slot, bufs),
        None => {
            let spare = buf.spare_capacity_mut();
            stream_read(kind, slot, spare.as_mut_ptr().cast(), spare.len())
        }
    };
    (RingMem::RecvLent(buf), sqe)
}

/// The raw address a datagram's send names for `target`; `None` for a
/// connected socket's.
#[inline]
fn raw_target(target: &Target) -> Option<RawAddr> {
    match target {
        Target::Connected => None,
        Target::Inet(addr) => Some(RawAddr::inet(addr)),
        Target::Unix(addr) => Some(RawAddr::unix(addr)),
    }
}

/// As [`other_read_entry`], for a datagram's receive with its sender.
#[inline(never)]
fn other_receive_entry(slot: RawFd, mut buf: OwnedBuf) -> (RingMem, Sqe) {
    let spare = buf.spare_capacity_mut();
    let mut msg = Msg::receiving(spare.as_mut_ptr().cast(), spare.len());
    let sqe = Sqe::recvmsg(slot, &mut msg.hdr, 0);
    (RingMem::RecvLentFrom(msg, buf), sqe)
}

/// As [`other_read_entry`], for a datagram's send to `target`.
#[inline(never)]
fn other_send_to_entry(slot: RawFd, buf: OwnedBuf, target: Target) -> (RingMem, Sqe) {
    let to = raw_target(&target);
    let msg = Msg::new(buf.as_ptr().cast_mut(), buf.len(), to);
    let sqe = Sqe::sendmsg(slot, &msg.hdr, sys::SEND_FLAGS as u32);
    (RingMem::SendLentTo(msg, buf), sqe)
}

/// As [`other_read_entry`], for a stream write from the `from`th byte on.
#[inline(never)]
fn other_write_entry(kind: Kind, slot: RawFd, mut buf: OwnedBuf, from: usize) -> (RingMem, Sqe) {
    let sqe = match buf.vectored_mut() {
        Some(bufs) => stream_writev(kind, slot, bufs, from),
        None => stream_write(kind, slot, buf.rest_from(from)),
    };
    (RingMem::SendLent(buf), sqe)
}

/// A stream read into the rooms of the buffers of a vectored read, in order:
/// `recvmsg` on a socket, `readv` at the current position on a pipe or a
/// terminal. The descriptors and the message stay in the buffers, which the
/// operation holds until its last completion.
fn stream_readv(kind: Kind, slot: RawFd, bufs: &mut crate::buf::vectored::Vectored) -> Sqe {
    match kind {
        Kind::Bytes => {
            let iov = bufs.read_iovecs();
            let count = u32::try_from(iov.len()).unwrap_or(u32::MAX);
            Sqe::readv(slot, iov.as_ptr(), count, u64::MAX)
        }
        _ => Sqe::recvmsg(slot, bufs.recv_msg(), 0),
    }
}

/// A stream write of the bytes of a vectored write's buffers from the
/// `from`th on: `sendmsg` on a socket, `writev` at the current position on a
/// pipe or a terminal.
fn stream_writev(
    kind: Kind,
    slot: RawFd,
    bufs: &mut crate::buf::vectored::Vectored,
    from: usize,
) -> Sqe {
    match kind {
        Kind::Bytes | Kind::File => {
            let iov = bufs.write_iovecs(from);
            let count = u32::try_from(iov.len()).unwrap_or(u32::MAX);
            Sqe::writev(slot, iov.as_ptr(), count, u64::MAX)
        }
        _ => Sqe::sendmsg(slot, bufs.send_msg(from), sys::SEND_FLAGS as u32),
    }
}

/// A stream write of `bytes` on slot `slot`: `send` on a socket, `write` at
/// the current position on a pipe or a terminal.
fn stream_write(kind: Kind, slot: RawFd, bytes: &[u8]) -> Sqe {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    match kind {
        Kind::Bytes | Kind::File => Sqe::write(slot, bytes.as_ptr(), len, u64::MAX),
        _ => Sqe::send(slot, bytes.as_ptr(), len, sys::SEND_FLAGS),
    }
}

impl Source {
    /// On the ring's thread: an arrival of the read side's multishot
    /// receive or accept, submitted in `epoch`. The side takes it at once if
    /// free, else its holder does as it lets go. The wakes and drops come
    /// into `after`, for the caller to run once it no longer borrows the source.
    #[inline(always)]
    pub(crate) fn ring_arrival(
        self: &Arc<Self>,
        arrival: Arrival,
        epoch: u32,
        shard: Option<&crate::rt::shard::Shard>,
        after: &mut After,
    ) {
        let hooks = self.hooks_in(shard);
        // The side free: the arrival goes in now, with no trip through the
        // queue (whose segments would be allocated as it grows). Only this
        // thread pushes to the queue, so what waits there came before this
        // arrival and goes in first: the order holds.
        if let Some(mut held) = self.read.try_hold_for(&hooks) {
            hooks.taken(held.get(), after);
            if !self.read_arrivals.is_empty() {
                let st = held.get();
                self.read_arrivals
                    .take_all(|(queued, at)| st.take_arrival(queued, at, after));
            }
            held.get().take_arrival(arrival, epoch, after);
            held.release(after, &hooks);
        } else {
            self.read_arrivals.push((arrival, epoch));
            self.read.defer(super::read_work::ARRIVALS, after, &hooks);
        }
        self.kick(after);
    }

    /// As [`ring_arrival`](Self::ring_arrival), of a stream's bytes: the side's owner takes them
    /// under its biased hold with nothing else of a hold (`Side::with_owner`), as nothing of a
    /// stream's read side is published as it lets go; any other goes that way.
    #[inline(always)]
    pub(crate) fn ring_chunk(
        self: &Arc<Self>,
        mut chunk: Option<crate::rt::shard::recv::RingChunk>,
        epoch: u32,
        shard: Option<&crate::rt::shard::Shard>,
        after: &mut After,
    ) {
        if let Some(shard) = shard {
            let addr = shard.shared_addr();
            if self.reg.home.load(Ordering::Relaxed) == addr && self.read.owned_by(addr) {
                let waiter = self.read.with_owner(
                    after,
                    || self.hooks_in(Some(shard)),
                    #[inline(always)]
                    |st| {
                        if self.read_arrivals.is_empty() {
                            st.take_chunk(&mut chunk, epoch)
                        } else {
                            None
                        }
                    },
                );
                if let Some(Some(waiter)) = waiter {
                    after.wake_one(waiter);
                }
            }
        }
        if let Some(chunk) = chunk {
            self.ring_chunk_any(chunk, epoch, shard, after);
        }
    }

    /// [`ring_chunk`](Self::ring_chunk) of a side its owner does not take at once.
    #[inline(never)]
    fn ring_chunk_any(
        self: &Arc<Self>,
        chunk: crate::rt::shard::recv::RingChunk,
        epoch: u32,
        shard: Option<&crate::rt::shard::Shard>,
        after: &mut After,
    ) {
        self.ring_arrival(Arrival::Chunk(chunk), epoch, shard, after);
    }

    /// Cancels the side's operation of `user_data`, on its ring's thread;
    /// the caller holds a side. A ring the source moved from cancelled it
    /// already, and a cancel that finds another operation by the same user
    /// data on the new one only has it asked again.
    pub(super) fn cancel_op(&self, user_data: u64) {
        let Some(home) = self.home_held() else {
            return;
        };
        let here = crate::rt::context::here(|here| {
            here.filter(|s| s.is(&home))
                .and_then(|s| s.ring())
                .map(|ring| ring.cancel(user_data))
                .is_some()
        });
        if !here {
            home.post_io(crate::rt::shard::IoOp::RingCancel(user_data));
        }
    }

    /// The ring's thread submits what the source's sides want: a side held
    /// on another thread asked for it.
    pub(crate) fn ring_kick(self: &Arc<Self>, shard: &crate::rt::shard::Shard) {
        let mut after = After::default();
        let hooks = self.hooks_in(Some(shard));
        self.read
            .defer(super::read_work::SUBMIT, &mut after, &hooks);
        self.write
            .defer(super::write_work::SUBMIT, &mut after, &hooks);
        self.settle(after);
    }

    /// The way this thread reaches a ring source's file, or `None` when
    /// the source is not registered with a ring.
    pub(super) fn route<'a>(
        self: &'a Arc<Self>,
        current: Option<&'a crate::rt::shard::Shard>,
    ) -> Option<RingIo<'a>> {
        if !self.reg.ops.load(Ordering::Acquire) {
            return None;
        }
        if self.reg.state.load(Ordering::Acquire) != super::REGISTERED {
            return Some(RingIo::NotYet);
        }
        let home = self.reg.home.load(Ordering::Acquire);
        let file = self.reg.slot.load(Ordering::Acquire);
        Some(
            match current.and_then(|s| s.ring().filter(|_| s.shared_addr() == home)) {
                Some(ring) => RingIo::Here {
                    ring,
                    source: self,
                    file,
                },
                None => RingIo::Elsewhere { source: self },
            },
        )
    }

    /// Registers the source with ring shard `shard` under `token`, with both
    /// sides held. On the ring's thread its file goes into the table (or a
    /// slot naming its descriptor) now; elsewhere a lease on the handle's
    /// object goes to the ring's thread, which does it there (only that
    /// thread may change the ring's table), the number the handle's until
    /// then.
    pub(super) fn attach_ring(
        self: &Arc<Self>,
        shard: Arc<crate::rt::shard::Shared>,
        token: u64,
        fd: RawFd,
    ) -> io::Result<()> {
        let here = crate::rt::context::here(|here| {
            here.filter(|s| s.is(&shard))
                .and_then(|s| s.ring().map(|ring| ring.attach(fd)))
        });
        // The shard and the token are named already (`attach_now`).
        self.reg.ops.store(true, Ordering::Release);
        match here {
            Some(Ok(slot)) => {
                self.reg.slot.store(slot, Ordering::Release);
                let home = Arc::as_ptr(&shard) as usize;
                // SAFETY: both sides are held.
                unsafe { *self.reg.shard.get() = Some(shard) };
                self.reg.state.store(super::REGISTERED, Ordering::Release);
                self.publish_here(home);
                Ok(())
            }
            Some(Err(err)) => self.ring_attach_failed(&shard, token, err),
            None => {
                // SAFETY: both sides are held.
                unsafe { *self.reg.shard.get() = Some(Arc::clone(&shard)) };
                shard.post_io(crate::rt::shard::IoOp::RingAttach(token, self.hold(fd)));
                Ok(())
            }
        }
    }

    fn ring_attach_failed(
        &self,
        shard: &Arc<crate::rt::shard::Shared>,
        token: u64,
        err: io::Error,
    ) -> io::Result<()> {
        shard.counters.refused_registration();
        self.reg.ops.store(false, Ordering::Release);
        self.reg.state.store(super::UNREGISTERED, Ordering::Release);
        shard.release_source(token);
        // After the release went to the shard, as every end of a registration.
        self.reg.home.store(0, Ordering::Release);
        Err(err)
    }

    /// On the ring's thread: puts the file of the descriptor `lease` keeps
    /// open (the source's own, leased while the source could not close)
    /// into the table, or a slot naming it, and hands the slot to the
    /// source, whose registration takes it with both sides held (see
    /// `ring_installed`). The lease goes once the caller is done.
    pub(crate) fn ring_attached(
        self: &Arc<Self>,
        ring: &ShardRing,
        shard: &Arc<crate::rt::shard::Shared>,
        lease: &super::requests::Lease,
        token: u64,
    ) {
        // A source that closed or moved on meanwhile: its registration was
        // undone, and the lease only goes. One under way with another shard
        // may carry a token of the same number.
        if self.reg.state.load(Ordering::Acquire) != super::REGISTERING
            || !self.registered_with(Arc::as_ptr(shard) as usize, token)
        {
            return;
        }
        self.ring_installed(shard, token, ring.attach(lease.raw()));
    }

    /// The source's registration with ring shard `shard` goes: its ring
    /// cancels the sides' operations `out`, hands every entry naming `slot`
    /// to the kernel and takes the file out of the slot, at once on the
    /// ring's thread, else from its mailbox; the slot is free again once
    /// those entries completed. A lease keeps the handle's object open until
    /// none of its entries waits to reach the kernel, so a slot naming the
    /// descriptor never reaches a number that went to another file.
    pub(super) fn detach_ring(
        self: &Arc<Self>,
        shard: &Arc<crate::rt::shard::Shared>,
        slot: u32,
        out: [Option<u64>; 2],
    ) {
        let lease = self.hold(self.fd.load(Ordering::Acquire));
        let lease = crate::rt::context::here(|here| {
            match here.filter(|s| s.is(shard)).and_then(|s| s.ring()) {
                Some(ring) => {
                    ring.detach(slot, out, Some(lease));
                    None
                }
                None => Some(lease),
            }
        });
        if let Some(lease) = lease {
            #[cfg(test)]
            BEFORE_DETACH_POST.with(|look| {
                if let Some(look) = look.borrow_mut().as_mut() {
                    look();
                }
            });
            shard.post_io(crate::rt::shard::IoOp::RingDetach(slot, out, Some(lease)));
        }
    }
}

#[cfg(test)]
thread_local! {
    /// A test's look at what the ring's thread may see, run on this thread
    /// just before a detach goes to that ring's mailbox.
    pub(crate) static BEFORE_DETACH_POST: core::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { core::cell::RefCell::new(None) };
    /// Whether the stream multishot receives this thread submits skip their first receive
    /// (see `recv_multishot`), for a test.
    pub(crate) static POLL_FIRST_FOR_TEST: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}
