# PCID stage 1: presented, exact, nothing kept; the go/no-go count

Status: December 1, 2026, branch `exp-pcid-stage1` (on `batch3` 3a45a219 with stage 0's two commits). Stage 1 of
[pcid-design.md](pcid-design.md) (branch `pcid-design-2`), section 5.

## What it does

- CPUID.1:ECX.PCID and CPUID.(7,0):EBX.INVPCID advertised, CR4.PCIDE valid (`tools/models/cpu_profile.json`).
- MOV to CR3 through one rule for the 64-bit transaction and the boot-time interpreter (abi `cr3_write`): bits 63:40
  reserved without PCIDE; with it bit 63 is the no-flush bit, never stored (reads 0), bits 62:40 reserved, bits 11:0 the
  PCID. MOV to CR4 through one rule (`cr4_write_ok`): PCIDE set only with EFER.LMA = 1 and CR3[11:0] = 0; any PCIDE
  change is a global flush (as `CR4_PAGING` was). CR0.PG cleared with PCIDE = 1 is #GP in the interpreter (the
  64-bit transaction refuses every PG clear already).
- INVPCID r, m128 (host decode, resident transaction), in the SDM pseudocode's order: CPL, the descriptor's read (#GP
  or #SS for a non-canonical operand, #PF), the type (the whole register), the descriptor (bits 63:12 reserved for every
  type, a non-zero PCID with PCIDE = 0 for types 0 and 1, a non-canonical address for type 0). Type 0 does INVLPG's
  work, 1 and 3 a CR3 load's flush, 2 the global flush.
- Every load with bit 63 set does a flushing load's whole work, so no PCID's entry outlives a CR3 load; the SDM allows
  it (a processor may invalidate any entry at any time, Vol.3A 5.10.4.1).
- Counters (`Control::pcid`, `k1.pcid` in the timing log, summed by `tests/bench/guest_userland.py` `pcid_summary`):
  CR3 loads by form, `held` (bit 63 to a PCID made current since its last invalidation: what stage 2's slots would
  still hold, without their count limit), `cold` (bit 63 to another), `flush` (bit 63 clear, another value), `same`
  (bit 63 clear, CR3's value: Linux's full local flush); demand shadow installs charged to the form of the vCPU's last
  load (until its next); INVPCIDs by type; distinct PCIDs. A PCID stops being held at INVPCID type 1 naming it, types
  2 and 3, a global flush and a full shadow reset. INVPCID types 1 and 3 also count in `k1.cr3_loads` (they run a CR3
  load's flush). MODE 59.

Recorded deviation: INVPCID in the boot-time interpreter (CPL 0 compatibility mode, protected mode) is not decoded
there: a typed stop, as for every instruction the interpreter does not run. Linux issues it only in 64-bit mode.

Open, as pcid-plan 2.3 left it: the order of #GP for a type above 3 against #PF of the descriptor's read (natemu reads
first, as the SDM's pseudocode; KVM's emulation checks the type first). No case depends on it.

## Tests

`tests/system` (`tests/system/run_pcid.py`), each with a `-mutated` negative control (the program expects one wrong
answer, so its oracle must fail):

