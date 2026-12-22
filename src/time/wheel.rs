//! A shard's timers: a hierarchical timing wheel.
//!
//! Six levels of 64 slots, at one millisecond per slot on level 0 and 64
//! times wider on each level up: level `l` slot `s` covers the
//! milliseconds `[s * 64^l, (s + 1) * 64^l)` of the current `64^(l+1)`
//! window. A timer goes to the lowest level whose window holds both the
//! wheel's time and the timer's deadline (the highest bit in which the two
//! differ picks it), in the slot its deadline falls in. Each level keeps a
//! bitmap of its occupied slots, so the next slot to look at is a bit scan.
//! When the wheel's time reaches a slot: on level 0 its timers fire; above,
//! its timers are inserted again, which puts each on a lower level (its
//! deadline now shares a smaller window with the wheel's time), until it
//! fires on level 0 exactly at its deadline.
//!
//! Timers live in a slab of entries linked into their slot's list by index,
//! so arming and cancelling are O(1) and allocate nothing once the slab has
//! grown to the most timers alive at once. A [`TimerKey`] carries the
//! entry's generation, which each release of the entry moves on by one: a
//! key whose timer is gone reaches no entry that reuses its place until that
//! place was let go of 2^64 times, which at one reuse a nanosecond takes
//! over 580 years (`proofs/lean/Nuclei/Wheel.lean`, `stale_key_stays_stale`).
//! A timer that fires lets go of its entry as it
//! fires, and one armed for a time the wheel passed already takes none and
//! hands its waker back, so its owner has nothing to remove.
//!
//! The wheel is shard-local and knows only milliseconds since its own
//! start; the time module converts instants and rounds deadlines up, so a
//! timer never fires early. `proofs/lean/Nuclei/Wheel.lean` proves the
//! placement and cascade arithmetic this rests on, for the window and slot
//! definition `level_by_windows` gives; a property test checks the fast
//! `level_for` against it.

use core::task::Waker;

/// Bits of a slot index.
const SLOT_BITS: u32 = 6;
/// Slots per level.
const SLOTS: usize = 1 << SLOT_BITS;
/// Levels of the wheel.
const LEVELS: usize = 6;
/// How far ahead the wheel places a timer exactly: `64^6` milliseconds,
/// about 795 days. A deadline further away is placed on the top level at
/// that distance and placed again when its slot comes.
const SPAN: u64 = 1 << (SLOT_BITS as u64 * LEVELS as u64);
/// The units one slot of the top level spans.
#[cfg(all(test, any(target_os = "linux", target_os = "android", precise_timer)))]
pub(crate) const TOP_SLOT: u64 = SPAN / SLOTS as u64;
/// The end of a slot list, and of the free list.
const NIL: usize = usize::MAX;

/// A timer in the wheel. Stale once its timer is removed: every call with
/// it then does nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimerKey {
    index: usize,
    generation: u64,
}

impl TimerKey {
    /// The key of a timer that fired as it was armed: it reaches no entry.
    #[cfg(test)]
    const FIRED: Self = Self {
        index: usize::MAX,
        generation: 0,
    };
}

/// Where an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// On the free list.
    Free,
    /// Linked into a slot.
    Armed { level: u8, slot: u8 },
}

struct Entry {
    /// The deadline, in milliseconds of the wheel.
    when: u64,
    waker: Option<Waker>,
    /// The neighbours in the slot list (or, for a free entry, `next` is the
    /// next free one).
    prev: usize,
    next: usize,
    generation: u64,
    place: Place,
}

impl Entry {
    /// Links the entry in as the first of the list of `slot` on `level`,
    /// ahead of `head`.
    #[inline(always)]
    fn linked(&mut self, level: usize, slot: usize, head: usize) {
        self.prev = NIL;
        self.next = head;
        self.place = Place::Armed {
            level: level as u8,
            slot: slot as u8,
        };
    }

    /// Puts the unlinked entry, which is at `index`, on the list `free`, its
    /// key stale; answers the waker it held.
    #[inline(always)]
    fn release(&mut self, free: &mut usize, index: usize) -> Option<Waker> {
        self.place = Place::Free;
        self.generation = self.generation.wrapping_add(1);
        self.next = core::mem::replace(free, index);
        self.waker.take()
    }
}

