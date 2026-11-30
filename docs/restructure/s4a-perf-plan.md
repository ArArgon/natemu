# S4a performance plan

**Superseded (November 30, 2026).** S4a's owner-only form is dropped ([kde-desktop-plan.md](kde-desktop-plan.md)
draft 7). Fix (1), the store sizing, is kept in the unified store. Fix (2), the owner-salted keys, goes with owner-only
mode. This page stays as the record of S4a's regression.

The S4a regression on the KDE desktop (`desktop-kde-browser-profile`, Mac mini M4, 4 vCPUs) has three parts. (A), the
full `INDEX` scan in zero-store `invalidate_own`, is fixed separately (diagnostic `cc6d0eaf`, handed to the `s4a-fix`
branch). This page designs the two store-on fixes the owner chose (November 29, 2026): (1) store sizing and (2) the
owner-only lookup. Revised after Codex's review (accept-with-fixes, six P1s adopted, two P2s noted for S5); the
code is on branch `s4a-perf`, stacked on `s4a-fix`.

## The evidence these fixes answer

All on the M4, `desktop-kde-browser-profile`, one run each. Store on is run `20261129-183920-c7d2` at `f27e293f`; store
off is `20261129-191345-8b76` (same commit, `NATEMU_STORE_OFF=1`); store off with (A) fixed is `20261129-194110-5305`
at `cc6d0eaf` (338.6 s boot 1, Speedometer 2.43 ± 0.45).

- **Store too small, every fill a VM-wide flush.** On a 16 GiB host with an 8 GiB guest, `cache::store::budget` gives
  one region (126 MiB of code) for four vCPUs, against 4 × 128 MiB of private code with the store off. Each vCPU has
  68 to 78 capacity flushes (`store_full_retries`), and each one is a VM-wide barrier: `barrier_epoch` and `flushes`
  are 293 per vCPU, against 15 to 20 with the store off. Blocks are then placed again: host translate requests go from
  12.9M to 29.1M, of which answers from memory go from 9.2M to 25.3M. Pool probes on vCPU 0 go from 5.9M to 32.9M,
  and the pool bucket from 52 s to 304 s. Host time goes from 112 s to 189 s, and guest time from 231 s to 305 s.
- **The budget pays for rows nobody uses.** In store mode each vCPU's private code row and `META` stay reserved and
  are counted in `per_vcpu`, but stay empty: `used` at the end is [167,936, 16, 0], which is the head only. That is
  about 384 MiB per vCPU (128 MiB of code and 256 MiB of `META`), 1.5 GiB in all, which would buy the store four
  more regions.
- **Owner-only lookups read every peer's copy.** `peer_blocks_skipped` is 523M to 535M per vCPU. In owner-only mode
  every vCPU publishes its own copy of a hot block under the same key, `fkeys::hash(gpa0, rip, context)`. The copies
  share a home slot and a tag, so `Table::find` hands each peer copy to the probe. The probe reads the peer's record
  (`block_by_id`: a cache line another core writes) and only then rejects it on `owner`. The lookup bucket goes from
  53 s to 90 s and the miss bucket from 36 s to 73 s, part of which is the flushes above.

## (1) Store sizing: the store replaces the private code rows

**Mechanism.** When the budget chooses store mode, each vCPU's private row shrinks to its head, and the store gets
the memory the rows held: at least as much code as the private rows it replaces.

- **Private row in store mode.** The row is sized with capacity 0 (`STORE_PRIVATE_CAPACITY`), so `row_end(0)` is
  `HEAD_BYTES` and one 2 MiB mapping block backs it. The head (dispatcher, step `SLOT`, `PROBES`, `TAIL`) stays,
  together with its private writable alias, as D14 requires. Nothing else is placed in the private row in store mode
  today: `code_used` stays at the head's end, and the step block's code lives at `SLOT`, inside the head. With no
  spare capacity, any private reservation in store mode fails outright (review P2.1: a 32 KiB spare could hide a
  misrouted 64-byte reservation).
