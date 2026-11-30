# U4 --tier smoke mosaic at 8b983f35 (unified-store)

Runs (one per machine, each family on one machine):
- Rented M4, `~/natemu-u4smoke`: `20261130-050644-9615` (system, faults, io, boot, programs): exit 0
- M2 Max (smoke-wt): `20261130-050139-291f` (unit, static, interp, correctness, diag, smp): exit 1
- M3, `~/Documents/natemu-u4smoke`: `20261130-050252-8580` (devices, fp): exit 0
- Rented M4 duplicate of unit+correctness (M2 queue was crowded): `20261130-064035-f93c`: same 3 unit failures, correctness pass

## Counts (units = natemu-test units)
| family | machine | result |
|---|---|---|
| system | M4 | 34 units pass (7856 items pass, 134 skipped by design) |
| faults | M4 | 11 units pass |
| io | M4 | 14 units pass |
| boot | M4 | 9 units pass |
| programs | M4 | 2 units pass (128 items) |
| devices | M3 | 6 units pass |
| fp | M3 | 13 units pass (4 excluded, nan-results) |
| unit | M2 | 18 units; 1 fails (3 failures in test_check_resident_stack.py); M4 rerun identical |
| static | M2 | 9 units; `static/stack` fails |
| interp | M2 | 2 units pass |
| correctness | M2 (+M4) | 3 units pass |
| diag | M2 | 3 units pass |
| smp | M2 | 15 units; `contain` and `kicks` fail |

Notes: M2 run total 12 failed, 12598 passed (items, incl. unit failures counted by test and by unit). M4 notes: known-bug-passed
`r1-serial-intermittent`, `pending-compiler-peer-ack`; M2: `block-abandoned-worker-retire-timeout`; harmless "remove from known-bugs.toml".
`kicks-adversarial-no-resident-stop` known-bug listed, 1 not-runnable (needs afp).

## Failures
1. smp/contain `unacked-v*` and `legit spin 10000 ms` (M2, `-291f`, runner/contain.log). First lines: `unacked-v3: FAIL vCPU 3 not named as the
   peer asked ('watchdog', 'resident pc=0x80004023cdcc shadows_asked=[] retries=1')`; `legit spin ...: FAIL stops [('watchdog', 'guest pc=...`.
   KNOWN (synced deferral defect). (v1 and v3 failed in the first attempt, v2 and v3 in the rerun: flaky by vCPU, same defect.)
2. smp/kicks (M2, `-291f`, runner/kicks.log; fails in the first run and its rerun):
   - `peer-kick rep0: FAIL vCPU 0 not stopped by the peer, or its loop not translated again: {'issued': 0, 'in_host': 0, ... 'stops': 0 ...}; vCPU 1 SGIs sent 1, requests 2`.
     LIKELY PROTOTYPE DEFECT: the peer's kick is requested and an SGI sent, but vCPU 0 records no stop at all (0 issued, 0 stops). Suggests the
     unified store's kick/stop path (peer-requested stop of a vCPU running a block it did not place, or the ring/doorbell not reaching it). The
     rep/adversarial programs in the same case pass, so only the peer-kick form is affected. Not run alone once; the first run and the rerun agree.
   - `forged stop on vCPU 0/1/2/3`: first run FAIL for 0, 1, 3 (and 2, 3 in the final report): `forged stop on vCPU 0: FAIL [('resident',
     'bad_stop status=1 detail=11'), ('resident', 'bad_stop ...'), ('cancelled', ''), ('cancelled', '')]` and for 1/3 `[('reached', '') x4]`.
     OLD-DESIGN TEST EXPECTATION: ladder-u1.md already says tampering one vCPU's block-entry word now halts the other vCPUs with `bad_stop`
     too, because code is shared; the test expects only vCPU V to halt. (The `reached` x4 form, no vCPU halting on vCPU 1/3, differs from that
     description and could be a second cause: forged word not read by anyone. Worth a look when the expectation is updated.)
3. static/stack (M2, `-291f`, runner/stack.log) and unit python `tests/static/test_check_resident_stack.py` (`test_the_built_runtime_passes`,
   `test_the_samplers_resume_time_store_only_in_a_profile_build_and_only_to_resume_time`; M2 `-291f`, M4 `-f93c`, same on both):
   first error line `FAIL resume_exception restore sequence differs: #7: ``ldr x9, LIT``, want ``mov x16, x0```.
   OLD-DESIGN CHECKER EXPECTATION (static check of the built runtime): the resume_exception restore sequence in the resident changed with the
   store work (a literal load where the checker wants `mov x16, x0`). Either the checker's sequence needs updating or the new code has
   a different, still-correct restore; needs a look at the `resume_exception` asm before deciding. Not environmental (fails on both M2 and M4).

No timeouts or missing tools; no environmental failures. Nothing was fixed or committed. No natemu processes of these runs remain.

Setup notes: smoke-wt's `third_party/FEX` was an empty directory; I cloned it (from another local worktree) at the pin 22cd3b5c into it (untracked
by this checkout's git status, no commit). The M3 and rented M4 checkouts have their own FEX clone at the pin.
