# U7: `io5-solo32` on the unified store

Step U7 of [kde-desktop-plan.md](kde-desktop-plan.md), branch `u7-io5` (from `unified-store` at `177daaaa`). The
question: why the prototype's largest standing-set regression is `io5-solo32` (Mac mini M4: 64-bit configure 45.4 to
137.0 s, make 88.8 to 127.9 s, the i386 setup step 61.3 to 211.4 s), and what removes it.

Every number here is an experiment on the rented M4 (Apple M4, 16 GiB), all sides on that machine: bench case
`io5-solo32-profile` (the `perf` resident and the timing log; 4 vCPUs, 8 GiB, the disk compile cache on), one run each.
The Mac mini's A/B of `io5-solo32` decides; these find the cause and size the change.

| | Commit | Run |
|---|---|---|
| `main` | `29426291` | `20261130-101931-03e2` |
| prototype | `177daaaa` | `20261130-100107-ce9e` |
| the fix | `u7-io5` (`3a2e450f`, the same code as the commit) | `20261130-103508-0470` |

## 1. The measurement

Step times (seconds; `i386-setup` downloads, so its time is also Debian's servers'):

| Step | `main` | Prototype | Fix |
|---|---|---|---|
| configure | 40.3 | 132.6 | 39.8 |
| make | 87.8 | 124.7 | 76.9 |
| i386-setup | 117.1 | 395.2 | 138.2 |
| i386-configure | 42.5 | 57.8 | 43.2 |
| i386-make | 107.0 | 102.6 | 94.0 |
| the use launch's compared seconds | 304.7 | 450.8 | 282.8 |

The resident's buckets over the whole use launch (vCPU-seconds, and entries where they say something):

| Bucket | `main` | Prototype | Fix |
|---|---|---|---|
| all but `halted` | 1,010.6 | 1,380.2 | 927.5 |
| `lookup` | 26.9 (525M, 51 ns each) | 315.2 (429M, 735 ns each) | 25.5 (416M, 61 ns each) |
| `place` | 2.8 (3.09M, 0.9 us each) | 73.9 (2.51M, 29.5 us each) | 2.6 (2.66M, 1.0 us each) |
| `miss` | 36.9 | 65.7 | 52.1 |
| `link`, `relink`, `patch` | 95.2 | 48.3 | 18.9 |
| `pool` | 12.2 | 1.9 | 3.2 |
| `tlb` | 11.9 | 4.7 | 3.9 |
| `guest` | 685.2 | 724.0 | 688.9 |
| `host` | 40.2 | 43.4 | 40.7 |

`lookup` and `place` are +359 vCPU-seconds on the prototype, the whole regression (+370). Within a step the cost per
lookup grows with the processes run: 133 ns each during `apt-install`, 1,497 ns during the 64-bit configure.

## 2. What it is not

The prototype's counters over the use launch:

- **Not the store's capacity.** `capacity_flushes` 0, `full` [0, 0, 0], 4 resets in all (none for a full code span,
  records span or L2); 2.48 of the store's 2.64 GB of code used at the end (20 regions). `main` had 13 capacity
  flushes of its private caches.
- **Not kills.** 4,494 kills, 6,414 kicks, 6,108 drains, 17,318 L1 entries drained.
- **Not D11 or adoption.** `refusals` 0, `lost_cases` 44,299, `adoptions` 1.59M.
- **Not the CR3 path.** 170,433 CR3 loads; the `tlb` bucket is 4.7 s in all, below `main`'s. (A load costs 27 us
  here and empties about 500 L1 entries, 86.8M in all, whose refills are part of `miss`: what is left of `miss`
  after the fix, +15 vCPU-seconds against `main`. Not this page's change.)
- **Not the disk cache or the answer map.** Host translate requests 3.84M in 28.9 s, against `main`'s 4.45M in
  27.8 s.

## 3. The mechanism

The shared L2 (`natemu_abi::shared::Table`, open addressing, linear probes) filed every record under
`fkeys::hash(frame, rip, context)`, which takes the RIP's page offset and half only. That key was made for templates:
one probe finds a frame's template or translation whatever address the frame is mapped at. But every record went under
it, so every address a frame's code runs at was a live record in **one probe chain, with one home slot and one tag**:

- each exec'd process maps libc, ld.so and its own binary at a new base (ASLR), and each block copied or compiled for
  it (2.5M placements in the launch) is another record of its frame's key;
- nothing takes a live record out of the table but a store flush, and the store is large enough here that there is
  none;
- a lookup (`find_executable`) reads the record of every alias on the way to its own, since they all carry the key's
  tag; a publication's probe reads every record on its way, whatever its tag (a dead one's slot may be taken).

