# fexc compile cost

What one fexc compile costs, where the time goes, and the per-request waste removed in November 2026. Measured on an
M2 Max with a Paper (Minecraft server) start under openjdk 25: about 507,000 requests over boot plus one start, almost all
small blocks of JIT-compiled Java (median 34 guest bytes; 9 of 20,000 Paper-phase blocks have any floating-point op).
The start times below come from a scratch driver and disk that no longer exist; the bench case `guest-paper`
(tests/bench/run_paper.py) is how a Paper start is measured now. The per-request costs can be measured again on any run
with the method below.

## How to measure without a VM

1. Record the requests of a real run: `--set debug.translation.record_requests=<file>` (or the key in the launch file) makes the host append every request it sends to fexc
   (u32 length + body, `crates/host/src/execution.rs`).
2. Replay them straight into fexc: `fexc --serve < <file> > /dev/null`. The stdin form of `--serve` reads exactly that
   stream. A full replay takes seconds, so profiles (`sample <pid>`) and A/B timings repeat cheaply.
3. Compare two compilers on the same stream reply by reply: code, JSON, object and extent must be identical; `args_read`
   may only lose bits (see below). `channel_replay_matches_the_pipe` in `crates/host/src/execution.rs` is the host's own
   form of this gate (`NATEMU_REPLAY`, `NATEMU_REPLAY_OLD`, `FEXC`).

Replay over stdin adds about 12% of read and write system calls that the host's shared-memory channel does not have;
the shares below leave them out.

## Where the time went (before)

About 2 µs per request plus 1.6 µs per guest instruction; a Paper block averaged 9.6 instructions (extended blocks:
up to four conditional branches per unit), 17 µs a request. Of that:

| part | share |
|---|---|
| natemu precision passes (floating-point checks, flushes, FMA, upper-zero) | 17% |
| FEX glue in the compile driver | 12% |
| natemu per-request setup, reset, capture and reply | 11.5% |
| natemu code-generator hooks (access sites) | 11.5% |
| FEX code generation | 11% |
| FEX register allocation | 10% |
| FEX IR building | 9% |
| FEX flag elimination | 8% |
| FEX decoder | 6.5% |
| natemu block cutting | 3.5% |

Memory allocation, spread over these, was about a fifth. The JSON reply is negligible (0.4%): `--serve` sends no report.
16% of requests were compiled twice: the first, extended attempt had more literal exits than the resident's four link
points and was thrown away after code generation. Those discarded attempts were 26% of the compile loop.

## What changed

- **Precision passes skip integer-only IR.** `AnyFpWork` (`tools/fexc/shim/fexc_precision.h`): without a
  floating-point op (`SimdFPOp`) or an x87 instruction, each of the five passes would change nothing, so they return
  after their per-compile clears. The answer is scanned once per compile.
- **An attempt that will be redone stops before the backend.** `Attempt` (`tools/fexc/fexc.cpp`) runs FEX's
  `GenerateIR`, counts the literal exits in the final IR (`LiteralExits`: one `svc #FEXC_SVC_LINK` per ExitFunction to a
  constant and per LOCK NEG), and skips code generation and the capture when the extended-block loop would retry anyway.
  An attempt that reaches the backend is still checked on its code words, as before.
- **Per-request state is reused, not freed.** The per-request lookup tables (`fexc_hook.h`) take their nodes from one
  arena that `ResetGlobals` releases after clearing them; the capture keeps its vectors' storage (`Capture::Clear`).
- **Over-long units stop before FEX's passes** (FEX fork, `GenerateIR`): fexc's `fexc_ext_abandon` hook sees the
  dispatcher's IR, and a unit the loop would compile again returns no IR there, before the x87, flag-elimination and
  precision passes and register allocation. No pass makes or removes an exit, so the count is the final one (checked equal
  on every recorded request); `Attempt` still checks the final IR and the code words.
- **FEX's pools keep their buffers in fexc** (FEX fork, `PoolBufferKeepClaimed`): fexc compiles on one thread all the
  time, so `DelayedDisownBuffer` no longer reads the clock to decide whether to give a buffer back.
- **The access-site hook tests op kinds by number.** `FexcRecordOp` looked each IR op's name up in two lists of names
  (39 string compares per op); a table by op number built once from the same lists replaces it.

Result on the recorded Paper requests: 17.2 → 12.0 µs a request (30% less replay time). Inside a Paper start (profiled,
empty compile cache) a fresh compile went from 26.1 to 19.4 µs, the fexc time of all four vCPUs from 11.25 to 8.35 s;
the start itself moved by about a second (38.7 → 37.5 s, within run-to-run noise): compiling is about 6% of vCPU time
there. Every reply is identical but for `args_read`.

### `args_read`

A reply's `args_read` names the gating request arguments the compile read; the host's compile cache keys on those only,
since an unread argument cannot change the compile. Skipped work no longer reads some: an integer-only block no longer
reads `--accurate` (nor `--daz`, `--ftz`, `--simd-unmasked` where those were read only by the precision passes), and a
discarded attempt's code generation no longer adds its reads. Such blocks can now be shared between floating-point
modes in the cache.

## December

A second profile (November 30, M2 Max, offline replays of two recorded streams: `guest-build`, 154,109 requests, and
`guest-startup32`, 64,177) found these plainly wasted per request, now removed:

