//! A source: the part of an IO handle its shard's driver reaches.
//!
//! One source per handle, made with it. It has two [`Side`]s, one for each
//! direction, each holding what the driver and the handle's polls hand each
//! other: the readiness cache, the tasks that wait, and the completed work
//! nobody took yet (bytes read ahead, accepted connections, datagrams) or
//! the work accepted and not done yet (bytes written behind, a queued
//! datagram, a connect in progress).
//!
//! # How an operation runs
//!
//! Every operation is completed by the driver, and every call on the
//! descriptor is the driver's, into runtime memory: a read lands in a
//! buffer of the pool and the task copies it out; a write's bytes are
//! copied into a buffer of the pool and the driver writes them out. A task
//! that asks hands the work to the driver, which makes the call at once if
//! the socket may be ready (on the task's thread, under the side's guard)
//! and otherwise on the socket's next edge; the task takes the result when
//! it is there and waits for a wake when it is not. No task waits for
//! readiness and then makes the call itself.
//!
//! # The descriptor
//!
//! The driver makes calls on the descriptor itself, so it must never touch
//! one the handle no longer owns (closed, or swapped behind `get_mut`). The
//! number lives in the source, and it changes, or the handle lets go of its
//! object, only through a request that needs both sides
//! ([`requests`]): whoever holds both performs it, so it
//! never overlaps a call of the driver, which holds a side while it makes
//! one. A dropped handle never waits for that: it hands its object to the
//! source, which closes it once the close was performed and no lease (a call
//! on the number away from the driver) is out. Retiring marks
//! the source stale and deregisters it before the descriptor can change;
//! the driver skips a stale source, and checks every event's token (slot
//! index and generation, never a pointer) against the registration in
//! place, so an event for one that is gone does nothing.

/// The owner's poll of the side `$side` of `$src` through `$io`, as `Side::poll_owner` runs it,
/// with `$step` the poll's step (`$st` the side's state, `$after` what the step leaves, `$waker`
/// the poll's waker `$wk`): returns from the closure or function it is expanded in with the poll's result,
/// once what the poll left is settled; carries on past it when a foreign thread came and nothing
/// ran, what the take left settled, or when the shard was taken before the step marked its call
/// (`After::enter`). The reads' and the writes' one code.
macro_rules! owner_poll {
    ($src:expr, $side:expr, $io:expr, $wk:expr,
     |$st:ident, $after:ident, $waker:ident| $step:expr) => {{
        let mut after = After::default();
        // From a task's code on a shard the monitor watches, the call is marked until the
        // settle; a shard taken meanwhile is left to the poll of any thread.
        if after.enter() {
            let hooks = $src.hooks_in($io.shard);
            match $side.poll_owner(
                &mut after,
                &hooks,
                #[inline(always)]
                |$st, $after| {
                    let $waker = $wk;
                    #[cfg(unix)]
                    $st.drive();
                    $step
                },
            ) {
                OwnerPoll::Done(poll) => return $src.finish_owned_poll(after, poll),
                OwnerPoll::Left(held, poll) => {
                    // Taken out here, the `dyn` step holds the waker, so the poll's context
                    // never leaves its frame.
                    let $waker = $wk;
                    // Made anew: borrowed by this rare way, the usual one's would be kept in memory.
                    let hooks = $src.hooks_in($io.shard);
                    let poll = held.finish_poll(poll, &mut after, &hooks, &mut |$st, $after| {
                        #[cfg(unix)]
                        $st.drive();
                        $step
                    });
                    return $src.finish_owned_poll(after, poll);
                }
                OwnerPoll::Refused => $src.settle_owned(after),
            }
        }
    }};
}

#[cfg(unix)]
mod clear;
#[cfg(unix)]
mod direct;
mod hooks;
#[cfg(completion)]
pub(crate) mod ops;
mod owner;
#[cfg(port)]
pub(crate) mod port;
#[cfg(unix)]
mod quick;
mod read;
pub(crate) mod requests;
#[cfg(ring)]
pub(crate) mod ring;
pub(crate) mod write;

use self::hooks::SourceHooks;

use core::cell::UnsafeCell;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::net as unix;
use std::sync::Arc;
use std::task::{Poll, Wake};

use self::read::ReadState;
use self::requests::Ask;
use self::write::WriteState;
use super::raw::{AtomicRaw, Raw};
use super::side::{After, Side};
use crate::rt::context;
#[cfg(readiness)]
use crate::rt::park::Readiness;
use crate::rt::shard::{IoOp, Shared};

/// How the driver's part of a source reaches the descriptor, and the pool
/// of the thread that reaches it, looked up once for the whole step.
#[derive(Clone, Copy)]
pub(crate) struct Io<'a> {
    pub(crate) via: Via<'a>,
    /// The shard this thread runs, or `None` where it runs none: a buffer
    /// then comes from the thread's fallback pool.
    pub(crate) shard: Option<&'a crate::rt::shard::Shard>,
}

impl Io<'_> {
    /// The pool of the shard this thread runs, if the step knows it.
    pub(crate) fn pool(&self) -> Option<&crate::buf::Pool> {
        self.shard.map(crate::rt::shard::Shard::pool)
    }
}

