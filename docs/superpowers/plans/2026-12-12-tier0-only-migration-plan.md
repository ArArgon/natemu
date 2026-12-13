# Step 1 Migration Plan: Clean EL1 Tier-0-Only Mode (No Promotion)

Status: reviewed and revised (2026-12-12).

## 1. Context & Goal

After multiple promotion/reclaim rewrites on `el1-tier0`, the template compiler itself (`crates/abi/src/tier0/`) is self-contained and sound in direction, while promotion, partial two-half reclaim, caller back-patching, and cross-tier forwarding introduced recurring correctness and performance defects.

We are resetting to a 3-step strategy:
1. **Step 1 (this plan):** Publish a **correct, reasonably performing EL1 Tier-0-only mode (no promotion)** on top of `main` (`69bec801`), alongside the existing synchronous blocking `fexc` mode, with lightweight compilation/coverage counters (`Tier0Stats`).
2. **Step 2 (next, data-gated):** Iterate and evaluate candidate single-block promotion designs on top of Step 1's clean baseline and measurements, obeying the five promotion constraints documented in `docs/design/translation.md`.
3. **Step 3 (stretch, optional):** Evaluate multiblock / PGO advancement only if post-Step-2 profiling warrants it.

Step 1's goals:
- Support both **(1) old mode** (`debug.translation.tier0 = false`, default: `main`'s synchronous blocking `fexc`) and **(2) Tier-0 mode** (`debug.translation.tier0 = true`: synchronous EL1 Tier-0 compile on miss, falling back to synchronous blocking `fexc` when Tier-0 declines).
- Keep Tier-0 blocks on `main`'s exact unified-store lifetime and invariants (**R1–R7** in `docs/design/translation.md`): same L2, same `Block` record layout, same direct/guarded/checked links, same PIC sharing, same R4 page-gen kill, same R5 whole-store flush.
- Keep Tier-0-off overhead within measurement noise (aspirationally zero): no R0 reservation, no fast-path checks, no extra `Block` fields.
- Measure Tier-0-only vs `main` on the Mac mini M4 (cold start, steady state, `Tier0Stats` coverage and `stop_index`) to establish the empirical baseline for Step 2.

---

## 2. Branch & File Scope

Create a fresh branch from `main` (`69bec801`), e.g. `tier0-only`. Keep `el1-tier0` untouched as a reference until Step 1 merges.

### 2.1 Template compiler (`crates/abi/src/tier0/`)
- Port `a64.rs`, `decode.rs`, `emit.rs`, `flags.rs`, `liveness.rs`, `mod.rs`, `tests.rs` from `el1-tier0` and export `pub mod tier0` in `crates/abi/src/lib.rs`.
- **Fix confirmed ZF bug + encoder guard:**
  - In `crates/abi/src/tier0/emit.rs` (lines `1508`, `1588`, `1863`, `1915`), replace `cmp_imm(w, XZR, 0, false)` (which encodes `subs wzr, wsp, #0` because `SUBS (immediate)` interprets `Rn=31` as `SP`/`WSP`) with `subs_reg(w, XZR, XZR, XZR)` (`cmp wzr, wzr`).
  - Add `debug_assert_ne!(rn, XZR)` to `add_imm`/`adds_imm`/`sub_imm`/`subs_imm`/`cmp_imm` in `crates/abi/src/tier0/a64.rs` so `Rn=31` can never silently encode `SP` again.
  - Add unit tests in `crates/abi/src/tier0/tests.rs` verifying `ZF=1, CF=0, SF=0, OF=0, PF=1, AF=0` for `and r, 0`, `xor r, r`, and `sub r, r` with non-zero `SP`.
- **Trim promotion-only emission & cheap codegen wins:**
  - Remove `promote_stub`, `relink_stub` (4 trailing `NOP`s / 16 bytes per block — never coming back under Step 2's principles), and the 6-word counter prologue emission (`prologue_words = 0` always in Step 1).
  - Keep `relocs` emission (`emitted.relocatable`) so `main`'s existing PIC sharing (`cache::share`) applies to Tier-0 blocks cleanly.
  - Check whether `MAX_INSNS` can be raised (e.g. `32 → 48` or `64`) while keeping `Tier0Scratch <= STAGING_BYTES`. Defer new opcode additions (`SHLD`/`SHRD`, `POPCNT`, `DIV`/`IDIV`, `0F 38`/`0F 3A`) until Step 1's `stop_index[512]` data shows the actual top cutters.

### 2.2 Settings & Stats
- `crates/launch/src/debug.rs` and `crates/host/src/debug.rs`:
  - Add `debug.translation.tier0: bool` (default `false`) — enable EL1 Tier-0 compilation on miss.
  - Add `debug.translation.tier0_test: u32` (default `0`) — test hook bits (`bit 0`: also admit CPL0 supervisor code to Tier-0 for directed tests).
- `crates/abi/src/execution.rs`:
  - Add `TIER0` flag bit (`1 << 26`) to `Block::flags` (diagnostics/stats only). Do **not** add any new fields to `Block` or `cache::store::Header`.
  - Add `Control::tier0: u64`, `Control::tier0_test: u64`, and trimmed `Tier0Stats`:
    - Keep: `blocks_compiled`, `blocks_cut`, `blocks_system`, `blocks_cross_page`, `blocks_full`, `code_bytes`, `guest_bytes`, `guest_insns`, `mark_ticks`, `decode_ticks`, `emit_ticks`, `icache_ticks`, `publish_ticks`, `stop_index: [u64; 512]`.
    - Drop: all 10 `promotes_*` fields.
- `crates/host/src/execution.rs`:
  - Wire `tier0` and `tier0_test` into `ControlWords` / `Control`.
  - Expose `Tier0Stats` in the existing control-socket stats JSON (`k1.tier0`).
  - Leave store region sizing and `crates/host/src/execution/diag.rs` completely unchanged (no R0 reservation, no `tier0_rec_base`).

### 2.3 Runtime Integration (`crates/runtime/src/`)
- `crates/runtime/src/execution.rs`:
  - Place `try_tier0` inside `reused()` (right after `apply_first(s, true, walks)` and `template` lookup, and before `pooled()`), returning `None` immediately when `cache::control().tier0 == 0`.
  - Keep the CPL3-only default (`cache::user(context) || cache::control().tier0_test & 1 != 0`), single-page RAM-only check, R4 mark + `PAGE_GENS` sample + `split_wait` + `dmb ish`, and debug/stepping/fence/stop_at exclusions.
  - Decline in `try_tier0` when `cache::control().reuse == cache::REUSE_CHECK` (so `find_from`'s `REUSE_CHECK` byte-comparison against FEX does not halt on Tier-0 code).
  - Keep `Tier0Scratch` in `STAGING_VA` (compile-time size assertion `<= STAGING_BYTES`).
- `crates/runtime/src/cache.rs`:
  - Add a minimal `place_tier0`:
    - Calls `reserve_store_code(size, lead, 0)` directly (same as `cache::share`: `SegFill::reserve` skips hot/cold splitting when `hot == 0` and places linearly) and allocates records from `main`'s normal record arena. This avoids a separate chunk cursor and keeps `reclaim_store_stopped`, `StoreCommit`, `reset()`, and `init()` untouched.
    - Relocates `dispatch_exit`, writes the guard stub (`write_guard`), synchronizes I-cache, copies `sites` + `relocs`, and calls `main`'s existing `publish_and_prelink` into the normal shared L2.
    - On `PlaceOutcome::Full`, falls back cleanly through `handle_store_full` (existing whole-store flush barrier) just like `place`.
  - Preserve `TIER0` in `cache::share` and `cache::copy` flag whitelists so PIC/copied Tier-0 blocks remain identifiable in stats/sampling.
- **Explicitly untouched:** `miss_fast`, `link_fast`, `guard_miss_fast`, `cache_s1.rs`, `store_barrier` / `reclaim_store_stopped`, `cache::tail`, `diag.rs`.
- **Explicitly NOT ported:** `tier0_rings.rs`, `execution/ask.rs`, `host/execution/tier0.rs`, `publisher.rs` changes, R0 partitioning, two-half reclaim, `TIER0_L2`, `tier0_code_live` checks, forwarding, back-patching, `sync_promote_tier0`, `guard_stop` layout 5.

---

## 3. Tests & Verification

1. **Unit & layout tests:**
   - `cargo test -p natemu-abi tier0` (including new `cmp_imm(XZR)` zeroing-idiom tests).
   - `pytest testkit/tests/test_layout.py` and `tests/static/check_resident_stack.py`.
2. **Directed Tier-0 VM tests (declared via `family.toml` `[suite.cases.<n>.launch]`):**
   - Port `tests/faults/run_tier0_rmw_fault.py` (`tier0-rmw-split-flags`) with `debug.translation = { tier0 = true, tier0_test = 1 }` (it runs in CPL 0), drop its `'promote'` tier, and check `k1`'s host translate counter instead of the removed `fexc_compiles`.
   - Write clean Tier-0-only cases in `tests/system/run_tier0.py` (doorbell/tail stop on a Tier-0 block, cross-page/CR3 execution, and `Tier0Stats` verification: `blocks_compiled > 0` when `tier0 = true` and `== 0` when `tier0 = false`), dropping `el1-tier0`'s promotion/`guard_stop` layout 5 assertions.
3. **Correctness sweeps:**
   - `tools/natemu-test run --tier smoke` at default (`tier0 = false`).
   - Targeted `faults`, `system`, `smp`, `guest` runs with `tier0 = true` to shake out any remaining Tier-0 codegen or site-recovery bugs before merging.
   - Full `tools/natemu-test run --gate` (split across Macs) before merging into `main`.
4. **Mac mini M4 benchmark measurements (Step 1 → Step 2 gate):**
   - `main` vs `tier0-only` (`tier0 = false`): confirm within noise on `hackbench` and `desktop-kde-browser`.
   - `main` vs `tier0-only` (`tier0 = true`): `desktop-kde-browser` (boot + Chromium/Firefox first launch), `speedometer-natemu`, and 1-vCPU standard guest suite, recording `Tier0Stats` (coverage, `stop_index`, compile ticks, code bytes, capacity flushes).

---

## 4. Documentation Updates

1. **`docs/roadmap.md`:**
   - Add a **Desktop Experience** section under **MU (Usability)** with goals:
     - Responsive experience: faster boot time and snappy application launches.
     - Better browser performance hindered by synchronous compilation.
     - `[stretch goal]` Better peak hot performance achieved by PGO.
     - Non-regression bar (Tier-0-off within noise of `main`; no warm steady-state regressions), named exit bench cases (`desktop-kde-browser`, `speedometer-natemu`, 1-vCPU standard suite), and a note on non-translation desktop costs (shadow paging, inline checks/L1i).
   - Record the 3-step tiered-translation sequence (Step 1 Tier-0-only → Step 2 single-block promotion candidates → Step 3 optional PGO/multiblock).
2. **`docs/design/translation.md`:**
   - Document the EL1 Tier-0 compiler as built (subset, ABI contract, commit-after-memory exactness, single-page cut, `hot_size = 0`, PIC `relocs`, unified store integration, `Tier0Stats`, two modes).
   - Add a **Promotion design constraints** section recording the 5 required principles:
     1. Entry-only hand-over (no partial incoming-caller tracking).
     2. Quiescent bulk reclaim (no live ID reuse, no selective per-vCPU purge or scattered epoch checks).
     3. Strict lifetime ordering (no long-lived → short-lived direct links or guard forwards).
     4. Near-zero off-path cost and clean fast paths (no R0 reservation when off; no promotion draining on `miss_fast`/`link_fast`).
     5. Branch reach is an optimization, never a correctness invariant; promote only the hot minority to preserve spatial locality.
   - Add a concise **Ruled-out designs** list (`el0-interp`, `exp-trace`, `el1-tier0` partial-reclaim / caller-patching promotion).
3. **`docs/retired.md` and `docs/README.md`:**
   - Retire `docs/superpowers/plans/2026-12-12-tier0-only-migration-plan.md` when Step 1 lands (`2026-12-10-el1-tier0-compiler-*` exist only on `el1-tier0`, not on `main`).