- **Private `META` in store mode.** Only interpreter records filed through `file_private_interp` use `META` in store
  mode (16 bytes used on the desktop); the step record lives in `LOOKUP`. Their number is bounded by `INTERP_MAX`
  (16,384) between resets, which also reset `meta_used`. So `META` in store mode never exceeds
  `FIRST_RECORD_OFFSET + INTERP_MAX × (Block + Insn, 16-aligned)`, about 4.25 MiB. A compile-time assertion checks
  that bound against `STORE_META_RESERVE` (8 MiB), and the budget counts the reserve. No new `Control` field, so no
  ABI mode change (review P1.3: an appended field an old host leaves at zero would make the first interpreter
  allocation fail). The layout constant `META_BYTES` stays.
- **Budget** (`crates/abi/src/execution.rs`, `budget_inputs` / `budget` / `budget_for_regions`):
  - `budget_inputs` takes a `store: bool`. In store mode, `per_vcpu` counts `backing_bytes(row_end(0))` in place of
    `private_code`, and `STORE_META_RESERVE` in place of `META_BYTES`.
  - `budget` gets a floor: `r_min = ceil(n_vcpus × code_bytes / REGION_CODE)`, the store code that matches the
    private rows it replaces (5 regions for 4 × 128 MiB). It is computed unclamped. If no valid layout reaches it
    (`r_min > MAX_REGIONS`, or `Layout::new(r_min).valid()` false), the budget is store off; it is never clamped to a
    smaller store (review P1.1: a 3 GiB private cache on one vCPU needs 25 regions).
  - It then tries, in order:
    1. `r` from `max(want, r_min)` down to `r_min` with the desired answer cap;
    2. `r_min` with the answer cap trimmed toward its floor (`clamp_ans`);
    3. otherwise store off.
  - Store off is one function, `budget_off`: `store_regions = 0`, store-off `per_vcpu` (full rows and `META`), and the
    answer cap clamped from that `avail`. The automatic fallback and a forced store off (`NATEMU_STORE_OFF=1`) both
    use it, chosen before any answer allowance is taken (review P1.2: today the forced path keeps the answer cap of a
    store budget whose private charge was smaller).
  - The rule no longer drops to fewer than `r_min` regions. The measurement shows that a store smaller than the rows
    it replaces loses to store off.
  - `budget_for_regions` (an explicit `--shared-code` value) keeps the operator's region count, but uses the
    store-mode `per_vcpu`.
  - Expected on the M4 (16 GiB host, 8 GiB guest, 4 vCPUs): `avail` rises from about 2.28 GiB to about 3.8 GiB. Five
    regions cost about 2.1 GiB (630 MiB of code, 1.26 GiB of records, 39 MiB of chunk tables, 128 MiB of L2,
    generations). That leaves about 1.7 GiB for answers, under the 2 GiB desired cap, so step 2 applies. These are
    hand estimates; today's single region comes from running `cache::store::budget` itself (scratch run), and the new
    numbers come from the unit test below.
- **Host** (`crates/host/src/execution.rs` `prepare_at_alias`, lines 952-1000). Today the vCPU stride
  (`BACKING_BYTES + backing_bytes(code_end)`, line 961) is computed before the store layout (line 981). The order
  reverses:
  1. Decide the budget (store on, or `budget_off` for a forced or automatic store off) first.
  2. Set `code_end = row_end(if store { STORE_PRIVATE_CAPACITY } else { code_bytes })`.
  3. Then compute the stride and `control.code_bytes` (line 1084) from it.

  Every host reader of private code goes through `control.code_bytes` / `code_at`, and line 2238 already switches to
  `store.code_end()` when the store exists. The `NATEMU_STORE_OFF=1` path and the budget's own fallback to store off
  keep full private rows.

**Soundness.**
- The store layout itself is unchanged (`Layout::new(r)`), and `valid()` already bounds the records span to
  `RECORD_BITS` (4 GiB of records, so up to 16 regions).
