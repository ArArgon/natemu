# U7: the 1-vCPU regressions of the standing set

Step U7 of [kde-desktop-plan.md](kde-desktop-plan.md), branch `u7-compat`. The question: why the prototype is slower
than `main` on bench `mixed-far-natemu` (+37% on the Mac mini M4), `guest-hackbench32-int80` (+10.6%) and `guest-mem`
(+7.2%) at 1 vCPU, and what removes it.

Every number here is an experiment on the rented M4 (Apple M4, 4 performance cores), 1 vCPU, one run each, both sides
on that machine: `main` `29426291` (`TESTKIT_BENCH_AT=main`) and the prototype, in one checkout. Each number names its
case and run. The Mac mini's A/B decides; these size the changes. Times from the `-profile` and `-sample` cases are of
the `perf` resident, whose accounting costs time of its own: they place a cost, they do not measure it.

## 1. Where the time went

Timings before any change (prototype `177daaaa`, run `20261130-094432-d0c3`; `main`, run `20261130-094618-99c6`):

| Case | `main` | prototype |
|---|---|---|
| `mixed-far-natemu`, ns per iteration | 1,735 | 2,390 (+38%) |
| `guest-hackbench32-int80`, passes (s) | 25.43 / 25.12 | 27.70 / 27.70 (+9.6%) |
| `guest-mem`, passes (s) | 5.99 / 5.77 | 6.31 / 6.16 (+6%) |

1. **`mixed-far`: the far transfers are dispatcher misses, and the full path's lookups cost more.** A near RET
   returns to the far CALL or RETF, so three of an iteration's four far transfers are computed exits' targets, not
   literal exits': 3 dispatcher misses and 4 system instructions per iteration on both sides (bench
   `mixed-far-natemu-profile`, runs `20261130-095712-5cac` and `-095640-8b42`; the fourth follows a far return
   directly). The fast miss path declined each (a system decode) and the full path ran. There the prototype makes 10
   lookups per iteration, each a page-record answer, a probe of the shared table and `admit`; `main`'s are a probe of
   its own L2 for a block that is current.
2. **`int80`: the kernel's IRET is a dispatcher miss too.** It is reached by a computed exit at every return from an
   INT 0x80 system call: 32.3M misses a run. The fast miss path found its decode by the page record and the shared
   table every time: the `miss` bucket 116 → 213 ns a miss (+3.13 s), `lookup` +1.36 s, `revalidate` 0.31M → 67.6M
   entries (bench `guest-hackbench32-int80-profile`, runs `20261130-095448-b505` and `-095331-19fc`). INT 0x80 itself
   was fine (a literal exit, the decode cache: 1.6M misses in 64M trips).
3. **`guest-mem`: the decode cache was empty at nearly every trip, but that is not its time.** stress-ng's `vm`,
   `mmap` and `fork` phases make 2.49M page faults, 0.85M system calls and 1.0M other system instructions a run. Every
   #PF moved the INVLPG serial that every entry of the decode cache carried, so 5.23M of the run's 5.4M `sys_fast`
   probes missed (counter `sys_current_misses`, bench `guest-mem`). Once that was fixed, 1.6M still missed because two
   hot decodes shared a slot (an experiment build that counts misses by cause: 1.61M on another RIP in the slot, 1.04M
   on an empty one, under 3,000 on a stamp). With both fixed 1.08M miss, the ones `sys_fast` declines anyway. The time
   did not move (section 3): the gap is elsewhere, finding 4.
