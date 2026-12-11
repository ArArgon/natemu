# EL1 Tier-0 Template Compiler and Asynchronous Tier-1 Promotion — Implementation Plan

**Goal:** Replace the `el0-interp` interpreter with a fast, single-pass EL1 x86-64 → ARM64 Tier-0 template compiler (`crates/abi` + `crates/runtime`), Candidate B inline `u16` hotness counters, and asynchronous Tier-1 FEX promotion into separated Tier-0 and Tier-1 code chunks.

**Spec:** [2026-12-10-el1-tier0-compiler-design.md](../specs/2026-12-10-el1-tier0-compiler-design.md)

---

## Branching Strategy: Fresh Branch off `main` + Surgical Cherry-Pick

Start a fresh branch (e.g., `el1-tier0`) from `main` and selectively extract/cherry-pick reusable pieces rather than building on top of `exp-trace` or `el0-interp`.

Measured repository delta (`git diff --stat` / `git log`):
- `main` has **0** commits ahead of `el0-interp` (`git log el0-interp..main` is empty), so branching from `main` introduces zero merge conflicts with upstream work.
- `el0-interp` carries **+11,815 / -354 lines across 78 files** — roughly 85% is machinery this design deletes (`crates/el0`, 335-page EL0 alias span, Track D placed exits, Bloom filter, `el0_returning`, trace cache, and ~25 test/case overrides).
- `exp-trace` adds another **+737 / -41 lines across 24 files** of `EXPERIMENT:` telemetry, `third_party/FEX` submodule changes, and `fexc.cpp` edits.

Building on `exp-trace` would force reverting ~10k lines before shipping and muddle every A/B comparison against `main`. Instead, extract only the exact reusable components from `el0-interp`:

1. **Decoder, flags, and vector tests** (`2eb354c5`, `48b6ebfa`, `39e926ba`, `d5b2bcf4`): copy `decode.rs` (365 LOC), `flags.rs` (235 LOC), `lockable()` (12 LOC from `exec.rs`), `tests.rs` hardware/fuzz vectors, and `stop_index` fallback histogram helpers into `crates/abi/src/tier0/`.
2. **Track C async compile skeleton** (`93a531cd`, `6a9a5239`, `f274b000`, `07927586`, `b1d4b6d4`): port `rings` / `ask.rs` / `tier0.rs` at Task 4, immediately stripping `Word` / `HINTS` / Bloom couplings and applying the five fixes in Section 6.2 of the spec.
3. **General runtime fixes worth keeping**: cherry-pick `29055814` (dispatch drains deferred links on served stop) and `71c1e17d` (shared translation exit shares absolute block and links directly — extended to `link_fast` per spec Section 3).

---

## Execution Style (Prototype-First)

- **Prove runtime speed early (Phase 1), promote end-to-end (Phase 2), then harden and gate (Phase 3).** Do not spend Phase 1 polishing rare instructions or hardening every concurrency corner before confirming EL1 compile latency (~0.5–1.0 µs/block) and Tier-0 execution speed (~1.3–1.6× FEX).
- **Preserve `main`'s `svc #LINK` (`lazy_links`) path:** Keep Track D's placed-exit machinery off/absent so steady-state Speedometer avoids the 11% placed-exit regression seen on `812372d2`.
- **Settings via TOML / `--set` only (AGENTS.md):** `debug.translation.tier0_k` (`0` = off / `main` baseline, `u32::MAX` = standalone `K = ∞` diagnostic, `512` = tuned default at cutover), `debug.translation.tier0_wait` (`false` default; `true` = synchronous promotion wait for deterministic tests), and `debug.translation.tier0_test`. No environment variables.
- **Testing & benchmarks:** Pure host unit tests run via `cargo test -p natemu-abi`; all VM tests and benchmarks run strictly through `tools/natemu-test` on one quiet Mac per comparison.

---