- Memory ordering, R7 publication, ChunkTable/`block_at`, the D14 barrier and reclamation do not change. They are
  already written for any region count, and tested at 1 and several regions (`run_s4a.py` region cap,
  `NATEMU_STORE_REGION_CAP`).
- The private row's only users in store mode are the head and the step slot, both inside the head. Any private code
  reservation in store mode is a bug. `Seg::reserve` against capacity 0 then always fails and takes the `full[0]`
  flush, so a mistake is a flush loop, not a wild write. A test watches for it (below).

**Alternatives rejected.**
- *Only raise `want`*, keeping the private rows in the budget. On the M4 it cannot afford two regions next to the
  desired answer cap, and it never removes the double count.
- *Set `machine.shared_code_mib` for the desktop case.* It fixes one case, not the default, and the budget would
  still count the unused rows (over budget).
- *Remove the private row entirely (S4b's plan).* The head and its writable alias must stay (D14), and removing the
  row's address-space reservation touches every head alias. Shrinking it is enough for memory.

**Risks.**
- Answer cap trimmed toward its floor: fewer kept answers mean more fexc compiles after a flush. The deciding run
  reports `kept_answers` and fexc compiles.
- Hosts where `r_min` does not fit now run store off where they ran a 1-region store. That is intended, but it
  changes which mode small hosts test. The CI and smoke configurations are listed in the test below.

**Tests.**
- abi unit test `budget_store_floor`:
  - 16 GiB host, 8 GiB guest, 4 vCPUs, 128 MiB code: `store_regions ≥ 5`, and `per_vcpu` counts the head-only row.
    Today's code returns 1 region, so the test fails on the base and passes with the fix.
  - With `avail` too small for `r_min`, the budget returns `budget_off`'s result. Today it returns 1 region.
  - The floor's edge: `n × code` exactly `16 × REGION_CODE` gives 16 regions on a large host; one byte more gives
    store off, never a clamped 16 (review P1.1).
  - The D9 matrix (`d9_budget_accounts_for_all_private_spans_trims_and_falls_back`) gets its new expected rows.
- Host test: `prepare` in store mode gives a stride with the head-only row and `control.code_bytes == HEAD_BYTES`;
  with the store forced off it gives the full row and `budget_off`'s answer cap (review P1.2).
  - The existing row-of-regions mapping test (`the_code_area_is_a_row_of_regions_behind_head_aliases`) is pinned to
    store off, with its page-table checks kept (review P1.4).
  - Mutation check: keep the old stride and the test must fail.
- Runtime check: `store-test-reclaim` and the S4a system family (`tests/system/run_s4a.py`) at the new default size,
  plus one case with `NATEMU_STORE_REGION_CAP=1` so the full and reclaim path still runs.
  - Add to `run_s4a.py`'s store run the assertion `peak[0] == used[0] == head end` (no private code placed in store
    mode).
- Desktop counters (deciding run): `capacity_flushes` and `barrier_epoch` per vCPU at or below store off's 15 to 20.

## (2) Owner-only lookup: salt the L2 key with the owner

**Mechanism.** While blocks are owner-only (`only_owner() == Some(v)`), every key computed for the store's L2 mixes in
the owner:

```
key(gpa0, rip, context, owner) = fkeys::hash(gpa0, rip, context) ^ salt(owner)
salt(None) = 0                                            // zero-store table, and S5's shared blocks
salt(Some(v)) = (u64::from(v) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)
```

- The multiply changes both the low bits (the home slot) and the top 24 bits (the tag). Each peer's copy then has its
  own home slot and its own tag, so `Table::find` passes over it on the tag compare without reading its record.
- The owner check in every probe (`execute_match_owned`, `template_match_owned`, `lookup_peek`,
  `has_lookup_candidate`, `publish_probe_owned`) stays as the correctness guard for the 2^-24 tag collisions.