| Case | What |
|---|---|
| `pcid-arch` | CPUID bits; MOV CR3 #GP (bit 63 with PCIDE = 0, bits 62:40) and read-back (no bit 63, bits 11:0 kept); PCIDE set with CR3[11:0] = 0 and not, cleared with any; INVPCID's #UD (LOCK, register form), #GP (type, the whole register; reserved bits, every type; PCID with PCIDE = 0, types 0 and 1 only; non-canonical address, type 0 only; non-canonical DS operand), #SS (RBP operand), #PF (a descriptor crossing into an absent page, CR2 that page), the ignored fields. `user`: CPL 3 #GP for MOV CR3/CR4 and INVPCID (before the operand). `interp-*`: the interpreter's #GP for PG cleared with PCIDE = 1, PCIDE set with CR3[11:0] not 0, PCIDE set with LMA = 0 |
| `pcid-flush` | P and Q (PCIDs 1, 2) map the same code and data pages to their own frames: after a load without bit 63 the new frame, with bit 63 P's old or new, never Q's; at CPL 0 and (`user`) CPL 3 |
| `pcid-invpcid` | types 0 and 1 (current and another PCID), 3 (a global page's old frame allowed), 2 (not), INVLPG of a global page |
| `pcid-pcide` | PCIDE 1 to 0 drops every entry, global ones too; 0 to 1 needs no invalidation |
| `pcid-controls` | CR0.WP, EFER.NXE, CR4.SMEP changed with no load and under Q before a no-flush load of P: rights walked again (natemu's policy, stricter than the SDM's minimum) |

1 and 2 vCPUs, block sizes default and 1 (`pcid-arch` 1 vCPU). The resident mutations,
`tests/system/run_pcid_mutations.py` (under `tools/vmlock.py`): 24, every one red on the M2 Max (a no-flush load keeping
everything, with PCIDE every load keeping, bit 63 stored, bit 63 accepted without PCIDE, bit 62 accepted, PCIDE set with
CR3[11:0] not 0 in both paths, PCIDE set with LMA = 0, PG cleared under PCIDE in the interpreter, INVPCID at CPL 3, its
type's high half ignored, its reserved bits, PCID-with-PCIDE-0 and canonical checks dropped, the descriptor read as 8
bytes, each type's invalidation dropped or type 2 not reaching global entries, PCIDE, WP, SMEP and NXE changes not
flushing); the baseline green.

## Go/no-go (stage 2)

Debug cases, Mac mini M4, natemu `9271ac3b` (this branch), December 1, one boot each (`perf` resident, 4 vCPUs). The
gate (design section 5): installs after no-flush loads to a held PCID, at 1.39 us each (section 1.1's `shadow` +
`abort` per install, an experiment), at least 4 vCPU-s on Speedometer. Beside it, at each run's own `shadow` + `abort`
per demand install.

| Case | CR3 loads held / cold / flush / same | h (held share) | installs after held loads (of all) | vCPU-s at 1.39 us / at the run's own | `shadow` + `abort` |
|---|---|---|---|---|---|
| `speedometer-profile` | 54,555 / 137 / 7,535 / 6,400 | 0.795 | 8.48M (of 11.65M) | **11.8** / 13.6 (1.60 us) | 12.79 + 5.85 vCPU-s |
| `desktop-kde-browser-profile` | 142,214 / 441 / 44,730 / 23,404 | 0.675 | 17.15M (of 26.50M) | **23.8** / 30.0 (1.75 us) | 31.29 + 15.13 vCPU-s |

Seven distinct PCIDs a vCPU (Linux's 0 and its six dynamic ones), INVPCID only of type 2 (78 and 1,274 a boot).
**Go: stage 2.** The installs counted follow a held load until the vCPU's next load, first touches of the address space
included (no counter here tells them from refills); stage 0's per-page model put refills at 11.94 vCPU-s on the
rented M4 (an upper bound), and h here (0.80) is under its 0.86 bound by CR3 value, as Linux's `tlb_gen` flushes take
some returns.

## A/B: the presented PCID's cost

Bench cases, Mac mini M4, one session (December 1, 01:54 to 03:11), one run a side, group by group: base `batch3`
3a45a219 (`TESTKIT_BENCH_AT`), stage 1 natemu 9271ac3b. Seconds of one boot's first run, lower is better, unless the
row says otherwise.

| Case | base | stage 1 | change |
|---|---:|---:|---:|
| `guest-build` | 6.372 | 6.440 | +1.1% |
| `guest-startup32` | 5.047 | 5.072 | +0.5% |
| `guest-mem` | 6.568 | 6.575 | +0.1% |
| `guest-sqlite32` | 5.578 | 5.644 | +1.2% |
| `guest-hackbench` | 10.725 | 11.290 | +5.3% |
| `guest-hackbench`, second pair (03:11) | 10.922 | 11.145 | +2.0% |
| `guest-hackbench32-int80` | 26.096 | 25.534 | -2.2% |
| `guest-7zip` | 3.674 | 3.623 | -1.4% |
| `guest-locks` | 3.567 | 3.503 | -1.8% |
| `guest-hackbench-pti` (the PTI canary) | 665.9 | 660.7 | -0.8% |
| `guest-build`, 4 vCPUs | 3.055 | 3.079 | +0.8% |
| `guest-hackbench`, 4 vCPUs | 3.677 | 3.441 | -6.4% |
| `guest-locks`, 4 vCPUs | 5.957 | 6.085 | +2.1% |
| `guest-scimark`, composite Mflops (higher is better) | 3,540 | 3,268 | -7.7% |
| `speedometer-natemu`, score (higher is better, median of 3 boots) | 3.457 | 3.480 | +0.7% |
| `desktop-kde-browser`, Speedometer in Chromium (higher is better) | 4.43 | 4.32 | -2.5% |
| `desktop-kde`, the boot | 141.9 | 144.6 | +1.9% |

Level but two rows. SciMark's composite moves with FFT alone, which is bimodal on this machine (the base's own two
runs: 3,059 and 1,559 Mflops; stage 1's 1,766 and 1,563); its other four kernels are within 1.4% (sparse, second
run, -4.4%). `guest-hackbench` at 1 vCPU is slower in both pairs (+5.3%, +2.0%; the base itself moved 1.8% between
them), so a loss of about 3% may be real; at 4 vCPUs it is 6.4% faster. Not diagnosed: every load there still flushes
(160 processes on Linux's six PCIDs), and natemu's added work per load is a few counter and bitmap writes. The desktop
windows (application starts, UI steps) swing by up to 35% either way between the two boots and are not read as a
change. The PTI canary is level: with PCID presented Linux tags its two page-table copies with two PCIDs and every
switch still flushes here, as every PTI switch flushed before.