## Task 0: Branch Setup & Surgical Reuse (`el1-tier0` off `main`)

**Files:** `docs/superpowers/*`, `docs/README.md`, `crates/launch/src/debug.rs`, `crates/host/src/debug.rs`, `crates/abi/src/tier0/{decode.rs,flags.rs,tests.rs}`, `crates/runtime/src/{cache.rs,execution.rs}`

- [ ] Branch `el1-tier0` from `main`; commit the design spec, this plan, and `docs/README.md`.
- [ ] Cherry-pick `29055814` (drain deferred links on served stop) and `71c1e17d` (PIC→absolute sharing), extending `71c1e17d` to `link_fast`.
- [ ] Add launch debug keys `debug.translation.tier0_k` (default `0` during build-out), `debug.translation.tier0_wait` (`false`), and `debug.translation.tier0_test` (`0`) in `crates/launch/src/debug.rs` and `crates/host/src/debug.rs`.
- [ ] Extract `decode.rs`, `flags.rs`, `lockable()`, and `tests.rs` vectors from `el0-interp` into `crates/abi/src/tier0/` (no `exec.rs` or `trace.rs`).
- [ ] **Check:** `cargo check --workspace` passes and `tools/natemu-test run --tier smoke` passes with `tier0_k = 0`.

---

## Phase 1 — Fast Standalone Tier-0 Prototype (Prove Speed Early)

### Task 1: Pure `no_std` AArch64 Tier-0 Template Emitter (`crates/abi/src/tier0/`)

**Files:** `crates/abi/src/tier0/{mod.rs, decode.rs, a64.rs, liveness.rs, emit.rs, flags.rs, tests.rs}`, `crates/abi/src/lib.rs`

- [ ] **Single-page stack-buffered decode (`decode.rs` + `mod.rs`):**
  - Read guest bytes from a caller-provided slice starting at `rip & 0xfff` on already-marked `gpa0` (`bytes[..min(4096 - page_off, MAX_GUEST_BYTES)]`). Stop before any instruction that would cross byte `4096`, exceed 32 instructions, exceed `MAX_LINK_POINTS = 4` literal exits, or decode as `Shape::Stop` / `Shape::System` / `REP` string.
  - Continue past not-taken conditional branches (like `fexc --ext-conds 4`), stopping at `JMP` / `CALL` / `RET` / `JMP r/m` / stop-cuts.
- [ ] **Backward 6-bit flag liveness & `cf_inverted` (`liveness.rs`):**
  - Walk decoded instructions in reverse over `(CF, PF, AF, ZF, SF, OF)` treating every `Site`-emitting instruction, flag reader (`Jcc`/`CMOV`/`SET`/`ADC`/`SBB`/`PUSHF`), and block exit as a barrier.
  - Track 1-bit compile-time `cf_inverted: bool` (`SUBS`/`CMP` → `true`, `ADDS`/`ANDS` → `false`, emitting `cfinv` only when required by a consumer, `Site`, or exit).
  - For live arithmetic `ADD`/`SUB` (and logic ops with `x27 = x26` for `AF = 0`), materialize `PF`/`AF` in 2 instructions (`mov w26, wRes; eor w27, wLhs, wRhs`) matching `guest_flags` (`crates/abi/src/execution.rs:5352`).
