# U1 tests half: what left `tests/`, and what will fail until later

Branch `u1-tests` (from `unified-store` at `4f89ed74`). The plan is `kde-desktop-plan.md`, M4, step U1. Nothing here was run: the tree does not boot a guest until U4, and no VM was started. The code half (`crates/`) is `u1-code`.

## Removed

| Case or file | Why |
|---|---|
| `tests/system/run_relink_mutations.py`, `test_run_relink_mutations.py`, family case `relink-mutations` | Mutation set of P1's private link records, relink and unlink (U3 writes the successor for the generation guard). |
| family case `k1-full-links` and the K1 program `link-full` (`--full-links`, `set_link_cap`, `NATEMU_LINK_CAP` handling) | Overflowed the private link-record area (`LINKS_VA`) at a test and the production capacity. |
| family case `link-check-rollover` (`run_k1.py --link-check-rollover`, `link_check_runtime`) | `PAGE_GENS` rollover seen through private LOCAL/CHECKED link records and the `link-check` resident, run under `NATEMU_STORE_OFF`. U2's near-wrap case replaces it. |
| family case `regions-low-cr3` and the K1 program `regions-low-cr3` | Ran only under `NATEMU_STORE_OFF=1` (plain relink in region 3 of a private row). |
| family case `shared-owner-only`, `run_s4a.py` `owner-only` (sub-cases `owner-only-n2..n4`, `owner-only-unshareable`) | Owner-only mode: `only_owner`, `peer_blocks_skipped`, the owner-only fixtures. |
| family case `zero-store-dma`, `run_s4a.py` `zero-store-dma` (`default`, `checked` forms) | Store-off guest write and DMA invalidation/unlink with `store_regions == 0`; U2's `xsmc-storm` covers writes and DMA. |
| `run_s4a.py` `block-at-oracle` run `stop-zero-store-oracle` | Store-off K1 stops (`--store-off`). The store runs of the same case stay. |
| K1 relink programs `cr3-relink`, `relink-smc`, `relink-dead-source`, `relink-stale`, `relink-held`, `relink-global`, `relink-many`, `relink-reclaim`, `relink-invlpg`, `relink-global-many`, `relink-rot0..3`, with `RELINK_COUNTS`/`relink_counts`, `RELINK_LEAST`, `RELINK_VALUES` | P1's relink on revalidation (suspended and relinked records). |
| K1 `kill-out` check `k1.scanned == 0` (`NO_SWEEP`) | The private kill path's "no pass over the link records". The program stays for its values. |
| K1 `guard-cr3` zero-store runs (`-zstore`, `-zchecked-on/off`) and the `NATEMU_LINK_FORM=plain` rejection matrix | Store-off runs; the plain form was retired in S3. |
| K1 `low-cr3` zero-store sub-runs (`-zstore`, `-zstore-noguards`, `-zstore-lowcr3off`) | Store-off. |
| `run_x3.py` `zero-store-off`, `zero-store-budget` controls | `NATEMU_STORE_OFF` and the budget fallback (D9's old form). |
| `run_m3.py` `page-blocks-reuse` (Finding 6) | `PAGE_BLOCKS` heads across `cache::reset()`: the private kill path. |
| `run_fastmiss_mutations.py` `do-*` mutations (6) and the `link-check` build for them | Mutations of the outbound link slots (the private kill path). The `fm-*` and `pr-*` mutations stay. |
| `run_slice3_vm.py` tamper kind `record`, `run_slice2_probes.py` tamper `record` / `tamper-after-record` | Tamper of a private link record. `word` stays. |
| `run_slice3_vm.py` and `run_slice2_probes.py`: the `NATEMU_STORE_OFF=1` environment on `neg-race`, `neg-private`, `word` tamper and the code-cache fill runs | Store-off forced the private path. |

## Rewritten (case kept, old-design assertions dropped)

| Case | What changed |
|---|---|
| K1 guard programs (`guard-local`, `guard-cr3`, `guard-invlpg`, `guard-flags`, `guard-hits`, `guard-kill`), `low-cr3`, `link-two-forms`, `alias-remap`, `regions`, `regions-guard`, the `pic-*` counters | The D12 branch (`links == 0`, no checked or local links) and every store-off branch are gone; the other branch (links made: `links_checked_cross`, local edges) is the only one left. `relink_upgraded` clauses dropped. |
| `run_pic.py` (`user`, totals) | The D12 expectations (no local, checked or absolute-into-shared links) are gone; links are required. |
| `run_s4a.py` `away-link-check` | Runs on the plain `io-test-hooks` resident, not a `link-check` build. |
| `run_k1.py` `kill-out` | Docs and comments no longer mention the private kill path. |
| `run_stop.py`, `run_s4.py`, `run_diag.py` | Comments and the `NATEMU_STORE_OFF` scrub entry only. |
| `run_k1.py` options | `--store-off`, `--full-links`, `--link-check-rollover` removed; the `NATEMU_STORE_OFF` environment is no longer read, set or scrubbed. |

## Kept, expected to fail until a later step

Every case that starts a guest fails until U4 (the tree does not boot before it). These also assert details of a design step that has not landed:

- **until U3** (links in shared code, guard A): K1 `guard-*`, `low-cr3`, `link-two-forms`, `alias-remap`, `regions`, `regions-guard` (checked-link counters, local edges, `r3_linker_traps`), `pic-*` and `indirect-sites` link counters, `run_pic.py` `user` and its link totals, `guard-stub-records` (stub words), `run_slice3_vm.py` `neg-race`/`neg-private` (needs links made) and the `word` tamper.
- **until U2** (every vCPU runs every block): `flush-store` cases that count foreign entries or fallbacks, `shared-flush-peers`/`run_x3.py` barrier cases, `run_m3.py` S3b cases.
- **until U4** (boot): `run_slice2_probes.py` code-cache fill runs (`code_max` and `k1.used[0]` assume the private code area's size and `full` flags; the store's size and its capacity flush decide them now).

## Not touched, and why

- `tests/bench/run_desktop.py` (`SNAP_COUNTERS` with `suspended`, `relinked`; `SWITCH_BUCKETS` with `relink`), `tests/bench/test_run_desktop.py`, `tests/bench/coldtrip_report.py` and `tests/io/io5_compiles.py` (the `relink` perf bucket name): they parse the host's report positionally, so they change in step with the code half's report fields.
- `testkit/tests/test_layout.py` (lines 40-41) runs `tests/system/run_relink_mutations.py --list`; it fails until the framework drops that check (`testkit/` is not edited here).
