# Ladder at the U1 merge (`60171ac0`): what fails before U2/U3

Triage of rungs 3-6 and the rest of `tests/system`, for the U2/U3 author. Every case ran once through
`tools/natemu-test` on the U1 tree (`60171ac0`, detached). Cases that crashed on a test-side defect were run again on
`ladder-fixes` (tip `27892e2a`, two commits on `60171ac0`, nothing under `crates/`).

## Machines and runs

| Machine | Run | What |
|---|---|---|
| M2 Max (this Mac) | `20261130-022544-ec7a` | smp `coherence`, `sharedpt`, `corpora-c2`. I stopped it during `kicks` when the orchestrator asked me to move work off this Mac. |
| Mac mini M4 (`100.107.216.5`, new checkout `~/natemu-ladder-u1`) | `20261130-023638-4554` | rungs 3, 4 and 6, smp `kicks`, `io-stress-n4`. I stopped it once the remaining cases had moved to the rented M4. |
| Mac mini M4 | `20261130-023725-4408` | smp `coherence` again, at low load |
| Mac mini M4 | `20261130-024504-3508` | the rest of `tests/system` while the rented M4 was blocked. I stopped it when the rented M4 freed up. |
| Mac mini M4 (`~/natemu-ladder-fixes`) | `20261130-024451-934e`, `-025546-3488`, `-025623-53d0`, `-030152-bd22` | `ladder-fixes`: `k1-c*`, `k1-regions`, `k1-store`, `k1-store-pic`; `pic-*`; `u4-xsmc-storm-dma`; `block-at-oracle` |
| Rented M4 (new checkout `~/natemu-ladder-u1`) | `20261130-022550-b590` | the rest of `tests/system` (82 cases). For its first hour, a `natemu-peerlive` prepare held all 4 P cores, so only E-core cases ran. |
| Rented M4 | `20261130-025804-1d14` | the rung 3/4 cases the mini had not reached: `block-at-oracle`, `indirect-sites`, `s3b-*`, `shared-flush-store`, `shared-stop-d5`, `shared-stop-rep*` |

Rung 6 has `io-stress-n4` (in `tests/io`), and it was run.

## Counts (46 failing cases)

| Class | Cases |
|---|---|
| (a) expected until U2/U3 | 28 |
| (b) test or runner did not follow U1 | 18. All are fixed on `ladder-fixes`, and every one of them still fails afterwards on class (a) checks only. |
| (c) defect in kept code | 0 confirmed. Six items to re-check after U3 are listed below. |
| (d) pre-existing | 0 shown. I did not run the base. Older pre-U1 runs on the M2 Max at `d595474a`/`cb169395` (s4a-fix lineage, Nov 29-30) passed `coherence`, `k1-c4` and `x3-cases`. |

These passed: `sharedpt`, `corpora-c2`, `io-stress-n4`, `x3-stress`, `l4a-stress`, `mmio-flush-return`, `s3b-held-exit-race`,
`s3b-midblock-shadow`, `shared-stop-d6`, `shared-stop-fp`, `guard-stub-records`, `away-link-check`, `regions-irq`,
`k1-pcid-study`, `k1-store-pic`, `u4-herd`, `u4-link-peer`, `u4-spec-mix`, `u4-guard-xkill`, `u4-xas-link`, and
`u4-xsmc-storm-{direct,in-page,guarded,crossing,ram-alias,one-region}`. In the rest of the system family, 63 of 82 passed.

## (b) Fixed on `ladder-fixes`

1. **`6e6f25ab` `run_k1.py` reads the two-entry `k1.regions`.** U1 made `k1.regions` `[store regions, region of the last
   code]`. `row, at, far = k1['regions']` (line 2932) raised `ValueError: not enough values to unpack (expected 3, got 2)`
   at the `regions` program, so every case that runs it ended red after the programs before it. The affected cases are
   `k1-c1`, `k1-c2@1`, `k1-c2@2`, `k1-c3@1..3`, `k1-c4` (mini `-4554`), `k1-regions`, `k1-store` (mini `-4554`),
   `block-at-oracle` (rented `-1d14`, k1-store-oracle), and `pic-and`, `pic-body`, `pic-str`, `pic-svc`, `pic-forge`,
   `pic-forge-half`, `pic-forge-noncanonical` (rented `-b590`; `run_pic.py` then fails on a missing `k1.json`). After
   the fix, every one of them runs to the end (`k1-c4`: 322 program results, no traceback). What still fails is class
   (a) only.
2. **`27892e2a` `run_u4.py` uses `--s3b-test store-dma`.** U1 renamed the driver's `zero-store-dma` hook to `store-dma`
   (same six arguments). `u4-xsmc-storm-dma` failed with `unknown --s3b-test mode zero-store-dma` (mini `-4554`). After
   the fix the n1 runs pass, which shows the hook's DMA reaches the guest. The n2 and n4 runs fail as class (a), see
   below. No other test asks for a mode the driver lacks: I checked every `--s3b-test` mode in `tests/`.

## (a) Expected until U2 or U3

**Until U2 (a write kills a block for every vCPU; adoption marks; safe rollover).** These give wrong guest values or
hang. That is what U1 leaves without the private kill path.
- `smp/coherence` (M2 `-ec7a`, mini `-4408`). Wrong registers in `cc-fresh-new@4`, `cc-fresh-reused@4`, `cc-rounds@4`
  (and `cc-rounds@2 (max-block 1)` on the mini), for example `cc-fresh-reused@4 rep0: cpu3 rax: 0x4d5e6f5e != 0xcccccc72`.
  Peers run stale code after vCPU 0 rewrites it. The 2-vCPU forms mostly pass.