- One helper, `cache_s1::store_key(gpa0, rip, context, owner: Option<u32>)`, replaces every `fkeys::hash` call on the
  L2:
  - `find_template_owned` (cache_s1.rs:519, reached from `template`, cache.rs ~2975);
  - `find_executable_owned` (cache_s1.rs:599, reached from `lookup`, cache.rs ~1393);
  - `lookup_peek` (cache.rs:1437);
  - `has_lookup_candidate` (cache.rs:1354);
  - `publish_record_capped` (cache_s1.rs:736);
  - the host tests that publish into a Table (execution.rs 8770, 8845, 14136-14154).
- Lookups pass `only_owner()`. Publication passes `only_owner().map(|_| b.owner)`, with
  `debug_assert_eq!(b.owner, vcpu())` (owner-only placement only places for itself).
- The slot format, table size, `l2_limit`/`l2_live`, the window and the zero-store table are unchanged.

**Soundness.**
- *Table invariant.* `Table`'s invariant (a probe that stops at the first empty slot misses no live record of its key)
  holds for any hash, as long as publish and find use the same one for a key. They do: both go through `store_key`
  with the same owner, because a vCPU only looks up, and only publishes, its own blocks.
- *Adopt.* `Published::Adopt` can now only match a block of the same owner. That is what owner-only already meant:
  `publish_probe_owned` returns `Other` for a peer.
- *Memory ordering.* R7 is unchanged: the record is complete and `store_ready` happens before the slot CAS (SeqCst);
  finds load SeqCst and `state_acquire` the record.
- *Reclamation.* S3b barrier flushes bump the epoch (all slots stale) or clear the table on the epoch wrap; D14
  reclamation marks records `BLOCK_DEAD`, so their slots probe `Dead` and are reused. Neither reads the key.
- *Other readers of the table.* `block_at`, the ChunkTable oracle (`NATEMU_CHECK_BLOCK_AT`), host symbolization
  (`TAIL_ORIGIN`, ChunkTable) and the host epoch/clear code (execution.rs ~397-414) never compute keys. They go from a
  PC or a chunk to a record id, so they are unaffected. A reviewer can check this with
  `grep -rn "fkeys::hash" crates`; every hit is on the list above.
- *D1 (one table, two questions).* There is still one table. Find and execute both use the same salted key.

**S5 (sharing).** When blocks become adoptable, a shareable block is published under the unsalted key
(`store_key(.., None)`), so any vCPU finds it. Blocks that stay owner-only (`BLOCK_UNSHAREABLE`, D11 mismatches)
keep the salted key.
- Lookups then find the unsalted key first and the salted one on a miss: two finds on a miss, one on a hit.
- With no unshareable blocks, S5 drops the salted find altogether.
- So S5 either reuses the helper with a different owner argument or deletes the salt; nothing in the table format has
  to be undone.
- Review P2.2, for S5's own design: key selection and adoption need separate rules. A published template can become
  `BLOCK_UNSHAREABLE` after publication (cache.rs ~2411) and stay visible at its unsalted slot, so finds and adoption
  must check specialization and current state, not only the key. Passing `None` as the owner today also turns off
  the `GEN_ROLLED` rejection in several probes (`gens_live_in_mode(.., only_owner.is_some())`), so rollover handling
  must be chosen from store mode, not from the owner argument. The salt helper stays pure (it only computes a key).
  S5's planned post-store generation-order check for resident writes and windowless DMA comes before peers execute.

**Alternatives rejected.**
- *Owner bits in the slot word* (6 of the 24 tag bits). Peers are skipped without a record read, but all n copies
  still share one home slot, so probe runs are n times longer. It also changes the slot format that host tests and
  audits decode, and weakens the tag to 18 bits for S5 too.
- *Partition the table* (n sub-tables of `l2_slots / n`). It needs per-partition `l2_limit` and window. A busy vCPU
  fills its partition and starts a VM-wide capacity flush while the others are half empty. S5 must undo it.
- *A private per-vCPU front table* (as `SYS_L2`). It is a second structure to keep coherent with epochs, D14 and
  generations, for the same effect as one XOR.
- The salt costs one multiply per lookup (the owner is a constant per vCPU, so `salt` can be cached in `Control`) and
  touches no layout. That makes it the cheapest option and the one S5 keeps.