/// How the driver's part of a source reaches the descriptor.
#[derive(Clone, Copy)]
pub(crate) enum Via<'a> {
    /// Calls on the descriptor, made by the driver itself (epoll, kqueue).
    #[cfg(readiness)]
    Fd(Raw),
    /// Operations of the completion driver the source is registered with.
    #[cfg(completion)]
    Ops(route::Route<'a>),
    /// Carries the lifetime where no completion driver is built; it cannot
    /// be made.
    #[cfg(not(completion))]
    #[expect(dead_code, reason = "uninhabited: it only carries the lifetime")]
    None(core::convert::Infallible, core::marker::PhantomData<&'a ()>),
}

/// The way a completion driver's operations are issued from this thread.
#[cfg(completion)]
pub(crate) mod route {
    #[cfg(port)]
    pub(crate) use super::port::PortIo as Route;
    #[cfg(ring)]
    pub(crate) use super::ring::RingIo as Route;
}

/// `Source::unsent`: the write side holds what the kernel has not taken.
const UNSENT: u8 = 1;
/// `Source::unsent`: the write side waits for nothing a write edge brings.
#[cfg(readiness)]
const WRITE_IDLE: u8 = 2;
/// `Source::unsent`: the write side holds nothing a write straight from the task's buffer must
/// come after (`WriteState::sends_now`), read by its owner under its biased hold.
#[cfg(unix)]
const WRITE_SENDS: u8 = 4;

/// No descriptor: the source is retired.
const NO_FD: Raw = super::raw::NONE;
/// No registration.
const NO_TOKEN: u64 = u64::MAX;

/// `Source::inq_children`: not asked yet, asked and on, or refused.
#[cfg(any(target_os = "linux", target_os = "android"))]
const INQ_UNASKED: u8 = 0;
#[cfg(any(target_os = "linux", target_os = "android"))]
const INQ_ON: u8 = 1;
#[cfg(any(target_os = "linux", target_os = "android"))]
const INQ_OFF: u8 = 2;

const UNREGISTERED: u8 = 0;
const REGISTERING: u8 = 1;
const REGISTERED: u8 = 2;

/// Side-local work of the read side (its deferred word).
mod read_work {
    /// Urgent data or a hangup was reported.
    pub(super) const UNSURE: u8 = 1;
    /// A buffer came back to the pool the side ran out of.
    pub(super) const UNSTARVE: u8 = 2;
    /// The future of a lent buffer went away.
    pub(super) const ABANDON: u8 = 4;
    /// A caller's clear found the side held (`Source::read_clear` holds its tick).
    #[cfg(unix)]
    pub(super) const CLEAR: u8 = 128;
    /// The side's ring operation completed (its mailbox holds it).
    #[cfg(completion)]
    pub(super) const DONE: u8 = 8;
    /// Submit what the side wants, on the ring's thread.
    #[cfg(completion)]
    pub(super) const SUBMIT: u8 = 16;
    /// A multishot receive's or accept's arrivals wait in the source's
    /// queue.
    #[cfg(ring)]
    pub(super) const ARRIVALS: u8 = 32;
    /// The source's operations ended, which a registration waited for: the
    /// tasks waiting look again, and register it where they run.
    #[cfg(port)]
    pub(super) const LOOK: u8 = 64;
}

/// Side-local work of the write side (its deferred word).
mod write_work {
    /// A buffer came back to the pool the side ran out of, or a call outside
    /// the side ended, whose place it held (`WriteState::unstarve`).
    pub(super) const UNSTARVE: u8 = 1;
    /// The future of a lent buffer went away.
    pub(super) const ABANDON: u8 = 2;
    /// As the read side's (`Source::write_clear`).
    #[cfg(unix)]
    pub(super) const CLEAR: u8 = 32;
    /// The side's ring operation completed (its mailbox holds it).
    #[cfg(completion)]
    pub(super) const DONE: u8 = 4;
    /// Submit what the side wants, on the ring's thread.
    #[cfg(completion)]
    pub(super) const SUBMIT: u8 = 8;
    /// As the read side's.
    #[cfg(port)]
    pub(super) const LOOK: u8 = 16;
}

/// The least room a datagram's owned call must have before the ring lends the caller's buffer to
/// an operation of its own; below it the call copies, as the borrowed calls do. From the
/// sweep of datagram sizes: total cycles per datagram favored the copy
/// at 64 B to 8 KiB and the lent buffer from 12 KiB.
pub(crate) const OWNED_DATAGRAM_MIN: usize = 12 * 1024;

/// What kind of descriptor a source is: which system calls fit it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A connected Unix stream socket.
    #[cfg(unix)]
    Stream,
    /// A connected TCP stream socket.
    Tcp,
    /// Any other byte stream (a pipe, a terminal; on Windows, any handle
    /// that is neither a socket nor a disk file).
    Bytes,
    /// A regular file or a block device: always ready to the kernel, so
    /// its IO goes to the blocking pool rather than to the poller.
    File,
    TcpListener,
    #[cfg(unix)]
    UnixListener,
    Udp,
    #[cfg(unix)]
    UnixDatagram,
    /// A caller's own descriptor (`AsyncFd`): the driver makes no call on
    /// it, and only says when it may be ready.
    #[cfg(unix)]
    Fd,
}

impl Kind {
    /// A listener: its reads are accepts.
    #[cfg_attr(
        not(completion),
        expect(dead_code, reason = "the completion drivers' only")
    )]
    pub(crate) fn listens(self) -> bool {
        match self {
            Kind::TcpListener => true,
            #[cfg(unix)]
            Kind::UnixListener => true,
            _ => false,
        }
    }

    /// A connected stream socket, whose writing half shuts down.
    pub(crate) fn streams(self) -> bool {
        match self {
            Kind::Tcp => true,
            #[cfg(unix)]
            Kind::Stream => true,
            _ => false,
        }
    }

    /// A stream socket whose kernel may count what a read leaves (see
    /// `sys::enable_inq`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[inline(always)]
    pub(crate) fn counts_left(self) -> bool {
        if crate::io::sys::UNIX_INQ {
            self.streams()
        } else {
            self == Kind::Tcp
        }
    }

    /// A datagram socket: its reads and writes are whole datagrams.
    pub(crate) fn datagrams(self) -> bool {
        match self {
            Kind::Udp => true,
            #[cfg(unix)]
            Kind::UnixDatagram => true,
            _ => false,
        }
    }
}

#[cfg(unix)]
crate::buf::spare::reused!(unix::SocketAddr, crate::io::sys::UnixAddr);

/// A peer's address.
#[derive(Clone, Debug)]
pub(crate) enum Addr {
    Inet(SocketAddr),
    #[cfg(unix)]
    Unix(crate::buf::spare::Spare<unix::SocketAddr>),
}

/// A datagram's sender as a receive hands it out: an internet address, a
/// Unix one, or either ([`Addr`]).
pub(crate) trait Sender: Sized {
    /// A datagram received straight from `fd`, a socket of `kind`, into `out`
    /// (left on the socket with `peek`), with its sender.
    #[cfg(unix)]
    fn receive(fd: Raw, kind: Kind, out: &mut [u8], peek: bool) -> io::Result<(usize, Self)>;

    /// The sender of a datagram the side held.
    fn from_addr(addr: Addr) -> io::Result<Self>;
}

impl Sender for Addr {
    #[cfg(unix)]
    #[inline(always)]
    fn receive(fd: Raw, kind: Kind, out: &mut [u8], peek: bool) -> io::Result<(usize, Self)> {
        match kind {
            Kind::UnixDatagram => crate::io::sys::recv_from_unix(fd, out, peek)
                .map(|(n, a)| (n, Addr::Unix(crate::buf::spare::Spare::new(a)))),
            _ => crate::io::sys::recv_from_udp(fd, out, peek).map(|(n, a)| (n, Addr::Inet(a))),
        }
    }

    fn from_addr(addr: Addr) -> io::Result<Self> {
        Ok(addr)
    }
}

