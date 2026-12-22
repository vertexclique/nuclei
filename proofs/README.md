# Proofs of nuclei

## What is checked, in plain words

nuclei's bounded channel (`nuclei::sync::mpsc::channel`) has a fixed number of slots. A sender
takes a slot before it puts a value in, and the receiver gives a slot back for every value it
takes out. When no slot is free, a sender waits in line, and the line is served strictly first
come, first served: slots that come free are set aside for the oldest waiter until it has all
it asked for, and nobody behind it, however little it asks for, gets a slot first. A waiter may
give up (its future is dropped); whatever was set aside or handed to it then goes on to the
next one. The receiver can close the channel, after which no new value gets in, and it can drop
it.

Many threads do this at once, and a bug in that kind of code often shows up only when their
steps happen in one particular order. A test can run millions of times without hitting that
order. A proof does not run the code and hope: it takes a precise description of the code and
checks every case the description allows. Two tools do the checking here, and they work
together:

- **TLA+** (checked by TLC) looks at several threads at once, every order of their steps, but
  only for small sizes: two slots, one or two senders with one to three operations each, and a
  receiver.
- **Lean** looks at one thread doing one whole operation at a time, but for every size and
  every sequence of operations.

What a check covers is said with it, and nothing beyond.

### A worked example: why a `try_send` must not take a free slot

Take a channel of one slot, two senders A and B, and the receiver R.

1. A sends a value: the slot is taken.
2. B sends and finds no slot. It joins the line and sleeps.
3. R takes A's value and gives its slot back. In the code that is one atomic addition to a
   counter. Handing the slot to B is a separate step a moment later: the "pass" over the line.
4. Between the two, A calls `try_send`, which never waits. It sees a free slot.

If A took it, it would get ahead of B, who has waited longer. The rule that prevents it: an
attempt that does not wait refuses while the line's `QUEUED` bit is up. The TLA+ model has a
configuration that takes this one rule away (`tla/mpsc/M_try_ignores_queue.cfg`), and TLC finds
the bad order and writes it down step by step (`tla/mpsc/out/M_try_ignores_queue_counterexample.txt`,
written by the run). With the rule in place (`tla/mpsc/BC_try.cfg`), TLC checks every order of
the same program and finds none.

### A second example: a waiter that leaves passes its share on

A channel of three slots, in the order things happen (this run is computed by Lean in
`lean/Nuclei/FairSemaphore/Theorems.lean`, `example_ops`):

1. Request 0 takes all 3 slots.
2. Request 1 asks for 2 and waits; request 2 asks for 1 and waits behind it.
3. Request 0 gives its 3 slots back. Request 1 is at the front: 2 slots are set aside for it
   and it is granted. The third goes to request 2. No slot is free.
4. Request 3 asks for 3 and waits. Request 1 gives its 2 back: both are set aside for request
   3, which still lacks one. Request 4 asks for 1 and waits behind request 3, even though 2
   slots came back a moment ago: they belong to request 3 now.
5. Request 3 is dropped. Its 2 set-aside slots are not lost: they go to request 4, the next in
   line, which is granted, and the one left over is free again.

The Lean proofs show that this is not luck of the example: for every sequence of operations,
no slot is lost or made up, and a dropped front waiter's share goes to the next waiter. The
TLA+ model checks the same with the steps of several threads interleaved, including the
moment a waiter is dropped while a pass is granting it.

## The tools

| tool | what it checks here | how far a check goes |
|------|---------------------|----------------------|
| TLA+, checked by TLC (`tla/`) | the bounded channel at the grain of its atomic steps: the semaphore's state word, the arrival stack, the waiting line and its set-aside, every waiter node, the drain pass, the waker handshake, cancellation, permits, the receiver's receive, close and drop; the one-shot channel, the runtime's task, the park handshake, the remote timer, the guard of an IO source's side, the reads and writes from a task's own buffer and a source's operations on its shard's ring the same way (sections below) | every order of every thread's steps, for the slots, senders and programs each configuration sets |
| Lean 4 (`lean/`) | the bookkeeping of the fair semaphore: conservation of slots, first come first served, the hand-on of a dropped waiter's share, the close; the one-shot channel's ownership, the task's references, future and output, the timer wheel's arithmetic and a ring's file slots (sections below) | every sequence of operations and every size, for a model of one thread doing one whole operation at a time |

The loom models in `src/sync/loom_tests/mpsc.rs` complement both: they run the real Rust code
under every interleaving loom reaches (with the weak memory orderings of the atomics), for a
handful of operations.

## How to run them

TLA+ needs Java on `PATH` (CI uses Java 21). The runner fetches the pinned TLA+ tools (release
v1.7.4, checked against its SHA-256) on first use, or takes the jar named by `TLA2TOOLS`:

```sh
bash proofs/tla/run_tlc.sh mpsc                  # every configuration; rewrites tla/mpsc/tlc-run.txt
bash proofs/tla/run_tlc.sh mpsc BC_try M_try_ignores_queue   # only those
bash proofs/tla/run_tlc.sh all                   # every family
```

The model is written in PlusCal, an algorithm language that the TLA+ tools translate into a
TLA+ specification. The runner copies the family into a temporary directory and translates it
there before it checks it, so the translation is never stored in the tree and can never be
out of date. It compares each configuration's result with the family's `EXPECTED.txt` and
exits non-zero on any mismatch; a configuration expected to break something keeps its trace in
`tla/mpsc/out/` (not kept in the tree). `tla/mpsc/tlc-run.txt` records the last full run:
states, time and result of every configuration.

Lean: install elan once (`curl https://elan.lean-lang.org/elan-init.sh -sSf | sh`); it fetches
the Lean release `lean/lean-toolchain` names (4.35.0) on first use. Then:

```sh
bash proofs/lean/check.sh          # the scan for unfinished proofs, the build, the axiom check
bash proofs/lean/check.sh build    # `lake build`, failing on any warning
bash proofs/lean/check.sh sorry    # fail if `sorry` or `admit` appears in a Lean source
bash proofs/lean/check.sh axioms   # fail unless every theorem rests only on Lean's standard axioms
```

CI runs both: `.github/workflows/tla.yml` (every TLA+ family) and `.github/workflows/lean.yml`
(build, scan, axioms), each with its tools pinned by checksum.

## What the TLA+ model checks

`tla/mpsc/BoundedChannel.tla` is the algorithm; `tla/mpsc/MC_BoundedChannel.tla` holds the
programs the configurations run. One labelled step of the algorithm is one atomic step of the
code (a compare-and-swap, a fetch-and-add, a load), named after the Rust function it stands
for, with two exceptions the spec's header explains: the pass's look past withdrawn waiters at
the head of the line is one step, and so is the receiver's look at the queue and the sender
count. The message queue is a sequence of cells in the order sends claimed them: a send claims
its cell in one step and writes its value in a later one, as the channel's ring and radix queues
do (src/sync/mpsc/queue/ring.rs and radix.rs), so the receiver can find the oldest cell claimed
and not written yet. It then takes nothing, reads the
sender count, which that send keeps above zero, and waits for that send's wake, which comes
after the write. Every line carries a comment.

The properties:

