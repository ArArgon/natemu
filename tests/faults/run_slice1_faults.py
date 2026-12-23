"""Precise guest faults in the VM against QEMU prefix runs (slice 1, S1e): the cases and their judge. slice1_faults.py runs them.

Cases are derived from program descriptions, never written per program:

* Page mutations (any corpus with `asm` works). For every program,
  every data page an access touches, and each mutation (`unmap`: clear P; `readonly`: clear R/W), the expected
  fault is the first access in program order the mutation affects (readonly: the first write-intent access).
  Effective addresses come from the generator's `asm` text evaluated in QEMU's prefix state at that instruction
  (tools/reference/ref.py `prefix`), never from fexc.
* Paging cells (S3a2): the controls CPL 3/0, CR0.WP, CR4.SMEP (also with supervisor
  code pages), EFER.NXE (CONTROLS) crossed with a mutation (`unmap`: P; `readonly`: R/W; `supervisor`: U/S; `reserved`:
  bit 51, PS in a PML4E/PDPTE or bit 13 of a 2 MiB leaf; `np-garbage`: every bit but P; `noexec`: XD) of the entry at
  level 1-4 of a touched data page's walk or of the code page's, with that page's 2 MiB range one PDE leaf or not; and
  (M2) memory-type bits in that page's walk, from one rotation (`MEMTYPES`: the leaf's PAT index 0-7 by PWT, PCD and PAT,
  crossed with PWT/PCD patterns in the PML4E, PDPTE and PDE; the label's `-patNuM`), which change no outcome.
  Each corpus program takes the next cells of one rotation per target (data/code), so the corpus covers every
  combination. The access-form programs (`paging_programs`: DATA_FORMS, pop/ret reads and page-crossing accesses) take,
  for each page they touch, every control x mutation of its leaf, then the next cells of a rotation over the upper levels
  and 2 MiB leaves, at three placements (`PLACEMENTS`; QEMU runs the program low and its results move with it).
  In each, the code, the data/stack pages and the store base `rdi` (`SCR`, a page of its own) sit under three different
  PML4 entries, so a mutated entry of the page under test never takes the prelude's store or the fetch first: all in
  the lower half; all in the upper canonical half (the pointer registers move with the pages); and the code alone in
  the upper half with lower-half operands. Every such program must fault at its own access in at least one cell
  (`access_cells`, checked before any VM run). A cell without a fault expects the program's QEMU full run. A fetch
  fault at the first instruction must come before any compile.
  The reference runs are QEMU user-mode, i.e. CPL 3; the CPL 0 cells compare the VM against them, which is valid only
  while the corpus has no popf or other privileged or CPL-dependent instruction (pushf, admitted since I1, pushes the
  same image at both: IF = 1, IOPL = 0, AC = 0).
* I1: DATA_FORMS also holds the I1 memory forms (shld/shrd, cmpxchg and xadd without LOCK, popcnt/tzcnt, BMI loads,
  movnti, pushf, enter, leave) and a prefetch hint, which never faults (SDM PREFETCHh): its window and non-canonical
  probes expect the QEMU full run (`NOFAULT`). shld/shrd with a memory destination and a count masking to 0 is a
  write-intent read-modify-write like a shift by 0 (#PF W on a read-only page): the SDM gives the value ("no
  operation") but not the access; the pinned QEMU faults with error 7 for shld/shrd by 0, 64 (64-bit), 32 (32-bit) and
  CL = 0 alike (October 28), and fexc series14 writes the value back. `guest_state_probes` requires #GP at the
  noncanonical frame alias. Any corpus of `tools/reference/gen_i1.py` works as input too.
* I7: an FS/GS-overridden operand's address is the program's `fsbase`/`gsbase` + EA (mod 2^64) and it is never a stack
  reference (#GP(0), not #SS(0), when non-canonical, whatever its base register); `segment_probes` cover every memory form
  at a far, a negative and a wrapping base with a not-present page (CR2 = base + EA), a page-crossing access, a
  non-canonical address, a canonical straddle and the private window, and indirect branches through FS/GS operands to a
  non-canonical target. Any corpus of `tools/reference/gen_i7.py` works as input (its page mutations fault at base + EA).
  CS/DS/ES/SS prefixes are ignored (fexc series47-seg, owner decision of November 3; the reference AMD machine): the
  operand's default segment decides, SS-class for an RSP/RBP base, else DS-class; `null_segment_probes` put CS/DS/ES on
  RSP/RBP bases and SS on others.
* I3: DATA_FORMS also holds LOCK forms (one atomic each, write intent: a read-only page faults W even when LOCK CMPXCHG's
  comparison fails, the SDM's write cycle; LOCK NEG a load then a compare-and-swap; LOCK BTS its complete operand). CMPXCHG8B/16B are
  probes only (the pinned QEMU's full runs keep stale flags after them; the prefix state is right): not-present and
  read-only pages, CMPXCHG16B not 16-byte aligned (#GP(0) before the page walk, QEMU's order), split locks (every LOCK
  form and CMPXCHG8B, locked or not, crossing 16 bytes, a line or a page: since the no-stop change they run, the QEMU full run),
  and LOCK on forms that are not lockable (#UD, nothing executed: a register destination, a non-lockable opcode, a system
  instruction). Any corpus of `tools/reference/gen_i3.py` works as input (bt* with a register bit offset is skipped).
* Built-in probes (PROBES below): non-canonical data and stack addresses (#GP(0)/#SS(0)), stack accesses across the
  canonical gap (#SS(0)), E3's negative cases (`window_probes`): every class of the
  former private window (frame, state, tables, stacks, staging, resident text, shadow pool, guest-RAM alias, code area,
  dispatcher, code-write alias, metadata, lookup, global), both holes and poison values, each with every data form,
  page-crossing stores and pushes, and a call's push, plus both canonical straddles (first byte canonical and last not,
  and the reverse) with loads, stores, RMW, XCHG and stack forms, and RIP-relative accesses into the low hole and
  across into it: all fault in hardware at their site (no address guard), branches to non-canonical targets (#GP(0) at the branch), instruction fetch from a
  not-present code page, and divide errors (#DE: zero divisor and quotient overflow per width and signedness,
  register and memory divisors, a not-present divisor page before #DE, 64-bit divisions whose dividend needs 128 bits
  after a run of such divisions that do not fault).

The expected exception, from the instruction text and the prefix state alone, follows x86 and the contract's natemu
policies: per access in order, a non-canonical access (any byte) is #SS(0) for an RSP/RBP base or stack operation,
else #GP(0); then each page it touches in address order, #PF with CR2 = the first byte of the access in that page,
error code U | W (write intent; a read-modify-write's load is write intent) | P (protection) | RSVD. A branch target is
checked after the accesses that produce it and before a call's push. div/idiv: after its memory divisor is read, #DE
(no error code) when the divisor is zero or the quotient does not fit the destination (SDM DIV/IDIV), computed from the
prefix state. Fetch #PF: CR2 = the first instruction byte in the faulting page, error U | I (with NXE or SMEP) | P | RSVD.
bt-family memory forms access their complete operand-sized unit (AMD APM vol.3 BT/BTC/BTR/BTS). Instruction fetch is checked before the
instruction's data accesses. Page-walk outcomes and error codes follow SDM vol. 3 ch. 4 (`Machine`); A/D: natemu's
walker policy (`Machine`), leaf A/D bits compared per page (data exactly; code pages A where fetched, else either).

The VM must stop with exactly that exception record (vector, CR2, error code, RIP = start of the faulting instruction),
delivered through the driver's logging IDT since X1a (the state is the one its frame saved; the frame, handler RSP and
CPL are judged by tools/models/delivery_model.py, `delivery_check`),
or reach the program's end when nothing faults, its GPRs, masked RFLAGS and memory equal to the QEMU prefix (or full)
run (nothing later ran, no partial store); a built-in probe whose prefix is a known prelude (MOV, MOVABS, ADD, SUB, INC,
CMP) and the access-form programs (`paging_programs`, every placement) take their states from tests/lib/slice1_expected.py
instead (equal to QEMU's runs),
and the FEX frame intact. A stop at a declared slice limit before the instruction under test
(unsupported_form) is a failure: the case was not checked."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference'))
import ref  # noqa: E402