impl Sender for SocketAddr {
    #[cfg(unix)]
    #[inline(always)]
    fn receive(fd: Raw, _kind: Kind, out: &mut [u8], peek: bool) -> io::Result<(usize, Self)> {
        crate::io::sys::recv_from_udp(fd, out, peek)
    }

    fn from_addr(addr: Addr) -> io::Result<Self> {
        match addr {
            Addr::Inet(addr) => Ok(addr),
            #[cfg(unix)]
            Addr::Unix(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a UDP datagram came with no internet address",
            )),
        }
    }
}

#[cfg(unix)]
impl Sender for unix::SocketAddr {
    #[inline(always)]
    fn receive(fd: Raw, _kind: Kind, out: &mut [u8], peek: bool) -> io::Result<(usize, Self)> {
        crate::io::sys::recv_from_unix(fd, out, peek)
    }

    fn from_addr(addr: Addr) -> io::Result<Self> {
        match addr {
            Addr::Unix(addr) => Ok(addr.into_inner()),
            Addr::Inet(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a Unix socket's peer has an internet address",
            )),
        }
    }
}

/// Where a datagram goes.
#[derive(Clone, Debug)]
pub(crate) enum Target {
    /// The socket's connected peer.
    Connected,
    Inet(SocketAddr),
    #[cfg(unix)]
    Unix(crate::buf::spare::Spare<crate::io::sys::UnixAddr>),
}

/// An error kept to be reported again: the kernel's code, or its kind.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Failure {
    code: Option<i32>,
    kind: io::ErrorKind,
}

impl Failure {
    pub(crate) fn of(err: &io::Error) -> Self {
        Self {
            code: err.raw_os_error(),
            kind: err.kind(),
        }
    }

    pub(crate) fn error(self) -> io::Error {
        match self.code {
            Some(code) => io::Error::from_raw_os_error(code),
            None => self.kind.into(),
        }
    }
}

/// Where a source is registered.
struct Registration {
    state: AtomicU8,
    /// The token in place, or `NO_TOKEN`: what the driver checks an event
    /// against.
    token: AtomicU64,
    /// The shard that holds it. Written only with both sides held, so read
    /// with either.
    shard: UnsafeCell<Option<Arc<Shared>>>,
    /// The registration is with a completion driver: the source's IO is
    /// its operations. On a ring they name fixed slot `slot` and run on the
    /// shard at `home`.
    #[cfg(completion)]
    ops: AtomicBool,
    #[cfg(ring)]
    slot: AtomicU32,
    /// The ring of the shard of the last registration receives UDP datagrams
    /// ahead (`ShardRing::datagrams_ahead`); else a task receives its own.
    #[cfg(ring)]
    datagrams_ahead: AtomicBool,
    /// The address of the `Shared` of the shard the registration in place
    /// (or a ring attach under way) is with, else 0: compared, never
    /// followed. With the token it names the registration, since every
    /// shard numbers its own tokens.
    home: core::sync::atomic::AtomicUsize,
    /// The address of the `Shared` of the ring shard the source is registered with, published
    /// once the registration is in place (after `slot` and `state`) and cleared before it goes:
    /// a thread of that shard reaches the source Here with one look (`Source::via`,
    /// proofs/tla/attach/Route.tla). 0 for none.
    #[cfg(ring)]
    here: core::sync::atomic::AtomicUsize,
    /// A registration found operations of the source out, which keep its
    /// handle on the port they were issued to: it waits for the last to
    /// end (see `ops::Source::waits_for_ops`).
    #[cfg(port)]
    awaits_idle: AtomicBool,
}

/// The part of a handle its shard's driver reaches.
pub(crate) struct Source {
    fd: AtomicRaw,
    /// The descriptor a retired source had, to tell a revival with another
    /// one.
    retired_fd: AtomicRaw,
    /// Moves on when a revival brings another descriptor: a side whose
    /// state is of an older one discards it when it is next taken.
    epoch: AtomicU32,
    /// The epoch a retire left, which one revival moves on.
    retired_epoch: AtomicU32,
    kind: Kind,
    /// Set to zero linger through nuclei (`set_zero_linger`, or `set_linger` under a second), so a
    /// drop on an Apple target asks the kernel whether bytes are still unacknowledged
    /// (`waits_for_acks`).
    zero_linger: AtomicBool,
    read: Side<ReadState>,
    write: Side<WriteState>,
    /// The shards that claimed the sides as their owner.
    read_owner: owner::Owner,
    write_owner: owner::Owner,
    reg: Registration,
    /// Work that needs both sides, and what it carries (see `requests`).
    requests: AtomicU8,
    ask: Ask,
    /// As the write side's last holder left it: whether it holds bytes or a datagram the kernel
    /// has not taken (`UNSENT`), whether it waits for nothing a write edge brings
    /// (`WRITE_IDLE`, `WriteState::idle`), so the driver passes over an edge of a side only its
    /// own thread holds (`write_wants_no_edge`, proofs/tla/edgeskip/EdgeSkip.tla), and whether
    /// it holds nothing a write straight from the task's buffer must come after (`WRITE_SENDS`,
    /// `WriteState::sends_now`), so the owner of a side only its own thread holds sends on the
    /// bit alone (`send_as_owner`, proofs/tla/sendsnow/SendsNow.tla). One byte, so a release
    /// publishes them all with one store.
    unsent: AtomicU8,
    /// A datagram socket's words for the calls made with no guard.
    #[cfg(unix)]
    quick: quick::Quick,
    /// The ticks of a caller's clears that found a side held, for its holder.
    #[cfg(unix)]
    read_clear: clear::LeftClear,
    #[cfg(unix)]
    write_clear: clear::LeftClear,
    /// A TCP listener's: whether it asked its kernel to count what reads leave
    /// (`passes_inq`).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    inq_children: AtomicU8,
    /// Completions of the sides' ring operations, for their holders.
    #[cfg(completion)]
    read_done: ops::Mailbox,
    #[cfg(completion)]
    write_done: ops::Mailbox,
    /// A multishot receive's or accept's arrivals, from its ring's thread to
    /// the read side's holder, in order, each with the epoch it came in.
    #[cfg(ring)]
    read_arrivals: crate::rt::shard::counted::LazyCounted<(ring::Arrival, u32)>,
    /// The sides' operations in the kernel's hands: a retire waits until
    /// none is.
    #[cfg(completion)]
    ops_out: core::sync::atomic::AtomicU8,
    /// The sides' operation slots on a port, and what a handle opened for
    /// synchronous IO needs.
    #[cfg(port)]
    port: port::PortState,
}