- `m3` (rented `-b590`): `FAIL xmc same ram=False block=1: vCPU 1 stop watchdog guest pc=0x801240200030 ... retries=899813`.
  The same for `toggle`, `reg` and `int3`.
- `r1b-c3`, `r1b-c4` (rented `-b590`): `r1b-poke@3: FAIL`. These are `text_poke` cross-modifying code with watchdogs on
  every vCPU.
- `u4-xsmc-storm-computed` (mini `-4554`): `cpu1: value after the IPI handshake 0x11, want 0x190`, at n2 and n4 b0.
- `u4-bp-adopt` (mini `-4554`): `cpu1 (armed): #DB 0 times ... want 50 at 0x158044` at n2 and n4 b0. This is a U2 test.
- `u4-xsmc-storm-dma` (after fix, mini `-53d0`), n2 and n4: `VM ended while waiting for S3b condition`. The hook waits
  for `code_marked(0, F)`, which is set only by `cache::mark` at compile time, so a vCPU 0 that runs a peer's block never
  sets it. This is U2's adopter `mark`.
- `shared-flush-store` (rented `-1d14`). Two sub-cases fail: `store-gen-rolled-dma` with the same "waiting for S3b
  condition" hang (rollover is U2's), and `stop-test-flush` on link counters (U3).
- `u4-guard-xkill-wrap` (mini `-4554`): the same "waiting for S3b condition" hang through `store-gen-rolled-dma` (U2
  rollover, U3 guard).

**Until U3 (no links are made: `links=0`, checked/local link counters 0).** The guest values are right in all of these.
- Link-counter checks: `k1-c*`/`k1-regions`/`k1-store` after fix (`(instances, checked links, local links) (N, 0, 0), at
  least (...)`, guard fkeys, `link-two-forms`, `alias-remap`, `low-cr3`, `pge-slot-ctx` "missing active CHECKED edge
  GS->PY"), `regions-guard`, `indirect-sites`, `block-at-oracle` (after fix), `pic-*` (after fix),
  `pic-ac-fence-user` (`ac: FAIL shares 2, instances 4, local links 0, links 0`), `compat32-resident-limits` and
  `compat32-smp-limits` (`cpu0 installed no links in the default run`).
- Stop and tail cases: `shared-stop`, `shared-stop-flush`, `shared-stop-rep` and `shared-stop-x87`
  (`c32-x87-sse-link@1: FAIL`) fail on link counters. `shared-stop-r3-probe` fails on r3 probe/tail continuation.
  `shared-stop-rep-exit` gets 5 rings where it wants 2 and 1: the REP self-exit is `svc #LINK`. `shared-stop-d5`:
  `guard-rf-stub exit 1: the guard stub of the block at 0x286000 is not its record's`, `dispatch_merged=0`, and
  spurious-resume hangs (D5 on the new stub words is U3's).
- Hot loops that were linked now exit on every iteration, so they miss their bounds:
  - `smp/kicks` (mini `-4554`, and again in its `kicks.rerun.log`): `hot@1 rep0: FAIL cpu0 stopped watchdog guest
    pc=0x801240203040 ... rcx: 0x157b56bd != 0x0`. The loop is not finished when the watchdog fires.
  - `k2-repbulk` and `k2-repmovs` (`linker entries {2000: 6001, 4000: 12001}`, kicks watchdog).
  - `k2-swapgs` (`only 84 stops`) and `k2-verw` (`stops 31`).
  - `x3-cases` `timer-divide-keeps-count`: the count drops 1868 over a `pause; dec; jnz` self-loop where the bound is
    1000.
  - Two timing cases, each seen on one machine only. `k2-sysfast` failed on the rented M4 (`kicks-events: 26
    interrupts, 0 outside CPL 3 or with IF = 0`) and passed on the mini. `m2-litmus-cost` failed on the mini (`control:
    WB shows no non-SC outcome`) and passed on the rented M4.

## Re-check once U3 lands (counter shapes, not guest results; I could not tie them to links with certainty)

They hold at 1 vCPU too (`k1-c1`, fixes run `-934e`), and they passed in `k1-c4` at `d595474a` (M2 `s4a-fix-wt` run
`20261130-001812-a1b1`):
- `k1-place-global (max-block 1)`: `revalidated = 3, want 2 (global L1 must survive CR3 switch without refill)`.
- `k1-page-counts`: `50 more blocks added (hits, walks) (100, 0), want (50, 0)`.
- `k1-invlpg-page` (page-record variant): `page record disagreed with the walk [3, 1] times (frame 4 ...), want 0`. Its
  program counts on a "kept link".
- `k1-l1-triple`: `misses of two more tails (want 1) = [0, ...]`.
- `k1-regions` at 2-4 vCPUs makes 5,600-8,800 store flushes at max-block 1 (`code used 0x0`). Each vCPU places its own
  copies in the 2-region store until U2 lets them share.
- `smp/kicks` forged stop: tampering one vCPU's block-entry word now halts other vCPUs with `bad_stop` too, for example
  `forged stop on vCPU 0: [bad_stop, bad_stop, cancelled, bad_stop]`. The test expects only V to halt, which assumes
  private code. That is a (b) expectation, but the right one is a U2 design choice, so I left it.

## Not done

- No base (`4f89ed74`) comparison: no failure needed one to separate (a) from (c).
- The rented M4's `~/natemu-peerlive` was not touched; its prepare finished on its own.
- Leftovers: the checkouts `~/natemu-ladder-u1` (on both M4s) and `~/natemu-ladder-fixes` (mini), and
  `~/u1-ladder.bundle` / `~/ladder-fixes*.bundle` / `~/ladder-*.py` on the remotes. No natemu, fexc or testkit process of
  these runs is left on any of the three machines.
