# Global TLB Flush and In-Frame System Instruction Performance Plan

Status: Revision 3 — incorporates `gpt-6.2-astra` and `gemini-4-carbon-high` reviews (Apple Silicon 128-byte dirty-group bitmaps with `l1_dirty_any` and hoisted `segment_slot`, `u128` mask + `decline` helper, `lapic::deliverable` short-circuit on `CR8`, `(!compat || i.reg < 8)` guard, design-doc updates, and edge-case kill-tests). Ready for implementation; no repository code has been changed yet.

## 1. Motivation & Measured Evidence

### Windows 10 ad-hoc profiling (experiments; not framework benchmarks)

Measured on this Mac (8P+4E Apple Silicon) at commit `d1ba332e`, booting the Windows 10 IoT Enterprise LTSC 2021 VM (`8G` RAM, `8` vCPUs, SATA `disk.raw`, Bochs `1024x768` display, `disk.root.snapshot=true`, warm `~/Library/Caches/natemu/fexc` compile cache) to the desktop (~86 s) plus ~30 s settled idle (`116.2 s` VM uptime):

- **Pass 1 (`natemu-runtime --features perf`, unperturbed buckets):**
  - Total vCPU-time: `925.46 s` (`354.92 s` busy = `38.4%`, `570.54 s` halted = `61.6%`).
  - Only `22.2%` (`78.77 s`) of busy time is in translated EL0 code (`guest`); `~77.8%` is resident/host overhead:
    - `tlb`: **`65.53 s` (`18.5%` of busy)** across `1,379,284` entries (`47.5 µs/entry` avg), driven by **`177,688` global flushes** (`156,202` in early boot 0–45 s = `25.4%` of busy; `11,110` = `367/s` in settled idle desktop = `23.5%` of idle busy) vs `1,201,596` non-global TLB loads.
    - `link` + `lookup` + `miss` + `enter` + `enter_copy` + `system` + `revalidate`: **`112.41 s` (`31.7%` of busy)** (`link` `34.45 s` / `76.4 M`, `lookup` `28.85 s` / `379.3 M`, `miss` `24.10 s` / `82.2 M`, `enter+enter_copy` `9.95 s` / `80.0 M`, `system` `9.35 s` / `79.5 M`, `revalidate` `5.71 s` / `151.1 M`).
    - `host`: `44.60 s` (`12.6%` of busy; `translate` `29.76 s` across `2.24 M` exits: `61.7%` disk cache, `21.3%` mem, `17.0%` `fexc`).
    - `shadow` + `abort`: `34.13 s` (`9.6%` of busy).
    - `pool` + `place`: `11.36 s` (`3.2%` of busy).
  - **Root cause of `tlb` cost:** When natemu advertises `IA32_ARCH_CAPABILITIES.RDCL_NO = 1` (conditional on speculation barriers and host CSV3 in [`crates/host/src/execution.rs:1288`](../../../crates/host/src/execution.rs#L1288), [`cpu.rs:323-330`](../../../crates/abi/src/cpu.rs#L323-L330)), Windows typically leaves KVA Shadow / `PCIDE` disabled and flushes global kernel PTEs via `CR4.PGE` toggles rather than `INVPCID` (`k1.pcid.distinct = 1`, `invpcid = [0, 0, 0, 0]` in this trace — note those counters alone do not establish `CR4.PCIDE == 0` or isolate every `global_flush` cause). Regardless of which global-flush trigger fires, each `tlb(s, true)` calls [`cache::tlb(true)`](../../../crates/runtime/src/cache.rs#L1939-L1960), which unconditionally zeroes `4 × 65,536 = 262,144` L1 slots (~5 MiB), `LIN_GLOBAL` (`256 KiB`), and `GTLB` (`128 KiB`, already conditional on `gtlb_any != 0` in [`cache.rs:3403`](../../../crates/runtime/src/cache.rs#L3403)), averaging `47.5 µs` across all `tlb` calls (~`2.7 µs` per local `tlb(false)` -> hundreds of microseconds per `tlb(true)`).
  - **Root cause of `link`/`lookup`/`miss`/`system` bloat:** The trace records **`80.6 M` system-opcode exits** ([`execution.rs:5452`](../../../crates/runtime/src/execution.rs#L5452)): `MOV_TO_CR` (`35.86 M`), `MOV_FROM_CR` (`23.00 M` — subtracting `1.20 M` `cr3_loads` leaves **at most `57.66 M`** candidate CR8 operations, alongside any other non-CR3 control-register reads/writes), `LDMXCSR` (`6.55 M`), `IN` (`2.47 M`), `INVLPG` (`2.18 M`), `SYSCALL`/`SYSRET` (`1.85 M` each), `MOV_FROM_SREG` (`1.28 M`), `IRET` (`1.15 M`), `RDTSCP` (`1.03 M`). Because `MOV_TO_CR`, `MOV_FROM_CR`, `LDMXCSR`, and `MOV_FROM_SREG` are excluded from [`fast_sys_cacheable`](../../../crates/runtime/src/execution.rs#L1220), tens of millions of system exits decline `try_frame_sys`, execute on the slow linker/transaction path, fail direct linking (`link_none.moved` = `69,811,906` of `71,337,053` `link_trips` — though other causes also contribute to `link_none.moved` and `sys_current_misses = 72,489,446` increments at [`execution.rs:1604`](../../../crates/runtime/src/execution.rs#L1604) before knowing whether a target is a system instruction), and re-enter via `try_enter`/`dispatch`.
- **Pass 2 (`natemu-runtime --features perf,profile`, 250 µs EL0 sampler, `3.52 M` samples):**
  - `~13.5%` of all placed EL0 samples sit in Windows kernel spinlock `pause` loops, amplified when lock holders or waiters stall in multi-hundred-microsecond `tlb(true)` flushes.

### Linux relevance ([web-perf-directions-2026-12.md](../../work/web-perf-directions-2026-12.md#L195-L197))

Current confirmed M4 browser profiles (`ce945856`) still show substantial uncached system-exit traffic even after the B1 `try_frame_sys` work:
- `desktop-kde-browser-profile`: `8,582,406` `link_none.moved`, `14,028,339` `sys_current_misses` (`link 9.163 s`), plus occasional `gtlb_clears`.
- `speedometer-profile`: `4,299,489` `link_none.moved`, `6,380,203` `sys_current_misses` (`link 3.369 s`).
- Track 1 cuts `tlb(true)` multi-megabyte zeroing spikes across both OSes; Track 2 directly eliminates linker/transaction trips for `MOV_FROM_CR`, `MOV CR8`, `LDMXCSR`/`VLDMXCSR`, and register `MOV_FROM_SREG` across both OSes.

---

## 2. Design Principles & Constraints

- **Architecture, not a kernel** ([decisions.md](../../design/decisions.md)): every optimization is strictly generic x86 architectural behavior; zero OS detection or Windows-specific branches.
- **Lean & EL0-safe layout**: keep `LOOKUP_BYTES == 78 MiB` unchanged ([`crates/abi/src/execution.rs:9053`](../../../crates/abi/src/execution.rs#L9053)). Never place mutable supervisor/slot metadata inside the 2 MiB block mapped read-only to EL0 (`guest_state_alias`, [`crates/host/src/memory.rs:418`](../../../crates/host/src/memory.rs#L418)); store private dirty bitmaps in `Control` (EL1-only, currently `0x7300` bytes used of `0x10000` available in [`L1_OWNERS`](../../../crates/abi/src/execution.rs#L1405)) and bump ABI [`MODE`](../../../crates/abi/src/execution.rs#L61) (`63` → `64`). Existing on-disk `fexc` objects remain reusable (`code_context` and admission ABI are unchanged).
- **Resident constraints**: `natemu-runtime` builds with `-C jump-tables=no` and is checked by `tests/static/check_resident_stack.py` (`stack` and `stack-profile`, measuring deepest reachable path including nested fault handling with 25% headroom on the 80 KiB exception stack).
- **Exactness**: preserve TLB, serialization, speculation-barrier, exception, and interrupt-delivery boundaries; extend `link-check` audits to prove dirty-bitmap completeness on live entries and total emptiness after clears.

---

## 3. Track 1: O(dirty) Global TLB Flush (`crates/abi`, `crates/runtime`)

Replace unconditional multi-megabyte zeroing in [`cache::tlb(true)`](../../../crates/runtime/src/cache.rs#L1939-L1960) with epoch-tagged `LIN_GLOBAL` chains and private dirty-group bitmaps for `DL1`/`L1_OWNERS` and `GTLB`, while keeping the **exact** post-flush architectural and resident state.

### 3.1 Epoch-tagged `LIN_GLOBAL` (eliminates 256 KiB `write_bytes`)

Currently `LIN_LOCAL` avoids zeroing on `tlb(false)` by storing `(epoch as u32) << 32` in each bucket head ([`cache_s1::lin_head`](../../../crates/runtime/src/cache_s1.rs#L1392)), while `lin_epoch(true)` returns constant `0` and forces `tlb(true)` to run `lin_clear(false)` (`ptr::write_bytes` over `LIN_BUCKETS = 32,768` × `u64` = `256 KiB`).

- **Change (`crates/runtime/src/cache.rs`):**
  - Update [`lin_epoch(global: bool)`](../../../crates/runtime/src/cache.rs#L918) to return `if global { control().global_epoch } else { control().epoch }`.
  - [`cache_s1::tlb_flush_state(true, ...)`](../../../crates/runtime/src/cache_s1.rs#L1133) already executes `*epoch += 1; *global_epoch = *epoch`, and `cache::reset()` ([`cache.rs:812`](../../../crates/runtime/src/cache.rs#L812)) initializes both `>= 1` and clears both linear head tables.
  - Because `global_epoch` can jump by more than `1` across intervening `tlb(false)` calls (so `new_global_epoch & 0xffff_ffff == 0` could be skipped when crossing a `2^32` boundary), capture `old_global_epoch` before `tlb_flush_state` and replace `lin_clear(false)` in `cache::tlb(true)` ([`cache.rs:1959`](../../../crates/runtime/src/cache.rs#L1959)) with wrap-only zeroing:
    ```rust
    if (old_global_epoch >> 32) != (global_epoch >> 32) {
        unsafe { ptr::write_bytes(lookup_area::<u64>(area::LIN_GLOBAL), 0, area::LIN_BUCKETS) };
    }
    ```
  - Keep `LIN_LOCAL`'s existing `epoch & 0xffff_ffff == 0` check ([`cache.rs:1933`](../../../crates/runtime/src/cache.rs#L1933)) unchanged (`epoch` always increments by `1`).
  - Existing paths remain coherent: `compact_l1_arena` rebuilds via `lin_add(..., global, large)` using `lin_epoch(global)`; `invlpg` walks with `lin_epoch(global)`. Update comment at [`crates/abi/src/execution.rs:1276`](../../../crates/abi/src/execution.rs#L1276) to reflect `global_epoch`'s low 32 bits in `LIN_GLOBAL` heads.

### 3.2 Private EL1-only Dirty-Group Bitmaps in `Control`

Replacing the earlier 48 KiB `CTLB..ORACLE_IDS` sparse-list idea (which sat inside EL0-mapped memory and required fragile compaction/reselection synchronization) with **private EL1-only dirty-group bitmaps** in [`Control`](../../../crates/abi/src/execution.rs#L1751):

- **ABI layout (`crates/abi/src/execution.rs`):**
  - Bump `pub const MODE: u64 = 64;` ([`execution.rs:61`](../../../crates/abi/src/execution.rs#L61)).
  - Match Apple Silicon's **128-byte** cache-line granularity (`L1_DIRTY_SHIFT = 3`, `L1_DIRTY_GROUP = 8` slots = `4` sets = `128 B` of `DL1`; `GTLB_DIRTY_SHIFT = 4`, `GTLB_DIRTY_GROUP = 16` slots = `128 B` of `GTLB`):
    - `L1_ENTRIES / 8 = 8,192` groups per table = **`128` × `u64` words** per table × `4` tables = **`4,096` bytes** (`pub l1_dirty: [[u64; L1_DIRTY_WORDS]; L1_TABLES]`).
    - `GTLB_ENTRIES / 16 = 1,024` groups = **`16` × `u64` words** = **`128` bytes** (`pub gtlb_dirty: [u64; GTLB_DIRTY_WORDS]`).
    - `pub l1_dirty_any: u8` (4-bit mask across `0..L1_TABLES`, padded/aligned cleanly in `Control`) so `tlb(true)` skips untouched tables immediately.
    - Total added to `Control`: **`4,232` bytes** (`0x7300 + 0x1088 = 0x8388`, well inside `L1_OWNERS = 0x10000`; `LOOKUP_BYTES == 78 MiB` untouched).
  - **Why 8-slot `DL1` groups (`128 B`) vs 16-slot (`256 B`):** Because [`l1_set_of`](../../../crates/abi/src/execution.rs#L1431) hashes RIP across 32,768 sets, occupied slots spread roughly uniformly. At `200`–`1,000` fills in a table, each dirty `DL1` group of `8` × `16 B` = `128 B` touches **1 exact Apple Silicon cache line** instead of `2` (halving `DL1` lines dirtied, ~`32.6 KiB` vs `63.0 KiB` at `200` fills; going finer than `8` saves zero hardware cache lines).
  - **2-way set alignment invariant:** A 2-way set has indices `w0 = 2 * set` and `w1 = 2 * set + 1`. Since `w0 >> 3 == w1 >> 3` (group size `8` is a multiple of `2`), toggling [`L1_NEXT`](../../../crates/runtime/src/cache.rs#L1523) on `w0` when filling `w1` is in the **exact same dirty group** as `w1`, so one mark on the filled slot `i` covers both `dl1`/`l1_owner` writes.

- **Exact publication & clearing (`crates/runtime/src/cache.rs`):**
  1. **`fill_l1` ([`cache.rs:1526`](../../../crates/runtime/src/cache.rs#L1526)):** Mark `l1_dirty[t]` and `l1_dirty_any` **immediately after all possible `compact_l1_arena` / failed-compaction resets / victim reselection**, right beside `dl1(t, i).write([rip, entry])`:
     ```rust
     let g = i >> area::L1_DIRTY_SHIFT;
     let c = control();
     c.l1_dirty[t][g >> 6] |= 1u64 << (g & 63);
     c.l1_dirty_any |= 1u8 << t;
     ```
  2. **`gtlb_fill` ([`cache.rs:3396`](../../../crates/runtime/src/cache.rs#L3396)):** Mark `gtlb_dirty` **after** `compact_l1_arena` might succeed and clear GTLB, right beside `at.write(entry)`:
     ```rust
     let g = slot >> area::GTLB_DIRTY_SHIFT;
     c.gtlb_dirty[g >> 6] |= 1u64 << (g & 63);
     ```
  3. **`clear_l1(t)` ([`cache.rs:986`](../../../crates/runtime/src/cache.rs#L986)):** Walk only set bits when `control().l1_dirty_any & (1u8 << t) != 0`:
     - Always zero `control().l1_listed[t] = 0`; if `l1_dirty_any & (1 << t) == 0`, return early.
     - Clear `control().l1_dirty_any &= !(1u8 << t)`.
     - For each `w in 0..area::L1_DIRTY_WORDS`, if `bits != 0`, write `control().l1_dirty[t][w] = 0` and iterate set bits `b` (`base = ((w << 6) | b) << area::L1_DIRTY_SHIFT`):
       - **Hoist `segment_slot` outside the inner loop** (`SEGMENT_SLOTS = [3, 5]` live only in `t == area::SEGMENT_TABLE && base == 0`, enforced by `const _: () = assert!(SEGMENT_SLOTS[0] < L1_DIRTY_GROUP && SEGMENT_SLOTS[1] < L1_DIRTY_GROUP);`): zero owners cleanly with `unsafe { ptr::write_bytes(l1_owner(t, base), 0, area::L1_DIRTY_GROUP) }`, and clear `dl1(t, i).write([area::DL1_EMPTY, miss_va])` unconditionally for `t != SEGMENT_TABLE || base != 0`, skipping `[3, 5]` only when `t == SEGMENT_TABLE && base == 0` (eliminating 3 per-slot branches observed under `-C opt-level=s`).
     - At `fill_head` (`cache.rs:1039-1044`) / initialization, `DL1` and `L1_OWNERS` are freshly initialized densely once (`l1_dirty`, `l1_dirty_any`, and `gtlb_dirty` zeroed). Every subsequent `clear_l1(t)` (`cache::reset`, `select_l1`, `fill_l1` arena-reset fallback, `cache::tlb(true)`, `clear` on relocation/flush) cleans every slot filled since the previous `clear_l1(t)`, producing the **bit-for-bit identical** `DL1` / `L1_OWNERS` post-state!
     - Confirm all other direct writers to `dl1`/`l1_owner`: `empty_l1` / `invlpg` / `drain` only *clear* slots (still inside already-marked dirty groups; cleared slots become empty before or during `clear_l1(t)`).
  4. **`gtlb_clear()` ([`cache.rs:3401`](../../../crates/runtime/src/cache.rs#L3401)):** When `c.gtlb_any != 0`:
     - For each `w in 0..area::GTLB_DIRTY_WORDS`, if `bits != 0`, clear `c.gtlb_dirty[w] = 0`, and for each set bit `b`, `unsafe { ptr::write_bytes(gtlb_table().add(((w << 6) | b) << area::GTLB_DIRTY_SHIFT), 0, area::GTLB_DIRTY_GROUP) }`.
     - Clear `(c.gtlb_any, c.gtlb_regions) = (0, [0; 16])` and increment `c.unified.gtlb_clears += 1`.
  5. **`cache::tlb(true)` and `l1_filter_clear_all()`:**
     - Keeps existing structure: `gtlb_clear()`, `clear_l1(t)` for `0..L1_TABLES`, clearing `l1_contexts`/`l1_slots` and dispatcher slots for `t != now`, `l1_filter_clear_all()` (`8 KiB` conditional on `l1_any`/`l1_global_any`), wrap-only `LIN_GLOBAL` epoch clear, `study::clear_all_evicts()`.
     - Because **all** L1 entries (global, non-global, and guard stubs) and **all** GTLB entries are genuinely cleared via purely private `Control` bitmaps, `io_checkpoint` while the vCPU is away never reads shared record IDs before catch-up, and dormant tables keep zero stale entries.

### 3.3 Keep Both `CR4.PGE` Flushes (`1 → 0` and `0 → 1`)

Intel SDM Vol. 3A §5.10.4.1 requires invalidation on **any** change to `CR4.PGE`, including `0 → 1` even when `CR4.PCIDE == 0`. Between two `CR4.PGE` writes, guest code can fetch, install data shadows, or modify page tables, and resident `tlb(s, true)` also clears PCID state, advances page-record epochs, and resets shadow roots and writer state (`execution.rs:3870`, `4066`). Keep both `CR4.PGE` transitions calling `tlb(s, true)` unchanged (with O(dirty) cost when sparse, both remain fast automatically without any architectural relaxation).

### 3.4 Strengthened `link-check` Audits (`crates/runtime/src/cache.rs`)

Under `#[cfg(feature = "link-check")]`:
- In [`clear_l1(t)`](../../../crates/runtime/src/cache.rs#L986): **outside** `if control().l1_dirty_any & (1 << t) != 0` (also asserting `l1_dirty[t] == [0; L1_DIRTY_WORDS]` when clear), verify every non-segment `i in 0..area::L1_ENTRIES` has `l1_owner(t, i) == 0` and `dl1(t, i) == [area::DL1_EMPTY, exec_code_va() + area::DISPATCH_MISS as u64]` (halting with `stop::LINK_CHECK` if any slot was missed!).
- In [`gtlb_clear()`](../../../crates/runtime/src/cache.rs#L3401): **outside** `if c.gtlb_any != 0` (also asserting `c.gtlb_dirty == [0; GTLB_DIRTY_WORDS]` when `c.gtlb_any == 0`), verify every `k in 0..area::GTLB_ENTRIES` has `gtlb_table().add(k).read() == 0`.
- In [`check_l1_lists()`](../../../crates/runtime/src/cache.rs#L2026): iterate **all** `t in 0..area::L1_TABLES` (including `NO_CONTEXT` tables), verify every non-segment L1 slot with `l1_owner(t, i) != 0` or `dl1(t, i)[0] != area::DL1_EMPTY` has both its `l1_dirty[t]` bit and `l1_dirty_any` bit set (and `NO_CONTEXT` / clean groups are truly empty), and verify every nonzero `gtlb_table()[k]` has both its `gtlb_dirty` bit and `gtlb_any` set.

---

## 4. Track 2: Expand Resident In-Frame System Fast Path (`try_frame_sys`, `crates/runtime/src/execution.rs`)

Currently [`try_frame_sys`](../../../crates/runtime/src/execution.rs#L1350-L1502) handles only `RDTSC`, `RDTSCP`, `CPUID`, `XGETBV`, and `NOP_RUN`. Adding high-frequency non-flushing CR reads, `CR8` writes, `LDMXCSR`/`VLDMXCSR`, and register `MOV_FROM_SREG` eliminates `bank()`, `linker`, `link_none.moved`, `after_system`, and `try_enter` overhead across millions of exits.

### 4.1 Instruction-Level Eligibility (`frame_sys_kind(&System)`, `fast_sys_cacheable(&System)`)

Currently [`fast_sys_cacheable(kind: u32)`](../../../crates/runtime/src/execution.rs#L1220) only inspects `i.kind`, which would pollute `sys_current` with `MOV CR3, reg`, `MOV CR4, reg`, `MOV CR2, reg`, and memory `MOV_FROM_SREG`.

- Convert **both** [`frame_sys_kind(i: &System)`](../../../crates/runtime/src/execution.rs#L1213) and [`fast_sys_cacheable(i: &System)`](../../../crates/runtime/src/execution.rs#L1220) to take `i: &System` and update **all** callers in `crates/runtime/src/execution.rs`:
  - Direct `fast_sys_cacheable` callers: [`1477`](../../../crates/runtime/src/execution.rs#L1477), [`1650`](../../../crates/runtime/src/execution.rs#L1650), [`2070`](../../../crates/runtime/src/execution.rs#L2070) (note [`2074`](../../../crates/runtime/src/execution.rs#L2074) tests `sys_fast_kind(i.kind)`).
  - Direct `frame_sys_kind` callers: [`1221`](../../../crates/runtime/src/execution.rs#L1221), [`1382`](../../../crates/runtime/src/execution.rs#L1382), [`1702`](../../../crates/runtime/src/execution.rs#L1702), [`2036`](../../../crates/runtime/src/execution.rs#L2036).
- Preserve the existing one-page rule (`b.source_gpa[1] == u64::MAX`) when calling `sys_current_note`.
- Keep `SYS_CURRENT_SETS = 32` ([`crates/abi/src/execution.rs:2491`](../../../crates/abi/src/execution.rs#L2491)) initially so `sys_current_invlpg` ([`cache.rs:1746`](../../../crates/runtime/src/cache.rs#L1746)) does not double its scan cost; only enlarge if conflict misses are later measured.
- `frame_sys_kind(i: &System)` uses a `const u128` bitmask for unconditional kinds (`RDTSC | RDTSCP | CPUID | XGETBV | NOP_RUN | LDMXCSR | VLDMXCSR`) so `-C jump-tables=no` keeps all 7 call sites branch-lean, returning `true` only when `i.lock == 0` and either that mask hits or:
  - `MOV_FROM_CR` with `matches!(i.cr, 0 | 2 | 3 | 4 | 8)`
  - `MOV_TO_CR` with `i.cr == 8` (**excluding `CR2`** — see §4.4)
  - `MOV_FROM_SREG` with `i.memory == 0 && i.cr <= SREG_GS as u32`

### 4.2 Strict `Declined` vs `Fallback` Rule (No Replay After Step 0)

In [`try_frame_sys`](../../../crates/runtime/src/execution.rs#L1369-L1395), `NOP_RUN` at `step_idx == 0` sets `committed = true`, increments `s.systems`/`s.l2_hits`/`s.linker`/`system_counts`, clears `RF`, and probes step `step_idx == 1`. Returning `FrameSysResult::Declined` at `step_idx == 1` would fall back to step 0's slow path and **replay** step 0!
- Bind `let decline = if committed { FrameSysResult::Fallback(rip) } else { FrameSysResult::Declined };` at the top of the loop and use `return decline;` in **every** rejection arm (never literal `FrameSysResult::Declined`).
- Keep the initial implementation extra lean by admitting the newly added instruction kinds **only at `step_idx == 0`** (`if step_idx != 0 && !matches!(i.kind, system::RDTSC | system::RDTSCP | system::CPUID | system::XGETBV | system::NOP_RUN) { return decline; }`), returning `Fallback(rip)` at `step_idx == 1` if a `NOP_RUN` is followed by one of the new kinds. Chaining can be evaluated separately only if profiling justifies it.

### 4.3 `MOV_FROM_CR` (`!compat`, `s.cpu.cpl == 0`, `matches!(i.cr, 0 | 2 | 3 | 4 | 8)`)

- Require `!compat && s.cpu.cpl == 0` (else reject at `step_idx == 0` -> `Declined`; CPL-0 compat already routes through the interpreter).
- Read from `s.cpu`:
  - `0 => s.cpu.cr0`
  - `2 => s.cpu.cr2`
  - `3 => s.cpu.cr3`
  - `4 => s.cpu.cr4`
  - `8 => s.cpu.cr8 >> 4`
- Write `unsafe { (*frame_ptr).x[SRA[i.reg as usize]] = val; }` (exact 64-bit register mapping via `SRA`, matching [`execution.rs:5730`](../../../crates/runtime/src/execution.rs#L5730) / [`abi/execution.rs:4415`](../../../crates/abi/src/execution.rs#L4415)). Advance `rip`, update commit bookkeeping, resume via `resolve_fast_target`.

### 4.4 `MOV_TO_CR` (`i.cr == 8` ONLY, `!compat`, `s.cpu.cpl == 0`)

- **Why `MOV CR2, reg` stays on the slow path:** Although writing both `s.cpu.cr2` and `FRAME_VA + frame::CR2` ([`execution.rs:4245`](../../../crates/runtime/src/execution.rs#L4245)) fixes inline `MOV r64, CR2` mirror visibility, Intel SDM Vol. 2B classifies `MOV to CR2` as a **serializing instruction**, and fast return ([`gates.S:198-213`](../../../crates/runtime/src/gates.S#L198-L213)) skips `dsb ish` when returning to previously entered EL0 code. Until a fast-return ordering proof or barrier is justified by profiling, `MOV CR2, reg` stays on the existing full path.
- **Checks (`cr == 8`):**
  - Require `!compat && s.cpu.cpl == 0` (else `Declined`).
  - Read `v = unsafe { (*frame_ptr).x[SRA[i.reg as usize]] };`.
  - If `v >> 4 != 0`: return `Declined` **before modifying `s.cpu.cr8`**, so the full path delivers `#GP(0)` at `current_rip`.
- **Commit & interrupt visibility (`IF == 1` and `IF == 0`):**
  - `fast_boundary_decline(s)` ([`execution.rs:1874`](../../../crates/runtime/src/execution.rs#L1874)) has already synced live CPL-0 `IF` from `FRAME_VA + frame::IF` into `s.cpu.rflags` and verified `events::none(s)` before `CR8` is written.
  - Save `old_tpr = s.cpu.cr8`, write `s.cpu.cr8 = v << 4`, advance `rip` (`rip = rip.wrapping_add(u64::from(i.length))`), and record commit bookkeeping (`s.systems`, `s.l2_hits`, `s.linker`, `system_counts`, `page_hits`, `rf_entry_pc = 0`, `rflags &= !RFLAGS_RF`).
  - If `s.cpu.rflags & RFLAGS_IF != 0`:
    - Because `fast_boundary_decline(s)` already checked `events::none(s)` (`NMI`/`INIT`/`ExtInt`/IRR) and only APIC IRR depends on `TPR[7:4]` ([`abi/lapic.rs:198`](../../../crates/abi/src/lapic.rs#L198)), skip the 6 `SeqCst` `ldar` loads in `events::none` when TPR rises or stays flat (`(s.cpu.cr8 & 0xf0) >= (old_tpr & 0xf0)`). Only when `(s.cpu.cr8 & 0xf0) < (old_tpr & 0xf0) && lapic::deliverable(s).is_some()` return **`FrameSysResult::Fallback(rip)`** (`fallback_after_frame_commit` banks, sets `s.cpu.rip = rip`, calls `completed`, and `after_system` delivers the interrupt at `next_rip`).
  - Else (`s.cpu.rflags & RFLAGS_IF == 0`):
    - **Critical `IF == 0` + inline `STI` invariant**: changing `TPR[7:4]` while `IF == 0` can unmask an IRR vector (allowing `STI_FIRST` / mid-block inline `STI` to take it) or re-mask a held vector (avoiding a spurious self-exit at a later inline `STI`). Because `prepare_fast_enter` skips `post_pending` ([`execution.rs:6181`](../../../crates/runtime/src/execution.rs#L6181)), call `post_pending(s, false);` whenever `(s.cpu.cr8 ^ old_tpr) & 0xf0 != 0` before `resolve_fast_target`!
  - Proceed to `resolve_fast_target(s, rip, context, generation)`; if `None`, return `FrameSysResult::Fallback(rip)`.

### 4.5 `LDMXCSR` / `VLDMXCSR` (`!compat`)

- **Prerequisites & SIMD/X87 gating (reject via `return decline;`):**
  - Require `!compat && i.memory != 0` (sanity check; in `!compat` 64-bit mode, `CR4.SMAP == 0` per [`abi/execution.rs:5007`](../../../crates/abi/src/execution.rs#L5007), `ADDRESS16` never occurs, `DS`/`ES`/`SS` have zero base/limit checks, and `FS`/`GS` wrap at 64 bits).
  - `LDMXCSR`: `s.cpu.cr0 & CR0_EM == 0 && s.cpu.cr4 & CR4_OSFXSR != 0 && s.cpu.cr0 & CR0_TS == 0`.
  - `VLDMXCSR`: `s.cpu.avx_enabled() && s.cpu.cr0 & CR0_TS == 0`.
  - Require `unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } == 0` (otherwise `return decline;`, so `bank()` folds live `frame.fpsr` into x87 exception flags first).
  - Require `cache::control().ram_ipa != 0` (note `cache::control().uncached_count | cache::control().uncached_fence == 0` is already enforced by `fast_boundary_decline(s)` at [`execution.rs:1900`](../../../crates/runtime/src/execution.rs#L1900), excluding any temporary UC shadow).
- **Complete architectural address calculation (matching [`host/src/system.rs:567`](../../../crates/host/src/system.rs#L567) & [`segments.rs:188`](../../../crates/runtime/src/execution/segments.rs#L188)):**
  - Read base (with `i.length` using fast-path `rip`, NEVER stale `s.cpu.rip`!):
    ```rust
    let reg_or_frame = |r: u32| unsafe { (*frame_ptr).x[SRA[r as usize]] };
    let base = match i.base {
        system::RIP => rip.wrapping_add(u64::from(i.length)),
        system::NO_REG => 0,
        r if r < 16 => reg_or_frame(r),
        _ => return decline,
    };
    let index = match i.index {
        system::NO_REG => 0,
        r if r < 16 && i.scale < 4 => reg_or_frame(r).wrapping_shl(i.scale),
        _ => return decline,
    };
    let mut ea = base.wrapping_add(index).wrapping_add(i.disp as u64);
    if i.prefixes & system::ADDRESS32 != 0 {
        ea = ea as u32 as u64;
    } else if i.prefixes & system::ADDRESS16 != 0 {
        return decline;
    }
    let seg_base = match i.segment as usize {
        SREG_FS => s.cpu.seg[SREG_FS].base,
        SREG_GS if s.cpu.cpl == 0 => unsafe {
            (FRAME_VA as *const u64).byte_add(frame::GS_BASE as usize).read_volatile()
        },
        SREG_GS => s.cpu.seg[SREG_GS].base,
        _ => 0,
    };
    let va = ea.wrapping_add(seg_base);
    ```
  - **Ordering vs `#SS`/`#GP`/`#AC`/`#PF`:** Before touching any shadow descriptor or loading memory, reject (`return decline;`) on:
    - Non-canonical or wrap (`segments::outside(&s.cpu, va, 4)` — covers all 4 bytes; lets slow path raise `#SS(0)`/`#GP(0)` per `segment`).
    - Page crossing (`(va & 4095) > 4092` — lets slow path handle multi-page walks).
    - Active alignment check (`alignment_check(&s.cpu) != 0 && (va & 3) != 0` — lets slow path raise `#AC(0)` cleanly before any load).
    - Note `fast_boundary_decline` already verified `s.cpu.dr[5] & DR7_ENABLES == 0`, so no watchpoints are armed.
- **Shadow-table validation, speculation barrier & ordered load:**
  - Read `desc = tables::descriptor(s.cpu.cpl, va)` ([`tables.rs:357`](../../../crates/runtime/src/tables.rs#L357)).
  - Require Normal WB EL0 RO or RW page leaf (`shadow::PAGE` includes Valid+Table/Page+AF+ISH+EL0, AttrIndx bits `[4:2]` must be `0`):
    ```rust
    if (desc & (shadow::PAGE | (7 << 2))) != shadow::PAGE {
        return decline;
    }
    let ipa = desc & 0x0000_ffff_ffff_f000;
    let Some(page_pa) = ipa.checked_sub(cache::control().ram_ipa) else {
        return decline;
    };
    let Some(page_ptr) = guest_ram().range(page_pa, 4096) else {
        return decline;
    };
    if cache::control().speculation_barriers != 0 {
        paging::speculation_barrier();
    }
    ```
    (Validating the full `4096`-byte RAM page via `guest_ram().range(page_pa, 4096)` excludes ROM, mapped devices, `LEGACY_HOLE`, all-ones pages, private memory, and holes, making `mmio::ram` redundant. Keeping descriptor check, barrier, and load adjacent with no intervening wait/ack/reset relies on an installed shadow holding the page until reset + acknowledgement, matching [`execution.rs:8078`](../../../crates/runtime/src/execution.rs#L8078).)
  - Load 4 bytes via `let val = u64::from(unsafe { rotate::load(page_ptr.add((va & 4095) as usize), 4) } as u32);` ([`rotate.rs:6`](../../../crates/runtime/src/execution/rotate.rs#L6), which emits a single volatile 32-bit load followed by `dmb ish`).
- **Validate value & lean single-commit fallback:**
  - If `val & !MXCSR_MASK != 0`: `return decline;` (slow path raises `#GP(0)` without altering architectural state).
  - Commit `MXCSR` once (avoiding both a whole-`Cpu` copy and any operand re-read):
    ```rust
    s.cpu.mxcsr = val;
    unsafe {
        (FRAME_VA as *mut u32).byte_add(frame::MXCSR as usize).write_volatile(val as u32);
        (*frame_ptr).fpcr = sse::fpcr_run(val, s.cpu.no_afp != 0, s.cpu.accurate_fp);
        (*frame_ptr).fpsr = 0;
        (FRAME_VA as *mut u8).add(frame::SIMD_FLAGS as usize).write_volatile(0);
    }
    ```
  - Advance `rip` and update commit bookkeeping.
  - Check `if s.cpu.code_context() != context { return FrameSysResult::Fallback(rip); }` — if mask/DAZ/FTZ/FP-control bits changed the translation key, fall back once at `next_rip` cleanly without re-executing `LDMXCSR`.
  - Why zeroing `fpsr` + `SIMD_FLAGS` is exact ([`sse.rs:34-48`](../../../crates/runtime/src/execution/sse.rs#L34-L48)): `LDMXCSR` completely replaces `s.cpu.mxcsr = value` (erasing prior accumulated SSE exception flags). Even if `resolve_fast_target` returns `None` and `fallback_after_frame_commit` calls `sse::bank`, ORing `0 | 0` leaves `s.cpu.mxcsr == val` untouched, and `frame::MXCSR` already holds `val as u32` for any subsequent inline `STMXCSR`.

### 4.6 `MOV_FROM_SREG` (`i.memory == 0`, `i.cr <= SREG_GS as u32`)

- Works at any CPL and both `!compat` and `compat` (translated compat user code; CPL-0 compat uses the interpreter):
  - `if i.memory != 0 || i.cr > SREG_GS as u32 || (compat && i.reg >= 8) { return decline; }` (bounds `cr <= SREG_GS` so `6`/`7` fall back for `#UD` per [`execution.rs:5483`](../../../crates/runtime/src/execution.rs#L5483), and prevents 32-bit `compat` from indexing `SRA32` scratch slots `SRA[8..15]` at [`execution.rs:4310`](../../../crates/runtime/src/execution.rs#L4310)).
  - Map destination through `SRA[i.reg as usize]` (never raw `x[i.reg]`, where `i.reg == 0` would overwrite `x0` / next RIP!).
  - Match [`segments.rs:100-105`](../../../crates/runtime/src/execution/segments.rs#L100-L105):
    ```rust
    let v = u64::from(s.cpu.seg[i.cr as usize].selector);
    let r = SRA[i.reg as usize];
    unsafe {
        if i.size == 2 {
            (*frame_ptr).x[r] = ((*frame_ptr).x[r] & !0xffff) | v;
        } else {
            (*frame_ptr).x[r] = v;
        }
    }
    ```

### 4.7 Stack-Frame Impact Check

- Check both `stack` and `stack-profile` in [`tests/static/family.toml:13`](../../../tests/static/family.toml#L13) (`tests/static/check_resident_stack.py`, 25% headroom on the 80 KiB exception stack including nested fault paths). Keep helpers clean without duplicating `try_frame_sys` stack locals across match arms.

---

## 5. Track 3: Explicitly Deferred (Future Conditional Work)

Track 3 (inline `CR8` in FEX-generated CPL-0 blocks) is **deferred** pending post-Track 1+2 measurements on the same Mac. Before considering any FEX work, measure:
- Global flushes broken down by trigger (`CR4.PGE`, `INVPCID` type 2, other CR writes, capacity) and dirty group occupancy;
- CR reads/writes broken down by register number and direction (`cr` × read/write);
- Actual `try_frame_sys` commits, fallbacks, and declines (plus wall time vs vCPU time).

Any future inline `CR8` design must solve blockers identified in review that do not exist while writes stay resident-owned:
1. A pending summary independent of **old TPR** (a `"highest deliverable IRR class"` omits vectors masked by old TPR that a lowering would unmask, across host posts, IPIs, timer/self-posts, ISR acceptance, EOI, and reset).
2. No interruptible commit point between an EL0 store to `frame::CR8` and exit (plus updating unbanked `load_in_place → lapic::peek` at [`mmio.rs:313`](../../../crates/runtime/src/execution/mmio.rs#L313) / [`lapic.rs:480`](../../../crates/runtime/src/execution/lapic.rs#L480), enforcing CPL-3 frame-trust rules, and updating FEX secondary tables & own-RIP admission).
3. If `MOV r64, CR8` reads still dominate after Track 1+2, prefer a **read-only** `frame::CR8` mirror with writes kept resident-owned in `try_frame_sys`.

---

## 6. Out of Scope

- Adding Windows to `tests/` or `tools/bench/` (ad-hoc manual profiling only).
- Port I/O (`IN`/`OUT`), `STMXCSR`, `MOV CR2, reg` fast path, 32-bit `CR8`, or Windows spinlock `pause` yielding.
- Any OS-specific detection or guest-address heuristics.

---

## 7. Verification & Kill-Tests

1. **Static & unit checks:**
   - `tools/natemu-test run tests/static` (explicitly verifying both `stack` and `stack-profile`, `no-jump-tables`, ABI layout, and `Control` size).
   - `tools/natemu-test run tests/unit/family.toml::rust/all`
2. **Targeted system, fault, and FP suites (including `link-check` and `pcid-check`):**
   - `tools/natemu-test run tests/system -k "pcid or k1 or u4 or x3 or i5"`
   - `tools/natemu-test run tests/faults tests/fp`
3. **New regression cases & negative mutation kill-tests (each new check verified to fail when mutated):**
   - **Proving fast-path commit:** Track 2 behavioral tests must run on a **non-`io-test-hooks`** runtime (`cfg!(feature = "io-test-hooks")` disables `try_frame_sys` at [`execution.rs:1359`](../../../crates/runtime/src/execution.rs#L1359)) and explicitly assert fast-path commit / fallback counters (not merely architectural register results).
   - **Track 1:**
     - `CR4.PGE` off (`1 → 0`) -> edit mapping/write page -> `CR4.PGE` on (`0 → 1`) verifies no stale code/data translation survives;
     - `INVPCID` type 2, `LIN_GLOBAL` epoch bump + `INVLPG` (including a unit test where `tlb(false)` advances `epoch` so `global_epoch` jumps across `0x1_0000_0000` without landing on `(global_epoch & 0xffff_ffff) == 0`), saved-PCID `NOFLUSH` after global invalidation;
     - Arena compaction during a nonzero `GTLB` collision + dormant L1 table reuse + `io_checkpoint` away-vCPU `tlb(true)`;
     - `link-check` audits (`clear_l1`, `gtlb_clear`, `check_l1_lists`) with a negative mutation (omitting `l1_dirty`, `l1_dirty_any`, `gtlb_dirty`, or epoch wrap check) caught immediately by `stop::LINK_CHECK` / stale execution.
   - **Track 2:**
     - `MOV_FROM_CR` (`CR0/2/3/4/8`); `MOV CR2, reg` confirmed still serializing/slow-path (with follow-up prefix-free inline `MOV r64, CR2`);
     - `MOV_TO_CR` (`CR8`): raise, lower with `IF = 1` unmasking IRR at exact next RIP, lower with `IF = 0` (both raising and lowering across `EVENT_PENDING`, plus subclass-only `0x2f -> 0x20` clear) followed by both `STI_FIRST` block entry and mid-block inline `STI`, xAPIC MMIO `load_in_place` of TPR/PPR right after `try_frame_sys` `MOV CR8`, lower masked by higher dominating ISR, `CR8 >= 16` `#GP(0)`;
     - `LDMXCSR`/`VLDMXCSR`: normal load + immediate inline `STMXCSR`, `RIP`-relative operand (`rip + len`, not stale `s.cpu.rip`), `ADDRESS32` truncation + `FS`/`GS` override under inline `SWAPGS`, `X87_RUN != 0` fallback preserving x87 flags, `#GP(0)` reserved bit, `#AC(0)` misaligned, page-crossing operand (`va & 4095 > 4092`) with reserved bits into an unmapped second page (`#PF` beats `#GP(0)`), Compat32 null-`DS` / limited-`FS` `#GP(0)` declining cleanly, `code_context` change committing once and taking `Fallback(next_rip)` while clearing `fpsr`/`SIMD_FLAGS`, `fallback_after_frame_commit` on uncompiled target preserving loaded MXCSR, speculation-barrier enabled path, and UC/MMIO/unmapped/`LEGACY_HOLE` operand declining cleanly;
     - `MOV_FROM_SREG`: `ES..GS` 16-bit high-bit preservation vs 32/64-bit zero-extension, `cr == 6/7` raising `#UD` on slow path, compat user mode;
     - `NOP_RUN` followed by failing/new-kind step-1 instruction confirming `Fallback(current_rip)` with zero step-0 replay.
4. **Current-state design doc updates (same change per `AGENTS.md`):**
   - Update [`docs/design/memory.md`](../../design/memory.md#L107-L112) (`LIN_GLOBAL` epoch tagging + dirty-group bitmaps) and [`docs/design/translation.md`](../../design/translation.md#L133-L135) (expanded `try_frame_sys` instructions).
5. **Full gate & ad-hoc Windows re-profile:**
   - `tools/natemu-test run --gate` before merging any code change into `main`.
   - Re-run ad-hoc Windows Pass 1 (`--features perf`, `disk.root.snapshot=true`) on the same Mac to compare `tlb`, `link`, `lookup`, `miss`, `system`, and wall time.
