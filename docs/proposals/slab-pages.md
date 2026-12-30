# Proposal: slab pages (smaller initial slabs for the small classes)

Status: built (milestones 1 to 3 and the medium tier's 64 KiB slabs); the
implementation departs from this text where section 9 says. The rest is
the proposal as it was accepted; `docs/design.md` describes the allocator,
and its sections are cited as "design N.M".

The measurements of 1.1 were taken with the Redis harness of #597
(`contrib/redis`, `tests/consumers/redis-build.sh`), and the validation
of 6 un-skips tests in it. They also use the cache GC from defrag hints
and `epoch` writes, #576.

## 1. Problem

A small class (quantum to 448 bytes) allocates 64 KiB slabs (design 3).
Whatever its live data, a class in use holds at least one whole slab, and
a slab returns memory only when every slot in it is free (`Empty`, then
`Purged`, design 8). Two patterns turn that into memory the program cannot
get back, and that Redis's active defragmenter cannot reduce:

1. **One slab per class in use.** A class with a handful of long-lived
   objects keeps one 64 KiB slab: 2048 B with 1 live slot of 32, 192 B
   with 7 of 341, 96 B with 12 of 682. The defrag hint correctly refuses
   every move (the slab is the class's only one, design 13.5).
2. **Survivors spread over many slabs.** A few hundred long-lived small
   objects allocated among bulk data that is later freed end up a dozen
   or two per slab, and the slab never empties: 550 to 1000 live 24- and
   32-byte objects held 21 to 38 slabs at 1 to 5% occupancy. jemalloc's
   bins have the same scatter, but its one-page slabs empty and are
   released as the survivors die; a 64 KiB slab with 20 to 30 survivors
   almost never does.

Redis counts the free slots of every slab as fragmentation (`(nregs *
curslabs - curregs) * size` per bin, `zmalloc_get_frag_smallbins`). The
floor therefore stays in its figure, and whenever
`active-defrag-ignore-bytes` is below it the defragmenter rescans the
keyspace forever without moving anything: 557 million hint misses in 40 s
in one run. Eight active-defrag tests in Redis 8.10.3's
`unit/memefficiency` fail on it, and `tests/consumers/redis-build.sh`
skips them.

### 1.1 Measurements

One-host diagnostic runs on x86_64, not cb numbers: Redis 8.10.3 with
`contrib/redis`, challoc main plus #576, quantum 8; stock Redis with its
bundled jemalloc as the reference. Each run dumped `MEMORY MALLOC-STATS`
after defrag settled. In a scratch build, the report also counted, per
class, the 4 KiB pages of the non-empty slabs that hold at least one set
slot bit (live or cached). "Closed" below means every page with no set
bit given back, and the slots inside it removed from Redis's figure.

| Point | challoc arena 0 floor | of which single-slab classes | with all-free pages closed | jemalloc |
|---|---|---|---|---|
| Fresh server, "eval scripts" pattern | 1379 KB | 908 KB (20 classes) | 175 KB | 791 KB (arena 0) |
| Whole test file, 22 of 33 settle points | 0.99 to 3.9 MB | 0.55 to 1.08 MB | 57 to 679 KB at 21 points, 1.86 MB at one | median 735 KB, 90th percentile 2.2 MB (Redis's figure, 45 points) |

The other 11 settle points followed tests that failed and left their data
(about 25 MB), so they say nothing about the floor. Two observations
decide the design:

- **The live slots are low in each slab.** In every single-slab class the
  live and cached slots sat in the first 1 to 4 of 16 pages, because
  claims take the lowest clear bits (design 4, 5). Closing the rest takes
  each such class from 50 to 62 KB to 0 to 4 KB.
- **Survivors leave most pages empty too.** In the multi-slab classes,
  closing all-free pages removed 74 to 95% of the free space at 20 of 22
  points (2.0 MB to 159 KB, 3.3 MB to 324 KB, ...). It removed 48% and
  26% at the other two; at the latter (2.4 MB to 1.8 MB), the survivors
  sat on most pages.

## 2. Why not smaller slabs

- **16 KiB slabs for every class were tried and dropped** (design 3).
  They doubled the per-slab refill and flush work and halved
  `xmalloc-test`.
- **A per-class or variable slab size changes everything keyed on it.**
  That covers the slab and slot arithmetic of the `free` and `sdallocx`
  fast paths, the bitmap's `slab_bits`, the dense descriptor array, the
  group hand-out (design 4) and the commit runs (design 5).
- **A smaller first slab alone would not hold.** A refill claims up to
  `cap / 2` slots at once (design 6.4), 500 for most small classes at
  Redis's cache size. The lone 96-byte class above had been refilled 500
  slots and kept 12. Its first refill would already have grown it to the
  full slab. The memory comes back only if pages are returned after the
  cache GC gives the slots back.

So the proposal keeps the 64 KiB slab, its address arithmetic, its bitmap
and its descriptor. It manages the slab's memory a page at a time:
- a fresh slab opens only the pages its first claim needs (the "smaller
  initial slab");
- a slab opens more pages as claims need them;
- a page whose slots are all free closes, and its memory is discarded.

## 3. Design

### 3.1 Scope

The scope is classes whose slab is larger than the page: the small tier,
quantum to 448 bytes, at 64 KiB slabs. That's 16 pages on 4 KiB-page
kernels and 4 pages on 16 KiB pages. Out of scope:
- 64 KiB-page kernels, where the slab is the page (design 3);
- the 512..1024 classes, already 4 to 16 KiB slabs;
- the medium tier, as a follow-up (8).

### 3.2 State

- **`open: AtomicU16` per slab**, the open pages, bit `p` for page `p`. It
  is authoritative: a slot is available to a claim only if its page is
  open. It fits in the descriptor's spare bytes: these classes'
  descriptor stride is 32 or 64 bytes around the 16-byte header
  (`slab::strides_of`). Next to it is `pages_dirty_at: u64`, when the
  slab last got a closable page.
- **A closed page's slots keep their bitmap bits clear,** as a free slot's
  are. The `free` check therefore stays exact: a free into a closed page
  finds a clear bit and aborts at the call, as a free of any slot no
  cache holds does today (design 6.3, `docs/hardening.md`). So do
  `malloc_usable_size`, `realloc` and `sallocx`, which test the same bit.
  Nothing ever sets a bit on the allocator's behalf.
- **Slots that straddle a page boundary** (48, 80, 96, ..., 448 bytes):
  - a slot is open when every page it overlaps is open;
  - the class table gains, per page, the range of slots overlapping it,
    16 pairs of `u16`, computed at init with the rest of the geometry
    (`layout::adopt_page_geometry`);
  - `open_slots(mask, w)`, the open slots of bitmap word `w` under a
    mask, is computed from those ranges.
- **The partial set's meaning narrows** to slabs with a clear bit on an
  open page.
- **A new set per `(arena, class)`, `closed`:** the slabs that are
  `Active` with at least one closed page. It is a view of the same
  `SetTable` as `partial`, `empty` and `purged` (design 5).
- **`closed_slots` per class state:** the slots on the closed pages of
  `Active` slabs, the slabs `curslabs` counts. It is kept under the class
  lock, and it is the invariant `closed_slots == Σ closed_slot_count(open)
  over the class's Active slabs` (3.7). It never enters challoc's own
  `curregs`, which stays `claimed - released` (3.6). Closed slots' bits
  are clear, so no claim counted them.

### 3.3 Opening (the smaller initial slab)

- **The selection order of design 5 gains one step.** It becomes:
  1. the lowest partial slab (a clear slot on an open page);
  2. else the lowest slab in `closed`, whose lowest closed pages are
     opened for the batch;
  3. else the lowest `Empty` slab, then `Purged`, then `Fresh`.

  Filling a slab's pages before taking a higher slab keeps address-ordered
  first fit, which is what makes defragmentation converge.
- **A `Fresh` or `Purged` slab opens only the pages its first claim
  covers:** `ceil(n * size / page)`, rounded to whole straddling slots.
  The rest of `open` starts clear. A closed page that was never touched
  costs no RSS and needs no discard later.
- **Opening is a class-lock step:** `open.fetch_or(pages)` (release),
  `closed_slots` down by `closed_slot_count(old) - closed_slot_count(new)`
  (a straddling slot leaves the count only when its last closed page
  opens), and the `closed` and `partial` sets updated. The bits need no
  change; they are already clear.
- **Zero tracking.** A page that was closed by an eager discard, or never
  touched, is zero. Its slots could be reported zero exactly as a
  `Purged` slab's are, under `purge::purged_is_zero` (design 8). The
  first version does not (7.4).

### 3.4 Closing (giving pages back)

- **Candidates are found by the walk, not by releases.** A page is
  closable when every slot overlapping it is clear: neither live nor
  cached. A release stays one lock-free `fetch_and` and a `live`
  decrement (design 4), with no page test, so the flush is unchanged.
  - **Where the walk looks.** It scans the class's partial slabs from a
    cursor, a bounded number per step (64 slabs: at most a few thousand
    word loads, about a microsecond), reading each slab's words with
    plain loads.
  - **How pages age.** A page it finds closable and unstamped gets
    `pages_dirty_at` set to the walk's time. A stamped page that is no
    longer closable has its stamp cleared. The age the curve reads is
    therefore "closable since at least the stamp", measured at walk
    granularity.
  - **When the walk runs.** A class with partial slabs keeps a decay
    deadline one step ahead (`dirty_decay_ms / STEPS`, 50 ms by default),
    as a class with `Empty` slabs does now. It runs from the periodic tick
    or the background thread (design 6.4, 8.1).
- **The decay walk closes pages,** with the smootherstep curve over
  `dirty_decay_ms` applied to closable pages as it is to `Empty` slabs.
  Explicit purges and a defragmenter's hints close them too (7.1). For
  each page `p`, under the class lock and in this order:
  1. `open.fetch_and(!bit(p))` (acquire-release): `p` closes. A claim that
     reads `open` from now on takes nothing on `p`.
  2. `old = word.fetch_or(0)` (acquire-release) on each bitmap word that
     holds a slot of `p`. It is a read-modify-write, not a load, so that
     it takes a place in the word's modification order against every
     claim's `fetch_or`. If any slot of `p` is set in `old`, a claim got
     there first: `open.fetch_or(bit(p))` reopens `p`, and the walk skips
     it.
  3. Otherwise `p` joins the walk's `purge::Batch`, with adjacent pages of
     one slab merged, and is discarded.
  4. `closed_slots` goes up by `closed_slot_count(new) -
     closed_slot_count(old)`, the slots that were open and are closed now,
     so a slot that also overlaps an already closed page is not counted
     again. The slab joins `closed`.

  A refused discard (`EINVAL`, `mlock`ed pages; `ENOSYS`, a kernel
  without `madvise`) reopens `p` and keeps its age, as an `Empty` slab
  stays `Empty`. After a walk along the curve that was refused, the
  class's next one waits for `purge::DISCARD_RETRY_NS` (design 8); an
  explicit purge sets no such wait.
- **A claim checks `open` on both sides of its `fetch_or`** (the
  lock-free part of a refill, design 5):
  1. `m = open.load(acquire)`, and `want = !word & slab_mask &
     open_slots(m, w)`;
  2. `old = word.fetch_or(want)` (acquire-release); the claim got
     `got = want & !old`;
  3. `m2 = open.load(acquire)`. `got & !open_slots(m2, w)` goes straight
     back (`fetch_and`, never handed out), and the claim retries. These
     are the slots with any overlapped page closed, not only the page the
     slot starts on: a 96 B slot that spans pages `p - 1` and `p` goes
     back when either is closed.
- **Why no claimed slot is discarded.** Take a slot `s` that overlaps `p`,
  wherever it starts, that a claim got. Step 2 reads every word holding a
  slot that overlaps `p`, so `s`'s word is among them. If the claim's `fetch_or` came before the walk's step 2 in
  the word's modification order, step 2 sees `s` set and the walk skips
  `p`. If it came after, it read a value in the release sequence of the
  walk's read-modify-write, so the walk's step 1 happens before the
  claim's step 3. The claim then sees `p` closed and gives `s` back. A
  reopen of `p` needs the class lock, which the walk holds through the
  discard. So a step 3 that sees `p` open again comes after the discard,
  and so does every write to `s`.
- **Why a double free still aborts.** A stale second release of a slot on
  a closed or closing page finds its bit clear and aborts, as today: the
  walk never sets a bit, so a release cannot clear a bit the walk holds.
  A valid release during a close either comes before step 2, which then
  sees the page free, or keeps its bit set at step 2, and the walk skips
  the page.
- **The advice is the band's,** `MADV_DONTNEED` or `MADV_FREE`. A lazy
  discard clears `purged_is_zero` as it does now.
- **The `Empty`, `Purged` and reuse transitions.** Each runs under the
  class lock, as the state changes do now (design 5, 8):
  - **`Active` to `Empty`** (`live` reaches zero): the slab leaves
    `curslabs`, so its closed slots leave `closed_slots`, and the slab
    leaves `closed`. Its `open` mask is kept. Its closed pages are already
    discarded, and its purge later discards only its open pages.
  - **`Empty` to `Purged`:** every page is now discarded, so `open` is
    reset to 0, all closed.
  - **`Empty` reused** (step 3 of 3.3): the slab is `Active` again with
    the mask it kept. Its closed slots re-enter `closed_slots`, and it
    joins `closed` if any page is closed. The claim opens the pages it
    needs.
  - **`Purged` or `Fresh` reused:** `open` is 0, so the claim opens the
    pages it needs (3.3). The slab joins `closed` with the rest, and
    their slots enter `closed_slots`.

  `bin_stats` reports `curregs + closed_slots`. Both count slots of
  `curslabs` slabs only, and are disjoint, since claimed bits are set and
  closed bits clear. So the report never exceeds `curslabs * nslots`, and
  the clamp (`clamped`) stays a bookkeeping alarm.

### 3.5 Checks

- **`free` fast path: unchanged and still exact.** A closed page's slots
  have clear bits, so a free of one aborts at the call (3.2).
- **Release (flush): unchanged.** A bit that is already clear aborts
  (design 4), and that covers closed pages.
- **`live` is unchanged.** Closed slots are never live, so the
  `Empty`-at-zero rule stands.

### 3.6 Statistics

This is a deliberate difference from jemalloc's per-bin identity, and
design 13.4 must say so:

- **The `curregs` that challoc keeps** (`claimed - released`) does not
  include closed slots: their bits are clear. `allocated`, which is `Σ
  curregs * size`, is unchanged.
- **The reported `stats.arenas.<i>.bins.<j>.curregs`** is that plus
  `closed_slots`, so that Redis's and Valkey's `(nregs * curslabs -
  curregs) * size` counts only open free slots, and the floor in their
  figure falls with the memory. Reported `curregs * size` then no longer
  equals `small.allocated` bin by bin, as it does in jemalloc.
- **`active` does not count closed pages**, and neither does `resident`.
  A never-touched page never was resident, and a discarded one no longer
  is. `resident >= active >= allocated` still holds.
- **`experimental.utilization`** (Valkey's defragmenter) reports a slab's
  `nregs` as its open slots and `nfree` as its open free slots.
- **The defrag hint is unchanged.** Its average (`live * (curslabs - 1)
  <= curregs - live(slabcur)`, design 13.5) reads the kept `curregs`,
  which does not include closed slots.
- **Compaction's probe subtracts closed slots.** `ClassState::holes` is
  `curslabs * nslots - curregs`, which would count closed slots as holes;
  it becomes `curslabs * nslots - curregs - closed_slots`.
- **The report** (design 16) gains a closed-pages column in the bins
  table.

### 3.7 Concurrency and proofs

- **Claims stay lock-free.** They gain two loads of `open`, on the slow
  path. Opening and closing run under the class lock, which already
  orders every set change.
- **Verus.**
  - The claim's contract gains the open mask. A claimed slot's token
    requires every page the slot overlaps open at the claim's step 3:
    `s` is in `open_slots(m2, w)`.
  - Discarding part of an `Active` slab needs a proof that no slot of the
    discarded pages is, or will be, handed out. Its premises are the
    page's closed state under the class lock, step 2's read finding the
    page's slots clear, and every claim's step 3. That is the analogue of
    the `live == 0` premise of an `Empty` slab's purge, discharged
    against the same discard seam. The ordering argument of 3.4 is what
    the atomics' contracts must carry (the `vspec` atomic wrappers, and a
    loom or GenMC model of the walk racing a claim, like the existing
    models of the class protocol).
  - Per-page zero tracking stays out (7.4).
- **`closed_slots` cannot leak.** The class-state invariant of 3.2 joins
  the `ClassState` proofs, maintained by every transition above. A debug
  check in `bin_stats` recomputes it from the masks of the class's
  `Active` slabs, under the lock it already holds, as `live!=bits` is
  checked in the report (design 16). Unit tests drive each transition
  (close, then `Empty`, `Purged` and reuse, in each order) and compare
  the two.
- **The page-to-slot ranges** get an exhaustive `#[test]` over every
  class at every supported page size, like
  `slot_of_offset_is_exactly_the_reciprocal_check`
  (`src/layout/tests.rs`). It checks that every slot is in exactly the
  ranges of the pages it overlaps, and that `open_slots` agrees with a
  slot-by-slot computation.

## 4. Costs and risks

- **The hot set must not change.** The `malloc` and `free` fast paths
  never read `open`. `scripts/codegen-diff.sh` must show `changed 0` on
  the hot set in all four cells.
- **Refill:** one more set lookup when no partial slab exists. Two loads
  of `open` and a mask per claimed word on the lock-free claim, and the
  pages a batch needs opened in the refill's one lock hold (7.2).
- **Flush: unchanged.** Its check that a released bit is set already
  covers closed pages.
- **Decay:**
  - a scan of at most 64 partial slabs' words per class per step, about a
    microsecond, in classes with partial slabs (3.4);
  - an `madvise` per run of closed pages, batched (design 8);
  - a TLB shootdown for each `MADV_DONTNEED` in a multithreaded process.
    The curve and the `pages_dirty_at` gate bound the rate, and a churning
    class whose pages reopen within the window pays it repeatedly.
  - `MADV_DONTNEED` and `MADV_FREE` split no VMA.
- **Under `thp:always`,** discarding pages inside a huge page splits it.
  Closing is off inside `thp:always` chunks, as guard slabs are
  (design 17.1).
- **Metadata:** none new for these classes; the descriptors' spare bytes
  hold `open` and `pages_dirty_at`.

## 5. Plan

1. **Closing, first.** This is the larger effect, on both patterns:
   - the `open` mask, the claim's two checks of it, and the `closed` set;
   - the closing walk: decay, explicit purges and defrag hints (7.1);
   - the statistics, compaction's hole count and the report.

   With every slab opened whole, as now, this is closing alone.
2. **Opening on demand:** a `Fresh` or `Purged` slab opens only the pages
   its claim needs. This saves the pages a slab's first refill would touch
   and the cache GC would give back.
3. **`experimental.utilization`** reporting open slots, checked against
   Valkey's defragmenter. Redis's defrag hint needs no change (3.6).

## 6. Validation

- **The floor measurement above, as a harness.** Fill, delete and defrag,
  then dump per class and per page. It belongs in `bench/` as a row with
  the floor bytes as its score, against jemalloc.
- **Redis `unit/memefficiency`:** the eight skipped tests pass at their
  stock thresholds, and their skips leave `tests/consumers/redis-build.sh`.
  For Valkey, `contrib/valkey/0001`'s eval-scripts calibration goes, and
  so does the `Active Defrag eval scripts: standalone` skip in
  `tests/consumers/valkey-build.sh` (its pre-defrag ratio check).
- **Benchmarks:**
  - `make quick`, with `xmalloc-test`, the row the 16 KiB slabs lost, and
    the `churn1024` occupancy probe;
  - `kv-redis` and `kv-valkey`, whose soak `rss_settle_mib` should fall.
- **Proofs and tests:**
  - Verus and the seam ledger;
  - the page-range `#[test]` (3.7);
  - a loom or GenMC model of the walk racing a claim and a double
    release (3.4);
  - codegen-diff on the hot set.

## 7. Decisions

The questions an earlier draft left open, answered.

### 7.1 When to close: on the decay curve, and on two prompt signals

Not at flush time. A close and its reopen cost one `madvise` and one fault
per page. This host (x86_64, 16 CPUs, one 64 KiB mapping, the other
threads spinning on their own memory in the same process) measured, per
cycle:

| Other threads | `MADV_DONTNEED`, 1 page | refault, per page | 1 page closed and reopened | 4 adjacent pages |
|---|---|---|---|---|
| 0 | 1.4 us | 1.9 us | 3.3 us | 9.0 us |
| 3 | 7.1 us | 2.1 us | 9.2 us | 14.7 us |
| 15 | 12.3 us | 3.1 us | 15.4 us | 23.7 us |

The discard's cost is the TLB shootdown: it grows with the threads, and
four adjacent pages cost about what one does. Under churn, a flush
releases the high half of a cache (design 6.4), and the next refill
claims those slots back. Closing at flush would pay one cycle in most
refill and flush pairs: 3 to 24 us per `cap / 2` (about 500) allocations,
6 to 47 ns per allocation, on paths that cost 10 to 20 ns. So:

- **By default, pages close on the decay curve,** exactly as `Empty` slabs
  are purged. Their age is `pages_dirty_at`, and the allowance is the
  smootherstep over `dirty_decay_ms`. A page that reopens within the
  window was never discarded.
- **Explicit purges close every closable page at once:**
  `malloc_trim(0)`, `arena.<i>.purge`, and the `high`-rise full purge.
- **A defragmenter's hints close the hinted class's closable pages,** at
  most once per `DEFRAG_GC_INTERVAL_NS` (100 ms) per class, and only pages
  closable for at least one decay step (design 8: `dirty_decay_ms /
  STEPS`, 50 ms by default). Design 13.5 must change with this, as 13.4
  does for the statistics.
  - **Cost.** A hint call off the interval loads one per-class timestamp
    and moves on. On the interval, it runs the class's closing walk: the
    class lock, the scan, the read-modify-writes and one batched
    `madvise`.
  - **Capabilities.** That is a lock and a syscall path, which the hint
    already has since #576: it requires `may_syscall`, `may_abort() ||
    valid_aborts()` and `may_abort_corrupt()`, and takes class locks for
    `lowest_partial` and `bin_stats`. The walk reaches no abort beyond
    these. A refused discard (`EINVAL`, `ENOSYS`) reopens the page without
    aborting. Any other errno of the discard is a resource failure,
    `kernel_aborts`, inside `valid_aborts`, as for every discard
    (design 8). `theorem_defrag_hint_aborts_only_in_its_gc` extends to
    say so. #576 already runs the cache GC from
  `get_defrag_hint` on the same interval. A defragmenter asking about a
  class is the signal that its fragmentation is unwanted now. It is what
  ends Redis's endless rescans: its figure drops on the next cycle, not a
  decay window later. A pass is one batched `madvise` per merged run, so
  it costs at most 10 such passes per class per second, and only while
  active defrag runs.

### 7.2 How many pages to open: the batch's, in one lock hold

Opening is a mask update (`open.fetch_or`) under the class lock the
refill already holds for slab selection (design 5): no syscall, and no
bitmap write, since a closed page's bits are already clear (3.2).
The fault happens at the first write either way. A claim that selects a
slab with closed pages opens the lowest closed pages until the open free
slots cover the batch or the slab is fully open, then claims. One lock
hold per refill, as now; never one per page.

### 7.3 Compaction: only its hole count changes

The compacting cache's rebuild (design 6.4) claims from the lowest slab
with room. With step 2 of the selection order (3.3), that is a slab with
closed pages before any higher slab, which is the downward migration
compaction wants. Its probe's `holes` subtracts `closed_slots` (3.6), so
closed pages do not count as holes to compact.

### 7.4 Zero tracking: not in the first version

A page closed by an eager discard reads as zero, but design 5 reports no
`Active` slab's slots as zero, and no zeroing entry point trusts the
report (design 6.3). The first version keeps that. Reporting reopened
pages zero under `purged_is_zero`, as `Purged` slabs are, is a later
optimisation for `calloc`.

### 7.5 Unchanged

Guard slabs and commit runs (design 5) stay as they are. A closed page is
still committed (`PROT_READ | PROT_WRITE`); it is only discarded.

## 8. Follow-up: the medium tier

The medium tier's slabs showed the same pattern: 1536, 2048, 3072 and
4096 B each held one 64 KiB slab for 1 to 3 live slots, about 240 KB on
the fresh server. Its descriptors have no spare bytes (16 slots or more
per slab pad to whole bitmap lines at 8 slabs a line, stride 16, design
4), so its state goes in a per-class side array of one `u32` per slab.
That array is reserved on the table side of the metadata region and
committed page by page as slab numbers grow, like the owner array.
Classes above 4096 bytes are 16 to 25 slots per slab, so this is one
32-bit word for every slab of the class, committed only where slabs are.

- **1280 to 4096 bytes:** the slab is 64 KiB, and a page holds parts of
  one to four slots. These classes use the small tier's mechanism
  unchanged, with the 16-bit page mask in the side array.
- **Above 4096 bytes:** the slab is the power of two at or above
  `16 * size`: 128 KiB at 5120 B (25 slots), 256 KiB at 14336 B (18
  slots). Every slot covers whole pages. The unit closed is the slot: a 32-bit
  closed-slot mask (at most 25 slots per slab), whose slot closes when it
  is free and opens when a claim wants it.

## 9. As built

The code is in `src/layout/pages.rs` (the geometry), `src/slab.rs`
(`SlabPages`), `src/class/pages.rs` (the walk) and the claim and
selection steps of `src/class/mod.rs`. Where it departs from the text
above, and why:

- **A closed mask, not an open one.** `SlabPages::closed` is the
  complement of 3.2's `open`, so that the zero metadata pages read as
  every page open and `SlabDesc::init` writes nothing new.
- **Every class has page state.** The smallest descriptor stride is 32
  bytes (the header and `SlabPages`), so the 1280..4096 B classes' 64 KiB
  slabs and the 512..1024 classes' 8 and 16 KiB slabs close pages with
  the small tier's mechanism: section 8's 64 KiB classes without the side
  array. Slabs of more than 16 pages (above 4096 B) are still out.
- **Address-ordered first fit, reopening in place.** A refill reopens a
  slab's closed pages in the partial walk, as soon as the slab's open
  free slots fall short of the batch, rather than after every partial
  slab's open slots (3.3's step 2). Under the proposal's order a
  defragmenter's copies spread over higher, sparse slabs, which its next
  pass moved again: Redis's "argv retained" test left 1.2 MB it never
  recovered. The hint's `slabcur` is the lowest partial slab with an open
  free slot or a closed page, where a claim takes from next.
- **The walk respects reservations.** A slot `take` reserved is clear
  until its claim sets it, so a page closes only while `live + closed <=
  nslots` holds after it, the bound the reservation rests on.
- **`epoch` arms the walk.** The reported `curregs` adds only closed
  slots: free pages the walk has not closed are fragmentation, as they
  are resident. An `epoch` write arms every class's walk as a defrag
  hint does (at most once per 100 ms per class), so pages free for a
  curve step close before a consumer's next read (design 13.4). An
  earlier build added the closable-but-open slots to `curregs` instead,
  which made the figure count resident memory as given back.
- **The defrag hint arms the walk.** `get_defrag_hint` stays lock-free:
  at most once per 100 ms per class it sets the class's walk due and
  wakes the background thread, and the hinted walk closes every page
  closable for a curve step.
- **The walk's deadline.** A class with partial slabs keeps its walk a
  curve step ahead (3.4), but tells the decay driver only while closable
  pages are left, so partial slabs alone neither keep a background thread
  awake nor start one.
- **An `Empty` slab opens every page** (3.4's transitions): reuse opens it
  whole, and a `Fresh` or `Purged` one opens on demand (3.3), so only an
  `Active` slab has closed pages, which the zero pick relies on.

Validation (6): Redis 8.10.3's `unit/memefficiency` passes, 32 tests at
their stock targets, and so does its full suite; Valkey's
`unit/memefficiency` passes, 33 tests, with `contrib/valkey/0001`'s
eval-scripts calibration gone;
`contrib/redis/0004` keeps one change (the replicaof flush test waits for
defrag to start before REPLICAOF under challoc). A loom model of the walk
racing a claim (`tests/loom/src/pages.rs`) checks that no slot a claim
keeps is discarded, and its controls show that the claim's re-check and
the walk's read-modify-write are each needed.