- **No screen-constant plan without a screen.** `FexcHoistPlan` walked every IR op to plan the SIMD DE screen's
  constants; it now returns unless the precision pass placed a `FexcSimdSkip` op (`FexcPrecision::SimdSkips`).
- **Flag elimination keeps its worklist and block map** (FEX fork) across compiles instead of allocating a deque and a
  predecessor vector per IR block each time; the map grows to the largest unit's block count.
- **One `DebugData`** for every attempt, its vectors' storage kept.
- **No instruction-cache maintenance** (FEX fork) of the code `CompileCode` emits: fexc never runs it; the resident does
  its own maintenance where it places a block (`synchronize_code`, `crates/runtime/src/cache.rs`).
- **Per-op tests by table.** The fault-point and access predicates (`FexcPrecision::OpClasses`) and the JIT hooks' op
  tests (`FexcNamesByOp`) are tables by IR op number, asked before any per-instruction set lookup; `FexcRecordOp` builds
  no site record for an op that is no site, and the access switch runs for fault points only.

Every reply of both streams is identical to `main`'s (code, JSON, object, extent and `args_read`). Replay time per
request (an **experiment**: medians of three alternating replays in one batch, including the stdin replay's I/O, M2 Max):

| commit (cumulative) | build ns/request | change | startup32 ns/request | change |
|---|---|---|---|---|
| `main` deeb2701 | 10,531 | | 10,505 | |
| no screen-constant plan | 10,367 | -1.6% | 10,301 | -1.9% |
| flag elimination's worklist and map kept | 10,118 | -3.9% | 10,065 | -4.2% |
| one `DebugData` | 9,788 | -7.1% | 9,762 | -7.1% |
| no instruction-cache maintenance | 9,584 | -9.0% | 9,562 | -9.0% |
| predicates by table | 9,307 | -11.6% | 9,356 | -10.9% |
| hooks' op tests by table | 9,300 | **-11.7%** | 9,225 | **-12.2%** |

That batch ran beside other agents' work (runs spread up to 3%); in a quieter batch the hooks' table was 1.5% on its own
on the build stream (9,106 → 8,970 ns).

The pre-NZCV scan was not folded into flag elimination's walk: it runs forward over the IR before any elimination, with
state that crosses IR blocks, while flag elimination walks each block backwards over the CFG and removes writers.

## A0: no PC table, indexed joins

Stage A0 of the lazy-exceptions design (branch `lazy-exc`, `docs/restructure/lazy-exceptions.md`). The object no longer
carries natemu's PC table (`PcEntry`, 12 bytes an entry, 1.11 entries per guest instruction): it repeated, entry for
entry, FEX's own RIP-reconstruction stream in the code's tail (`DebugData.GuestOpcodes`, both written from the same
vector; checked equal on every reply of both streams, and on every object of the admission corpus and the test fixtures).
Its CF byte had no reader. Admission, the sampler's role tool (`tests/bench/sample_roles.py`), `check_sites.py` and the
replay gate read the stream instead (`code_object::pc_entries`); object version 5 (32-bit code 8); the generated code is
unchanged word for word. `JoinSites` and `MmioRecord` find their partners through a sorted index (`CfInverted` is left
only in the `--report` JSON). The objects are 13.6 bytes per guest instruction smaller (78.5 to 64.9 on build).

Every reply of both streams is identical to `main`'s once the base's PC table is dropped (`tools/fexc/replay.py`'s
`without_pc_table`); every admission result of the corpus entries (code, sites, relocations, link points, refusals) is
too. Replay time (an **experiment**: alternating replays in one batch, median of five, including the stdin replay's I/O,
M2 Max; beside it the instructions retired, `/usr/bin/time -l`, median of three):

| | build ns/request | change | instructions | startup32 ns/request | change | instructions |
|---|---|---|---|---|---|---|
| `main` 4fc4cd68 | 9,473 | | | 9,434 | | |
| A0 | 9,381 | -1.0% | -0.8% | 9,274 | -1.7% | -1.0% |
| A1 sizing prototype (below) | 9,297 | -1.9% | -1.6% | 9,183 | -2.7% | -1.6% |

Batches of three on a busier machine spread by 3% (A0 between +0.5% and -3.1%).

**A1 (compact access records) does not clear its bar.** The design asks for 3% of fexc time beyond A0 on both streams.
A prototype that bounds it from above (not admissible, not wired): every 64-bit unit qualifies, no completion record is
computed (`FexcMmioRecord` and the join skipped), and every in-body general-register access row (76% of rows on build,
58% on startup32) is written as a 4-byte record instead of 40 bytes; the code identical on every reply. It saves 0.9 and
1.0% of replay time beyond A0 (0.8 and 0.6% of instructions): the recorder and the joins, which A1 keeps, are where the
rows' cost is.

## Left as it is

- Discarded attempts still pay for decoding and IR building. Avoiding that means deciding the cut from the decoded
  instructions.
- FEX's code buffer, decoder buffers, dispatcher jump-block map and backend label maps still allocate per compile
  (flag elimination's CFG and the debug data no longer do).
- What remains is mostly FEX's own decoder, IR builder, passes, register allocator and code generator.
- Compile-ahead (compiling a block's exits before they run) was prototyped on November 4 and not shipped (no gain: the
  extra compiles slowed the vCPUs' own). On this Paper start 79% of fresh compiles were a known exit of an earlier block,
  but the median lead was 13 µs, under one compile; 35% had 20 µs or more. Its ceiling here is under a second.