// SAFETY: the sides guard their contents; `reg.shard` is touched only with
// both sides held, and `ask` by its own protocol (see `requests`).
unsafe impl Send for Source {}
// SAFETY: as for `Send`.
unsafe impl Sync for Source {}

impl Source {
    /// Whether the source's operations run on a ring.
    #[cfg(ring)]
    fn on_ring(&self) -> bool {
        self.reg.ops.load(Ordering::Acquire)
    }

    #[cfg(not(ring))]
    fn on_ring(&self) -> bool {
        false
    }

    /// Whether the ring the source is attached to receives its UDP datagrams ahead (see
    /// `ShardRing::datagrams_ahead`).
    #[cfg(ring)]
    fn datagrams_ahead(&self) -> bool {
        self.reg.datagrams_ahead.load(Ordering::Acquire)
    }

    /// The source registers with a shard whose ring receives UDP datagrams ahead (`ahead`), or
    /// not: set before the registration, so the first receive already knows it.
    #[cfg(ring)]
    pub(crate) fn registers_with(&self, ahead: bool) {
        self.reg.datagrams_ahead.store(ahead, Ordering::Release);
    }

    #[cfg(not(ring))]
    fn datagrams_ahead(&self) -> bool {
        false
    }

    /// A source for `fd`, which the caller set non-blocking and keeps open
    /// for the source's life (until it is retired or closed).
    pub(crate) fn new(fd: Raw, kind: Kind) -> Arc<Self> {
        Self::made(fd, kind, ReadState::default())
    }

