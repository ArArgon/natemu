# EL1 Tier-0 Template Compiler and Asynchronous Tier-1 Promotion: Design

Status: design specification, December 10, 2026 (replacing the EL0 interpreter explored on `el0-interp` and `exp-trace`). Design choices locked after independent review (`pro` and `codex`); implementation and execution plans stay separate.

## 1. Context and problem statement

### What the EL0 interpreter proved and where it fell short

The December 7 EL0 interpreter design ([2026-12-07-el0-interpreter-design.md](2026-12-07-el0-interpreter-design.md)) aimed to hide FEX compile latency on cold blocks and cut translation requests by interpreting blocks for `K` runs at EL0 while compiling asynchronously on the host. Measured on the `el0-interp` and `exp-trace` branches, cold starts improved, but steady-state performance regressed and overall gains fell well short of expectations:

- **Cold starts improved:** On `guest-build-el0-profile` (M2 Max, 1 vCPU, `.natemu/runs/20261210-020607-2e20`), boot time fell from **2.81 s** (`K = 0`) to **2.22 s** (`K = 2`) and **2.10 s** (`K = 8`). On M4 (`812372d2`), `guest-paper` fell from ~19.55 s to ~16.70 s / 16.20 s.
- **Steady state regressed:** On the same `guest-build-el0-profile` run, Run 2 (`wall2_s`, where the store is already warm and interpreter time is 0.011 s) slowed from **6.58 s** (`K = 0`) to **6.92–7.32 s** (`K = 2`) and **7.09 s** (`K = 8`); compiled EL0 execution (`guest_s`) slowed by **+8.6%** (`5.806 s → 6.303 s`) even with identical host compile time (`0.056 s` vs `0.066 s`). On M4 Speedometer (`812372d2`), `K = 2` scored ~4.07–4.15 against `K = 0` / `main`'s ~4.00 (+2–3%), well below Stage 0's projected +8–11%, while PTI (`2.36` vs `2.44`), warm builds, LuaJIT, and Web Tooling regressed.

### Five architectural root causes

Measurements on `20261210-020607-2e20` and `el0-interp` isolate five structural causes rather than mere interpreter instruction speed:

1. **Async + delayed placement shatters hot-zone spatial locality.** Comparing `blk` dumps across `K = 0`, `K = 2`, and `K = 8` shows **99.6%** of common user blocks have byte-identical ARM64 machine code (`92,570 / 92,968`). At `K = 0`, synchronous compile-on-first-use places blocks in dynamic execution order (`A` calls `B` → `B` lands next to `A`). With the interpreter + async queue, `STOP` blocks (FP/SIMD) place synchronously while interpreted blocks wait 1–44 ms in a 3,550-deep queue or drop (`stale_seq`) and install much later out of order. Median hot-copy distance between adjacent RIPs (≤64 B, same page) jumps from **304 B** (`K = 0`) to **75.5 KiB** (`K = 2`, **248×**) and **507 KiB** (`K = 8`, **1,474×**); host 16 KiB pages spanned per guest 4 KiB page grows from **8.74** to **12.96** (+48%) and **15.24** (+81%), degrading L1i/iTLB locality permanently through Run 2.
2. **Producer-consumer breakdown in the async pipeline.**
   - `rings::REQUESTS` is 256 entries while the worker queue backs up to `w_depth_max = 3,550`. Because `ask::completed` re-reads `request_at(c.seq)` (`crates/runtime/src/execution/ask.rs`), **26% of asks (`44,818 / 172,259`)** hit `stale_seq` and fall back to `READY` + another trap.
   - `WORKERS` is capped at `1` (`3d396f16` showed >1 spinning worker regressed both 1- and 4-vCPU guests on 4-P-core Macs). One ~12 µs worker cannot drain bursts, so **90.1% of interpreted runs (`1,275,108 / 1,415,261`)** are on blocks whose compile is already pending.
   - Redundant pool probing adds `3.1×` `pool_calls` (`588k` vs `190k`, **+0.27 s**): `find_from` probes `pooled()` before `may_enter`, and `ask::placed` ignores `Completion::pool` and re-probes from scratch. `Code::System` requests also route to the worker (`10.4k` `failed`).
3. **EL0/EL1 split + `lazy_links` trap amplification.** Re-enabling `lazy_links` (`812372d2`) avoided the 11% placed-exit regression, but every compiled exit to an uncompiled target now traps `svc #LINK` → `bank()` → `find_from` → `el0side::may_enter` → `el0side::enter` (`423,622` entries on `guest-build`: **0.70 s** in EL1 entry overhead + **0.31 s** in `el0_run`, ~75 ns/guest instruction). Warm L1 misses also pay Bloom filter probes (`408k–491k` declines in Run 2), `el0_returning` overhead on every `eret`, and 6–10× more checked PIC transfers (`71c1e17d` missed `link_fast`).
4. **The 3–200 execution dead zone and 4-P-core contention.** `fexc` + host + admission costs ~12–15 µs/block; an interpreter costs ~300–1,000 ns/block amortized. Blocks run 3–200 times (~40%+ of blocks in JIT/web workloads) are too cold for a 15 µs full-SSA FEX compile and too hot for an interpreter, especially on 4-vCPU/4-P-core Macs with zero spare P-cores.
5. **Profile-based linear traces (`exp-trace`) and Tier-2 trunks (`exp-tier2-stage0`) target the wrong bottleneck.** Core FEX blocks (`--ext-conds 4`) are already near user-mode FEX instruction count (`~657G` vs `~616G` on Speedometer). Tail duplication in `exp-trace` doubled `user guest_bytes` (`4.46 MB → 9.84 MB`), reduced PIC sharing, and exploded `l1_miss_traps` (`2.95M` at `K = 8`).

### Core design choice

Replace the EL0 interpreter with a **fast, single-pass x86-64 → ARM64 Tier-0 template compiler inside EL1 (`crates/runtime`)** that emits directly to FEX's exact runtime ABI, paired with **asynchronous Tier-1 FEX promotion** (reusing the existing `tier0.rs` / `ask.rs` / `rings` skeleton) for hot blocks only, placed into **separate Tier-0 and Tier-1 code chunks**.

Because Tier-0 code already executes natively at near-FEX speed, promotion can wait until `K ≈ 256–1024`, eliminating ~75–85% of FEX compiles, avoiding P-core starvation (promotion workers can run non-spinning on E-cores), and keeping both cold and warm execution completely inside natemu's existing L1/L2/guard-stub/direct-link machinery.

---

## 2. Goals, non-goals, and anti-goals