/// One level: the head of each slot's list and which slots hold any.
struct Level {
    occupied: u64,
    heads: [usize; SLOTS],
}

impl Level {
    const fn new() -> Self {
        Self {
            occupied: 0,
            heads: [NIL; SLOTS],
        }
    }
}

/// A shard's timing wheel.
pub(crate) struct Wheel {
    /// The wheel's time: every slot before it has been processed.
    elapsed: u64,
    levels: [Level; LEVELS],
    entries: Vec<Entry>,
    free: usize,
    /// Timers armed, and the `phantom` count a shard adds while other
    /// wheels it keeps aside hold timers, so its rare branches look at them.
    armed: usize,
    /// The part of `armed` that stands for timers of other wheels.
    phantom: usize,
    /// The generation every entry of this wheel starts at: a wheel kept aside
    /// has a tag in the high bits, so no key reaches an entry of another wheel.
    tag: u64,
}

impl Default for Wheel {
    fn default() -> Self {
        Self::new()
    }
}

/// The level a deadline `when` goes to while the wheel's time is
/// `elapsed`: the level of the highest bit in which the two differ (level 0
/// when they share every bit above the slot bits).
#[inline]
fn level_for(elapsed: u64, when: u64) -> usize {
    let masked = ((elapsed ^ when) | (SLOTS as u64 - 1)).min(SPAN - 1);
    let significant = 63 - masked.leading_zeros();
    (significant / SLOT_BITS) as usize
}

/// The slot of `when` on `level`.
#[inline]
fn slot_for(when: u64, level: usize) -> usize {
    ((when >> (level as u32 * SLOT_BITS)) as usize) & (SLOTS - 1)
}

/// `level_for` by its definition: the lowest level whose window (the
/// `64^(level+1)` milliseconds around it) holds both times, or the top
/// level. What the Lean proof and the property test are written against.
#[cfg(test)]
fn level_by_windows(elapsed: u64, when: u64) -> usize {
    (0..LEVELS)
        .find(|&l| {
            let width = SLOT_BITS * (l as u32 + 1);
            elapsed >> width == when >> width
        })
        .unwrap_or(LEVELS - 1)
}

impl Wheel {
    pub(crate) const fn new() -> Self {
        Self {
            elapsed: 0,
            levels: [const { Level::new() }; LEVELS],
            entries: Vec::new(),
            free: NIL,
            armed: 0,
            phantom: 0,
            tag: 0,
        }
    }

    /// A wheel whose keys are disjoint from every wheel with another `tag`
    /// (a tag in the high bits, below which entries count their releases).
    pub(crate) const fn tagged(tag: u64) -> Self {
        let mut wheel = Self::new();
        wheel.tag = tag;
        wheel
    }

    /// Makes `armed` count `n` timers of other wheels besides its own.
    pub(crate) fn set_phantom(&mut self, n: usize) {
        self.armed = self.armed - self.phantom + n;
        self.phantom = n;
    }

    /// The wheel's time: every deadline up to it has been processed.
    #[cfg(test)]
    pub(crate) fn elapsed(&self) -> u64 {
        self.elapsed
    }

    /// How many timers are armed, those of other wheels a shard counts here
    /// included (`set_phantom`).
    pub(crate) fn armed(&self) -> usize {
        self.armed
    }

    /// Takes the waker of every timer, for a wheel whose shard goes: none
    /// fires any more. The timers stay, for their keys to remove.
    pub(crate) fn take_wakers(&mut self) -> Vec<Waker> {
        self.entries
            .iter_mut()
            .filter_map(|entry| entry.waker.take())
            .collect()
    }

    /// Arms a timer for `when`, waking `waker` once the wheel passes it. A
    /// deadline the wheel has passed already is fired at once, without a
    /// wake: the waker comes back, to drop once the caller let go of the
    /// wheel. The waker is the caller's clone, made before it borrowed the
    /// wheel: cloning is user code.
    #[inline(always)]
    pub(crate) fn insert(&mut self, when: u64, waker: Waker) -> Result<TimerKey, Waker> {
        if when <= self.elapsed {
            return Err(waker);
        }
        let index = if self.free == NIL {
            self.grow()
        } else {
            self.free
        };
        let (level, slot) = self.place_of(when);
        let head = self.push_head(level, slot, index);
        // One view of the entries from here on: their place in memory is read
        // once.
        let entries = self.entries.as_mut_slice();
        if head != NIL {
            entries[head].prev = index;
        }
        let entry = &mut entries[index];
        self.free = entry.next;
        entry.when = when;
        // A free entry holds no waker: nothing to drop.
        debug_assert!(entry.waker.is_none());
        core::mem::forget(entry.waker.replace(waker));
        entry.linked(level, slot, head);
        self.armed += 1;
        Ok(TimerKey {
            index,
            generation: entry.generation,
        })
    }

