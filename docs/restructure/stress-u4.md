# U4 rungs 6 and 7 on `u23` `ebc73ac2` (unified code store)

Every case ran once through `tools/natemu-test` at `ebc73ac2` (natemu build `f784071f...`, fexc `410c99ec...`). Nothing
failed. No shared-store defect was found, so there is no reproduction to report.

## Where it ran

| Machine | Checkout | Run | What |
|---|---|---|---|
| Rented M4 | `~/natemu-stress-u4` (new: local clone of `~/natemu-ladder-u1` plus a bundle `60171ac0..ebc73ac2`, local `main` at `29426291`) | `20261130-034239-ccb0` | rung 6: `tests/system -k "x3-stress or l4a-stress"` (both exclusive) |
| Rented M4 | same | `20261130-034239-f12f` | rung 6: `tests/io --tier campaign` (9 cases, including `io-stress-n2`, `io-stress-n4`) |
| Rented M4 | same | `20261130-035046-f180` | rung 7: stress parts 0-8 (mem1, mem2, mem3, cpu1, cpu2, cpu3, proc1, proc2, proc3) at `scale=0.05,timeout=20` |
| M2 Max (this Mac) | `.natemu/stress-wt` | `20261130-034554-0251`, `-034756-b16b`, `-034838-b825`, `-035210-da30`, `-035858-2eb2`, `-040532-c977`, `-040616-71af`, `-040922-e0a2`, `-041026-ade6` | rung 7: parts 12 (code1), 13 (split), 9 (ipc1), 11, 10, 14, 15, 16, 17 at `scale=0.05,timeout=20`, one part per run, one VM at a time |
| M2 Max | same | `20261130-041706-bcae` (code1), `-042355-4943` (split), `-042852-54ff` (ipc1) | rung 7: parts 12, 13, 9 at `TESTKIT_PART_ARGS=stress:scale=0.25,timeout=60` |

The M3 was not used: it had 4.6 GB free, no stress image in its cache, and a new checkout would also need a natemu
build. That would have taken it under the 2 GB floor.

**One deviation on the rented M4.** It has no Apple `container`, and its cache had no stress image, so it could not
build the image. I copied the M2's cache entry `derived/685617ae...` (the stress image, 86 MB) to it. I also gave the
new checkout a `.natemu/config.toml` (untracked) with the M2's `[build] builder = "ssh:ubuntu@192.168.12.10"`, so that
its key names the same entry. `prepare` then found all four requirements in the cache and built nothing.

## Pass/fail per rung

**Rung 6: 3 of 3 selections passed.**
- `x3-stress`: 6 of 6 sub-cases ok (`apic-stress-x@4` and `apic-stress-x2@4`, `-x2@2`, each at max-block default and 1).
- `l4a-stress`: 2 of 2 (`l4a-stress-x@4`, `-x@2`).
- `io-campaign`: 9 of 9 (`io-stress-n2`, `io-stress-n4`, `lifecycle-reset`, `lifecycle-disable`,
  `lifecycle-corrupt-control`, `serial-unpaced`, `serial-paced`, `serial-loaded`, `soak`). The io-stress VMs are short:
  512 cycles in about 1.2 to 1.6 s, `split_operations` 9,774 at 2 vCPUs and 18,180 at 4.

**Rung 7, smoke size (`scale=0.05,timeout=20`, 4 vCPUs): 18 of 18 parts passed.** Of 153 stressor runs, 151 passed
and 2 were expected failures (`shm-sysv.r1` and `shm-sysv:root.r1`, the suite's `expected` entries for shm-sysv as
root). 0 failed, 0 missing. Every part ended `CT-END ... rc=0`, and every `--verify` row has `fail=0`.

**Rung 7 at `scale=0.25,timeout=60`: code1 6 of 6, split 7 of 7, ipc1 9 of 9 plus the expected `shm-sysv.r1`.**

## Shared-store defects

None. No wrong result, no `--verify` failure, no crash, no hang, no missing test.

## Timeouts rather than defects

All of these rows passed. In each, stress-ng stopped at its `--timeout` before it reached its op count. stress-ng
counts this as a pass, and so does the verdict. None needed a rerun.

| Row | Run | Ops done / target | Note |
|---|---|---|---|
| code1 `far-branch` | M2 `-034554-0251` (0.05), `-041706-bcae` (0.25) | 24 / 48 in 23 s; 68 / 242 in 63 s | About 1 op/s at 4 instances, against 194 op/s on the AMD reference (968 in 5 s). `correctness-stress.md` already listed far-branch as about 250x slower than the AMD machine, so this is a known slow path, not something the store introduced. I did not run a base A/B. |
| code1 `funccall` | M2 `-041706-bcae` (0.25) | 3,800 / 4,260 in 61 s | Listed as 25-40x slower in `correctness-stress.md` (same note). At 0.05 it finished: 880 ops in 14 s. |
| cache1 `prefetch` | M2 `-035210-da30` | 4 / 4 in 22 s | Also on the known slow list. |
| ipc1 `pipeherd`, `sem` | M2 `-034838-b825`, `-042852-54ff` | 5.4M / 23.5M in 21 s and 60 s; 0.94M / 4.7M | Time-bound op counts at both sizes. |
| cpu1 `mutex`, `mtx`; proc `vforkmany`; `yield`, `schedmix` | M4 `-035046-f180`, M2 `-035858-2eb2` | reached the 20 s limit | Scheduler-bound stressors. |
| mix `vm:mix1`, `mprotect:mix2` | M2 `-041026-ade6` | reached the 20 s limit | The mix rows run 11-12 stressors at once. |
| ipc1 `shm-sysv` (as root) | both ipc1 runs | 0 ops | The suite's expected failure (stress-ng's shm-sysv as root does no op on this kernel). |

## Not done

- No base (`29426291`) runs. No failure needed one to separate it from a pre-existing defect.
- I did not try a smaller stressor, 2-vCPU reproduction, because nothing failed.
- Leftovers on the rented M4: the checkout `~/natemu-stress-u4` (with its `.natemu/config.toml`), `~/stress-u4.bundle`
  and the copied cache entry `derived/685617ae...`. No natemu, fexc or testkit process from these runs is left on
  either machine.