### Goals
- **Fast synchronous cold translation (~0.5–1 µs/block in EL1):** Zero VM exit (`hvc`), zero FEX IR/register allocation, zero host admission round trip for covered 64-bit blocks.
- **Near-native execution in the 1–500 run band:** Eliminate the 3–200 execution dead zone and the 50–100× interpreter slowdown.
- **75–85% fewer FEX compiles:** Promote only hot blocks (`K ≈ 256–1024`), cutting host CPU time, `fexc` time, and worker queue depth.
- **Preserve and improve spatial locality:** Tier-0 compiles synchronously in execution order; promoted Tier-1 blocks pack densely into separate Tier-1 hot-zone chunks without cold-block clutter.
- **Zero P-core contention:** Reuse the async worker skeleton for Tier-1 promotion with zero spin and E-core QoS, while keeping a synchronous mode (`tier0_wait`) for deterministic testing.
- **Simpler, leaner codebase:** Delete the entire EL0 interpreter blob (`crates/el0`), 335-page EL0 alias span, Bloom filter, hint table, `el0_returning` per-`eret` overhead, and vouch-only CTLB/GTLB entries.

### Non-goals
- **32-bit / compatibility mode in Tier-0:** Keep synchronous `fexc` for 32-bit code (deferred until workload demand).
- **FP / SIMD / AVX / x87 in Tier-0:** Unsupported instructions cut the Tier-0 block cleanly and fall back to synchronous `fexc` (or EL1 system decode for privileged/system instructions).
- **Profile-based linear traces or multi-entry multiblock:** Tier-1 remains single-entry `fexc --ext-conds 4`.
- **Dynamic recompilation of FEX blocks (Tier-2):** Out of scope.

### Anti-goals
- Any x86 semantic, fault (`#PF`/`#GP`/`#SS`/`#DE`/`#UD`), alignment (`#AC`), watchpoint, interrupt-boundary, or SMC divergence from FEX's `slice1` behavior.
- Any weaker host containment: Tier-0 runs in EL1 resident (same trust base as `cache::share`, `write_slot`, `write_guard`), and generated code runs at EL0 with identical hardware page isolation and `Site` contracts.
- Steady-state regressions on warm workloads (`guest-build` Run 2, `speedometer-natemu`, `web-tooling`, or PTI).
- Background worker spinning or P-core contention on 4-core Macs.

---

## 3. End-to-end execution and lookup flow

At a miss (`miss_fast` / `find_from` in `crates/runtime/src/execution.rs`) or an unlinked direct exit (`linker` / `link_fast`):

1. **L2 lookup:** Probe shared L2 for `(rip, context, gpa0)` (and `gpa1` if crossing). If a live Tier-1 block exists, enter it; otherwise, if a live Tier-0 block exists, enter it.
2. **Reuse / PIC `TRANSLATION` lookup:** Check frame-keyed `TRANSLATION` reuse (`reuse`). If an already-promoted Tier-1 PIC translation covers this `(gpa0, offset, context)`, share/place it immediately — cross-process reuse picks up Tier-1 work without re-warming Tier-0.
3. **Skip `pool_lookup` on cold misses:** Do not probe the template pool before Tier-0 compilation. The template pool is used directly via `Completion::pool` when installing async Tier-1 promotions (and on synchronous FEX misses if desired).
4. **Tier-0 eligibility & EL1 compile:** If all eligibility conditions hold:
   - 64-bit mode (`!cache::bits32(context)`), `pages == PAGES_ON`, `reuse != REUSE_OFF`, `guards_on()` (or guarded path), `tier0_emit` enabled;
   - No active debug/stepping/special state (`s.debug == 0`, `TF`/`RF`/`DR7`/`AC` clear, no `uncached_*`, `rip != s.stop_at`, `rip` not in `reuse_fences`);
   - Walked first page `gpa0` is RAM/normal-WB (not MMIO/UC) and first instruction decodes in the Tier-0 set without hitting a `System` instruction or crossing a page on instruction 0;
   - **Then:** mark `gpa0`, sample `PAGE_GENS[gpa0]` (under R4/R7), compile synchronously in EL1 into a staging buffer, place into a **Tier-0 code chunk**, publish to L2 as `TIER0` (`BLOCK_READY`), fill L1 / link, and enter immediately.
5. **Fallback to synchronous `fexc` / system decode:** If ineligible (FP/SIMD/32-bit/complex opcode, page-crossing instruction 0, `stop_at`/debug/fence, or `Code::System`), fall through unchanged to `hvc #TRANSLATE` (`fexc` + admission) or EL1 `system_decode`.

**Direct exits (`svc #LINK`):** Keep `main`'s `svc #LINK` path (`lazy_links` enabled; Track D's placed-exit machinery stays off/removed, avoiding the 11% `K = 0` Speedometer regression measured in `812372d2`). When a compiled block's direct exit hits an uncompiled target, `linker` runs steps 1–5 above and patches the exit word normally. Note: apply `71c1e17d`'s shared→absolute PIC target promotion to `link_fast` as well as `linker` so steady-state PIC edges are not left checked.

---

## 4. EL1 Tier-0 template compiler

### 4.1 Ingredients borrowed from `el0interp`

| Component | Reuse plan |
| --- | --- |
| `crates/abi/src/el0interp/decode.rs` | Reuse the zero-allocation 64-bit decoder (`Insn`, `Shape::{Run, Stop, System}`, 15-byte limit, page-boundary fetch rule). **R4 fetch rule:** never invoke the decoder until `gpa0` has been marked, `PAGE_GENS[gpa0]` sampled, and `split_wait` completed; swap `Memory::fetch` for a reader over that marked `gpa0` via `guest_ram()` (single-page fetch; any instruction crossing into page 1 stops the unit cleanly). Note: `decode.rs` currently marks `0x67`, `0x0f 38/3a` (except `INVPCID`), `POPCNT`/`LZCNT`/`TZCNT`/`BMI`, `SAHF`/`LAHF`/`POPF`, `f6/f7 /1`, and `DIV`/`IDIV` as `Shape::Stop`; `stop_index` will show which to add next. |
| `crates/abi/src/el0interp/flags.rs` | Reuse the FEX boundary flag specification (`NZCV` with `C = !CF`, `x26` PF, `x27` AF) as the exit/fault contract. |
| `crates/abi/src/el0interp/tests.rs` | Reuse the hardware test vectors, edge cases, and fuzz corpus to differentially verify Tier-0 emitted blocks against `fexc` and `natemu_abi::interp`. |
| `crates/abi/src/el0.rs` (`stop_index`) | Keep a compact per-opcode fallback counter when Tier-0 cuts on `Shape::Stop` so opcode expansion stays data-driven. |