So a lookup costs in proportion to the number of processes that ran the code since the last flush. `main`'s L2 hashes
(rip, context), and its templates are in a second, per-vCPU table that holds one block a frame key. The 32-bit
configure is almost unaffected because a 32-bit process's mappings have few random bits: its addresses repeat, and a
repeated address is the same record.

After the fix (section 4) the counters say what a probe reads (use launch, summed over vCPUs): 323.0M lookups read
247.9M records (0.77 each), 4.0M publications read 0.5M other records, 71.5M template lookups read 69.7M.

## 4. The fix

- **A record that runs at one address is filed under that address.** `fkeys::hash_at` is `hash` with the RIP's page
  mixed in; `cache_s1::record_key` gives a translation the frame's key and every other record `hash_at`. The three
  lookups for a block to run (`find_executable`, `lookup_peek`, `has_lookup_candidate`) probe `hash_at`;
  `find_template` probes the frame's key, where it now meets translations only.
- **One shared absolute template a frame key.** A relocatable absolute record, once published under its address,
  also takes a slot under the frame's key, unless a live template of that key (the same frames, context, page offset
  and half, and x87 guess) holds one already (`cache_s1::template_probe`, in `publish_record_capped`). So the frame's
  chain holds its translation and one absolute template (two from a race), whatever the number of addresses, and a
  dead template's slot is taken in place by the next alias published. Any vCPU's `find_template` finds it there, as
  before. The slot is best effort: none is made in the last quarter of the L2's limit, which stays for records.
- **Then the vCPU's hint.** Where the shared template does not serve (its second page is another frame at this
  address, or no slot was made), `cache::template` gives `find_template` the vCPU's own last one for the frame key
  (`cache::hint`, written at every publication and now at first adoption of a peer's block, cleared at every
  reset), checked with `template_match` as a probe's candidate is.
- **Counters:** `unified.l2_finds` and `unified.l2_read`, each by `lookup`, `template` and `publish`: the probes of
  the shared L2 and the records they read. MODE 53.

**Why it is right.**

- The key decides only where a record is looked for. Every probe checks the record it reads in full, before and after
  its walk (state, flags, RIP, context, frames, generations: `execute_match`, `template_match`, `publish_probe`), so no
  key can make a vCPU run a record that is not its code. A record that is not found is placed again.
- A lookup still finds every record it found before. The three lookups accept only a record that is no translation
  and has the asked RIP, context and first frame: exactly the records filed under `hash_at` of those. `find_template`
  accepts a translation of the frame key: filed under `hash`.
- One record a key, as before (R7's adoption). Two publications that `publish_probe` calls the same key (the same
  translation flag, RIP or RIP offset, context and frames) compute the same hash, so they meet in one chain and the
  slot's compare-and-swap lets one win.
- The table's own rule (a slot is never emptied, so a probe that stops at an empty slot missed no live record) does
  not depend on the hash.
