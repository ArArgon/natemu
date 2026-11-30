# U2 and U3: implementation work list

Steps U2 and U3 of [kde-desktop-plan.md](kde-desktop-plan.md) (M4), on the end state U1 leaves: one store, no private
rows, no owner-only mode, no link records, no D12. Design sources: [shared-code-plan.md](shared-code-plan.md) sections
3-8 and [kde-desktop-spec.md](kde-desktop-spec.md) section 5. Line numbers are `unified-store` at `4f89ed74` (before
U1); U1 moves them, the names stay.

Short names: `abi/exec` = `crates/abi/src/execution.rs`, `abi/shared` = `crates/abi/src/shared.rs`, `rt/cache` =
`crates/runtime/src/cache.rs`, `rt/s1` = `crates/runtime/src/cache_s1.rs`, `rt/exec` = `crates/runtime/src/execution.rs`,
`host/exec` = `crates/host/src/execution.rs`, `host/io` = `crates/host/src/execution/io.rs`.

## 1. Plan corrections found while designing

Each is applied in the pieces below.

1. **D10 is missing from U2.** A computed exit is a `b` to dispatcher slot k, and k is numbered per vCPU today
   (`Control::slot_contexts`, `bind_slot`, `rt/cache` 1013). `store::Header::slot_contexts` is reserved and unused. A
   peer that adopts such a block branches into another context's slot. VM-wide slot numbers come first in U2 (piece 1).
2. **An adopter must label after its mark, and nothing may drain between `kept` and the fill.** The lookup's
   generation checks (`execute_match_owned`, `rt/s1` 328) run before the adopter has any mark, and placement samples
   `fetch_gen` before `mark` (`apply_first`, `rt/exec` 1721: safe for a placer, wrong for an adopter). `mark`'s wait
   loop calls `take_invalidations`, which would consume a post before the L1 entry exists. So: all marks first, then
   label, compare, `kept`, fill, with no drain in between (piece 2, sequence A).
3. **A published block is never killed alone.** `x87_guess_miss` calls `discard_id` (`rt/exec` 5695, `rt/cache` 5316),
   which sets `BLOCK_DEAD` on a record peers run and link into. With no link ever undone, a live source keeps
   branching into it, and the placer loses a block that is right for it, then compiles it again: the D11 ping-pong.
   Blocks die only by generation or flush; `mark_block_dead` stays only for a record its placer gives up before the L2
   CAS (`rt/cache` 2206).
4. **D11 in one VM is the x87 guess only.** Host features are the same for every vCPU of a run, and `stack_traps` is
   in the context (bit 33). The compat32 x87 guess (`State::x87_guess`) is per vCPU and in no key. Fix: `Block::spec`
   holds it, and each vCPU refuses a mismatch by its own state (piece 4).
5. **`synced` needs a line per vCPU.** `Header::synced: [u64; 64]` packs 16 vCPUs into one 128-byte line, written
   twice per resident trip by each. Plan section 4 says "a line of its own". It moves to a 128-byte stride (piece 0).
6. **The 16-bit wrap needs a latch, not only a flush request.** After a bump to low 16 bits 0, a placer can label the
   new generation and an adopter fill its code TLB with it before either sees `FLUSH`; a stub placed 65,536 bumps
   earlier then passes. Fix: the bump sets `Header::gen_wrapped` before it installs the wrapped value, and every label
   reads the generation first and the latch second. Nothing is published or admitted until the flush clears the latch
   (sequence D). This reuses the `GEN_ROLLED` latch that exists.
7. **Guarded links only from absolute sources.** A PIC translation runs at several RIPs; a `b stub(T)` in it would be
   taken by an alias whose exit RIP is not T's, and the stub checks only T's own page. PIC sources keep checked links.
8. **The code-TLB drain must not go through a block.** Today `drain_l1_for_page` (`rt/cache` 5240) clears a code-TLB
   slot only through an L1 item that still names its block, so a slot whose L1 entry was evicted survives a kill.
   Guard A's item names the slot itself. `compact_l1_arena` (1109) rebuilds from L1 entries only, so it also clears
   the whole code TLB (the plan says this for a full arena; compaction needs it too).
9. **The armed vCPU's "own unpublished copy" is the step slot** (`step_here`, `rt/exec` 886), one instruction a trip.
   No private chunk: debugging speed, by design, and no second mechanism.
10. **Guarded links can use the trampoline (L-b).** The stub rebuilds x0 on a miss, so a hot-copy point can go
    `b cold-exit` → `b stub` and skip the RIP move. The plan names only `svc` → `b stub`. Built in piece 9; one line of
    the patch function chooses.
11. **U2's "done when" cannot include every `xsmc-storm` variant.** The in-page-link and guarded-link variants,
    `link-peer`, `guard-xkill` and `xas-link` need U3. U2 is done on the computed-exit, crossing, RAM-alias, DMA and
    one-region variants, with `herd`, `spec-mix` and `bp-adopt`.
12. **Transfers by exit form are sampled at stops,** not counted in code (U5 says so, U3 does not): `stop_at_exit`
    classifies the exit word the stop landed on (piece 10).
13. **Residual, not fixed:** a link S→T with `T.spec == S.spec != 0` can send a vCPU whose x87 state moved into T's
    test on every transfer (right result, a resident trip each time). Counted (`spec_misses`); U6 decides.

## 1a. What the M4 attribution adds

From [u-baselines.md](u-baselines.md) (`unified-store` at `05785359`; `desktop-kde-browser-profile`, `perf` build, Mac
mini M4). `main`'s baseline there is run `20261130-014520-72d5`: boot 1 291.2 s, Speedometer 3.00, with buckets `tlb`
4.41 s, `delivery` 2.97 s and `system` 5.41 s.

