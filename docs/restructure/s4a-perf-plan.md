# S4a performance plan

The S4a regression on the KDE desktop (`desktop-kde-browser-profile`, Mac mini M4, 4 vCPUs) has three parts. (A), the
full `INDEX` scan in zero-store `invalidate_own`, is fixed separately (diagnostic `cc6d0eaf`, handed to the `s4a-fix`
branch). This page designs the two store-on fixes the owner chose (November 29, 2026): (1) store sizing and (2) the
owner-only lookup. No code yet.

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

**Mechanism.** When the budget chooses store mode, each vCPU's private row shrinks to its head plus one block's
worth, and the store gets the memory the rows held: at least as much code as the private rows it replaces.

- **Private row in store mode.** The row is sized with capacity `MAX_BLOCK_BYTES` (32 KiB), so
  `row_end(MAX_BLOCK_BYTES)` is `HEAD_BYTES + 32 KiB` and one 2 MiB mapping block backs it. The head (dispatcher,
  step `SLOT`, `PROBES`, `TAIL`) stays, together with its private writable alias, as D14 requires. Nothing else is
  placed in the private row in store mode today: `code_used` stays at the head's end. The step block's code lives at
  `SLOT`, inside the head.
- **Private `META` in store mode.** Only interpreter records filed through `file_private_interp` (and the step record)
  use `META` in store mode (16 bytes used on the desktop). A new `Control::meta_limit` replaces the
  `area::META_BYTES` comparison in `file_unready` and `file_private_interp`. The host sets it to `META_BYTES` with
  the store off and to `STORE_META_RESERVE` (8 MiB) in store mode. Overflow takes the existing `full[1]` flush path.
  The layout constant `META_BYTES` stays; only the budget and the limit change.
- **Budget** (`crates/abi/src/execution.rs`, `budget_inputs` / `budget` / `budget_for_regions`):
  - `budget_inputs` takes a `store: bool`. In store mode, `per_vcpu` counts `backing_bytes(row_end(MAX_BLOCK_BYTES))`
    in place of `private_code`, and `STORE_META_RESERVE` in place of `META_BYTES`.
  - `budget` gets a floor: `r_min = ceil(n_vcpus × code_bytes / REGION_CODE)`, the store code that matches the
    private rows it replaces (5 regions for 4 × 128 MiB). It caps `r_min` at `MAX_REGIONS` and at the `valid()`
    bound.
  - It then tries, in order:
    1. `r` from `max(want, r_min)` down to `r_min` with the desired answer cap;
    2. `r_min` with the answer cap trimmed toward its floor (`clamp_ans`);
    3. otherwise store off (`store_regions = 0`), computed again with store-off `per_vcpu`.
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
  1. Decide the budget (store on or off) first.
  2. Set `code_end = row_end(if store { MAX_BLOCK_BYTES } else { code_bytes })`.
  3. Then compute the stride, `control.code_bytes` (line 1084) and `meta_limit`.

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
  reservation in store mode is a bug. `Seg::reserve` against a 32 KiB capacity then fails and takes the `full[0]`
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
    Today's code returns 1 region, so the test fails on `f27e293f` and passes with the fix.
  - With `avail` too small for `r_min`, the budget returns `store_regions = 0`. Today it returns 1.
- Host test (beside line 12461): `prepare_at_alias` in store mode gives a stride with the head-only row,
  `control.code_bytes == row_end(MAX_BLOCK_BYTES)`, and `meta_limit == STORE_META_RESERVE`. With
  `NATEMU_STORE_OFF=1` it gives the full row.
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
  A find for owner 2 returns owner 2's record, calls the probe once, and leaves `peer_skipped == 0`. With
  `salt = 0` (the mutation) it skips 2 peers or more and calls the probe 3 times, so the test fails on today's code.
- `owner_guard_on_collision`: two owners whose salted keys are forced onto one slot with equal tags (a test-only
  `salt` override). The find for one owner never returns the other's record.
- Existing: NC3a's unready-record skip (execution.rs 8738-8850) and the collision-chain test (14131) moved onto
  `store_key`, the S4a system family, K1, and the x3/SMP smoke with the store on.
- Desktop counter (deciding run): `peer_blocks_skipped` per vCPU from about 5.2e8 to under 1e5.

## Deciding measurement

**Runs.** Build (A), (1) and (2) together on one branch: one A/B per change set. On the M4, nothing else running, one
run each, store on (the default):
- `desktop-kde-browser-profile`;
- `guest-build` (`-k "guest-build and not sample and not census"`).

Short case first: `guest-build`, then the desktop.

**Baseline.**
- Desktop: store off with (A) fixed, run `20261129-194110-5305` (`cc6d0eaf`): 338.6 s boot 1, Speedometer
  2.43 ± 0.45, idle desktop 33.1 s. It is reused, not measured again.
- `guest-build`: the stored store-off run at `f27e293f` (16.37 s; (A) does not touch it). Run it again only if the
  store-on result is within twice its noise.

**Decision.**
- Store on at or under the baseline within noise keeps store mode the default. The noise to use is the S2/S3/S3b
  spread on the M4: boot 1 from 311 to 359 s, Speedometer ±0.5.
- If store on is still worse:
  1. Check the counters first: `capacity_flushes` and `barrier_epoch` no higher than store off's,
     `peer_blocks_skipped` about 0, and host translate requests near store off's 12.9M.
  2. Once those hold, the rest is D12.

## What remains of D12 to measure after (1) and (2)

With flushes and peer reads gone, store on against store off differs by D12's checked exits alone:
- the exits that reach the dispatcher: enter count 116M → 214M and enter_copy 106M → 210M in `c7d2`;
- the extra L1 probes and misses they cause: lookup 368M → 651M and miss 169M → 404M, both partly flushes today;
- revalidate (142M → 249M);
- minus the link and patch work they save (link 48.5 s, patch 7.7 s).

Report those buckets against the baseline from the same deciding run. Add the 1-vCPU `guest-build-sample` profile split
(dispatch against block bodies; on the rented M4 it was 4.8 s against 1.6 s in dispatch, an experiment). Then D12's
cost is known before S5 compares adoption on and off (D12's own rule).