    /// A source for `fd`, a TCP stream whose kernel counts what its reads leave already (one
    /// accepted from a listener that asked it, see [`passes_inq`](Self::passes_inq)).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn new_counting(fd: Raw, kind: Kind) -> Arc<Self> {
        Self::made(fd, kind, ReadState::counting())
    }

    /// [`new`](Self::new) with the read side's state `read`.
    #[inline(always)]
    fn made(fd: Raw, kind: Kind, read: ReadState) -> Arc<Self> {
        // Made in place: a source is large, and `Arc::new` (or one write of the whole) would
        // build it on the stack and copy it into the allocation.
        let source = Arc::<Self>::new_uninit();
        let slot = Arc::as_ptr(&source).cast_mut().cast::<Self>();
        // SAFETY: the allocation is fresh and this is its one count, so nothing else reads it
        // while it is written; `as_ptr` keeps the allocation's own provenance. Each field is
        // written once, through its own place, so no whole source is built anywhere first.
        unsafe {
            addr_of_mut!((*slot).fd).write(AtomicRaw::new(fd));
            addr_of_mut!((*slot).retired_fd).write(AtomicRaw::new(NO_FD));
            addr_of_mut!((*slot).epoch).write(AtomicU32::new(0));
            addr_of_mut!((*slot).retired_epoch).write(AtomicU32::new(0));
            addr_of_mut!((*slot).kind).write(kind);
            addr_of_mut!((*slot).zero_linger).write(AtomicBool::new(false));
            addr_of_mut!((*slot).read).write(Side::biased(read));
            addr_of_mut!((*slot).write).write(Side::biased(WriteState::default()));
            addr_of_mut!((*slot).read_owner).write(owner::Owner::new());
            addr_of_mut!((*slot).write_owner).write(owner::Owner::new());
            addr_of_mut!((*slot).reg).write(Registration {
                state: AtomicU8::new(UNREGISTERED),
                token: AtomicU64::new(NO_TOKEN),
                shard: UnsafeCell::new(None),
                #[cfg(completion)]
                ops: AtomicBool::new(false),
                #[cfg(ring)]
                slot: AtomicU32::new(u32::MAX),
                #[cfg(ring)]
                datagrams_ahead: AtomicBool::new(false),
                home: core::sync::atomic::AtomicUsize::new(0),
                #[cfg(ring)]
                here: core::sync::atomic::AtomicUsize::new(0),
                #[cfg(port)]
                awaits_idle: AtomicBool::new(false),
            });
            addr_of_mut!((*slot).requests).write(AtomicU8::new(0));
            addr_of_mut!((*slot).ask).write(Ask::default());
            addr_of_mut!((*slot).unsent).write(AtomicU8::new(0));
            #[cfg(unix)]
            addr_of_mut!((*slot).quick).write(quick::Quick::new(kind));
            #[cfg(unix)]
            addr_of_mut!((*slot).read_clear).write(clear::LeftClear::default());
            #[cfg(unix)]
            addr_of_mut!((*slot).write_clear).write(clear::LeftClear::default());
            #[cfg(any(target_os = "linux", target_os = "android"))]
            addr_of_mut!((*slot).inq_children).write(AtomicU8::new(INQ_UNASKED));
            #[cfg(completion)]
            addr_of_mut!((*slot).read_done).write(ops::Mailbox::default());
            #[cfg(completion)]
            addr_of_mut!((*slot).write_done).write(ops::Mailbox::default());
            #[cfg(ring)]
            addr_of_mut!((*slot).read_arrivals)
                .write(crate::rt::shard::counted::LazyCounted::new());
            #[cfg(completion)]
            addr_of_mut!((*slot).ops_out).write(core::sync::atomic::AtomicU8::new(0));
            #[cfg(port)]
            addr_of_mut!((*slot).port).write(Default::default());
        }
        // SAFETY: every field was written above.
        let source = unsafe { source.assume_init() };
        // Names every field, so one added to the source and not written above fails the build.
        let Self {
            fd: _,
            retired_fd: _,
            epoch: _,
            retired_epoch: _,
            kind: _,
            zero_linger: _,
            read: _,
            write: _,
            read_owner: _,
            write_owner: _,
            reg: _,
            requests: _,
            ask: _,
            unsent: _,
            #[cfg(unix)]
                quick: _,
            #[cfg(unix)]
                read_clear: _,
            #[cfg(unix)]
                write_clear: _,
            #[cfg(any(target_os = "linux", target_os = "android"))]
                inq_children: _,
            #[cfg(completion)]
                read_done: _,
            #[cfg(completion)]
                write_done: _,
            #[cfg(ring)]
                read_arrivals: _,
            #[cfg(completion)]
                ops_out: _,
            #[cfg(port)]
                port: _,
        } = &*source;
        source
    }

    pub(crate) fn kind(&self) -> Kind {
        self.kind
    }

    /// Marks the stream as set to zero linger through nuclei, or not.
    pub(crate) fn set_zero_linger(&self, on: bool) {
        self.zero_linger.store(on, Ordering::Relaxed);
    }

    /// Whether the stream was set to zero linger through nuclei.
    pub(crate) fn zero_linger(&self) -> bool {
        self.zero_linger.load(Ordering::Relaxed)
    }

    /// Whether a drop of the stream resets it: a TCP stream set to zero linger through nuclei.
    #[cfg(any(test, target_vendor = "apple"))]
    pub(crate) fn resets_at_close(&self) -> bool {
        self.kind == Kind::Tcp && self.zero_linger.load(Ordering::Relaxed)
    }

    /// Whether a zero-linger stream's reset first waits for the peer's acknowledgements, both in
    /// the drop (a stream with nothing behind still goes to a linger task) and in the linger. Only
    /// on Apple targets: the stream was set to zero linger through nuclei, its peer is a loopback
    /// address, and its kernel holds bytes the peer has not acknowledged, which that loopback's
    /// reset could overtake (proofs/tla/close/AbortAcks.tla, `L_drop`). Elsewhere the reset
    /// follows the drain at once.
    pub(crate) fn waits_for_acks(&self, fd: Raw) -> bool {
        #[cfg(target_vendor = "apple")]
        {
            self.resets_at_close()
                && crate::io::sys::peer_is_loopback(fd)
                && crate::io::sys::unacked(fd).is_some_and(|n| n > 0)
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = fd;
            false
        }
    }

    /// Whether a connection this TCP listener accepts now starts with its kernel counting what
    /// its reads leave (`TCP_INQ`, which a TCP socket takes from the listener it is accepted
    /// from), so its first read sets nothing. The listener asks it of its kernel once, at its
    /// first accept on a poller (a ring's receives need no count); the connection of that
    /// accept, made before, asks for its own. One that was queued before and is marked anyway
    /// reads as one whose kernel gives no count.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn passes_inq(&self) -> bool {
        match self.inq_children.load(Ordering::Relaxed) {
            INQ_ON => true,
            INQ_UNASKED if self.kind == Kind::TcpListener && !self.on_ring() => {
                let on = self
                    .fd()
                    .is_ok_and(|fd| crate::io::sys::enable_inq(fd, true));
                self.inq_children
                    .store(if on { INQ_ON } else { INQ_OFF }, Ordering::Relaxed);
                false
            }
            _ => false,
        }
    }

    /// The hooks of a poll's or a request's hold.
    fn hooks(self: &Arc<Self>) -> SourceHooks<'_> {
        self.hooks_in(None)
    }

    /// [`hooks`](Self::hooks) for a step that knows the shard its thread
    /// runs, so the hooks do not look it up again.
    fn hooks_in<'a>(
        self: &'a Arc<Self>,
        shard: Option<&'a crate::rt::shard::Shard>,
    ) -> SourceHooks<'a> {
        SourceHooks {
            src: self,
            shard,
            claim: None,
            #[cfg(readiness)]
            token: None,
        }
    }

    /// The descriptor, unless the source is retired.
    pub(crate) fn raw_fd(&self) -> io::Result<Raw> {
        self.fd()
    }

    /// The descriptor for a poll: the handle revived the source before it
    /// polled, so it is never stale here.
    #[inline(always)]
    fn fd(&self) -> io::Result<Raw> {
        match self.fd.load(Ordering::Acquire) {
            NO_FD => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the handle's IO object is not in place",
            )),
            fd => Ok(fd),
        }
    }

    /// Runs `f` with the way this thread reaches the descriptor: calls on
    /// it (epoll, kqueue, and regular files everywhere), or the operations
    /// of the ring the source is registered with. A source about to
    /// register with a ring (this thread's shard runs one, or the
    /// process's shards do) registers before its first operation, which
    /// waits until the registration is in place.
    #[inline(always)]
    fn with_io<R>(self: &Arc<Self>, f: impl FnOnce(Io<'_>) -> R) -> io::Result<R> {
        let fd = self.fd()?;
        // Every source but a regular file is reached from the shard this thread runs, as long
        // as `held` lives. One call of `f`, so it is inlined here.
        #[cfg(completion)]
        let held = (self.kind != Kind::File).then(context::current_held);
        #[cfg(completion)]
        let io = match &held {
            Some(held) => Io {
                via: self.via(fd, held.shard())?,
                shard: held.shard(),
            },
            None => Self::file_io(fd)?,
        };
        #[cfg(not(completion))]
        let io = Self::file_io(fd)?;
        #[cfg(completion)]
        let not_yet = matches!(io.via, Via::Ops(route::Route::NotYet));
        let out = f(io);
        #[cfg(completion)]
        if not_yet {
            self.submit_if_registered(io.shard);
        }
        Ok(out)
    }

    /// The way a regular file's step reaches its descriptor `fd` (and, where no completion
    /// driver is built, every source's): calls on it, from no shard.
    #[inline(always)]
    fn file_io(fd: Raw) -> io::Result<Io<'static>> {
        #[cfg(readiness)]
        return Ok(Io {
            via: Via::Fd(fd),
            shard: None,
        });
        // A regular file's IO goes through the file's jobs, never here.
        #[cfg(not(readiness))]
        {
            let _ = fd;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a regular file is read and written through its handle",
            ))
        }
    }

    /// How this thread's step reaches the descriptor `fd` (see [`with_io`](Self::with_io)).
    #[cfg(completion)]
    #[inline(always)]
    fn via<'a>(
        self: &'a Arc<Self>,
        fd: Raw,
        current: Option<&'a crate::rt::shard::Shard>,
    ) -> io::Result<Via<'a>> {
        // A thread of the ring shard the source is registered with: Here, with one look.
        #[cfg(ring)]
        if let Some(shard) = current
            && let Some(ring) = shard.ring()
            && self.reg.here.load(Ordering::Acquire) == shard.shared_addr()
        {
            return Ok(Via::Ops(route::Route::Here {
                ring,
                source: self,
                file: self.reg.slot.load(Ordering::Acquire),
            }));
        }
        if !self.reg.ops.load(Ordering::Acquire) {
            // Registered with a poller, or about to register where no ring
            // runs: the driver's calls. The registration is looked at first,
            // one load, where the look for a ring may be a call.
            #[cfg(readiness)]
            if self.reg.state.load(Ordering::Acquire) == REGISTERED
                || !current.map_or_else(crate::rt::runtime::service_rings, |s| s.ring().is_some())
            {
                return Ok(Via::Fd(fd));
            }
            #[cfg(not(readiness))]
            let _ = fd;
            self.ensure_registered()?;
        }
        Ok(Via::Ops(
            self.route(current).unwrap_or(route::Route::NotYet),
        ))
    }

    /// How a poll of `side` reaches the descriptor when it runs on the shard the source is
    /// registered with and takes `side` as that shard's owner; `None` for any other poll, which
    /// finds its way as [`with_io`](Self::with_io) does. Only the shard's fixed parts are looked
    /// at here: the owner's step marks its call before it touches the rest (`After::enter`). A
    /// source registered with that shard is reached as `via` finds (the ring's operations Here,
    /// else the poller's calls on the descriptor); and a side that shard claimed is taken biased
    /// (as `Hooks::owner` and `Side::owned_by` find).
    #[inline(always)]
    fn here<'a, S>(self: &'a Arc<Self>, side: &Side<S>) -> Option<Io<'a>> {
        if self.kind == Kind::File {
            return None;
        }
        let shard = context::running(context::local())?;
        let addr = shard.shared_addr();
        let fd = self.fd.load(Ordering::Acquire);
        if fd == NO_FD || self.reg.home.load(Ordering::Relaxed) != addr || !side.owned_by(addr) {
            return None;
        }
        #[cfg(ring)]
        if let Some(ring) = shard.ring()
            && self.reg.here.load(Ordering::Acquire) == addr
        {
            return Some(Io {
                via: Via::Ops(route::Route::Here {
                    ring,
                    source: self,
                    file: self.reg.slot.load(Ordering::Acquire),
                }),
                shard: Some(shard),
            });
        }
        #[cfg(readiness)]
        if !self.on_ring() && self.reg.state.load(Ordering::Acquire) == REGISTERED {
            return Some(Io {
                via: Via::Fd(fd),
                shard: Some(shard),
            });
        }
        None
    }

    /// The route was read before the sides were taken: a registration that
    /// finished meanwhile submitted nothing for what the step left, so the
    /// sides are asked to submit.
    #[cfg(completion)]
    #[cold]
    #[inline(never)]
    fn submit_if_registered(self: &Arc<Self>, current: Option<&crate::rt::shard::Shard>) {
        if self.reg.state.load(Ordering::Acquire) == REGISTERED {
            let mut after = After::default();
            let hooks = self.hooks_in(current);
            self.read.defer(read_work::SUBMIT, &mut after, &hooks);
            self.write.defer(write_work::SUBMIT, &mut after, &hooks);
            self.settle(after);
        }
    }

    /// No ring operation of the source can be in the kernel's hands.
    #[cfg(not(completion))]
    fn ops_idle(&self) -> bool {
        true
    }

    /// The descriptor the driver's part runs on, with a side held: for the
    /// driver's own edge, only while `token` is the registration in place.
    fn serving_fd(&self, token: Option<u64>) -> Option<Raw> {
        if token.is_some_and(|t| self.reg.token.load(Ordering::Acquire) != t) {
            return None;
        }
        match self.fd.load(Ordering::Acquire) {
            NO_FD => None,
            fd => Some(fd),
        }
    }

    /// Whether a side last saw an older epoch than the source's: if so it
    /// catches up, and its state is of a descriptor that is gone.
    #[inline(always)]
    fn catch_up(&self, seen: &mut u32) -> bool {
        let now = self.epoch.load(Ordering::Acquire);
        if *seen == now {
            return false;
        }
        *seen = now;
        true
    }

    /// What every step leaves for once no guard is held: a side that ran out
    /// of buffers waits for one of this thread's pool, then the wakes and
    /// drops.
    #[inline(always)]
    fn settle(self: &Arc<Self>, after: After) {
        if let Err(after) = after.settle_light() {
            self.settle_rest(after);
        }
    }

    /// [`settle`](Self::settle) of an owner's step, which `After::enter` may have marked: its
    /// call ends before what the step left is woken.
    #[inline(always)]
    fn settle_owned(self: &Arc<Self>, after: After) {
        if let Err(after) = after.settle_light_owned() {
            self.settle_rest(after);
        }
    }

    /// [`settle`](Self::settle) for a step that left something, or one of a marked call
    /// (`After::enter`) that left more than a waker, whose call ends first.
    #[inline(never)]
    fn settle_rest(self: &Arc<Self>, mut after: After) {
        if after.marked() {
            context::unmark_call();
        }
        self.kick(&mut after);
        if after.starved() {
            Arc::clone(self).wait_for_buffer();
        }
        after.run();
    }

    /// Posts the ring thread the submit a side of a ring source asked for.
    #[cfg_attr(
        not(ring),
        expect(unused_variables, reason = "only a ring source kicks")
    )]
    #[inline(always)]
    fn kick(self: &Arc<Self>, after: &mut After) {
        #[cfg(ring)]
        if let Some(home) = after.take_kick() {
            home.post_io(crate::rt::shard::IoOp::RingKick(Arc::clone(self)));
        }
    }

    /// Has this thread's pool wake the source when a buffer comes back. May
    /// wake at once, so no borrowed view of the source may be live.
    pub(crate) fn wait_for_buffer(self: Arc<Self>) {
        crate::buf::with_pool(|pool| {
            if let Some(pool) = pool {
                pool.wait_for_return(self.into());
            }
        });
    }

    /// The end of a poll: settles, and makes sure a driver watches the
    /// source when the poll waits or left work to it.
    #[inline(always)]
    fn finish_poll<R>(
        self: &Arc<Self>,
        after: After,
        poll: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        let watch = after.must_register() || poll.is_pending();
        self.settle(after);
        if watch && let Err(err) = self.ensure_registered() {
            return Poll::Ready(Err(err));
        }
        poll
    }

    /// [`finish_poll`](Self::finish_poll) of an owner's poll, which `After::enter` may have
    /// marked ([`settle_owned`](Self::settle_owned)).
    #[inline(always)]
    fn finish_owned_poll<R>(
        self: &Arc<Self>,
        after: After,
        poll: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        let watch = after.must_register() || poll.is_pending();
        self.settle_owned(after);
        if watch && let Err(err) = self.ensure_registered() {
            return Poll::Ready(Err(err));
        }
        poll
    }

    /// Makes sure the driver of some shard watches the source: the current
    /// shard's, or (on a thread that runs none) one of the runtime's.
    #[inline(always)]
    fn ensure_registered(self: &Arc<Self>) -> io::Result<()> {
        // Registered, or being registered by another poll (readiness is
        // reported once the registration is in place). A shard that goes
        // evicts its sources first, so a registration in place has a driver.
        if self.reg.state.load(Ordering::Acquire) != UNREGISTERED {
            return Ok(());
        }
        self.register()
    }

    /// [`ensure_registered`](Self::ensure_registered) for a source no shard
    /// watches.
    #[inline(never)]
    fn register(self: &Arc<Self>) -> io::Result<()> {
        if self
            .reg
            .state
            .compare_exchange(
                UNREGISTERED,
                REGISTERING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Ok(());
        }
        // A shard that stopped (a worker going, its thread finishing what
        // the stop left) registers nothing, as `proofs/tla/attach` has it:
        // the source stays unregistered, and the tasks waiting on it are
        // woken, so the stopping shard hands them on (a dropped task hands
        // its linger to the runtime's drop, `rt::linger`) and they register
        // it where they are polled next. Waiting unwoken, they would wait
        // out their deadline.
        let registered = context::current(|current| {
            current.map(|shard| {
                if shard.shared.is_stopped() {
                    self.registration_abandoned();
                    Err(requests::stopped_shard())
                } else {
                    shard.register_source(self)
                }
            })
        });
        match registered {
            // Refused for its stop, here or by the attach, or for a
            // descriptor a retire took out (the attach set the registration
            // back to none): the tasks look again.
            Some(Err(err)) if requests::is_refused_for_now(&err) => {
                self.look_again();
                Ok(())
            }
            Some(result) => result,
            None => {
                crate::rt::runtime::service_shard().post_io(IoOp::Register(Arc::clone(self)));
                Ok(())
            }
        }
    }

    /// The shard could not even take the source in: the next wait tries
    /// again.
    pub(crate) fn registration_abandoned(&self) {
        self.reg.state.store(UNREGISTERED, Ordering::Release);
    }

    /// Deregisters the source; both sides are held by the caller, who
    /// hands their states in.
    fn detach(self: &Arc<Self>, read: &ReadState, write: &WriteState) {
        // An attach still under way on a ring's thread is undone: the ring's
        // install of the file then finds it unwanted and lets it go.
        #[cfg(ring)]
        if self.ring_attach_under_way() {
            self.abandon_ring_attach();
            return;
        }
        if self.reg.state.load(Ordering::Acquire) != REGISTERED {
            return;
        }
        // SAFETY: both sides are held.
        let shard = unsafe { (*self.reg.shard.get()).take() };
        self.clear_here();
        self.reg.state.store(UNREGISTERED, Ordering::Release);
        if let Some(shard) = shard {
            self.undo_with(&shard, read, write);
            shard.release_source(self.reg.token.load(Ordering::Acquire));
        }
        self.registration_gone();
    }

    /// What `detach` undoes on `shard`'s driver, the registration's state
    /// gone already; both sides are held.
    #[cfg_attr(not(ring), expect(unused_variables))]
    fn undo_with(self: &Arc<Self>, shard: &Arc<Shared>, read: &ReadState, write: &WriteState) {
        #[cfg(ring)]
        if self.reg.ops.swap(false, Ordering::AcqRel) {
            // The ring holds the file: the descriptor may close at once,
            // and the ring cancels what the sides have out.
            let slot = self.reg.slot.swap(u32::MAX, Ordering::AcqRel);
            self.detach_ring(shard, slot, [read.out(), write.out()]);
            return;
        }
        #[cfg(port)]
        if self.reg.ops.swap(false, Ordering::AcqRel) {
            // What the sides have out is cancelled; its packets still
            // come, to whichever port the socket goes to next. A port is
            // the only driver there.
            self.detach_port();
        }
        #[cfg(readiness)]
        {
            let fd = self.fd.load(Ordering::Acquire);
            if fd != NO_FD
                && let Some(registrar) = shard.registrar()
            {
                // Before the descriptor closes or changes hands. A failure
                // means the descriptor was already gone, and with it the
                // kernel's registration.
                let _ = registrar.delete(fd, self.kind == Kind::Tcp);
            }
        }
    }

    /// The last step of every end of a registration, with both sides held:
    /// its token and its home go. Its state went first, so no poll routes
    /// through it meanwhile, and what its shard must undo (a ring's detach
    /// with its lease, a slot to release) is in that shard's mailbox by now:
    /// the shard's wait for the end ([`registered_with`](Self::registered_with),
    /// `rt::shard::going`) sees it end only then, and finds that work there
    /// when it looks. A thread's own shard that left runs again only at its
    /// next `block_on`, so work posted to it after its look would wait there,
    /// a ring's detach holding the handle's object open.
    fn registration_gone(&self) {
        self.clear_here();
        self.reg.token.store(NO_TOKEN, Ordering::Release);
        self.reg.home.store(0, Ordering::Release);
    }

    /// Gives a retired source its descriptor again (the handle's IO object,
    /// possibly another one): the next wait registers it again. Another
    /// descriptor than before moves the epoch on, and each side discards
    /// what the old one left when it is next taken. Concurrent revivals of
    /// one object agree: the epoch moves on once, and the number is put in
    /// place once, after it.
    pub(crate) fn revive(&self, fd: Raw) {
        if self.fd.load(Ordering::Acquire) != NO_FD {
            return;
        }
        if self.retired_fd.load(Ordering::Acquire) != fd {
            let retired = self.retired_epoch.load(Ordering::Acquire);
            let _ = self.epoch.compare_exchange(
                retired,
                retired.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        let _ = self
            .fd
            .compare_exchange(NO_FD, fd, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Whether the source is retired: the handle's next poll revives it.
    #[inline]
    pub(crate) fn is_retired(&self) -> bool {
        self.fd.load(Ordering::Acquire) == NO_FD
    }

    /// Whether the source is still registered under `token` with the
    /// shard whose `Shared` is at `home`: that deregistration (an evict
    /// another thread's holder performs, say) has not happened yet. A
    /// registration with another shard since is not it, whatever its token.
    pub(crate) fn registered_with(&self, home: usize, token: u64) -> bool {
        // The token first. Every end of a registration clears `home` last
        // (`registration_gone`), with both sides held, and a registration
        // elsewhere stores its token only with both sides held, after that:
        // a token seen from it comes with `home` cleared or moved on. A
        // failed attach leaves its token, never its `home`.
        self.reg.token.load(Ordering::Acquire) == token
            && self.reg.home.load(Ordering::Acquire) == home
    }

    /// The registration with a ring shard `home` is in place: its threads reach the source Here
    /// from now on. Both sides are held, `slot` and `state` stored.
    #[cfg(ring)]
    fn publish_here(&self, home: usize) {
        // Release: a look that finds `here` finds the slot and the state stored before it.
        self.reg.here.store(home, Ordering::Release);
    }

    /// The registration goes: no thread reaches the source Here from now on, before anything of
    /// the registration changes. Both sides are held.
    fn clear_here(&self) {
        #[cfg(ring)]
        self.reg.here.store(0, Ordering::Release);
    }

    /// Whether the write side holds bytes or a datagram the kernel has not
    /// taken yet, as its last holder left it.
    pub(crate) fn has_unsent(&self) -> bool {
        self.unsent.load(Ordering::Acquire) & UNSENT != 0
    }

    /// Whether a write edge brings the write side nothing, so the driver of `shard` passes over
    /// it: only this thread ever held the side (biased to `shard`, never shared, no foreign
    /// thread came), and its last release left it idle. A foreign holder makes the side shared
    /// with a locked instruction before it holds it, so its refused write is never passed over
    /// (proofs/tla/edgeskip/EdgeSkip.tla).
    #[cfg(readiness)]
    #[inline(always)]
    fn write_wants_no_edge(&self, shard: &crate::rt::shard::Shard) -> bool {
        self.write.biased_to(shard.shared_addr())
            && self.unsent.load(Ordering::Relaxed) & WRITE_IDLE != 0
    }

    /// The driver saw readiness for `token`.
    #[cfg(readiness)]
    pub(crate) fn on_event(
        self: &Arc<Self>,
        token: u64,
        readiness: Readiness,
        shard: &crate::rt::shard::Shard,
    ) {
        // A datagram's write side that holds nothing and waits for nothing has no use for room,
        // and a send that finds the socket full raises its word before it asks the kernel
        // again (`quick`): every writable edge after that call reaches the side. Any other
        // source's word stays raised.
        let writable = readiness.writable && !self.quick.write_clear();
        let mut after = After::default();
        let hooks = SourceHooks {
            src: self,
            shard: Some(shard),
            claim: None,
            token: Some(token),
        };
        if readiness.readable {
            let unsure = if readiness.urgent || readiness.hangup {
                read_work::UNSURE
            } else {
                0
            };
            self.read.drive(&mut after, &hooks, unsure);
        }
        if writable && !self.write_wants_no_edge(shard) {
            self.write.drive(&mut after, &hooks, 0);
        }
        // If the driver's own pool ran out, the readers hear when a buffer
        // comes back and read for themselves.
        self.settle(after);
    }
}

/// Looks of a shard that leaves which found an attach still asked of it, for a test.
#[cfg(test)]
pub(crate) static ATTACH_WAITS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
impl Source {
    /// Whether the read side and the write side went to shared mode.
    pub(crate) fn shared(&self) -> (bool, bool) {
        (self.read.is_shared(), self.write.is_shared())
    }

    /// The registration in place: its shard's address and its token.
    pub(crate) fn registration(&self) -> (usize, u64) {
        (
            self.reg.home.load(Ordering::SeqCst),
            self.reg.token.load(Ordering::SeqCst),
        )
    }

    /// Claims the registration, as `register` does before it posts it: for a test that posts it
    /// by hand.
    #[cfg(ring)]
    pub(crate) fn claim_registration(&self) -> bool {
        self.reg
            .state
            .compare_exchange(
                UNREGISTERED,
                REGISTERING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Whether the registration is claimed and not made yet.
    #[cfg(ring)]
    pub(crate) fn is_registering(&self) -> bool {
        self.reg.state.load(Ordering::SeqCst) == REGISTERING
    }

    /// Whether a lease on the handle's object is out (a ring's mailbox may hold it).
    #[cfg(ring)]
    pub(crate) fn is_leased(&self) -> bool {
        self.ask.keep.leased()
    }

    /// The read side as a line, for a test that failed: its guard's words,
    /// and what it holds unless it is held.
    pub(crate) fn read_report(self: &Arc<Self>) -> String {
        let (word, deferred) = self.read.words();
        let held = match self.read.try_hold() {
            Some(mut held) => {
                let line = held.get().report();
                let mut after = After::default();
                held.release(&mut after, &self.hooks());
                after.run();
                line
            }
            None => "held".into(),
        };
        format!("guard {word:#x}, deferred {deferred:#x}: {held}")
    }

    /// The write side and the registration as a line, for a test that
    /// failed: its guard's words, what it holds unless it is held, the
    /// registration's state and the operations out.
    pub(crate) fn write_report(self: &Arc<Self>) -> String {
        let (word, deferred) = self.write.words();
        let held = match self.write.try_hold() {
            Some(mut held) => {
                let line = held.get().report();
                let mut after = After::default();
                held.release(&mut after, &self.hooks());
                after.run();
                line
            }
            None => "held".into(),
        };
        #[cfg(completion)]
        let ops = format!(
            ", ops registered {}, ops out {}",
            self.reg.ops.load(Ordering::SeqCst),
            self.ops_out.load(Ordering::SeqCst)
        );
        #[cfg(not(completion))]
        let ops = String::new();
        format!(
            "guard {word:#x}, deferred {deferred:#x}: {held}; registration {}, retired {}{ops}",
            self.reg.state.load(Ordering::SeqCst),
            self.is_retired(),
        )
    }

    pub(crate) fn has_read_ahead(self: &Arc<Self>) -> bool {
        let mut after = After::default();
        let hooks = self.hooks();
        self.read.try_hold().is_some_and(|mut held| {
            let found = held.get().has_result();
            held.release(&mut after, &hooks);
            found
        })
    }

    fn has_write_behind(self: &Arc<Self>) -> bool {
        let mut after = After::default();
        let hooks = self.hooks();
        self.write.try_hold().is_some_and(|mut held| {
            let found = held.get().has_behind();
            held.release(&mut after, &hooks);
            found
        })
    }
}

impl Source {
    /// A thread whose heavy fence failed left work on the sides: this shard's
    /// thread takes and lets go of each, as their owner, which serves it.
    #[cfg(not(ring))]
    pub(crate) fn touch(self: &Arc<Self>, shard: &crate::rt::shard::Shard) {
        let mut after = After::default();
        let hooks = self.hooks_in(Some(shard));
        self.read.defer(0, &mut after, &hooks);
        self.write.defer(0, &mut after, &hooks);
        self.settle(after);
    }
}

/// A source woken as a buffer came back to a pool it ran out of: its tasks
/// waiting for a buffer try again.
impl Wake for Source {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut after = After::default();
        let hooks = self.hooks();
        self.read.defer(read_work::UNSTARVE, &mut after, &hooks);
        self.write.defer(write_work::UNSTARVE, &mut after, &hooks);
        self.settle(after);
    }
}

#[cfg(test)]
mod tests;