    /// Whether the timer of `key` has fired. A stale key reads as fired: its
    /// timer is gone (fired, or removed), so nothing will fire it again.
    #[inline(always)]
    pub(crate) fn is_fired(&self, key: TimerKey) -> bool {
        self.entry(key).is_none()
    }

    /// Whether the armed timer of `key` wakes the task of `waker` already.
    pub(crate) fn wakes(&self, key: TimerKey, waker: &Waker) -> bool {
        self.entry(key)
            .is_some_and(|e| e.waker.as_ref().is_some_and(|old| old.will_wake(waker)))
    }

    /// Makes `waker` the one an armed timer wakes. The waker it replaced
    /// comes back, to drop once the caller let go of the wheel; so does
    /// `waker` itself when the timer is gone.
    pub(crate) fn replace_waker(&mut self, key: TimerKey, waker: Waker) -> Option<Waker> {
        match self.live(key) {
            Some(index) => self.entries[index].waker.replace(waker),
            None => Some(waker),
        }
    }

    /// Moves the armed timer of `key` to a new deadline; one the wheel
    /// passed already fires at once, without a wake, and its key goes stale.
    /// A stale key does nothing.
    #[cfg(test)]
    pub(crate) fn reset(&mut self, key: TimerKey, when: u64, waker: &Waker) {
        let Some(index) = self.live(key) else { return };
        self.unlink(index);
        if when <= self.elapsed {
            drop(self.release(index));
            return;
        }
        let entry = &mut self.entries[index];
        entry.when = when;
        if !entry.waker.as_ref().is_some_and(|w| w.will_wake(waker)) {
            entry.waker = Some(waker.clone());
        }
        self.link(index);
    }

    /// Removes the armed timer of `key`; its key goes stale. A stale key (a
    /// timer fired or removed already) does nothing. Answers the timer's
    /// waker, to drop once the caller let go of the wheel: dropping it is
    /// user code.
    pub(crate) fn remove(&mut self, key: TimerKey) -> Option<Waker> {
        let index = self.live(key)?;
        self.unlink(index);
        self.release(index)
    }

    /// Puts the unlinked entry `index` on the free list, its key stale;
    /// answers the waker it held.
    #[inline]
    fn release(&mut self, index: usize) -> Option<Waker> {
        self.entries[index].release(&mut self.free, index)
    }