- [ ] **AArch64 instruction encoder & ISA templates (`a64.rs` + `emit.rs`):**
  - Target FEX's exact `SRA` (`RAX..R15` = `[4,7,5,6,8,9,10,11,12,13,14,15,16,17,19,29]`, `x28` state base, `x0..x3, x20..x24, x30` scratch, `x26` PF, `x27` AF).
  - Support layout parameter for prologue size (`ENTRY_OFFSET + prologue_words`, initially `0` words for `K = ∞` standalone checkpoint, extended to 6 words in Task 3) and `NOP` (`0xd503_201f`) at `code + 4`.
  - Implement core integer ops:
    - Data movement & stack: `MOV`, `MOVZX`, `MOVSX`, `MOVSXD`, `LEA`, `XCHG` (reg + mem `SWPAL`), `PUSH`, `POP`, `LEAVE`, `NOP`, `FS`/`GS` overrides (`[x28, #FS_BASE/#GS_BASE]`), and exact `Site::segment` (`SEG_SS`/`SEG_FS`/`SEG_GS`/`SEG_DS`).
    - ALU & shifts: `ADD`, `SUB`, `ADC`, `SBB`, `AND`, `OR`, `XOR`, `CMP`, `TEST`, `INC`, `DEC`, `NEG`, `NOT`, `IMUL`, `SHL`, `SHR`, `SAR`, `ROL`, `ROR`.
    - Control flow & conditionals: `JMP`, `Jcc`, `CALL`, `RET`, `CMOVcc`, `SETcc`.
    - **Option 2B-lite `LOCK` + `XCHG [mem]`:** Reuse `lockable()` (cut illegal `LOCK` to FEX `#UD`); emit ARM64 LSE `SWPAL`, `LDADDAL`, `LDCLRAL`, `LDEORAL`, `LDSETAL`, `CASAL` (with `dmb ish` before `casal`) and `Site { kind: SWAP | ATOMIC, intent: INTENT_WRITE, data_reg: [Rt, Rs], ... }`. Cut rare `LOCK {ADC, SBB, NEG}`, `CMPXCHG8B/16B`, and all `REP` strings cleanly to FEX.
  - Enforce exact fault contracts:
    - **Commit-after-memory:** For RMW memory ops, `POP [RSP+disp]`, and `CALL [mem]`, perform loads/stores before committing `RSP`, guest GPRs, or visible flags (`Site::nzcv = 0`, `Site::cf_inverted` from insn start).
    - **Split-store `(STORE, SPLIT)` pairs:** For stores > 1 byte, place value in `store.data_reg`, test `(addr ^ (addr + width - 1)) & 0x1000`, branch to `split_stub: brk #2` (`Site { kind: SPLIT, guest_offset2: store.native_offset, ... }`).
    - **Exact 48-bit canonical `GUARD`:** `sbfx x0, xT, #0, #48; eor x0, x0, xT; cbnz x0, guard_stub` (`brk #1`).
    - Emit strictly ascending `Site` slice (no writeback, `WB_NONE`), literal exit stubs (`movz/movk x0, #rip; svc #LINK`), computed exit (`mov x0, xT; b dispatcher`), and `relink_stub` (`movz/movk x0, #rip; b DISPATCH_MISS`).
- [ ] **Check:** `cargo test -p natemu-abi tier0` validates instruction encodings, ascending `Site` invariants, and differential execution of single/multi-instruction integer, flag, memory, branch, and `LOCK` blocks against `natemu_abi::interp` and the `tests.rs` corpus.

### Task 2: EL1 Tier-0 Placement, Dedicated Chunks, and Standalone Speed Checkpoint (`K = ∞`)

**Files:** `crates/abi/src/execution.rs`, `crates/runtime/src/cache.rs`, `crates/runtime/src/execution.rs`

- [ ] **ABI metadata additions (`crates/abi/src/execution.rs`):**
  - Reserve `Block::flags` bit `TIER0 = 1 << 26` (verify disjoint from existing `BLOCK_UNUSED_FLAGS` / `TAIL_FLAG` / `GUARDED` / lower bits) and `Block::state` atomic bits `BLOCK_SUPERSEDED = 1 << 3`, `BLOCK_NO_PROMOTE = 1 << 4`.
  - Add `Block::body_entry_at(&self, base)` (equal to `entry_at` when no counter prologue; `code_va_at(base) + TIER0_BODY_OFFSET` when Candidate B counter prologue is active).
