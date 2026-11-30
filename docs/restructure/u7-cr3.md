# U7: the cost of a CR3 load

Step U7 of [kde-desktop-plan.md](kde-desktop-plan.md), branch `u7-cr3`. The question: why a CR3 load costs the
prototype about 4 µs in the resident's `tlb` bucket where `main` pays 0.6 µs ([u7-compat.md](u7-compat.md) finding 4
and section 3), and what removes it.

Every number here is an experiment on the rented M4 (Apple M4, 4 performance cores), 1 vCPU, one run each, both sides
on that machine. Each names its case and run. The Mac mini's A/B decides; these place the cost. Times from the
`-profile` cases are of the `perf` resident.

## 1. Where a CR3 load's time goes

The `tlb` bucket split into its parts by two experiment builds that are not to land (the prototype `b5a6ee95` on
`eac03c7d`, `main` `79c6d5d5` on `29426291`: each part charged to a bucket these cases leave unused, and the entries
counted). Bench `guest-hackbench32-int80-profile` and `guest-mem-profile`, runs `20261130-120141-c250` (prototype) and
`20261130-120834-814c` (`main`). Nanoseconds per CR3 load, `main` → prototype:

| Part | `int80` (73k to 78k loads) | `guest-mem` (26k loads) |
|---|---|---|
| the walk of the listed L1 entries of every active table | 3.4 → 3,184 | 5.7 → 2,129 |
| listed entries walked per load | 0.03 → 5,692 | 0.15 → 3,454 |
| of them emptied per load | 0.03 → 0.03 | 0.16 → 0.19 |
| the shadow side (`tables::reset_cr3`, `writers_cr3`) | 475 → 492 | 491 → 499 |
| the epoch, the bucket's own timers, entry and exit | 104 → 181 | 209 → 396 |
| the code TLB's clear | 3.0 → 3.4 | 4.4 → 3.9 |
| the L1 page filter's clear and the low-CR3 rule | 0.6 → 5.1 | 1.6 → 12.9 |
| `main` only: suspending links | 31 | 43 |
| sum | 616 → 3,867 | 755 → 3,053 |

1. **The whole difference is the walk of global entries.** Piece L ([u2-u3-impl.md](u2-u3-impl.md)) put every L1
   entry that enters a block's body on its table's list, global ones too, and `tlb(false)` walked the list of every
   active table at each CR3 load, keeping the global ones: two loads and a store an entry, the owner words spread over
   the table. The kernel's entries are global, so a load walked 5,692 entries on `int80` and emptied one in thirty
   loads. `main` lists the entries of non-global blocks only, so its list is empty after each load.
2. **Nothing else of piece L costs a load anything.** The non-global linear chains empty by the epoch moving; the
   global-page code TLB is not touched; the user code TLB's clear is 3 ns on both sides; no page record, generation or
   drain is part of a CR3 load.
3. **The third row's difference is not per load.** That part also holds each boot's 60 global flushes whole (CR4 and
   MTRR writes, which the split leaves in `tlb`): they cost the prototype about 80 µs more each (it clears four L1
   tables, the linear heads and both filters where `main` clears one table), 5 ms a boot. Not changed.
4. **The shadow side is `main`'s**, about 0.48 µs of both sides' loads. Not looked at here.

## 2. What was built

**A global entry is not on the list.** `L1_LISTS[t]` is again the set a CR3 load empties: the entries that enter a
non-global body (an unguarded block's, or a guarded block's entered directly in a low-CR3 period,
[u6-locks.md](u6-locks.md)) filled since the vCPU's last CR3 load. `fill_l1` lists such an entry and no other. A slot
on the list that is filled again with a global entry stays on it until the next CR3 load, which keeps the entry and
takes the slot off (its `L1_LISTED` bit with it). After every CR3 load each active table's list is empty. No layout
changed, so `MODE` stays 53.

Why it is sound:

