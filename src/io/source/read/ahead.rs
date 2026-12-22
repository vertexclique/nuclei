//! A stream's read-ahead: the bytes the driver read that no task took yet,
//! in the order they came, as pieces of the pool's buffers, of lent buffers
//! whose task went away, on a ring of the receive group's buffers, and on a
//! port of the read slot's own room.

use std::collections::VecDeque;
use std::io;

use crate::buf::PoolBuf;
use crate::buf::owned::OwnedBuf;
use crate::io::side::After;
use crate::rt::shard::Shard;

/// One run of bytes read ahead.
pub(super) enum Piece {
    /// Read by the driver into a buffer of the pool.
    Pool(PoolBuf),
    /// Read into a lent buffer, from `start`, whose task went away.
    // vertexia: the caller's allocation, kept uncharged by the pool (one per
    // source at most, freed by the next reads); copy it into pool buffers if
    // kept buffers must count against the cap.
    Left { buf: Vec<u8>, start: usize },
    /// As `Left`, a lent buffer of another type than a vector, apart so that
    /// a vector's pieces reach their bytes as they always did.
    LeftOther { buf: OwnedBuf, start: usize },
    /// A buffer of the shard's receive group a multishot receive filled;
    /// it goes back to the group once taken.
    #[cfg(ring)]
    Ring(crate::rt::shard::recv::RingChunk),
    /// On a port, read into the read slot's own room, for a read the pool had
    /// no buffer for.
    #[cfg(port)]
    Room(crate::io::source::ops::Room),
}

impl Piece {
    /// The bytes a lent buffer whose task went away holds from `start`.
    pub(super) fn left(buf: OwnedBuf, start: usize) -> Self {
        match buf {
            OwnedBuf::Vec(buf) => Piece::Left { buf, start },
            buf => Piece::LeftOther { buf, start },
        }
    }

    /// The bytes the piece holds still. Inlined at every look: the reads that take a piece
    /// call it on their fast path, and the inliner's cost puts it near its limit.
    #[inline(always)]
    fn filled(&self) -> &[u8] {
        match self {
            Piece::Pool(buf) => buf.filled(),
            Piece::Left { buf, start } => buf.get(*start..).unwrap_or_default(),
            Piece::LeftOther { buf, start } => other_bytes(buf, *start),
            #[cfg(ring)]
            Piece::Ring(chunk) => chunk.bytes(),
            #[cfg(port)]
            Piece::Room(room) => room.bytes(),
        }
    }

    #[inline(always)]
    fn consume(&mut self, n: usize) {
        match self {
            Piece::Pool(buf) => buf.consume(n),
            Piece::Left { buf, start } => *start = (*start + n).min(buf.len()),
            Piece::LeftOther { buf, start } => *start = (*start + n).min(other_len(buf)),
            #[cfg(ring)]
            Piece::Ring(chunk) => chunk.consume(n),
            #[cfg(port)]
            Piece::Room(room) => room.consume(n),
        }
    }

    /// Lets go of the piece; a chunk of the receive group goes back through
    /// `shard`, the shard the caller runs, if it knows it.
    #[inline(always)]
    fn release(self, after: &mut After, shard: Option<&Shard>) {
        match self {
            Piece::Pool(buf) => after.drop_buf(buf),
            #[cfg(ring)]
            Piece::Ring(chunk) => chunk.give_back(shard),
            _ => {}
        }
        #[cfg(not(ring))]
        let _ = shard;
    }
}

/// The bytes of a lent buffer of another type than a vector from `start`.
#[inline(never)]
fn other_bytes(buf: &OwnedBuf, start: usize) -> &[u8] {
    buf.get(start..).unwrap_or_default()
}

/// How many bytes a lent buffer of another type than a vector holds.
#[inline(never)]
fn other_len(buf: &OwnedBuf) -> usize {
    buf.len()
}

/// Bytes read ahead that no task took yet, in the order they came: what
/// the driver read into the pool, what a lent buffer whose task went away
/// holds, what multishot receives handed out.
#[derive(Default)]
pub(super) struct Ahead {
    /// The first piece: a read almost always finds one piece at most, which then takes no
    /// trip through the queue.
    first: Option<Piece>,
    /// The pieces after `first`, in order; empty while `first` is.
    rest: VecDeque<Piece>,
}