- **S3's L1 invalidation by scan costs about 42 vCPU-s of boot 1** (`tlb` +18.2, `delivery` +14.3, `system` +9.7).
  The event counts are flat and the cost per event grew: a CR3 load 18 → 76 µs, a #PF 0.36 → 5.1 µs, an INVLPG 1.35
  → 8.7 µs. Read in the code here:
  - `cache::invlpg` (`rt/cache` 5353), called for every #PF and INVLPG, scans every listed L1 entry of every active
    table once its hashed page filter or a 2 MiB region bit hits, and reads each entry's block record (5393);
  - the CR3-load path has the same shape: `cache::tlb(false)` (1586, loop at 1630-1672) walks every listed entry of
    every table and reads each block record, for a `GUARDED` test that can never be true of a listed entry (a
    guarded entry is filled unlisted, `fill_l1` 1271-1283) and for a study note.

  Piece L below replaces both. It comes right after piece 1, since every boot pays it.
- **`main` → S1 costs 60.6 vCPU-s,** mostly `lookup` +32.3 (74 → 170 ns a lookup) and `host` +11.3 (24% more fexc
  compiles). What this design adds to a lookup hit, and what it removes, is in piece 2 ("The lookup path"). The rest
  is U6's.
- **`guest` +11.4 from S2 to S3b** (21M more entries into generated code, 24M more misses, 57M more revalidations),
  partly the scan's evictions and partly A1's removal. `transfers` (piece 10) and `l1_emptied` by cause (piece L)
  split it.
- **Counters asked for:** resets by cause, and pool calls per reset (section 6).
- **The ceiling** (plan U0 finding 2, now exact): confirmed peer-live work is 18-21% of pool and host seconds. That
  is the most `adoptions` can remove; the pieces are not sized for more.

## 2. Order

A guest boots at 1 vCPU after piece 1 and at N vCPUs after piece 2, with no links and no guards (every literal exit
trips the linker; slow, right). U4's rungs 1-3 can start there.

| # | Step | Piece | Size (lines, no tests) | Boots |
|---|---|---|---|---|
| 0 | both | ABI commit: `MODE` 42, every field and counter of U2 and U3 | 250 | no (layout only) |
| 1 | U2 | D10: VM-wide dispatcher slots | 150 | 1 vCPU |
| L | U2 | the linear-page index: INVLPG, #PF and CR3 loads without a scan | 220 | |
| 2 | U2 | `admit`: the adopter protocol before every L1 fill | 250 | N vCPUs |
| 3 | U2 | kills: one bump function, drains, counters, no single kills | 150 | |
| 4 | U2 | D11 (`spec`) and breakpoint, stop-RIP and fence refusals | 200 | |
| 5 | U2 | rollover: the latch, near-wrap unit cases | 80 | U2 done |
| 6 | U3 | `synced` and `stamp` | 120 | |
| 7 | U3 | the one patch function, local links (L-b, L-s), the armed count | 350 | |
| 8 | U3 | guard A: stub, code-TLB entry with generation, fills, drain | 300 | |
| 9 | U3 | guarded links, checked links into D10 slots | 150 | |
| 10 | U3 | transfer sampling, host report and audit, the remaining asserts | 300 + 250 host | U3 done |

About 2,700 lines. Each piece is one commit on `u23`, with its unit tests (rung 1) in the same commit.

## 3. Piece 0: the ABI, once

One commit so `u4-k1` can read names and offsets at once. `abi/exec`:

- `MODE = 42` (line 27), with its comment line.
- **`store::Header`** (822; 2,720 bytes today). `synced` at offset 1080 becomes `_reserved_synced` (unused). Appended:
  `armed: u64` at 2720 (vCPUs with an enabled instruction breakpoint), `gen16_wraps: u64` at 2728, `_pad` to 2736.
  New constants: `SYNCED_OFFSET = 0x2000` in the header's 2 MiB block, `SYNCED_STRIDE = 128`; `synced[v]` is the
  `AtomicU64` at `LOOKUP_VA + SYNCED_OFFSET + 128 v`. Asserts: `size_of::<Header>() <= SYNCED_OFFSET`,
  `SYNCED_OFFSET + 128 * MAX_VCPUS <= BLOCK`. `slot_contexts` (offset 1592) keeps its place and gets its use.
- **`Block`** (2591): `stamp: u64` and `spec: u32` in the bytes U1 frees (`next: [u32; 2]` at offset 32, `inbound`);
  appended if U1 leaves no hole. Offsets fixed by a const assert when U1's record is in. `spec` 0: valid under any x87
  state.
- **The stub:** `GUARD_LEAD = 64` (2713), `guard_words(at, entry, rip, gpa, generation, guest_state_va) -> [u32; 16]`
  (1072):

  ```text
  +0  nop                                   forwarding slot (nop → b, a legal pair); links and L1 enter here
  +4  add/sub x1, x28, #pages, lsl #12
  +8  ldr x1, [x1, #off]
  +12 movz x2, #e0
  +16 movk x2, #e1, lsl #16
  +20 movk x2, #e2, lsl #32
  +24 movk x2, #g16, lsl #48                new: the generation's low 16 bits
  +28 eor x1, x1, x2
  +32 cbnz x1, +40
  +36 b entry
  +40 adr x1, .                             new: names the stub to the resident (GUARD_MISS_ADR = 40)
  +44 movz x0, #r0
  +48 movk x0, #r1, lsl #16
  +52 movk x0, #r2, lsl #32
  +56 b GUARD_MISS
  +60 brk                                   pad, never reached
  ```