- **A CR3 load.** It invalidates the TLB's non-global entries and keeps the global ones (SDM Vol.3 4.10.4.1; CR4.PCIDE
  is not offered). An L1 entry is global when its fill's walk found an effective global translation (`L1_GLOBAL`),
  and a change of CR4.PGE is a global flush, which clears every table. So the entries a CR3 load must empty are the
  non-global ones that enter a body with no check: each got `L1_LISTED` at its fill and its slot was pushed unless the
  bit was already set, and the bit is cleared only where the slot leaves the list (a CR3 load, a table's clear). The
  one way a slot's bit and its entry's class part is a global entry in a slot listed earlier: the walk clears that
  bit, so the next non-global fill of the slot lists it again. An entry into a guard stub is not listed, as before:
  the stub checks the code TLB, which the load clears.
- **INVLPG and #PF** never used the list: they walk the page's and the region's linear chains, global and not. A
  chain item was taken for stale when its slot's word lacked `L1_LISTED`; a global entry's word may now lack it, so
  the test is the block's number and the class, and `L1_LISTED` for a non-global item alone. `fill_l1` decides
  whether a slot already holds the entry's linear items by `L1_GLOBAL` and `L1_LARGE` for a global entry (its slot's
  `L1_LISTED` may be an earlier occupant's), and the arena's rebuild gives a global entry its items again by
  `L1_GLOBAL`.
- **A kill** drains by the frame's chain, which reads no list.
- **A global flush, a table's clear, a low-CR3 period's start and a reset** clear whole tables with their lists.

**Review** (an independent reading of the change; no guest-visible defect found), two things taken:

- The `link-check` audit after INVLPG scanned the lists; it now scans every slot, since a global entry is found by
  its chain alone.
- Where the TLB epoch's low 32 bits wrap, `tlb(false)` cleared the global linear heads with the others, though the
  global entries stay: an INVLPG after 2^32 flushes of one vCPU would not have found them. Only the non-global heads
  are cleared there now. (Older than this change; by reading, not by a test.)

**Not built.** Epoch tags on the tables or chains, to make the walk O(1): with the list holding only what was filled
since the last load, the walk is `main`'s (3 ns a load here) and each entry it visits is one it must empty. A listed
slot refilled with an entry into a guard stub is still emptied by the next load (one miss), as before.

## 3. What it gives

The same split with the change (experiment build `331e77eb` on the change; run `20261130-121109-6b8d`), nanoseconds
per CR3 load:

| Part | `int80`: `main` / prototype / change | `guest-mem`: `main` / prototype / change |
|---|---|---|
| the walk | 3.4 / 3,184 / 2.6 | 5.7 / 2,129 / 3.0 |
| listed entries walked per load | 0.03 / 5,692 / 0.03 | 0.15 / 3,454 / 0.15 |
| sum | 616 / 3,867 / 674 | 755 / 3,053 / 854 |

What is left above `main` is finding 3's global flushes.

Timings, bench `guest-hackbench32-int80` and `guest-mem`, passes in seconds; `main` and the prototype are
[u7-compat.md](u7-compat.md) section 3's runs (`20261130-094618-99c6`, `20261130-105005-efaa`), the change at
`8eaf81a5` is run `20261130-121401-bae5`:

| Case | `main` | prototype | change |
|---|---|---|---|
| `guest-hackbench32-int80` | 25.43 / 25.12 | 26.17 / 25.88 | 25.75 / 25.66 |
| `guest-mem` | 5.99 / 5.77 | 6.41 / 6.27 | 6.36 / 6.17 |

`int80` gains about 0.3 s a pass, what 74k loads of 3.2 µs come to; `guest-mem`'s 26k loads are 0.06 s, inside its
spread. Not measured here: the cases at 4 vCPUs and the desktop, where a load walked every table's kernel entries too.

## 4. Tests

- K1 (`tests/system`, `run_u4.py --case cr3-list`, at 1, 2 and 4 vCPUs, block sizes default and 1): every vCPU at
  CPL 0 with its own tables calls T (`mov eax, imm; ret`, an upper-half page) through computed calls, and each of
  300 rounds takes T's page through five steps: (a) frame A through a non-global leaf, INVLPG; (b) the same through a
  global leaf, INVLPG (the slot listed in (a) now holds a global entry); (c) a CR3 load (the entry stays, its slot
  leaves the list); (d) frame B, non-global, INVLPG (the unlisted global entry must be found by its chain, and the
  slot's new entry listed again); (e) frame A, non-global, and a CR3 load alone. T must return the mapped frame's
  value after every step.
  - `u4-cr3-list`: strict on the entries the INVLPGs and the CR3 loads emptied.
  - `u4-cr3-list-mutated`: the negative control. Step (e) loads no CR3; the oracle must fail in every run.
  - Two residents broken on purpose (never to land; M2 Max) fail `u4-cr3-list` in every run: the walk leaving
    `L1_LISTED` on the slot it takes off the list (2,394 of 3,000 calls a vCPU; run `20261130-120540-80cf`), and
    INVLPG's stale test still asking `L1_LISTED` of a global item (600 of 3,000; run `20261130-120553-c6bd`).
- At `f1551746`: `tests/system -k "u4- or k1- or regions or shared-stop or flush or away-link-check"` 1,663 passed,
  none failed (rented M4, run `20261130-122445-1861`; the same without `away-link-check` at `8eaf81a5`: 1,662 passed,
  run `20261130-121606-7893`). `tests/unit -k rust` passed at `f1551746` (M2 Max, run `20261130-121956-efcb`; 1,208 passed at `8eaf81a5`). Not run: the gate.