4. **`guest-mem`'s gap is spread over the guest's kernel code and the resident's trips.** Bench `guest-mem-sample`
   (250 us; runs `20261130-105741-7f52` `main`, `-105721-1d64` the fixed prototype), pass 1: 24,932 → 26,789 samples
   (+0.46 s), of them +1,120 in generated code and +762 in the resident. By phase: `vm` +231, `mmap` +704, `fork` +922.
   - In generated code, 961 kernel samples of the whole run are in guard stubs (role `far`, 0 on `main`): the
     kernel's direct links between global pages go through the global-page code TLB's stub where `main` has a plain
     branch. They are spread over the whole of the kernel's memory management (in `mmap` the largest gain of one symbol is 62 samples,
     `__slab_free`), so the rest of the gain in generated code is the same code running a little slower around them.
   - In the resident (bench `guest-mem-profile`, runs `20261130-095448-b505` and `-105506-6651`): `shadow` 259 → 279 ns
     over 8.0M faults (+0.16 s), `link` 84 → 106 ns over 5.4M trips (+0.11 s; the trip's extra loads of
     [u6-locks.md](u6-locks.md) section 5), `lookup` +0.10 s, `tlb` 682 → 3,306 ns over 26k CR3 loads (+0.07 s; with
     `int80`'s 617 → 4,126 ns over 75k loads it is the `u7-io5` track's).

## 2. What was built

- **(A) INVLPG and #PF empty the decode cache by region.** An entry of `Control::sys_current` carried the INVLPG
  serial, so any INVLPG or #PF emptied all of it. Now `cache::invlpg` empties the entries whose RIP is in the address's
  2 MiB region, found through a 64-bit filter of the regions in use (`Control::sys_regions`), so an event elsewhere
  reads no entry. MODE 53.
  - **Why it is sound.** An entry is a translation this vCPU's TLB may hold. INVLPG and a #PF invalidate the entries
    of the address's page (SDM Vol.3 4.10.4.1), and leave every other. The 2 MiB region covers the page itself and a
    large leaf over it: the rule the L1's linear chains follow (`lin_covers`), so the cache keeps nothing an L1 entry
    of the same page would not keep, and generated code enters those with no check. The other stamps stay: the TLB
    epoch (a CR3 load for a non-global decode, a global flush for any), the drain serial, the flush generation.
  - **A leaf of 1 GiB** is treated as its 2 MiB region, as the L1 treats it: an INVLPG elsewhere in the leaf keeps the
    entry. Linux maps no code so. Open with the L1's.
- **The cache has two ways a set** (64 entries; a hit in the second way makes it the first, a note replaces the one
  used longest ago). No soundness side: an entry is used under the same stamps.
- **(B) The fast miss path uses the decode cache.** `miss_fast` probes it before the page record, and a decode it
  looks up is admitted (`admit`, as `sys_fast` does) and noted. Before, it ran a looked-up IRET with no `admit`: a
  peer's decode of frames this vCPU had not marked was used, which U2's rule forbids; now such a decode takes the
  full path, which marks them.
- **(C) JMP, CALL and RET far run in `sys_fast` and from the fast miss path** (`sys_fast_kind`), and the fast miss
  path runs every `sys_fast` kind, not IRET alone.
  - **Why the far transfers may run there.** `sys_fast` works on the state record in place, which asks that nothing
    it calls copies the record out and back (a host request). IRET already runs there, through `segments::far_return`,
    the function RET far runs through; JMP and CALL far (`far_transfer`) use the same primitives: the resident's own
    walks for the pointer, the descriptor and CALL's frame, the accessed bit, their own faults delivered on the
    record, and a halt for what is not built (a 64-bit call gate). What they leave for the next boundary is what IRET
    leaves, and `sys_commit` tests it after the instruction as before: a mode translated code cannot run
    (`State::debug`), refused compatibility segments, a trap or event, the new code context's L1 table.
  - **Why every kind may run from a miss.** `miss_fast`'s checks before its lookup are the ones `sys_fast` makes
    before `sys_commit` (no debug state, shadow, pending invalidation or barrier, I/O window, LAPIC expiry, takeable
    event), and `sys_commit` makes each kind's own (SYSCALL from 64-bit code only, and so on).