**Deleted from `el0interp` / `el0`:** `crates/el0` (softfloat EL0 binary, `entry.S`, `el0_save`/`restore`, `.el0_access`), the 335-page EL0 span (`STATE`, `STACK`, `HINTS`, `WORD`, `FILTER`, `CODE`, `DECODED`), `el0_returning` page rewrites, vouch-only CTLB/GTLB entries, `el0interp::exec`, and `el0interp::trace`.

### 4.2 Register map and ABI contract

Tier-0 code obeys FEX's `slice1` execution contract (`crates/abi/src/execution.rs`) verbatim so the resident never distinguishes a Tier-0 frame from a Tier-1 frame on exit, fault, or doorbell:

- **Static guest GPRs (`SRA`):** `RAX..R15` = `[x4, x7, x5, x6, x8, x9, x10, x11, x12, x13, x14, x15, x16, x17, x19, x29]`.
- **Flags:** `NZCV` (`C = !CF` at block boundaries and fault sites), `x26` (PF: `0` when PF=1, `1` when PF=0), `x27` (AF: bit 4 of `af ^ pf`), `x25` (`PRE_NZCV_REG`, reserved if `nzcv=saved` is ever used, unused if Tier-0 commits flags after memory accesses).
- **State base:** `x28` = `guest_state_va` (read-only for Tier-0 integer blocks except `frame::DF` if `CLD`/`STD` are ever supported; otherwise `CLD`/`STD` can be `Shape::Stop` or write `frame::DF`).
- **Scratch registers:** `x0, x1, x2, x3, x20, x21, x22, x23, x24, x30` are free temporaries (`x0..x2` are clobbered by dispatcher/guard stubs and exit moves). `sp` (`sp_el0`) is untouched.

### 4.3 Block cutting and layout

- **Single page only (`source_gpa[1] == u64::MAX`):** Stop decoding before any instruction that crosses `4096` bytes from the page start (or any fence / `stop_at` / `MAX_GUEST_BYTES` / max instructions, e.g. 16–32 instructions or up to `MAX_LINK_POINTS = 4` literal exits). Single-page blocks always qualify for 16-word guard stubs (`guard_lead == 64` when `ctlb_frame_ok`/`gtlb_frame_ok`) and simplify L2/kill/SMC invariants.
- **Extended conditional fall-through (like `--ext-conds 4`):** Continue past not-taken conditional jumps within the same page up to 4 literal exits (unconditional `svc #LINK` or fall-through exit). A `Shape::Stop` or `Shape::System` instruction ends the block cleanly *before* that instruction with a literal exit to its RIP.
- **Single-body compact layout (`hot_size = 0`):** Tier-0 blocks skip hot/cold splitting (`split_point` returns `want = 0`) to avoid double-copying code and rewriting branches at EL1 compile time. `Block::code` has:
  - Bytes `0..4` (`JITCodeHeader` slot): `0` (verified: runtime `cache.rs`, `execution.rs`, and `cache::tail` never read `JITCodeTail` or `pc_entries`; only host admission/sampler read `JITCodeTail`, and Tier-0 blocks never pass host admission).
  - Byte `4` (`ENTRY_OFFSET`): **`NOP` (`0xd503_201f`)** reserved for R2-safe `NOP → B` forwarding upon Tier-1 promotion (Section 7).
  - Byte `8`: Under Candidate B (primary, inline counters), the 7-word per-vCPU counter prologue sits between `full_entry` (`code + 4`) and `Block::entry()`, followed by translated instruction bodies, cold exit stubs (`movz/movk x0, #rip; svc #LINK`), computed exit (`mov x0, xT; b dispatcher`), `relink_stub`, `promote_stub`, and check stubs (`brk #1` guard, `brk #2` split). Under Candidate A (optional A/B alternative without inline counters), `entry()` starts immediately at `code + 4` / `code + 8` with no prologue.

### 4.4 Code generation & intra-block flag optimization

Because every instruction decodes sequentially in a single forward pass:

- **Arithmetic & flag semantics (`FEAT_FlagM`):**
  - Natemu requires `FEAT_FlagM` on every supported host (`crates/host/src/admission.rs:116`; `FEAT_FlagM2` is optional `Speed` for `axflag`/`xaflag`, unused by integer Tier-0).
  - **Invert CF convention cleanly:** At block entry, `C = !CF` (`PSTATE.C` is already inverted). Track a 1-bit compile-time `cf_inverted: bool` state across the block:
    - `SUB`/`CMP`: ARM64 `SUBS` produces `C = !borrow = !CF` directly (`cf_inverted = true`) — zero conversion needed.
    - `ADD`: ARM64 `ADDS` produces `C = carry = CF` (`cf_inverted = false`); `ADC` requires native `C == CF` (`cfinv` if `cf_inverted == true`), producing `cf_inverted = false`; `SBB` uses ARM64 `SBCS` with native `C == !CF` (`cfinv` if `cf_inverted == false`), producing `cf_inverted = true`.
    - `LOGIC` (`AND`/`OR`/`XOR`/`TEST`): ARM64 `ANDS` clears `C = 0` (`CF = 0`), so `C == CF` (`cf_inverted = false`, **not** `true`). Invert with `cfinv` only when a subsequent `CF`-consumer or `Site`/exit needs `cf_inverted = true`.
    - `INC`/`DEC`: Preserve incoming `C` whenever `CF` is live at a `Site`, reader, or exit (`mrs`/`rmif`, or restore `C` around `add`/`sub`); omit `CF` preservation when a backward liveness check proves `CF` is dead.
  - **PF and AF (`x26`, `x27`) with backward liveness (`BankSite`-exact):**
    - Because `BankSite::bank` (`crates/runtime/src/execution.rs:6842-6853`) unconditionally reads `x26`/`x27` (and `Site::flags_written_before` is unused in `crates/runtime`), leaving stale `x26`/`x27` across any `Site` corrupts fault recovery.
    - Decode the block's ≤16–32 instructions into a small stack `[Insn; N]` buffer first, then run a ~30 ns backward liveness pass over `(CF, PF, AF, ZF, SF, OF)` treating **every `Site`-emitting instruction, flag reader (`Jcc`/`CMOV`/`SET`/`ADC`/`SBB`/`PUSHF`), and block exit** as a flag-read barrier.
    - Only materialize `x26`/`x27` (and `cfinv` to restore `cf_inverted = true`) when live at the next barrier. Better yet, `guest_flags` (`crates/abi/src/execution.rs:5616-5617`) computes `PF` from `(x26 as u8 ^ 1).count_ones() & 1` and `AF` from `(x27 ^ x26) & 16` — so for live `ADD`/`SUB` (and `AND`/`OR`/`XOR` with `x27 = x26` for AF=0), **`mov w26, wRes` + `eor w27, wLhs, wRhs` (2 instructions!)** satisfies `BankSite` and FEX exits without any 6-instruction parity-folding sequence!
  - **Addressing modes:** Emit `SRA` base + optional `index << scale` + `disp` into `x20`, reusing ARM64 `[base, #imm]` / `[base, idx, lsl #s]` directly when the displacement/scale fits A64 addressing, falling back to 1–2 `movz`/`movk`/`add` instructions into `x20` otherwise.

