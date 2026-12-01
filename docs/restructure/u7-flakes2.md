# U7: three load flakes of the system family

Part of [kde-desktop-plan.md](kde-desktop-plan.md) U7, branch `u7-flakes2`: the load flakes the gate at `d56894a0` left
(`shared-stop-d5`, `shared-flush-store`, `k1-place-global@3`). All three are tests that needed a timing they do not get on
a loaded Mac; none is a natemu defect. Each fix keeps what the case checks. Run ids are this branch's; M2 is the M2 Max,
M4 the rented M4. "Loaded" means beside a `tests/smp` run (load 10-35).

## `k1-place-global@3` (max-block 1): one revalidation more

- **Failure.** `cpu1 place-global revalidated = 2, want 1`. That vCPU had one more L2 lookup and page hit than its
  peers, the same link trips, and a peer had `synced_kicks` 1.
- **Cause.** When a peer wants a direct link and this vCPU has stayed in generated code too long (a loaded Mac takes its
  thread off the core there), the peer kicks it (`cache::nudge_behind`). This vCPU stops at its next block boundary and
  the resident looks up the next block in the store, which counts as one more revalidation. The program sends no
  interrupts, so its doorbell stops (`kicks.stops`) are exactly these kicks. Evidence (M2, loaded, `-154637-640b`, 30
  runs at 3 vCPUs): 27 runs had no kicks and every vCPU made exactly 1. In the other 3, the vCPU that made 2 had 1 kick
  stop, a peer had `synced_kicks` 1, and every vCPU with no kick stop made exactly 1.
- **Fix** (`tests/system/run_k1.py`). A vCPU with no kick stops must still make exactly 1. One with kick stops may make at
  most one more per stop. The 1-vCPU case has no peers and always gets the exact check. Mutation (want 2): fails on
  every vCPU (M4 `-160116-cd34`).
- **Why the check still means something.** If `g1`'s block were refilled after the CR3 switch, every vCPU would make 2,
  kicked or not. Kicks are rare: in 27 of the 30 loaded runs no vCPU had one, and in the other 3 only one of the three
  vCPUs did. So the vCPUs without kicks, and the 1-vCPU case, still fail. Negative control: the page's PTE without G, so
  the block is not global and is refilled at the reload. Every vCPU fails with `revalidated = 2, want 1`, alongside
  `r9 = 0x2` (M4 `-162233-7825`).

## `shared-stop-d5`: two sub-cases that needed a race won

- **`spurious-resume` (spurious guard), `oh=0`.** CPU 0 ran a fixed 500,000 rounds waiting for an IRQ taken at `owner`.
  Under load CPU 1 was descheduled for most of them: it made 14,669 ICR writes, 224 of them doorbells, and none landed at
  `owner`. A normal run makes about 645,000 writes, and `oh` reaches 9,369 within 20,000 rounds (M2 `-153553-5493`).
  **Fix:** CPU 1 counts its writes, and CPU 0 runs on until an IRQ was taken at `owner` or CPU 1 has made 2,000,000 writes
  (50M rounds bound a CPU 1 that never runs). The checks are unchanged. Mutation (CPU 1 sends no IPI): fails `oh=0` after
  2,090,138 writes (M2 `-160046-6cb8`).
- **`step-dispatch-merge`, `merged 0`.** A merge needs CPU 1's second IPI to arrive while CPU 0 is still serving the first
  (3 to 4 us). At normal load 33 to 42 merges a run; in the gate run (`unified-wt` `-145708-48ae`) a send took 4.4 us
  against 1.5 and the run made none. **Fix:** the program runs again, up to 4 times, until one run has taken all three
  kinds of stop. Every run must still end exactly and account for every IRQ (`stops + merged == irqs`). Mutation (want a
  million merges): fails after 4 runs (M2 `-160046-6cb8`).

## `shared-flush-store` (`store-gen-rolled-dma`): a second flush took CPU 0's code mark

- **Failure.** `VM ended while waiting for S3b condition`, CPU 0 at `0x100052` (waiting for `go0 == 2`), and the 10 s
  watchdog stopped a spinning vCPU. Barrier `(3, 3, [3, 1])`: three epochs, and CPU 1 never a peer. It fails at any load:
  1 in 12 at low load on the M2 (`-153553-5493`), 2 in 40 on the M4 (`-155432-7b76`), the same signature each time.
- **Cause.** The generation roll posts `FLUSH` to every vCPU's record word (`store_bump_gen`) and also sets the latch. A
  vCPU that is away at that moment (CPU 1, still in the host for its first compile) catches up with the latch's barrier
  when it comes back but keeps its `FLUSH`, and asks for a second barrier at its next drain. When that second barrier came
  after CPU 0's call of the rolled page, it cleared CPU 0's code mark (`cache::reset`). The driver waits for that mark
  before its DMA write, so it waited until the watchdog fired.
- **Fix** (`tests/system/run_s4a.py`). After its write, CPU 0 waits for two of CPU 1's rounds, each a resident trip
  (CPUID, which drains CPU 1's record word), and makes one trip itself. Every flush the roll asks for is then over before
  CPU 0 calls the page again. r12, r13, r14 and the flush-request check are unchanged. 40 of 40 passed on the M4
  (`-155814-6542`) and on the loaded M2 (`-154637-640b`). Mutation (generation preset far from the wrap): fails with
  `barrier_requests [0, 0]` (M4 `-160011-922b`).
- **Finding, not fixed.** A roll costs two VM-wide flushes, not one. With the fix, 39 of 40 runs on the M4 show 3 epochs
  (one request by each vCPU). It is invisible to the guest and rare: one roll per 65,536 kills of a page. It is a
  candidate for clearing the posted `FLUSH` bits when the latch's barrier resets the store.

## Loaded runs at `ac6bba2e`

| case | runs | result |
|---|---|---|
| `shared-stop-d5` | M2 `-160307-d2fb` (load 41), `-162206-77e4` (11-15), `-163130-0ea5` (5-10), beside other agents' runs | all sub-cases pass, the merge sub-case on its first run |
| `k1-c3@3` | M2 `-160307-d2fb`; M4 `-160330-61fc`, `-160330-f682` (two copies at once), `-161441-5a23` (beside the other k1 shards) | pass |
| `shared-flush-store` `store-gen-rolled-dma` | the same M2 and M4 runs | passes every time, `barrier_requests [1, 1]` |

`shared-flush-store` as a whole failed in `-d2fb`, `-61fc` and `-f682` on another sub-case, `code-exhaust-n4` (below).

## Also seen, not fixed here

`shared-flush-store` `code-exhaust-n4`: `driver exit timeout: killed after 240 s` in the three most loaded runs above.
Its program is slow even at low load: about 140 s on the M2 in `-152309-240f` (from its folders' times). It is a 4-vCPU
VM in a case that claims one core (`needs = { perf = true }`), so two copies on the M4's 4 performance cores
oversubscribe it. It needs its own look: is the program slow, or is the store's reclamation slow with 4 vCPUs?



`k1-l1-pic@3`: `misses over 50 more rounds (want 0: the pair fits) = [0, 1, 0]`, under load (M2 `-153953-077c`). This is
probably the same kind of timing (a vCPU one miss off at one of the two round counts); the counts do not say whether it
was kicked.
