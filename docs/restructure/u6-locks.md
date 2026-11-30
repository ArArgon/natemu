# U6: `guest-locks` at 4 vCPUs

Step U6 of [kde-desktop-plan.md](kde-desktop-plan.md), branch `u6-locks`. The question: why the prototype is slower than
`main` on bench `guest-locks` at 4 vCPUs (+16% on the Mac mini M4, plan U6 A/B 3), and what removes it.

Every number here is an experiment on the rented M4 (Apple M4, 4 performance cores), both sides on that machine: `main`
`29426291` and the prototype `b31a3494`, each with the new bench case `guest-locks-sample-4` added. Each number names its
case and run. The Mac mini's A/B decides; these size the change.

## 1. What the benchmark is

`locks` (tools/bench/image/src/locks.c, a static binary): 4 threads, 50M rounds each of `pthread_mutex_lock`,
`locked++`, `pthread_mutex_unlock`, an atomic add, and `sched_yield` every 64th round. Two passes a run. One round crosses
pages four times: a direct call into `pthread_mutex_lock` (page 0x412), its return to `worker` (page 0x401), a direct
call into `pthread_mutex_unlock` (page 0x413), its return. On the prototype the two calls are guarded links (`b stub`)
and the two returns go through the dispatcher slot to an L1 entry that enters the target's guard stub. On `main` in a
low-CR3 period (A1, `e5b3cf39`) the calls are plain `b` and the L1 entries enter the body.

## 2. Findings

1. **The gap is what A1 gave `main`.** Bench `guest-locks`, 4 vCPUs, two runs each (pass 1 / pass 2, and SYSCALLs run by
   the resident per run):

   | Build | Runs | Passes (s) | SYSCALLs |
   |---|---|---|---|
   | `main` | `20261130-074443-cf4e`, `-8147` | 5.55 / 5.46, 5.29 / 5.44 | 48.9M, 47.3M |
   | `main`, `NATEMU_LOW_CR3=off` (other options) | `-d628`, `-0ad6` | 7.25 / 7.01, 6.89 / 6.90 | 64.9M, 62.3M |
   | prototype | `-4b2f`, `-d593` | 7.06 / 6.96, 6.66 / 7.30 | 58.1M, 60.4M |

   `main` without its low-CR3 plain links and direct L1 entries runs at the prototype's time (+29% on this machine).
2. **With no contention the round costs 8% more.** Bench `guest-locks` at 1 vCPU (one thread, 200M rounds a pass, no
   futex call), one run each: `main` 3.33 / 3.25 s (run `20261130-073829-67d2`), prototype 3.60 / 3.50 s (`-fd21`):
   1.3 ns a round.
3. **The 8% is the guard stubs.** Bench `guest-locks-sample-4` (the EL0 sampler, 250 us; runs `20261130-073829-092d`
   and `-1756`): samples in a guard stub are 1,504 user and 750 kernel of 36,394 placed block samples on the prototype
   (6.2%), against 64 and 0 on `main`. On the round's own blocks they are 1,423 of about 17,200 (8.3%), on exactly its
   four entries: `pthread_mutex_lock` 429, the return to `worker+0x35` 266, `pthread_mutex_unlock` 435, the return to
   `worker+0x45` 293.
4. **The critical section is not longer in proportion.** Between the lock's `cmpxchg` and the unlock's `xchg` are the
   first return and the second call; outside it the second return and the first call: two stubs each. The share of the
   round's samples inside is about 46% on `main` and 48% on the prototype. The earlier hypothesis (the lock is held
   longer) is not what happens: the whole round is slower.
5. **Contention multiplies the round's cost.** The 200M rounds are about 13% of the 4-vCPU time; the rest is futex calls
   (about 0.12 a round on `main`), their resident trips and the kernel's paths. A thread makes rounds while the others
   are in the kernel, so a slower round means more futex calls for the same rounds: +8% a round became +23 to +32%
   system calls and +29% time in finding 1.
6. **The stubs are not the whole gap.** With (a) of section 3 built and every user guarded link written as a plain
   branch (an unsound build, `32914cf4`, a bound only; runs `20261130-080016-1581`, `-3270`, 1 vCPU `-5e3c`): 1 vCPU
   3.22 / 3.23 s, level with `main`; 4 vCPUs 6.26 / 6.19 and 6.46 / 6.30 s, still about 16% above `main`, with 53.3M
   and 54.2M system calls (+11%). What is left is per system call, not per round. In the sampled pair the resident's
   buckets are 487 ns a trip against 452 (the `perf` build; `lookup` 1.62 against 1.10 vCPU-s a pass), and the
   prototype's runs make more thread switches and idle entries than `main`'s (WRGSBASE 333k to 529k against 304k to
   337k a run, STI 93k to 153k against 67k to 69k). Not explained here.

