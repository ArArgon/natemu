# String MMIO implementation plan

Reviewed design for supporting x86 string instructions (`MOVS`, `STOS`, `LODS`, `CMPS`, `SCAS`, with or without `REP`/`REPE`/`REPNE`) on device/MMIO pages in 64-bit mode and 32-bit compatibility mode, across both single-element (`FexcStringOp`) and bulk (`FexcRepStos`, `FexcRepMovs`) lowerings, plus unifying the resident's compat-32 `FS`/`GS` string handler ([`strings.rs`](../../../crates/runtime/src/execution/strings.rs)), with zero changes to `third_party/FEX`.

## Bit encoding (`site.guest_offset2` / JSON `"mmio"`)

Top bits `31..=30` equal `0b01` (`1u << 30`), disjoint from scalar MOV (`0b10`), `X87_INT64`/`GATHER_ELEMENT` (`0b11`), and `NONE32` (`0xffff_ffff`):

- `bits 0..=3`: `length` (`1..=15`)
- `bits 4..=6`: `op` (`0 = MOVS`, `1 = STOS`, `2 = LODS`, `3 = CMPS`, `4 = SCAS`)
- `bits 7..=8`: `log2(width)` (`0..=3` for 1/2/4/8 bytes)
- `bits 9..=10`: `repeat` (`0 = none`, `1 = REP/REPE (F3)`, `2 = REPNE (F2)`; `2` only for `CMPS`/`SCAS`)
- `bit 11`: `addr32` (`1` iff `0x67` address-size override in 64-bit mode; `0` in 32-bit objects)
- `bits 12..=14`: `src_seg` (`0 = ES`, `1 = CS`, `2 = SS`, `3 = DS`, `4 = FS`, `5 = GS`, matching `natemu_abi::execution::SREG_*`; always `3` for `STOS`/`SCAS`; `DS`/`FS`/`GS` in 64-bit mode; `ES`/`CS`/`SS`/`DS` in 32-bit mode)
- `bits 15..=29`: `0`

Allowed `(op, site.kind, site.width, site.data_class)` with `rmw == RMW_NONE`:
- `MOVS`: `(LOAD | STORE, w, GPR)` or (`repeat == 1 && (w == 1 || w == 8)` with `(LOAD_PAIR | STORE_PAIR, 16, GPR)`).
- `STOS`: `(STORE, w, GPR)` or (`repeat == 1` with `(STORE_PAIR, 16, GPR) | (STORE_PAIR, 32, FPR)`).
- `LODS | CMPS | SCAS`: `(LOAD, w, GPR)`.

Admission (`crates/host/src/admission.rs`, `crates/host/src/admission/structure.rs`) enforces length to next instruction boundary, compat-32 rules (`!addr32`, `width <= 4`, `!FS/GS`, no pair sites), 64-bit rules (`DS/FS/GS`), bulk marking (`admitted.bulk = true` even with `shape == false`), and (with `shape == true`) that every pair `StringCompletion` lies inside `self.bulk`.

## Resident execution & synchronization invariants

1. **`load_in_place` skip:** Any site with `object::string_completion(site).is_some()` skips `mmio::load_in_place` so two-operand `MOVSD`/`CMPSD` cannot partially complete or double-count LAPIC reads / `Mmio::completed`.
2. **State ownership across host waits:** `mmio::device` calls `bank_at(&mut s, f, b, site)` before `strings::mmio_step(s, sc)` so zero `&Block`/`&Site` references live across `REQUEST_PAGE`, `REQUEST_DEVICE`, or `REQUEST_DEVICE_POLL`.
3. **Preflight before side effects:** Zero-count `REP` commits without accessing memory. Otherwise, operand 0 then operand 1 (`MOVS`: source then `ES:RDI`; `CMPS`: `ES:RDI` then source) are preflighted in exact order (`segments::operand`, `outside`, `#AC`, `segments::pages`) and classified before any read/write side effect or `mmio::transfer`. Faults/refusals on either operand leave device/memory/registers untouched (and restore `REP CMPS` entry arithmetic flags if `previous & 2 != 0`).
4. **Page classification & host-exit ordering:**
   - Mapped regions are checked only after all `segments::pages` walks, snapshotting `(mapped_seq(), shadow_generation)`.
   - Unassigned reads reuse `mmio::readable_pages` (respecting `ALL_ONES_IPA | 1` shadows and `--strict-unassigned`); writes never call `REQUEST_PAGE` (so `unassigned_pages.reads` stays exact).
   - Crossing a page with any claimed device (or mixed Mapped+non-RAM, or non-RAM write) refuses `status::CROSSING`.
   - Before reading or writing any `Ram`/`Mapped`/`MixedRead` operand, re-check `(mapped_seq(), shadow_generation)` if `Mapped` and run `split_wait` (which also drains peer shootdowns after `AWAY_BARRIER` host exits); re-classify if a remap raced.
   - `Ram` writes run `FetchWrites(s).code_write` -> `dmb ish` -> `rotate::store` (or `copy_memory` if crossing) -> `dsb ish` -> `cache::rechecked`.
5. **Single-element commit:** Updates `RAX` (`LODS`) or `ARITHMETIC` flags (`CMPS`: `[RSI] - [RDI]`, `SCAS`: `RAX - [RDI]` via `sub_flags`), steps `RSI`/`RDI` by `±width` (`DF`) and `RCX`, records `watch::access`, preserves `RF` + `s.mid_string` while continuing `REP` (or clears `RF`/`mid_string` and advances `RIP` on last iteration / non-REP), and returns via `dispatch(&mut s)` (or `ends_in_mode` + `Ok(())` for compat-32 `strings::transaction`).

## Out of scope

Other non-MOV MMIO instruction forms (ALU/test-on-MMIO, `MOVNTI`, SSE/AVX `MOVUPS`/`MOVDQU`, `PUSH`/`POP`, `LOCK`/atomics, `OUTS`/`INS`) remain out of scope here.

## Verification commands

- `tools/natemu-test run tests/unit/family.toml::rust/all tests/unit/family.toml::rust-admission/all`
- `tools/natemu-test run tests/unit/family.toml::python`
- `tools/natemu-test run tests/system/family.toml::system/m3 tests/system/family.toml::system/mmio-flush-return tests/system/family.toml::system/k2-repbulk tests/system/family.toml::system/k2-repmovs tests/system/family.toml::system/compat32 tests/system/family.toml::system/compat32-resident-limits tests/system/family.toml::system/mapped-load-store tests/system/family.toml::system/mapped-refusals`