| property | what it says |
|----------|--------------|
| `Conservation` | every slot is free, set aside, held by a grant, held as a permit, on its way back, or carrying a value in the queue: the counts add up to the channel's size, and the queue never holds more values than there are slots |
| `FifoFair` | a request that was already waiting when another began is never still waiting once that other one has its slots; a `try_` that took slots counts too, and so does a `reserve_many` |
| `CloseSemantics` | after the close no slot leaves the free count, and every operation that began after the close fails |
| `CloseReturnsShare` | once the channel is closed and no pass is running, nothing is set aside any more: the close's pass hands every share back to the free count |
| `EndMeansDrained` | once a receive returned the end of the channel, no value ever goes in again |
| `ExactlyOnce` | every value put in is received once, or is still in the queue, or was thrown away by the receiver's drop |
| `PerSenderOrder` | each sender's values come out in the order it put them in |
| `Termination` (under weak fairness of every thread) | every thread finishes: no waiter whose request can be served sleeps forever, so no wakeup is lost; checked with the waiter's park and the grant's wake modelled step by step |
| `ReceiverEnds` (under weak fairness of every step but a refused future's next poll) | the receiver's program ends even if a send refused for the budget is never polled again: its give-back wakes a receiver whose closed channel it left idle |
| deadlock freedom (TLC's own check, on every configuration that must pass) | no state where some thread is stuck while every other one is done |

The 50 configurations, listed with their expected result in `tla/mpsc/EXPECTED.txt` (each
`.cfg` file says in its first lines what it checks, and why its size is enough):

- **15 that must pass.** Ten check every safety property and deadlock freedom: three sends from
  two senders on one slot; a request for both slots racing the other sender's two sends; the
  same request putting nothing in, so both slots go on to the sends behind it; a request for
  both slots that is dropped after one poll, racing two sends; a single send that is dropped,
  racing two sends on one slot; a `try_` racing waiting sends; one sender's two values; the
  receiver closing in the middle, racing a request for both slots that gives them back unused
  and two sends, or a dropped request for both slots, a send after it and one more send; the
  receiver dropped while sends wait. Where a run is about one request, one sender makes it and
  the other only sends, once or twice; each `.cfg` says why that is enough for the bugs the
  run guards against. Four check `Termination` under weak fairness, on smaller programs, as a
  liveness check costs far more per state: one sender's three sends on one slot; one sender's
  send, dropped send and send; a request for both slots racing one send; one sender's send and
  request for both slots, with the receiver closing. One checks `ReceiverEnds`: a send takes the
  one slot and is refused for its poll's spent budget, the receiver closes and waits for the slot,
  and the send's next poll is not fair (nothing makes its task's code poll it again).
- **21 mutation runs that must fail.** Each of 19 mutations takes one rule out of the
  algorithm and must break the property that rule protects: `try_ignores_queue` and
  `skip_unfit_front` (an attempt, or a pass, that serves a later request first) break
  `FifoFair`; `drop_pass_on` (a leaving waiter's share is dropped) breaks `Conservation`;
  `park_no_look`, `grant_no_wake`, `release_no_pass`, `exit_ignores_release` and
  `rx_no_recheck` (a wakeup or a hand-over that never comes) end in a deadlock, and
  `park_no_look` and `grant_no_wake` run a second time, against `Termination`, which they
  break; `close_keeps_set_aside` (the close keeps what was set aside for the front waiter, so
  the channel can never go idle) breaks `CloseReturnsShare`; `try_ignores_close` and
  `take_after_close` break `CloseSemantics`; `finish_early` breaks `EndMeansDrained`;
  `queue_lifo` breaks `PerSenderOrder`, and so does `skip_busy` (the receiver passes over a
  cell still being written and takes a written one behind it, as the queue of kovan before 0.2
  did: a sender's second value comes out first); `wake_before_write` (a send wakes the
  receiver before it writes, so a receiver that looked in between sleeps through the value),
  `flag_before_write` (a send looks at the receiver's flag before it writes) and
  `raise_after_look` (the receiver says it waits only after its look again) end in a
  deadlock; `double_delivery` breaks `ExactlyOnce`; `refuse_no_idle_wake` (the refused send
  gives its slot back with a bare release) breaks `ReceiverEnds`.
- **14 witnesses that must fail.** Each claims an interesting case never happens, and must be
  proved wrong, which shows the search really reaches it: a share held between passes; a
  waiter that withdraws at the very moment a pass grants it; a grant that its future never
  looks at before the drop; the front waiter dropped while it holds a share; an attempt
  refused only because somebody waits; a sleeping waiter woken by a grant; a drain that passes
  again because something changed while it worked; the close giving a share back; a waiter
  failed by the close; a value sent after the close through a slot reserved before it; the
  receiver ending a closed channel because it went idle; a grant that lands between a
  waiter's arrival and its park; the receiver parking while the oldest cell is still being
  written; and a send that leaves the receiver's waker in its cell, because the receiver has
  not said it waits yet.

## What the Lean proofs check

`lean/Nuclei/FairSemaphore/Model.lean` models the fair semaphore with one thread doing one
whole operation at a time: acquire (wait if needed), try-acquire (never wait), release,
cancel and close, each followed by the pass. For every sequence of operations from a fresh
semaphore of any size, `lean/Nuclei/FairSemaphore/Theorems.lean` proves:

| theorem | what it says |
|---------|--------------|
| `conservation` | free slots, the set-aside and the slots held add up to the size, always |
| `waiting_means_nothing_free` | while anybody waits, no slot is free (so an attempt that does not wait takes nothing from a waiter) |
| `queue_in_arrival_order` | the line is ordered by arrival |
| `no_overtaking` | a step grants a waiter only after everybody who arrived before it and still waited, or that waiter's own cancellation |
| `fresh_only_when_nobody_waits` | a request granted without waiting found the line empty, or asked for nothing |
| `cancel_passes_share_on` | when the front waiter is dropped, the next one is granted, or holds the whole share that was set aside for the dropped one |
| `closed_admits_nothing` | after the close the semaphore stays closed and nobody is granted again |

and computes the worked example above (`example_after_release`, `example_share_held`,
`example_after_cancel`). `lean/Axioms.lean` prints the axioms each theorem rests on; the check
accepts only Lean's standard axioms (`propext`, `Quot.sound`, `Classical.choice`); the fair
semaphore and one-shot theorems need only the first two. No proof has a `sorry` or an
`admit`.

## The one-shot channel

`oneshot` (`tla/oneshot/Oneshot.tla`, `lean/Nuclei/Oneshot.lean`) gets the same treatment with
its own story: one value, one sender, one receiver. The sender publishes two bits of the state
word in one step; if the receiver had closed first the send fails and the value comes back.
The receiver registers its waker and looks again before sleeping, and so does a sender waiting
in `closed()`. Whoever owns the cell when the dust settles reads the value exactly once: the
receiver by receiving, the receiver's drop for a value nobody took, or the sender of a failed
send.

A worked example: the receiver polls once and stays pending; the sender sends; the next poll
takes the value (computed by Lean, `Nuclei.Oneshot.example_pending_then_taken`). Two more in
one line each: sent, closed, receiver dropped, and the close owns the value so the drop
destroys it; closed empty, then sent, and the failed send takes its value back.

The TLA+ family checks 23 configurations: 9 that must pass (sends, drops, a close, parking
races, and liveness under weak fairness), 8 mutations that each take one rule away (a wake
lost or early, a value read twice or dropped, a send past the close, both rechecks) and 6
witnesses that prove the search reaches the interesting cases. The Lean file proves the
ownership story for every sequence of operations: the value sits in exactly one of its four
places, at most one send succeeds, and every answer agrees with what the channel did. What the
models leave out is said in each file's header: the waker cells are single flags (their
handshake is loom's), and the value is one unlabelled token.

## The task

`task` (`tla/task/Task.tla`, `lean/Nuclei/Task.lean`) checks the runtime's task
(`src/rt/task/`): one allocation holding a future, one state word of flags and a count of
references, reached through a runnable, any number of wakers and one handle. A runner pops the
runnable and polls the future once. A wake that lands during the poll only marks the task, and
the runner puts it back in its queue after the poll, so the future is never polled twice at
once. The handle awaits the output, cancels the task (an idle one is scheduled once more, so a
runner drops its future), or lets go of it. Whoever lets go of the last reference frees the
memory, and never before the future and the output are gone.

A worked example (computed by Lean, `Nuclei.Task.example_detached_last_waker`): spawn; run,
Pending, the future keeps a waker; detach; wake by reference, which makes a new runnable; run
again, and the future drops that waker during the poll. The run's reference is now the last
one and nobody holds the handle, so nothing can wake the task or await it: the run drops the
future, then frees the memory. The established task crate frees the memory there and leaves
the future behind, never dropped. The TLA+ model found it (the mutation `pending_leaks_future`
brings that behaviour back and must fail), and nuclei's task drops the future in its last
decrement instead.

A run that completes lets go of its reference in the completion's own exchange, the awaiter's
waker taken just before it with the notifier's flag held across the exchange (`Header::claim_seen`
or `Header::claim`, `RawTask::run`): a handle that sees the completion holds the last reference, so
its drop frees
the task on the handle's thread, and the task's memory is back in the cache of the thread that
awaits it before that thread goes on. An output no handle takes is taken out before that
exchange and dropped after it, the task let go of, before the awaiter's wake. A registration of
the handle's waker that meets a notification while a waker is stored leaves the wake to the
notifier, which took that waker, when it wakes the same task (`Header::register` keeps the stored
waker's data and table to tell): it does not wake itself and poll again for as long as the
completion takes. A run that ends Pending, neither woken nor closed, drops its
reference in the exchange that clears RUNNING, so no later run of the task, woken meanwhile on
another runner, is followed by that drop. `RunnerFreesNoAwaited` checks both: the run never
frees a task whose handle held it as it completed. A run starts with one addition, not an
exchange: the task of every runnable is scheduled and not running, and nothing clears
SCHEDULED while the runnable waits (`RunnableScheduled`), so adding RUNNING less SCHEDULED
turns the one flag into the other whatever else the word holds; a run that then finds the task
cancelled in the queue clears RUNNING after dropping the future.

The TLA+ family checks 34 configurations: 12 that must pass (the handle awaiting, detaching,
dropped or cancelling, with one or two runners, wakes by value and by reference, a future that
wakes itself, a waker dropped without a wake, a handle polled once without a wake, and liveness
under weak fairness; a cancel answers None only once the future and the output are gone,
`CancelWaits` and `OutputGoneAtNone`), 16 mutations
that each take one rule away (a handle that answers None for a closed task without waiting for
its future breaks `CancelWaits`; a wake during the poll that schedules a second runnable breaks
`OnePoll`, and `RunnableScheduled` too: the second run would start on a running task, where the
addition carries into the next flag; a run that finds the task cancelled in the queue and leaves
RUNNING set ends in a deadlock, the cancelling handle waiting for ever for a future it thinks is
being polled; a run that drops a wake from its own poll, and a handle that sleeps without looking
again, end in a deadlock; freeing the memory while the handle lives, a wake by reference
that makes a runnable without its own reference, and a Pending run whose exchange drops its
reference though the task was woken, break `NothingAfterFree`; a cancel that drops
the future itself breaks `FutureOnce`; a detach that skips the last-reference free, and a
completion that leaves the output behind, break `CleanEnd`; the established crate's leak
breaks `FreedAfterFuture`; a run that lets go of its reference only after the completion's
exchange, as it once did, lets a handle polled in between take the output and go, and frees the
task itself, and a Pending run that drops its reference in a step of its own, as it once did,
frees the task after another runner completed it and the handle went, both of which break
`RunnerFreesNoAwaited`; the output of a task whose handle cancelled during the poll that
completed it dropped after the exchange that clears RUNNING, as before the fix, lets the cancel
answer None while that output still lives, `OutputGoneAtNone`: the run now drops it before the
exchange, and takes it out to drop after only when no handle is left), and 6 witnesses: a wake
during the poll, a cancel during the poll, a cancel found in the queue, a registration of the
handle's waker meeting a notification, the last waker closing an idle task, and the handle woken
from its sleep.

The Lean file proves, for every sequence of operations and any number of wakers: the count of
references is exactly the runnable plus the wakers; the future is dropped at most once, and a
runnable always has a live future; the output is used at most once; the memory is freed at
most once and only after the future and the output are gone; freed memory is never touched
again (every operation needs a reference or the handle, and none is left); and memory nobody
refers to is freed. The loom models in `src/rt/task/loom_tests.rs` run the real code under
weak memory orderings, with a calibration that loses a wake and must fail.

The task's own code that panics outside its poll's catch is in the TLA+ model too (`Panics`):
the future's drop (and the terminate hook after it), an output nobody takes, what the memory holds
as it is freed, a hook around the poll, and the shutdown on a task's panic. Each panic is caught
where it happens. A panic of a hook or of the future's drop is the task's outcome for its handle,
even one that cancelled: a cancel whose future's drop panicked ends as a completion with that
panic, closed no more (`RawSched::settle_panicked`), and a completion with a panic keeps it for a
handle that cancelled during the poll; a handle that waited for a closed task's future looks again
once it is gone. With no handle left, a panic is logged. With `Shutdown`, a runner may drop a
runnable instead of running it (`drop_runnable`). 22 more configurations: 8 that must pass
(awaiting, cancelling, dropping and detaching handles with every kind of panic, hooks, the
shutdown dropping the runnable, and liveness), checking besides the properties above that no panic
aborts (`NoAbort`), that every panic is told (`PanicTold`), and that a handle that awaits or
cancels and waits gets the panic (`AwaiterGetsPanic`); 12 mutations (each abort the code once made
on a panic of the future's drop, an output's drop, the free, a hook and the shutdown, `NoAbort`; a
free whose panic skips the free, `CleanEnd`; a cancel that logs the panic though the handle waits,
a handle that answers "no output" without looking again, and a completion that keeps the value
over the drop's panic, `AwaiterGetsPanic`; a completion with the panic for no handle,
`FreedAfterFuture`; an unclaimed panic, and one a handle let go of, dropped unlogged,
`PanicTold`); and 2 witnesses (a cancel ending as a completion with a panic; the shutdown dropping
a runnable).

The paths around the run are in the TLA+ model too. A push from another thread
(`Sched::schedule_elsewhere`) takes a waker of its own, `keep`, before it pushes, and drops it
after: once the runnable is in the inbox the shard may run the task to its end and free it while
the push still reads what the task's schedule keeps alive (the shard's `Shared`, the home and its
target). A runnable dropped without being run (`Runnable::drop`, the `Unrun` procedure) closes the
task, drops the future, clears SCHEDULED in one exchange, then takes and wakes a stored waker; a
runner drops one at the shutdown, and so does the waker thread whose push finds the shard stopped
(`push_remote`, `drop_stopped`), on its own thread: a shard's task is `Send`, and a bound task's
push goes to its home, which drops nothing, so `FutureOnce` allows a runner or that waker thread,
never the handle. The handle may poll once and let go while the task is pending (`give_up`, a drop
with its waker stored, whose cancel's notify takes that waker; `poll_detach`, a detach with the
waker left in the cell, which the free drops with the memory, `AwaiterOnce`), and its executor may
poll it with a new waker after each sleep (`HandleWakers = 2`). An abort handle (`AbortHandle`) is
a waker clone, one reference, on a thread of its own: it cancels the task, then is dropped. The
run's completion decides its claim of the awaiter on the word it read before the future's drop,
which a cancel's notify may have made stale: the claim (`Header::claim`'s; `Header::claim_seen`
fails on a word that changed) then holds NOTIFYING over an empty cell until its exchange, and a
registration in that window wakes its own waker. 23 more
configurations: 8 that must pass (the stopped push, awaited and cancelled with two runners; the
handle that gives up, alone and with two runners; the poll and detach; the abort handle with an
awaiting handle and a detached one; two wakers), 10 mutations (a push that takes no `keep`, a
runnable dropped unrun that leaves the task open, and an abort handle with no reference, break
`NothingAfterFree` or `FutureOnce`: the push and the abort read a freed task, the unrun drop
leaves the detach to schedule the dropped future again; one that clears SCHEDULED before the
future's drop breaks `CancelWaits`; one that wakes no awaiter, a completion that takes no waker
stored since its look, a registration that trusts any stored waker as its own, and one that never
wakes itself, each a deadlock; a free that leaves the cell's waker, `AwaiterOnce`; a take that
ignores the flags, two threads in the cell at once, `OneAtTheCell`), and 5 witnesses (the waker
thread dropping the future, the handle's cancel taking its own stored waker, the abort, a
registration meeting a notification with an older waker stored, a claim on a stale word finding
the cell empty). A registration that a notification met while it stored its waker takes the waker
back and wakes it (`Header::end_register`); removed, nothing in the model sleeps for
good: every notifier but the completion changes the word before it takes, and the registration
looks at the word again after it stores, and the completion's exchange fails on the word the
registration changed and claims the waker then. The guard saves a poll, not a wake, so it has no
mutation here.

The handle's waker is user code too, and may panic as it is woken, as it is dropped and as it is
cloned (`Panics` "wake", "awdrop", "clone"). The model is the design the code is to follow:
`abort_on_panic` (`src/rt/task/mod.rs`) still wraps those calls in `src/rt/task/header.rs` and
`raw.rs`, and `Header::register` still clones the waker, and drops the one it replaces, while it
holds REGISTERING. In the model each wake and drop of the handle's waker runs once the change of
the word that called for it is complete, in a catch that logs a panic, and the waker is cloned
before a registration takes REGISTERING and the old one dropped after it lets the flag go, so a
panic there ends the handle's poll with the word untouched and the waker stored before still there
for the completion. 8 more configurations: 3 that must pass (the handle awaiting with its waker
panicking as it is woken, dropped and once cloned; cancelling, with the shutdown dropping the
runnable; and liveness), checking `NoAbort` and `PanicTold` over the waker's panics too; 4
mutations (the panic aborting, as `abort_on_panic` makes it, `NoAbort`; the clone, and the drop of
the waker a store replaces, run with REGISTERING held, as today, so the poll unwinds with the flag
left set, the completion leaves the stored waker to a registration that is gone, and the handle
sleeps for good, each a deadlock; the wake run inside the take with NOTIFYING held, whose panic
unwinds past the take's fetch_and and out of the shutdown's drop of the runnable, leaving the word
half done and the task never freed, `CleanEnd`), and a witness (a clone that panics). A clone that
panics at the handle's first registration leaves nothing stored to wake it: the poll's panic is
the executor's to handle, as for any future, so the model makes the one clone that panics one at a
registration with an earlier waker stored.

What the models leave out: the Lean model runs one whole operation at a time, so a poll is
never seen in progress (that is TLA+'s part); the TLA+ model treats the future as one step per
poll and the run queue as a count; the awaiter's waker cell is modelled by TLA+ only. The task
theorems also rest on `Classical.choice`, which the arithmetic tactic brings in for its case
analysis.

## A blocking job's end

`jobend` (`tla/jobend/JobEnd.tla`) checks how the end of a file's call made by a blocking job
reaches its task (`write_on_pool` and `Ending` in `src/fs/call.rs`, `finish_on_pool` in
`src/fs/ring.rs`, `RawTask::run` in `src/rt/task/raw.rs`, `Pool::run` in `src/rt/blocking.rs`). A
task writes round after round; each write is a detached job, a task of its own whose memory is
a block of the writer's thread's cache. The run of a detached job holds its last reference, so
the pool thread frees it, and its block goes back to the writer's thread through that thread's
record (`tla/remote`). The writer looks at the job's slot right after it issues the job, and
again each time it is woken: an end already there is taken at once. So the pool thread leaves
the end in the slot only once the job's task is gone: the job returns the end (`Ending`), and
the run of a task no handle holds drops what it returned after the task is freed. Whichever
look finds the end, the block is back first, and the writer's next job finds it. The write is
counted on its shard until the wake went (`tla/going/Linger.tla`), and the pool counts the job
out after that.

The family checks 8 configurations: 2 that must pass (three writes from a cache warmed with
one block take nothing from the allocator, each write is counted until its wake and each job
until it, with no deadlock; and every write ends under weak fairness), 4 mutations (the end
left and woken inside the job, as it once was, and only the wake moved after the job, both
break `NoAllocation`: the writer goes on before the block is back, through the wake or through
its first look; a write uncounted before its wake breaks `CountedUntilWoken`; a job counted out
before it breaks `CountedOutAfterWake`), and 2 witnesses (the first look finds the end with no
wake; a block comes back through the record).

What the model leaves out: one block class and one job at a time; the run's exchanges and the
free are one step (`tla/task` checks the run, and that a handle awaiting a job frees its task
itself, `RunnerFreesNoAwaited`); the waker cell is one flag per slot, set by the writer and
taken by the pool thread after the end's flag (the cell's handshake is the atomic waker's); the
slot's own count, which the pool thread lets go of before the wake, is left out, as a slot is a
spare among several.

## The park handshake

`park` (`tla/park/Park.tla`) checks how a shard goes to sleep without losing a wake
(`src/rt/handshake.rs`, `src/rt/shard.rs`). A shard with nothing to run (after a short spin that
only looks at its inbox, first look before its clock starts: `Spin::run`, `src/rt/shard/spin.rs`;
the inbox from the spin's second look on, the run queue's own pop having just found it empty)
publishes that it parks, looks at its inbox once more, and only then sleeps until its poller is
notified. A
thread that gives it work pushes the work, then looks whether the shard parks; if it does, it
swaps the flag back and notifies, so only the first of a burst of wakes notifies. Every access
of the pair is sequentially consistent, so whichever publication comes second, the look after
it sees the other: the shard finds the work, or the waker finds the shard parked. A wait that may
sleep first submits what the shard's tasks retired to kovan (`before_sleep` in
`src/rt/park/mod.rs`, at the start of `ShardRing::wait` and of `poll_io`'s poller arms), so a
sleeping shard holds nothing back, and before the wait borrows the poller and the sources: what
the submission frees may close a source, which takes both.

The family checks 35 configurations. `Park.tla`: 10 that must pass (one waker, three wakers
racing, liveness under weak fairness, a timer of the shard's own, its liveness, a
`Proactor::wake` that ends a `Proactor::wait` wherever it lands, a ring whose submission queue
is full and its liveness, and two wakers whose first two notifications fail, which the waker
that took the flag back tries again, and every run retiring into the shard's batch whose frees
close a source, with `SleepsHoldingNothing` and `NoCloseInBorrow`), 10 mutations (the shard
sleeping without its look after
publishing; a waker looking before it pushes; the drive waiting on the poller after a timer it
fired; a `Proactor::wake` that notifies only a shard that parks already; a `Proactor::wait`
made inside a task or a `block_on` that `WAITING` does not hold, `unregistered_wait`; a failed
notification dropped, `notify_swallowed`: these deadlock; and the two enters that leave the
wake's read out behind a full queue, which break `SleepSeesWake`; the shard sleeping holding its
batch, `no_flush`, which breaks `SleepsHoldingNothing`; the submission run inside the poller's
wait, `flush_in_wait`, as before 0.5.7's fix, whose destructor finds the poller borrowed and
breaks `NoCloseInBorrow`), and 5 witnesses (a
notification, a look that finds the work, a notification that lands while the shard is awake,
a timer fired on the way to park, the future's timer fired with the wake's read out). `ShardStop.tla` checks a shard that stops while other threads push to it: a pusher
that sees the shard stopped drops what its inbox holds, and the stopping shard drains pass
after pass until nothing more comes (a timer's waker, a channel its tasks held), so no
runnable is left to keep itself and the shard for good. The inbox has one taker at a time:
the shard holds the role until its last pass, a pusher drains only if it takes the role, and
every drainer looks at the inbox again after it lets go. 2 that must pass (with `OneTaker`,
only the role's holder takes), 5 mutations (a pusher looking before it pushes, one that leaves
its runnable, a single drain pass, and a drainer that lets go without looking again break
`NothingLeft`; a pusher draining without the role breaks `OneTaker`), and 3 witnesses (a
pusher that drains, a second pass, a drainer taking the role back). TLA+ steps are
sequentially consistent, so the model checks the protocol; the loom models in
`src/rt/handshake.rs` check the code, with two calibrations that must lose a wake (no look
after publishing; the pair relaxed with no fence).

## A shard's inbox

`inbox` (`tla/inbox/Inbox.tla`) checks the queue other threads hand a shard its runnables
through (`src/rt/inbox.rs`), linked through the tasks so a push allocates nothing, with the
shard's park around it, at the grain of each atomic access. A pusher clears its task's link,
swaps it in as the head, links the old head to it, then wakes the shard if it parks; each task
is in the queue at most once and is pushed again as soon as it was taken. The shard walks from
its own end past a stub node, hands a task out only once it read the task's link, and pushes
the stub behind the last task before handing it out; between a push's swap and its link the
queue is busy. Empty is the head on the stub, which the shard looks at once more after it says
it parks. 11 configurations: 3 that must pass (two pushers three rounds each, three pushers one
round each, liveness with two pushers two rounds each), with `NoDuplicate` (no task handed out that is not queued), `Counted`,
`EmptyAtSleep` (a shard asleep with the head on the stub has no task queued) and no deadlock;
the three-pusher one checks each state once up to the pushers' names (a symmetry set), as the
pushers run the same code; 4 mutations (a pusher that leaves its task's old link, and a last
task handed out with the shard's end left on it, break `NoDuplicate`; a park whose look is at
the head alone breaks `EmptyAtSleep`; sleeping without the look again deadlocks); and 4
witnesses (a busy queue, the stub pushed behind the last task, tasks behind the shard's end with
the head on the stub, a sleep a push ends). TLA+ is
sequentially consistent: the unit tests in `src/rt/inbox.rs` run four pushing threads against
the taker. The same queue holds a `JoinSet`'s woken members (`src/join_set.rs`), linked through
each slot's waker: its `queued` flag keeps a waker in the queue at most once, as the scheduled
bit does a task, and the set (`&mut self`) is the one taker; there the model's park is the set's
awaiter, which a pusher wakes after its link.

## The blocking pool

`pool` (`tla/pool/Pool.tla`) checks a runtime's blocking pool (`src/rt/blocking.rs`): the
jobs, the threads that take them and the slots idle threads wait in, at the grain of each
atomic access. A submitter pushes its job (into the inbox's queue, checked in `inbox`), then,
if the idle count says a thread waits, claims an idle slot and wakes its thread, else starts a
thread while the pool has room. A thread with nothing to take counts itself idle, marks its
slot idle and looks at the queue once more; at its keep-alive it frees its slot, leaves the
thread count and looks once more, taking back a job no thread was started for. Before it waits
for its slot it submits what its jobs retired to kovan, so a waiting thread holds nothing back.
10 configurations: 3 that must pass (two submitters and two threads that may time out, with
`RunOnce`, `Bounded`, `OneOwner` and `IdleCounted`, the idle count never below zero, and
`SleepsHoldingNothing`; liveness there and with one thread), 3 mutations (2 that break `AllRan`:
a thread that waits without the look after going idle, a leaving thread without its last look;
a thread that waits holding its batch, `no_flush`, breaks `SleepsHoldingNothing`), and 4
witnesses (a wake, a look
that finds a job, a time-out, a job taken back). The unit tests in `src/rt/blocking.rs` run a
submit landing as the only thread goes idle (the first mutation fails it) and submitters on
threads against threads that keep timing out.

`tla/pool/PoolIndex.tla`, in the same family, checks the pool's index of idle slots
(`Pool::submit`, `Pool::wake_one` and `Pool::work`):
a bitmap beside the slots, one bit per slot, so a submitter finds a candidate with loads of the
bitmap and tries the compare-and-swap (idle to woken) on that slot only, instead of on every
slot from a hint. A bitmap rather than a queue of idle slots: finding a candidate takes loads
only, a bit set twice is still one bit, and its size is fixed. A thread sets its bit after it
marks its slot idle and before its look at the queue; only a slot's own thread writes its bit,
and it clears it after taking its slot back at its look, and before its slot's compare-and-swap
at the end of its wait, since a slot freed first may be another thread's at once. A set bit that
is stale sends the submitter on to the next candidate; with none left it starts a thread while
there is room. 20 configurations: 10 that must pass (two submitters with a pool of two threads,
and of three, with `RunOnce`, `Bounded`, `OneOwner`, `IdleCounted`, `IndexComplete`, the bitmap
misses no waiting thread, and `IndexTight`, a set bit names an idle or claimed slot or one whose
thread is about to clear it; `AllRan` with and without the keep-alive exit and at the cap of one
thread; the same with loads of the bitmap that may read any value and today's full scan as the
fallback; and two mutations that lose no job: a woken slot's bit never cleared, and, with
sequentially consistent loads, a submitter that gives up when it finds no candidate), 7
mutations (a bit set after the look, a submitter's claim followed by its own clear of the bit,
and, with loads that may read stale values, a submitter that gives up or only starts a thread at
the cap, each lose a job, breaking `AllRan`; a submitter that trusts the bit and stores woken
without the compare-and-swap breaks `IdleCounted`; a bit never cleared breaks `IndexTight`; a
bit cleared after the slot is freed erases another thread's bit, breaking `IndexComplete`), and
3 witnesses (a submitter sent to start a thread by a thread idle before its bit, a stale bit
whose compare-and-swap loses, a wake through the bitmap). The model reads the bitmap one slot's
bit per step, which covers a scan over several words, each word with its own load.

`tla/pool/Start.tla`, in the same family, checks a thread start that fails and a start hook or a
name function that panics (`Pool::submit`, `start_thread`, `count_thread`, `cannot_start` and
`work`, and `ThreadHooks::started` and `name_caught` in `src/rt/tuning.rs`): a submitter counts its
thread, names it, then asks the system for one; if the start fails it takes its count back and
then, with no thread counted, runs the queued jobs itself. A thread calls the user's start hook
first; its panic is caught where the hook is called, and the thread goes on. Before, the panic
left `work` with the thread still counted, so a pool at its cap started no other and the job
waited for good; a panic of the name function left `start_thread` the same way, the thread counted
and never asked for. It is caught too, and the thread takes the default name. 7 configurations: 2
that must pass (two submitters with a pool of one thread and of two, every start able to fail and
every hook and name to panic: `RunOnce`, `Bounded`, `AllRan`), 3 mutations that break `AllRan` (the
look at the count before its own count goes; the hook's panic left uncaught; the name's panic left
uncaught), and 2 witnesses (jobs run on the submitter after a failed start; a caught panic).

## Task blocks given back to their thread

`remote` (`tla/remote/RemoteFree.tla`) checks how a task's block freed on another thread than
its owner's goes back to the owner (`src/mem/mod.rs`), at the grain of each atomic access.
Each thread that allocates holds a record: a list other threads push the blocks they free onto,
linked through the blocks, and a count that bounds it (in the code, the bytes of the blocks in
it, at most 16 KiB; the model counts blocks against an abstract bound). A freeing thread counts itself in, gives
up at the bound, reads the head, gives up if the list is closed, and swaps its block in only if
the head is still the one it read. The owner takes the whole list when its cache has no block,
and as its thread ends swaps the list out and the head to closed in one step, frees all it
holds, then lets the record go; the next thread to claim the record opens it again. 11
configurations: 4 that must pass (three blocks, two owners one after the other and two freeing
threads, with `ListConsistent`, `ClosedEmpty`, `BoundedList`, `OpenWhileOwned`, `CountOK` and
`AllFreed`, every block back with the system once every thread is done, each state checked once
up to the names of the blocks and of the freeing threads; the same with a bound of one; and
`Terminates`, every thread ending, with two blocks under a bound of two and under a bound of one,
which between them still lose a compare-and-swap to another push, find the list full and find it
closed), 4 mutations (a push that swaps its block in whatever the head is, and a
close in two steps, each break `ListConsistent`; a record let go before its list is closed breaks
`OpenWhileOwned`; a push that ignores the count breaks `BoundedList`), and 3 witnesses (a push
that finds the list closed, one that finds it full, the next owner taking back a block the first
allocated). 3 more configurations run an owner's task that ends on the owner's own thread after
its cache went (a thread-local dropped after the cache's as the thread ends, `Late`): the free
finds no cache and takes the freeing threads' path to the block's record, its own (`keep`,
`give_back`), refused while the list is closed and pushed onto the next owner's list once that
one opened it; the push is the same steps whichever thread runs them, so a freeing thread runs
them in the model. 2 must pass (the safety properties above, and `Terminates`) and a witness
shows the late free refused by the closed list. The unit tests in `src/mem/mod.rs` give a block back across threads, refuse
one at a closed record and at the bound (a take-back that never runs fails two, a push past the
bound one); `tests/zero_alloc.rs` counts no allocation for blocking jobs, detached spawns onto a
worker and the pool's file jobs.

## The remote wake handshake on a store buffer

`handshake` (`tla/handshake/Handshake.tla`) checks the Dekker pair of the park handshake
(`src/rt/handshake.rs`, measured in `src/syscore/linux/bench/wake_handshake.rs`) on a machine
whose stores wait in a store buffer, as x86's do: each thread's buffer in order, the flush of
its oldest store at any time, and each store, load, fence and swap of the pair. A store passed by
a later load of another word is the one reordering of the pair a weaker ordering lets through.
8 configurations: 2 that must pass (every access sequentially consistent, a store that waits for
its buffer and a push that is a locked read-modify-write; relaxed accesses with a sequentially
consistent fence on both sides), each with two wakers notifying once (`OneNotify`) and no wake
lost (`AllEnd`); 3 mutations that lose a wake (relaxed with no fence, as the measurement's
control lost wakes on hardware; a fence on the shard's side only; on the waker's side only);
and 2 witnesses (both sides see each other; a notification). `lean/Nuclei/Handshake.lean` proves
the two facts the pair takes from the total order: one load comes after the other side's store,
and of a burst of swaps of the raised flag exactly the first reads it up.

`ParkLook` (`tla/handshake/ParkLook.tla`) checks the last look of a shard that parks at the work
posted to its mailboxes (`has_remote_work` in `src/rt/shard.rs`, `Counted::is_empty_seqcst` in
`src/rt/shard/counted.rs`, and `post_io`), on a machine whose sequentially consistent loads wait
for the thread's own sequentially consistent stores while its plain loads may pass them, as
aarch64's `ldr` may pass an earlier `stlr` and its `ldar` may not. The shard stores that it parks
and looks at its inbox's head and at the count of posted operations; a poster raises the count,
fences, and looks whether the shard parks. 4 configurations: 3 that must pass (no wake lost,
`AllEnd`: the count's load sequentially consistent, looked at first or after the inbox; and a
plain count load after the inbox's sequentially consistent load, as before the fix, which only
that order kept right); and 1 mutation (a plain count load looked at first passes the shard's
store, reads the old count while the poster reads the shard awake, and the shard sleeps with the
operation posted, `AllEnd`).

## A timer for a thread that runs no shard

`timer` (`tla/timer/Timer.tla`) checks how a sleep polled on another runtime's thread is fired
by a nuclei shard (`src/time/sleep.rs`). The sleep cannot touch the shard's wheel, so it posts
an arm request into the shard's mailbox and waits on a small shared cell (a fired flag and a
waker slot). The shard applies its mailbox in order, arms the timer, and when the deadline
passes lets go of the entry as it fires, then sets the flag and wakes the waker. Dropping the sleep marks the cell
cancelled, takes the waker out and posts a cancel; the shard removes the entry if it has it. The
shard may go before the deadline (its runtime dropped, a worker stopped): as it goes it drains
its mailbox and lets go of its wheel, and every timer it held for a cell, armed or only asked
for, orphans the cell (`RemoteTimer::orphan`, through the wheel's `Armed` hold), whose waker is
woken, so the cell never keeps the task's waker for good while the task keeps the cell; a request
posted to a shard that went is drained by its poster the same way. The sleep, polled again, lets
the orphaned cell go and arms the timer where it is polled, here a second shard. The sleep may
move to a second task between two polls: the cell holds the first task's waker until the second
task's poll registers its own, so the poll looks at the orphan mark only after it registers. The
family checks 21 configurations: 10 that must pass (awaited and dropped, with the shard staying
and with it free to go, each with every safety property and with liveness, and the sleep moving
to a second task as the shard goes, dropped and awaited), 6 mutations (a fire that leaves its
entry in the wheel and a cancel that does not remove it break `NothingLeft`; a drop that leaves
its waker in the cell breaks `NoWakeAfterDrop`; a shard that goes and wakes nobody breaks
`NoStrandedWaker`, the cycle that kept a dropped runtime's shards after a handoff; a sleep that
waits on its orphaned cell, and a poll that looks only at `fired` after it registers, break
`Termination`), and 5 witnesses (a drop after the timer was armed, a drop before the shard
applied the arm request, a fire that wakes the task, a timer armed again on the second shard
after the first went, and, an open question, a first shard nobody drives, which a runtime with no
worker taking tasks hands out, where the sleep never ends). A dropped sleep's deadline may
never come within a run, so a cancel that did not remove its entry shows as a leak, as it would
be for a far deadline. The waker slot's own register-then-look-again handshake is checked by the
loom models of the sync module's waker cell. A precise sleep polled off a shard goes through the same cell and the
same mailbox (`TimerOp::Insert`, `Remove` and `Cancel` carry which wheel the timer is in, the
cell's `precise` flag), so the protocol checked here is its protocol too.

## Precise sleeps

`precise` (`tla/precise/Precise.tla`, `lean/Nuclei/Precise.lean`) checks `time::sleep_precise`
(`src/time/precise.rs`, the shard's timers in `src/rt/shard/timers.rs`, the pollers' own timers in
`src/rt/park/linux.rs` and `src/rt/park/kqueue.rs`). A shard keeps two wheels, one in milliseconds
and one in microseconds; a precise sleep is armed in the second. With nothing to run the shard
waits until the earliest deadline of either wheel. On io_uring the ring's own wait timeout is a
high-resolution timer with no slack, and on Windows the port's wait arms a high-resolution
waitable timer for every timed wait, so the wait ends at a precise deadline by itself; epoll's
timeout counts milliseconds, so there the poller arms a timerfd for the precise deadline, moved
whenever the earliest one changes, and kqueue adds a one-shot `EVFILT_TIMER` in nanoseconds
(critical on Apple's systems, so it is not coalesced) to the wait itself. A precise sleep may
come while the shard waits: another thread wakes it, its task arms the sleep. A paused clock
publishes the earliest deadline of either wheel before the shard parks, and jumps there. A task
may advance the running clock while the poller's timer is armed: the timer counts the system's
time, so it is armed for the deadline as the system sees it and armed again when an advance
moves that. The family checks 17 configurations: 7 that must pass (a backend whose wait is
precise, one that counts ticks, one that counts ticks with the running clock advanced once, a
paused clock, and liveness for the last three), with `NeverEarly` (no sleep ends
before its deadline) and `OnTime` (a precise sleep ends at its deadline, a sleep of the
millisecond wheel at its tick), every choice of the deadlines from 1 to 9 and of when the second
precise sleep comes; 6 mutations (the poller's own timer never armed, armed once and never moved,
kept by the deadline on the clock so an advance does not move it, a wait that looks at the
millisecond wheel alone, and a paused shard that publishes the millisecond wheel alone each break
`OnTime`; a shard that never fires its microsecond wheel breaks `Termination`), and 4 witnesses
(the poller's timer ends a park, it is moved to an earlier deadline, a paused clock jumps to a
precise deadline, the timer armed again for the same deadline on the clock after an advance). The model has a tick of four units and no
wake latency, and its "coarse" backend stands for both pollers that arm a timer. The Lean file
proves the rounding the wheels rest on, for every deadline and clock reading: a deadline armed
rounded up and a clock read rounded down never fire a timer early, on either wheel; a precise
timer is due at most a microsecond after its deadline, exactly at it on the microsecond grid; and
what a paused shard publishes is within a microsecond of the deadline; and the shard's 64-bit
form of rounding up (`units` in `src/time/units.rs`: the quotient, plus one when a remainder is
left) is the rounding of the nanoseconds; rounding down is the quotient itself. The timers keep their
deadlines in those nanoseconds after the clock's origin (`Timer` in `src/time/sleep.rs`), and read
the clock in them (`now_nanos` in `src/time/clock.rs`: on Linux and Android the monotonic clock
std's instants are, read directly), converting from and to std's instants only where one is given
or asked for. The microsecond wheel is
the millisecond one with another unit, so `Wheel.lean` covers its placement and cascade.

## A paused clock that moves by itself

`clock` (`tla/clock/Clock.tla`) checks how a runtime's paused clock jumps to the earliest
armed timer when the runtime has nothing else to do (`src/rt/paused.rs`, the park path of
`src/rt/shard/run.rs` and `src/rt/shard/timers.rs`, the job count of `src/rt/blocking.rs`, the
count of polls the handoff took in `src/rt/handoff/monitor.rs`). Each shard publishes its
deadline and counts a park before it says it parks; parked, it claims the advance, looks at the
work in flight, looks at every shard the clock counts (parked with nothing pushed or posted,
noting its park count and deadline), looks again (the same, unchanged), moves the clock to the
earliest deadline and wakes the shards whose timers came due. A shard that wakes, or that finds
work as it is about to sleep, waits for an advance in progress before it reads the clock. Work in
flight on no shard (a blocking job, or the rest of a poll the handoff took from its thread)
wakes its task before it counts itself out, then tries the advance too. A timer op another
thread posts (a removal, a cancel) wakes a parked shard, which is not idle while it holds the op.
The family checks eight configurations of it that must pass. Four check
`ClockNeverPassesArmed` (no jump leaves an armed timer behind) and
`NoBadJump` (every jump comes over a moment, between its two looks, at which every shard was
idle, with no work in flight) at full size: two shards with a pusher and work in flight, in two
runs by where the pusher's one item goes; two shards with a timer each, the scenario the races
below need; three shards. With no blocking job
the shards are alike, so those two (and the races' own runs) check each state once up to the
shards' names (a symmetry set), and every run forgets a value nobody reads again (whether a
shard's own timer came due, the shard a push went to) once it was read. Four smaller ones
check both and, over every behaviour, the liveness property `TimersFire` (every armed timer
fires: no runtime hangs with its shards asleep and a timer armed): two shards with the blocking
job alone; two shards with the pusher alone, whose timers the tasks they wake arm again; two
shards with one item of work and a timer op posted to the one without the timer; and one shard
with a timer op posted to it. A timer on each of two shards, or
three shards, are too many states to check every behaviour, so `TimersFire` is checked where one
shard arms its timers. Then one mutation per rule (a deadline published after the park, a busy path
that does not wait for the advance, one look instead of two, a woken shard that does not wait,
no look at the work in flight, no attempt at the park, a posted op that wakes nobody, a shard
the clock does not count, which is a thread's own shard that the handoff left its bound tasks on
with no guest, and a taken poll left out of the count); and a witness that the clock jumps at
all. Writing the model found the first two of those races in the first version of the code (a
deadline published after the park, a busy path that did not wait); the code was fixed before it
was committed. A shard the clock does not count is also what today's code gives a thread inside
`block_on` since before another thread paused the clock, an open question.

Three smaller modules sit beside it. `ClockRead.tla` checks that no thread's readings of a clock
go back as it is paused (`Clock::now`, `Clock::now_nanos`, `Clock::pause`): a reading of a clock
nobody paused leaves no trace, so it reads the system's time before it looks at the mark, and
the pause marks the clock before it reads its time; one run must pass, and a mutation for each
of the two orders breaks `ReaderMonotonic`. `OneWheel.tla` and `ForeignArm.tla` are witnesses of
open questions, what today's code does: a thread's own shard serving two runtimes' `block_on`
reads one wheel through the inner runtime's clock, so a paused and advanced clock fires the
other's sleep early (`NeverEarly` broken); and a sleep made and polled on a thread outside the
runtime races the jump, which may pass its deadline before its arm request lands
(`ForeignNeverPassed` broken).

## The guard of an IO source's side

`side` (`tla/side/Side.tla`) checks how a poll and the shard's driver share one side of an IO
source without losing an edge or a wake, and without either ever waiting for the other
(`src/io/side.rs`, `src/io/source/read.rs`). The side's word has a busy bit (someone holds it
for one step), a ready bit (an edge came while it was held) and a waiting bit (a poll found it
held and waits to be woken). Bytes arrive in the kernel, each with an edge for the driver,
which takes the side with one fetch-or of busy and ready: free, it holds the side and serves
the edge (the cache is cleared, and with a reader waiting it reads into the read-ahead and wakes
the reader, or marks the cache blocked); held, the ready bit it left is the holder's to serve.
The reader takes the side with one fetch-or of busy: free, it takes the read-ahead, or (unless
the cache says the call would block) runs the driver's read at once into the read-ahead and
takes that, or registers its waker. Held, it stores its waker in the contended set and raises
the waiting bit; if that showed the side free, it takes the side once more, else it sleeps until
the holder wakes it. A holder that wants the side only while no flag is up (`Side::with_free`, a
file's read that the page cache may answer) takes it with one compare-and-swap from zero, and
leaves a word with a flag up as it is. Letting go is one compare-and-swap from the word the
holder took to zero;
when flags came meanwhile it fails, and the holder takes them with one swap, still holding: the
ready bit, it does the driver's part (and its own step again if it waited); the waiting bit, it
takes the contended wakers, which it wakes once it has let go. Another thread may leave
side-local work (`Side::defer`, a buffer that came back or a ring's completion): its bits go into
the side's deferred word first, then the deferred bit with its fetch-or of busy, and a holder
whose release fails on that bit does the work it finds in the word (`Held::run_deferred`). A
step may panic under the guard as it registers its waker (a user's waker clone): the guard's
drop lets the side go, wakes the contended polls and leaves the work others left in the word for
the next holder (`Held::drop`).

20 configurations: 5 that must pass (two and three bytes with `Conservation`, no byte lost or
made up, and `Exclusive`, one holder at a time; liveness under weak fairness; two bytes with
work deferred once, with `DeferDone`, the work is done whoever holds the side; and the same with
the reader's step panicking once), 9 mutations
(a driver that drops an edge on a held side, one that flags in a step of its own after looking,
a holder that lets go without serving the ready bit, an edge that leaves the cache blocked, a
holder that wakes nobody for the waiting bit, and a contended reader that sleeps without looking
whether the side came free each end in a deadlock; a take that refuses a free side carrying a
flag breaks `Termination`; a deferrer that raises its bit before its work is in the word, and a
guard's drop that swaps the whole word to zero as a panic unwinds, as it did, break `DeferDone`),
and 6 witnesses (a flag, a reader doing the driver's part, a read
the driver completes on an edge, a reader's submit that runs the driver's read at once, a
contended reader woken by the holder, and a contended reader that finds the side free and takes
it). Bytes are a count and there is one reader: several tasks waiting on one side share its
waker list, which the driver wakes whole. The loom models in `src/io/side/loom_tests.rs` check
the code's word with two calibrations that must strand a thread (a driver's part that forgets
the reader's wake, and a contended poll that is never woken).

`WakerSet.tla`, in the same family, checks the contended set those wakers wait in (`WakerSet`
in `src/io/side.rs`, of `SIDE_SLOTS` slots): a poll that finds the side held keeps its waker in
its own slot, else a free one, else the last, waking the waker it displaces; it looks once more
and sleeps until woken, and the holder wakes every waker in the set as it lets go. With more
tasks than slots the displaced task polls again and displaces another, which costs time only. 4
configurations: 2 that must pass (three tasks and one slot, four tasks and two, with `AllTook`,
every task takes the side in the end), 1 mutation (a displaced waker dropped, not woken, breaks
`AllTook`) and 1 witness (a registration displaces another's waker).

`Requests.tla`, in the same family, checks the work that needs both sides of a source, a
dropped handle's close in particular (`src/io/source/requests.rs`), against a holder on each
side that loads the descriptor and uses it. The dropper raises the close in the source's request
word and takes the read side with one fetch-or that also raises the side's request bit; holding
it, it tries the write side the same way, and with both it performs the close. Taking fewer, it
lets go, never waiting. Sides are taken in one order: a holder of the read side that sees the
request bit tries the write side; a holder of the write side lets go first, then tries the read
side once. The dropper hands its object to the source before it raises the close, the close's own
hold still up; a job of the blocking pool (a file's call, a `send_file` chunk, a ring's attach or
detach in its mailbox) takes a lease on the object while the handle lives and may use the
descriptor after the drop; the last of the close's hold and the leases drops the object, so no
descriptor of nuclei's own is ever made for a call. The close lingers: once the dropper is done, a
task drains what the handle wrote through the handle's own object, which it keeps open until
then, holding the write side; finding the close not performed yet,
it waits on the write side, and the performer wakes the write side's waiters rather than
forget them as it does the handle's others. 12 configurations: 2 that must pass
(`NoUseOfClosed`, no holder and no job with a lease uses a descriptor closed under it;
`PerformedOnce`; `Closed`, once everything else is done the close was performed and the object
dropped; and liveness), 7 mutations (a holder that ignores the request bit, or takes a raised bit
for its own, breaks `Closed`; a dropper that performs holding one side, a dropper that drops its
object before the close is done, and a close that drops it with a lease out break
`NoUseOfClosed`; a holder of the write side that tries the read side while still holding its own
livelocks, and a close that forgets the lingering drain's wake strands it, both breaking
`Termination`), and 3 witnesses (a holder performs the close; the last lease, not the close, drops
the object; the lingering drain waits before the close is performed). The Rust tests in
`src/io/source/tests/requests.rs` hold a side from the test and check the same on real sockets,
each with a mutation of the code that makes one of them fail.

## The side's guard biased to its owner

`side_biased` (`tla/side_biased/SideBiased.tla`) checks the owner-biased guard (`Side::role`,
`Side::claim`, `Side::try_biased`, `Side::take_foreign`, `Side::poll`, `Side::contend`,
`Side::defer`, `Side::take_for_request`, `Held::release_or_again`, `Side::release_biased`,
`Side::unserved` and `Side::give_up` in `src/io/side.rs`; the heavy fence is `heavy` and
`heavy_retried` in `src/rt/handoff/fence.rs`), on a machine whose stores wait in a store buffer of two entries, as
`Side::try_biased`, `Side::take_foreign`, `Side::unserved`, `Side::poll`, `Side::poll_owner`,
`Side::with_owner`, `Side::owned_by`, `Side::contend`, `Side::defer`, `Side::take_for_request`
and `Held::release_or_again` in `src/io/side.rs`; the heavy fence is `heavy` and `heavy_retried` in
`src/rt/handoff/fence.rs`), on a machine whose stores wait in a store buffer of two entries, as
x86's do. A socket's side has an owner, the thread running its home shard, which serves the
driver's edges. The owner takes the side with a plain store of its word `own`, a compiler fence
and a plain load of the foreign word `intent`: zero, it holds; one, it undoes `own` and takes
today's word instead. It lets go with a plain store of `own` and a plain load of `intent`; only
when `intent` is one does it read today's flag word, and then with a locked instruction, which
drains its buffer first, so the read cannot run ahead of its store. Finding work left there
(the waiting, ready, deferred or request bit), it takes the side again through today's word and
does the work as today's holder does. A foreign call (a poll, a defer or a request) raises
`intent` with a locked instruction, runs the heavy fence (every buffer drained at once) and reads
`own`: zero, it switches the side to shared mode for good and takes today's word; one, it leaves
its work for the owner (a poll its waker and the waiting bit, a defer or a request its bit),
looks once more at `own`, and a poll sleeps while a defer or a request goes on. In shared mode
everyone uses today's word, as `side` checks it. The monitor moves the home shard to a spare only
through the slot protocol: its claim while the owner is outside its shard, the heavy fence, its
take. The slot's own words are atomic here, since `handoff` checks them on the same store
buffers; the old owner acts as a foreign thread from then on.

A heavy fence may fail (`fence::heavy_retried` tries it eight times). A foreign call whose fence
failed reads nothing the fence was to order (`Side::unserved`): after a full fence of its own it
reads the owner's claim. With none, no owner can hold biased, so the side goes shared and is
taken through today's word; with one, the call raises `intent`'s UNFENCED bit, leaves its work in
the word (a poll its waker and the waiting bit) and nudges the owner's shard to take and let go
of the side (a nudge reaches the shard once the claim recorded it; a claimant not recorded yet
takes the side next anyway). The owner, letting go of `own` at its fallback or its release,
switches the side to shared when it sees UNFENCED (`Side::switch_if_unfenced`), so the woken poll
takes through the word.

The claimant may never take the side again. Its shard may let go of the source for good
(`ClaimStops`: a thread's own shard whose `block_on` returned, a worker that went): it gives its
claim up after its last hold, with a locked instruction, and looks once more for work a fenceless
call left before that, which it does through the word (`Side::give_up`, called from
`Source::give_up_claims` as `src/rt/shard/going.rs` lets go of the sources). A fenceless call that
finds the claim given up takes the side itself; one that left its work looks at the claim, and at
the mode (the claimant may have switched the side as it let go, and looked for work then), again
after a full fence of its own (`Side::claim_given_up`), so one of the two looks sees the other's
store. Or the source may be homed elsewhere while the claimant's thread still runs it (`Rehomed`):
its own calls are then foreign ones, and when its fence fails it reads its own `own`, which needs
no fence, holds nothing, and takes the side itself (`Side::none_holds_biased`). A claimant that
gave its claim up claims the side again at its next take as its owner.

51 configurations: 25 that must pass (the owner and one foreign thread polling twice; one making a
defer and a request; the owner and two foreign threads polling, and making requests; a handoff
mid-run beside a foreign thread; a handoff after which the old owner polls and makes a request;
fences that may fail, with one and two edges, a defer and a request, and a handoff; every fence
failing, with an owner claimed, with none, and with two foreign threads; each with `Exclusive`,
one holder at a time, `NoSpin`, no thread waits for another except asleep until woken,
`NoLostWork`, every edge served and no left bit up once everything is finished, and
`SharedAbsorbing`, shared mode for good, with no deadlock; and `Termination` under weak fairness,
without and with a handoff, with fences that may fail, and with every fence failing with and
without an owner; a claimant shard that lets go of the source for good, with every fence failing
and with fences that may fail, and its liveness; the source homed elsewhere, with fences that never
fail and with every fence failing, and its liveness), 17 mutations (no heavy fence on the foreign path, an owner that holds without
reading `intent`, an owner that trusts a mode still biased over `intent`, a foreign thread that
holds through its intent alone without switching, a move of the shard while its owner is inside
a take, a move that leaves the old owner's stores in its buffer, a call that reads `own` after a
failed fence, and a switch stored before the owner's `own := 0` each break `Exclusive`; a release
that never looks for left work, one that reads the flag word with a plain load, and a nudge that
never reaches the owner each end in a deadlock, a lost wake; a release that finds work but does
not take the side again breaks `NoLostWork`; an owner that never switches on UNFENCED leaves the
poll failing its fence for ever, breaking `Termination`; a claim kept as its shard lets go of the
source, a give-up with no look for work left before it, and a fenceless poll that does not look at
the claim and the mode again after it left its work each end in a deadlock; a claimant's own fenceless call,
the source homed elsewhere, that leaves its work to itself nudges itself for good, breaking
`Termination`), and 9 witnesses (a foreign call that
leaves its work to the owner, a switch to shared mode, a handoff, the owner's release taking the
side again to wake a waiting poll, and to do a deferred bit a foreign defer left, a failed fence
the owner's switch serves, a failed fence with no owner that goes shared, a nudge served, a fenceless call that finds the
claim given up). The
switch stored before `own := 0` breaks `Exclusive` because the model's hold lasts until that store;
on x86 the owner touches nothing between them, so it shows the rule rather than a lost update.

The plain read of the flag word (`M_release_plain_look`) is the design's first form, and the
model found it loses a wake: the owner's loads run ahead of its `own := 0`, read `intent` as one
and the flag word with no waiting bit yet; the poll then raises the bit and looks once more at
`own`, which memory still says is one, and sleeps with nobody to wake it. The bit is raised
after the foreign thread's heavy fence, so the two form a store-buffering pair, and the locked
read puts the fence on the owner's side, only on the release in flight when the first foreign
thread arrives (every later owner take falls back to today's word).

`Claim.tla`, in the same family, checks who takes a biased side as its owner (`Side::role` and
`Side::claim` in `src/io/side.rs`, `SourceHooks::owner` in `src/io/source/hooks.rs`), on memory
that is sequentially consistent: the home shard's thread, another shard's and a thread that runs
no shard poll the side while the registration homes the source. A thread's candidate is the shard
it runs while the source is homed there or not homed yet; the first candidate's compare-and-swap
from zero claims the side, and a claimant takes it biased only while it does not hold it
already, so a call it makes under its own hold is foreign. 6 configurations: 1 that must pass
(with `Exclusive`, one hold at a time, and `HomeClaims`, no shard but the home claims the side
once the source is homed), 4 mutations (a claim made with a plain store, a role that leaves out
the claim's compare, and a role that leaves out its look at `own`, each break `Exclusive`; an
owner look that leaves out the home check breaks `HomeClaims`) and 1 witness (another shard
claims the side before the source is homed, and keeps it).

`Retire.tla`, in the same family, checks a design that keeps the operation count plain on a ring,
which was not built: `Source::op_out` and `op_done` in `src/io/source/ops.rs` change `ops_out`
with sequentially consistent read-modify-writes, against the flag of `Source::retire` in
`src/io/source/requests.rs`, as `ring/RingOp.tla`'s retire checks, and the model stays as the
check a plain count would have to pass. A ring's submit stores the count plus one and hands the operation to
the kernel; its `op_done`, on the ring the operation went to, stores the count minus one and
then, with a compiler fence only, reads the waiters' flags, and with the count at zero and a flag
up takes that waiter's waker and wakes it. A plain count needs one writer at a time, so a
source's re-home to another ring (`evict_now` and the re-attach) waits on the new ring's thread
until the count is zero before that ring submits: a side may still have an operation out on the
old ring. That wait and the retire's are the same: register the waker, store the flag, run the
heavy fence, read the count; zero, go on, else sleep until woken and look again. The retire's
request and the re-home's move are one step each (no submit of the old home after them, and
nothing assumed of how they order memory). 14 configurations: 6 that must pass (two and three
operations on one ring, and a re-home with an operation still out on the old ring, with one and
two operations there, with `NoLostUpdate`, once every store landed the count is the operations
really out, and `FreedAfterOps`, the object goes only once no operation of the source is out on
either ring, and no deadlock; and `Termination` with and without a re-home), 5 mutations (a
retire with no heavy fence, and one that reads the count before raising its flag, each let the
object go while the kernel holds an operation, breaking `FreedAfterOps`; an `op_done` that reads
the flags before its decrement breaks `Termination`; a new ring that submits before the count is
zero, and a re-home whose wait has no heavy fence, so the old ring's completion counts down a
count the new ring writes, each break `NoLostUpdate`), and 3 witnesses (a retire that sleeps, one
woken by `op_done`, and a re-home that waits for the old ring's last completion). The Windows
port keeps today's atomic count. The models take a foreign call's step as one step, leave the
side's contents to `side`, and take the deferred and request bits as work a holder does when it
takes them.

## Reads and writes from a task's own buffer

`lent` (`tla/lent/LentRead.tla`, `tla/lent/LentWrite.tla`, `tla/lent/LentFile.tla`,
`tla/lent/LentZc.tla`) checks `read_owned`, `write_owned` and `write_zero_copy` on streams
(`src/io/source/read.rs`, `src/io/source/write/lent.rs`), where the task hands the side its own
buffer and the driver reads into it or writes from it with no copy, and on files
(`src/fs/file/`), where the buffer goes to a job of the blocking pool or the ring, beside the
file's positional calls, syncs and direct IO. The guards are abstract here (a step under one runs
whole; `side` checks the side's).

The read: bytes arrive in order, each with an edge, and then the stream ends. The lending task
takes what another read left first (bytes, or the end); otherwise it lends its buffer, which
the driver fills at once if the socket may hold bytes or on a later edge, and wakes it; the
task takes the buffer back. It may go away while the buffer is lent: what the driver read into
it then becomes the read-ahead. A second task reads as usual until it reads the end. While a
filled buffer waits to be taken back, the driver reads nothing more, so a task that went away
hands its bytes on ahead of anything read after them. 12 configurations: 5 that must pass
(buffers of one and two bytes, a lender that may go away and one that stays, with
`Conservation`, no byte lost or made up; `Order`, each task gets its bytes in order;
`NoScribble`, the driver reads only into a buffer the side has; `AllTaken`, every byte is
taken; and liveness), 4 mutations (a lender that goes away and takes its bytes with it breaks
`Conservation`; reads that go on while a filled buffer waits break `Order`; a buffer taken back
while the side still counts it lent breaks `NoScribble`; a fill that wakes nobody ends in a
deadlock), and 3 witnesses (the driver fills the buffer on an edge, the lender's own poll fills
it at once, a lender that went away leaves its bytes to the read-ahead).

`LentReadRing.tla` checks the same read on a ring (`read_owned` and `lent_idle` in
`src/io/source/read.rs`, `submit_ops` and `op_done` in `src/io/source/read/ops.rs`), where a
read is an operation the kernel completes later and a side has one out at a time. A plain read
asks for one into a buffer of the pool and its task goes away while it is out; then a task reads
with its own buffer until the stream ends. Its first lend finds the operation out, so none goes
out for the buffer, and the operation completes into the read-ahead: the completion wakes the
lender, whose buffer comes back to take those bytes before it is lent again. 6 configurations: 3
that must pass (three bytes through a buffer of two and two through a buffer of one, with
`Conservation`, `Order`, `NoScribble` and `AllTaken`, the lender takes every byte; and
`Termination`), 2 mutations (a waiting buffer that stays lent while bytes wait in the read-ahead,
and a completion that wakes only the plain readers, both leave the lender waiting forever: a
deadlock), and 1 witness (the buffer comes back for the bytes the dropped read's operation
brought).

`LentDatagram.tla` checks two tasks' owned datagram receives on one socket (`read_owned_from` and
`reclaim` in `src/io/source/read.rs`, `op_done` in `src/io/source/read/ops.rs`). One task's buffer
waits lent while the driver brings a datagram into a buffer of its own, through an operation it
had out before the lend (a ring, a completion port): only the task whose buffer is lent, which
holds none, takes it back to copy that datagram in; a task holding its own buffer copies the
datagram into it. 5 configurations: 3 that must pass (with datagrams ahead and with every datagram
received into the lent buffer, with `OwnBuffer`, each task gets its own buffer back,
`NoLostBuffer` and `Conserved`, every datagram in one place; and `Termination`), 1 mutation (a
reclaim by a task holding its own buffer, the bug that gave a second task the first one's buffer,
breaks `OwnBuffer`), and 1 witness (a datagram ahead while a buffer waits lent and empty).

The write: the socket is full and a byte waits in the write-behind. The lending task lends a
buffer of three bytes, which the driver writes after the write-behind as the peer makes room,
and a later copied write waits until it is out. A lender that goes away has its write withdrawn
if none of it went out, and finished by the driver if some did, so the wire carries 1 2 3 4 5
or 1 5 and never part of the buffer. 12 configurations: 5 that must pass (sockets that hold one
and two bytes, a lender that may go away and one that stays, with `WireOrder`, the bytes in
order and the buffer whole or not at all; `Delivered`, everything written reaches the peer;
`NoScribble`; and liveness), 4 mutations (withdrawing a write that started and a copied write
that passes the lent buffer break `WireOrder`; a task that takes its buffer back once some of
it went out breaks `NoScribble`; an end that wakes nobody deadlocks), and 3 witnesses (a buffer
that goes out over several calls, the driver finishing the write of a task that went away, a
withdrawn write). A vectored write (`write_vectored_owned`) is this write: its buffers are lent
as one, and each call hands the kernel every byte not sent yet at once, so the model's rules are
its rules. On a file a vectored write is the lent write at the cursor of `LentFile.tla`, and a
vectored read on either is the lent read, filling each buffer's room before the next one's (an
order the property test `buf::tests::vectored::a_read_fills_rooms_in_order` checks).

The file (`LentFile.tla`) checks a file handle's reads, writes, syncs and seeks
(`src/fs/file/`: `mod.rs`, `positional.rs`, `orphans.rs`, `durable.rs`, `work.rs`) in five
scenarios, which a constant picks so that each configuration holds only the tasks its rules need.
In all of them the file has a cursor and an epoch, which every write and seek at the cursor moves
on, and its jobs run on the blocking pool or the ring of the task's shard, in any order; a write
on the ring may land in two parts, and a shard that goes has its ring's calls made on the pool,
from where they stopped.

- **cursor** (the first one checked): two tasks each read one cell at the cursor into their own
  buffers: a read waits for the write in flight, its job reads at the cursor, and its result
  counts only if the cursor and the epoch are still those it read at, else it reads again. A
  third task writes a cell from the pool, then one from its own buffer (which waits for the write
  in flight and then is that write), then seeks back to the start. Any task may go away while its
  job is out: a read job is cancelled or its result dropped, and a lent write still lands. A file
  opened to append makes its writes on the pool at its end, wherever the cursor was; once one
  landed the cursor is the end of it; and its writer appends once more after the seek. In Rust a
  seek needs the handle exclusively, so it cannot overlap a read; the model lets it, so the epoch
  rule is checked for any path that moves the cursor back.
- **positional**: a task writes cell 0 at an offset of its own (`write_at`) and another reads it
  (`read_at`), while the cursor writer writes cell 0 once, before, while or after the positional
  write is out. Neither positional call reads or moves the cursor or the epoch; each waits first
  for the cursor writes accepted before it. The positional writer may go away while its write is
  out: the write still lands, the file keeps it (`orphans`), and a cursor write after that waits
  for it. A change of a range of the file (`allocate`: reserve, punch a hole, zero) and each chunk
  of a copy into the file (`copy_range_to`) are positional writes in this scenario: both go
  through `Out` and `poll_ordered`, the file keeps one whose future went away, and the cut of
  `set_len` moves the generation on as a positional write's end does.
- **generation**: a cursor reader reads two cells through the read-ahead (a job reads ahead two
  cells), another one cell into its own buffer, while a task writes cell 1 at an offset of its
  own. When a positional write's task takes its end (or the file takes the end of one whose task
  went away), the file's generation moves on, and a cursor read counts a job's result, or hands
  out cells read ahead, only of the generation it began in.
- **sync**: the cursor writer's second copied write waits in the write-behind while the first is
  in flight, and two tasks each sync once both were accepted. A sync waits until the write-behind
  went out and every write in flight landed. The handle makes one sync call at a time, kept by
  the file state, not by its task: a sync whose call would go beside another's waits for that
  one's end, and a task may go away with its call out, which the next sync then takes. The
  kernel's call writes back and looks for an error in one step, and its end reaches the slot in
  another; a write-back the device fails loses every cell not yet durable, and the kernel reports
  the error to the first call that looks, to it alone. A sync fails for its own call's failure or
  one of a call made before its own, and one called after a failure fails with no call. The sync
  of a range (`sync_range`) is such a sync with another call.
- **sync_lost**: as sync, and the kernel fails one cursor write the handle had accepted: none of
  its bytes land and the write-behind after it is dropped. The failure waits in the state until a
  flush reports it (the writer's, or the one a sync starts with), which forgets it as a stream
  does; the handle also keeps a record of it that nothing forgets, and every later sync fails
  with it, with no call.
- **sync_clone** and **sync_clone_race**: the second sync is made on a clone of the handle
  (`try_clone`), with its own state, the same kernel error cursor and the same record, which
  keeps the sync calls of the handle and its clones: one call at a time across them all, a sync
  whose call would go beside a clone's waiting for that one's end and taking it. In sync_clone the
  clone syncs first and the handle's sync is called once it is done; in sync_clone_race the two go
  at once.
- **sync_iopoll**: as sync, on a ring made to poll for its completions (`IORING_SETUP_IOPOLL`),
  which refuses a sync and a write of a file not opened for direct IO; a refused call is made
  again on the blocking pool, as one cancelled because its shard went.
- **direct** and **dsync**: the file is opened for direct IO (direct), or to sync each write
  (`O_DSYNC`, `O_SYNC`, `FILE_FLAG_WRITE_THROUGH`: dsync): there a read job reads exactly the
  cell asked for (dsync reads through the read-ahead), and each copied write at the cursor is one
  kernel write of exactly its bytes, which waits for the write in flight instead of joining the
  write-behind, and is Ready only once it landed, with its own result (`write_landed`). A write
  the kernel fails (an unaligned one) answers its own error, and the cursor goes back to where it
  was made as its end is taken; its task may go away with the write out, which still lands, its
  answer waiting for a poll of that same write (the same bytes at the same place), never taken by
  the task's next write, which makes its own call. In these two `SyncMayFail` says whether the
  kernel may fail a write.

In every scenario each job runs on the handle's own descriptor, holding a lease on its object
until it ran (a cursor write, a read job, a positional call, a sync): once no task borrows the
handle it is dropped, and the last lease out closes the object, or handed back by `into_inner`,
which waits until no lease is out (a constant picks which, or neither).

The properties: `NoStaleRead` and `NoTornRead`, no read counts a value its cell no longer holds,
or a cell a write landed only part of, unless a positional write was out when it was taken (the
caller's own race, as with `pread` and `pwrite` from two threads); `AllLanded`, every cursor
write accepted is in the file at the end; for the append, `NoOverwrite`, no append writes over
what the file holds, and `CursorAtEnd`, the cursor is the file's end once an append landed;
`PositionalOrder`, each cell a positional write reached holds the write that came last in the
order the file keeps (a cursor write accepted after the positional one ended, else the positional
one, unless a cursor write raced it); `PositionalKeepsCursor`, an action property: no step of a
positional call moves the cursor or the epoch; `PosReadSees`, a positional read made after a
cursor write to its cell was accepted never reads what the cell held before it; `SyncCovers`,
every write a good sync covers (accepted, or returned for a positional one, before it was called)
is durable; `NoSyncAfterFailure`, no sync called after one failed succeeds; `NoFalseFailure`, a
sync whose own call succeeded, none before it failing, does not fail; `DirectExact`, on a direct
file every kernel read and write is exactly one a caller made; `DirectWriteLanded`, a write of a
file that lands first answers only once its kernel write landed; `FailureKeepsCursor`, such a
write that failed leaves the cursor where it was made; `NoCallOnClosed`, no job's call
runs on a descriptor that closed; `NothingRefused`, no call a polled ring refuses ends as a
failure; and liveness (`Termination`). The liveness runs tell states apart only by what a step
reads (`LiveView`, their configurations' `VIEW`), leaving out the records only the properties
read: two states that differ only in those have the same steps ahead, so `Termination` holds of
one exactly when of the other, and each such pair is checked once (`PF_live`, 122 s before, runs
in 49).

81 configurations. 31 must pass: tasks that may go away and tasks that stay, a file opened to
append, positional calls, the generation, syncs that may fail (with their tasks staying, and
going away with a call out), a write the kernel fails beside two syncs, a sync of a clone that
fails before the handle's, the syncs of a handle and of its clone at once, calls a polled ring
refuses, a direct file (with writes the kernel may fail and a writer's task that may go away
too) and a file that syncs each write, each with its
safety properties; a handle dropped or handed back with cursor jobs, and with a positional write
left by its task, still out, with `NoCallOnClosed` beside them; and liveness for the cursor,
append, positional, generation, sync (both ways), lost write, clone, clone race, polled ring
direct and dsync scenarios. 34 mutations must break the property
their rule protects: a result that counts on the cursor alone breaks `NoStaleRead`, through the
seek back; a lent write that goes in flight over the one there, a lent write cancelled when its
task goes away, a write cut short on the ring that counts as done, and a write on the ring
cancelled with its shard that ends there break `AllLanded`; an append that lands where the cursor
was breaks `NoOverwrite`; a cursor that stays where an append was made breaks `CursorAtEnd`; a
positional write that goes while the cursor write before it is out (`pos_skips_wait`) and a
cursor write that goes while a positional write left by its task is out (`orphan_unordered`)
break `PositionalOrder`; a positional write that moves the epoch on breaks
`PositionalKeepsCursor`; a read job's result counted whatever positional write ended meanwhile
(`no_gen_check`), cells read ahead before a positional write ended handed out after it
(`ahead_no_gen`), and a positional write left by its task taken with the generation where it was
(`orphan_no_gen`) break `NoStaleRead`; a positional read that goes while the cursor write before
it is out breaks `PosReadSees`; a sync made with a write still in the write-behind or in flight
(`sync_no_flush`), and one made once the write-behind went out but ordered after the writes only
by the ring's drain (`sync_drain`: a write the shard handed to the blocking pool is not the
ring's, so the drain does not order it) break `SyncCovers`, and so do a call's failure that
counts only for its own task (`sync_task_records`: the next sync takes the end of one whose task
went away and drops its failure, then makes a call the kernel answers with no error) and a sync
that makes its call beside another's (`sync_unserialized`: the kernel reports the lost write-back
to one, and the other's task looks first), a sync that reads only whether a sync call failed
before (`sync_forgets_loss`: the writer's flush reports a lost write and forgets it, and the
next sync's call answers success for it), a sync that decides on what the kernel finished
rather than on what its state took the end of (`sync_kernel_view`: the kernel fails the write in
flight after the sync polled, and the sync makes its call before any poll took the failure), and
a clone that keeps a record of its own
(`sticky_unshared`: the clone's sync takes the kernel's error, and the handle's, called after,
finds none), and a handle and its clone each making its own calls beside the other's, the record
of a failure shared (`syncs_per_handle`, the code before: the clone's call takes the kernel's
error, and the handle's call, made beside it, answers success); a refusal of the polled ring
that ends the call (`iopoll_refusal_ends`) breaks `NothingRefused`; a failed sync forgotten once reported breaks
`NoSyncAfterFailure`; a sync that fails for any failure, a later call's too
(`sync_any_failure`), breaks `NoFalseFailure`; a direct read through the read-ahead and a direct write that joins
the write-behind break `DirectExact`; a descriptor closed at the drop with a job out, and an
`into_inner` that does not wait for the jobs, each with a cursor job and with a positional write
left by its task, break `NoCallOnClosed`; a direct write answered as it is submitted
(`direct_ok_early`, the code before) breaks `DirectWriteLanded`; a landed write's answer given to
whichever write asks next (`answer_by_place`: a write after one whose task went away takes its
answer and makes no call) breaks `AllLanded`; and a failed direct write that leaves the cursor
past it (`failure_moves_cursor`) breaks `FailureKeepsCursor`. 16 witnesses must be proved wrong:
a read that reads
again, the lent write of a task that went away landing, a read after the seek that counts the
lent write's value, a write on the ring landing in two parts, one cut short whose shard went
finished on the pool, an append after the seek landing at the end, a read that reads again only
because a positional write ended, a buffered read asking the kernel for more than its caller (the
read-ahead the direct rule takes away), the positional write of a task that went away landing, a
sync that fails, a sync that takes the end of a call whose task went away, a cursor job and a
positional write still out as their handle drops, a call the polled ring refused made again on
the pool, a direct write that answers its own failure, and one whose task went away landing,
its answer never taken.

The model shows why a sync waits for the writes before it rather than relying on io_uring's
`IOSQE_IO_DRAIN` (`MF_sync_drain`): the drain orders an entry after the ring's earlier entries
only, and a write may be on the blocking pool (its shard went, or the handle's calls run there);
in Rust the drain would also hold the sync behind every other operation of the shard's ring, a
multishot receive among them, which may never end. Waiting costs nothing the drain would not:
the writes it waits for are the ones the sync must cover.

The Rust tests in `src/io/source/tests/owned.rs`, `src/fs/tests/owned.rs`,
`src/fs/tests/positional.rs`, `src/fs/tests/durable.rs` and `src/fs/tests/direct.rs` check the
same rules on real sockets and files, each with a mutation of the code that makes one of them
fail.

The zero-copy write (`LentZc.tla`): `TcpStream::write_zero_copy` (`src/net/stream.rs`,
`src/io/source/write/calls.rs`), its chunks (`lent_want`, `submit_ops` and `lent_back` in
`src/io/source/write/ops.rs`, `entry` in `src/io/source/ring.rs`), the buffer its sends share
(`src/io/source/write/pinned.rs`), the `Released` it hands back (`src/net/released.rs`), the
ring's side of it (`ShardRing::zero_copy` and `reapable` in `src/rt/shard/ring.rs`), and the
shard's drop (`src/rt/shard/going.rs`) with the ring's keeper (`hand_off` and `keep` in
`src/rt/shard/ring/keeper.rs`). A task writes a buffer of three units and then one of one unit,
each with zero-copy sends of at most two units, one chunk at a time, and then reads what its peer
wrote; the peer writes to the task before it reads anything. For each chunk the kernel takes what
the socket has room for (or fewer: a short count) and posts a first completion, then keeps reading
the task's memory until it lets go of every unit it took (once the peer read it, or earlier if the
network acknowledged it, which may never happen) and posts the chunk's notification, as separate
steps. The side counts the first completion and sends the next chunk from where the kernel
stopped; the write ends for the task once every unit was counted, so its next write may go out
while the first buffer is still pinned. The buffer comes back through its `Released` once the last
hold on it let go: the lent write's, and each send's until its notification. The task may drop a
`Released`, go away while its first buffer is lent, or see a send fail. The shard may go once both
writes ended, with notifications still out: its ring goes to a keeper, which applies the ring's
completions until none is out. Only a ring another thread can reap sends zero-copy; on any other
every chunk is copied, and lets go of the buffer at its completion. The peer is assumed to read
in the end; the keeper has no bound of its own. 28 configurations: 10 that
must pass (both ends writing before they read with the bytes fitting the socket; a socket of one
unit, so every chunk is cut short, with dropped `Released`s and failures; a task that may go away;
a shard that may go; and a ring only its own thread may reap; with `WireOrder`, the units in
order, each once, and a withdrawn write not at all; `Delivered`, the stream whole at the end, or
for a task that went the first buffer whole or not at all; `NoScribble`, no buffer handed back or
freed while the kernel may read it; and `Finishes`, every write ends and every buffer comes back,
for each, with `KeeperLetsGo`, a keeper that took the ring lets go of it, where the shard may go), 9
mutations (a side that gets the first completion only with the notification, the bug
that shipped in `write_owned`, keeps the exchange from finishing; a shard that goes with no
keeper, its sends keeping what they hold for good (the bounded wait and forget the keeper
replaced), and a ring only its own thread may reap sending zero-copy, keep a `Released` from
resolving, breaking `Finishes`; a buffer handed back as the write ends, a dropped `Released` that
frees the buffer at once, and sends that let go of their buffers as the shard goes break
`NoScribble`; a short count sent again from the start, a chunk sent before the previous one
completed, and a started write withdrawn when its task goes break `WireOrder`), and 9 witnesses (a
write that pipelines behind a pinned buffer, a short count, a buffer freed at its last
notification after its `Released` was dropped, a withdrawn write, an abandoned write finished, a
send still holding its buffer as the shard went, a notification the keeper applied, a failed send
whose buffer waits for its notification, and a keeper that waits for good for a peer that never
reads, `KeeperLetsGo` broken under `SpecIdlePeer`).

`src/net/tests/zero_copy.rs` and `src/rt/shard/ring/tests_zc.rs` check the zero-copy write on real
sockets: both ends that write before they read finish, the buffer comes back whole only after the
notifications, a dropped `Released` and a dropped write, pipelined writes, a shard and a runtime
that go while a notification waits for a peer that reads only after (the buffer comes back once it
read, and nothing waits for it), and a ring only its own thread may reap copying.

## A datagram's sender

`sender` (`tla/sender/Sender.tla`) checks that a datagram receive names its sender
(`unix_addr` and `unnamed` in `src/io/sys/unix/unix_addr.rs`, `recv_from_udp_uninit` in
`src/io/sys/unix.rs`, used by the receives of `src/io/source/read.rs` (`ReadState::receive`,
`receive_lent`), `src/io/source/read/datagram.rs` (`receive_now`) and `src/io/source/ring.rs`,
and `poll_peek_sender` in
`src/net/udp.rs`). A peer sends datagrams; a receive takes one from the kernel and then makes the
sender's address for the task, while other code takes the process's last descriptors and gives
them back. Once the kernel handed a datagram over it is the receive's, so naming its sender must
not fail: the unnamed address of a socket pair's end is made from an empty path, with no socket;
and where macOS's kernel names no sender, for a receive into an empty buffer, a connected
socket's sender is its peer, whom the kernel names. A look at the next datagram's sender peeks
one byte, so the kernel names it on a socket connected to nothing too. 7 configurations: 3 that
must pass (`Conservation`, no datagram lost, `Order`, and `PeeksName`, every look at a sender
names one, with buffers that have room and with empty ones on a connected socket; and
`Termination`), 3 mutations (naming the sender by opening a socket, which fails with no
descriptor free, and answering an error for a receive into an empty buffer whose sender the kernel
did not name, both as the code once did, lose the datagram the kernel handed over and break
`Conservation`; a look that peeks into an empty buffer, as it once did, names no sender on a
socket connected to nothing and breaks `PeeksName`), and 1 witness (a receive names an unnamed
sender while no descriptor is free). The Rust test
`emfile::datagram_sockets_open_before_send_and_receive_with_no_descriptor_left` in
`tests/faults/emfile.rs` receives on a real pair with no descriptor left;
`a_datagrams_sender_is_peeked_and_it_stays_to_be_received` in `tests/net_api.rs` and the
`buffers_*` rows of `tests/sizes/datagrams.rs` peek a sender and receive into an empty buffer.

## A datagram call made with no guard

`dgram` (`tla/dgram/DgramQuick.tla`, `tla/dgram/DgramQuickSend.tla`) checks the datagram calls
a task makes at once, with no guard, while the side holds nothing (`poll_receive_as` in
`src/io/source/read/calls.rs`, `poll_send` in `src/io/source/write/calls.rs`, each with its
guarded call out of line in `poll_receive_held` and `poll_send_held`, the word of
`src/io/source/quick.rs` that `quick_word` and `quick_holds` compute and `releasing` in
`src/io/source/hooks.rs` leaves as each holder lets go, `receive_now` and `send_now` under the
guard, the edges of `serve` and `on_event`). Each side's last holder leaves a word: raised while
the side holds something or waits for an edge, and on the read side its count of edges. A call
that finds it clear asks the kernel at once. A receive the kernel answers "not now" takes the
guard with the word it saw, and waits without asking again only if no edge was counted since; a
send raises the word under the guard before it asks again, so the writable edges the driver lets
go by while the word is clear are never one a call waits for. In the receive model a task drops
an owned receive whose buffer the driver may have filled, then receives the rest; in the send
model a task sends into a socket that fills while a peer reads. 16 configurations: 4 that must
pass (`InOrder` and `Termination` for each), 6 mutations (a word that forgets the datagram the
side holds breaks `InOrder`; a receive that waits on the word it saw whatever came since, one that
compares with the word left rather than the side's own count after an edge served in its hold, a
send that raises the word only as it lets go, one that waits without asking again, and a word
that forgets a call waiting for room break `Termination`), and 6 witnesses (a receive and a send
made with no guard, a receive that waits on the word it saw, a datagram held from the dropped
receive taken first, a writable edge let go by, a send that waits for room).
`tests/faults/datagram_quick.rs` drops an owned receive the driver filled before two borrowed
receives (UDP and Unix), and waits for room on a full Unix datagram peer, on each backend.

## A caller's own descriptor

`asyncfd` (`tla/asyncfd/AsyncFd.tla`) checks `AsyncFd` (`src/io/async_fd.rs`) and the side's
state for a caller's descriptor (`Kind::Fd`), at the grain of each atomic access. A peer writes;
on epoll and kqueue each write brings an edge that marks the side ready and counts it, and on
io_uring a poll armed while the side is not ready and a task waits completes once the socket
holds bytes. A task waits until the side is ready, notes the count (its guard's tick) and
makes its own call; a call that would block clears the side only if the count is still the
tick, since an edge after the call is the only one it gets. With more than one task a look
holds the side's guard for a moment, and a clear that finds the side held leaves its tick for
the holder, who clears the side as it lets go (`Source::fd_clear_read` and `fd_clear_write`
with `Side::run_or_defer`, the tick in `LeftClear` of `src/io/source/clear.rs`); of ticks left
at once the newest is kept, the only one that can still clear. 10 configurations: 6 that must
pass (one task on edges and on the ring's poll with `AllTaken`, every byte taken, and edges with
`Counted`; two tasks on edges and on the ring with `NoSpuriousReady`, no task finds the side
ready with no edge since its own clear, and `AllTaken`; three tasks with `NoSpuriousReady`), 3
mutations (a clear that does not look at the count breaks `AllTaken`; a clear dropped when the
side is held, the code before the fix, and a tick left that replaces a newer one break
`NoSpuriousReady`), and a witness (a clear that finds a newer edge and keeps the side ready).
The unit tests in `src/io/async_fd.rs` place an edge between the call and the clear on each
side (the mutation fails both), `src/io/source/tests/caller_clear.rs` clears each side while
another holds it and keeps the newest of the ticks left (both clears fail before the fix), and
`tests/async_fd.rs` reads every byte of a peer that writes while the caller reads, on each
backend.

The same family checks a socket's side turning from the handle's own IO to its caller's calls
(`try_io`, `async_io` on the sockets; `CallerMode.tla`, `CallerWrite.tla`). On the read side the
task reads once through the handle, which reads ahead and, on io_uring, keeps a multishot
receive out, or, for a ring's stream read by readiness, reads its byte from the socket with a
multishot poll armed; then its own calls fail while the handle holds data read ahead (the
handle's reads take it first), stop a receive or a poll still out and wait for it to end, and
from then on follow the edges and polls as above. On the write side the bytes the handle wrote
behind go out before a send of the caller's, and a send the socket refuses clears the side only
if no edge came since its look, the peer's read bringing the edge. 15 more configurations: 8
that must pass (edges and the ring, four writes, with `InOrder`, every byte taken once in the
order written, and `AllTaken`; the ring's read by readiness with both; four bytes behind and
three of the task's own with `OutOrder` and `AllOut`, and a socket that holds one unread byte
with both), 5 mutations (a call with data read ahead breaks `InOrder`; a stopped receive that
ends with the side ready and wakes nobody, and a switch that leaves the stream's poll armed,
break `AllTaken`; a send with bytes still behind breaks `OutOrder`; a refused send's clear that
does not look at the count breaks `AllOut`), and 2 witnesses (a call that finds data read
ahead, a stop that ends the receive with nothing brought). `tests/net_caller.rs` runs each case
on both Linux backends, and the three code mutations fail it.

## A source's operations on its shard's ring

`ring` (`tla/ring/RingOp.tla`) checks how a side of a source works on an io_uring ring
(`src/io/source/ring.rs`, `src/io/source/write/ops.rs`, `src/rt/shard/ring.rs`) when the
side is held from another thread than the ring's. A task there writes twice; each write is
accepted into the side, and the side's operation goes to the ring one at a time. Only the
ring's own thread submits: a task elsewhere posts a kick once it has let go of the side, and
the ring's thread submits what the side wants. Submitting raises the side's flag (an operation
is out) and the source's count of operations in the kernel. When the kernel completes one, the
ring's thread lowers the count, leaves the completion in the side's one-slot mailbox and
defers it to the side: applied at once if the side is free, else by its holder as it lets go,
which then asks for the next operation. (`Source::op_done` in `src/io/source/ops.rs` tries the
side's hold first, on either side, and applies a completion to a free side with no trip through
the mailbox, which is the model's put and apply with nothing between them: on the read side
after the arrivals still queued, as the deferred work takes them; a held side takes the mailbox
and the deferred bit, as modelled.) A retire deregisters the source, cancels what is out
and waits until the count is zero: it puts its waker in, raises a flag, and only then looks at
the count, while the ring's thread lowers the count and then looks at the flag. 11
configurations: 3 that must pass (`OneOut` and `NoOverwrite`, one operation out and one
completion in the mailbox at most; `SingleIssuer`, only the ring's thread submits;
`RetiredIdle`, once the retire returned the kernel holds no operation of the source; the
retire returns; and with no retire, both writes go out), 6 mutations (a second operation out
while one is breaks `OneOut`; a task that submits from its own thread breaks `SingleIssuer`;
a want left unkicked keeps the writes from going out; a completion that wakes nobody, and a
retire that looks at the count before raising its flag, keep the retire from returning; a
retire that does not wait breaks `RetiredIdle`), and 2 witnesses (the task's thread applies a
completion as it lets go; the retire waits for one).

`tla/ring/RingLent.tla` checks `write_owned` through the ring when its task may go away while
the buffer is out with the kernel: the kernel takes some of the buffer, or, if a cancel came
before it took any, completes cancelled; the task's going asks for that cancel when nothing
went out yet; a completion that leaves an abandoned buffer with nothing sent withdraws it, and
one that leaves part of it sent goes on to the end. 6 configurations: 2 that must pass
(`WholeOrNothing`, the stream gets the buffer whole or not at all; and the write ends), 2
mutations (withdrawing a write part of which went out breaks `WholeOrNothing`; leaving the rest
of an abandoned write unsent keeps it from ending), and 2 witnesses (a withdrawn write; an
abandoned write finished after part of it went out).

`tla/ring/RingMulti.tla` checks a stream's read side with multishot receives
(`src/io/source/read/ops.rs`, `src/io/source/read.rs`, `src/rt/shard/ring.rs`): the reader's
first read arms one receive, the kernel fills a buffer of the shard's group per message and
posts an arrival, the ring's thread hands each arrival to the side in order and stops the
receive past its cap, and the receive ends (cancelled, dry, at the stream's end) with one last
completion the side applies after its arrivals. A reader of lent buffers stops an armed receive
and reads straight into its buffer. A read into a buffer of the caller's of at least 16 KiB
(`ReadState::read_direct`) is made by the task with `read(2)` when nothing is read ahead and no
receive is out; with a multishot receive out it stops it through the same `stop_multi` and
waits, so the stop's last arrivals and its end come first, and the next small read arms a
receive again. 17 configurations: 6 that must pass (four messages through three buffers with a
cap and a burst of one, plain, with lent buffers and with reads big and small, with `InOrder`,
no message lost, doubled or reordered, `OneOut`, `NoArmWithAhead`, `CapHeld` and `BuffersBack`,
every buffer back in the group at the end; and `Termination` for each), 5 mutations (a ring that
never stops a receive breaks `CapHeld`; a receive armed while one is out, and a small read that
arms one while a big read's stop is in flight, break `OneOut`; a big read straight on the
socket while the receive is out, or with chunks read ahead, breaks `InOrder`), and 6 witnesses
(a dry end, a stop past the cap, a message into a lent buffer, a message read straight on the
socket, a big read's stop, and a receive armed again after it). The reader makes at most two
big reads, so a reader that keeps switching between sizes cannot spin the model.

`tla/ring/RingInc.tla` checks the same receives on a group filled in pieces (`IOU_PBUF_RING_INC`;
`RecvGroup::hand_out`, `settle`, `take_back`, `take_in_now` and `charge` in `src/rt/shard/recv.rs`,
`arrived` and `take_in_now` in `src/rt/shard/ring.rs`). The kernel keeps a buffer while it has room: each message goes after the
bytes already there, and its completion carries BUF_MORE until the one that fills the buffer; a
receive that ends leaves the buffer partly filled for the next. For each buffer the ring's thread
counts where the next piece starts, the chunks of it out and whether the kernel is done with it,
and gives it back to the kernel only when the kernel is done and no chunk of it is out. A chunk
counts at least a minimum against its receive's cap, and a datagram socket takes pool buffers
while the group is filled in pieces. The model keeps the message each unit of a buffer holds, so
a buffer filled again under a live chunk shows as a wrong message read. 13 configurations: 6 that
must pass (four and five messages, with one and two completions posted ahead of the ring, and a
datagram socket, with `InOrder`, `NoReuse`, no buffer back under the kernel or a live chunk and
never twice in the kernel's ring, `BuffersBack`, `CapHeld`, the chunks of a receive within its cap
at the minimum charge plus the batch the kernel posted when the ring passed it and the cancel's
burst, and `NoCut`, no datagram cut; and `Termination` for each), 5 mutations (a buffer back on
its last chunk while the kernel still holds it, and back on the kernel's last piece while chunks
are out, break `NoReuse`, and with six messages the first loses a message, breaking `InOrder`; a
chunk that counts its length only lets a peer sending a unit at a time past the cap, breaking
`CapHeld`; a datagram socket arming a multishot receive on the group gets a datagram cut, breaking
`NoCut`), and 2 witnesses (a buffer handed out in two pieces, a buffer given back).

`tla/ring/RingEnd.tla` checks that a stream's end reaches its reader through a multishot
receive (`ShardRing::arrived`, `look_for_end` and `submissions_issued` in
`src/rt/shard/ring/arrivals.rs`, `sys::end_queued` in `src/io/sys/unix/linux.rs`). Linux takes
the receive in three moves: a first try, the arming of its poll with one look, and a pass for
each wake after that. Bytes and an end that come between the try and the arming wake nobody; the
arming look's one pass takes the bytes, the socket's count of what is left (which leaves out a
Unix stream's every end and a TCP reset) says none, and the pass waits for a wake that came
already, so the end is never reported. The ring's thread looks at the socket at the receive's
first arrival made after the arming (with a submission thread an arrival may come before it, and
the next one looks again); an end found there stops the receive, and the next one's first try
takes it. 7 configurations: 4 that must pass (two pieces and an end, on a ring with no submission
thread and on one with it, with `NoLoss`, no piece lost or made up, `EndLast`, the end after
every piece, and `OneOut`; and `Termination` for each), 2 mutations (a ring that never looks,
the code before the fix and the hang `reset_during_a_read` met on CI, and a look made before the
arming taken as done, each break `Termination`), and 1 witness (the ring stops a receive for an
end it found queued). `src/rt/shard/ring/tests_end.rs` opens the window on a real kernel every
time: it has the kernel skip the receive's first try (`IORING_RECVSEND_POLL_FIRST`) with bytes and
the end already queued, for a Unix stream's reset and close and a TCP reset.

`tla/ring/RingClose.tla` checks a ring source dropped with an operation out
(`Source::detach_ring` in `src/io/source/ring.rs`, `ShardRing::detach`, `take_out` and
`finish_leaving` in `src/rt/shard/ring.rs`, `RingPoller::submit_now`, the close's lease in
`src/io/source/requests.rs`): a listener with an accept out, its slot a fixed file of the ring's
table or one naming its own descriptor, which the ring never copies. The detach cancels what is
out, hands every entry naming the slot to the kernel at once (the cancel ending the accept in the
same call, the kernel's task work run), takes the file out of the table and releases the slot,
which stays reserved until the accept's end is taken; a lease keeps the handle's object open
until no entry naming its number waits to reach the kernel: where the kernel holds completions it
has no room for, until the ring's next wait, and for a drop on another thread, until the ring's
thread applies the detach from its mailbox. Someone opening a file meanwhile gets the number once
the object closed. The kernel may refuse the take-out from the table once (`UpdateFails`, no memory
for the update): the slot then stays held with the file in it, and the take-out is tried again
after the ring's next wait, which a timer the refusal arms brings though nothing else is out. 22
configurations: 12 that must pass (each kind of slot, dropped on the ring's
thread or another, with the kernel taking everything or busy, with `NoStray`, no entry reaches
the kernel on a number another file took; `SlotReserved`, a slot is free only once no entry names
it; `ClosedAtDrop`, dropped on the ring's thread with the kernel taking everything, nothing holds
the file when the drop returns, unless the kernel refused the take-out; `SlotEmpty`, a free slot
holds no file in the table; and liveness, `AllClosed` and `Termination`; 4 of them with the
refused take-out), 7 mutations (no
lease, so the object closes with an entry naming its number still queued, breaks `NoStray`; the
cancel left to the ring's next wait, and the file kept in the table until the slot frees, the two
halves of the bug a listener dropped with an accept out still accepting after, break
`ClosedAtDrop`; a slot free at its release breaks `SlotReserved`; a refused take-out ignored and
the slot released, as before the fix, and one tried again with no timer to wake an idle ring,
break `AllClosed`; one tried again but with the slot released at once breaks `SlotEmpty`), and 3
witnesses (a detach left to the next wait; the number taken by another file; a refused take-out
tried again). `src/rt/shard/ring/tests.rs` has the kernel refuse a retiring source's take-out and
checks the slot stays held and the peer sees the end with the shard waiting on nothing else.
`tests/faults/drops.rs` drops a listener
with an accept out and checks a connect is refused when the drop returns, and drops a stream with
a read out from a thread that then blocks and checks its peer reads the end.

`tla/ring/RingSend.tla` checks a datagram socket's sends (`WriteState::send_now` in
`src/io/source/write.rs`, the poll it waits on in `submit_ops` and its end in `op_done`,
`src/io/source/write/ops.rs`; on epoll and kqueue the socket's edge in `serve` stands where the
poll does). A task sends datagrams one call after another; the first may be its own buffer lent
to a send of the ring's, whose task may go away while it is out. Every other call hands its
datagram to the kernel itself once nothing of the side is out, and the kernel answers at once:
taken, refused (too large for any socket), or no room, when the call waits for the poll and
tries again. A peer reads what the socket holds, which starts full. Before, a call copied its
datagram and queued it for the ring, answering taken at once: a datagram too large for the
kernel was reported sent and its refusal reached the next call, which the size sweep
(`tests/sizes.rs`) found at 65 508 bytes of UDP. 10 configurations: 4 that must pass (a lent
datagram whose task may go, then a refused one and one more; borrowed sends only; with
`OwnResult`, every call answers the kernel's own verdict on its datagram, and `InOrder`, the
kernel takes the task's datagrams in the order it sent them; and `Termination` with
`Delivered`, every call ends and every datagram the kernel can take reaches the peer), 3
mutations (the old queue-and-answer breaks `OwnResult`; a call that goes to the kernel with the
lent send of a task that went still out overtakes it, breaking `InOrder`; a poll that wakes
nobody breaks `Termination`), and 3 witnesses (a call that waits for room, a refusal answered by
its own call, a call that waits behind the lent send of a task that went). A Windows completion port
(`Backend = "port"`) sends from the task too (`send_now_port` in `src/io/source/write/datagram.rs`),
on a socket made non-blocking, and a call that finds no room waits for the port's poll of the socket
(an AFD poll for room to send, `start_poll` in `src/io/source/port.rs`). Its datagrams include one
the kernel refuses only as it sends it (no route), which a call of the task's own hears at once. 4
more configurations: 2 that must pass (`OwnResult` and `InOrder`; `Termination` and `Delivered`),
and 2 mutations (the port's old copy, queue and answer breaks `OwnResult`, as a refusal reaches the
next call; a poll for room that wakes nobody breaks `Termination`).

The same model checks a stream's writes (`Stream`: `write_direct`, `wait_for_room` and `write` in
`src/io/source/write.rs`). The task writes small chunks and large ones (16 KiB or more,
`BEHIND_MIN`); a chunk goes to the kernel from the task's own buffer when nothing of the side is
ahead of it and the socket has room. A small one that cannot is copied into the write-behind and
taken at once, and the ring sends the write-behind once nothing else is out. A large one is never
copied: it waits for what is ahead of it to go out, or for the poll when the socket is full, and
tries again. Before, a large chunk that found the socket full was copied too, so a send of every
chunk stayed out with the ring and every later chunk was copied as well (the bulk row of
`ci/op_count`, a 64 KiB copy for every chunk). 10 configurations: 2 that
must pass (`OwnResult`, `InOrder` and `NoLargeCopy`, no large chunk is ever in the write-behind or
the ring's send of it; and `Termination` with `Delivered`), 5 mutations (a large chunk that goes to
the kernel with the write-behind ahead overtakes it, breaking `InOrder`; the old copy breaks
`NoLargeCopy`; a send's end that wakes nobody, a full socket that asks for no poll, and a poll that
wakes nobody each leave the large chunk waiting, breaking `Termination`), and 3 witnesses (a large
chunk that waits for the poll, one that waits for the write-behind ahead of it, a small chunk
copied into the write-behind).

`tla/ring/RingRecv.tla` checks a datagram socket's receives (`receive_now` and
`datagram_ready` in `src/io/source/read/datagram.rs`, the bound in `datagram_want` and the ring's
poll armed in `submit_ops`, `src/io/source/read/ops.rs`, its arrivals in `take_arrival`, the edge
in `serve`; on a port `receive`, `receive_starved` and `PortMem::RecvFrom` in
`src/io/source/port.rs`), on epoll or kqueue, on a ring and on a Windows completion port.
A peer sends a small datagram and then the largest the socket carries, which for a Unix socket
is more than the pool's largest buffer holds; the task receives each into a buffer that holds
it, maybe asking first whether the socket is readable. The task receives a datagram itself into
its own buffer (on epoll and kqueue always; on a ring a Unix datagram, and a UDP one unless the
ring's group holds any UDP datagram whole), waiting for an edge or the ring's poll when none is
there; a look at readability looks and takes nothing. The ring's poll of a side whose task
receives itself stays armed once made (a multishot poll): each datagram that comes says so, as
an edge does, and a call that waits asks the kernel again while the poll stays. Only a ring
whose group holds any UDP datagram whole receives UDP ahead, into a buffer that holds the
largest datagram UDP carries. Before, a ring's UDP side always received ahead into the pool,
which cost a buffer of the pool and its copy per datagram, and before that the side received
ahead into the pool, into a buffer as large as the task's
(failing with `OutOfMemory` for a task's buffer the pool could not hold) or, for a look at
readability, into the pool's largest buffer, which cut a Unix datagram past 64 KiB that the
task's buffer would have held whole: both found by the size sweep. 18 configurations: 10 that
must pass (Unix and UDP datagrams on epoll and on a ring, UDP on a ring that receives it ahead
and on one that does not, with `NoCut`, every datagram received whole, and `InOrder`; and
`Termination` for each), 6 mutations (a look that receives ahead into
the pool's largest buffer, a ring's UDP receive ahead into a buffer below the largest datagram,
and a ring that receives a Unix datagram ahead for a task that receives it itself break `NoCut`;
a poll, and an edge, that wake nobody, and a call that waits behind the armed poll as behind an
operation out, break `Termination`), and 2 witnesses (a call that waits for the poll, a datagram
received ahead and taken). A port receives UDP ahead too, into a buffer of the pool that holds the
largest datagram whatever the call that waits asked for, a cut datagram completing as a success
(`STATUS_BUFFER_OVERFLOW`); with no such buffer in the pool it looks with a zero-byte receive that
leaves the datagram queued, and the task receives it itself once the look said one came. 7 more
configurations: 4 that must pass (UDP on a port received ahead, and on a port the pool has no
buffer for, with `NoCut` and `InOrder`, and `Termination` for each), 2 mutations (a receive ahead
into a buffer as large as the call that waits asked for, as a port's was, and a ring's into the pool
once its group ran dry, cuts the largest datagram for a look at the sender, breaking `NoCut`), and a
witness (a port's zero-byte look, then the task's own receive).
With a task's buffer shorter than the datagram, every receive answers as std's does on the same
system (`AsStd`): on unix the kernel cuts the datagram to the buffer and the receive answers the
cut length as a success, so the caller sizes its buffer; on Windows the receive fills the buffer
and answers `WSAEMSGSIZE` as an error, where a port's receive answered the buffer's length as a
success before. 6 more configurations: 4 that must pass (UDP into a short buffer on a port that
receives ahead, on a port the pool has no buffer for, on a ring and on epoll, with `AsStd` and
`InOrder`), and 2 mutations (a port's cut answered as a success, as before, on each port, breaks
`AsStd`).

`tla/ring/RingStarve.tla` checks stream reads and replies that share one shard's pool of IO
buffers on a ring (`submit_ops` and `op_done` in `src/io/source/read/ops.rs`, `read_direct` and
`reads_itself` in `src/io/source/read/direct.rs`, `write`, `write_direct` and `writes_itself` in
`src/io/source/write.rs`; a ring write goes direct at every size, `WRITE_RING` of
`src/io/source/direct.rs` being 0, and a reply of 16 KiB or more never takes a buffer, waiting for a
poll as a starved writer does, see `tla/ring/RingSend.tla`). Three connections over a pool of two buffers, two of whose peers never
send: with no receive group to draw from (none configured, or the group dry) a read takes a buffer
of the pool for a receive that waits in the kernel, and holds it while its peer stays idle. Before,
a reader or a writer that found the pool empty waited for a buffer to come back and armed nothing,
so a request that came was never read, or its reply never sent, while both buffers waited for
peers that never send. Now it asks for a poll that holds no buffer, and once the socket has bytes,
or room, it reads them into its own buffer or writes from its own. 8 configurations: 3 that must
pass (`Buffers`, every buffer free, held by a receive out, a request read ahead or a reply not sent
yet; and `Served`, every request sent is read and answered, with two idle peers and with none), 3
mutations (a starved reader that waits for a buffer to come back, a starved writer that does, and a
poll whose end wakes nobody break `Served`), and 2 witnesses (a reader finds the pool empty; a
starved side uses its own buffer). `tests/idle_peers.rs` fills the pool of a 512 KiB cap with
receives of idle peers and checks every other peer is answered.

`tla/ring/RingHandoff.tla` checks a worker's ring handed to a new runner while a request its old
runner submitted waits in the kernel (`ShardRing::adopt` and `bury` in `src/rt/shard/ring.rs`,
called by `run_shard` in `src/rt/workers.rs` before the new runner's first drive;
`RingPoller::adopt` in `src/rt/park/ring.rs` for the ring's wake; `RingMem::adopted` in
`src/io/source/ring.rs`; `setup_flags` in `src/syscore/linux/iouring/ring/mod.rs`). A watched
worker's ring is not single-issuer, so the kernel runs a request's completion as work queued to
the thread that submitted it, which a thread in a wait no signal ends never runs. The new runner
cancels each poll the old runner armed (a datagram's poll, a poll for room, the ring's wake read)
and each multishot receive (a stream's or a datagram's, into the ring's buffers), tells its side it
ended so the side arms another of its own, and keeps the old one as a zombie whose end only frees
it; a poll's zombie's late completions go nowhere, and a receive's zombie's bytes, which its old
thread may still take after the cancel, reach the side in order, since every take and its
completion are made under the ring's lock; a data operation and an accept are left as they are.
An entry still waiting to reach the kernel is left alone (the new runner submits it), and the
completions already posted are delivered before the zombies are made: both matter when one runner after another blocks at once, which one take cannot show, so
`tests/cadence.rs` checks them. 18 configurations: 8 that must pass (the old runner asleep
where a signal wakes it; in a wait no signal ends, for good and until it comes back; the same three
with a multishot receive armed; a data operation with the old runner asleep where a signal wakes
it; an accept with the old runner coming back; with `OneOut`, the side has one request out as
its own, `OwnEnds`, it takes only that request's ends and edges, `IoRescued`, the reader gets the datum, and `ZombieFreed`), 7 mutations (no
adopt, as before the fix, of a poll and of a multishot receive, a receive's zombie whose bytes go
nowhere, and a ring that runs a thread's completion work only at its next enter,
`IORING_SETUP_COOP_TASKRUN`, which the new runner asleep in its wait never reaches, each break
`IoRescued`; a zombie's completions handed to the side as its own break `OwnEnds`; an adopt that does not tell
the side breaks `OneOut`; an adopt of an accept breaks `IoRescued` even once the old runner is back,
since the cancelled accept stays its listener's first exclusive waiter until its thread ends it and
takes the connection's wake), and 3 witnesses (the old runner posting late; a data operation, and an
accept, waiting for an old runner that never comes back: what the adopt leaves).
`tests/handoff_uninterruptible.rs` holds the old runner in `clone(CLONE_VFORK)`, which waits
killable only, and checks a receive, a write waiting for room, a task spawned from another thread
and a timer go on meanwhile.

`lean/Nuclei/Files.lean` checks the ring's file slots (`src/syscore/linux/iouring/files.rs`,
`take_out` in `src/rt/shard/ring.rs`): every entry names its source's file by a slot of the
kernel's fixed-file table, or past a full table by a slot naming the source's own descriptor (the
ring makes no copy), and counts on that slot from its submission to its completion; a source that
goes takes its file out of the table at once. For every sequence of operations from a fresh table
it proves that a free slot is held by nobody, named by no entry and holds no file (`inv_run`, for
a table of any size, as the process's descriptor limit sizes it); that a slot a source takes has
no entry naming it, so an entry on its way never reaches the next source's file
(`taken_slot_is_unnamed`); that a free slot is never freed again (`no_double_free`); that a slot an
entry names is never free, so it stays reserved after its source went (`named_slot_is_not_free`);
and that a release takes the file out of the table whatever entries still name the slot
(`release_takes_the_file_out`); that a take-out the kernel refused keeps the slot held, so never
free, with its file in the table until a later release takes it out
(`refused_release_keeps_the_slot`), while releasing the slot anyway, as the code once did, leaves
a free slot holding the gone source's file (`ignoring_a_refusal_frees_a_slot_with_its_file`); and
it computes the worked example of a slot released with a read
out and handed out again only once the read completed (`example_reuse_waits`). The Rust tests in
`src/rt/shard/ring/tests.rs` run sources past a full table, a retire with a read out and a
shard that goes with one, each with a mutation of the code that makes one of them fail.

## A reader the pool has no buffer for

`starve` (`tla/starve/FdStarve.tla`) checks the rule of `tla/ring/RingStarve.tla` on a readiness
poller, epoll or kqueue (`serve`, `leaves_to_tasks`, `complete_fd`, `read_ahead`, `read`,
`look_again` and `unstarve` in `src/io/source/read.rs`, `reads_itself` and `read_direct` in
`src/io/source/read/direct.rs`). There no
receive waits in the kernel: a read too small to go straight into the task's buffer has the
driver read ahead into a buffer of the pool, and a task that peeks and then stops reading keeps
that buffer for as long as it waits. Two connections over a pool of one buffer, one of whose
tasks peeks and stops. Before, a reader that found the pool empty waited for a buffer to come
back, and none ever did. Now a starved reader reads, or peeks, straight from the socket into its
own buffer; one that finds the socket empty waits for the next edge, which wakes it to read
itself, and one that just found the pool empty while the socket may hold bytes no edge will
report again looks at once. A peek leaves the bytes in the socket, so it never marks the socket
drained. A TCP read on Linux goes straight into the task's buffer at every size (`inq_wanted`,
`read_direct`, `sys::read_inq`): it can fill its buffer exactly, so the kernel's count of what a
read leaves (`TCP_INQ`, which counts a pending end of stream as one) says whether the socket is
empty, and a count of none lets the next read wait for the edge. A Unix stream's read does the
same where the kernel counts for it (`SO_INQ`, Linux 6.17), whose count leaves a pending end out:
the hangup's edge, which marks the side unsure as it does for TCP's `drained`, has the next read
find the end. What the kernel last counted, less the reads since, is a floor on what the socket
holds (`Inq::Floor` and `ReadState::left`, kept by `read_direct` only when it covers more than
one read): a read it covers with more to spare asks for no count (a plain `read`, cheaper in the
kernel and in the task than the `recvmsg` and its control message), and the read that would take
the floor's last piece asks again, since more may have come after the count. A read that finds
the socket empty forgets the floor. The model's `Exact` runs it on a request of four pieces, one
read each, three sent first and the last after. Its `End` has each peer close after its request,
the hangup on the edge of its last part: the driver marks the side unsure as it serves that edge,
before the serve wakes the task (`on_event` passes `read_work::UNSURE`, which the deferred work
applies ahead of the serve), so neither a count that leaves the end out nor a TCP read shorter
than it asked for (`drained`) has the task wait for an edge the hangup already was. 17
configurations: 6 that must pass (`Buffers`, every buffer free or holding a request read ahead;
and `Read`, every task that reads gets its request, with a task that stops, with none, with exact
reads, and with the end after exact reads and after reads ahead), 8 mutations (a hangup that
does not mark the side unsure, and a mark applied only after the serve that woke the task, break
`Read`; a starved reader
that waits for a buffer to come back, an edge that starves the side and wakes nobody, a reader
that waits for the next edge after the pool turned it away, a peek taken as having emptied the
socket, an exact read taken as having emptied it whatever the kernel counts, and a floor that
covers the read taking its last piece, taken as having emptied the socket, break `Read`), and 3
witnesses (a reader finds the pool empty; a starved reader calls on the socket itself; a read the
floor covers asks for no count). The second test of
`tests/idle_peers.rs` fills a pool of a 64 KiB cap with bytes read ahead for tasks that peeked
and stopped, on every backend, and checks every other peer is answered. A pipe's write the pool
has no buffer for goes straight from the task's buffer too (`writes_bytes` in
`src/io/source/write.rs`), on epoll and kqueue as on a ring, as a socket's always does there; the
pipe test of `tests/idle_peers.rs` checks it on every backend.

## A thread's IO buffers with no shard

`bufcap` (`tla/bufcap/BufCap.tla`) checks what the IO buffers of a thread that runs no shard may
hold (`with_pool`, the `FALLBACK` pool, `serve_with_cap` and `Pool::hold_to` in
`src/buf/mod.rs`, called as a thread starts serving a runtime: `Pool::work` in
`src/rt/blocking.rs`, `runner` in `src/rt/workers.rs`, `enter` in `src/rt/runtime/enter.rs`). A
runtime's worker and the threads that serve it with no shard (its blocking pool's, one inside it
with `enter`, a worker whose shard was handed over) each take buffers from a pool of their own,
which counts every buffer it holds, in use, free, handed to another thread or on its way back, and
takes none past its cap. Such a thread holds its pool to the runtime's cap as it starts serving,
before its first job, as a worker's own pool is; before the fix the pool kept the 64 MiB default
whatever `io_buffer_cap` said. The cap is applied there and not in the pool's lazy start, which the
IO steps inline, so they cost what they did. 3 configurations: 1 that must pass (a worker and two
threads asking for three buffers each from pools of two, with `PerPool`, no pool holds more than
the runtime's cap, `Total`, `Counted`, and `AllGiven`, every buffer asked for is given in the end),
and 2 mutations (nothing holding the pool to the cap, the code before the fix, and a serve that
comes after the thread's first job, which frees only the idle buffers past the cap, break
`PerPool`: a thread that enters a runtime after IO of its own holds more than the cap, taking no
new memory, until it is back under it). The unit
tests of `src/buf/tests/fallback.rs` build a runtime with a small cap and look at the pool of a
blocking pool's thread and of a thread inside the runtime (both fail before the fix).

## A listener's stream of connections

`accept` (`tla/accept/AcceptStream.tla`) checks the stream `TcpListener::accept_multi` gives
(`TcpStreamGenerator::poll_next` in `src/net/tcp.rs`, `out_of_descriptors` and
`lost_before_accept` in `src/rt/counters.rs`), and the accept under it on a readiness poller
(`ReadState::accept_ahead` and `accept_checked` in `src/io/source/read.rs`), when the process runs
out of descriptors and when peers reset their connections in the backlog. Peers connect into the
backlog, some resetting theirs while it waits there; the rest of the process may take every free
descriptor for a while and gives them back in the end. A poll asks the listener for the next
connection: one there and a descriptor free, it is accepted and the stream's pause starts over at
its least; one its peer reset, the listener answers with that connection's error, which the side
skips, asking again at once; out of descriptors (EMFILE or ENFILE, on Windows WSAEMFILE,
WSAENOBUFS or ERROR_NO_SYSTEM_RESOURCES), the stream waits on a timer for
its pause, which then doubles up to its most, and asks again when the timer fires; any other error
ends the stream. On macOS an accept that fails for want of a descriptor closes the connection it
took off the backlog (`Drops`), so after one the side first copies the listener's descriptor and
closes the copy: none free, it answers EMFILE and takes nothing; one free, it accepts, though the
rest of the process may take the last descriptor in between. The side hands an error over once and
the connections queued before it first, so a retry asks the listener afresh. With `Ahead` the side
takes connections ahead of the stream's polls into a queue of two, as a ring's multishot accept does
for every connection that comes, and keeps the error it meets after them: running out of
descriptors ends the ring's accept with EMFILE, and the stream yields the queued connections, then
pauses, and its next poll asks for another accept. Time is the ticks left on the timer. 20
configurations: 9 that must pass (two and three connections across two outages,
with `NoBusyLoop`, at most one EMFILE between two ticks, `FirstWaitLeast`, the first pause after an
accept the least, `LostPerOutage`, no more connections closed than outages began,
`EndsOnlyForOther`, only the listener's own error ends the stream, and `AllServed`, every kept
connection accepted once descriptors are free again or closed by a failed accept; the same on
macOS, where a failed accept closes the connection it took; an outage followed by another error of
the listener, with `OtherEnds`, the stream ends, and `NothingAfterEnd`; and the same three with
connections reset in the backlog among the kept ones; a ring's multishot accept across an outage,
with `NoneLeftQueued`, the stream never ends with connections taken ahead still queued, and
`AllServed`; connections taken ahead and then the listener's other error, with `NoneLeftQueued`
and `OtherEnds`), 8 mutations (the stream that ended on
EMFILE, as it did before, breaks `AllServed`; a retry with no timer breaks `NoBusyLoop`; a pause
that does not start over after an accept breaks `FirstWaitLeast`; on macOS a retry with no check
for a free descriptor, as before, and a failed accept that does not mark the side for that check,
break `LostPerOutage`; a reset connection's error that ends the stream, as WSAECONNRESET did on
Windows, breaks `EndsOnlyForOther`; a skip that asks the listener nothing more until another
connection comes breaks `AllServed`; an error handed over before the connections taken ahead of
it breaks `NoneLeftQueued`), and 3 witnesses (a retry after a pause that accepts a
connection; a check that found a descriptor free and an accept that still closed a connection, the
race the check cannot close; a kept connection accepted after a skip).

`tla/accept/AcceptReset.tla` checks the side under those accepts when a peer resets its
connection, on every backend and through both ways of accepting: `accept` and `incoming`
(`ReadState::accept`, and `peer_gone` for a connection a multishot accept brought) and
`accept_multi` (`ReadState::accept_stream`, `TcpStreamGenerator::poll_next`). The peers reset a
connection in the backlog before any accept takes it, under the accept out that took it, or after
a multishot accept took it and before the task asks its peer; the listener may fail once with its
own error. A readiness side's loop (`accept_ahead`, run by the task's poll and by `serve` on an
edge) skips a reset connection's ECONNABORTED and accepts the next at once; a completion side
(`op_done` and `submit_ops` in `src/io/source/read/ops.rs`, the kernel's answers being `outcome` in
`src/io/source/port.rs` for `AcceptEx` and `RingMem::complete_rest` and `ShardRing::accepted` for
io_uring) keeps nothing of an accept, or a multishot accept's end, that met one, and wakes its
task, whose poll sends the next accept; a task that finds a multishot accept's connection gone
(ENOTCONN) takes the next one, the side accepting again when it holds none. Linux, and any kernel
the reset reaches after the accept, hands the connection over as it is. On Linux accept(2) may also
answer a connection's network error (EPROTO, ENETDOWN, ENOPROTOOPT, EHOSTDOWN, ENONET, EHOSTUNREACH,
EOPNOTSUPP, ENETUNREACH), which `lost_before_accept` skips as a reset connection's, and every
backend counts each connection it skips in the runtime's stats. 35 configurations: 15 that
must pass (each backend, readiness, completion and multishot, with each way of accepting, with two
reset connections and a kept one, with `AllKeptServed`, every kept connection served, and
`NoLostToCaller`, no task sees a reset connection's error nor a stream ends for one, and
`SkipsCounted`, every connection skipped is counted; again with the listener's own error, with
`ErrSurfaces`, it reaches the task; and with a network error in place of the reset, readiness,
completion and multishot), 16 mutations (a reset
connection's error kept for the task breaks `NoLostToCaller` in a readiness side's loop, in a
completed accept, as the soak's server met on Windows, in a plain accept's look at a multishot
accept's connection, and in a multishot accept's end; a skip that stalls, as a readiness loop
that stops unmarked, a completion or a multishot end that wakes nobody, and a look that sends no
accept, breaks `AllKeptServed`; the listener's own error skipped as a reset connection's breaks
`ErrSurfaces` on a readiness side, a completion side and a multishot accept's end; a classifier
that knows only a reset's errors, as before, hands a network error to the task, breaking
`NoLostToCaller` on each of the three; a skip left uncounted in a readiness side's loop or at a
completed accept breaks `SkipsCounted`), and 4
witnesses (a kept connection served after each kind of skip). The accept tests of
`src/net/tests/reset.rs` reset a connection in the backlog before a kept one on every backend,
with the accept waiting and not, through `accept`, `incoming` and `accept_multi`, and check every
byte of the kept one; `src/io/source/tests/lost_accept.rs` hands a completion side each system's
errors of both kinds.

## A stream's close

`shutdown` (`tla/shutdown/Shutdown.tla`) checks a stream's close (`WriteState::close` in
`src/io/source/write.rs`, which flushes and then calls `shutdown` of `src/io/sys/`; the
driver's writes of the write-behind are `WriteState::push_fd`). A task writes bytes, which wait in
the write-behind until the driver hands them to the kernel, one per call; then it closes the
writing half again and again. A close waits until the write-behind is out, then asks the kernel to
shut the writing half; the first shutdown puts the end of the stream on the wire. The kernel
answers a shutdown of a half shut already its own way: Linux says it went, macOS says ENOTCONN. 5
configurations: 2 that must pass (two bytes and three closes on Linux and on macOS, with
`AsTheKernel`, every close answers what the kernel answered to that shutdown, which is std's
answer; `FinLast`, the end of the stream follows every byte written before the close, in order;
`NoneLost`, no byte is refused by a half shut under it; and `Termination`), 2 mutations (a close
after the first that answers Ok from the side's own note that it shut, as the code did, breaks
`AsTheKernel` on macOS; a close that shuts before the write-behind is out breaks `FinLast`), and 1
witness (a second close on macOS answered ENOTCONN). The Rust test
`half_close::*::our_shutdown_delivers_every_byte_and_reads_go_on` in `tests/faults/half_close.rs`
compares a second close with std's on a real stream.

## A file sent in the kernel, and the stream's next write

`sendfile` (`tla/sendfile/SendFile.tla`) checks a `send_file` chunk the blocking pool sends with
`sendfile(2)` on the stream's own descriptor, outside its write side (`send_file_in_kernel` in
`src/net/send_file.rs`; `Source::send_outside`, `WriteState::lend_outside`,
`WriteState::end_outside`, `Left` and `Ended` in `src/io/source/write/outside.rs`; `push_lent` in
`src/io/source/write/lent.rs`, which writes no outside call's place). A task sends a chunk, and
may be dropped (a timeout) while the chunk's call is out; a writer then writes the handle's next
bytes; something else may make the side look at what it holds at any moment (a buffer back to the
pool). Before the job goes to the pool, the side holds the chunk's place, a lent write that is
out, so every write after it waits; the job records its end and the task that it went, one bit
each of one word, and whichever comes second has the side clear the place, which looks that the
call ended first. 10 configurations: 2 that must pass (`WireOrder`, the chunk reaches the stream
before a write made after the call returned or was dropped; and liveness, `FrameSent`, that write
goes out in the end, and `Termination`), 7 mutations (no place held, as before the fix; the place
cleared at the drop; a clear that does not look that the call ended, which a buffer's return then
makes while the chunk is out: each breaks `WireOrder`; and the four ways to leave the place held
for good, the job's end or the task's drop that comes second clearing nothing, a task that takes
the answer and records nothing, a job the pool drops unrun that records no end: each breaks
`FrameSent`), and 1 witness (the task dropped with its chunk still on its way). The Rust test
`a_write_after_a_dropped_send_file_goes_after_its_chunk` in `src/net/tests/send_file.rs` stalls
a chunk's call as on a page that is not cached, drops the call, writes, and checks the peer reads
the chunk, then the write.

## A stream's shut and abort

`close` (`tla/close/Close.tla`) checks a TCP stream's ends (`Handle::shut` and `Handle::abort` in
`src/net/close.rs`; `Source::poll_shutdown` and `WriteState::close`, which flushes and then calls
`sys::shutdown`; the handle's drop, `Handle::close_now` and `linger` in `src/io/handle.rs`;
`Source::close`). A task writes two bytes, which wait in the write-behind until the driver hands
them to the kernel, whose send queue holds one until the peer takes it; then it ends the stream
one of five ways: a shut of the writing half, of both halves or of the reading half, each
followed by the handle's drop, an abort, or a drop at once. A handle dropped with bytes behind
hands them to a linger task, which drains them for at most the runtime's linger time; the close is
performed by the driver. The peer reads, or never reads. A Unix stream (`Kind = "unix"`) has no
reset: its expired linger closes it plainly. 11 configurations: 2 that must pass (a
peer that reads, with every end; a peer that never reads, with an abort or a drop whose linger
runs out), with `FinMeansWhole`, a FIN reaches the peer only after every byte the task wrote;
`AbortResets`, an abort's stream ends with a reset; `AbortDoesNotDrain`, an abort never hands the
bytes behind to a linger; `Conserved`; and `Termination`; 5 mutations (a shut of the writing half
or of both that does not wait for the write-behind, an abort that closes without `SO_LINGER` 0,
and a linger whose time ran out that closes plainly, as the code did, each break
`FinMeansWhole`; an abort that drops the handle as a drop does breaks `AbortDoesNotDrain`); and 4
witnesses (an abort's reset reaches the peer; a linger runs out of time; a shut waits for bytes
behind; a Unix stream's expired linger closes plainly and its peer reads the end after a cut
stream, which `FinMeansWhole` fails: a Unix stream has no way to say it was cut, as
`Builder::write_behind_linger` says).

`ShutRead` (`tla/close/ShutRead.tla`) checks a shut of the reading half (`Handle::shut` with `Read`
or `Both`, then `Source::poll_drop_ahead` and `ReadState::drop_ahead` where the kernel drops its
receive queue; the ring's shutdown entry in `src/fs/ring.rs`): two bytes the peer sent are unread,
one read ahead, one in the kernel's queue; the task shuts the half and reads to the end while the
driver reads ahead. 7 configurations: 2 that must pass (Linux, which keeps its queue readable, and
a kernel that drops it), with `AsStd`, the reads after the shut answer exactly what std's reads
answer after its shutdown, and `Termination`; 3 mutations (keeping the read-ahead where the kernel
drops its queue, dropping it on Linux, and dropping it before the kernel's shutdown, which lets
the driver read the queued byte ahead in between: all break `AsStd`); and 2 witnesses (the drop
of the read-ahead drops a byte; on Windows a completion port's receive that took a byte before the
shutdown, its completion reaching the side after the drop, makes it read-ahead after the shut,
which `AsStd` fails: the code as it is, how the shut is to drop it being an open decision).

`AbortAcks` (`tla/close/AbortAcks.tla`) checks a TCP stream set to zero linger and dropped,
with bytes still behind or with none behind but bytes the kernel holds unacknowledged (the
handle's drop, `linger` and `wait_for_acks` in `src/io/handle.rs`, `Source::waits_for_acks`,
`sys::unacked`): a linger task takes the socket over, drains nuclei's write-behind into the
kernel, which sends it a segment at a time, and then closes with no linger, which drops what the
kernel has not sent and resets the connection. Where the wire keeps its order the reset comes
after the data, and the close comes at once after the drain; a drop with nothing behind closes at
once. On macOS's loopback the reset may overtake the data still on the wire: the reader takes it
for a stale one and answers with a challenge ACK that the writer's closed port never answers, and
the stream stays open for good. There, and only for a peer at a loopback address, the close waits
until the kernel holds no byte the peer has not acknowledged, for at most what is left of the
linger's time: a reader slow to take the bytes acknowledges only as it reads, so a cap of a few
milliseconds would let the reset overtake them. Every other platform and peer closes at once. 9 configurations: 5 that must pass (two bytes behind and one in the kernel,
closed at once elsewhere and after the capped wait on macOS's loopback, with
`DrainedBeforeClose`, the close comes only once the write-behind went into the kernel unless the
time ran out, `ResetOrBound`, the reader takes the reset unless a bound ran out, and `Closes`, the
socket closes in the end; a peer that never acknowledges, both ways, with `Closes`; none behind and
two in the kernel on macOS's loopback), 3 mutations (a wait with no bound but the
acknowledgements holds the close for good for a peer that never acknowledges, breaking `Closes`; the close as the drain
ends and a drop with nothing behind that closes at once, both on macOS's loopback, break
`ResetOrBound`), and 1 witness (the cap runs out with a byte on the wire and the reset is lost:
the bet the cap makes is that a loopback acknowledges within a few milliseconds).

The Rust tests `shut::*` in `tests/faults/shut.rs` hold a real stream to the same rules: the peer
reads every byte behind before the end, reads after a shut answer as std's, writes go on after a
shut of the reading half, and an abort and an expired linger reset the connection.

## A Unix connect to a full backlog

`connect` (`tla/connect/Connect.tla`) checks a Unix stream's connect to a listener whose backlog
is full (`connect` in `src/net/unix.rs`; `WriteState::connect`, which forgets a connect that
failed so the next poll makes another). Linux answers it `EAGAIN` and nothing tells the socket
when a place frees: the connect pauses on a timer and connects again on the same socket until the
listener takes it. Its caller may drop it at any await; the listener accepts the connection that
took its place, or never accepts. 7 configurations: 2 that must pass (a listener that accepts, with
`Termination`; one that never does), with `NoWouldBlock`, the caller never hears `EAGAIN`;
`OwnSocket`, the stream is the socket its caller set up; `OkMeansQueued`, a connect that answered
Ok has its socket in the backlog; and `FreedOnDrop`, a dropped connect holds no thread of the
blocking pool; 4 mutations (the old way, a blocking connect of a new socket on a pool thread,
breaks `FreedOnDrop`; `EAGAIN` handed to the caller breaks `NoWouldBlock`; a retry on a new
socket breaks `OwnSocket`; a side that keeps its note of a started connect answers Ok without a
connect and breaks `OkMeansQueued`); and 1 witness (a connect that met the full backlog connects
once a place frees). The Rust tests in `tests/net_unix_connect.rs` check the same on a real
listener: the connect waits, connects its own socket, and a dropped one leaves the pool's one
thread free and no connection behind.

## A TCP connect on every backend

`connect` (`tla/connect/TcpConnect.tla`) also checks a TCP connect on each backend
(`WriteState::connect` and `push_fd` in `src/io/source/write.rs`; the dial `submit_ops` sends and
its end in `op_done`, `src/io/source/write/ops.rs`; the ring's answers in `src/io/source/ring.rs`;
the port's `ConnectEx` in `src/io/source/port.rs`). The caller polls its connect and may drop it
between polls; the kernel decides the handshake once, connected or refused. On epoll and kqueue the
side calls connect(2) itself and waits for the write edge, then asks the socket its error; on a
ring it sends a connect operation, which waits in the kernel for the decision, and a move of the
source to another shard cancels it: the side keeps its dial and sends it again, which finds the
socket still connecting (EALREADY: it polls for the socket to be writable and asks its error),
connected (EISCONN) or refused; on a port `ConnectEx` ends with the decision. 9 configurations: 5
that must pass (each backend, and the ring with a move, with `OneResult`, the caller hears its own
socket's verdict, and `Termination`, a caller that keeps polling hears it; the ring with a move and
drops, with `OneResult`), 3 mutations (EALREADY taken as the connect's error breaks `OneResult`; an
end that wakes nobody, and a dial the cancel gave back that is not kept, break `Termination`), and 1
witness (a dial sent again finds the socket still connecting).

## The timer wheel

`lean/Nuclei/Wheel.lean` checks the arithmetic of each shard's timing wheel
(`src/time/wheel.rs`): six levels of 64 slots, one millisecond wide on level 0 and 64 times
wider on each level up. A timer goes to the lowest level whose window holds both the wheel's
time and the timer's deadline, in the slot the deadline falls in; when the wheel's time reaches
that slot, a level-0 timer fires and a higher one is placed again. For every wheel time and
every deadline the file proves: the slot is after the wheel's own on its level (the wheel has
not passed it); the deadline lies inside the slot, so the slot comes no later than the
deadline; on level 0 the slot is the deadline itself, so a timer fires exactly on time; placing
a timer again from its slot's start puts it on a lower level, so it always reaches level 0; and
a deadline in the next top window goes to a slot the code reads as the next window's, which
starts no later than the deadline. It computes a worked example: the wheel at 1000 and a timer
due at 70000 go through level 2, slot 17 (from 69632), level 1, slot 5 (from 69952), and fire
at 70000. A timer's key carries its entry's generation, which each release of the entry moves on
by one modulo 2^64: the file proves a key stays stale for fewer than 2^64 releases of its entry,
and that the bound is exact. Every theorem rests on `propext` and `Quot.sound` only.

The code finds a timer's level with one exclusive-or and a count of leading zeros; the Lean
file states the level by its definition, and a property test checks the two agree. The slot
lists, the bitmaps and the slab of entries are checked by unit tests and by a property test
that runs random arms, cancels, resets and advances against a model keeping every deadline: a
timer fires in the advance that first reaches its deadline, never earlier, never later, once.
The wheel has no unsafe code and runs on one thread, so it has no TLA+ model and no loom model.

## A ring source's attach from another thread

`attach` (`tla/attach/Attach.tla`) checks the attach of a source to a ring performed off the
ring's thread, racing a close or an evict (`src/io/source/requests.rs`,
`src/io/source/ring.rs`). The performing thread marks the registration under way and posts the
ring a lease on the handle's object, which keeps the descriptor open and its number the
handle's until the ring's thread is done with the attach (no copy of it is made); the ring's
thread puts the file into its table and hands the slot back as a request, which whoever performs
it (both sides held) keeps if the attach is still wanted, or lets go. After the evict the source
may attach to another shard under a token of the same number (every shard numbers its own), so
the ring's look and the install's taking check the registration's shard with its token. 16
configurations: 5 that must pass (a close, an evict, both, liveness, and an evict followed by an
attach to another shard), 7 mutations (2 that leak the file into the table of a closed source,
`NoLeak`; a look and a taking by the token alone, which hand the source registered with the other
shard a slot of this ring's table, `NoForeignSlot`; an attach with no lease, closed between the
ring's look and its install, which puts a closed number's file into the table,
`NoClosedInstall`; an `attach_now` that does not refuse a shard that stopped, which leaves the
source registered with a shard that evicted it, `NoLeak`; one that does not refuse a handle that
closed, `NoClosedInstall`; an evict of a registered source that posts no detach, whose slot stays
in the table, `TableFollows`), and 4 witnesses.

`tla/attach/Route.tla`, in the same family, checks a read of a ring source from a thread that
runs no shard, or another shard, while the source's registration finishes (`Source::with_io` with `Source::via`
and `Source::submit_if_registered`, `ensure_registered`, `ops_registered`, the side's
`submit_wanted`). `with_io` reads the route before the side is
taken: NotYet while the registration is under way, which issues nothing, Elsewhere once it is in
place, which kicks the ring's thread. The registration is done with the sides held on the ring's
thread, where `ops_registered` submits for a waiter it finds, or by the side's holder as it lets
go. After its step, a read whose route was NotYet looks once more and, finding the source
registered, asks the side to submit through the same path (the fix of commit 4bc2518): without
it a registration that lands between the route and the step finds no waiter, the step leaves one
and asks with NotYet, and nothing ever submits. The route's fast check comes first: the
registration's `here`, published last as the source is registered with its ring and cleared
first as the registration goes (`attach_ring`, `take_installs`, `detach`, `evict_now`), names the
shard whose thread reaches the source Here, and only a thread of that shard takes the Here route
from it; the model reads it from a thread that runs no shard and from another ring shard's
thread. 10 configurations: 6 that must pass (the read during the registration and after it, from
no shard and from another shard, each with `OneSubmit`, one submit for the waiter, and no
deadlock, and with `Served`, a waiter's operation is submitted in the end, and `Termination`,
the other shard's with `OnlyHomeIssues`, no operation issued on a ring not the home), 3
mutations (no look after the step breaks `Served`; a fast check that drops its compare with the
thread's own shard issues on the other shard's ring and breaks `OnlyHomeIssues`; a side that
wants an operation though one went in for its waiter breaks `OneSubmit`), and 1 witness (the
late look asks for the submit).

`tla/attach/Merged.tla`, in the same family, checks requests that wait for the sides together
and are performed in one go (`perform`, `attach_now`, `is_refused_for_now` in
`src/io/source/requests.rs`; `Source::register` and `revive` in `src/io/source.rs`;
`Shard::register_source` and `apply_io_ops` in `src/rt/shard.rs`). A task's poll registers a
source and asks the attach, at once on its own shard or by posting it to a shard from a thread
that runs none; its future is dropped, and `get_mut` asks the retire. A holder of the read side
performs every request pending as it lets go, the retire first, so an attach it performs with
the retire finds no descriptor; a posted attach the shard makes after the retire finds none
either. Such a refusal fails nothing, as one for a shard that stopped: the registration is back
to none, and the first read after `get_mut`, on the same descriptor, registers the source again
and reads. 8 configurations: 4 that must pass (an attach left to the holder, and one posted,
each with `NoSpuriousError`, that read answers no error, and with `Termination`), 2 mutations (a
holder's refusal that fails the sides, and a shard that takes its own refusal for a registration's
failure, each break `NoSpuriousError`), and 2 witnesses (the retire and the attach performed
together; a posted attach refused after the retire).

## A shard that goes

`going` (`tla/going/Going.tla`) checks how a shard that goes waits for the evictions of its
sources (`src/rt/shard/going.rs`, `Source::detach` and `registration_gone` in
`src/io/source.rs`, `evict_now` in `src/io/source/requests.rs`) before it looks at what its ring
has out and at what its mailbox got. The shard evicts a source with a receive out on its ring,
at once or, while another thread holds a side, by that holder as it lets go, and waits until the
source is no longer registered with it; then its mailbox, where the eviction left its detach,
ends the receive and takes the source's file out of the ring (with the lease that keeps the
handle's object open). A holder ends the registration in steps: the state, then the detach to
the shard's mailbox, then the token and the shard, so the wait sees the end only once the
detach is there; a thread's own shard that left runs again only at its next `block_on`, and a
detach that came after its look would keep the file and the handle open. A task on another
shard registers the source as soon as the eviction is done, under a token of the same number,
and its receive goes out once the old one has ended. The wait checks the registration's shard
with its token, and every end of a registration (a failed ring attach too) clears the shard.
10 configurations: 4 that must pass (the shard's own eviction, a holder's, a registration that
was a failed attach, and that with a holder and the other shard), with nothing left out on the
ring and no file or detach left to the shard once it has gone, and everything ending; 4
mutations (a wait by the token alone, which waits for the other shard's registration while that
one's receive waits for this shard's cancel, `AllEnd`; a failed attach that keeps its shard,
`AllEnd`; no wait, which lands the holder's cancel after the shard has gone, `NoStrandedOp`; a
holder that clears the token and the shard with the state, before its detach, which the shard
then misses, `NoStrandedDetach`); and 2 witnesses (the other shard's registration under the
same number while the shard waits; a holder's eviction).

`Pending` (`tla/going/Pending.tla`) checks a thread's own shard that leaves while the attach of a
source it registered is still a request another thread holds (`Shard::leave` and
`wait_for_evictions` in `src/rt/shard/going.rs`, `attach_now`, `attach_asked_of`, `evict_now`
and `abandon_ring_attach` in `src/io/source/requests.rs`, `attach_ring` and `ring_attach_failed`
in `src/io/source/ring.rs`, `Tokens::drain_tokens` in `src/rt/sources.rs`). The holder performs the attach and then the eviction as it lets go: on a ring,
off the shard's thread, the attach posts the file's install with a lease that keeps the handle's
object open, and the eviction abandons it with a release of the slot; elsewhere the holder
registers the source itself; an attach that finds the handle closed posts a release. The shard
empties its table, waits while the attach is still asked of it and while the source is registered
with it under its token, looking in that order, applies its mailbox and leaves; its next
`block_on` registers another source in the slot and applies the mailbox again. A ring's attach
names its shard and token before it takes the ask, and every end clears them after its posts; a
drain lets the table's generations go on. The shard's wait yields, then sleeps a little longer
each look, and gives up at a deadline (a second), saying so, which the model takes to pass only
for a holder that never lets go (one that does lets go a driver call later). 10 configurations: 5
that must pass (a ring and a readiness poller, each with an attach that works and one that fails,
with `NoForeignRelease`, no release removes the next registration, `NoLeaseLeft`, no install's
lease waits in the mailbox while the shard is away, and `AllEnd`; and a ring whose holder stops for
good while it holds its side, where the shard's wait still ends, `WaitEnds`); 4 mutations (no wait
for the attach still asked, and an attach that takes the ask before it names its shard, which leave
the lease behind, `NoLeaseLeft`; a drain that starts the generations over, which lets a late
release remove the next registration, `NoForeignRelease`; a wait with no deadline, as before the
fix, which a holder stopped for good keeps spinning, `WaitEnds`); and 1 witness (a failed attach's release that reaches the shard only at its
next `block_on`).

`Behind` (`tla/going/Behind.tla`) checks the bytes a source's writes took into its write-behind
when the shard that drove them goes (`Shard::leave`, its `let_go_of_sources`, and `drain_unsent`
in `src/rt/shard/going.rs`, `Source::poll_drain`, `WriteState::submit_ops` and `op_done`,
`attach_port` and `waits_for_ops`): no task of the handle's may poll that side again, so the
shard hands a source that still holds bytes to a drain task on a worker. The task looks each
time it is woken: with nothing left it ends; registered nowhere with nothing out, it registers
the source with its worker, whose driver writes the bytes out; with an operation still out (a
port's TCP send, which the eviction never cancels, or a ring's send it cancels, which may come
back undone) it waits for that operation's end, which wakes it. The drain runs for at most a
dropped handle's linger (`drain` with `linger::time`), and gives the rest up when that time runs
out, which is the only end a peer that never reads leaves it. 10 configurations: 4 that must
pass (a readiness poller with every byte behind, a port with a send out, a ring with a send
cancelled, with `Conserved`, no byte lost or sent twice, `AllSent`, every byte reaches the
kernel, and `DrainEnds`; a port whose peer never reads, with `DrainEnds`); 4 mutations (no drain
task, as before, which left the peer waiting for good, `AllSent`; a drain task that does not
register the source, `AllSent`; an operation's end that wakes nobody, `AllSent`; a drain with no
time limit waits for a peer that never reads for good, `DrainEnds`); and 2 witnesses (the drain
task moves the source to the worker; the drain's time runs out with bytes held). `Going`'s wait
for the eviction is an `await`: the code spins on `yield_now` with no bound until a holder of a
side lets go, which the model assumes.

`Linger` (`tla/going/Linger.tla`) checks what a dropped handle leaves when its runtime drops
(`src/rt/linger.rs`, `Runtime::drop` and `finish_lingering` in `src/rt/runtime.rs`,
`Sched::drop_future` in `src/rt/sched.rs`, `Shared::settled` and `drop_stopped` in `src/rt/shard.rs`, the file
write's count in `src/fs/call.rs`, the handle's drop, a gone shard's sources): a worker's task
holds a handle whose write-behind holds bytes, and whose file has one write out. A handle dropped
while the runtime runs hands its linger to a worker; once the runtime's drop began, to the
runtime's list. The drop stops the worker, whose shard drops its tasks: the handle's (its linger
to the list), unless that task waits on the write, which then drops it where it ends (a ring's
keeper, the blocking pool): its wake lands in the stopped shard's inbox, and the thread that drains
it (the write's own, or another that held the drain) drops the task inside its runtime still. A
linger's own task not done yet hands what it left back (`Guarded`): at once if the stop wakes it,
or, held by the write, once the write ends. The write counts itself on the worker's shard until
its end's wake went. The drop runs the list on its own thread until no linger it counts is left,
no write is counted on a worker and no worker's stopped inbox is still to be drained, then
returns; one handed after runs on a thread of its own, with a runtime of its own. A background
shutdown waits for nothing, and its lingers all run on threads of their own. A shard whose thread
is blocked in a task's poll after the shard was handed on drops what its inbox holds only once
that poll returns, which the drop does not wait for. The drop's run has a bound of its own (the
runtime's linger time): once it runs out, a linger the run was still running goes on on a thread
of its own (`RunAll`'s drop). The process default runtime is never dropped: the process exits
instead, which kills its workers and their lingers, so a file's linger is counted from its hand
to its end wherever it runs (`Tracked`), and the exit (an `atexit` hook, `wait_at_exit`) waits
until none is left, or its own bound ran out, which it says. A file dropped on a thread that is
neither a worker nor one of the blocking pool's delivers its write-behind before its drop returns
(`deliver_file`); one dropped on the pool's thread that ended its write hands its linger, as on a
worker, since its writes would wait for the pool. A linger whose write fails or whose time runs
out gives the rest up and says so, at warn and in `stats`. 31 configurations: 10 that must pass
(`DropWaits`, the drop returns only once every byte reached the peer, `NoDefault`, no runtime is
started for a linger, and `TypeOK`; liveness, `AllSent` and `Termination`; a background
shutdown, with `NoDefault`, `AllSent` and `Termination`; and a drop whose bound runs out, with the
same; at the exit, `ExitDelivers`, the process exits with every byte delivered or said lost, and
liveness; a drop off a worker, with `OffWorkerDelivers`, the drop returns once every byte went,
and liveness; a linger that may give up, with `GiveUpSaid`, and liveness), 14 mutations (an exit
that waits for no linger breaks `ExitDelivers`; a drop off a worker that hands its linger to a
worker and returns breaks `OffWorkerDelivers`; a linger that gives up without a word breaks
`GiveUpSaid`; a drop whose bound drops the linger it was running, as `RunAll` did, breaks
`AllSent`; a drop that does not run its list; one that runs only what its list
holds as it looks (the fix's first form, which left a file's last writes unlanded); a linger's
task lost as its worker stops; a linger handed to the stopping shard of its thread, which never
runs it; the held task dropped outside its runtime, its linger to a thread of its own; a write
counted out before its wake went; a drop that does not wait for its workers' writes; one that
does not wait for a stopped inbox to be drained; and a handle dropped on the pool's thread that
delivers its bytes there, whose writes wait for that same thread until its time runs out: all
break `DropWaits`; a linger handed to the
process default runtime, which starts for it, breaks `NoDefault`), and 7 witnesses (the exit
waiting for a linger still out as main returned, which then delivers; a linger's
task handed back as its worker stops; one held by the write and handed back later; the drop
running a linger of its list; the task with the handle held by the write as its worker stops;
another thread draining its wake after the write counted itself out; the drop's bound running
out before every byte went).

`Unworked` (`tla/going/Unworked.tla`) checks a linger handed to a runtime with no worker taking
tasks (none built, or every one stopping): `spawn_linger` in `src/rt/runtime.rs`, `route_linger`,
`OnThread`, `alone` and `linger_thread` in `src/rt/linger.rs`. Such a linger went to the handing
thread's own shard, which runs only at that thread's next `block_on`, or, the thread having none,
to the runtime's list, which only a drop runs: with neither coming, the bytes never reached the
peer and the handle's socket stayed open. It goes to the linger thread, one for the process,
still counted by its runtime until it ends, so a drop that comes waits for it. 6 configurations:
2 that must pass (`AllSent` with a runtime never dropped and the handing thread never running its
shard again; the same with a drop, and `DropWaits` for a linger handed before the drop began), 3
mutations (the own shard and the list, each breaking `AllSent`; the linger thread's linger left
uncounted, breaking `DropWaits`), and a witness (a drop that waited for such a linger).

`LingerList` (`tla/going/LingerList.tla`) checks the list of lingers a runtime's drop runs and its
end (`Lingering::push`, `Lingering::end` and `RunAll::poll` in `src/rt/linger.rs`;
`finish_lingering` in `src/rt/runtime.rs`), which `Linger.tla` takes as one step. A thread that
hands a linger after the drop began pushes it, wakes the drop's run, fences, and looks whether the
run is over, taking the list to run alone if it is; the end says the run is over, fences, and
takes what the list still holds. The run registers its waker before it looks at the list and the
count. 5 configurations: 1 that must pass (no linger left in the list once both are done,
`NoneLeft`; the run never asleep with a linger in the list and no wake on its way, `NoLostWake`),
3 mutations (the pusher's look at the end, or the end's look at the list, answered before its own
store reaches memory, as a store buffer allows without the fence: each leaves the linger in the
list for good, breaking `NoneLeft`; the waker registered after the looks, so a push between them
wakes nobody and the run sleeps to its bound, breaking `NoLostWake`), and a witness (a linger that
runs alone after the run is over).

`Locals` (`tla/going/Locals.tla`) checks a worker's shard that goes for good holding
`shard_local!` values whose drops panic, with a file operation out on its ring (`Shard::go` and
`drop_locals` in `src/rt/shard/going.rs`). The ring settles first: on a ring only the shard reaps,
the shard waits for the operation (past a bounded wait it keeps its memory for good); on a ring
another thread can reap, it cancels it and, at the end, hands the ring and what is still out to a
keeper, which frees the buffer once the kernel is done. Only then do the values go, each in a
catch of its own, so a panic is logged, the next value still goes, and the shard's going reaches
its end. 8 configurations: 3 that must pass (both values panicking, on each kind of ring, and none
panicking), with the kernel never writing into a freed buffer, no abort, the going reaching its
end, every value dropped and every panic logged, and the values dropped only once the ring is
settled; 5 mutations (no catch, which leaves the tasks undropped, `GoesToTheEnd`, and on a
reapable ring drops the ring with the operation out, `NoWriteIntoFreed`; one catch around both
values, whose second panic comes during the first one's unwind, `NoAbort`; the values first, as
before, `ValuesAfterSettle`; and the code before this fix, the values first with no catch, whose
panic drops the ring before it settles, `NoWriteIntoFreed`).

## A ring kept past its shard

`keeper` (`tla/keeper/`) checks what happens to a shard's ring after the shard went.

`Kept` (`tla/keeper/Kept.tla`) checks the keeper's mailbox (`Shard::go` and `keep_ring` in
`src/rt/shard/going.rs`, `hand_off`, `Kept::keep` and `apply_mailbox` in
`src/rt/shard/ring/keeper.rs`, `Shared::post_io`, `close_io` and `IoOp::gone` in `src/rt/shard.rs`,
`ParkState` in `src/rt/handshake.rs`, and the wake's read of the ring's eventfd in
`src/rt/park/ring.rs`). A shard goes with one operation in the kernel; it applies its mailbox once
and hands its ring to a keeper, which applies the ring's completions and the mailbox until nothing
is out, then lets go of the ring and closes the mailbox. Another thread posts a registration it
claimed, or a ring source's detach whose cancel is what ends the operation out: it pushes, looks
whether the mailbox closed (then it lets go of the post itself), and wakes the shard only if the
park handshake's flag is up. The keeper says it sleeps and looks once more before each wait. The
wake writes the ring's eventfd, whose read stays armed in a ring the kernel may keep past its
poller, and a waker that saw the flag up, or a thread that kept the notifier, may write it after the
keeper let go. 10 configurations: 2 that must pass (a registration and a detach posted at any
moment, each with a stray waker), with `NoWriteAfterFree`, the wake's read never writes freed
memory, `NoStuckRegistration`, no registration is left claimed, `NoStranded`, nothing is left in
the mailbox, and `Ends`; 6 mutations (a keeper that drops a registration, as before, and a poster
that never looks whether the mailbox closed break `NoStuckRegistration`; a keeper that never says
it sleeps, as before, and one that does not look after it says so break `Ends`; the read's memory
freed with the poller, as before, breaks `NoWriteAfterFree`, through the handshake's late waker and
through a stray one); and 2 witnesses (a post wakes the keeper while the operation is out; the
wake's read completes after the poller went).

`Forgot` (`tla/keeper/Forgot.tla`) checks an operation a going shard gives up on, on a ring no
keeper can take (`ShardRing::shut_down`, `settle`, `settle_files` and `forget_stuck` in
`src/rt/shard/ring/keeper.rs`, `Source::op_done` in `src/io/source/ops.rs`, `FileOp::forsake` in
`src/fs/ring.rs`, `Source::retire`). The shard cancels the operation and waits a bounded time; the
kernel may end it in time, late, or never. A source's operation still out when the short wait
ends is given up on; a file's call, which no peer can hold up and which ignores the cancel but
ends in its own time, is waited for until the runtime's linger time ran out. One given up on ends
with an error and counts out, its memory kept for good, and the give-up is said at warn and
counted (`Stats::operations_given_up`); a zero-copy send that waits only for its notification
ended for its side already, and only keeps its buffer. A task waits for its end, and another
thread retires its source. 12 configurations: 5 that must pass (an operation that ignores the
cancel, one the kernel ends in time or late, a held send, a file's call that outlasts the short
wait but ends within the linger time, and one a device holds past it), with `NoScribble`, the
kernel never writes the operation's memory after it was freed, `EndsOnce`, an operation ends once
and its count never goes below zero, `FileNotGivenUp`, a file's call that ends within the linger
time is never given up on, `GivenUpSaid`, every give-up said and counted, and `Ends`, the task and
the retire both end; 5 mutations (an operation forgotten with no end, as before, breaks `Ends`;
one whose end lets go of its memory breaks `NoScribble`; a held send that ends again breaks
`EndsOnce`; a file's call given up on after the short wait, as before, breaks `FileNotGivenUp`;
a give-up neither said nor counted, as before, breaks `GivenUpSaid`); and 2 witnesses (an
operation that ended while the kernel still holds it; a slow one that completes after the shard
gave up on it).

`src/rt/shard/ring/tests_zc.rs` checks that a registration posted to a kept ring is let go of at
once, `src/rt/park/ring.rs` that a wake after the poller went writes no freed memory, and
`src/rt/shard/ring/tests.rs` that a read and a file's call given up on end with an error and let a
retire return.

## A blocking job of a Windows handle

`job` (`tla/job/Job.tla`) checks the cancel of a pool thread's call on a Windows handle opened
for synchronous IO (`src/io/source/port.rs`, `Job`): `CancelSynchronousIo` ends whatever call
the thread is in, so a cancel must never land after the job's call, in a later call of the
same thread, and must never be lost. 8 configurations: 2 that must pass, 3 mutations (no
CANCELLING flag lets a cancel stray into a later call; no retry deadlocks; no OUT flag breaks
termination), and 3 witnesses.

## A stopped shard's completion port

`port` (`tla/port/PortKeep.tla`) checks how a Windows shard that stops running hands its
completion port to a keeper, and how a source moves off that port while operations are still
out (`src/rt/shard/port.rs`, `src/rt/park/iocp.rs`, `src/io/source/port.rs`). The shard
waits for every eviction a side's holder performs, delivers what the port has ready, and
hands the rest to a keeper job, which drains the port until nothing is out or the shard runs
again; the shard calls off a keeper that has not started, and stops and waits for one that
keeps, so one thread at most drains the port. A source's registration on another port waits
while its handle has operations out (Windows cannot move it then) and is made again as the
last one ends: the registration raises a flag and looks at the count again, the last
completion lowers the count and looks at the flag. A shard that stops its keeper submits what it
retired to kovan before it parks until the keeper is done. 14 configurations: 3 that must pass
(one drainer, no failed registration and the parked shard holding nothing back,
`SleepsHoldingNothing`; every packet delivered and the source registered, whether the shard runs
again or not), 7 mutations (the shard parking holding its batch, `no_flush`, breaks
`SleepsHoldingNothing`; no keeper and no wait for the evictions
strand packets, `AllDelivered`; no wait for the keeper and a keeper that ignores being called
off break `OneDrainer`; no look at the count after the flag breaks `Registers`; a bind failure
that fails the registration breaks `NoFailure`), and 4 witnesses. With `Duplex` the operation out is a TCP
send into a full socket whose peer reads only after it got what it waits for from us, and the send is
never cancelled (`may_cancel`). A registration that finds the handle unable to move keeps the source
on its old port, registered with its new shard: its reads go to the old port, whose keeper drains it
while a source waits to move (`Port::keep`, `hand_off_port`), and the move is made once none of its
operations is out (`waits_for_ops`'s flag has it made again). The task reads twice. 5 more
configurations: 2 that must pass (the old shard gone, and able to run again, with `ReadServed`,
every read served, `Registers` and `AllDelivered`, and `OneDrainer`), and 3 mutations (the
registration that waits unregistered for the send, as it did, breaks `ReadServed`: both ends waited
for good; a keeper that leaves once none is out though a source waits to move breaks `ReadServed`,
the read made after the send ended never delivered; a move never made again breaks `Registers`). A
registration with the shard whose port the handle is bound to already (its thread's next
`block_on`) moves nothing and binds nothing; a bind there all the same fails with the send out and
waits for good (`MK_no_here`, `ReadServed` broken).

`tla/port/PortFile.tla` checks a Windows disk file's reads and writes, made by threads of the
blocking pool (`read_at`, `write_all_at`, `at` and `finished` in `src/io/sys/windows.rs`), on a
handle opened for overlapped IO (as a database opens its log, with `FILE_FLAG_NO_BUFFERING` and
`FILE_FLAG_WRITE_THROUGH`) or for synchronous IO. A cursor write and a positional write run at once;
each names an `OVERLAPPED` in its own frame, and on an overlapped handle may come back pending. The
call then waits on its own event (the calling thread's, its low bit set so no completion goes to a
port) for its own end, and answers what the kernel said of it. 5 configurations: 2 that must pass
(both kinds of handle, with `NoDeadWrite`, the kernel never writes into a frame its call left,
`OwnResult` and `Returns`), 2 mutations (a pending call that answers ERROR_IO_PENDING as its error
and returns, as it did, and one that waits on the handle's own signal, which the other call's end
sets, break `NoDeadWrite`), and a witness (a call that waits for its own end).

`tla/port/PortLook.tla` checks a read on a port whose pool has no buffer for it, made by the task
straight from the socket once a zero-byte look said bytes came (`read_starved`, `receive_starved`
and `taken_by_another` in `src/io/source/read.rs`), when a call outside the side (std's own read
through `get_ref`, another handle on the socket) takes the bytes first. On a socket nuclei makes
non-blocking the task's read then finds none (`WSAEWOULDBLOCK`), marks the side unreadable, sends
another look and waits for it; before, it would have blocked the shard's thread. 4 configurations: 1
that must pass (`NoSpuriousError`, no read answers an error for bytes another call took, and
`Served`), 2 mutations (the WouldBlock answered as an error breaks `NoSpuriousError`; a wait with no
look sent breaks `Served`), and a witness (the announced bytes taken, the next read).

## Idle peers on a completion port

`tla/port/PortStarve.tla` checks stream reads and replies that share one shard's pool of IO
buffers on a completion port, over TCP, over UDP and over pipes (`submit_ops`, `submit_wanted`
and `op_done` in `src/io/source/read/ops.rs`; the zero-byte receive, its look on a datagram
socket and the room read in `start`, `stream_memory` and `outcome` of `src/io/source/port.rs`;
`read_starved` and `receive_starved` in `src/io/source/read.rs`; `write_room` and `send` in
`src/io/source/write.rs` and the room send's end in `src/io/source/write/ops.rs`; and `buffer`
and `unstarve` of each side). Three connections over a pool of two buffers, each task reading a
request, writing a reply and asking for a next request its peer never sends; some peers never
send at all, and some tasks peek at their request and never read it, so its buffer stays read
ahead. Receives of idle peers and bytes no task reads may hold every buffer. Before, a reader or
a writer the pool had no buffer for waited for one to come back, which none did, and a request
that came was never read or answered (`tests/idle_peers.rs` on Windows: 256 receives of idle
peers held the whole 1 MiB cap, and the reads of the peers that sent never went out). Now a
socket's read the pool has no buffer for sends a zero-byte receive, which holds none; on UDP it
looks (`MSG_PEEK`), since a datagram received into no room is cut to nothing and the rest lost
(WSARecvFrom's remarks), as libuv's zero reads of UDP do (`src/win/udp.c`). Its end sends a
receive into a buffer at once, which ends at once since the bytes are there, or, with the pool
still empty, wakes the task, which reads the bytes, or receives the datagram, straight from the
socket into its own buffer (the zero-byte receive said they are there, so the call on the
blocking socket never waits). A pipe's read the pool has no buffer for reads into its slot's own
room, a few hundred bytes, and its task takes them from there. A writer the pool has no buffer
for sends from its slot's room, or a datagram straight from its own buffer, with nothing of the
socket's in the kernel ahead of it. A read or a write the pool has a buffer for is as before. 27
configurations: 12 that must pass (`Buffers`, every buffer free, held by a receive out, a request
read ahead or a reply not sent yet, and `NeverBlocks`, no reader's own call meets an empty
socket; and `Served`, every request sent is read and answered but those of tasks that stopped;
over TCP with two idle peers, with none and with two tasks that stopped, and over UDP and pipes
with idle peers and with stopped tasks), 11 mutations (a zero-byte receive whose end sends
nothing and wakes nobody, a buffer that comes back and wakes no starved side, a starved reader
that waits for a buffer, as before, with idle peers and with stopped tasks, a starved writer that
does, on TCP and on pipes, a zero-byte receive that ends with the pool empty and wakes nobody,
and a pipe's read that waits for a buffer, as before, break `Served`; a receive that leaves its
side marked readable, a starved reader that calls while its zero-byte receive is out, and a
datagram socket's zero-byte receive that does not look break `NeverBlocks`), and 4 witnesses (a
side finds the pool empty; a read waits in a zero-byte receive; a starved side uses its own
memory; a pipe's read waits in its slot's room).

## Signals

`signal` (`tla/signal/Signal.tla`) checks how a unix signal's deliveries reach a listener
(`src/signal/unix.rs`, `src/signal/mod.rs`). The handler raises the signal's count, then
writes to the process's wake descriptor; each shard's pump drains the descriptor, then
dispatches: it loads the count, swaps it into the count the last dispatch woke for, and wakes
the listeners if it moved. A listener takes an item when the count moved since it last looked,
else registers its waker and looks again before it sleeps. 7 configurations: 2 that must pass
(never an item more than the deliveries; every delivery seen), 3 mutations that lose a
delivery (`SeesAll`: the handler writing before it counts, a pump looking before it drains, a
listener sleeping without its second look), and 2 witnesses (deliveries coalesced into one
item, a pump's wake).

`SignalPump.tla` checks the pumps as they start and go (`ensure_pump`, `pump`, `Pumping`). A
listener that waits registers its waker, then raises its place's flag (the shard's, or the one
of the pump on a worker) and starts a pump if it was down, then looks once more. A pump's task
may be dropped without ending, with the shard that runs it: its drop lowers the flag, then wakes
every listener, so each polls again and starts a pump where none serves it. 6 configurations: 2
that must pass (one pump at most at a time; every delivery seen, a pump dropped or not), 3
mutations that break `SeesAll` (a drop that leaves the flag raised, as the thread's flag was; a
drop that wakes nobody; a drop that wakes before it lowers the flag), and 1 witness (a pump
started again after a drop).

## Child processes

`process` (`tla/process/ExitWatch.tla`, `tla/process/KillReap.tla`) checks how a child's exit
is watched and reaped (`src/process/exit.rs`, `src/rt/shard/children.rs`,
`src/rt/shard/ring/exits.rs`). `ExitWatch`: one shard at a time watches a child; a ring's
watch is a `WAITID` that reaps the child itself, so a second watch would find ECHILD. A shard
that stops running cancels its watch and lets the child go only at that watch's completion; a
waiter registers its waker, has its shard watch the child unless one does (a `try_wait` before
may have, with no waker), and looks again before it sleeps; a dropped `Child`'s child is
watched elsewhere. A `try_wait` peeks: it stores the status of a child that exited, unreaped,
so only the watcher's own outcome ends the need for a watch. The `Child` goes in steps (it says
it is gone, claims the watch if none is held, lets go of its reference); a shard that lets the
child go clears its watch, then looks whether the `Child` went and claims the watch if so.
`KillReap`: a kill by pid and a reap by pid exclude each other through the child's state, so no
signal goes by pid after the reap. 15 configurations: 4 that must pass, 6 mutations (letting go
at the cancel breaks `OneWatch`; no second look, an unwatched orphan, an orphan read off the
count of the exit's holders before the watch is cleared, and a peeked status counted as the
watcher's own break `Settles`; a killer that only looks breaks `NoKillAfterReap`), and 5
witnesses (the last a waiter that takes a peeked status).

## The broadcast channel

`broadcast` (`tla/broadcast/Broadcast.tla`) checks the broadcast channel's senders and a
receiver (`src/sync/broadcast.rs`). A sender takes the next position from the tail and
publishes it into the position's slot unless the slot holds a later position (a send a ring
later got there first: its value goes, every receiver is past it); the last sender to go
closes the channel. A weak sender's upgrade counts one more sender only while one is left (a
compare-and-swap on the count), and the sender it makes sends and goes as any does. The
receiver looks at its next position's slot: its own position is a value taken, a later one is
a lag (it goes on from the tail, read then, less the ring's size, counting what it skipped),
anything else is nothing yet, unless the channel is closed and its next position is the tail.
11 configurations: 3 that must pass, with a weak sender upgrading at any point (two senders and
the weak one, three values each: what was taken plus what was reported lost is every value sent,
each state checked once up to the two senders' names; the receiver reaches the close, checked
over every behaviour in two smaller races, the three senders with one value each, and one sender
and the weak one with three values each), 4 mutations
(a send publishing over a later position leaves the receiver waiting for good, `Finishes`;
stopping at the close with values in the ring, an uncounted lag, and an upgrade that makes a
sender after the last one went, whose values come after the receiver saw the close, break
`Counted`), and 4 witnesses (a lag; a send that finds a later position in its slot; an upgrade
that makes a sender; one that finds none left). `lean/Nuclei/Broadcast.lean` proves the
arithmetic, for every size: a later position found in a receiver's slot is at least a whole
ring later, so the receiver's new position is past its old one; the ring's last positions sit
in different slots; and a take or a lag keeps taken plus lost equal to the positions passed,
so at the close a receiver accounts for every value sent after it subscribed.

## The watch channel

`watch` (`tla/watch/Watch.tla`) checks the watch channel (`src/sync/watch.rs`) at the grain of
its atomic steps: a send's store of the value, its version bump and its wake; a modifying send's
load, its compare-and-swap and its retry; the last sender's close and wake; `changed` making its
`Notified`, reading the state word and deciding; a borrow's read of the version and of the value;
the receivers' count and its wake; and a sender's `closed` waiting for the receivers to go. A
`Notified` is abstracted to what `Notify` promises: it hears every wake made after it was made. 14
configurations: 6 that must pass (sends, and sends mixed with modifying sends, each run once with
the receiver that waits for changes and once with the borrower, as the two decide nothing by each
other; modifying sends, where no change is lost; a sender waiting for the receivers to go, which
ends), with `changed` never answering closed
while a version it has not seen is there (`ErrOnlyWhenSeen`), a borrow never pairing a version
with an older value (`PairedNoOlder`), the version counting every publication, the receiver
seeing the last version and ending; 5 mutations (a modifying send that stores without comparing
loses a change, `NoLostModify`; `changed` reading the state before making its `Notified` misses a
wake and never ends, `ReceiverEnds`; answering the closed bit first misses the last change,
`ErrOnlyWhenSeen`; a borrow that loads the value before the version pairs it with a newer
version, `PairedNoOlder`; a `closed` that counts the receivers before making its `Notified` never
ends, `ProducerEnds`); and 3 witnesses (a change seen; a compare-and-swap that lost and started
over; a borrow whose value is one send ahead of its version, the harmless extra change the docs of
`borrow` warn of). `lean/Nuclei/Watch.lean` proves the state word's arithmetic for every word: a
send keeps the closed bit and moves the version one step, wrapping; a close keeps the version;
after any number of sends short of a whole turn of the word (2^63) the version differs from the
one before them, so a receiver that slept through them hears of a change; and `mark_changed`
always makes a change.

## The cancellation token's tree

`cancel` (`tla/cancel/Cancel.tla`) checks the tree behind `CancellationToken`
(`src/sync/cancellation.rs`, `node.rs`) at the grain of its atomic steps: the making of a child
node, its insert into its parent's registry and its read of the parent's flag; a cancel's flag
set and its walk, reading each registry with an upgrade of each weak handle, marking what it
found and going into all of it; and each strong handle let go, with the free, the removal from the
registry and the walk up the chain. The tree is a root, its child and a grandchild made while one
cancel runs on the root and, in some configurations, another on the child. The SeqCst fences are
abstract (a TLA+ step is seen by every thread at once; the module docs and the loom models cover
the fences), and so is the registry's walk, taken as one read. 10 configurations: 3 that must
pass (one cancel; two at once; both, with every token dropped at the end), with a cancel that
returned leaving every descendant that existed as it began cancelled or freed
(`CancelReturnsWithSubtree`), a child made during a cancel cancelled once both returned, no walk
touching a freed node, a freed node in no registry, and with every token gone the whole tree freed;
5 mutations (a child reading its parent's flag before its insert stays uncancelled,
`RacingChildCancelled`; a walk that does not go into a child another cancel marked returns before
that subtree is cancelled, `CancelReturnsWithSubtree`; a walk using the weak handles without
upgrading them reaches a freed node, `NoTouchFreed`; a freed node left in its parent's registry,
`RegistryHoldsTheLive`; a freed node that does not let go of its parent leaks the chain, `NoLeak`);
and 2 witnesses (a new child cancelling itself; a walk going into a child another cancel had
marked). `lean/Nuclei/Cancel.lean` proves the free's walk up a chain of any length: letting go of
one handle frees exactly the nodes at the start of the chain that held their last handle, the next
one loses one handle and stays, no node with another handle is freed, and a chain of last handles
goes whole, whatever its length.

## The barging semaphore

`semaphore` (`tla/semaphore/Semaphore.tla`) checks the semaphore that `Semaphore`, `Mutex` (one
permit) and `ReentrantMutex` build on (`src/sync/raw_semaphore.rs`, with the acquire of
`src/sync/contend.rs` and the drain role of `src/sync/queue.rs`), at the grain of its atomic
steps: the state word (free permits, the closed bit, `QUEUED`, `NUDGE_OUT`, `HANDOFF`,
`WAKE_FRONT`, and the drain role's `DRAINING` and `DIRTY`), the owed count, the arrival stack and
the waiting list, and every waiter node (its phase, its nudge and owed marks, what a grant gave
it); each compare-and-swap of an attempt, an enqueue, a release, the owe-or-take and its
settling, a withdrawal and the close; and the drain's passes, each grant and each nudge. The
spin before queueing is abstract (more attempts of the kind other callers' barging already
makes), so is the node's waker handshake (the waiter machinery's part), and so is the list's
sweep of withdrawn waiters (one step). States that differ only in what nobody reads again are one
state: a pass's working values start over once read for the last time, and a node its future and
the queue are both done with is forgotten. 16 configurations: 7 that must
pass (a mutex locked three times past one wait; two tasks locking twice each, and one task locking
twice beside one locking once, where every task's ending is checked too; a wait given up
between two locks, with a handoff owed from the first loss; the same with two tasks, where every
task's ending is checked too; two permits with a request for both behind requests for one; a close
while two tasks lock), with the permits always adding up (`Conservation`) and all back at the end,
one holder at a time for a mutex, no waiter passed over more than `MAX_BYPASS` times while it
waits (`BypassBounded`), nobody barging while the handoff bit is up, nothing admitted after the
close, no waiter left on the arrival stack once the drain role is free (`NoStrandedArrival`), and
every task ending; the two tasks locking twice each and the wait given up between two locks check
each state once up to the names of the tasks that run the same program (a symmetry set,
`MC_SemaphoreSym.tla`); 6 mutations (a release that never asks for a pass leaves a waiter for good,
`AllTasksEnd`; a drain that gives up its role over a change made during its pass strands a
waiter that queued meanwhile, `NoStrandedArrival`; the last allowed loss raising no handoff lets
the waiter be passed over again, `BypassBounded`; an attempt that ignores the handoff bit barges
past the owed waiter, `NoBargePastOwed`; a waiter that leaves keeping what a grant gave it leaks
the permits, `PermitsBackAtEnd`; an attempt that ignores the closed bit is admitted after the
close, `NoAdmitAfterClose`); and 3 witnesses (the handoff raised; a grant given back by a waiter
that took on its own or left; a nudge finding its waiter still carrying the last one, which keeps
the marker up). Two of the model's first properties were stronger than the code's promises and
were corrected to them: a caller may take between a waiter's owe mark and its compare-and-swap,
which then raises the bit (`NoBargePastOwed` is about the bit), and a waiter granted while it
retried loses only to the permits taken for itself, which passes it over for nobody (the code
counts it, capped at `MAX_BYPASS`). `lean/Nuclei/Semaphore.lean` proves the pass's choice of whom
to nudge, for every line and budget: never more than the line, within the free permits (plus the
front's request after a release), an unfit front stops the walk, a release wakes the front, and
the walk stops at the first waiter that does not fit what those before it left, so a smaller
request behind a large front is never served first by a nudge.

## Notify

`notify` (`tla/notify/Notify.tla`) checks `Notify` (`src/sync/notify.rs`, on the drain role of
`src/sync/queue.rs`) at the grain of its atomic steps: the stored permit, `QUEUED` and the drain
role's bits; the generation and the owed words of `notify_one` and `notify_last`, each a count
of current and of older wakes beside the generation they were made at; the arrival stack and the
waiting list; each node's phase and payload; and each transition, pass and grant, with a
waiter's first look at the generation, its take of the permit with nobody queued (a second
step, after which a moved generation passes the permit on with a `notify_one`), its enqueue and
its drop. A notifier reads the generation and adds its count in one compare-and-swap of its
word: current if the word is of that generation, the word's counts turned older and its own
started if it is of a newer one, older if its read came before a newer call's. A pass takes the
arrivals, reads the generation, then takes both words: it serves the current counts to the
waiters of that generation, gives each waiter it expires one older count, and gives a word of a
newer generation back whole, for the pass that generation's broadcast asks for; what is left
becomes the permit. So a
broadcast and then a `notify_one` while a pass runs leave the permit for a waiter made after
both, and a `notify_one` and then a broadcast leave none. The node's waker handshake and the
list's sweep are abstract, as in the semaphore model. 29 configurations: 13 that must pass (two
waiters and a `notify_waiters`, and a `notify_one` then a `notify_waiters`, in any order, where
every waiter made before the last `notify_waiters` ends; two queued waiters and two `notify_one`
calls, and a `notify_last` then a `notify_one`, where both end; the same calls in any order,
safety only, since two calls before anybody waits store one permit; a waiter dropped beside one
that awaits, which ends; a waiter made before a `notify_waiters` and a `notify_one` beside one
made after both, which ends, `LateAwaiterEnds`, with no waiter the broadcast owed keeping the
permit it took, `NoPermitEatenByOwed`; the same after two `notify_waiters`; a waiter queued
before a `notify_one` and a `notify_waiters` beside one made after both, which is never done,
`NoSparePermit`; two notifiers at once, two `notify_waiters` or a `notify_one` and a
`notify_waiters`, with waiters made at any moment around them, liveness on one waiter and safety
on two; a waiter dropped as a `notify_one` comes, whose notification ends as the permit), with no
waiter done without a notification made since its `Notified` was (`NoSpuriousWake`), no
`notify_one` serving more than one waiter, and no waiter left on the arrival stack once the role
is free; 14 mutations (a `notify_waiters` that asks for no pass leaves its waiters,
`AwaitersMadeBeforeAWaitersCallEnd`; a pass that reads the generation before it takes the
arrivals wakes a newer arrival, `NoSpuriousWake`; a dropped waiter keeping a `notify_one`'s grant
leaves the other waiting, `EveryAwaiterEnds`; a drain giving up its role over a change made
during its pass strands an arrival, `NoStrandedArrival`; a waiter that does not look at the
generation again after its take keeps a permit the broadcast between its look and its take made
someone else's, `NoPermitEatenByOwed`, and the waiter made after both calls waits for good,
`LateAwaiterEnds`; counts kept apart from the generation, as before the word, serve a
`notify_one` made after a broadcast to the waiter that broadcast woke, and a pass that takes a
word of a newer generation as older gives a count made after a second broadcast to a waiter both
woke, each breaking `LateAwaiterEnds`; the expired taking none of the older counts, and a pass
that takes the words before it reads the generation, so a count made between the two is left to
a pass with nobody to give it to, each leave a spare permit, `NoSparePermit`; a pass that queues every arrival whatever its generation leaves
the queue of two generations, `QueuedOneGeneration`; a pass that leaves a stored permit past a
queued waiter, and one that counts an owed wake as served on a node that withdrew, each leave a
waiter for good, `EveryAwaiterEnds`; an owed wake that found nobody and is dropped instead of
stored, `OneIsKept`); and 2 witnesses (a permit stored; a grant passed on).
`lean/Nuclei/Notify.lean` proves the pass's accounting of owed wakes for every line and count
(each served or left over for the permit, no more served than wait, something left over only
once every waiter was served), that a masked generation is never one of the two grant markers,
and the owed word: its fields come back as they were packed and fit 64 bits, a count made below
its room is never lost, the pass's split into current and older loses none, the expired take no
more than there are and leave something only once each took one, and a count at its room's last
value serves every waiter still waiting and leaves the permit.

## The barrier

`barrier` (`tla/barrier/Barrier.tla`) checks the reusable barrier (`src/sync/barrier.rs`, on the
drain role of `src/sync/queue.rs`) at the grain of its atomic steps: the arrival count's
`fetch_add` (an arrival's generation, and whether it leads), the leader's transition, a poll of
the leader's finished wait, each waiter's enqueue and drop, and each pass, which reads the current
generation from the count after it took the arrivals. The node's waker handshake and the list's
sweep are abstract, as in the other models of the drain role. 9 configurations: 3 that must pass
(two tasks waiting twice at a barrier
of two, two generations; three tasks at a barrier of two, the third waiting for a second
generation by design; a wait dropped, its arrival still counted), with no wait completing before
its generation had every real arrival (`NoEarlyRelease`), one leader per generation, no waiter
left on the arrival stack, and every wait of a finished generation that was not dropped
completing; 5 mutations (a leader that asks for no pass leaves its generation waiting,
`ReleasedTogether`; a leader's wait that keeps no mark it led arrives again when polled after it
completed, so the next generation completes a real arrival short, `NoEarlyRelease`; a
pass that reads the count before it takes the arrivals, and one that grants arrivals of the
current generation, release a wait early, `NoEarlyRelease`; a drain giving up its role over a
change strands an arrival, `NoStrandedArrival`); and 1 witness (a wait of the second generation
completes: the barrier is reused). `lean/Nuclei/Barrier.lean` proves the generation arithmetic for
every size: a generation is exactly `n` arrivals, its last leads it and only it, the leader's
arrival completes it, and a generation behind the count had every arrival.

## The event and the latch

`event` (`tla/event/Event.tla`) checks the one-shot `Event` and the `Latch` built on it
(`src/sync/event.rs`, `src/sync/latch.rs`): the `SET` bit and its transition (nothing when set,
a draining one when somebody is queued), each wait's first look, enqueue and drop, each pass,
and the latch's count with each compare-and-swap of `count_down`, the one that takes it to zero
setting the event. 7 configurations: 4 that must pass (two waiters and an event set twice; a
waiter dropped beside one that awaits; a latch of two counted down by two threads; and by three,
the third finding it open), with no waiter done before the set (`NoEarlyWake`), the latch never
open before its count reached zero, no waiter left on the arrival stack, every waiter not dropped
ending once the event is set, and the latch opening once counted; 3 mutations (a set with
waiters queued that asks for no pass leaves them, `AllWokenAfterSet`; a latch that sets the event
one count early, `LatchOpensAtZero`; a drain giving up its role over a change,
`NoStrandedArrival`).

## The once-cell

`oncecell` (`tla/oncecell/OnceCell.tla`) checks `OnceCell` (`src/sync/once_cell.rs`) at the grain
of its atomic steps: the value pointer (null, the slot's marker, or a racing builder's box) and
each compare-and-swap on it; the slot's write and its take-back after a lost publication; the turn
to write the slot (its permit, the close that ends every wait for it, and each wait); and each
asynchronous initializer's look, wait, second look, run (which may fail or be dropped) and
publication, each racing builder's, and each `set`. The turn's semaphore is abstract here (one
permit and a closed bit); its own protocol is the semaphore family's. `SetOnce` is a once-cell with
an `Event` beside it (the event family), and `Lazy` fills its cell as a racing builder does, so
both are covered by these two models. 10 configurations: 5 that must pass (two initializers; one
that fails, then one that succeeds; one dropped mid-run, then one that succeeds; an initializer, a
racing builder and a `set`; three initializers, one failing and one dropped, with a builder and a
`set`), with every call answering the one published value (`OneValue`), one writer of the slot at
a time, no initializer run over a value that was there as it took the turn, every call ending, and
the cell filled; 4 mutations (a publication that does not close the turn's semaphore leaves a
waiter for good, `EveryCallEnds`; an initializer that does not look again after taking the turn
runs over a builder's value, `NoInitAfterPublish`; a failed initializer that keeps the turn,
`EveryCallEnds`; a `set` that writes without the turn, `OneWriter`); and 1 witness (an initializer
that loses its publication to a builder and answers the builder's value).
`lean/Nuclei/OnceCell.lean` proves the pointer's state machine for every sequence of attempts: a
published value stays, every answer after it is that value, and from an empty cell the first
attempt wins.

## The reader-writer lock

`rwlock` (`tla/rwlock/RwLock.tla`) checks the lock that `RwLock` and `ReentrantRwLock` build on
(`src/sync/raw_rwlock.rs`, with the acquire of `src/sync/contend.rs` and the drain role of
`src/sync/queue.rs`) at the grain of its atomic steps: the state word (the readers, the writer,
upgradable and upgrading bits, and the queue's bits), the owed count, the arrival stack, the
waiting list and the upgrade's own slot, every node, each compare-and-swap of an attempt, an
enqueue, each kind's release, a downgrade, an upgrade (the upgrading bit, the write at once with
no reader inside, or the wait in its slot and the finish) and the owe-or-take, and each pass with
its upgrade grant, its handoffs in order (stopping after a writer) and its nudges (the front, and
the readers behind a sharing front). The spin, the node's waker handshake and the list's sweep
are abstract, as in the semaphore model, and so are the values nobody reads again (a pass's
working values start over once read for the last time, and a node its future and the queue are
both done with is forgotten). 15 configurations: 8 that must pass (reads beside a write;
writers; an upgrade beside a read; a downgrade beside a read; two upgradable reads; reads barging
past a waiting writer, which is owed a handoff in the end; a write dropped beside readers, with
three tasks for safety and with two for the ending too), with the state word matching exactly
who holds what (`StateMatches`), a writer alone and one upgradable read at most (`Exclusion`), no
read entering while an upgrade is under way, no upgrade finishing over a reader, the bypass bound,
no barging while a handoff is owed, no waiter left on the arrival stack, the lock free at the end,
no waiter still counted owed once every task ended (`OwedSettled`: the queue settles a node's
owed mark as it lets the node go, a withdrawn one included, as `release_queued` in
`src/sync/waiter/node.rs` does), and every task ending; the three-task drop checks each state once up to the two readers' names (a
symmetry set, `MC_RwLockSym.tla`); 5 mutations (a read that ignores the upgrading bit,
`NoReaderWhileUpgrading`; a pass that grants the upgrade with a reader inside,
`NoUpgradeOverReaders`; a release that never asks for a pass, `AllTasksEnd`; a drain giving up
its role over a change, `NoStrandedArrival`; a pass that counts the owed marks of the withdrawn
nodes it lets go after it swept the list, so an owed write withdrawn on the list stays counted,
`OwedSettled`); and 2 witnesses (an upgrade that waits in its slot;
a downgrade). `lean/Nuclei/RwLock.lean` proves the state word's rules for every state: each
admitted entry, each release, a downgrade and an upgrade's finish keep a writer alone with
upgrading tied to the upgradable read; an upgrade holds reads back; and a write needs the lock
empty.

## The reentrant locks

`reentrant` checks the two locks an owner may lock again, at the grain of their atomic steps.
`tla/reentrant/ReentrantMutex.tla` checks `ReentrantMutex` (`src/sync/reentrant_mutex.rs`, keyed
by `src/sync/owner.rs`): the holder id's loads and stores, the depth, and the permit's take, wait
and release, with the semaphore under it abstract (its protocol is the semaphore family's).
`tla/reentrant/ReentrantRwLock.tla` checks `ReentrantRwLock` (`src/sync/reentrant_rwlock.rs`): the
writer id, the write depth, each record's owner and reads, each lookup, a claim's look and its
compare-and-swap (which a racing claim can beat, and whose walk may miss a record freed behind
it), the push, and the plain lock's shares, with the plain lock abstract (its protocol is the
rwlock family's). Both also run an owner with two requests out at once (`join!`), queued behind
another owner: every poll of a request looks for its owner first, queued or not. 34
configurations: 10 that must pass (two owners that lock two deep, let one go
and lock again; one three deep beside one that locks twice; a writer that reads inside and lets
the write go first, a downgrade, beside a reader two deep; a writer that lets its read go first
beside a reader refused the write; two readers whose claims race for a freed record; a join of two
locks, whose younger enters once the older did, and the same join polling its younger first, which
the older's entry wakes; a join of a write and a read, whose read reads in
the write; a join of two reads granted together, whose younger reads on the older's record and
gives its share back; a write that queued while its owner then read, refused when polled again),
with one
holder at a time and its depth its guards, a lock again only ever the holder's, a writer alone,
the plain lock's shares exactly the owners', every guard covered by a share, one record per
reading owner holding its read guards, the lock free at the end, and every owner ending; 18
mutations (the permit given back before the id is cleared, and every unlock clearing it,
`AllOwnersEnd`; the id never cleared, `Exclusion`, `FreeAtEnd` and `NoFalseReenter`; a lock again
that leaves the depth, `DepthMatches`; the last write given back though its owner reads,
`GuardsCovered`; the last read giving a share back under its owner's write, `SharesMatch`; a
reading owner's write not refused, `AllOwnersEnd`; a read taking no share beside any writer,
`Exclusion`; a claim without its compare-and-swap, `ReadsMatch`; a read that does not look for
its own record, `OneRecordEach`; the writer id kept, `FreeAtEnd`; a queued lock, a queued read
and a queued write that only look at their node, so the owner waits on itself, `AllOwnersEnd`; a
granted queued read that records itself as a first read, `OneRecordEach`; an entry that wakes none
of its owner's other queued requests, so a younger polled first waits on its own owner,
`AllOwnersEnd`); and 6 witnesses (two deep; a wait behind the holder; a refusal; a downgrade; a
record claimed again; a claim beaten by a racing one). Two more
configurations run two tasks of one thread that lock with the thread's own token
(`Owner::thread`, `SharedIds`), one id for both: one must pass (the lock free at the end, every
task ending), and a witness shows the second task entering again while the first holds the lock,
`Exclusion` read per task broken. That is sound, both running on the one thread, but no exclusion
between them, as `Owner::thread` documents. `lean/Nuclei/Reentrant.lean` proves, for one owner at every depth (the TLA+ model
checks a few levels), that the mutex's owner holds the permit exactly while its depth is above
zero, and that the reader-writer lock's owner holds exactly the share its read and write depths
call for after any steps, a write being refused exactly when the owner reads without writing.

## The waiter node

`waiter` (`tla/waiter/Waiter.tla`) checks the node every contended future of the sync primitives
parks in their queues (`src/sync/waiter/`), at the grain of its state word's compare-and-swaps and
of each access to its two waker slots: a future arms the node and queues it, registers a new
waker in the slot a take under way is not reading and reads the marks in the swap that arms it,
spins with its waker disarmed, is polled without a wake (a combinator, say), marks itself owed,
and leaves by withdrawing; drain passes in turn nudge and grant it, claiming the armed waker for
the pass's wake list; each wake list takes the waker, claims again one armed meanwhile on a
granted or nudged node, and calls them beside the later passes; and the node goes back to the
pool with its last reference, for the next future to take. 16 configurations: 4 that must pass (a
spin and a spurious poll; a leave and an owed mark; two nudges; two futures through the pool),
with no slot touched by two parties at once, no party acting after it let go of its reference,
nothing referenced in the pool, the waker never armed while the future registers, the owed count
settling to zero, no waker claimed while the future spins, and everything ending with the
future's latest waker the one called; 7 mutations (a claim while the future registers and a
registration in the slot a take reads, `SlotExclusive`; a take that does not claim again and an
arming swap that does not read the marks, `AllEnd`; a spin that keeps its waker armed,
`NoClaimWhileSpinning`; a queue release that frees the node whoever holds it, `NoStaleAccess`; a
queue release that forgets the owed mark, `OwedSettled`); and 5 witnesses (a claim again, a mark
during a spin, a reuse through the pool, an owed mark settled by the queue, a leave that takes
back its armed waker). The registering test of `claimable` is implied by its armed test, since
every swap that sets the registering bit clears the armed one (`ArmedApart`): the mutation takes
both away. `lean/Nuclei/Waiter.lean` checks the word's own constants and expressions over all
4096 values: a claim takes the current slot, sets the taking bit and the wake reference and keeps
the phase, the marks and the other references, and a node just claimed is not claimable; the
register swap disarms, picks the slot a take under way is not reading and keeps the marks; the
arming swap arms and takes the nudge; a take that claims again keeps its bits, and one that ends
clears only its own.

## The run loop's looks at its driver

`loop` (`tla/loop/RunLoop.tla`) checks how often a shard's run loop looks at its IO driver
(`src/rt/shard/run.rs`, `Shard::run_loop`). Each turn, in any order, either a task runs, or no
task runs and the future woke itself again, or nothing is ready and the loop spins and parks
(both look). Every `N` task runs bring a look without waiting, and so do every `N` turns of
the future's own. The code counts the runs down to the next one that weighs a look (the `N`th,
or a multiple of `QUARTZ_EVERY`), one decrement a run: the same runs, counted. 4 configurations: 1 that must pass (the driver gets a look at least once
every `2N - 1` turns, `BoundedGap`), 1 mutation (not counting the future's own turns lets a
future that keeps waking itself starve the driver, breaking `BoundedGap`: the bug a test
caught, where IO such a future waited on never completed), and 2 witnesses (a look that came
from the future's turns; `2N - 2` turns without a look, so the bound is the tightest). With
`Mode = "turn"` it checks a turn driven by hand (`Shard::turn`, `run_ready`, which
`Proactor::wait` calls): each of its two runs of tasks takes at most `N`, so between two looks
at most `2N` tasks run (`TurnGap`); 3 more configurations: the bound, a `run_ready` with no
bound (a task that keeps yielding holds the turn for good, breaking `TurnGap`), and a witness
that `2N` is reached. An idle pass may look at no driver at all (`BackOut`): the park backs out,
work posted after the last look, with the spin cold. Such a pass started the count of runs over all
the same, so work posted at that moment, again and again, kept the poller from ever being looked
at. It now keeps the count where it was and counts like a turn of the future's own, so every `N`th
such pass looks without waiting. 5 more configurations: the bound with such passes (`BoundedGap`), 3
mutations that break it (a pass counted but starting the count of runs over, as before; a pass that
keeps the count but is not counted; a task's run not counted down to the next look), and a witness
of a look that came from such passes. A warm spin may find the future woken from another thread just
after the pass looked at it (`SpinWoken`): the spin's first look asks the poller before it looks at
the future again, so a spin that finds work has always looked, and its hit starts the count over
rightly. 2 more configurations: the bound with such spins (`L_spin_woken`), and a mutation, the
first look reading the future's flag first and stopping there, as it did before
(`M_spin_woken_unlooked`: the count of runs started over with no look, and a future woken in that
window, again and again, kept the poller from being looked at, breaking `BoundedGap`).

## The order a shard takes its runnables in

`sched` (`tla/sched/Sched.tla`) checks the order of `Shard::next` (`src/rt/shard/order.rs`) and
the `owed` rule of `Shard::run_loop` (`src/rt/shard/run.rs`). Work waits in five places: the
LIFO slot (the task the running task woke last), the local queue, the inbox (tasks other
threads woke), the home (tasks bound to the thread that runs the shard, which other threads
woke) and a `block_on` future. Each turn the future is polled if it was woken and owes the
tasks nothing; then one runnable is taken: every `I`th turn first from the inbox, or every other
such turn first from the home; otherwise the slot (at most `L` times in a row while others
wait), the local queue, the inbox, the home. A future that yields owes the tasks queued at that
moment one run each. Other threads keep the inbox and the home full as they like and the tasks
wake each other and yield as they like; every place that holds work is served within `2I - 1`
turns (`Served`). 7 configurations: 2 that must pass (with and without a `block_on` future), 4
mutations that break `Served` (no cap on the slot's runs starves the local queue; no interval
turn starves the inbox; the home looked at only once the inbox is empty, as before the fix,
starves the home; a future that owes a run for each runnable a run pushes starves the future),
and 1 witness (a home served while the inbox holds work).

## How long queued IO waits on a busy shard

`cadence` (`tla/cadence/Cadence.tla`) checks how long an IO operation a task queued (a receive
pushed into the ring's submission queue) waits before the shard's run loop hands it to the
kernel (`src/rt/shard/run.rs`, the coarse clock in `src/rt/quartz.rs`). Each step one task runs,
quick, slow (a while, under the handoff threshold) or long (past it, so the shard is handed on
and the old runner is detached). The loop drives its IO every `N` runs, every `Q`th run when the
coarse clock says the last drive is older than the bound, and a runner that takes a shard over
drives before it runs a task. 7 configurations: 1 that must pass (whatever mix of tasks, the
operation waits at most `Bound`, `Bounded`, and through at most `N` task runs, `RunsBounded`), 3
mutations (no first drive: a shard handed on again and again is looked at only every `Q`th run, so
the wait is `Q` long tasks; no time rule: slow tasks wait for the count of `N` runs; each breaks
`Bounded`; no count: quick tasks, which the coarse clock never finds past the bound, keep the
operation waiting run after run, breaking `RunsBounded`), and 3 witnesses (the first drive
submits, the time rule submits, the wait reaches the worst the guards allow, so `Bound` is not
slack). Time is whole units: a quick run adds none, a slow one `Slow`, a long one `Long`.

## What a ring lets into the kernel

`admission` (`tla/admission/Admission.tla`) checks how a shard's ring (`src/rt/shard/ring.rs`,
`src/rt/shard/ring/exits.rs`) admits operations: a completion queue of `C` slots, a receive group
whose buffers are arrivals' share of it, a cap on the operations counted in the kernel, long-lived
operations (every operation of a source, each waiting on its peer: multishot receives and accepts,
which never end by themselves; one-shot receives into a buffer, polls for bytes and accepts, which
end when their peer sends or connects; sends, polls for room and connects under way, which end when
their peer reads or answers, and a zero-copy send that holds its buffer until the kernel's
notification, which comes once the peer acknowledged the bytes; and a child's exit watch) and
finite ones (a file's reads and writes) that wait in room when the cap is used. Before, the ring
counted the one-shot operations of a side that reads: in a many-connections benchmark 3840 idle
connections, the cap of a ring of 2048 entries beside its 256-buffer group, filled it with one-shot
receives that waited for their peers, and the next accept waited in room behind them for good,
leaving every connection past them unaccepted. It counted every operation of a side that writes
too, so sends to peers that never read could fill the cap the same way and hold every other
connection's reply, and every file call, in room for good. A side that reads by readiness keeps a
multishot poll armed (`ReadyMulti`, `ReadyStream` in `src/io/source/read/ops.rs`), and the ring
cancels operations of its own (`ShardRing::cancel`): neither the polls' edges nor the cancels'
completions have room kept, so the queue may need more than its slots for them. A multishot
poll's edge that finds the queue full ends the poll (Linux posts a multishot operation's edges
only into room; older kernels held them past the queue too), and the next task of its side to
wait arms another, whose first look reports bytes already there. An entry the kernel holds past
the queue needs memory: with `AllocFails` its allocation may fail, and the kernel then drops the
entry, counts it, and its next wait for completions answers `EBADR` once. The shard takes that as
news, not as its end: it counts what the kernel's count says was dropped since it last looked
(`completions_dropped` in `Stats`), says it at error, and goes on (the poller's wait in
`src/rt/park/ring.rs`); before, the shard panicked, ending every task on it. It also recovers
(`src/rt/shard/ring/recover.rs`): it cancels every operation it still has out, and each still in
the kernel ends with that cancel, its side making it again; then it sweeps every operation whose end
never came, ending it for its side with an error that says the kernel dropped it, so a poll whose
end was dropped is armed again too. The cancel comes first so that the sweep finds only what the
kernel no longer holds; in the code the sweep comes a bounded time after it (a socket's operation
1 s, a file's call the linger time), and an operation it ends keeps its memory until its own end,
if that ever comes. The polls are told apart in this model, so the sweep ends only those out when
the drop was said, not those their sides armed again since. 20 configurations: 5 that must pass
(the group cut to half the queue, long-lived operations of every kind not counted: a finite
operation never waits in room while none is in the kernel, `NoRoomDeadlock`, and arrivals plus
finite completions fit the queue, `CqNeverOverfull`; with two armed polls and a cancel beside them,
both again and `EndedRearmed`, every poll ended for want of room armed again; and with entries past
the queue that the kernel may drop, on an older kernel, on one that ends the polls, and on one
that ends them with no cancel of the ring's own, all again and `ShardLives`, the shard never ends
for a drop, `DropsCounted`, every drop counted, `DroppedRecovered`, a poll whose end was dropped
ends for its side in the end, and `NoFalseSweep`, the sweep ends no operation the kernel still
holds), 10 mutations (the group not cut breaks `CqNeverOverfull`; multishot operations counted,
one-shot ones of a side that reads counted, and a side that writes counted, as they were, let idle
or deaf peers use the cap and break `NoRoomDeadlock`; a poll ended for want of room taken as its
side's last word breaks `EndedRearmed`; a shard that ends on the drop's `EBADR` breaks
`ShardLives`, and one that passes over it uncounted breaks `DropsCounted`; one that recovers
nothing, as the code did, and one that cancels and sweeps nothing, break `DroppedRecovered`; and
one that sweeps without cancelling first breaks `NoFalseSweep`), and 5 witnesses (a finite
operation does wait in room; a multishot one, a one-shot one, and a write side's is let in past
the cap; the polls' edges and a cancel's completion held past the queue, on a kernel that holds a
multishot edge there). An accept's connections and the end of each
long-lived operation other than a poll's are not modelled: no room is kept for them, and past the
queue the kernel holds them (`IORING_FEAT_NODROP`) until the shard takes them, or drops them as
above. `tests/idle_peers.rs` fills the cap
of the smallest ring with receives of idle peers, and then with sends to peers that never read, and
checks every other peer is still accepted and answered.

## A vectored read's fill

`lean/Nuclei/Fill.lean` checks how a vectored read's count is shared out among its buffers
(`src/buf/vectored.rs`, `Vectored::set_len`): the kernel writes one read's bytes into the
buffers' rooms in order, and each room, in order, takes what is left of the count up to its
size. For every list of rooms and every count it proves that each room takes at most its size
(`fill_fits`), that the rooms take the whole count or all their room (`fill_total`), and that a
room not filled is the last that takes anything (`fill_in_order`), with `fill_length` and
`fill_zero` beside them. Its mutation, every room taking the whole count, makes up bytes. The
bytes themselves, and the kernel's rule that a vectored read fills its descriptors in order, are
left out. The property test `buf::tests::vectored::a_read_fills_rooms_in_order` checks the Rust
code against the same rules.

## A write edge nobody waits for

`edgeskip` (`tla/edgeskip/EdgeSkip.tla`) checks the epoll driver passing over a write edge
(`Source::on_event` and `write_wants_no_edge` in `src/io/source.rs`, `Side::biased_to` in
`src/io/side.rs`, the write side's `releasing` hook in `src/io/source/hooks.rs`, `WriteState::idle`
and `published` in `src/io/source/write.rs`, which after a hold whose step only wrote directly
publishes idle without a look, a direct write needing that state) on a machine whose stores wait in a store buffer. Every holder of the
write side publishes, as it lets go, whether the side waits for nothing an edge brings (no write
blocked, nothing written behind, no connect, no lent buffer, no caller's own calls); the driver
passes over a write edge only when the side was only ever held by its own thread (biased to it, not
shared, no foreign thread came) and that thread's last release said idle. A foreign writer makes
the side shared with a plain store before its locked take of the word, so once it holds, the
driver's look sees the side shared, even while its own not-idle store still waits in its buffer.
The owner's own writes run on the driver's thread between its events: a write the socket takes
leaves the side idle with no look, and one it refuses publishes that an edge is wanted. A side
whose claim stayed with a thread that no longer runs the driver (its home moved) is never passed
over, since `biased_to` compares the claim with the driver's own thread, which never reads that
thread's stale idle. 10 configurations: 4 that must pass (a biased side and a side made shared, each with an edge for
nobody first and a foreign write the socket may refuse; the owner's own write; a write by a claim
left on another thread; each with `WriteGoes`, the write goes out in the end, and no deadlock), 5
mutations that must deadlock (a look at `write_idle` alone passes over the edge a refused write
waits for while its writer still holds the side; a look that leaves out the side's mode passes
over it on a side made shared, which has no `intent` to raise; an owner's release that publishes
idle though its write was refused, and one that takes the `published` shortcut after a refusal,
pass over the edge its write waits for; a look that leaves out the claim's compare reads the
stale idle of a claim left on another thread), and 1 witness (the edge for nobody is passed
over).

## A stream write its owner sends on one bit

`sendsnow` (`tla/sendsnow/SendsNow.tla`) checks the owner's stream write made straight from its
task's buffer on the one bit its write side's last release left (`Source::send_as_owner` in
`src/io/source/write/calls.rs`, which looks at the `WRITE_SENDS` bit of `Source::unsent` under the
owner's biased hold, `Side::with_owner`; the write side's `releasing` hook in
`src/io/source/hooks.rs`; `WriteState::published` and `sends_now` in `src/io/source/write.rs`) on a
machine whose stores wait in a store buffer. Every holder of the write side publishes, as it lets
go, whether the side holds nothing a write straight from a task's buffer must come after (nothing
written behind, lent, queued or out with a ring, no error, no connect, no blocked write on a
poller, no caller's own calls); the owner sends on that bit with no look at the side while only
its own thread ever held it (not shared, no foreign thread came), else its poll holds the side
and writes behind what it holds. A foreign writer's owned write (`write_owned`) of two parts may
leave its second part in the side, with its bit still in its store buffer; it made the side shared
with a plain store before its locked take of the word, so the owner's look sees the mode and keeps
out. 7 configurations: 3 that must pass (the owner alone; a biased side and a side shared from the
start, each with a foreign owned write; with `Contiguous`, nothing lands between the parts of the
owned write, `InOrder`, the owner's bytes go out in the order written, and `AllSent`), 3 mutations
(a look that leaves out the side's mode sends between the two parts on a side made shared, which
has no `intent` to raise; a send with no look at the bit goes out ahead of a byte that waits in
the side; a release that says the side holds nothing while a byte waits there does the same),
and 1 witness (the owner sends on the bit).

`tla/sendsnow/TakenFull.tla` checks that send when it finds the socket full and the shard is taken
from its thread before the rest of the same poll (`Source::poll_write_bufs` and `poll_write_any`
in `src/io/source/write/calls.rs`, `WriteState::found_full` in `src/io/source/write.rs`). The
send's hold publishes nothing, so the side still says it was only ever its owner's and idle, and
the shard's driver on its new thread may pass over the write edge the refusal owed, while the old
thread's poll goes the way of any other thread (its call finds the shard taken). That way asks the
kernel again under its own hold, which made the side shared, rather than block the side on the
send's answer. 4 configurations: 2 that must pass (no take; a take between the poll's calls; with
`BlockedOwed`, a blocked side has an edge owed, queued or left for its holder, and `Sent`), 1
mutation (the foreign way blocking on the send's answer waits for an edge nothing owes, breaking
`BlockedOwed`), and 1 witness (the new thread's driver passing over the edge).

## A queue with a count

`counted` (`tla/counted/Counted.tla`) checks the queue a ring's thread takes items from without
a look at the queue's words when nothing waits (`Counted` in `src/rt/shard/counted.rs`, and
`LazyCounted` there, which makes the queue at its first push: before it a look or a take finds
none, the empty queue the model starts from, and the push publishes it before it claims a
cell), in its two uses: the chunks of a receive group given back on other threads, which the ring's thread
takes in before each wait (`RecvGroup::take_back` and `has_returns` in `src/rt/shard/recv.rs`,
`ShardRing::take_back` in `src/rt/shard/ring.rs`), the registration changes and timer work other
threads post a shard (`Shared::post_io`, `post_timer`, `drain_io_ops`, `drain_timer_ops`,
`Shard::apply_io_ops` and `has_posted_ops` in `src/rt/shard.rs`, `fire_timers` in
`src/rt/shard/timers.rs`, `apply_mailbox` in `src/rt/shard/ring/keeper.rs`), and the arrivals a
ring's thread queues for the holder of a source's read side (`Source::ring_arrival` in
`src/io/source/ring.rs`, and `Source::ring_chunk`, which takes a stream's bytes under the owner's
hold while the queue is empty and goes that way otherwise; the deferred ARRIVALS in
`src/io/source/hooks.rs`). A push claims the queue's next cell, writes its
item there, and only then counts it; a consumer reads the count once, pops at most that many,
stops at a cell still being written, and takes off the count what it popped; a count of zero
skips the queue. In the arrivals' use the ring's thread alone pushes: holding the side, it takes
what the queue holds before its own arrival; not holding it (another thread holds it, or its take
failed on a fence), it queues the arrival and leaves ARRIVALS for the side's holder, or for the
side's owner, which it nudges. Once a shard stopped, the threads that post to it drain its queues
too, at once with each other: two passes may then read one count, and the count goes below zero
for a moment, until the push whose item a pass took before it was counted counts it, so a look
finds work that is not there, never the reverse. A look that must not miss a push whose count is
not in yet (another thread's look at the shard, its last applies as it goes) looks at the queue's
words. 10 configurations: 3 that must pass (two threads giving two chunks back each; three
arrivals with another thread holding the side twice, failed takes and nudges; two threads posting
two items each while the shard takes them and a drainer drains at once with it), with `InOrder`
(none taken twice or before an item its producer pushed earlier), `NoPastEnd` (with one consumer,
a pop made on the count always finds a cell) and `AllTaken` (every item taken in the end); 4
mutations (a push counted before its cell is claimed breaks `NoPastEnd`; a pass that takes off
the count it read rather than what it popped, and an arrival counted after ARRIVALS is left, each
leave an item for good and break `AllTaken`; a held side whose arrival goes in with no look at
the queue breaks `InOrder`); and 3 witnesses (a pass stopped at a push still writing its cell, a
direct arrival behind queued ones, a count below zero with a drainer). TLA+ is sequentially consistent: the count's Release and
Acquire are what make a counted cell written for the consumer that read the count.

## A FIFO's end on Apple systems

`lean/Nuclei/FifoLook.lean` checks the timer a read side of a named FIFO gets on an Apple system
(`src/io/source/read/fifo.rs`, issue #58), where kqueue never reports that the writer closed once
the reader drained the FIFO, so a side that waits for its next edge also looks again on a timer:
1 ms after it blocked, twice as long after each look that finds nothing, never more than 64 ms.
It proves that every wait is at least 1 ms, so the side never spins (`wait_pos`), and at most
64 ms (`wait_le`); that two looks in a row are 1 to 64 ms apart (`look_gap`); and that whenever
the end comes, some look comes at or after it and no later than 64 ms after it
(`end_found_within`). The model counts whole milliseconds from the moment the side blocked, a
timer that fires at its deadline, and a look that sees what is there; an edge in between starts
the waits again at 1 ms, which only brings looks sooner. The tests close the writer 100 ms after
its write, once the reader drained the FIFO and waits, for a `File`
(`fs::tests::a_fifo_read_to_its_end_sees_a_close_that_came_after_the_reader_drained_it`) and for
a pipe receiver's reads and its own calls (`net::unix::pipe::tests`); on macOS each waited for
good before the fix.

## A ring's overflow count

`lean/Nuclei/Overflow.lean` checks how a ring's poller counts completion-queue overflows for
`stats` (`src/rt/park/ring.rs`): it looks at the kernel's overflow flag before each wait's
enter and after it took the completions, and counts a look that finds the flag set after one
that found it clear. Over every sequence of looks it proves that an overflow counts once however
many waits it lasts (`stutter`), that the count never passes the looks that saw the flag set
(`at_most_seen`), that a set look after a clear one counts (`counted_after_clear`), and that two
stretches of looks add up when the first ends clear (`split_at_clear`). Its witness shows why
the look after the completions is there: with it two floods count two, and without it they count
one; its mutation, counting every set look, breaks `stutter`. An overflow that begins and ends
between two looks is seen by neither the code nor the model. `tests/cq_overflow.rs` overflows
the smallest ring's queue for real: while its shard's thread is held, twice the queue's entries
of peers connect to four listeners, each with a multishot accept armed, and send a request each,
and once the thread enters the kernel again the accepts fill the queue and the last completions
go past it. The test checks the overflow was counted and that every peer is accepted and gets
its own bytes back.

## A shard handed to another thread

`handoff` (`tla/handoff/Handoff.tla`) checks the shard handoff (`src/rt/handoff/`,
`src/rt/context.rs`) on a machine whose stores wait in a store buffer of two entries, as x86's do:
a runner leaves its shard for a task's poll (a release store of its word), comes back at the
poll's end and at each call into the runtime from the task, every owner's path a task's code
takes included (a store of its word, the compiler's fence, a load of its claim: a call reads the
word it left first and puts it back, a release store, as it ends; an IO owner's step ends its
call as it settles what it left, before its wakes; the push of a task into the shard's empty
LIFO slot tries a leaf first, which marks the call and reads its claim as a call does but never
contests one: it puts its word back and the call takes the full bracket when a claim is up or
the push is another), and cancels a pending claim
with a compare-and-swap; the monitor sets the claim pending, runs the heavy fence (every buffer
flushed at once), reads the word again and takes with the opposite compare-and-swap, then hands
the shard to a spare with a fresh slot. A detached runner's code may still call into the runtime
on the slot it was taken from, once a call around a nested `block_on` whose poll found the take
ends (`Bracket`'s drop puts that slot back): each such call, a leaf push or a bracket, reads that
slot's claim, which stays taken for good (`Slot::take` is its last write, `Slot::contest` swaps
only from pending, and the monitor never claims the old slot again), and stays out. An IO
owner's step on such a thread (`Source::send_as_owner`, `Source::here`) first looks at the shard
the thread runs (`context::running`), which the detach cleared, so it marks nothing (its mark,
`mark_call`, reads the thread's own slot, cleared too) and goes the way of any other thread, a
bracket on the old slot that stays out. 25
configurations: 5 that must pass (two handoffs, a remote push and a bound task: at most one thread
inside the shard, `Exclusive`, a detached thread staying out, `DetachedStaysOut`, a bound task on
its creator only; a first poll that makes a call and then never returns, every remote push run
anyway, `Rescued`; both again, with one handoff and one poll, with the call a leaf push; and the
leaf push's run with one poll a turn, the taken runner's code making one more call on its old
slot, `D_safe`, which an IO owner's step on that thread marking nothing through its cleared slot,
`NoMarkWithoutSlot`, joins); 13
mutations, each of which must break a property (no heavy fence, no second read of the word, no
look at the claim at a poll's end or in a call into the runtime, a call that looks at its claim
with no mark first, a leaf push that goes in with no look at its claim, the old runner's slot
handed on: each breaks `Exclusive`; a runner that clears the taken claim as it detaches, so its
code's next call goes into the shard the monitor took, breaks `DetachedStaysOut`; the new runner
taking the bound tasks breaks `BoundOnCreator`; an IO owner's step that marks its call with no
look at the shard the thread runs reads the slot a detach cleared and breaks `NoMarkWithoutSlot`; no handoff at all, a call that leaves its mark as it ends, and a leaf push that
backs out with its mark still up, so a poll that blocks after a call is never seen to block, each
break `Rescued`); and 7 witnesses (a handoff, a cancel by the monitor, a call into the runtime
from a detached thread, a cancel by the runner, a leaf push backing out on a claim, a detached
thread's leaf push backing out on its old slot's claim, a detached thread's IO owner step going
the way of any other thread). A thread whose shard went submits what it retired to kovan before
it parks as a spare (`wait_for_shard`): 2 more configurations, `H_flush` that must pass with
`SpareHoldsNothing`, and the mutation that parks holding its batch, `M_spare_no_flush`, which
breaks it. `tla/handoff/Retarget.tla` checks the waker of a
only from pending, and the monitor never claims the old slot again), and stays out. A call may run
a nested `block_on` on the same shard and slot (`Nested`), whose future may finish in the very poll
that found the take: its caller looks at the take before it touches the shard
(`context::detached_from`), so `block_on` keeps no waker on the lost shard and a worker's loop
never answers stopped for it. With no heavy fence
(`Fence = "full"`: macOS, the BSDs, a Linux without membarrier) both sides take a full fence, the
runner between its word and its claim, the monitor between its claim and its look; a heavy fence
may also fail (`Fence = "failing"`), and the take is then cancelled and counted. A call that
unwinds ends as it would have (`Bracket`'s drop, `After`'s drop). With `Mode = "wait"` the monitor
takes a blocked poll's shard whether a spare waits or not, as `take` does: `give` hands it to a
spare, else starts a thread for it, and a gift whose start failed waits with the monitor, the shard
its own, for the next tick (`waiting` in `monitor::run`). 46 configurations: 12 that must
pass (two handoffs, a remote push and a bound task: at most one thread inside the shard,
`Exclusive`, a detached thread staying out, `DetachedStaysOut`, a bound task on its creator only; a
first poll that makes a call and then never returns, every remote push run anyway, `Rescued`; both
again, with one handoff and one poll, with the call a leaf push; the leaf push's run with one poll
a turn, the taken runner's code making one more call on its old slot, `D_safe`; the nested poll,
`N_safe`, with `TakenReportsDetached`; the full fence, `F_safe`; a failing heavy fence, `F_fail`;
two calls in one poll, `L_two`, and with two more on the old slot, `D_two`; a take with no spare
waiting, its first start failing and the next one running the gift, `G_wait`, and with every start
failing, the gift waiting until the taken thread itself comes back as a spare, `G_wait_spare`); 23
mutations, each of which must break a property (no heavy fence, no second read of the word, no look at the claim at a
poll's end or in a call into the runtime, a call that looks at its claim with no mark first, a
leaf push that goes in with no look at its claim, the old runner's slot handed on, a take by a
plain store of taken, a runner's cancel by a plain store of none, with no heavy fence the runner's
full fence gone from its way back, from the leaf push or the monitor's, a take after a failed
heavy fence: each breaks `Exclusive`; a runner that clears the taken claim as it detaches, so its
code's next call goes into the shard the monitor took, and a nested `block_on` answering its
future's output before it looks at the take, which keeps its waker in the lost shard, each break
`DetachedStaysOut`; a worker's loop answering stopped for a shard taken in that poll breaks
`TakenReportsDetached`; the new runner taking the bound tasks breaks `BoundOnCreator`; an IO
owner's step that marks its call with no look at the shard the thread runs reads the slot a detach
cleared and breaks `NoMarkWithoutSlot`; no handoff at all, a call that leaves its mark as it ends,
a call that unwinds with no guard to end it, a leaf push that backs out with its mark still up, so
a poll that blocks after a call is never seen to block, and a failed start of a thread that lets
the gift go, so nobody runs the taken shard, each break `Rescued`); 9 witnesses (a handoff, a
cancel by the monitor, a call into the runtime from a detached thread, a cancel by the runner, a
leaf push backing out on a claim, a detached thread's leaf push backing out on its old slot's
claim, a detached thread's IO owner step going the way of any other thread, a handoff with no
heavy fence, a failed heavy fence); and 2 that state limits of the rescue, each breaking
`Rescued`: user code the runtime runs inside the shard (a timer's waker as `fire_timers` wakes it,
a park hook, a `ShardLocal::with` closure, a nested `block_on` future dropped inside the shard)
that blocks is never rescued, for the runner's word says it is in the loop (`W_inside_block`); and
user code on the monitor's thread that blocks (the long-poll hook told of another place's poll in
the same pass, a task's destructor as `let_go`, `Spare::drop` or a hand-over into a stopped shard
drops it) stops every rescue after it (`M_hook_blocks`). Either is fixed only by running that code
elsewhere, which nothing does today. `tla/handoff/Retarget.tla` checks the waker of a
`block_on` future moved to its thread's own shard: the waker sets its flag and reads its target,
the mover sets the target and looks at the flag, both sequentially consistent (1 that must pass,
1 mutation with relaxed accesses that loses the wake, 1 witness of a wake that went to the old
shard). `tla/handoff/SignalReuse.tla` checks the waker a shard's `block_on` keeps for the next one
(`Shard::signal`, `keep_signal`, `block_on_erased` and `finish_on_own` in `src/rt/shard/run.rs`;
`Signal::reset` in `src/rt/shard/signal.rs`): a call reuses the kept signal only if nothing else
holds a clone of its waker (`Arc::strong_count == 1`) and its target never moved, and a call whose
shard was taken during it keeps its signal out of the lost shard's cell. 5 configurations: 1 that
must pass (a waker kept from one call never wakes a later call's future, `NoStaleWake`, a spurious
poll the future's contract allows but the count check spares; no call on the shard waits on a
signal aimed at another shard, `WakesItsShard`), 2 mutations (the reuse of a held signal breaks
`NoStaleWake`; a moved signal both kept and reused breaks `WakesItsShard`), and 2 that pass with
one rule taken away, recording that the look at `moved` and the keep guard each cover for the
other: no moved signal reaches the cell while the keep guard holds, and one that reaches it is
refused while the look holds (the keep guard's own job, keeping a detached thread out of the
shard, is `M_ready_first`'s above). `tla/handoff/TakeRef.tla` checks who holds the shard while the monitor takes it (`take`
in `src/rt/handoff/monitor.rs`, `run_shard` in `src/rt/workers.rs`): the monitor holds the shard
only weakly, so it gets a reference of its own before it claims the runner's slot, lets go of it
when the take does not happen, and gives it to the spare when it does; a runner that comes back
to find the shard taken lets go of its own. It checks the runner's life too (`Life`, which a
shutdown reads to skip a thread still blocked): the monitor adds one after its take, the runner
takes one off as soon as its poll returns, before its bound tasks (`run_shard`), in either order.
8 configurations: 1 that must pass (the shard never freed while the runtime runs, `NoLoss`; every
reference with its holder, `RefsHeld`; a taken shard reaching a spare, `Rescued`; the life
detached only while the runner is still in its poll, `LifeMeansBlocked`, and not once both are
done, `LifeTrue`); 4 mutations (the reference got only after the take, as before the fix: the
runner, back in between, lets go of the last one and frees the shard with its queued tasks,
`NoLoss`, the macOS cadence failure; a failed take forgetting its reference, `RefsHeld`; the life a
flag both sides store, as before the fix, a runner back first left detached for good, `LifeTrue`;
the runner back only after its bound tasks, as before the fix, `LifeMeansBlocked`); and 3
witnesses (a take, a take that did not happen, the runner back before the monitor's detach). `tla/handoff/Asleep.tla` checks how the
monitor sleeps while every worker is parked (`run` in `src/rt/handoff/monitor.rs`) and how a
worker wakes it (`Shard::begin_park` in `src/rt/shard/run.rs`): the monitor says it sleeps and
looks at the parks again, a worker says it parks and looks for work again, and a worker whose park
ends or that backs out of it rings a monitor that sleeps. Each side stores, fences, then looks at
what the other stored. Before it sleeps the monitor submits what its watch retired to kovan
(`Bell::wait`). 8 configurations: 1 that must pass (a running worker is watched in the end,
`Watched`, and the monitor asleep holds nothing back, `SleepsHoldingNothing`); 6 mutations (the
monitor sleeping holding its batch, `no_flush`, breaks `SleepsHoldingNothing`; the back-out
ringing nobody, as before the fix: the monitor's looks fall
in the moment the worker said it parks, it sleeps, and a poll that blocks is never handed on; a
park's end ringing nobody; the monitor sleeping on its first look; the monitor's second look
answered before its store of `asleep` reaches memory, and the back-out's look at `asleep` answered
before its store of the flag does, as a store buffer allows without the fences: each breaks
`Watched`); and 1 witness (a back-out while the monitor sleeps). `tla/handoff/HandBack.tla` checks the hand-back (`src/rt/handoff/loan.rs`, `context::lent_back`): a task whose poll lost its shard, and that then calls into it (a `with`), asks for the shard back from its detached thread, where its call finds the old slot taken; it puts a lend task into the shard's queues and waits, its thread parked and running nothing, until a runner lends it the shard or the runtime shuts down. A runner polls the lend task as any task, in its worker loop or in a nested `block_on`'s loop; its bracket keeps the monitor off for the whole loan, it hands the shard's own queues back to their schedules (a task bound to it goes to its home), lends with a compare-and-swap from asked to lent and parks until the shard comes back, defers while a shard-local value is lent on its thread, and puts the lend task back into the shard's queues when its bracket finds the shard taken. The borrower runs its call inside the shard, hands the shard's own queues back to their schedules, and gives it back by return or by unwind; a shutdown wakes it, and a compare-and-swap from asked to gone settles it against a lend that came first. Sequentially consistent, as `ShardLocal.tla` is (the store order the bracket needs is `Handoff.tla`'s), with the leaf push, a detached thread's calls on the slot it was taken from (as `Handoff.tla`'s detached calls), the monitor's take and pin check, chains of handoffs, a runner that blocks for good, a cancel while a request waits, a panic or a block for good in the closure, a detached thread's bound task asking after its poll, a task bound to a thread woken into the shard's own queues by a runner's call or a borrower's closure, a worker stop and a shutdown. 42 configurations: 11 that must pass (at most one actor inside the shard, `Exclusive`; one holder of its value, `ExclusiveValue`; a detached thread inside it or holding its value only on a loan made to it; no request lost, `LendHeld`; a lent shard's borrower in its loan, `LentHasBorrower`, and a waiting lender's loan made, `LenderHasLoan`; no `with` answered with an error, `NoFailedWith`; a bound task run only on its own thread, `BoundOnCreator`; every request ending, served or told the runtime is gone, `HandBackDone`; every push run, `Rescued`: with two calls after a detach and a deferral, a chain of two handoffs with a runner blocked for good, nested `block_on` loops, a cancel and a panic with a bound task asking too, a closure that blocks for good (safety only), a shutdown, a worker stop, two borrowers, and bound tasks woken into the shard's queues on both sides of a loan; the chain and the two borrowers are checked for safety at full size and for progress on smaller runs, `HB_chain_done` and `HB_two_done`); 18 mutations, one for each guard (the code before the hand-back, which answers the access error, breaks `NoFailedWith`, as does a stopped worker refusing the lend task; a lend with no bracket, with no look at its claim, or with no wait for the shard back, and a borrower going in at once, each break `Exclusive`; a lend while the value is lent on the runner's thread, or by a borrower on its lent shard, break `ExclusiveValue`; a lend task dropped when its bracket finds the shard taken, or when deferred, breaks `LendHeld`; a borrower that waits for the lend alone, and a stopped worker that exits while a poll of its task runs detached, break `HandBackDone`; a lend or a gone written with a plain store, a panic that never gives the shard back, and a wait that runs the thread's tasks, so its bound task asks too, break `LentHasBorrower` or `LenderHasLoan`; a lend, or a give-back, that leaves the shard's own queues as they are, so the other thread runs a task bound to this one, breaks `BoundOnCreator`); and 13 witnesses (a loan, a deferral, a lend task finding the shard taken, a borrower told of a shutdown, a lend losing to it, a detached thread's leaf push backing out on its old slot, a detached call, a shard lost in a nested poll, a loan from a nested loop, a panic on a lent shard, a cancelled waiter served, a loan while the worker drains, a bound task's loan). `tla/handoff/Detached.tla` checks what the rest of a poll the monitor took does next on its thread (`blocking` and `block_on` in `src/sync/internal.rs`, `block_on_here`, `prepare_unworked` and `prepare_spawn_local` in `src/rt/runtime.rs`, `Here::detach` and `make_own_shard` in `src/rt/context.rs`, `finish_home` in `src/rt/workers.rs`): a `blocking_*` call or a nested `block_on` runs on the thread's own shard, made if it has none, with the home of the thread's bound tasks aimed at that shard from the take on (or from its making, if later), and parks the thread, its polls unbudgeted, only when no own shard can start; a spawn while no worker takes tasks goes to the shard the poll lost. 8 configurations: 3 that must pass (the wait ends, `WaitsEnd`; the bound task runs, `BoundRuns`; the spawned task runs, `SpawnRuns`; the own shard never asleep with the bound task pushed and no wake on its way, `NoStrandedBound`: a wait for a bound task with a spawn first, a wait for two ready operations with the budget perhaps spent, and a park with a spawn); 4 mutations, each the code before the fix (a park that keeps the spent budget spins forever, and one that makes no own shard never runs the bound task, both `WaitsEnd`; a home aimed at the taken shard until the poll ends sends the bound task's wake to the new runner, `NoStrandedBound`; a spawn onto the thread's own shard waits for a `block_on` that never comes, `SpawnRuns`); and 1 witness (a remote wake that ends the own shard's sleep in the wait). `lean/Nuclei/Handoff.lean` proves the word's packing (its epoch and its side come back
out, a new poll writes a word no earlier poll wrote, every epoch below `2^63` fits) and the watch:
the monitor's streak of four is five equal reads outside the shard, which a tick apart or more
mean the poll has run at least four ticks, and a read that missed the poll just before one that
saw it means the poll began after it. The model takes a bound task's home as its creator thread
and a hand-over to a spare as one step.

## A file's lock

`flock` (`tla/flock/FileLock.tla`) checks `Handle<File>::lock_file` (`src/fs/lock.rs`) at the
grain of its atomic steps. `lock_file` never blocks a thread: it asks the kernel for the lock with
a call that never waits (std's `try_lock`: `flock` with `LOCK_NB`, `LockFileEx` with
`LOCKFILE_FAIL_IMMEDIATELY` on Windows) on the caller's thread, and while another holder has the
lock it sleeps on a timer, a little longer each time up to a bound, and asks again. The ask and the
return of its answer are one poll, so a future dropped wherever it can be dropped (while it sleeps)
holds nothing. Before, the lock was a blocking call, a job of the blocking pool: a dropped future
could not reach it in the kernel, so a lock another process kept for good kept a pool thread for
good. The model has the caller's future, its timer, the caller's own code that may drop the future
wherever it waits (or never), another process that holds the lock at first and may never let it go
(`Outsider`), and a write of the same file made as a job of a pool of `Threads` threads once the
future is gone. 8 configurations: 4 that must pass (a free file; another process holding the lock
at first, with a call that may fail; the same with a pool of two threads; and the same with a pool
of one thread and a lock never let go, where the write made once the future is gone still runs:
once the caller is done the file is locked only if the caller holds the lock,
`NoOwnerlessLock`, a lock handed to the caller is held, the write runs, `WriteServed`, and once
the other process let go the caller ends, `EndsOnceFree`); 3 mutations (the lock as a blocking job
of the pool, the code before, which keeps the pool's one thread and fails `WriteServed`; the lock
and its return as two steps with a drop between them, `NoOwnerlessLock`; and a sleep with no timer
set, `EndsOnceFree`); and 1 witness (a call finds the lock held and the future asks again once its
timer fired).

## Many reads in one call

`many` (`tla/many/ReadMany.tla`) checks `Handle<File>::read_many_at` (`src/fs/file/many.rs`:
`FileIo::read_many_at`, with `poll_ordered` of `src/fs/file/positional.rs`): a call of N reads at
offsets of the task's own, with a cursor write accepted before it and not landed yet. The call
waits until that write landed, then sends reads out in the order the task named them, at most
`Cap` at once (`MANY_AT_ONCE`); the kernel makes them in any order, and each time one ends the call
takes its result into that read's place and sends the next. A read moves one cell; the ring's own
room only delays a read and is the kernel's. 8 configurations: 3 that must pass (four reads
through a window of two, three through a window of one, three through a window wider than the
call), with `WithinCap`, never more reads out than the window holds; `ResultInPlace`, each place
holds its own read's result, which saw the write before the call; `EachOnce`, no read goes out
twice; `AllAnswered`, a call that is done answered every read; and `Termination`; 4 mutations (a
call that sends every read out whatever the window holds breaks `WithinCap`; one that gives
results back in the order reads end, and one that sends reads before the write before it landed,
break `ResultInPlace`; one that does not move on to the next read breaks `EachOnce`); and 1 witness
(a read ends before one named before it).

## A waiter that is never polled again

`stall` (`tla/stall/Stall.tla`) checks what the other sync models assume: that every waiter is
polled again. A lock held at the start is let go once and handed to the front of a line, as the
semaphore's pass wakes its front waiter and serves nobody else until it acts (`Policy::pass` for
`RawSemaphore`, `wants_drain` in `src/sync/queue.rs`). A waiter in `Stalls` is never polled again
once it queued (a `join!` branch while its task blocks elsewhere, a future kept or forgotten, a
bound task leaked when its home thread is gone, `src/rt/handoff/home.rs`); a pair in `Nest` is a
nested blocking wait on one thread (`blocking` in `src/sync/internal.rs`, a `Shard::block_on_erased`
frame in `src/rt/shard/run.rs` that polls only its own future), whose outer waiter is polled only
once the inner one ended. 6 configurations: 1 that must pass (two waiters always polled again:
one at a time, and both end, `OthersEnd`); 1 mutation (a release that hands the lock to nobody,
`OthersEnd`); 1 witness: a stalled front keeps the waiter behind it waiting for good, the
documented contract (a future its user stops polling keeps its place in a fair queue until it is
polled again or dropped; `OthersEnd` broken); and the nested frames, which the code now freezes:
2 that must pass (`N_nested_frames`, `N_nested_three`: a frame that opens makes the waits under it
give up their place and ask again at the back) and 1 mutation (`M_no_freeze`, a nested frame under
the waiter behind it, both waiting with the lock free).

## The cooperative budget in channels and locks

`coop` (`tla/coop/Coop.tla`, `lean/Nuclei/Coop.lean`, the loom models in
`src/sync/loom_tests/coop.rs`) checks the budget the receives, acquires and locks of
`nuclei::sync` spend (`src/coop.rs`, `Chan::poll_recv` in `src/sync/mpsc/chan.rs`,
`taken_at_once` and `admitted` in `src/sync/contend.rs`, `FairWait::poll_admitted` in
`src/sync/fair_semaphore.rs`). Each poll of a task starts with a budget; every receive or acquire
that completes spends one, and one that finds the budget spent completes nothing, wakes its task
behind the shard's other tasks and returns `Pending`. A receive looks at the budget before it
takes a value. An acquire takes first and looks after, so a refused one gives the lock back
through the release's pass, which hands it to a thread that queued for it in between. An acquire
whose first attempt fails queues, and a grant in the poll that queued it (its own queueing's pass,
or its retry) spends one too. Each poll of a task gets a fresh budget and puts the one before back
after it (`enter_task`, `leave_task`), and so does each poll of a `block_on` future, nested in a
task's poll or not (`enter`, `leave` in `Shard::poll_woken`). An IO operation spends one first and
gets it back when it answers Pending (`poll_budget`, `refund`): only progress spends. The await of
a handle whose task already finished takes the output, which cannot be undone, so it is to look at
the budget first and spend once it took the output, as a receive does: a loop over finished
handles then yields like any other (the design the code is to follow; today's `Task::poll` spends
nothing, the mutation `join_free`). The TLA+ family runs a hot task whose channel always has a
value and whose lock is free whenever it asks, the other task of its shard, and a thread on
another core that takes the lock once, and checks 28 configurations: 10 that must pass (three
receives, three acquires, both kinds in one poll, a nested `block_on` between receives, an IO
operation that answers Pending before two receives, three finished handles awaited, and liveness
for receives, acquires and awaits, and an acquire refused whose wake panics), with `NoValueLost`, `Conservation` (the lock's permit is free,
held or handed over), `BoundedPoll` (a poll completes at most its budget), `OtherWaitsOneBudget`
(the other task waits for at most one budget of the hot task's operations), `NoIdleWhileQueued`
and `SpentIsProgress` (a poll's budget is spent only by what completed in it); 12 mutations (a
receive that takes its value before it looks at the budget, and an await that takes the output
before it looks, break `NoValueLost`; an operation that spends nothing, a grant to the poll that
queued spending nothing, a poll that goes on with the budget its nested `block_on` left, and an
await of a finished handle that spends nothing, break `BoundedPoll`; a refusal that does not wake
its task, and a poll that starts with what the last one left, break `Termination`; a refused
acquire that keeps the lock, and one whose wake comes before it gives the lock back, break
`Conservation`; a give back that serves nobody breaks
`NoIdleWhileQueued`; an IO operation that keeps its spend when it answers Pending breaks
`SpentIsProgress`), and 6 witnesses (a refusal, the other task running between two polls of the
hot task, the give back serving the queued thread, an acquire granted as it queued, a refund, an
await refused for the budget). The loom models run
the real `RawSemaphore` and `FairSemaphore` with a refusal handed in at the place the budget's
answer lands, against a thread that queues for the permit, and count the runs where it had queued
by the refusal; a calibration that drops the give back must deadlock. The Lean file proves the
counter: a spend refuses only at zero and takes one unit; a poll completes at most its budget, a
program within it completes whole, a longer one yields with nothing left; and outside a budgeted
poll, where the counter starts at `2^64 - 1`, nothing ever yields.

## The single-shard semaphore

`localsemaphore` (`tla/localsemaphore/Local.tla`, `lean/Nuclei/LocalSemaphore.lean`) checks `sync::local::Semaphore`
(`src/sync/local/semaphore.rs`, its line in `src/sync/local/waiters.rs`), which the local `Mutex`
and the local bounded channel's slots are built on: a strictly first-come, first-served semaphore
for the tasks of one shard. A request takes its permits at once when nobody waits and they are
free, else joins the back of the line; a release serves the front waiters whose needs fit, one
after another, stopping at the first that does not; an attempt that never waits takes nothing
while anybody waits; a dropped request leaves the line (serving it again when it was the front),
and one dropped after its grant and before it took it passes the permits on. The tasks run on one
thread, so a poll or a drop is one step, and the model interleaves whole steps in every order. 11
configurations: 4 that must pass (two big requests and a small one, a big request between two
small ones, a request that only tries racing a big waiter, liveness), with `Conservation`,
`FifoFair` (nobody gets permits while one that asked before it still waits) and `NoIdleFront` (no
waiter sleeps with its whole need free at the front); 4 mutations (a try that barges breaks
`FifoFair`; a front dropped without serving the line again and a release that serves nobody break
`NoIdleFront`; a dropped grant that keeps its permits breaks `Conservation`), and 3 witnesses (a
granted request dropped before it took its grant, the front dropped and the next served, a waiter
asleep while a permit is kept for the front). The Lean file proves, for every sequence of
operations from a fresh semaphore of any size, that the pass grants a prefix of the line in its
order and conserves the permits, that every operation keeps the count and leaves no waiter whose
need is free at the front, and computes a worked example. What is left out: the wakers (one
thread, so a wake cannot race its registration) and the close, which ends every waiter at once
and serves nobody.

## A mesh party's receive

`mesh` (`tla/mesh/Mesh.tla`, `lean/Nuclei/Mesh.lean`) checks `sync::mesh` (`src/sync/mesh.rs`).
The TLA+ family checks `Party::poll_recv`: the party looks at its channels round robin, starting
after the one that delivered last, takes the first value it finds, and otherwise sleeps with its
waker registered in every channel (each channel's own receive does it); one peer floods its
channel, refilling it whenever there is room, and the other sends one value. 6 configurations: 2
that must pass, with `QuietServed` (the quiet value waits for at most one flooded value) and
`NoLostWake`, and liveness; 2 mutations (a receive that always starts at the first channel breaks
`QuietServed`; one that keeps its waker in one channel only breaks `Termination`), and 2
witnesses (a sleep a send ends, a flooded value taken while the quiet one waits). The channels are
counts; their own steps are the `mpsc` models'. What the models leave as it is, checked against the
code and found harmless: a receive that takes a value from a channel later in its round leaves its
waker in the channels it found empty before it, so a send there wakes the party for a poll that may
find nothing; that is an extra poll, never a lost wake or a lost value (`NoLostWake` counts only a
sleep with a value waiting). The Lean file proves the layout `mesh` builds: the
channel made at outer step `from` and inner step `to` is the one party `from` sends to `to` on and
the one party `to` receives from `from` on, and no two pairs share a channel.

## A task placed on a worker

`placement` (`tla/placement/Placement.tla`) checks a task placed on a worker the caller names
(`spawn_on_worker` and `worker_shard` in `src/rt/runtime/placement.rs`) while that worker is
drained (`Shared::drain`, `may_exit`, `stopped` and `push_remote` in `src/rt/shard.rs`, the
shard's drop in `src/rt/shard/going.rs`, `Sched::counted` and `Sched::drop_future` in
`src/rt/sched.rs`) and while its shard is
handed to another thread (`take` in `src/rt/handoff/monitor.rs`). A spawn looks at the shard's
`draining` flag, makes the task (`Sched::counted` counts it in the shard's `load`), runs a
sequentially consistent fence and looks at `draining` again, dropping the task unrun and refusing
with `InvalidInput` if it is up now; only then does it push the task to the shard's inbox, look at
`stopped` (`push_remote`) and answer Ok. The worker's loop polls what its shard queues, or looks
whether it may exit: `draining` first, then `load` in a second load (with the count of threads
that lost the shard to a handoff, `Shared::nothing_live` in `src/rt/shard/detached.rs`, which
`tla/handoff/HandBack.tla` checks); up and zero, it stops and
drops whatever it still queues. A task's count goes when it completes or is dropped. The monitor
may hand the shard to the spare while its runner is in a task's poll: that poll ends on the old
thread, and a Pending task's wake goes back to the shard's inbox, which moved with the shard.

| property | what it says |
|----------|--------------|
| `NoSilentLoss` | a task whose spawn answered Ok is never dropped unrun: it ran, is in a poll, or still waits on the shard |
| `RefusedNeverRuns` | a task whose spawn was refused is never polled |
| `RunsOnItsWorker` | every poll of a placed task begins on worker k's shard, by the thread that runs that shard at the moment: a handoff never takes the placement away |
| `StoppedQueuesNothing` | a stopped shard queues nothing: no task is pushed to it once it stopped |
| `EveryOkRuns` (under fairness) | every task whose spawn answered Ok runs to its end |

The 13 configurations, listed with their expected result in `tla/placement/EXPECTED.txt` (each
`.cfg` says in its first lines what it checks, and why its size is enough):

- **4 that must pass.** Two tasks of two polls each, a drain and one handoff, with every safety
  property (`P_safe`); the same with the first look at `draining` taken away
  (`P_no_first_look`): the first look is no guard, as the second, after the count, refuses
  every spawn the first would have, so it has no mutation of its own; and `EveryOkRuns` under
  weak fairness of the spawners, the loop and the old runner and strong fairness of the loop's
  take, for two tasks of one poll each (`P_live`) and for one task whose poll ends Pending on the
  old thread (`P_live_repush`).
- **6 mutations that must fail.** No second look (`M_no_second_look`), the second look before
  the count (`M_look_before_count`), `may_exit` reading `load` before `draining`
  (`M_load_first`) and a count that goes at the task's first poll instead of its end
  (`M_uncount_at_poll`) each let the loop exit between a spawn's looks and its push, or with a
  woken task still queued, and break `NoSilentLoss`; the second look after the push
  (`M_refuse_after_push`) refuses a task already polled and breaks `RefusedNeverRuns`; a placed
  task bound to the thread that ran the shard when it was made, as a `spawn_local` task is
  (`M_bound`), runs on that thread after the handoff, off the worker, and breaks
  `RunsOnItsWorker`.
- **3 witnesses that must fail.** A spawn refused at its second look, after its count; a handoff
  while a placed task waits in the queue; a drain that runs a placed task to its end before the
  worker exits.

What the model leaves out. Every step is sequentially consistent, as the code's fences make
it: the fence of `spawn_on_worker` pairs with the fence of `drain` (before its look at `load`)
and with the fence `may_exit` makes between its look at `draining` and its look at `load`, so a
worker that sees the drain sees a count made before a second look that found no drain. The
weaker orders those fences stand for are not checked here. The stop waker is not
modelled: the loop may look whether it may exit whenever it is not in a poll, which covers every
look the code makes, so a drained worker that is never woken to exit is not checked either.
`push_remote`'s look at `stopped` drops nothing on this path (`StoppedQueuesNothing`); the model
keeps it, as it is what drops a mutation's task. `Shared::stop`, the runtime's shutdown, which
drops every task by design, is not modelled.
A handoff is one step (its claim, fence and take are `handoff`'s), and the spawners run on
threads that run no shard.

`tla/placement/Publish.tla`, in the same family, checks a worker's start racing a spawn while the
worker's thread may fail to start (`Workers::start_one` and `spawn_thread` in `src/rt/workers.rs`):
the shard used to be published in its slot before its thread was asked for, so a spawn in between
queued its task there, and a failed start stopped the shard and dropped it with that task. The
slot is published only once the thread took its run. 3 configurations: one that must pass
(`NoSilentLoss` and the task's run), the mutation that publishes first (breaking `NoSilentLoss`),
and a witness (the start fails).

## A shard-local value across a handoff

`shardlocal` (`tla/shardlocal/ShardLocal.tla`) checks a shard-local value
(`ShardLocal::try_with` in `src/shard_local.rs`, kept in the shard's `Locals` in
`src/rt/shard/locals.rs`) while the monitor may hand its shard to another thread
(`current_pinned`, `current` and `poll` in `src/rt/context.rs`; the slot's `pin`, `unpin`,
`is_pinned`, `go_out`, `come_back`, `claim`, `take` and `cancel` in `src/rt/handoff/slot.rs`; the
monitor's `take` in `src/rt/handoff/monitor.rs`). A task's `with` comes back into the shard as
any call into the runtime does (the word inside, then a look at the claim: a taken claim detaches
the thread, and its `with` asks for the shard back, which `tla/handoff/HandBack.tla` checks),
pins the slot and lends the value to its
closure, which may run a nested `block_on` whose poll goes outside the shard again; then it
unpins and goes outside. The monitor claims, fences, reads the word again and then the pins, and
takes only if the word is unchanged and nothing is pinned, so a value lent across a nested poll
keeps the shard where it is. It hands the shard to the spare with a fresh slot, and the value
goes with the shard.

| property | what it says |
|----------|--------------|
| `ExclusiveValue` | at most one thread holds the value at any time |
| `OneValuePerShard` | every `with` on the shard, by whichever thread runs it, gets the same value, before and after the handoff |
| `DetachedNeverHolds` | a thread whose shard was taken never holds the value from then on |

The 8 configurations, listed with their expected result in `tla/shardlocal/EXPECTED.txt`:

- **1 that must pass** (`SL_safe`): thread A's two polls and two calls of `with`, one of which
  may nest a `block_on`, while the monitor watches A's slot and may hand the shard to B, whose
  task calls `with` too, with every property.
- **4 mutations that must fail.** A monitor that does not look at the pins
  (`M_no_pin_check`) takes the shard while A's nested poll is outside with the value lent, and
  B's `with` gets it too: `ExclusiveValue`; one that looks at the pins but does not read the word
  again (`M_no_recheck`) takes the shard from a `with` that came back in and has not pinned yet:
  `ExclusiveValue`, so the pin does not replace the second read; a `with` that takes the value
  without coming back into the shard (`M_no_bracket`) holds it on a thread the shard was taken
  from: `DetachedNeverHolds`; the value kept per thread instead of in the shard
  (`M_per_thread`) gives B's `with` another value than A's: `OneValuePerShard`.
- **3 witnesses that must fail.** A take after a `with` let go of the value; a take cancelled
  because the slot was pinned; B holding the value after the handoff.

What the model leaves out. Every step is sequentially consistent, so the store buffer the heavy
fence exists for is `handoff`'s; the pins are stored inside the shard before the release store of
the word that goes outside, and the monitor reads them after its acquire load of that word, an
order the model takes as given. The monitor takes after one look at an outside word, where the
code waits for a streak of them, so every take the code makes is one the model makes. The shard is
handed on once; B's task makes one poll with one `with` and no nested `block_on`, as nobody
watches B's fresh slot. The making of the value on its first use, and its initializer using it
(`Missing::Making`), are not modelled.

## The task a long poll is reported for

`longpoll` (`tla/longpoll/LongPoll.tla`) checks the task the monitor names when a poll runs past
the handoff threshold (`Builder::on_long_poll`): the notes a runtime with the hook set wraps
around its poll hooks (`compose`, `begin` and `end` in `src/rt/notes.rs`), the slot's task
(`Slot::note_task` and `Slot::task` in `src/rt/handoff/slot.rs`), the monitor's tick loop and
`report_long` (`run` in `src/rt/handoff/monitor.rs`), and the runner's polls and calls into the
runtime (`poll` and `current` in `src/rt/context.rs`, `Shard::block_on_erased` in `src/rt/shard/run.rs`,
the order of a task's run in `src/rt/task/raw.rs`). A poll goes out of the shard with a new epoch;
a task's poll then notes its task in the slot, keeping the one it replaced on the thread's stack,
and puts that one back at its end, before it comes back in; a `block_on` future's poll notes
nothing. Polls nest: a task's code may call `block_on`, whose loop polls its future first and then
other tasks and the future again, and a call into the runtime goes out again with the poll's own
word when it returns. The monitor reads the word each tick, and for a word read `Streak` times in a
row while outside, other than the last one it reported, it reads the slot's task, reads the word
again, and calls the hook with the task unless it is 0 or the word changed meanwhile (the long
poll ended).

| property | what it says |
|----------|--------------|
| `ReportedIsOnStack` | the hook is called only with a task whose poll is on the runner's stack when the monitor reads it, never one whose poll ended |
| `NamesInnermostNoted` | the task read for a report is the innermost one whose begin ran and whose end has not: the poll the runner is in, or, for a `block_on` future, the task whose poll encloses it; 0 only when no task is noted |
| `OncePerPoll` | the hook is called at most once for a poll (checked where polls do not nest; see below) |
| `NoNewerName` | the hook never names the task of a poll that began after the long one (checked where polls do not nest; see below) |
| `SlotTracksStack` | the lemma under the first two: the slot names the innermost noted task at every moment |

The 13 configurations, listed with their expected result in `tla/longpoll/EXPECTED.txt` (each
`.cfg` says in its first lines what it checks, and why its size is enough):

- **3 that must pass.** Three polls one after the other, each calling into the runtime at will,
  with every property (`G_flat`); a task's poll calling `block_on`, whose loop polls its future
  and a task, four polls with calls into the runtime (`G_nested`); three levels in five polls, a
  `block_on` in a task polled by a `block_on`'s loop or in a `block_on` future (`G_deep`). The last
  two check every property but `OncePerPoll` and `NoNewerName`.
- **6 mutations that must fail.** An `end` that leaves the slot naming its task (`M_end_keeps`)
  gets the ended poll reported for the next one, breaking `ReportedIsOnStack`; a `begin` that keeps
  no stack, so every `end` puts 0 back (`M_no_stack`, which stands for an `end` that writes 0 too),
  loses the enclosing task once a nested task's poll ended, breaking `NamesInnermostNoted`; one
  saved task instead of a stack (`M_one_cell`) makes the outer `end` put the outer task itself
  back, reported once its poll ended, breaking `ReportedIsOnStack`; a monitor that does not
  remember the word it reported (`M_no_memory`) reports a long poll at every streak, breaking
  `OncePerPoll`; a hook called with 0 (`M_report_zero`) breaks `ReportedIsOnStack`; a monitor that
  does not read the word again after the task (`M_no_reread`) names the next poll's task when the
  long poll ends between its two reads, breaking `NoNewerName`.
- **4 witnesses that must fail.** A report naming a task polled by a `block_on`'s loop inside
  another task's poll; one naming the enclosing task while its `block_on` future is polled; one
  naming a task whose poll began and ended inside the long one between the monitor's two reads of
  the word (`W_newer_nested`); and one poll reported twice (`W_twice_after_nesting`).

The last two are what the code allows, as the docs of `on_long_poll` say. The second read of the
word sees a long poll that ended, but not a nested poll that began and ended within it, whose
task the slot named for a moment. And the monitor remembers only the last word it reported: a task's poll is reported long, then a `block_on`
future inside it is reported too (naming the same task), and once the `block_on` returns the
task's own word comes back, no longer the last one reported, so the poll is reported a second
time. That needs the takes at both stretches to fail (the runner coming back just as the monitor
takes, or the heavy fence failing; a take that succeeds ends the watch of the slot), but it means
`OncePerPoll` holds only while no poll nested in a long one is reported.

What the model leaves out. A task's id is its poll's epoch, so a note left from an ended poll is
caught even where the same task polled again would make it look right. The worker loop's own
future (which notes nothing and returns at once) and the user's own poll hooks (which run outside
the notes) are not modelled. The take attempt between the read of the task and the call is left
out: the hook gets the task read whatever the take does, and a take that succeeds only ends the
watch of the slot (the next runner's fresh slot, with the reported word forgotten, is the same
story from the start), so letting
every take fail sees every read a slot can see. Every step is sequentially consistent: the read of
the word is an acquire paired with the release of `go_out`, so the read of the task after it sees
no value older than the one the slot had when that word was written, which the interleavings
cover. A word whose poll came back is never written again, and the model forgets the monitor's
memory of it, which merges states that behave alike.

## A runtime's settings and the default runtime

`builder` (`tla/builder/Builder.tla`) checks how a runtime's settings are checked and how the
process default runtime is started: the setters, which only record their value
(`src/rt/runtime/builder.rs`, `knobs.rs`, `cores.rs`); `Builder::validate`, which checks every
setting in one place in a fixed order and refuses the first that does not fit with `InvalidInput`
naming it, `IoUringConfiguration::validate` (`src/config.rs`) and the check of a list of cores
among its checks; `Builder::worker_count` and the capacity `build` gives the workers;
`build_global`, which looks at the default first, builds, then sets it; `init_with_config` and
`GlobalExecutorConfig::builder` (`src/compat.rs`); and `try_default`
(`src/rt/runtime/fallible.rs`), which starts the default for the free functions. Each setting
takes a few values, each standing for every value on its side of the setting's bounds. Each
setter's documentation is written down as the spec (which settings are out of range, which do not
fit together, the workers a runtime starts with), and the code's checks are held to it. Two
callers may race for the default, and the machine may refuse a build whose settings fit.

| property | what it says |
|----------|--------------|
| `SettersNeverPanic` | no setter call panics |
| `BuildOkIffValid` | a build answers Ok exactly when every setting is in range and they fit together (`max_worker_threads` not below an explicit `worker_threads`, `on_long_poll` not with `handoff_after(None)`): `InvalidInput` when one does not, and with every one fine Ok, or the machine's refusal |
| `ErrorNamesFailingSetting` | an `InvalidInput` names a setting that is in fact out of range or does not fit |
| `WorkerCount` | an Ok runtime starts with `worker_threads`, else the length of `worker_cores`, else the machine's count, either of the last two held to `max_worker_threads`; it may run `max_worker_threads` workers at most, four times its start when that is unset |
| `SecondGlobalIsAlreadyExists` | a `build_global` that finds the default running answers `AlreadyExists` and builds nothing; one that loses the race to set it answers `AlreadyExists`, its runtime dropped |
| `OneDefault` | the default, once set, is never replaced |
| `InitReportsFailure` | an `init_with_config` whose build failed for another reason than `AlreadyExists` leaves an error-level record and no default; Ok and `AlreadyExists` log nothing |
| `InitConfigFits` | the builder an executor configuration describes always fits |
| deadlock freedom (TLC's own check, on every configuration that must pass) | every call ends |

The 40 configurations, listed with their expected result in `tla/builder/EXPECTED.txt` (each
`.cfg` says in its first lines what it checks, and why its size is enough):

- **7 that must pass**, with every property and every order of setter calls, the last call
  winning: eight settings with a range or a partner (`G_ranges`); the ring settings beside a
  handoff, `on_long_poll` and the counts (`G_io`); the counts and both lists of cores
  (`G_workers`); two `build_global` calls racing (`G_global`); `init_with_config`, with every
  executor configuration, racing a `build_global` (`G_init`) or a free function's start
  (`G_init_default`); a `build_global` racing a free function's start (`G_global_default`). The
  machine may refuse in all but the first.
- **27 mutations that must fail**, one per guard. Each range check taken away (the stack size,
  nesting, blocking threads, `handoff_after`, the three knobs, the ring's queue, receive-buffer and
  buffer-size rules, an empty list of cores or one naming a core outside, `blocking_cores` not
  checked at all), `on_long_poll` accepted with `handoff_after(None)`, an unset `handoff_after`
  read as None, and the early return for receive buffers off taken away (which refuses a ring that
  fits) break `BuildOkIffValid`; the old behaviour of raising `max_worker_threads` to an explicit
  count silently, a count that ignores `worker_cores`, and one not held to `max_worker_threads`
  break `WorkerCount`; a refused `blocking_cores` named `worker_cores` breaks
  `ErrorNamesFailingSetting`; a knob setter that asserts, as they did, breaks `SettersNeverPanic`;
  `build_global` answering another error than `AlreadyExists`, building before it looks, or
  keeping the runtime that lost the race breaks `SecondGlobalIsAlreadyExists`; a set that replaces
  the default breaks `OneDefault`; `init_with_config` discarding the error, as it did, or logging
  `AlreadyExists` breaks `InitReportsFailure`.
- **6 witnesses that must fail.** Two `build_global` calls that both build, the second one
  dropped; a count held to `max_worker_threads`; a runtime with no worker; an init that logs; a
  refusal while two settings fail at once; a buffer size out of range accepted with receive buffers
  off.

What the model leaves out. Settings whose every value is accepted (names, keep-alive, pinning, the
spawn margin, the seed, the hooks other than `on_long_poll`, the backend, which only the machine
may refuse); `io_buffer_cap`, which a worker checks against its ring's buffers when it starts; and
the environment variables (`NUCLEI_BACKEND`, the executor configuration's own). The process may
run on every core of the machine. The lock that lets one free function start the default at a
time is not modelled (one caller makes that start here). The spec is written from each setter's
documentation, and most of the code's checks agree with it by construction: the mutations are what
shows each check is needed and in its place.

## A runtime's drop and its monitor

`teardown` (`tla/teardown/Teardown.tla`) checks a runtime's drop while its monitor may still take
a shard and hand it on, and the end of every task as the runtime closes (`Runtime::drop`,
`stop_and_join`, `join` and `join_detached` in `src/rt/runtime.rs`; `stop_all`, `take_monitor`,
`take_threads`, `runner`, `run_shard`, `finish_home` and `finish_taken` in `src/rt/workers.rs`;
the task lists in `src/rt/task/list.rs`; `Shard::go` in `src/rt/shard/going.rs`;
`Home::cancel_all` in `src/rt/handoff/home.rs`; `run`, `take`, `give`, `let_go`, `close` and
`wait_for_shard` in `src/rt/handoff/monitor.rs`). The monitor's loop looks at the close only at
its head, so a pass under way as the close comes may still take a shard from a thread blocked in
one poll and start a runner for it. The drop took its list of threads first: it then waited on the
thread blocked in the taken poll (which may never return), and never joined the runner it started.
It joins the monitor's thread first, and takes the list after: every thread started but one
detached by then, and never the dropping thread's own (a runtime dropped in one of its own tasks
joined itself, a failed join that panics, or a wait for good on Windows); the detached one it waits
for only until its deadline (the timeout given, or the default bound), and says so if it is still
in that poll then. A spare that saw the close and left may still be on the queue for the last
pass's hand-off, whose reference to it is then the last: it is let go of inside the runtime. Every
task is on a list: a task of a shard, whose future may go to any thread, on its shard's once its
first poll returned pending (before that it is a runnable in the shard's queue); a task bound to a
thread on its home's. The runner of a shard, as the shard stops, drops what the shard's queues hold
and walks its list, cancelling each task there, before it lets go of the shard, and the shard's last
holder does the same as it goes; each runner, done with its home at the close, walks the home's
list and cancels each bound task on its own thread, waiting for a wake already on its way until its
runnable lands, or the deadline, after which what is left is said and counted. Before the lists, a
task neither queued nor woken was left live for good, its handle never resolved, and a bound task's
runnable left in a shard's queue was dropped by whichever thread held the shard last. 18
configurations: 4 that must pass (the drop on a user's thread and on a runner of the runtime's own:
`JoinsNoDetached`, `StartedJoined`, `NoSelfJoin`, `LastDropInRuntime`, `DropDropsTasks`,
`LeftReported`, `ShardSettled`, `HomeSettled`, `LeftSaid`, `DroppedOnHome`, `DropReturns`, `AllEnd`
and no deadlock; a detached thread that may never return, `T_detached_last_ref`, and the close's
walk of the home, `T_close_cancels`), 10 mutations (the list taken while the monitor runs,
breaking `JoinsNoDetached` and, run again, `StartedJoined`; a detached thread kept in the list,
breaking `JoinsNoDetached`; the dropping thread's own kept, breaking `NoSelfJoin`; a spare that
parks before its first look at the close, a deadlock; a popped spare dropped plainly, breaking
`LastDropInRuntime`; nothing dropped or walked at the close, as before, breaking `HomeSettled`; a
task left out of its shard's list, breaking `ShardSettled`; a runner that lets go of its shard
without dropping its queues, so the last holder drops a bound task on another thread, breaking
`DroppedOnHome`; the wait for a detached thread with no deadline, breaking `DropReturnsOrBlocked`),
and 4 witnesses (a take after the close; a gift to a spare that had left; the drop saying it left
a thread in its taken poll; a home's walk that waits for a wake on its way).

`tla/teardown/Join.tla`, in the same family, checks the wait of `Runtime::shutdown_timeout`
(`stop_and_join` and `join`, and `Exit` in `src/rt/workers.rs`): every runtime thread sends its
exit message, naming itself, just before it reads as finished, and threads outside the list (a
detached one, one that exited earlier) send theirs too. The wait took one message for each thread
not finished as it reached it, whoever sent it, and returned while a worker still ran. It waits,
for the monitor and then for the workers, until each listed thread read as finished or its
message came (one that came during the monitor's wait counts too), messages only waking it, or
until the deadline. 5 configurations: one that must pass (`WaitsForAll`, `Returns` with a deadline
that may never pass), 3 mutations (today's count of messages, breaking `WaitsForAll`; a message
counting for nothing, and the monitor's messages forgotten, each a wait for good, breaking
`Returns`), and a witness (a message received before its thread reads as finished).

`tla/teardown/Grow.tla`, in the same family, checks a worker a task starts as the runtime drops
(`start_one`, `spawn_thread`, `start_monitor`, `take_monitor` and `take_threads` in
`src/rt/workers.rs`; `stop_and_join` in `src/rt/runtime.rs`; `shutdown_background` in
`src/rt/runtime/enter.rs`). The drop stopped every shard before it took its list of threads, and a
start in between published its shard after that stop: on the list, the drop waited on its thread
for good; after the take, the thread ran on, never stopped or joined. A start now, under the
list's lock, looks at the list's close, starts its thread, puts it on the list and publishes its
shard; the take closes the list and stops every shard again, and takes a monitor a first start
began since the drop took the monitor's thread, which starts only while the list is open. 8
configurations: one that must pass (`StartedJoined`, `DropReturns`, no deadlock), 5 mutations (no
second stop, and the publish after the lock is let go, each breaking `DropReturns`; the start's
look at the close left out, the monitor's look left out, and the late monitor left untaken, each
breaking `StartedJoined`), and 2 witnesses (a publish between the stop and the take; a start that
finds the list closed).

## Who edits a shard's list of tasks

`listowner` (`tla/listowner/ListOwner.tla`, `lean/Nuclei/ListOwner.lean`) checks who may edit a
shard's intrusive list of tasks when the monitor takes the shard from a thread that is in a task's
poll (`Sched::list` and `Sched::unlist` in `src/rt/sched.rs`; `run_task_watched` in
`src/rt/context.rs`; `TaskList` in `src/rt/task/list.rs`; `ListOp` in `src/rt/shard/list_op.rs`;
`IoOp::List`, `IoOp::gone` and `Shard::apply_list_ops` in `src/rt/shard.rs`; `Shard::end_tasks`
and `Shard::go`). The list has no atomics, so only the shard's runner may edit it. The thread in
the poll comes back into the shard (a bracket) for its edit: if the shard is still its own it edits
the list itself, and if the shard was taken it posts the edit, with a reference to the task, to
the shard's existing mailbox of registration changes, which the owner applies where it applies
those and before it walks the list as the shard goes. A posted listing links only a task that is
open and not listed (a task the owner polled to its end meanwhile is not linked), and a posted
unlisting unlinks only a listed task. An edit still in the mailbox as the shard goes, or posted
after it, is let go of with the rest of the mailbox, and a listing then cancels its task at once.
A task's runnable dropped on a thread that is not the owner decides nothing from the task's links: it posts an unlisting unconditionally (the model's `M_foreign_reads` configuration, which posts only after seeing the task listed, breaks `NoDeadListed`), and the links' writes and the reads of other threads are relaxed atomics. Before, the thread edited the list from inside a window in which the new owner edited it too: two
threads wrote the same links, which showed as a null link in a debug build and as a crash or a
task lost for good in a release build. 7 configurations: 2 that must pass (a first pending and a
ready of a listed task, each with the take at any moment: `OwnerOnly`, `NoUseAfterFree`,
`NoDangling`, `NoDoubleLink`, `NoDeadListed`, `NoneLost`) and 6 mutations (the edit made anyway, breaking
`OwnerOnly`; the edit dropped, breaking `NoneLost`; the post without a reference to the task,
breaking `NoDangling`; a posted listing of a task that is listed already, breaking `NoDoubleLink`;
a posted listing of a task that ended, breaking `NoDangling`; an unlisting posted only if the task looked listed, breaking `NoDeadListed`). `lean/Nuclei/ListOwner.lean` proves
that edits of different tasks commute, so an edit posted and applied after the owner's edits of
other tasks leaves the list as making it at once would have.

## The runtime a nested `block_on` runs its tasks under

`nested` (`tla/nested/Nested.tla`) checks which runtime the code on a thread sees as current, and
whose timer wheels are in place, while one runtime's `block_on` runs nested on the shard of
another (`block_on_here`, `current`, `with_clock` and `spawn` in `src/rt/runtime.rs`;
`Shard::block_on_nested`, `Shard::serving`, `Shard::block_on_foreign`, `poll_inside`, `Aside`,
`side_for` and `Frame` in `src/rt/shard/foreign.rs`; `set_runtime` and `RuntimeSet` in
`src/rt/context.rs`; `Runtime::enter` and `worker_index` in `src/rt/runtime/enter.rs`). The shard
serves one runtime: the one it is a worker of, or, for a thread's own shard, the one whose
outermost `block_on` runs it. A nested `block_on` first puts aside the wheels of a future whose
poll it was called from, so the served runtime's are in place for its loop. A nested `block_on` of
any runtime but the served one is a foreign frame: the shard's loop inside it runs, and polls the
shard's tasks, with the served runtime current, and each poll of the frame's future with the
frame's own runtime current and its wheels in place (those of an earlier frame of the same
runtime if one is still nested, else a set of its own), both put back after the poll; a panic puts
back what each guard found as it unwinds. Before, the nested call set its runtime current for the
whole call, so the shard's own tasks polled inside it spawned onto, and read the clock of, the
other runtime; the first wheel-per-runtime change took a frame as foreign by the runtime the call
found, which an enter guard, or a third runtime's `block_on` inside a foreign future, gets wrong,
and left a future's wheels in place for a frame nested in its poll. A task another runtime with
no worker placed on the shard (a visitor) runs wrapped, each poll and its drop with its own
runtime current. The model runs any nesting of three runtimes' `block_on` with enter guards,
visitors, timers and panics between them, on one shard. 12 configurations: one that must pass
(`LoopSeesOwn`, `TaskSeesOwn`, `FutureSeesOwn`, `EnterSeesIt`, `LoopWheelsOwn`, `FutureWheelsOwn`,
`NoTimerLost`), 7 mutations (no foreign frame at all, as before, and the decision by the runtime
the call found, each breaking `LoopSeesOwn`; the loop's runtime not put back after a pending poll
of the future, breaking `LoopSeesOwn`; the future polled under the loop's runtime, breaking
`FutureSeesOwn`; a future's wheels left in place for a frame nested in its poll, breaking
`LoopWheelsOwn`; a frame of a runtime already nested making wheels of its own, which go with its
timers while the earlier frame still runs, breaking `NoTimerLost`; a visitor polled unwrapped,
breaking `TaskSeesOwn`), and 4 witnesses (a foreign frame inside a foreign frame's future; a panic
that unwinds through a foreign frame and is caught by a task's poll below it; a frame sharing an
earlier frame's wheels; and a limit: a visitor's sleeps wait in the shard's wheels, even while a
frame of its runtime holds that runtime's, `VisitorWheelsOwn` broken). How each set of wheels
fires by its runtime's clock is `tla/clock/OneWheel.tla`'s. The code this model checks lands with the
wheel-per-runtime change of the sync work, whose `src/rt/shard/foreign.rs` it extends; on a tree
without it the shard's tasks polled inside another runtime's nested `block_on` still see that
runtime, as `M_no_switch` shows.

## A thread hook that panics

`hooks` (`tla/hooks/Hooks.tla`) checks the hooks a runner thread calls (`ThreadHooks::started`,
`parked` and `unparked`, `call_caught` and `Stopping` in `src/rt/tuning.rs`; `runner` in
`src/rt/workers.rs`; the park of `Shard::run_loop` in `src/rt/shard/run.rs`): a runner holding a
shard's only strong reference (the monitor's gift, or a worker's first run) calls the start hook,
runs what the shard queues, and parks with the park hook, then the unpark hook. A hook's panic
used to leave `runner`, and the shard went with its tasks while the runtime ran; it is caught
where the hook is called, once the panic hook reported it, and the thread goes on. Before the
runner exists, the monitor names its thread (`spawn_runner`, `name_caught`) with the gift handed
to it: a panic of the name function left the monitor's `give`, the gift and the monitor's thread
with it; it is caught, and the runner takes the default name. 6 configurations: one that must pass
(every hook call and the name able to panic: `NoLoss`, `RunOnce`, `AllRan`), 4 mutations (the
name's and the start, park and unpark hooks' panics left uncaught, each breaking `NoLoss`), and a
witness (a caught panic). A blocking-pool thread's start hook and name are `tla/pool/Start.tla`'s.

## More sync and time models

Each family below has GREEN configurations and a RED one per guard, listed in its
`EXPECTED.txt`; each `.tla` header names the Rust it stands for.

- **`tla/atomicwaker`**: the waker cell's register, displacing register and take. A
  registration that found the cell in use, or that a wake met, has its own waker woken
  (`SelfWoken`); a displacing registration wakes the waker it replaced, even when a wake met it;
  a take only ever lowers its own bit, so its `fetch_and` is the same as a store. A clone that
  panics while the cell is held gives it back (`A_clone_panics`, `A_clone_panics_displacing`;
  `M_clone_unguarded` leaves it registering for good and breaks `Recovers`).
- **`tla/coop`** also runs `WakePanics`: the refusal's wake of the hot task panics, and the
  permit it took must already be back (`C_acq_panic`; `M_wake_before_give_back` breaks
  `Conservation`).
- **`tla/mpsc/Stash.tla`**: a receive whose release unwinds puts its value in the receiver's
  stash, and the next receive returns it first and releases nothing (`ST_safe`, `ST_panics`);
  `M_pop_lost` drops the value (`NoValueLost`) and `M_stash_released_again` releases its slot
  twice (`SlotsConserved`).
- **`tla/localchan`** adds the re-entrant clone (a waker's clone that sends, closes or drops
  the last sender, then a look again: `LC_reentrant`, `LC_reentrant_closed`, `LO_reentrant`,
  `LO_reentrant_park`) and the panicking steps (`LC_close_panic`, `LC_recv_panic`; `MLC_no_relook`,
  `MLC_closed_no_relook`, `MLO_no_relook`, `MLC_close_stops_at_panic`, `MLC_pop_lost` fail).
- **`tla/localsemaphore`** adds the re-entrant join after a clone (`L_reentrant`;
  `M_join_after_clone` fails `NoIdleFront`) and a serve loop with a panicking waker
  (`L_serve_panic`; `M_serve_stops_at_panic` fails `NoIdleFront`).
- **`tla/timer/FireLoop.tla`**: the fire loop wakes every due timer when a waker panics, a
  worker's own loop catches and logs the panic and runs on, and `time::advance` hands it to its
  task (`FL_loop`, `FL_task`; `MFL_drop_on_panic` fails `DueWoken`, `MFL_run_loop_uncaught` fails
  `ShardRunsOn`).
- **`tla/stall`** also checks the frozen frames: a frame that opens makes the blocking waits
  under it give up their place and ask again at the back (`N_nested_frames`, `N_nested_three`;
  `M_no_freeze` leaves both waiting with the lock free).
- **`tla/reentrant`** also checks the sibling wake: an owner's entry wakes its other queued
  requests (`L_join_young_first`; `M_no_sibling_wake` fails `AllOwnersEnd`).
- **`tla/semaphore`**: `M_handoff_keeps_withdrawn` keeps a withdrawn node's share and fails
  `Conservation`.
- **`tla/localchan`**: the single-shard bounded channel (`LocalChan.tla`: slots, reservations,
  `closed()`, the receiver's end only with no slot reserved) and one-shot channel
  (`LocalOneshot.tla`), one task step at a time.
- **`tla/oncecell/SetOnce.tla`**: `SetOnce`'s set (publish, then the event) and wait (look,
  wait for the event, look again); `M_close_before_publish` is the once-cell's own order.
- **`tla/watch`** also runs `send_replace` (published before the clone, which may panic),
  `wait_for`, `subscribe` and the sender's clone.
- **`tla/broadcast/BroadcastWait.tla`**: a receive's `Notified` made before its look, the
  closed flag read before the tail, `Sender::closed` and the last receiver's wake, and
  `subscribe`.
- **`tla/notify`** now passes in the code's order (expiry from the front, arrivals checked one
  by one, withdrawn nodes swept only now and then, QUEUED cleared only with the list empty) and
  runs two notifiers at once.
- **`tla/unbounded`**: see the channel above.
- **`tla/waiter/WakeList.tla`**: a pass's wake list, its walk and the `WakeRest` that wakes
  the rest after a waker panics; `Waiter.tla`'s cancel no longer takes an owed mark back, as
  `Wait::cancel` never does.
- **`tla/blocking`**: a blocking wait's park loop on a plain thread, and wasm32's error for a
  wait that would park its only thread. Before each park the thread submits what its polls
  retired to kovan (`SleepsHoldingNothing`, mutation `no_flush`). The deadline wait under every
  `blocking_recv_deadline` (`block_on_until`) answers None only past the deadline (`NeverEarly`,
  mutation `early_timeout`) and only right after a poll that followed the last park
  (`FinalPoll`, mutation `no_final_poll`); `lean/Nuclei/Deadline.lean` proves its decision after
  a pending poll: a timeout never before the deadline (`timeout_not_early`), a park that lasts
  more than nothing and ends at the deadline at the latest (`park_within`), a park before it
  (`parks_before`). 9 configurations: 4 that must pass, 5 mutations.
- **`tla/wheel`**: the timer wheel as a data structure, shrunk to two slots and two levels:
  placement, the advance and its cascade, the span's edge, and keys whose generation keeps a
  stale removal off the entry's next timer (the generation is unbounded here: its `u32` wrap is
  a stated ceiling).
- **`tla/interval`** and **`tla/timeout`**: an interval's three ways to treat a late tick and
  a deadline past the clock's range, and a timeout's race of its future against its sleep.
- **`tla/timer`** also checks a post against a shard that stopped (the fence between the push
  and the look at `stopped`) and a drop's cancel against an orphan; **`tla/clock`** adds a
  guest joining while a jump is decided (`ClockJoin.tla`).
- **`tla/clock/LateJoin.tla`**: a design the code does not have: a pause from a task joins every
  own shard marked as visiting the runtime, under the clock's advance claim, and takes back a
  join whose thread left (`LJ_join`, `LJ_leave`; `M_no_visit_mark`, `M_no_join_recheck`,
  `M_pause_unclaimed` each break it). The mark costs instructions on every outermost `block_on`,
  so the code is `M_no_late_join`, which fails `ClockNeverPassesArmed`: a pause made in a spawned
  task does not count a thread already inside the runtime's `block_on`. The witness
  `W_join_at_look` shows a join at the thread's next timer look, which costs nothing, is not
  enough.
- **`tla/clock/ForeignArm.tla`**: a sleep armed from a thread outside the runtime counts itself
  in flight and waits for a jump being decided before it looks at the clock and posts
  (`FA_protocol`; `M_no_in_flight`, `M_no_wait_advance_foreign` fail `ForeignNeverPassed`).
- **`tla/timer/Undriven.tla`**: a design the code does not have, as it needs LateJoin's mark: a
  sleep polled where no worker takes tasks goes to the own shard of a thread inside the
  runtime's `block_on`, and a leaving thread hands its remote timers back (`U_visitor`;
  `M_leave_keeps_timers` breaks it). The code is `M_own_fallback`, which fails `SleepEnds`.
- **`tla/clock/OneWheel.tla`**: a wheel per runtime on a shard, so a nested `block_on` of
  another runtime with a paused clock cannot fire the outer runtime's sleep early
  (`OW_wheels`; `M_one_wheel`, the code before `Shard::block_on_foreign`, fails `NeverEarly`).
- **`tla/reentrant/ReentrantRaw.tla`**: a nested read never queues behind the plain lock's
  owed handoff, and a dropped read's share goes back.
- **`tla/rwlock`** adds a dropped upgrade, a dropped upgradable read, the reader bound, an
  upgrade with a queued writer and a downgrade held until a reader joins it; **`tla/semaphore`**
  adds the close with an owed waiter, a dropped weighted wait and a sweep that runs only now
  and then; **`tla/mpsc`** adds a sender that holds its handle, so the idle wake of a closed
  channel is checked on its own.

## What is not checked

- **Sizes beyond the configurations.** TLC checks every order of steps, but only for the
  programs the configurations set: at most two slots, two senders with at most two operations
  each, and a receiver with at most three operations. Larger cases are not checked by TLA+.
  Lean covers every size, but only one whole operation at a time.
- **The message queue.** The TLA+ model treats it as a sequence of cells in claim order, each
  claimed by a send before it is written, so `PerSenderOrder` is proved for a queue that hands
  cells out in claim order: the ring's (src/sync/mpsc/queue/ring.rs), checked in `tla/chanring`.
  A channel past the ring's size uses the radix queue (src/sync/mpsc/queue/radix.rs), whose
  receiver may take a written cell ahead of a stalled one; `tla/radix` checks that take-ahead
  and that each sender's order survives it.
- **The receiver's waker cell.** The TLA+ model treats it as one flag that a wake empties; its
  own handshake is covered by the loom models.
- **Memory ordering.** A TLA+ step is atomic and seen by every thread at once. Whether the
  orderings the Rust code gives its atomics are strong enough is what the loom models check,
  for small cases; neither TLA+ nor Lean says anything about it.
- **The rest of the channel.** `tla/unbounded` checks the unbounded channel's admission,
  senders, clone, weak upgrade, `Chan::pop` with its second look, `recv_many`, `try_recv` and
  the receiver's drop, on the `Chan` code the bounded channel shares. `Sender::closed` (an
  `Event`), the waiter nodes' recycling (`tla/waiter`) and the destructors of values are not
  in the bounded channel's model.
- **The newer families' abstractions.** The signal model leaves out the handler's
  async-signal-safety and its errno (code review and the signal tests' part); the process
  models abstract the kernel's reap to one step; the port model abstracts Windows'
  refusal to rebind a handle with operations out to a bind that fails while any are; the
  broadcast model leaves the wake to `Notify` (checked with the sync primitives) and the
  reclamation of nodes to kovan; the close models take a linger's time and a connect's pause
  as steps that may come at any moment. A receive a completion port filled before a shutdown
  of the reading half, whose bytes a read after the shut may still return on Windows, is
  `ShutRead`'s witness `W_port_filled`: it is not fixed.
- **How soon.** `Termination` says every waiter is eventually served under weak fairness; it
  says nothing about how long that takes, and nothing about a thread the scheduler stops for
  good.
- **A waiter that is never polled again.** Every sync model but `stall` makes each waiter a fair
  process. The code does not promise that a queued future is polled again (a `join!` branch
  while its task blocks, a forgotten future, a leaked bound task); `stall` shows the queue behind
  such a waiter waiting for good, which is left for a decision, not checked as fixed. A nested
  blocking frame under another is fixed and checked there: the frame that opens makes the waits
  under it give up their place.

## A shard's parked and busy time

`busy` (`tla/busy/Busy.tla`, `lean/Nuclei/Busy.lean`) checks how a shard tells `stats` how long
it has been parked (`src/rt/counters.rs`: `Counters::park_began`, `Counters::park_ended`,
`Counters::read`, `Parked::encode`, `Parked::decode`; the run loop and `Shard::turn` in
`src/rt/shard/run.rs`). The time is one word: awake, the time parked in all; parked, the park's
start less the time parked before it, with a flag. A reader on any thread loads the word once and
decodes it with its own clock, so a shard asleep for a minute reads as a minute parked without
waking to say so. The model has the shard park and wake while a reader reads at any moment, and
checks that every read is within the truth: `NeverBelow` (a read counts at least the parked time the
shard had when it loaded the word: a sleeping shard is never read as busy) and `NeverAboveGap`
(it counts at most that plus the time between its load and its clock read: a busy shard is never
read as asleep). The shard also publishes its counts inside the park, on its way into the kernel
(`Counters::publish`), and that publish leaves a parked word as it is. 4 configurations: 1 that
must pass (`B_safe`); and 3 mutations, each of which must break a property: a park that does not
store the word (the code of 0.5.4), so the sleeping shard reads as busy, breaks `NeverBelow`; a
wake that does not store the word, so the running time after it counts as parked, breaks
`NeverAboveGap`; a publish inside the park that stores the total over the parked word breaks
`NeverBelow` again. `lean/Nuclei/Busy.lean` proves for every
clock reading that a running word decodes to its total (`decode_ran`), that a parked word decodes
to the time parked before plus the park so far (`decode_parks`), that no decoded value passes the
reader's clock (`decode_parks_le`), and that a wake continues from the same total
(`wake_continues`). The unit tests in `src/rt/counters/tests.rs` check the encoding over random
words, an idle one-worker runtime (busy stays still while parked grows with the clock) and a
shard driven by hand counting the park of its turn.