## 3. Design

- **(a) L1 entries that enter the body in a low-CR3 period. Built.** A vCPU whose CR3 loads are rare (`LowCr3`, `main`'s
  rule: after 8 loads, at most 3 in 200 ms to begin a period, 10 to end it) fills its L1 with the body entry of an
  absolute user guarded block. A period's start clears that vCPU's user tables, since a hot entry is never filled
  again otherwise. The rule is asked at every fill, every CR3 load and every external interrupt's delivery.
  `NATEMU_LOW_CR3=off` keeps the stubs; `=always` is for K1. Counters `low_cr3_entries`, `l1_direct_fills`. MODE 51.
  - **Why it is sound in a shared store.** The entry is one word of the vCPU's own dispatcher table: no shared code or
    record changes (R3), so U0's objection to plain links (one vCPU's mapping asserted in code every vCPU runs) does
    not apply. It is filled where a stub entry is, from the same `admit` (R4, R7) and the same walk, and it is listed
    exactly as an unguarded user block's entry already is: on its frame's chain, so a kill drains it (R4), and on the
    linear chains, so a CR3 load, INVLPG or #PF of its page, and a flush of global translations empty it (SDM Vol.3
    4.10.4.1). The body it enters is the one the stub would enter. A slot that held the block's stub entry gets its
    own linear items (its `L1_LISTED` bit may be an earlier occupant's).
  - **What it costs.** Such an entry does not outlive a CR3 load, which is why the rule asks for few of them.
  - **Position-independent translations** keep their stub entries (the stub takes the page from x0).
- **(b) A check that falls into the body, for direct links. Designed, not built.** A guarded link costs two taken
  branches (`b stub`, then the stub's `b entry`) and nine words between. The form that would cost one: the check's six
  words (`nop` for forwarding, `add`, `ldr` the slot, `ldr` the wanted entry from a literal, `eor`, `cbnz miss`) placed
  right before the block's entry, in its hot copy when it is split (most hot blocks are), the miss path and the
  literal staying in the lead. The check is the same one, so guard A's argument is unchanged. It changes the hot
  copy's layout (`hot_body_for`, `split_point`, `in_hot`), what a guard entry's address is (links, forwarding, the
  host's audit, the stop tests, the symbolizer), and both stub kinds.
  - **Its bound is small.** Finding 6's unsound build is (b)'s limit: at 1 vCPU 3.22 / 3.23 s against 3.47 / 3.39 s
    with (a) alone (5.8%); at 4 vCPUs 6.31 s against 6.58 s (mean of four passes each, inside the prototype's spread).
    A check that still runs six words gets a part of that. The kernel's global stubs (5.6% of kernel block samples)
    would gain the same way.
- **Not chosen.** Per-vCPU link pads (hypothesis D): `b pad; b body` is two taken branches, what the stub costs now,
  plus a per-vCPU executable page per region and its rewrites at every TLB event. Plain links inside one 2 MiB leaf:
  U0's objection stands.

## 4. What (a) gives

Bench `guest-locks`, prototype with (a) at `ebe14080` (before the rebase onto `8c2ae5c4`), one run at 1 vCPU and two at 4:

| | `main` | prototype | with (a) |
|---|---|---|---|
| 1 vCPU, passes (s) | 3.33 / 3.25 | 3.60 / 3.50 | 3.47 / 3.39 (run `20261130-075811-3f9c`) |
| 4 vCPUs, passes (s) | 5.29 to 5.55 | 6.66 to 7.30 | 6.73 / 6.77, 6.42 / 6.40 (`-816b`, `-5296`) |

At 1 vCPU (a) takes back 0.12 of the 0.26 s; at 4 vCPUs about 0.4 of the 1.56 s, inside the prototype's spread there.
The runs made 8,358 and 9,221 direct fills in 12 and 10 periods.

After the rebase onto `8c2ae5c4` (the position-independent guard), `fe773977` against `8c2ae5c4`, same machine and
case: 1 vCPU 3.59 / 3.59 s (run `20261130-081328-ab72`) to 3.43 / 3.36 s (`20261130-081316-a5ef`); 4 vCPUs
6.71 / 7.65 and 6.76 / 6.36 s (`20261130-081327-eb49`, `20261130-081328-3f09`) to 6.50 / 6.17 and 6.24 / 6.19 s
(`20261130-081316-f34d`, `-46c8`).

## 5. The system-call trip

What finding 6 left: the resident's time a trip. Read from the code first (the prototype's `sys_fast` against
`main`'s), then counted.

- **The decode cache's slots collided.** `Control::sys_current` (U6: the system-call decodes a vCPU validated, used
  with no lookup and no `admit`) had 8 slots, the slot from the RIP's bits 0-2 and 12-14. glibc's two futex system
  calls, `__lll_lock_wait`'s at 0x4106a9 and `__lll_lock_wake`'s at 0x410711, share a slot, and a contended round
  makes one after the other. Bench `guest-locks`, 4 vCPUs, counter `sys_current_misses`: 31.1M and 35.4M of about 105M
  and 116M trips (runs `20261130-084552-7de4`, `-b8d4`, at `e6f672ac`); with 32 slots from bits 0-4, 4-8 and 12-16
  (`dba8f9ae`) 3.69M and 3.72M (`-398f`, `-fa9f`). A miss pays a page-record peek, a shared-table lookup and `admit`.
- **The misses left are not system calls:** the other system instructions that enter through `sys_fast` and are not
  kept for their kind (0.80M at 1 vCPU before and after). Not changed.
- **Thread switches** (WRGSBASE a run) were already at `main`'s count with (a): 325k to 342k against 304k to 337k.
  Halts and the time from a post to the wake are the same on both sides in the sampled pair (about 2,500 halts a
  vCPU, about 4 us). So the extra switches of finding 6 were the guest reacting to timing, not a later wake-up.
- **Still more work a trip than `main`, by reading, each a few loads** (not measured apart): `is_dead` of the block that
  ran (its record's state, the generations of its frames, the wrap latch); `block_at`'s read of the record limit;
  the barrier request word; two reads of the counter and two stores for `synced`; `try_enter`, which is not inlined.

- **State.** With (a) and the 32 slots the Mac mini's interleaved A/B (plan U6, A/B 7) has `guest-locks` at 4 vCPUs
  about 4% above `main` and `guest-hackbench` level with it. What is left, none of it measured apart:
  - the two guarded calls of each round, at most 5.8% of the contention-free round (section 3 (b));
  - the kernel's global guard stubs, 5.6% of kernel block samples in the sampled pair, where `main` has plain links;
  - the few loads a trip listed above;
  - the system instructions `sys_fast` looks up and declines (3.7M a run).

  Contention multiplies each of them (finding 5), and the prototype's runs spread widely at 4 vCPUs (the same build
  made 46.8M and 59.1M system calls in two runs), so each needs interleaved repeats to see.

## 6. Tests

- Unit: `low_cr3_classifier_warmup_transitions_and_overrides` (the rule, from `main`).
- K1 (`tests/system`, `run_u4.py --case l1-direct`, at 1, 2 and 4 vCPUs, block sizes default and 1): every vCPU at
  CPL 3 with its own tables calls T and W through computed calls. Each of 300 rounds it remaps T's page to the other
  of two frames and drops the old translation (INVLPG and a CR3 load in turn), and stores into W's immediate; T must
  return the new frame's value and W the round, twice each.
  - `u4-l1-direct`: `NATEMU_LOW_CR3=always`; strict on `l1_direct_fills` and on the entries each event emptied.
  - `u4-l1-direct-off`: the stubs.
  - `u4-l1-direct-rate`: the rule itself: a period begins after the warm-up and a second without a CR3 load, and
    the rounds' loads end it.
  - `u4-l1-direct-mutated`: the negative control. No vCPU drops its translation; the oracle must fail in every run
    (300 of 1,200 calls run the old frame's T).
  - A resident broken on purpose (`dce05380`, never to land: a body entry gets no linear items) fails `u4-l1-direct`
    and `-rate` in every run (150 and 10 of 1,200 calls; rented M4 run `20261130-081353-f2e9`).
- The 32 slots have no case of their own: the cache's contents are checked as before (a decode is used only under its
  four stamps), and `sys_current_misses` is in every bench record.
- At `fe773977` (rented M4): `tests/system -k "u4- or k1- or regions or shared-stop"` 1,576 passed, 2 failed
  (`k1-regions@4#2`, `k1-page-counts@4-diff`; run `20261130-081316-61a8`), the two that `8c2ae5c4` fails as well (run
  `20261130-081328-4be2`). `tests/unit -k rust` 1,208 passed (M2 Max).