- **Not built.** The far transfer that follows another directly (one of `mixed-far`'s four) still takes the full
  path after `sys_commit` finds a system decode at its target. Nothing for `guest-mem`'s finding 4: the kernel's guard
  stubs are [u6-locks.md](u6-locks.md) section 3 (b), the check that falls into the body, which is designed and not
  built; the `shadow` path's 20 ns a fault is not explained here.

## 3. What it gives

Same machine and cases, `main` as in section 1, the change at `35b49fe4` (A, B, C; run `20261130-100218-3aef`) and at
`e09992c7` (with the two ways; run `20261130-105005-efaa`):

| Case | `main` | prototype | A, B, C | with two ways |
|---|---|---|---|---|
| `mixed-far-natemu`, ns per iteration | 1,735 | 2,390 | 1,730 | 1,762 |
| `guest-hackbench32-int80`, passes (s) | 25.43 / 25.12 | 27.70 / 27.70 | 25.93 / 25.74 | 26.17 / 25.88 |
| `guest-mem`, passes (s) | 5.99 / 5.77 | 6.31 / 6.16 | 6.41 / 6.25 | 6.41 / 6.27 |
| `guest-mem`, `sys_current_misses` | | 5.23M | 2.69M | 1.08M |

- `mixed-far` is level with `main`: 3 lookups an iteration where there were 10, and no dispatcher miss counted.
- `int80` is 2 to 3% above `main` where it was 9.6%: the `miss` bucket 213 → 70 ns a miss, below `main`'s 116. What is
  left is the CR3 load's cost (finding 4's `tlb`) and `enter` (77 → 80 ns over 66M entries).
- `guest-mem` did not move, by finding 4: 4M fewer lookups a run are not seen beside it.

## 4. Tests

- K1 (`tests/system`, `run_u4.py --case sys-drop`, at 1, 2 and 4 vCPUs, block sizes default and 1): every vCPU at
  CPL 3 with its own tables calls `jmp $+2; int N; ret` on a user page at its first byte (the INT is a literal exit's
  target: `sys_fast`) and at the INT (a computed exit's: the fast miss path), twice each. The page's two frames differ
  in N alone. Each of 300 rounds maps the page to the other frame and drops the old translation at CPL 0 (INVLPG and
  a CR3 load in turn).
  - `u4-sys-drop`: no call may run the old frame's INT; strict on `sys_current_misses` (the cache is in use).
  - `u4-sys-drop-mutated`: the negative control. No vCPU drops its translation; the oracle must fail in every run.
  - A resident broken on purpose (never to land: `sys_current_invlpg` does nothing) fails `u4-sys-drop` in every
    run, 300 of 1,200 calls (rented M4, run `20261130-105939-10b5`).
- The far transfers' own results are `tests/system` `compat32`, `compat32-resident-limits`, `compat32-smp-limits`
  and `mixed-far`, which now run them through `sys_fast` and the fast miss path.
- Unit: `global_area_split_gen_and_io_test_layout` (the filter's bit is one a 2 MiB region), MODE 53 in both ABI tests.
- New bench cases, profiles and not timings: `guest-mem-profile`, `guest-mem-sample`, `mixed-far-natemu-profile`
  (`mixed-cost` writes each run's resident counters to `stats-N.json`).
- At `892527e6` (M2 Max): `tests/unit -k rust` 1,205 passed (run `20261130-105937-a28f`);
  `tests/system -k "u4- or k1- or regions or shared-stop or compat32 or mixed"` 3,285 passed, 2 failed (run
  `20261130-110747-0c01`): `k1-regions@4#2` and `k1-page-counts@2-diff` (49 page hits for 50). The same selection at
  `e3844a92`, before the two ways, failed `k1-regions@4#2` alone (run `20261130-101758-4eb0`), and a rerun of the
  `k1-c2` units passed `page-counts` and failed `k1-pic-two@2` (no local link made; run `20261130-114401-5bc2`). All
  three are failures the base has ([gate-rehearsal.md](gate-rehearsal.md) items 3 and 4: hits one or two off, a local
  link not made), at 2 or more vCPUs and not in every run. Not run: the 32-bit campaigns (`i386`, `x86st`) and the gate.
