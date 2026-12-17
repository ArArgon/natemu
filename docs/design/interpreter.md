# The boot-time interpreter

natemu translates 64-bit code. Everything a guest runs before that, and a few places after, is 16- or 32-bit code that
the translator does not take: real mode, protected mode (paging off), and compatibility mode at CPL 0. A small
interpreter in the resident runs it. It exists to carry boot code (firmware reset vectors, bootloaders, a CPU's
start-up stub, the kernel's 32-bit trampolines) up to 64-bit code, where the translator takes over. It is not a second
execution engine: it has no performance goal, and anything outside the boot forms is a typed stop, never a guess.

## What is interpreted

`Cpu::interpreted_mode` (`crates/abi/src/execution.rs`) names the states:

| Mode | When |
| --- | --- |
| Real | CR0.PE = 0 |
| Protected16, Protected32 | PE = 1 and EFER.LMA = 0 (CS.D chooses 16 or 32; CS.L is ignored; paging off, or legacy/PAE paging, which is a typed stop) |
| Compat16, Compat32 | IA-32e mode active, CPL 0, CS.L = 0 |

Anything else (64-bit code, compatibility mode at CPL 3) is translated.

**The forms.** The decoder maps iced-x86's mnemonics to our own operation numbers, the first-version table in `class`
(`crates/host/src/interp.rs`): the eight ALU operations, INC/DEC, shifts, BT*, XADD, MOV (including CR and segment
forms), MOVZX, LEA, PUSH/POP of registers, PUSHF/POPF, CLI/CLD/NOP/PAUSE, Jcc/JMP/LOOP/CALL/RET (near and far), LGDT/LIDT,
RDMSR/WRMSR, CPUID, HLT, WBINVD. Every other instruction decodes to `op::OTHER`, a typed stop that carries its bytes. An
encoding with no instruction is `op::UD`; one needing a 16th byte is `op::TOO_LONG`.

**What stops it.** A typed stop (`interp_fault`, `interp_unsupported`, `interp_memory`, `interp_event`, `interp_debug`,
`interp_mode`; `interp_bug` for a broken internal invariant) is precise: RIP at the instruction, nothing committed. The
interpreter delivers no exception into the guest: a fault the instruction raises is the stop (`interp_fault`, with vector
and error code), and so are events (interrupts, NMI), TF and breakpoints, device pages, gates and task switches,
privilege changes, and legacy/PAE paging. The record layout is in `stop::INTERP_FAULT`'s documentation
(`crates/abi/src/execution.rs`); the host's report (`diag::report`) names the mode, bytes and operation.
`debug.translation.interpreter = false` (`Control::interpreter_off`) turns the interpreter off so a CPU start-up test can observe the
state at its entry: the vCPU then stops there as the resident did before the interpreter existed.

## Where the pieces live

| Piece | Code |
| --- | --- |
| Decode (host, iced-x86, no guest memory, no fexc/cache/admission): `REQUEST_DECODE`, runs of up to `MAX_RUN` records | `crates/host/src/interp.rs` (`record`, `run_to`, `serve`); contract in `crates/abi/src/interp.rs` |
| The record, `Insn` (operation numbers, operands, sizes) and the executor core `exec::step`, which knows no interpreted mode | `crates/abi/src/interp.rs`, `interp/exec.rs` |
| The rules of far JMP/RET, segment loads, MOV CR0/CR4, pure and unit-tested | `crates/abi/src/interp/system.rs` |
| The loop, fetch, record cache, memory layer `Mem`, events, typed stops | `crates/runtime/src/execution/interpret.rs` |
| Memory and commit of the transitions (descriptor reads, accessed bit, the mode consequences) | `crates/runtime/src/execution/interpret/transitions.rs` |

The resident fetches the bytes itself (an instruction fetch at CS:EIP through the current translation, inside the CS
limit, from guest RAM or the firmware image only), sends them with the request, and executes the records the host
returns. A record carries its own bytes and is cached by linear address and `interpreted_key` (mode, CPL, CS.D); it is
validated by comparing those bytes with a fresh fetch at every execution, so self-modifying code and remapped pages
need no invalidation. Records live in the resident's cache as `SYSTEM | INTERPRETED` entries that translated code's
paths never find (the key has `INTERPRETED_CONTEXT`, bit 63), so the interpreter costs a running 64-bit OS nothing on
its hot paths.

`Mem` (the memory layer) translates every page an instruction touches first (paging off: the identity; compatibility
mode: the walk, A/D bits by CAS, #PF with the walker's error code), then classifies it: RAM, a device page
(`interp_memory`), the firmware image (read as RAM, stores dropped), or unassigned memory (reads all-ones, writes
ignored). Accesses of 1, 2 or 4 bytes inside 16 are one Arm access; LOCK uses `casal` inside 16 bytes and the split lock
across. Stores follow the code-write protocol of `segments::copy`, so translated code on the same page stays coherent.

## Its place in the resident: entering, leaving, transitions

**Entering.** A vCPU's start (reset, INIT, SIPI) enters `interpret::run` directly. A vCPU already translated reaches an
interpreted state only at a cold point: the end of a system transaction (`commit`, `set_cpl`) records
`debug::INTERPRET` in `State::debug`, and the next boundary in `find_from`'s loop enters. 64-bit kernel code reaches
compatibility mode at CPL 0 through `refuse_compatibility`'s CPL-0 arm (`kernel_compatibility`): a far JMP, CALL or
RET to a CPL-0 target with L = 0 completes and the interpreter takes over (Ubuntu's AP route, kvm-unit-tests'
5-level tests). L = D = 1, a return to CPL 1 or 2, and any IRET into compatibility mode stay `unsupported_code_mode`.

**Leaving.** A far JMP or far RET that loads a 64-bit CS (L = 1) with LMA = 1 completes in its pass; the loop's next
top finds no interpreted mode and returns to `find_from`. With LMA = 0 the L bit is ignored and the code stays
interpreted. Deviation: a 64-bit far transfer into CPL-0 compatibility code with RIP outside the new CS limit stops
loudly after it completes (`unsupported_code_mode`, `code_mode::PAST_LIMIT`), where x86 raises #GP(0) at the
instruction; no known code does this.

**The loop** (`interpret::run`): one instruction per pass. Order: the `find` prologue (I/O checkpoint, invalidations,
LAPIC poll); pending trap, TF or DR7 enable (`interp_debug`, an INIT first); events (`interpret::events`, an INIT or
SIPI is taken, anything else is `interp_event`); unsupported paging or CPL (`interp_mode`); the record; `exec::step` on
a copy of the register bank, written back when the instruction is done.

**Transitions** (the operations the resident owns: `interpret/transitions.rs`, rules in `abi/src/interp/system.rs`):
protected-mode far JMP and far RET, MOV Sreg, MOV to CR0/CR2/CR3/CR4, HLT. The checks follow the models
(`segment_model`, `modes_model`) in order, each failing as a typed stop with nothing committed. MOV CR0 handles PG and
PE changes (LMA set when PG rises with LME, cleared when PG falls; paging without LME is `interp_mode`); MOV CR4
rejects bits the CPU profile does not support. HLT parks the vCPU: an INIT wakes it, an NMI or an enabled interrupt wakes
it into `interp_event`, a SIPI changes nothing.

What a transition resets for translated code is what the 64-bit transaction would: the global TLB flush (`tlb(s,
true)`) on PG, WP, PAE, PGE or SMEP changes and on EFER LME/LMA/NXE writes, `tlb(s, false)` on MOV CR3. The interpreter
itself uses no shadow, L1 entry or translated block, so mode changes need nothing for its records.

**Ordering.** Interpreted and translated vCPUs share memory under x86 ordering; four litmus patterns (case
`natemu-litmus`) show no forbidden outcome.

## Deviations and open items

- CR4.MCE is accepted and presented, as the profile says (`tools/models/cpu_profile.json`); `LA57` and `SMAP` are `#GP(0)`,
  and `PCIDE` only outside IA-32e mode.
- Unassigned pages cost a host exit per access (`REQUEST_PAGE`, uncached); MTRRs off (power-on) make every access
  uncached with a barrier each. Boot code rarely touches either.
- Hook stops (the program driver's) must be static: a record cached before a hook appears at its address would pass it.
- A descriptor-table entry above 4 GiB in compatibility mode is `interp_unsupported` (none of the surveyed stubs).
- A long interpreted spin makes no host exit, as translated code does; one longer than the driver's watchdog is a forced
  stop.
- Not built: the forms outside the first-version table, gates, task switches, privilege changes, legacy/PAE paging.

## Tests

[interp-cases.md](../dev/interp-cases.md) is the contract of `tests/interp` (the generated per-instruction corpus, answers
from QEMU and KVM, `natemu`, `natemu-faults`, `natemu-machine`, `natemu-litmus`).
[real-code-suites.md](../dev/real-code-suites.md) is the contract of `tests/boot`'s real-code suites (kvm-unit-tests
`kut-natemu`, OVMF `ovmf-natemu`). CPU start-up through the interpreter: `tests/system` `initsipi-interpreter`,
`tests/boot` `exit-ap-natemu`; transitions from 64-bit code: `tests/smp` `system` (`seg-*-compat`, `seg-compat-tlb`).
The abi unit tests (`natemu_abi::interp`) cover `system.rs`'s rules against the models' outcomes.