    /// The earliest time the wheel has work at: a level-0 slot whose timers
    /// fire then, or a higher slot whose timers move down then. `None` with
    /// no timer armed. What a shard's park waits for at most.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        self.next_slot().map(|(_, _, deadline)| deadline)
    }

    /// Processes every slot up to `now`: timers whose deadline passed fire,
    /// their wakers pushed to `fired` (woken by the caller once it no longer
    /// holds the wheel); timers of higher slots move down.
    pub(crate) fn advance(&mut self, now: u64, fired: &mut Vec<Waker>) {
        while let Some((level, slot, deadline)) = self.next_slot() {
            if deadline > now {
                break;
            }
            self.elapsed = deadline;
            let mut index = self.levels[level].heads[slot];
            self.levels[level].heads[slot] = NIL;
            self.levels[level].occupied &= !(1 << slot);
            while index != NIL {
                let entry = &mut self.entries[index];
                let next = entry.next;
                if entry.when <= now {
                    self.armed -= 1;
                    // Fired: the entry goes, and its key reads as fired.
                    let waker = entry.release(&mut self.free, index);
                    if let Some(waker) = waker {
                        fired.push(waker);
                    }
                } else {
                    // Not due yet: placed again, on a lower level (or, for a
                    // deadline beyond the wheel's span, on the top level).
                    self.armed -= 1;
                    self.link(index);
                }
                index = next;
            }
        }
        self.elapsed = self.elapsed.max(now);
    }

    /// The next occupied slot at or after the wheel's time, lowest deadline
    /// first: `(level, slot, deadline)`.
    fn next_slot(&self) -> Option<(usize, usize, u64)> {
        let mut best: Option<(usize, usize, u64)> = None;
        for (level, lv) in self.levels.iter().enumerate() {
            if lv.occupied == 0 {
                continue;
            }
            let shift = level as u32 * SLOT_BITS;
            let now_slot = slot_for(self.elapsed, level);
            let range = 1u64 << (shift + SLOT_BITS);
            let window = self.elapsed & !(range - 1);
            // The first occupied slot after the wheel's position, in this
            // window. A timer is never placed at or behind the position,
            // except on the top level, where a deadline in the next window (or
            // beyond the span) goes: those slots come after every slot of
            // this window, in their own order.
            let after = if now_slot + 1 < SLOTS {
                lv.occupied & (u64::MAX << (now_slot + 1))
            } else {
                0
            };
            let (slot, deadline) = if after != 0 {
                let slot = after.trailing_zeros() as usize;
                (slot, window + ((slot as u64) << shift))
            } else {
                debug_assert_eq!(
                    level,
                    LEVELS - 1,
                    "a timer behind the wheel on level {level}"
                );
                let slot = lv.occupied.trailing_zeros() as usize;
                (slot, window + range + ((slot as u64) << shift))
            };
            if best.is_none_or(|(_, _, d)| deadline < d) {
                best = Some((level, slot, deadline));
            }
        }
        best
    }

    /// Links an entry into the slot its deadline belongs to now.
    fn link(&mut self, index: usize) {
        let (level, slot) = self.place_of(self.entries[index].when);
        let head = self.push_head(level, slot, index);
        if head != NIL {
            self.entries[head].prev = index;
        }
        self.entries[index].linked(level, slot, head);
        self.armed += 1;
    }

    /// The level and the slot a deadline `when` belongs to now.
    #[inline(always)]
    fn place_of(&self, when: u64) -> (usize, usize) {
        // A deadline beyond the span is placed at the span's edge.
        let placed = when.min(self.elapsed + SPAN - 1);
        let level = level_for(self.elapsed, placed);
        (level, slot_for(placed, level))
    }

    /// Makes the entry `index` the first of its slot's list; answers the one
    /// before.
    #[inline(always)]
    fn push_head(&mut self, level: usize, slot: usize, index: usize) -> usize {
        let lv = &mut self.levels[level];
        lv.occupied |= 1 << slot;
        core::mem::replace(&mut lv.heads[slot], index)
    }

    /// Unlinks an armed entry from its slot.
    fn unlink(&mut self, index: usize) {
        let (prev, next, level, slot) = {
            let entry = &self.entries[index];
            let Place::Armed { level, slot } = entry.place else {
                return;
            };
            (entry.prev, entry.next, level as usize, slot as usize)
        };
        if prev == NIL {
            self.levels[level].heads[slot] = next;
            if next == NIL {
                self.levels[level].occupied &= !(1 << slot);
            }
        } else {
            self.entries[prev].next = next;
        }
        if next != NIL {
            self.entries[next].prev = prev;
        }
        self.armed -= 1;
    }

    /// A new free entry, the last of the free list.
    #[cold]
    #[inline(never)]
    fn grow(&mut self) -> usize {
        let index = self.entries.len();
        self.entries.push(Entry {
            when: 0,
            waker: None,
            prev: NIL,
            next: NIL,
            generation: self.tag,
            place: Place::Free,
        });
        index
    }

    /// Moves the generation of the free entry `key` named on by `releases`,
    /// as that many timers armed in its place and let go of would.
    #[cfg(test)]
    fn age(&mut self, key: TimerKey, releases: u64) {
        let entry = &mut self.entries[key.index];
        assert_eq!(entry.place, Place::Free, "only a free entry ages");
        entry.generation = entry.generation.wrapping_add(releases as _);
    }

    /// The entry of a key that is not stale.
    #[inline(always)]
    fn entry(&self, key: TimerKey) -> Option<&Entry> {
        self.entries
            .get(key.index)
            .filter(|e| e.generation == key.generation && e.place != Place::Free)
    }

    /// The index of a key that is not stale.
    fn live(&self, key: TimerKey) -> Option<usize> {
        self.entry(key).map(|_| key.index)
    }
}

#[cfg(test)]
mod tests;