- [ ] **Separate Tier-0 chunk cursor & placement (`crates/runtime/src/cache.rs`):**
  - Add `store_tier0_chunk`, `store_tier0_used`, `store_tier0_end` to `cache::Control` (zeroed at store init and R5 store flush), claiming 256 KiB chunks linearly from `store::CODE_VA` with `hot_size = 0` (no hot/cold split, keeping Tier-1 hot chunks clean).
  - Add `cache::place_tier0(...)`: claim Tier-0 chunk space, copy emitted code (`0` at `JITCodeHeader`, `NOP` at `code + 4`) + `Site` slice + `LinkPoint` entries, build guard stub (`write_guard` jumps to `code + 4` == `entry` for non-PIC blocks), execute `ic ivau` across placed bytes, mark `PAGE_GENS` under R4/R7, publish `TIER0` record to L2, and fill L1.
  - Teach `cache::tail` (`crates/runtime/src/cache.rs`) to recognize and rewrite `relink_stub`'s `b DISPATCH_MISS` as `STOP_WORD`.
- [ ] **Resident compile hook (`crates/runtime/src/execution.rs`):**
  - Wire Tier-0 compile at step 4 of `find_from` when `tier0_k > 0`: check 64-bit, `PAGES_ON`, `REUSE != REUSE_OFF`, no `s.debug` / `TF` / `RF` / `DR7` / `AC` / `uncached_*` / `stop_at` / `reuse_fences`, normal-WB RAM `gpa0`.
  - **R4 fetch invariant:** `mark(gpa0)`, sample `PAGE_GENS[gpa0]`, and run `split_wait` *before* slicing guest bytes from `guest_ram()`. If instruction 0 crosses a page or hits `Shape::Stop`/`System`, fall through to `hvc #TRANSLATE` or `system_decode`.
  - Keep lightweight `stop_index` fallback histogram + per-stage EL1 compile counters (`mark`, decode, emit, `ic ivau`, publish) in runtime timing output.
- [ ] **Prototype Checkpoint 1 (measure & tune speed before moving on):**
  - Run `tools/natemu-test run` smoke + `bench` cases `boot-startup` and `guest-build` (`tier0_k = u32::MAX` vs `0`) on M2 Max.
  - Inspect EL1 compile breakdown (µs/block), `stop_index` top cut opcodes, and standalone `wall2_s` execution ratio vs `K = 0`.
  - Fix any obvious emitter/codegen hotspots (e.g., high-frequency missing opcodes shown by `stop_index` such as `CDQ`/`CQO`/`BT`/`BSWAP`/`POPCNT`/`TZCNT`/`LZCNT`, `ic ivau` batching, or redundant flag/address instructions) before Phase 2. Defer obscure fault/corner hardening to Phase 3.

---

## Phase 2 — Candidate B Counters, Async Tier-1 Promotion & L2 Superseding

### Task 3: Candidate B Per-vCPU Inline `u16` Counters & `svc #PROMOTE`

**Files:** `crates/abi/src/execution.rs`, `crates/host/src/memory.rs`, `crates/abi/src/tier0/emit.rs`, `crates/runtime/src/cache.rs`, `crates/runtime/src/execution.rs`

- [ ] **Per-vCPU 64 KiB counter table (`crates/abi/src/execution.rs` + `crates/host/src/memory.rs`):**
  - Reserve 16 pages (`TIER0_COUNTS`: `64 KiB = 32,768` `u16` entries) per vCPU in `LOOKUP_BYTES` (update `LOOKUP_BYTES` asserts cleanly), zeroed at store init and R5 store flush.
  - Map the 16 counter pages inside `guest_state_alias` (`crates/host/src/memory.rs`) using the existing L3 `leaf` page table (zero extra page-table pages):
    - When `leaf_idx = (va >> 12) & 511 <= 494`, map counters at `va + 2*4096 .. va + 17*4096` (so `[va - 4096]` and `[va + 4096]` remain unmapped guard pages!).
    - When `leaf_idx > 494`, map counters at `va - 17*4096 .. va - 2*4096` (keeping `[va + 4096]` and `[va - 4096]` unmapped).
    - Pass the signed page offset base (`+2` or `-17`) to Tier-0 codegen via `Control` so `tests/system` `frame-randomization` (`before-*`, `after-*`, `guard-*`) continues to pass unmodified.