### 4.5 Exactness: faults, split stores, alignment, `REP`, `LOCK`, and stops

Every x86 instruction in Tier-0 preserves exact fault boundaries matching `access_aborted` and `BankSite` (`crates/runtime/src/execution.rs:6810-6858`, `7410-7820`):

- **Commit-after-memory rule:** An x86 instruction's memory load/store/atomic executes **before** committing any architectural register or modifying `NZCV`/`x26`/`x27` visible to `BankSite`:
  - Read-modify-write memory ops (`add [mem], reg`, `inc [mem]`, etc.): load into scratch `x21` (`Site::intent = INTENT_WRITE` so a read-only page faults as a write without setting Accessed), compute new value into `x22` (without touching `NZCV`, `x26`, `x27`, or guest GPRs), store `x22` to `[x20]` (with split check if `width > 1`), *then* commit flags on the post-store continuation. If either access faults, `NZCV`, `x26`, `x27`, and all guest GPRs are untouched — so `Site::nzcv = 0`, `Site::cf_inverted = u8::from(cf_inverted_at_insn_start)`, and `BankSite` recovers the exact instruction boundary with zero `mrs x25, nzcv` overhead.
  - Multi-access / stack instructions (`POP [RSP + disp]`, `CALL [mem]`): all memory accesses (including `CALL`'s target load and stack push) must succeed *before* committing `RSP` (`x8`) or destination registers; for `POP [RSP + disp]`, compute `[mem]` using the post-pop `RSP` value in scratch while keeping `x8` unchanged until after the destination store completes.
  - All `Site` records must be strictly ascending by `native_offset` with no duplicates (`binary_search_by_key`), no AArch64 writeback (`WB_NONE`), `guest_offset2 = NONE32` (except `SPLIT` pointing to `store.native_offset`).
- **Split-store checks:** Every store wider than 1 byte emits a **complete `(STORE, SPLIT)` site pair**:
  ```asm
  // value to store must already be in store.data_reg (e.g. x22) before the split check!
  add  x0, x20, #(width - 1)
  eor  x0, x0, x20
  tbnz w0, #12, split_stub    // split_stub: brk #2
  store: str x22, [x20]        // Site { kind: STORE, base_reg: 20, data_reg: [22, 0], ... }
  // common continuation: commit flags and RSP here!
  ```
  `split_stub` emits `Site { kind: SPLIT, native_offset: stub_off, guest_offset2: store.native_offset, base_reg: 20, ... }`. `split()` (`crates/runtime/src/execution.rs:8203`) binary-searches `guest_offset2` for `store`'s `Site`, completes the store from `store.data_reg`, and resumes at `store.native_offset + 4` (onto the common flag/RSP commit path).
- **Indirect branch canonical check:** Check **all 17 high bits** (`bits 63..47`), matching `natemu_abi::execution::canonical` (`crates/abi/src/execution.rs:4183`) rather than FEX's partial 63-vs-47 check, without clobbering live `NZCV` before `CALL` pushes or `RET` commits `RSP`:
  ```asm
  sbfx x0, xT, #0, #48
  eor  x0, x0, xT
  cbnz x0, guard_stub         // guard_stub: brk #1 (Site { kind: GUARD, base_reg: T, ... })
  ```
- **Segments (`FS`/`GS`/`SS`):**
  - `FS`/`GS` overrides load `frame::FS_BASE` / `frame::GS_BASE` from `[x28, #offset]` and add to the EA.
  - `Site::segment` is set to `SEG_SS` for stack ops (`PUSH`/`POP`/`CALL`/`RET`/`LEAVE` or explicit `RSP`/`RBP`-based/SS-overridden operands), `SEG_FS`/`SEG_GS` for overrides, else `SEG_DS` — matching `fexc`'s `JoinSites` so non-canonical `#SS` vs `#GP` matches x86.
- **`LOCK` atomics & `REP` strings (Option 2B-lite):**
  - **Include `LOCK` + memory `XCHG` in Tier-0:** Emit ARM64 LSE atomics (`SWPAL`, `LDADDAL`, `LDCLRAL`, `LDEORAL`, `LDSETAL`, `CASAL`) for memory `XCHG` and `LOCK {ADD, SUB, INC, DEC, AND, OR, XOR, NOT, XADD, CMPXCHG, BTS, BTR, BTC}`, attaching `Site { kind: SWAP | ATOMIC, intent: INTENT_WRITE, data_reg: [Rt, Rs], ... }` (with flags committed only after the atomic completes). `crates/runtime/src/execution.rs`'s existing `split_lock` already handles LSE2 16-byte-crossing alignment faults for those exact encodings with zero runtime changes. Reuse `crates/abi/src/el0interp/exec.rs::lockable` so illegal `LOCK` forms cut to FEX (`#UD`), emit `dmb ish` before `casal` for x86 failing-CAS ordering, and cut rare `LOCK {ADC, SBB, NEG}` and `CMPXCHG8B/16B` to FEX.
  - **Cut `REP` strings to FEX (`--bulk`):** Keep `REP` strings (`MOVS`/`STOS`/`LODS`/`SCAS`/`CMPS`) out of Tier-0 permanently so FEX's `--bulk` NEON loop handles them without adding `rep_exits`, `mid_string`/`RFLAGS.RF` interrupt boundaries, dual-access fault rollback, or `StringCompletion` MMIO complexity to Tier-0.
- **`cache::tail` compatibility (precise doorbell stops):** Because Tier-0 emits only forward conditional branches, `b` / `svc #LINK` literal exits, computed exits (`b dispatcher`), and `brk #1`/`#2` stubs (with no `adr`/`ldr`-literal or `bl`), `cache::tail` (`crates/runtime/src/cache.rs:5050`) works on Tier-0 blocks once taught to rewrite `relink_stub` (Section 7.2) as `STOP_WORD`.

---

## 5. Code store layout separation and cross-process behavior

### Dedicated Tier-0 vs Tier-1 chunks

To completely eliminate the hot-zone fragmentation observed in `20261210-020607-2e20`:

- Maintain **two independent chunk/segment cursors** in `cache::Control`:
  - **Tier-0 cursor** (`store_tier0_chunk`, `store_tier0_used`, `store_tier0_end`): Claims 256 KiB chunks from the same unified code area (`store::CODE_VA`), placing Tier-0 blocks linearly (no hot/cold split). Cold blocks execute in dynamic order and stay isolated in Tier-0 chunks.
  - **Tier-1 cursor** (`store_chunk`, `store_code_used`, `store_code_end`, `store_seg`): Claims separate 256 KiB chunks for FEX blocks (both promoted Tier-1 blocks and synchronous `fexc` fallbacks), using today's 32 KiB hot/cold `SegFill` layout.
- **Why inside the same unified code area (not a separate VM region):**
  - Keeps `store::CODE_VA`, `ChunkTable` (`block_at`), `PC_HINTS_TABLE`, direct `b` branch reachability (±128 MiB between Tier-0 and Tier-1 in region 0), R4 page-generation kills, and R5 stop-the-world flushes completely unified.
  - Promoted Tier-1 hot zones become **denser than `main` (`K = 0`)**, because 75–85% of one-shot/cold blocks never enter Tier-1 chunks at all.

### Store footprint and capacity flushes

- Holding Tier-0 blocks alongside promoted Tier-1 blocks increases total code bytes for the hot 15–25% of blocks (which emit both a Tier-0 copy and a Tier-1 copy until the next flush).
- Because Tier-0 uses no hot/cold copy duplication and skips FP/SIMD, Tier-0 code size per block is compact (~1× FEX hot size, no cold copy). Even if 20% of blocks promote, total code store usage rises by at most ~15–20% over `K = 0` — and on workloads with many unpromoted cold blocks, or if `store_budget` is sized cleanly, capacity flush impact is expected to be small (to be verified on 8 GiB desktop Speedometer where `resets.code = 3`).

### Cross-process sharing

- **Tier-0 blocks** are absolute-RIP, placed per `(rip, context, gpa0)` (just like non-PIC FEX blocks). If two processes map the same shared library at different virtual addresses, the second process either:
  - Finds an already-promoted **Tier-1 `PIC` `TRANSLATION`** in L2 reuse (`reuse_at`) in step 2 of `find_from` and runs Tier-1 immediately; or
  - Compiles a fresh Tier-0 copy in EL1 in ~0.5–1 µs (15–30× faster than `fexc`), which is cheap enough that Tier-0 itself does not need position-independent relocation (`PIC`).
- *(Open improvement to evaluate later:)* If multi-process cold starts (e.g., `guest-build` spawning `cc1` 100 times with ASLR) re-compile the same `cc1` pages in Tier-0 across processes, L2 lookup already shares Tier-0 across identical ASLR addresses (or non-PIE), and frame-keyed Tier-0 relocation or Tier-1 promotion sharing covers ASLR.

---

## 6. Hotness detection and async Tier-1 promotion

### 6.1 Triggering promotion

**Per-vCPU inline `u16` counters (Candidate B)** is the primary promotion trigger for deterministic, burst-sensitive detection; **doorbell sampling + link/miss promotion (Candidate A)** remains a low-effort A/B alternative if prologue footprint or counter traffic shows up in profiling.

#### Candidate B (Primary): Per-vCPU inline `u16` counters in Tier-0 prologues
- Allocate a small EL0-writable, per-vCPU direct-mapped `u16` counter table (e.g., **64 KiB = 32,768 entries** = 16 pages beside `x28`, zeroed at store flush).
- **Entry & `at_entry` / `RF` contract (`full_entry..entry`):** Place `NOP` at `full_entry` (`code + 4`), followed by the 7-word counter prologue, and set `Block::entry()` *after* the prologue. Extend `doorbell`'s `PIC`-style `full_entry..entry` range checks (`execution.rs:5721-5743`) and `rf_owns` (`7530-7536`) to `TIER0` blocks so interrupts inside the prologue never allocate a `TAIL` or prematurely clear `RFLAGS.RF` / `shadow_entry`.
- **In-flight latch bit (`0x8000`) prevents trap storms:** Test `and w1, w2, #0x81ff; cbz w1, promote_stub` (for `K = 512`): it triggers at `w2 == 512` when bit 15 (`0x8000`) is clear, never touches `NZCV`, and `promote_stub` latches bit 15 (`orr w2, w2, #0x8000; strh w2, ...`) before `svc #PROMOTE` so duplicate traps are suppressed until `u16` wraps at `65536`:
  ```asm
  add  x1, x28, #<cnt_page>, lsl #12
  ldrh w2, [x1, #<cnt_off>]
  add  w2, w2, #1
  strh w2, [x1, #<cnt_off>]
  and  w1, w2, #0x81ff        // K = 512 (9 bits) + in-flight bit 15; flag-free
  cbz  w1, promote_stub       // promote_stub latches 0x8000, sets x0 = rip, svc #PROMOTE
  ```
- **`svc #PROMOTE` boundary contract (R5-safe):** Posting to a sleeping worker or `tier0_wait` executes `barrier_leave_host`, allowing another vCPU to run an R5 store flush and recycle code offsets. Therefore `svc #PROMOTE` **never** returns blindly to `elr`: EL1 banks guest state + `rip` (preserving `RF` and `shadow_entry` as at `at_entry`), drains/posts/waits, and re-enters via `dispatch(&mut s)`!

#### Candidate A (Optional A/B alternative): Doorbell/interrupt sampling + EL1 link/miss promotion
- When an existing periodic timer/doorbell interrupt (`doorbell` in `crates/runtime/src/execution.rs:5615`) hits a `TIER0` block not marked `NO_PROMOTE` or `PROMOTING`, record `(rip, context, gpa0, tier0_id)` and post it for async promotion when entering `dispatch`/`find_from`; also eagerly promote when a `TIER1` block links to a `TIER0` block or on `N` EL1 misses.
- **Tradeoff vs Candidate B:** Eliminates the 7-word prologue, the 16 counter pages, and `full_entry..entry` range extensions, at the cost of missing short hot bursts (<1–5 ms) between timer ticks. Candidate B is primary; Candidate A can be A/B tested against it if prologue code size or counter stores show measurable cost.

### 6.2 Async promotion pipeline (fixing the `el0-interp` skeleton)

Reuse `crates/abi/src/el0interp.rs` (`rings`), `crates/runtime/src/execution/ask.rs`, and `crates/host/src/execution/tier0.rs` with **five fixes**:

1. **Promotion-aware L2 checks + `NO_PROMOTE` latch (eliminates suppression & infinite retries):**
   - `ask()` and `ask::placed()` currently short-circuit when *any* block is in L2. For promotion, `l2_holds_tier1` must check specifically for a live **`!TIER0`** block, so a live `TIER0` block never suppresses its own promotion.
   - When `tier0::compile` returns `SYNC` (e.g., `UNSUPPORTED_FORM`, `halved`, `compiler.read >= bytes.len()`, or unmapped page 1) or `FAILED`, set an atomic **`NO_PROMOTE` state bit** on the `Tier0` `Block::state` (and stop re-asking for that `Tier0` block).
2. **Self-contained per-requester `Completion` (eliminates `stale_seq` & merge bugs):**
   Expand `Completion` (~72–80 bytes, or store per-requester metadata in the worker's `requesters` list and emit a self-contained `Completion` per requester) carrying `rip`, `context`, `frames: [u64; 2]`, **`generation` (each requester's own store epoch)**, **`slot_epoch` (each requester's own slot/epoch)**, `tier0_id`, `pool`, and `kind`. `ask::completed()` never re-reads `request_at(c.seq)` from the 256-slot request ring, making ring wraps and multi-vCPU merging completely immune to `stale_seq`.
3. **Cross-page `Tier1` handling + direct `Pool::fetch` (`Completion::pool`):**
   - Remove the unconditional `_ if crosses => (rings::SYNC, 0)` discard in `tier0.rs:420-422` when `frames[1]` was supplied (and fix `Publisher::publish` to return the existing pool offset on `Published::Already`).
   - In `ask::placed`, never read raw pool bytes unchecked or skip per-vCPU R4/R7 admission: call `pool.fetch(pos, &mut staging)` (`crates/abi/src/pool.rs:461`, verifying `e.rip == r.rip && e.context == r.context` and falling back cleanly on `Refusal::Overwritten`), query `page_record::answer_peek` for `gpa0` (`flags0`) and `gpa1` (`flags1` when `crosses`, falling back to `READY`/sync if page 1 isn't peekable), then mark frames and run full `publish_and_prelink` into a **Tier-1 chunk**.
4. **Zero-spin E-core workers:**
   Set `SPIN = Duration::ZERO` (instead of `50 µs`) and request utility/background QoS on worker threads (`pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0)` or `QOS_CLASS_BACKGROUND`) so macOS biases them toward E-cores and avoids stealing P-core cycles from 4-vCPU guests. (Note: QoS is an OS scheduling hint, not a hard pin — verify on 4-core M4s that P-core contention stays near zero.)
5. **Drain completions safely from `find_from`:**
   Remove `Word::RESULTS` and the EL0 `Word` page. `ask::install` runs inside `find_from` (`crates/runtime/src/execution.rs:403`), which is reached on every `dispatch()` (including timer `doorbell`s). Have `miss_fast`, `guard_miss_fast`, and `link_fast` check `ask::results_pending()` (one fast load) and decline to `find_from` only when completions are waiting, so hot loops drain completions promptly with full banking and invalidation drain while keeping fast paths untouched when idle. Keep `debug.translation.tier0_wait` for deterministic correctness tests.

### 6.3 Promotion unit: single-entry `fexc --ext-conds 4`

Promoted Tier-1 blocks use today's exact `fexc --ext-conds 4` single-entry unit:
- Exact 1-to-1 `(rip, context, gpa0)` identity with the Tier-0 block being replaced.
- Preserves `admission`, `code_object`, `Block::sites`, and `cache::tail` with zero ABI changes.
- Avoids tail duplication and L1i bloat (`exp-trace` / `exp-tier2-stage0`).
- *(Future option, strictly separate):* Only if post-Tier-0 profiling shows hot inner-loop boundaries in Tier-1 still cost meaningful time should static, non-duplicating in-page loop blocks (single-entry, backward branch to block head, no profile) be evaluated independently.

---

## 7. Traffic switching and unified store invariants (R1–R7)

### 7.1 L2 superseding (`shared::Table` + `cache_s1::publish_probe`)

Today `shared::Table::publish_capped` (`crates/abi/src/shared.rs:164`) assumes a live record's slot is never replaced before a flush, and `publish_probe` (`crates/runtime/src/cache_s1.rs:461`) requires `cand.source_gpa == new.source_gpa`. We extend both with a strictly monotonic **tier upgrade rule (`TIER0 → TIER1`)**:

- Track tier in `Block::flags` (`TIER0`) and superseding/promotion state atomically in **`Block::state`** (`AtomicU32`: `BLOCK_SUPERSEDED = 1 << 3`, `BLOCK_NO_PROMOTE = 1 << 4`), **never** non-atomically mutating `Block::flags` after `BLOCK_READY`.
- In `publish_probe(new, cand)`:
  - Same tier (`(cand.flags ^ new.flags) & TIER0 == 0`): keep today's exact `cand.source_gpa == new.source_gpa` check (`Probe::Match` → `Adopt(cand_id)`).
  - **`new` is `TIER1` and `cand` is `TIER0`:** `cand` is guaranteed single-page (`source_gpa[1] == u64::MAX`), so match on `(rip, context, gpa0, spec)` (allowing a 1-page or 2-page `Tier1` to replace `Tier0`!) and return `Probe::Upgrade(cand_id)`.
    - **`l2_live` permit invariant (`shared.rs:164`):** `Table::publish_capped` must NOT reserve/increment `l2_live` when replacing a live `Upgrade` slot in place (net-zero L2 slots; avoids permit leaks and false `Full` resets).
    - If an earlier slot in the probe window became `Dead` and `Tier1` claims that earlier slot (`Published::Here`), `ask::placed` marks `tier0_id` `BLOCK_SUPERSEDED` atomically so `lookup` skips `tier0_id` and hits `Tier1` first.
  - **`new` is `TIER0` and `cand` is `TIER1`:** Only return `Probe::Match` (`Adopt(cand_id)`) when `cand.source_gpa == new.source_gpa` (i.e. 1-page `Tier1`). If `cand` is cross-page (`cand.source_gpa[1] != u64::MAX`), return `Probe::Other` so a second process with a different page-1 mapping never adopts `cand` without validating `cand.source_gpa[1]`.
- **Every lookup/entry/link path must reject `BLOCK_SUPERSEDED`:**
  - `execute_match`, `lookup_peek`, `guard_missed`, `resolve_fast_target` (`l1_current`), `link_fast` (`SysFastOutcome::L1Hit`), `sys_commit`, and `link_placed` all check `state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) != BLOCK_READY` — preventing stale L1s or `guard_miss_fast` from re-admitting or re-filling `Tier0`.
  - Meanwhile, `block_at`, `aborted_slow`, `step_from`, `doorbell`, and `cache::tail` continue accepting `BLOCK_READY && !BLOCK_DEAD`, so peers still inside `Tier0` keep full fault-recovery and tail-stop safety until an R4 write kill or R5 flush.

### 7.2 Entry forwarding (R2-safe `NOP → B` and `relink_stub → DISPATCH_MISS`)

When `ask::install` places `Tier1` superseding `Tier0`:
1. Mark `tier0_id` `BLOCK_SUPERSEDED` (`fetch_or(..., Release)`) and update the installing vCPU's L1 entry for `(rip, context)` to `Tier1`.
2. **Forward `Tier0`'s entry `NOP` and guard stub `NOP`:**
   - Check the R2/U3 preconditions of `cache::forward` (`crates/runtime/src/cache.rs:3621-3675`): no armed breakpoints (`armed_count == 0`), no host fences/stop RIPs (`!limited`), and every peer vCPU has passed its resident since `tier1.stamp` (`behind(tier1.stamp) == 0`). If `behind != 0`, enqueue on a dedicated epoch-tagged `queue_forward` (revalidating epoch, `!is_dead`, `armed`, and `!limited` on drain, since `link_queue` today only handles `link()`).
   - **Case 1 — Same page set (`tier1.source_gpa == tier0.source_gpa`) and within ±128 MiB:**
     - `cache::patch(tier0_body_nop, NOP, b tier1_entry)`
     - If `tier0` has a guard stub: `cache::patch(tier0_guard_nop, NOP, b tier1_guard)`
   - **Case 2 — Cross-page `Tier1` (`tier1.source_gpa[1] != u64::MAX`) or out of ±128 MiB reach:**
     - **Never** branch `relink_stub` to `dispatcher_slot` (peer vCPUs whose `DL1` still maps `rip -> Tier0` would loop infinitely in EL0 with zero traps, and `GUARD_MISS` would assert on `x1` / refuse unguarded 2-page `Tier1`).
     - Instead, patch both `tier0_body_nop` and `tier0_guard_nop` to `b relink_stub`, where `relink_stub` at the end of the Tier-0 block executes `movz/movk x0, #rip; b DISPATCH_MISS` (`svc #MISS`). Teach `cache::tail` (`crates/runtime/src/cache.rs:5070`) to rewrite `relink_stub`'s `b DISPATCH_MISS` as `STOP_WORD`.
     - Any peer arriving via stale `DL1` or a direct `b` link takes **one** `svc #MISS`, refreshes its `DL1` from L2 to `Tier1`, and enters `Tier1` — zero loops, exact `cache::tail` stops, and sound page-1 checking.

### 7.3 `Tier-1 → Tier-0` edges (keep lean first; defer `B → B` reverse-link ring)

If `Tier1_A` links (`svc #LINK`) to `B` while `B` is still in `Tier0`, `Tier1_A` patches its exit normally (`local` or `guarded` to `Tier0_B`), while `Tier0_B`'s inline counter (or optional eager link-time promotion) drives Tier-1 compilation. When `Tier1_B` installs, `Tier0_B`'s entry `NOP → b Tier1_B` handles existing links without tracking incoming edges.

- **Defer `B → B` reverse-link patching until measured:** Maintaining a per-vCPU `B → B` ring introduces flush-epoch, `Guarded → cross-page Tier1` soundness (`!local_pairs` cannot patch to `b Tier1_B_entry`, and trampolines lack `x0 = target_rip` for `Checked`), and cross-vCPU blind spots, while `Tier0_B → Tier1_B` forwarding only affects edges linked in the narrow window before `Tier1_B` installs. Only if profiling shows `Tier1 → Tier0 → Tier1` double-hops matter should a proper `(source_id, link_idx, generation)` reverse-link list (re-running full `cache::link()` rules) be added.

### 7.4 No conditional branch overwrites

Every patchable word remains an unconditional `svc` / `NOP` / `b` (`shared::patchable`). Conditional branches inside Tier-0 and Tier-1 never get overwritten concurrently.

---

## 8. Security and containment

- **EL0 attack surface reduction:** Removes the entire 335-page EL0-reachable `el0-interp` span (`STATE`, `STACK`, `HINTS`, `DECODED` untrusted trace cache, `CODE`), eliminating the cross-process/forged-trace deviation recorded on December 8 (`decisions.md`).
- **Trust boundary:** The Tier-0 emitter runs inside the EL1 resident (`crates/runtime`, safe bounds-checked Rust over a fixed staging buffer, same trust base as `cache::share`, `write_slot`, and `write_guard`). Generated code runs at EL0 with the exact same hardware-enforced page permissions (`EL0` execute-only code, `EL1`-only metadata/tables).
- **Per-vCPU counter table (Candidate B):** Adds only 16 pages beside `x28` (EL0 read/write, pure hint). Forging a counter can only trigger an earlier/later `svc #PROMOTE` for a valid guest RIP — it never bypasses NX, U/S, `PAGE_GENS`, or `admit`.

---

## 9. Performance analysis and risks

### Expected balance sheet vs `K = 0` (`main`)

| Component | `K = 0` (`main`) | `el0-interp` (`K = 2`) | **EL1 Tier-0 + Async Tier-1 (`K = 512`)** |
| --- | --- | --- | --- |
| Cold block compile | ~12–15 µs (`hvc` + `fexc` + admit) | ~300–1,000 ns/run × K (plus EL1 entry) | **~0.5–1.0 µs** (EL1, 0 VM exits) |
| Cold block execution (1–500 runs) | 1.0× FEX | 50–100× slower | **~1.3–1.6× FEX** (native ARM64) |
| Hot block execution (>500 runs) | 1.0× FEX | 1.0× FEX (shattered locality) | **1.0× FEX (cleaner Tier-1 hot zones)** |
| `fexc` compiles & P-core contention | 100% of blocks on vCPU | ~70% on 1 spinning P-core worker | **~15–25% of blocks on non-spinning E-core** |
| Warm L1 misses | Direct `svc #MISS` | Bloom filter + `el0_returning` tax | **Direct `svc #MISS`** |

### Key risks to validate early

1. **Tier-0 code quality & compile cost in EL1:** If Tier-0 emits bloated flag/addressing sequences (e.g., eager `PF`/`AF` on every ALU op), Run-2 and 100–500-run blocks could be >2× slower than FEX, or EL1 compile could exceed 1.5 µs. *Mitigation:* keep simple `cf_inverted` tracking and `PF`/`AF` deferral, and inspect `K = ∞` timing breakdowns (`mark`, decode, emit, `ic ivau`, L2 publish) alongside `stop_index` cut histograms while tuning the emitter.
2. **Run-1 `mark(gpa0)` & JIT page-write amplification:** Unlike `el0-interp` (which waited `K` runs before marking), Tier-0 marks `gpa0` on run 1, so single-run JIT/trampoline writes on Speedometer and Paper incur `written`/`rechecked` invalidation kills immediately. *Mitigation:* measure `kills`/`shootdowns`; if JIT single-run write-kills show up, evaluate deferring Tier-0 or keeping dirty (`D`-bit) JIT pages lightweight, though `~0.5–1 µs` recompile is far cheaper than FEX's `12–15 µs`.
3. **Store capacity & record-to-code ratio pressure:** Holding both Tier-0 and promoted Tier-1 blocks until store flush increases store usage, and `store::Layout::records_bytes = 2 * code_bytes()` (`crates/abi/src/execution.rs:571`) can hit `resets.records` before `resets.code` if Tier-0 emits dense `Site` tables (`SPLIT` adds 80 B per multi-byte store) with compact bodies (`hot_size = 0`). Also holding 2 open 256 KiB chunks per vCPU (`store_tier0_chunk` + `store_code_chunk`) doubles pinned chunk reservation under high vCPU counts. *Mitigation:* track `code_bytes`, `records_bytes`, and `resets.{code,records}` carefully (e.g., on 8 GiB desktop Speedometer where `resets.code = 3`), and keep `PF`/`AF` liveness trimming code size cleanly.
4. **Counter prologue cost vs sampling lag:** Candidate B adds 7 prologue instructions and 16 counter pages per vCPU; if prologue size or counter updates show measurable overhead on cold/warm code, Candidate A (doorbell sampling + link/miss promotion) is a clean A/B swap.
5. **E-core wakeup latency:** Under `SPIN = 0`, `Condvar::notify_all` + thread wake takes ~10–30 µs, hidden behind native Tier-0 execution at ~1.3–1.6× FEX.

---

## 10. Alternatives considered and resolved design choices

1. **Fixing `el0-interp` + adding an exact EL0 store index (`20261208-el0-store-index-design.md`):**
   Even if `stale_seq`, `pool_lookup`, and locality are fixed, `el0-interp` still leaves the 3–200 execution dead zone unaddressed, leaves ~70% of blocks compiling on FEX, steals P-cores on 4-vCPU Macs, and keeps ~335 pages of EL0 interpreter state/code.
2. **Host-side fast template compiler (or stripping `fexc` + skipping `admission`):**
   Still pays `hvc #TRANSLATE` round-trip (~2–3 µs floor per cold block) + `State` copy, whereas EL1 runs directly in the resident with zero VM exit. (Complementary: trimming `fexc` cost still helps Tier-1 and FP/SIMD blocks.)
3. **Static in-page CFG / inner-loop multiblock for Tier-1:**
   No tail duplication, so it avoids `exp-trace`'s failure, but requires multi-block CFG/back-edge changes in `admission/structure.rs` and `fexc`. Defer until after Tier-0 + single-entry Tier-1 is measured.
4. **Resolved design choices:**
   - **Q1 (Sampling vs inline counters):** **Candidate B primary** (per-vCPU `u16` inline counters with `full_entry..entry`, `0x8000` latch, and `svc #PROMOTE → dispatch`) for deterministic short-burst promotion; Candidate A (doorbell sampling + link/miss) kept as an optional A/B comparison.
   - **Q2 (`PF`/`AF` materialization vs `BankSite`):** Solved cleanly by a stack-buffered backward liveness pass treating every `Site`, flag reader, and exit as a barrier, plus 2-instruction `mov w26, wRes; eor w27, wLhs, wRhs` materialization matching `guest_flags` (`crates/abi/src/execution.rs:5616-5617`).
   - **Q3 (Tier-0 ASLR reuse):** Keep Tier-0 strictly non-relocatable (`RELOCATABLE == 0`, `PIC == 0`) initially; hot cross-process blocks promote to Tier-1 `PIC` `TRANSLATION`s which `find_from` step 2 already shares across ASLR bases.
   - **Q4 (`relink_stub` target on cross-page/far Tier-1):** Resolved via `relink_stub -> DISPATCH_MISS` (`svc #MISS`) + `cache::tail` exit conversion + `BLOCK_SUPERSEDED` checks across all L1/guard/link paths (Section 7.2).
   - **Q5 (`LOCK` and `REP` scope — Option 2B-lite):** Support `LOCK` + memory `XCHG` in Tier-0 via existing `split_lock`-compatible LSE `SWAP`/`ATOMIC` `Site` records; cut `REP` strings permanently to FEX (`--bulk`).

---

## 11. Target metrics and correctness invariants

Measured on one quiet Mac (M4 for final bars; M2 Max for directional screening) against `main` (`K = 0`), beyond run-to-run noise. (Execution sequencing and prototype-first staging — proving runtime speed early before full edge-case hardening — live in the separate implementation plan.)

1. **Performance targets and diagnostic metrics:**
   - **EL1 compile latency & breakdown:** Target **0.5–1.0 µs/block** (diagnose breakdown across `mark`, decode, emit, `ic ivau`, and L2 publish, plus `stop_index` cut histogram).
   - **Standalone Tier-0 (`K = ∞`) execution speed:** Target **~1.3–1.6×** of `K = 0` on `guest-build` Run 2 (used as a diagnostic lens to tune Tier-0 codegen and flag liveness before blaming architecture).
   - **Cold starts & compilation reduction:** `boot-startup`, `guest-paper`, and `guest-build` Run 1 faster than `main` (`K = 0`); `fexc` compiles reduced by **≥70%** on `guest-build` and `speedometer-natemu`.
   - **Steady state & spatial locality:** `guest-build` Run 2 ≤ `main` (`K = 0`), and `speedometer-natemu` (unprofiled 6-boot A/B), `desktop-kde-browser`, `web-tooling`, `guest-luajit`, and `speedometer-natemu-pti` all ≥ `main` with preserved Tier-1 hot-zone locality and zero P-core contention on 4-core Macs.
2. **Correctness invariants required before merge:** Full `tests/system`, `tests/smp`, `tests/faults`, `tests/programs`, `tests/interp` (differential Tier-0 vs `fexc`/`interp`) pass under both async promotion and `tier0_wait` deterministic mode, plus directed tests for: (a) two vCPUs sharing page 0 with different page-1 mappings across promotion, (b) store flush reclamation during a promotion wake/wait, (c) doorbell at every promotion/forwarding word (`full_entry..entry`, `relink_stub`, `svc #PROMOTE`), and (d) alias write / split-store / split-lock second-page fault during an RMW with live arithmetic flags.