- **The code-TLB entry:** `ctlb_entry(va, gpa, generation) = (((gpa >> 12) | (va >> 27) << 28) + 1) | (generation &
  0xffff) << 48` (1058); `ctlb_frame(entry) = ((entry & (1 << 48) - 1) - 1) & ((1 << 28) - 1)`. Never 0.
- **The index items:** `L1FrameItem` (1132) grows from 12 to 16 bytes with `lnext: u32`, its link on a linear chain
  (piece L); `L1_ARENA` goes from 3 to 4 MiB and `SYS_REC_CHUNKS` moves up by 1 MiB. `entry >> 16 == CTLB_ITEM`
  (`0xffff`) marks a code-TLB item, whose `block_id` field holds the slot (on a frame chain only).
- **The linear heads:** `LIN_LOCAL` and `LIN_GLOBAL` after `SYS_REC_CHUNKS`' end, each `LIN_BUCKETS = 1 << 15` words
  of `u64` (256 KiB each): `{TLB epoch (high 32 bits), first item + 1 (low 32)}`. `lin_bucket(key)` hashes a linear
  page number, or `LIN_REGION | (page >> 9)` for an entry of a 2 MiB leaf.
- **`Control`** (1620), appended in this order (all `u64` unless shown): `slot_tables: [u64; DISPATCH_SLOTS]` (this
  vCPU's table for VM slot k; replaces the private `slot_contexts`), `drain_serial`, `bp_armed`, `table_slots`,
  `table_window`, `table_base` (piece 2's cached L2 view), then the counters of section 6.
- `abi/shared`: `bump_latched(generation, latch) -> bool` (sequence D) and `label_latched(generation, latch) ->
  Option<u32>`; the old `bump` and `label` go. Both the resident and the host's DMA path (`host/io` 879) call them.
- `host/exec`: `prepare` writes every `Header::slot_contexts` as `NO_CONTEXT` and zeroes the `synced` page;
  `reset_store_header` (384) resets `slot_contexts`, `armed` stays (it is state, not cache).

## 4. U2

### Piece 1: VM-wide dispatcher slots (D10)

- `rt/cache`: new `vm_slot(context) -> Option<usize>`: the k >= 1 with `Header::slot_contexts[k] == context`, else CAS
  the first `NO_CONTEXT` word to `context` (`SeqCst`; on a lost CAS re-read that word: equal → k, else go on). `None`
  when all 127 are taken: the computed exit keeps `DISPATCH_MISS`, as today.
- `bind_slot` (1013) and `dispatcher_for` (near 1044) take k from `vm_slot`; `Control::slot_tables[k]` says which of
  this vCPU's L1 tables slot k names. `write_slot` (962) is unchanged and private.
- `reclaim_store_stopped` (5123) stores `NO_CONTEXT` in every header slot, with every vCPU stopped. Each vCPU's
  `cache::reset` (711) already rewrites its head slots to the miss.
- Invariant (link-check): at a slot bind, `Header::slot_contexts[k] == context`; at placement, the relocated computed
  exit targets `head_at(code, slot_at(k))` of that k.

### Piece L: the linear-page index

One item per (L1 entry, page k of its block), on two chains: frame F_k's (as today) and linear page P_k's. A block
that crosses a page has two items, as it has two frames.

- `fill_l1` (`rt/cache` 1140): where it pushes the frame items (1241-1258), each item also goes on the linear chain
  of its key: the entry's tag page plus k, or the 2 MiB region for an `L1_LARGE` entry; in `LIN_GLOBAL` for an
  `L1_GLOBAL` entry, else `LIN_LOCAL`. A local head whose epoch is not `Control::epoch` is empty and is restarted. A
  guarded-incoming entry (U3) gets no linear item: its stub checks the code TLB, and the code TLB's slot is found by
  the address alone (`ctlb_invalidate`, 2799, already without a scan).
- `invlpg` (5353) walks at most four chains: the page's and the region's, local and global. An item counts if
  `l1_block(t, slot) == block_id`, the owner word's global bit is the chain's class, and the entry's tag puts the
  page or region in its range (`tag >> 12 == page`, or `+ 1` for a second-page item; no block record is read). Such
  an entry is emptied. Stale items are unlinked during the walk, so a chain stays as long as its live entries. The
  hashed filters (`L1_PAGES`, `L1_GLOBAL_PAGES`, `l1_regions`) and `tl1_scans` go: an empty head is the filter.
- `tlb(false)` (1630-1672): the loop keeps its list walk (it is the set to empty) and loses the block read. It reads
  the owner word only; the study note moves under its feature. The local heads empty by the epoch moving, at no
  cost. `tlb(true)` clears `LIN_GLOBAL` (512 KiB with the local ones; a global flush already clears four L1 tables).
- In U2 every user entry is listed (no guards), so a CR3 load still walks them all, without the record reads. Guard A
  (piece 8) takes user entries off the lists, which is where `main`'s 18 µs comes from.
- `compact_l1_arena` (1109) rebuilds both chains; a reset clears both head tables.
- Counters: `l1_emptied` by cause, `lin_walked` (items visited by `invlpg`).
- Invariant (link-check): after `invlpg(address)`, a full scan finds no listed entry of the page or of a large leaf
  over it; after `tlb(false)`, no listed entry without `L1_GLOBAL`.
- Unit tests (`rt/s1`, pure chain functions): a crossing entry found from either page, a large entry from any page
  of its region, a reused L1 way not emptied through its old item, an old epoch's head read as empty.

### Piece 2: `admit`, the adopter protocol

- `rt/s1`: pure `admit_in(frames, record_gens, own, masks, gens, latch, drained) -> Admit { Yes([u32; 2]), Stale,
  Flushed }`, steps A4-A8 below, for the host's thread tests.
- `rt/exec`: new `admit(s, id, missed) -> Admit`, called before **every** `cache::fill_l1`: `find_from` (704),
  `miss_fast` (1269, at its line 116), `shared_fast` (1396), `entered_shared` (844, folded in), `guard_stop_ctlb`
  (`rt/cache` 2726). A placer's own block goes through it too (its bits are set: two loads).
- `rt/cache` `fill_l1` (1140) takes the labels from `admit` and loses its `foreign_entries` halt (1149), as does
  `try_enter` (`rt/exec` 3047). U1 has removed `only_owner` from the probes.
- **Sequence A** (v adopts record R with frames F0, F1):
  1. A0: the lookup found R: `BLOCK_READY` (acquire), generations equal. A hint only.
  2. A1: for each F: if `!marked(F)`, `mark(s, F)`: `fetch_or` (`SeqCst`), then the writable-shadow shootdown. It may
     wait and drain.
  3. A2: `s.generation != missed` → `Flushed`.
  4. A3: `serial = Control::drain_serial`.
  5. A4: for each F: `g[F] = gen[F].load(SeqCst)`, then `latch.load(SeqCst)`; latch set → `Flushed`.
  6. A5: `g[F] == R.page_generations[F]`, and R's state is `READY` without `DEAD` → else `Stale` (the lookup runs
     again; the dead slot is replaced by the next publication).
  7. A6: piece 4's refusals.
  8. A7: for each F: `kept(mask[F], own)` (`SeqCst`) → else `Stale`.
  9. A8: assert `drain_serial == serial`. Then the L1 entry and one frame-index item per frame (U3: and the code-TLB
     entry with `g[F0]`).
- Why: plan section 6. A pre-store write clears before A7 → refused; after A7 → v's bit was in it, v is posted, and
  the item is listed before v can drain. A mark between a writer's clear and bump is caught by the writer's writable
  install (it reads the marks again) or by `rechecked`. A post-store recheck bumps first, so A4 reads the new value.
- Counters: `adoptions` (admitted, `R.owner != v`, first fill of R by v), `admit_stale`, `admit_flushed`.
- **The lookup path** (74 ns at `main`, 170 ns since S1). `admit` adds to a hit: one or two mask loads (A1), one or
  two generation loads and the latch (A4), one or two mask loads (A7), and the `spec` compare on a record line
  already read. In exchange, since `admit` is the check that counts, three earlier ones go:
  - `execute_match_owned`'s second pass after the walk (`rt/s1` 381-394: state, generations, flags again);
  - `gens_live_snap` in the `mapped` callback (`rt/exec` 293) and the `BlockSnapshot` copy it needs;
  - `shared_table()` rebuilt from the header on every call (`rt/cache` 441: four header loads and `store_layout()`):
    the slot count, window and base are cached in `Control` and refreshed at each epoch change.

  Net: about the same number of loads as now, fewer of them on shared lines. Not cut here, for U6 with the `lookup`
  bucket: `remap_record` on every hit (1467), the full-key compare order, the 24-bit tag. The 24% more compiles are
  not explained by anything in this design; adoption should lower them, and `adoptions` against host requests shows
  it.

### Piece 3: kills

- `rt/cache`: `store_bump_gen` (492) calls `abi/shared::bump_latched`; on `true` it posts `FLUSH` to every vCPU and
  kicks (the code that exists). `written` (5179) and `rechecked` (5199) keep R4's two orders:
  - **Sequence B, pre-store (`written`):** `bits = mask.fetch_and(!all)` → `bump_latched` → post and kick each peer in
    `bits` → drain own items of F.
  - **Sequence C, post-store (`rechecked`, host DMA):** `fence(SeqCst)` → if `mask & others != 0`: `bump_latched` →
    `mask.fetch_and(!others)` → post and kick the bits removed.
- `drain_l1_for_page` (5240) becomes `drain_frame(page)`, **sequence E:** for each item of the page's chain: an L1
  item empties its entry if `l1_block(t, slot) == block_id`; a code-TLB item is U3's (`todo!` until piece 8); then
  the head is 0 and `drain_serial += 1`. It reads no block record (so the `away` branch goes).
- `x87_guess_miss` (`rt/exec` 5691) no longer calls `discard_id`: it sets `x87_varied`, empties this vCPU's L1 entry
  of the block (through `cache::drop_own_entry(id, rip)`), counts `spec_misses`. `discard_id` goes.
- Resets by cause: `handle_store_full` (`rt/exec` 327) passes which span was full (`PlaceOutcome::Full` gains the
  span), `flush_with_preclaim` (2817) and `peer_flush` (2797) count the cause; `pool_lookup` (2113) counts its calls
  and those within one second (`cntvct_el0`) of this vCPU's last reset.
- Counters: `kills` (bumps this vCPU made), `kill_kicks` (kicks `post` sent for them; kicks per kill is their
  quotient), `drains` (frames drained from posts), `drained_entries`, `resets`, `pool_calls`,
  `pool_calls_after_reset`.

### Piece 4: D11 and the armed vCPU

- Placement (`cache::place` 2250, `copy` 3078) stores `spec = s.x87_guess` (0 outside compat32 or once `x87_varied`).
- `rt/s1`: `spec_admits(block_spec, my_guess, varied) = block_spec == 0 || (!varied && block_spec == my_guess)`.
  `execute_match_owned` (328) takes the vCPU's guess and returns `Other` on a mismatch, counted `refusals`, so the
  probe goes on to the next record of the key. `publish_probe_owned` (276) answers `Match` only for an equal `spec`,
  so a universal copy and a guessed one coexist under one key and each vCPU finds the first it admits. The same
  record is refused by one probe per lookup and never entered: not "again and again".
- A6 of `admit`: a vCPU with DR7 enables refuses a block whose range `(rip, rip + guest_bytes)` holds one of its
  `code_breakpoints`; any vCPU refuses one that `reuse_fenced` says holds its stop RIP or a host fence (the checks
  `reused` makes, `rt/exec` 1953-1956). A refusal runs `step_here`. Counted `refusals_debug`.
- MOV to DR7 (`rt/exec` 4705): arming a new address keeps its `flush(s)` (a VM-wide barrier flush in the store), and
  moves `Control::bp_armed` and `Header::armed`: 0→1 does `armed.fetch_add(1, SeqCst)` **before** the flush; 1→0 (no
  code breakpoint left, or the vCPU stops for good) does `fetch_sub`. U3's linker reads it.

### Piece 5: rollover

- **Sequence D, `bump_latched`:** loop { `cur = gen.load(SeqCst)`; `cur == GEN_ROLLED` → `latch.store(1)`, return
  true; `next = cur + 1`; `wraps = next & 0xffff == 0 || next == GEN_ROLLED`; if `wraps`: `latch.store(1, SeqCst)`
  **first**; `gen.compare_exchange(cur, next)` → on success return `wraps` }. Readers load the generation, then the
  latch (`pages_live_in_mode`, `rt/s1` 128, checks the latch first today: reordered).
- `reclaim_store_stopped` (5123) clears the latch with every vCPU stopped, as now; its `GEN_ROLLED` scan stays for the
  32-bit case. Generations are not reset.
- Unit cases (`abi/shared/tests`): a page preset to `0xfffe`, `0xffff_fffd`; a labeller racing the wrapping bump on
  threads never returns the wrapped value with the latch clear. K1's preset-generation variant uses the host's
  `set_store_page_gen` (`host/exec` 332).
- **The preset hook** (`crates/driver/src/drivers/program_s3b.rs`). Today's only one, `--s3b-test
  store-gen-rolled-dma` (`run_store_gen_rolled_dma`, 1393), presets `GEN_ROLLED - 1` and then writes by DMA, so the
  16-bit wrap is never reached. Added: mode `gen-preset,SIG,GO,TARGET,VALUE`. It waits for `[SIG] == 1`, checks that
  no vCPU holds the target page's code mark (`Hooks::code_marked`; an error if one does: a preset under live code
  would be a kill with no post), stores VALUE through `Backing::set_store_page_gen`, writes `[GO] = 1` and reports
  `{mode, value, gen_after, epoch}` when the run ends. The guest's own writes then do the bumps, so
  `u4-guard-xkill-wrap` presets `0xFFFC` and wraps on its fourth kill. `store-gen-rolled-dma` also takes an optional
  fifth argument VALUE (default `GEN_ROLLED - 1`). Usable from piece 5 on; the stub side of the wrap needs piece 8.
- Counter: `Header::gen16_wraps`, reported once per VM.

### After U2, for U3

- The linker makes no link in the store (`rt/exec` 1031, `Some(_) if is_store => {}`): every literal exit trips.
  Counted, not a `todo!`: it is on the boot path.
- `guard_lead` (`rt/cache` 2817) returns 0: no stub is placed, the code TLB stays empty, `GUARDED` is never set.
- `todo!("U3")` on arms nothing reaches yet: the code-TLB item in `drain_frame`, `Exit::Guarded` in the exit
  classifier, the guarded and local arms of `link_decide`.
- `stamp` is written 0, `synced` is never stored, `armed` is kept but unread, the transfer counters stay 0.

## 5. U3

### Piece 6: `synced` and `stamp`

- Every entry from generated code stores `u64::MAX` in `synced[v]`; every `eret` into generated code stores `isb; mrs
  cntvct_el0` there just before it. Both go in the resident's vector entry and its `eret` stubs (`enter_allocated`,
  `resume_exception`, `rt/exec` 64-65, and the fast returns of `miss_fast` and `sys_fast`): to locate in the asm
  first; one macro. A vCPU away or at the host keeps `MAX`.
- `cache::place` and `copy`: after `synchronize_code` (3973: `dc cvau`, `dsb`, `ic ivau`, `dsb ish`, `isb`) the placer
  reads `isb; mrs cntvct_el0` into `Block::stamp`, before the record is published. **Sequence F (publication):** code
  and stub written → synchronized → `stamp` → record whole → chunk count (release) → drain → marks `kept`, labels and
  latch → `BLOCK_READY` (release) → L2 CAS.
- Ordering: `SeqCst` stores, as `abi/shared` does everywhere. A stale read is always on the safe side (an old counter
  defers; `MAX` means the peer will `eret` first).

### Piece 7: the patch function and local links

- `rt/cache`: `patch(at, admitted, new) -> Patched { Done, Held, Lost }`, the only writer of a published word:
  `patchable(admitted, new)` false → `halt(stop::BAD_LINK)`; one `compare_exchange(admitted, new)` on the aligned word
  through the write alias (`Lost`: a peer linked it, left alone); then `synchronize_offsets` (4235) for that word.
  `rewrite` (4044) stays for unpublished code only.
- `rt/s1`: pure `link_decide(source, target, facts) -> Form { LocalB, LocalS, GuardedB, GuardedS, Checked, None }`.
  `cache::link` (4297) is rewritten around it, about 350 lines for today's 450; no record, no `out`, no inbound list.
- **Sequence G (a linker trip, source S, point p, target T found and admitted by this vCPU):**
  1. S and T live (state, then generations, then latch); else no link.
  2. Form: local when `local(T, S)` (4788; for PIC, `same_frames` and the page rule), T has code and is in `b` reach;
     a REP self-exit, an STI-first self-link and a breakpoint target stay unlinked, as today.
  3. Direct forms only: `Header::armed.load(SeqCst) != 0` → no link (`links_armed`).
  4. Direct forms only: `behind(synced, v, T.stamp) != 0` → no link now (`links_deferred_synced`); `eret` into T.
  5. `patch(link_at(S, p), b cold-exit, b T | nop)` for a point with a trampoline (L-b); else
     `patch(svc_slot(S, p), svc #LINK, b T)` (L-s).
  6. No recheck after the store: a link into or out of a block that died meanwhile is harmless (plan section 6).
- Counters: `link_trips` (every linker entry), `links_local`, `links_lost` (`Lost`), `links_far` (local but out of
  reach: made checked), `links_armed`, `links_deferred_synced`.

### Piece 8: guard A

- `guard_lead` (2817) returns `GUARD_LEAD` again under its rule (user context, one linear page, non-global leaf,
  `ctlb_frame_ok`); `write_guard` (2838) passes `page_generations[0]`; the stub is part of what `stamp` covers.
- `ctlb_fill` (2750) takes the label from `admit` (A8): `entry = ctlb_entry(rip, F0, g[F0])`; unchanged slot → return;
  else write it and append `{CTLB_ITEM, slot}` to F0's chain (same arena, same full rule). The entry is per page, so
  one fill serves every guarded block of that page and generation.
- `drain_frame`: a code-TLB item zeroes its slot if `ctlb_frame(ctlb[slot]) == F`. A full arena, and
  `compact_l1_arena`, clear the whole code TLB (`ctlb_clear_all`). `ctlb_clear` on a CR3 load stays; its stale items
  are harmless (the frame test).
- The miss (`rt/exec` 3391-3413): `x1` of the frame is the stub's address + 40. `cache::block_at(x1)`; that block not
  live by generation → `guard_miss_dead`; every miss stays in `guard_misses`. Then the lookup, `admit`, and the fill
  as for any miss.
- D5: `guard_stop.rs` and `interrupted` treat PCs in `[stub, stub + 64)` as before the block (resume at its RIP
  through the dispatcher); the stop tests cover the three new words.
- Correctness: the plan's U3 argument, with correction 6 for the wrap.
- Counters: `guard_misses` (exists), `guard_miss_dead`, `ctlb_fills` (exists), `ctlb_drained`.

### Piece 9: guarded and checked links

- `link_decide`: **guarded** when T is `GUARDED` and live, S is absolute (no `PIC`, `TRANSLATION` or `INSTANCE`),
  `T.spec == 0 || T.spec == S.spec`, the exit RIP is `T.rip`, the stub is in `b` reach, and step 3 and 4 of sequence
  G pass. Word: `b stub(T)` in the trampoline (GuardedB) or the `svc` word (GuardedS).
- **Checked** otherwise, when S's context has a VM slot (piece 1) and the point is not a REP self-exit:
  `patch(svc_slot(S, p), svc #LINK, b head_at(S.code, slot_at(k)))`. No `synced` test (it enters through the taker's
  own L1) and no armed test. Kernel edges, PIC sources and unguardable targets land here.
- Counters: `links_guarded` (exists), `links_checked`.

### Piece 10: sampling, report, audit

- `stop_at_exit` (`rt/exec` 4179): the origin block's word at the exit the stop landed on is classed by
  `rt/s1::exit_form(word, at, block) -> { Local, Guarded, Checked, Computed, Unlinked }` and counted in
  `transfers[form][user as usize]`.
- `host/exec`: the report struct (1700-2270) gains one object, `unified`, with section 6's names. The D12 link audit
  (2985-3005, "no link at all") becomes: every link point's word is its admitted word, or a `b` to a block entry of
  the source's frames, to offset 0 of a `GUARDED` block's stub, or to the source context's VM slot in the source's
  region. The symbolizer and `block_at` users learn the 64-byte lead.

## 6. Counters, as the reports name them

Per vCPU in `cache::Control`; the host reports them summed under `unified` in each K1 and bench report, and per vCPU
where a report already splits. The K1 cases (`tests/system/run_u4.py`, family entries `u4-*`, on `unified-store`) read
these names and treat a missing field as skipped. So **every field is always written, zeros included**: no
`skip_serializing_if` on `unified` or anything in it, from piece 0 on (a counter whose piece is not built yet reads
0).

| Report name | Meaning | Piece |
|---|---|---|
| `adoptions` | blocks placed by a peer that this vCPU admitted (first fill) | 2 |
| `lost_cases` | publications that lost the L2 CAS to a live record of the key (`Published::Adopt`) | 2 |
| `admit_stale`, `admit_flushed` | admissions refused by generation or mark; by a flush or the latch | 2 |
| `refusals` | D11: records skipped for their `spec` | 4 |
| `refusals_debug` | records refused for a breakpoint, the stop RIP or a fence | 4 |
| `spec_misses` | x87 guess tests that fired in a block | 3 |
| `kills` | generation bumps this vCPU made | 3 |
| `kill_kicks` | kicks sent for them (kicks per kill = `kill_kicks / kills`) | 3 |
| `drains`, `drained_entries`, `ctlb_drained` | frames drained from posts; L1 entries and code-TLB slots emptied | 3, 8 |
| `gen16_wraps` | wrapping bumps (VM-wide, from the header) | 5 |
| `l1_emptied` | L1 entries emptied: `{cr3, invlpg, fault, kill, arena, evicted}` | L |
| `lin_walked` | linear-chain items visited by INVLPG and #PF | L |
| `resets` | this vCPU's cache resets: `{code, records, l2, wrap, breakpoint, host, peer}` (the first three: the span that was full; `peer`: joined another vCPU's) | 3 |
| `pool_calls`, `pool_calls_after_reset` | pool lookups; those in the second after a reset (per reset: over `resets`) | 3 |
| `link_trips` | linker entries | 7 |
| `links_local`, `links_guarded`, `links_checked` | links made, by form | 7, 9 |
| `links_deferred_synced` | direct links not made because a peer was behind the stamp | 7 |
| `links_armed`, `links_lost`, `links_far` | not made for an armed breakpoint; lost to a peer's patch; local out of reach | 7 |
| `guard_misses`, `guard_miss_dead` | stub misses; those whose block was dead by generation | 8 |
| `transfers` | `{local, guarded, checked, computed, unlinked}`, each `[supervisor, user]`, sampled at stops | 10 |
| `l2_finds`, `l2_read` | probes of the shared L2 and the records they read, each `{lookup, template, publish}` (U7, [u7-io5.md](u7-io5.md)) | U7 |

## 7. Debug invariants (`link-check` build, U4 rung 2)

Each halts with `stop::LINK_CHECK` and its line.

- **Every patch** (`patch`): `patchable(old, new)`; `old` is the point's admitted word; S and T `BLOCK_READY`; direct
  forms: `behind() == 0`, `Header::armed == 0`, the destination is T's entry (local: `local(T, S)`) or T's stub at
  offset 0 (T `GUARDED`, S absolute, the `spec` rule); checked: the destination is S's context's VM slot in S's
  region.
- **Every L1 and code-TLB fill:** the block is `READY`, not `DEAD`, live by labels read after this vCPU's marks; its
  bit of every frame is set; `drain_serial` is what `admit` saw; the latch is clear; the block's context is the
  table's; `spec_admits`; the code-TLB entry's 16 bits equal the record's and the page's; the frame index gained the
  item.
- **Every entry** (`try_enter`): `BLOCK_READY`; the record's chunk is of the current epoch; a `GUARDED` block's stub
  words equal `guard_words` of its record.
- **Every drain of F:** afterwards no L1 entry of this vCPU names a block with frame F and no code-TLB slot holds
  frame F (a full scan; this build only).
- **Every bump:** the generation rose; if its low 16 bits are 0 the latch is set.
- **Every publication:** `stamp != 0`; the chunk count was stored before the CAS; own marks kept.
- **Every slot bind and flush release:** piece 1's slot invariant; after a reclaim every header slot is `NO_CONTEXT`.
- **Every guard miss:** `block_at(x1)` is `GUARDED` and `x1` is its stub + 40.

## 8. Unit tests with each piece (U4 rung 1)

`abi/shared/tests`: `bump_latched` and `label_latched` on threads (piece 5); `patchable` over the stub's 16 words
(only +0 and none other is ever patched). `rt/s1` through the host's test module: `admit_in` against a clearing
writer in both R4 orders, `spec_admits` and the two-record probe, `link_decide` over the form table, `exit_form`, the
frame-index drain with code-TLB items. Each new check is shown to fail on its mutation: label before mark, drain
between `kept` and fill, bump before latch, a `movz` word patched, a direct link without the `synced` test, a
code-TLB drain skipped.

## 9. As built (November 30)

Where the code on `u23` differs from the list above.

- **Four ABI bumps, not one.** `MODE` was 42 after U1. Piece 0 made it 43 (fields, counters, the linear heads); piece 8
  made it 44 (the 16-word stub and the generation in the code-TLB entry), so guards kept working between the two. The
  limits below made it 45, the `adoptions` split 46.
- **Pieces 1, L and 2 are one commit.** They were written together and could not be split afterwards.
- **Piece 1:** a vCPU's reset binds no dispatcher slot; `select_l1` binds the current table's at the next lookup, after
  the barrier. `Control::slot_contexts` stays as "the slots this vCPU has bound" (no `slot_tables`); `slots_full` stops
  repeated claims once all 127 are taken.
- **Piece L:** linear items are separate from frame items (the arena is 8 MiB, the lookup area 78 MiB). The hashed page
  filters stay as the pre-test. A CR3 load empties every listed non-global entry without reading its record; a listed
  slot since refilled with a guard-stub entry goes too.
- **Piece 2:** `admit` gates entering a block (and a kept system decode), not only the L1 fill. The fast paths
  (`miss_fast`, `sys_fast`) admit only frames this vCPU has marked and otherwise take the full path. The cuts to the
  lookup path listed in piece 2 (the second pass of `execute_match`, `gens_live_snap`, the cached L2 view) are **not
  made**: `Control::table_slots`, `table_window` and `table_epoch` are unused. A U6 item, with the `lookup` bucket.
- **Piece 4:** `Block::spec` is one bit (the block has an `X87GUESS` site), not the guess's value, so it is known for
  pooled answers and copies too. A vCPU uses a guessed block until its test has fired there at that RIP
  (`Control::x87_varied`), then never: at most one miss a vCPU and RIP. The debug refusal applies to peers' blocks
  only (a vCPU's own are cut at its own limits).
- **Piece 4, the limits (MODE 45, `9ce95974`).** Each vCPU publishes its stop RIP and the host's fences beside `synced`
  (`store::limits_at`). The linker makes no direct link into a block that overlaps any vCPU's limit, its first byte
  included (a link skips the lookup that stops there; counted in `links_armed`). A vCPU whose limits change publishes
  them and then flushes the VM's store if any direct link was tried since the store was last emptied
  (`Header::direct_links`, raised before the linker reads the limits, so a link made under the old limits is always
  seen).
- **Piece 4, `Header::armed` in step with DR7.** `halt` lowers the vCPU's share of `Header::armed`; `find_from` keeps
  the share in step with DR7 at every dispatch and raises it again, with the flush, when the host runs the vCPU again
  with a breakpoint armed (this also covers review M6).
- **Piece 7:** the link audit of the host (`check_links`) accepts exactly what `patch` may write and counts links.
  The reuse check compares a linked `svc` word as admitted. A position-independent source links locally only to a
  position-independent target of its own frames on the page it runs at; nothing is shared at link time (the old
  `need_share`), so such an exit is checked until the target is a translation.
- **Piece 10:** `link-check` asserts at every patch, L1 fill, entry, drain, slot bind, guard miss and `invlpg`. Not
  built: the asserts at every bump and every publication, and at the flush release.
- **Counters:** `unified` is per vCPU under `stats.k1.unified`. `gen16_wraps` is counted on the bumping vCPU.
  `resets.host` also takes every reset no caller named. **`adoptions` split (MODE 46, `c95ae31d`):** `Block::adopters`
  holds a bit per vCPU; `adoptions` counts a peer's block once a vCPU (its first L1 fill of it), `adoption_refills` the
  later fills. Section 10's 89.8M is the old count, every fill.
- **Review fixes (`385fc86f`, `092ef71a`):**
  - S1: `fill_l1` decides the entry's frame items again after a full arena that could not be compacted was dropped, so
    an entry rewritten for its leaf bits alone keeps them (a later kill of its frame drained nothing).
    `tests/system` `k1-arena-full` checks it under the `link-check` resident.
  - M1: `admit` returns `Flushed` while a flush barrier is asked for and this vCPU has not joined it.
  - M2: a table selected through the existing-context path after a reset is bound to its dispatcher slot again
    (`Control::slot_rebinds`), as the fast path already did.
  - M3: the `synced` store before `eret` is followed by `dsb ish`.
  - M4: every linear head is cleared where the TLB epoch's low 32 bits wrap.
  - M5: the host's DMA bump counts its wraps in `Header::gen16_wraps`.
  - M7: the generation preset hook moves the generation only forward inside its 16-bit window, by compare-and-swap, and
    checks the marks again after it.
  - M8: the fast paths leave a peer's block that holds one of this vCPU's limits to the full path.
  - M9: a fast path's decline for an unmarked frame is not counted as stale; `sys_fast` admits after its kind filter.

## 10. The first loop run (U5), Mac mini M4, November 30

Prototype: `u23` at `85dbe06e` (natemu `c431c66cafb3`). Baseline: `main` (`29426291`), the stored runs of
[u-baselines.md](u-baselines.md). One run each side; noise from u-baselines.md section 1. Compared with
`tests/bench/loop_compare.py`.

| Case | Row | `main` | Prototype | Difference | Noise |
|---|---|---|---|---|---|
| bench `guest-build`, 1 vCPU (run `20261130-032248-898e` against `20261127-153100-7c60`) | total | 15.044 s | 16.025 s | +6.5% | ±0.07 s |
| | pass 1 / pass 2 | 7.075 / 5.522 s | 7.249 / 5.872 s | +2.5% / +6.3% | ±0.07 s |
| bench `desktop-kde-browser-profile`, 4 vCPUs (run `20261130-032344-b7ac` against `20261130-014520-72d5`) | boot 1 | 291.22 s | 264.27 s | -9.3% | ±2.5 s |
| | `session:idle-ready` | 27.51 s | 26.31 s | -4.4% | ±2 s |
| | `app-chromium-1:start` | 8.14 s | 6.88 s | -15.4% | ±0.6 s |
| | Speedometer | 3.00 | 4.10 | +37% | ±0.13 |

Buckets of boot 1 that moved beyond noise (vCPU-seconds, `main` → prototype): `pool` 44.96 → 3.18, `host` 95.75 →
64.12, `link` 37.87 → 11.55, `relink` 8.57 → 0, `place` 13.62 → 6.31, `patch` 7.48 → 1.60; worse: `lookup` 23.56 →
42.15, `miss` 22.80 → 33.82. All buckets: 521.8 → 423.8.

Counters of that boot, summed over vCPUs: L1 entries emptied by CR3 loads 78.5M (223k loads: about 350 an entry
walk each); guard misses 23.2M, of them 2.4M at a dead block's stub; linker trips 24.3M for 10.7M links made (5.6M
local, 3.1M guarded, 1.9M checked), 1.6M deferred by `synced`; 23,900 kills, 19,740 kicks, 29,150 drains; 12 resets
(2 for a full code span, 10 joined). `adoptions` reads 89.8M: it counts every L1 fill of a block a peer placed, not
the first one per block, so it is not yet the number to set against host requests.

What this says for U6, in order of size: the CR3-load walk and the misses that follow it (`lookup`, `miss`); guard
misses (the code TLB is emptied at every CR3 load); `guest-build` at 1 vCPU, which sharing cannot help and which is
6.5% behind (the go rule asks for 3%). The `guest-build` and `guest-hackbench`/`guest-locks` runs at 4 vCPUs are not
run yet.