- [ ] **Counter prologue & `promote_stub` (`crates/abi/src/tier0/emit.rs` + `crates/runtime/src/cache.rs`):**
  - Emit the 6-word prologue (`TIER0_BODY_OFFSET = 32` for 16-byte aligned body after `NOP` at `code + 4`) indexed by `hash(rip) & 0x7fff`:
    ```asm
    add/sub x1, x28, #<cnt_page>, lsl #12
    ldrh    w2, [x1, #<cnt_off>]
    add     w2, w2, #1
    strh    w2, [x1, #<cnt_off>]
    and     w1, w2, #0x81ff      // bitmask from tier0_k (e.g. 512) + 0x8000 latch; flag-free
    cbz     w1, promote_stub     // promote_stub: orr w2, w2, #0x8000; strh w2, ...; movz/movk x0, #rip; svc #PROMOTE
    ```
  - Update `guard_stub` / `Block::entry_at` / `Block::body_entry_at`: `entry()` stays `code + 4` (the `NOP`, so both `Form::Local` and `guard_stub` jump to `NOP`), while `doorbell` and `rf_owns` (`crates/runtime/src/execution.rs`) treat `entry_at..body_entry_at` for `TIER0` as `at_entry` (identical to `PIC`'s `full_entry..entry` range check: no `TAIL`, preserves `RF` and `shadow_entry`).
- [ ] **R5-safe `svc #PROMOTE` handler (`crates/abi/src/execution.rs` + `crates/runtime/src/execution.rs`):**
  - Define `svc::PROMOTE`; recognize `esr` / `svc::PROMOTE` from Tier-0 `promote_stub` PCs in `execution.rs`.
  - On `svc #PROMOTE`: bank full guest state (`NZCV`, `PF`, `AF`, `x0 = rip`, preserving `RF` / `shadow_entry`), temporarily post/log promotion trigger (wired to real ring in Task 4), and re-enter via `dispatch(&mut s)` — never returning directly to `elr`.
- [ ] **Check:** `tools/natemu-test run system frame-randomization frame-randomization-1` and `boot-startup` smoke pass with inline counters enabled and `svc #PROMOTE` stubbed to dispatch.

### Task 4: Fixed Async Promotion Pipeline + L2 Superseding & Forwarding

**Files:** `crates/abi/src/{tier0_rings.rs,shared.rs,pool.rs}`, `crates/runtime/src/{cache_s1.rs,cache.rs,execution.rs,execution/ask.rs}`, `crates/host/src/{execution.rs,execution/tier0.rs}`

- [ ] **Port & fix async promotion rings + worker (`tier0_rings.rs`, `ask.rs`, `tier0.rs`, `pool.rs`):**
  - Port `rings` (`crates/abi/src/tier0_rings.rs`), `ask.rs`, and `tier0.rs` (dropping `Word`, `HINTS`, `Bloom`, and `el0side` completely) with the five spec fixes:
    1. `l2_holds_tier1` checks specifically for `!TIER0` so a live `TIER0` block never suppresses its own promotion; `SYNC` (e.g. `UNSUPPORTED_FORM`, `halved`, unmapped page 1) or `FAILED` atomically latches `BLOCK_NO_PROMOTE` on `tier0_id` (`Block::state`).
    2. Expand `Completion` (~72–80 B) to carry self-contained per-requester fields (`rip`, `context`, `frames: [u64; 2]`, requester's own `generation` and `slot_epoch`, `tier0_id`, `pool`, `kind`) so `ask::completed` never re-reads `request_at(c.seq)` (eliminating `stale_seq`).
    3. Remove cross-page discard in `tier0.rs` when `frames[1]` is supplied; fix `Publisher::publish` in `pool.rs` to return existing offset on `Published::Already`; in `ask::placed`, use `pool.fetch(pos, &mut staging)` + `page_record::answer_peek` for `gpa0` (`flags0`) and `gpa1` (`flags1` when crossing) + full `publish_and_prelink` into **Tier-1 chunks**.
    4. Set `SPIN = Duration::ZERO` and `pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0)` on worker threads.
    5. Drain `ask::install` inside `find_from`; have `miss_fast`, `guard_miss_fast`, and `link_fast` read `ask::results_pending()` (single atomic load) and decline to `find_from` only when completions await. Support `tier0_wait` via `barrier_leave_host` in `svc #PROMOTE` for deterministic testing.
- [ ] **L2 `TIER0 → TIER1` upgrade rule (`shared.rs` + `cache_s1.rs` + `execution.rs`):**
  - Extend `shared::Probe` with `Upgrade(u32)` and `publish_probe(new, cand)`:
    - `new` `TIER1` vs `cand` `TIER0`: match `(rip, context, gpa0, spec)` (allowing 1-page or 2-page `Tier1` to upgrade 1-page `Tier0`) → `Probe::Upgrade`.
    - `Table::publish_capped`: do **not** increment `l2_live` when replacing a live `Upgrade` slot in place. If `Tier1` claims an earlier `Dead` slot (`Published::Here`), `ask::placed` marks `tier0_id` `BLOCK_SUPERSEDED` atomically.
    - `new` `TIER0` vs `cand` `TIER1`: return `Probe::Match` only when `cand.source_gpa == new.source_gpa` (1-page `Tier1`), else `Probe::Other`.
  - Reject `BLOCK_SUPERSEDED` in `execute_match`, `lookup_peek`, `guard_missed`, `resolve_fast_target`, `link_fast`, `sys_commit`, and `link_placed`; keep accepting `BLOCK_READY && !BLOCK_DEAD` in `block_at`, `aborted_slow`, `step_from`, `doorbell`, and `cache::tail`.
- [ ] **R2-safe entry forwarding (`cache.rs`):**
  - On `Tier1` install superseding `tier0_id`, set `BLOCK_SUPERSEDED` (`Release`), update installing vCPU's L1, and check `armed_count == 0`, `!limited`, and `behind(tier1.stamp) == 0` (else enqueue on epoch-tagged `queue_forward`, revalidating epoch / `!is_dead` / `!armed` / `!limited` on drain).
  - Patch `tier0.code + 4` (`NOP`): `NOP → b tier1_entry` when same-page and within ±128 MiB; otherwise `NOP → b relink_stub` (`movz/movk x0, #rip; b DISPATCH_MISS`).
- [ ] **Prototype Checkpoint 2 (end-to-end performance & sweep):**
  - Run `boot-startup`, `guest-build` (`boot`, `wall1_s`, `wall2_s`), `guest-paper`, and `speedometer-natemu` against `main` on one quiet Mac, plus `K = 256 / 512 / 1024` sweep (and optional Candidate A A/B if counter prologue overhead shows up).
  - Verify cold-start gains, ≥70% `fexc` compile reduction, Run-2 ≤ `main`, Speedometer / PTI non-regression, Tier-1 hot-zone density, `resets.{code,records}`, and zero 4-core M4 P-core contention.

---

## Phase 3 — Hardening, Directed Concurrency Tests, Review & Gate

### Task 5: Edge-Case Hardening, Directed Tests & Independent Review

**Files:** `crates/abi/src/tier0/`, `tests/{system,smp,faults}/`

- [ ] Audit and fill remaining high-leverage decoder/emitter edge cases flagged by `stop_index` and differential fuzzing across `tests/interp` and `tests/programs` (8/16/32/64-bit operand sizes, `CF/PF/AF/ZF/SF/OF`, segments, `LOCK` atomics, `#PF`/`#GP`/`#SS`/`#UD` fault boundaries).
- [ ] Add directed regression cases under existing `tests/` families (`tests/system`, `tests/smp`, `tests/faults`, following `tests/README.md` and `family.toml` launch conventions):
  - Two vCPUs sharing `gpa0` with differing page-1 mappings across `TIER0 → 2-page TIER1` promotion.
  - Store flush reclamation while a vCPU is stopped in `svc #PROMOTE` / `tier0_wait`.
  - Doorbell interrupt at every promotion/forwarding word (`NOP`, prologue `entry..body_entry`, `relink_stub`, `svc #PROMOTE`).
  - Alias write / split-store / split-lock second-page fault during an RMW with live arithmetic flags.
- [ ] Run `tests/system`, `tests/smp`, `tests/faults`, `tests/programs`, and `tests/static` under both `tier0_wait = false` and `tier0_wait = true`.
- [ ] Request an independent code review from a separate model/subagent focused on R1–R7 invariants, `Probe::Upgrade` / `l2_live`, `BLOCK_SUPERSEDED`, `svc #PROMOTE` R5 safety, and cross-page `ask::placed`.

### Task 6: Cutover Default, Gate Verification & Documentation

**Files:** `crates/launch/src/debug.rs`, `docs/design/translation.md`, `docs/guide/configuration.md`, `docs/dev/benchmarks.md`, `docs/README.md`, `docs/retired.md`

- [ ] Set default `debug.translation.tier0_k` to the chosen threshold (target `512`).
- [ ] Run `tools/natemu-test run --gate` (split across Macs if needed per `docs/dev/testing.md`).
- [ ] Update `docs/design/translation.md`, `docs/guide/configuration.md`, and `docs/dev/benchmarks.md` (measured M4 numbers in the same change), and retire temporary plan/draft files per `docs/dev/workflow.md`.

---

## Known Pitfalls & Out of Scope

**Known pitfalls verified against `main` during planning:**
1. **`run_frame_randomization.py` guard pages (`va ± 4096`):** Never map counter pages at `va + 4096` or `va - 4096`; offset the 16 counter pages past the 1-page guard (`±2..±17` pages inside `leaf`).
2. **`guard_stub` jump target (`crates/abi/src/execution.rs:3278`):** For non-PIC `GUARDED` blocks, `write_guard` jumps directly to `self.entry() - CODE_VA` (`code + 4`). Placing `NOP` at `code + 4` and starting the counter prologue at `code + 8` ensures a single `NOP` patch at `code + 4` forwards both `Form::Local` links and `GUARDED` L1/guard entries simultaneously without patching `guard_stub`.
3. **`l2_live` accounting (`crates/abi/src/shared.rs:164`):** In-place `Probe::Upgrade` reuses an already-counted live slot and must **not** call `l2_live.fetch_add(1)`.
4. **`store::Layout::records_bytes = 2 * code_bytes()`:** Compact Tier-0 blocks with dense `SPLIT` `Site` entries (80 B/site) can pressure `resets.records` before `resets.code`; monitor `resets.{code,records}` in Checkpoint 2.
5. **`Pool` duplicate publishing:** Fix `Publisher::publish` on `Published::Already` so merged requests still receive a valid `Completion::pool` offset.

**Out of scope for this plan:**
- 32-bit / compatibility mode in Tier-0 (stays synchronous `fexc`).
- FP / SIMD / x87 / `REP` strings / `LOCK {ADC, SBB, NEG}` / `CMPXCHG8B/16B` in Tier-0 (cut to FEX).
- Static in-page loop blocks in Tier-1.
- `B → B` reverse-link patching for `Tier1_A → Tier0_B` edges (deferred unless post-Tier-0 profiling shows `Tier1 → Tier0 → Tier1` double-hops cost meaningful time).