**Risks.**
- A key site that misses the helper makes a block unfindable: a miss and a placement again every time, which is slow
  but correct. The counter test below and `grep fkeys::hash` catch it.
- Losing the owner guard would make a peer's block run. The collision test keeps the guard tested.

**Tests.**
- cache_s1 host unit test `owner_salted_find`: one Table, the same `(gpa0, rip, context)` published for owners 0 to 3.
  A find for owner 2 returns owner 2's record, and leaves `peer_skipped == 0`. Unsalted (today's code) it skips the
  peers published before it, so the test fails on the base.
- `owner_guard_on_collision` (review P1.4, no production salt override): seed a peer's record at the target owner's
  salted home slot with the target's tag. A find for the target owner first misses (the owner guard rejects the
  peer); the owner's publication returns `Published::Here`, not `Adopt` of the peer; a second find hits that exact
  owner record id. Removing the owner guard from the probes makes it fail.
- Existing: NC3a's unready-record skip and the collision-chain host tests keep the unsalted key, which is the
  zero-store key (`store_key(.., None)` equals `fkeys::hash`).
- System fixtures (`tests/system/run_s4a.py`, review P1.4): `owner-only` and `owner-only-unshareable` no longer
  require `peer_blocks_skipped >= 1`, which a correct salt makes 0. They require instead what owner-only means: each
  vCPU placed its own copy of the shared functions (their RIPs in every vCPU's `block_rips`), the guest results are
  right, and `foreign_entries == 0`.
- Desktop counter (deciding run): `peer_blocks_skipped` per vCPU from about 5.2e8 to under 1e5.

## Deciding measurement

**Runs.** Build (A), (1) and (2) together on one branch: one A/B per change set. On the M4, nothing else running, one
run each, store on (the default):
- `desktop-kde-browser-profile`;
- `guest-build` (`-k "guest-build and not sample and not census"`).

Short case first: `guest-build`, then the desktop.

**Baseline** (review P1.5). Same machine, same case options and vCPU count, built with (A) fixed:
- Desktop: store off with (A) fixed, run `20261129-194110-5305` (`cc6d0eaf`): 338.6 s boot 1, Speedometer
  2.43 ± 0.45, idle desktop 33.1 s. Reused, not measured again.
- `guest-build`: store off with (A) fixed, two runs for its noise (the coordinator is taking them on the M4). The
  stored `f27e293f` run predates (A), which changes zero-store L1 fills and record filing, so it is not the baseline.
- Noise: same-build repeats only. The S2/S3/S3b spread (311 to 359 s) spans different builds and is not noise. A
  difference within about twice the same-build noise gets a second run of the change.

**Decision.**
- Store on at or under the baseline within noise keeps store mode the default.
- If store on is still worse, check the counters first: store-on flush participation and barrier wait time against
  store off's private flushes (store off never advances `barrier_epoch`, so compare `flushes` and `flush_us`),
  `peer_blocks_skipped` about 0, and host translate requests near store off's 12.9M.

## What this A/B measures, and D12 (review P1.6)

Store on against store off, after (1) and (2), is **S4a's combined cost**, not D12's alone. Even with equal
translation and flush counts the two modes differ in:
- D12's checked exits (dispatcher entries, extra L1 probes and misses, revalidation, minus the link and patch work
  they save: link 48.5 s, patch 7.7 s in `8b76`);
- the flush protocol: a store flush waits for every peer at the barrier, a private flush completes locally;
- publication: store publication probes every occupied slot on its way to find reusable dead records
  (`Table::publish_capped`), which `peer_blocks_skipped` does not count (it counts execute and template finds only).

Report the A/B as S4a's cost, with those buckets and counters beside it. If a decision needs D12's cost alone, it
takes another A/B that holds the layout and budget fixed (store on) and varies only the exit form; that is not part
of this change. The 1-vCPU `guest-build-sample` split (dispatch against block bodies: 4.8 s against 1.6 s in
dispatch on the rented M4, an experiment) gives a first view.