impl Ahead {
    #[inline(always)]
    pub(super) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// The bytes held.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.pieces().map(|p| p.filled().len()).sum()
    }

    /// Every piece, in order.
    fn pieces(&self) -> impl Iterator<Item = &Piece> {
        self.first.iter().chain(&self.rest)
    }

    /// Takes the first piece off; the next becomes the first.
    #[inline(always)]
    fn pop_front(&mut self) -> Option<Piece> {
        let first = self.first.take();
        // The usual one has none behind it: no empty piece is moved into its place.
        if !self.rest.is_empty() {
            self.first = self.rest.pop_front();
        }
        first
    }

    /// Adds bytes that came after those held.
    #[inline(always)]
    pub(super) fn push(&mut self, piece: Piece, after: &mut After) {
        if piece.filled().is_empty() {
            piece.release(after, None);
        } else {
            self.push_held(piece);
        }
    }

    /// [`push`](Self::push) of a piece that holds some.
    #[inline(always)]
    pub(super) fn push_held(&mut self, piece: Piece) {
        if self.first.is_none() {
            self.first = Some(piece);
        } else {
            self.rest.push_back(piece);
        }
    }

    /// Takes `n` bytes off the front, letting go of the pieces emptied.
    pub(super) fn consume(&mut self, mut n: usize, after: &mut After, shard: Option<&Shard>) {
        while n > 0 {
            let Some(front) = self.first.as_mut() else {
                return;
            };
            let here = front.filled().len().min(n);
            front.consume(here);
            n -= here;
            if front.filled().is_empty()
                && let Some(done) = self.pop_front()
            {
                done.release(after, shard);
            }
        }
    }

    /// Copies bytes into `out`, in order, consumed unless `peek`; returns
    /// how many.
    #[inline(always)]
    pub(super) fn copy_into(
        &mut self,
        out: &mut [u8],
        peek: bool,
        after: &mut After,
        shard: Option<&Shard>,
    ) -> usize {
        // One piece, or a first piece that holds the whole read, the usual cases: one look at
        // its bytes. A piece that holds more than the read apart, so the length copied is the
        // read's own and is not worked out twice.
        if let Some(piece) = self.first.as_mut() {
            let src = piece.filled();
            let all = src.len();
            let room = out.len();
            if all > room {
                out.copy_from_slice(&src[..room]);
                if !peek {
                    piece.consume(room);
                }
                return room;
            }
            if all == room || self.rest.is_empty() {
                out[..all].copy_from_slice(src);
                if !peek && let Some(done) = self.pop_front() {
                    done.release(after, shard);
                }
                return all;
            }
        }
        self.copy_pieces(out, peek, after, shard)
    }

    /// [`copy_into`](Self::copy_into) from any number of pieces.
    #[inline(never)]
    fn copy_pieces(
        &mut self,
        out: &mut [u8],
        peek: bool,
        after: &mut After,
        shard: Option<&Shard>,
    ) -> usize {
        let mut n = 0;
        for piece in self.pieces() {
            let src = piece.filled();
            let take = src.len().min(out.len() - n);
            out[n..n + take].copy_from_slice(&src[..take]);
            n += take;
            if n == out.len() {
                break;
            }
        }
        if !peek {
            self.consume(n, after, shard);
        }
        n
    }

    /// Copies bytes into `bufs`, in order, and consumes them.
    pub(super) fn copy_vectored(
        &mut self,
        bufs: &mut [io::IoSliceMut<'_>],
        after: &mut After,
        shard: Option<&Shard>,
    ) -> usize {
        let mut n = 0;
        for piece in self.pieces() {
            let copied = copy_vectored_from(piece.filled(), bufs, n);
            n += copied;
            if copied < piece.filled().len() {
                break;
            }
        }
        self.consume(n, after, shard);
        n
    }

    /// Moves bytes onto the end of `buf`, as many as its spare capacity
    /// holds.
    pub(super) fn append_to(
        &mut self,
        buf: &mut OwnedBuf,
        after: &mut After,
        shard: Option<&Shard>,
    ) -> usize {
        let mut n = 0;
        for piece in self.pieces() {
            let src = piece.filled();
            let copied = crate::buf::append_spare(src, buf);
            n += copied;
            if copied < src.len() {
                break;
            }
        }
        self.consume(n, after, shard);
        n
    }

    /// Lets go of every byte held.
    pub(super) fn release(&mut self, after: &mut After) {
        for piece in self.first.take().into_iter().chain(self.rest.drain(..)) {
            piece.release(after, None);
        }
    }
}

/// Copies `src` into `bufs` after the first `skip` bytes they hold;
/// returns how many bytes it copied.
fn copy_vectored_from(src: &[u8], bufs: &mut [io::IoSliceMut<'_>], mut skip: usize) -> usize {
    let mut n = 0;
    for buf in bufs.iter_mut() {
        if skip >= buf.len() {
            skip -= buf.len();
            continue;
        }
        let room = &mut buf[skip..];
        skip = 0;
        let take = room.len().min(src.len() - n);
        room[..take].copy_from_slice(&src[n..n + take]);
        n += take;
        if n == src.len() {
            break;
        }
    }
    n
}

#[cfg(all(test, not(loom)))]
mod tests;