- The shared template's slot is a second way to a record that is already published (ready, its code synchronized,
  found under its own address): R7's sequence is done before it is made, and nothing waits on it. Whoever follows the
  slot checks the record as before (`template_match`: state, frames, context, generations, before and after the
  second page's walk), and the reuse path checks it again after taking invalidations. A template killed by its page's
  generation is dead to every probe at once, and its slot is one the table may reuse, like any dead record's.
- A hint names a record of the store's current epoch: it is written with the number of a record this vCPU published
  or admitted, and every reset (each vCPU's part of a store flush, before it uses the cache again) clears the table.
  What it names is then checked as any candidate, and the reuse path checks it again after taking invalidations, as it
  did for a probe's.
- Kills, drains, links and guards do not use the key.

**The first form, and why the shared template.** The first form of this fix (`7f87af8d`) had the hint alone. It
fixed this case but cost the desktop (plan U7, A/B 9, Mac mini: `session:idle-ready` 20.5 to 24.9 s, Firefox's second
start 2.11 to 3.37 s, `pool` 4.25 to 8.87 vCPU-s): a vCPU could no longer copy a template that only a peer, or
another process on a peer, had run. The same loss shows here on debug case `speedometer-profile` (one run each,
`unified-store` `a1386743` run `20261130-130013-c3a3`, the first form `187564cf` run `-130455-fc9f`, this commit's
code run `-125636-2242`):

| | Base | Hint alone | Shared template |
|---|---|---|---|
| `reuse.copies` | 8.71M | 5.87M | 8.67M |
| pool lookups (hits) | 2.75M (0.73M) | 3.17M (1.06M) | 2.76M (0.73M) |
| host translate requests | 2.052M | 2.134M | 2.064M |
| `pool`, `reuse` (vCPU-s) | 2.8, 1.4 | 3.9, 0.8 | 2.8, 1.3 |
| `lookup`, `miss` (vCPU-s) | 6.9, 14.5 | 5.3, 16.8 | 6.5, 16.1 |
| Speedometer | 3.56 | 3.45 | 3.43 |

and on bench `guest-build` at 4 vCPUs (runs `-124913-c491`, `-125230-7b77`, `-124542-9eca`): pool lookups 210,026,
225,432 and 209,933. With the shared template the copies, the pool lookups and the host requests are back at the
base's. (`miss` is +1.6 vCPU-s and the score 0.13 lower than the base's in this one pair, at the case's known spread;
the Mac mini's desktop A/B decides.)

**The Mac mini's A/B** (Mac mini M4, one run each of this commit `25d42054`, checkout `~/natemu-u7i`, against the stored
runs of the U7 candidate `b0be4cc2` and the first form `7f87af8d`):

| | Candidate | Hint alone | Shared template |
|---|---|---|---|
| `io5-solo32` use, compared (s) | 454.4 | 290.0 | 279.3 (`20261130-133541-6646`; `main` 313.6) |
| desktop boot 1 (s) | 235.1 | 240.2 | 235.8 (`desktop-kde-browser`, `20261130-134248-cd7b`) |
| `session:idle-ready` (s) | 20.5 | 24.9 | 21.4 |
| Chromium's second start (s) | 2.62 | 3.22 | 2.49 |
| Firefox's second start (s) | 2.11 | 3.37 | 2.02 |
| `guest-build` 1 vCPU, wall / wall2 (s) | 6.93 / 5.57 | 6.78 / 5.39 | 7.02 / 5.58 (`-134656-abdc`) |
| `guest-build` 4 vCPUs, wall / wall2 (s) | | 3.28 / 2.19 | 3.15 / 2.15 (`-134647-e371`) |

io5 keeps the first form's gain (-11% against `main`) and the desktop is back at the candidate's, every row inside
its noise (boot ±5 s, second starts ±0.6 s).

**The controls** (bench `guest-build`, `guest-hackbench`, `guest-locks`, the timing build, the fix against `177daaaa`
built in the same checkout, two interleaved rounds; fix runs `20261130-104910-e25c`, `-105336-7bc8` (1 vCPU),
`-105045-f2b4`, `-105451-038e` (4 vCPUs); base runs `-104927-41aa`, `-105414-20c0`, `-105209-ad7f`, `-105632-d98a`):

| Case, total s | Base | Fix |
|---|---|---|
| `guest-build`, 1 vCPU | 14.832, 14.323 | 14.056, 14.305 |
| `guest-build`, 4 vCPUs | 7.492, 7.633 | 7.543, 7.687 |
| `guest-hackbench`, 4 vCPUs | 8.862, 8.842 | 8.723, 9.009 |
| `guest-locks`, 4 vCPUs | 14.008, 14.425 | 13.177, 13.737 |

Level on the first three (the base's own two runs differ by more than the fix moves them); `guest-locks` is 5% lower
in both rounds, inside the prototype's spread on that case. A lookup there reads 0.84 to 0.99 records
(`guest-build` 4.6M for 5.5M lookups, `guest-locks` 11.6M for 11.8M).

## 5. Tests

- Unit (`tests/unit -k rust`): `u7_a_frames_aliases_are_not_one_probe_chain`. 64 aliases of one frame: the lookups
  read at most 72 records and the publications a bounded few (their own and the key's template); the frame's key
  holds one template, found by any vCPU with one record read, and replaced in place once dead; an address never run
  reads at most one record; the hint serves when the shared template is dead, checked (another frame's record and a
  written page's are refused); a translation comes first.
- System (`tests/system`): `u4-alias-chain`, with its negative control `u4-alias-chain-mutated`. One function's frame
  at 200 addresses in every vCPU's tables; each of 30 rounds loads CR3 and calls all 200; 1, 2 and 4 vCPUs, block
  sizes default and 1. Strict on `l2_read.lookup` (at most 4 a call), `l2_read.publish` and `reuse.copies`. As built
  at 4 vCPUs: 24,688 lookups read 23,850 records, 731 copies.
- Mutation (`hash_at` without the RIP's page, which is the old key): the unit test fails (the publications read
  2,016 other records) and `u4-alias-chain` fails at every vCPU count and block size (1 vCPU: 602,945 records read by
  about 6,000 lookups; 4 vCPUs: 2,411,956), while its negative control still passes.

## 6. Open

- The desktop: whether alias chains lengthen its lookups too (`lookup` and `miss` are still above `main` on
  `desktop-kde-browser-profile`) is one run of that case at the base with these counters; the rented M4 cannot build
  the desktop image.
- `miss` after the fix (52.1 against `main`'s 36.9 vCPU-seconds on this case): the L1 refills after CR3 loads.
