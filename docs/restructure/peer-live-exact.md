# Exact peer-live classification: the unified code store's ceiling on the cold desktop rows

L5's D1 diagnostic ([frame-keyed plan](frame-keyed-plan.md), "L5 Scorecard, cold-row breakdown, and next-investment
ranges", table 2) could not tell `peer_unknown` apart: its presence table (65,536 sets x 4 ways) evicted live entries
1.1-3.1 times per shared entry, and every eviction left its set's requests unclassifiable, so `peer_unknown` was
88-93% of the cold rows' `pool+host` time. This page repeats that measurement with an exact table.

**What ran.** Branch `peerlive-exact` at `aa886f4d`: `main` at `29426291` plus `m1-l5-diag`'s two diagnostic commits
(`58863357`, `fd8d2329`, rebased) with the presence table made exact: 65,536 sets x 64 ways (256 MiB, mapped at
`PRIVATE + 0x4e00_0000`), so no set overflows with live entries. The build also counts the highest number of live ways a
set held at an insertion (`max_set_live`) and the first reason of each `peer_unknown` request. It is a diagnostic build:
only the `perf` resident carries the table, and its lookups make the run slower than an ordinary `perf` run, so the
rows' wall times here are not timings. Case `desktop-kde-browser-profile` (framework case, `debug` tier, 4 vCPUs, one
boot), on the Mac mini M4 (the machine L5's `a60b` ran on), run `20261130-015636-0721`, November 30, 2026: passed,
`problems=[]`, `capped=False`, `contended=[]`, `ui_effects_verified=True`. One run; the numbers are counts and
diagnostic seconds of that run.

**Coverage was exact.** `evictions = 0` and `untracked = 0` in every window; the fullest set held 40 live entries of its
64 ways (`max_set_live`). No request was classed unknown for lost coverage or for differing compiler features. What
remains unknown is a request whose matching peer entry could not be checked at that moment (a code-page write being
posted or the peer draining invalidations, about 75% of the unknown requests) or a crossing entry whose second page the
request had not resolved yet (about 25%); entries blocked by a fence, an x87 guess, STI or a denormal first instruction
are a few dozen.

## Per cold row

`pool+host` is the post-miss request time with a `POOL` or `HOST` outcome (vCPU-s summed over vCPUs, diagnostic overhead
deducted), as in L5. Confirmed peer = `peer_abs + peer_pic`: another vCPU held the block live and D1's execute rule would
let this request enter it. `peer_sys` had no `pool+host` requests.

| Cold row | `pool+host` req (s) | `peer_abs` req (s) | `peer_pic` req (s) | Confirmed peer req (s) | Share req / s | `not_peer` req (s) | `peer_unknown` req (s), share of s |
|---|---:|---:|---:|---:|---:|---:|---:|
| `session:shell` | 2,206,767 (16.544) | 684,181 (2.266) | 244,052 (0.925) | 928,233 (3.191) | 42.1% / 19.3% | 1,240,136 (13.190) | 38,398 (0.163), 1.0% |
| `session:idle-ready` | 2,501,151 (18.009) | 812,933 (2.693) | 270,786 (1.028) | 1,083,719 (3.721) | 43.3% / 20.7% | 1,375,840 (14.105) | 41,592 (0.184), 1.0% |
| `app-chromium-1:start` | 1,231,085 (12.602) | 485,792 (1.924) | 72,968 (0.322) | 558,760 (2.247) | 45.4% / 17.8% | 658,339 (10.282) | 13,986 (0.073), 0.6% |
| `app-firefox-1:start` | 1,199,111 (9.313) | 532,569 (1.692) | 42,346 (0.163) | 574,915 (1.855) | 47.9% / 19.9% | 613,006 (7.409) | 11,190 (0.049), 0.5% |

Against L5's `a60b` (same case and machine, 4-way table): the confirmed share of `pool+host` time rises from 7-12% to
18-21%, and `peer_unknown` falls from 88-93% to 0.5-1.0%: most of the old unknown time was `not_peer`, now 78-82% of
each row's time. Of the confirmed-peer time, 43-62% is pool copies of a peer's block and the rest host compiles of a
block a peer held live; the bulk of the host compile time (`not_peer` host: 12.1 of 16.5 s on `session:shell`, 10.0 of
12.6 s on `app-chromium-1:start`) is for blocks no peer held.

## What a store could remove

L5.5's allocation scenario, recomputed from this run's own stretches: the confirmed-peer `pool+host` work `W` lies between
`W / many_conc` (all of it removed from concurrent stretches) and `serial_first(W, one_host + one_refill)` (as much as
fits removed from `stretch.one` first, the rest diluted by `many_conc`). These are scenarios, not bounds on an ordinary
build's wall time: a store hit still pays the shared lookup and entry, the diagnostic does not see the lookup before
the miss, and D3's checked-link trade-off is not subtracted, so no positive floor follows.

| Cold row | Confirmed `W` (vCPU-s) | `one_host` / `one_refill` (s) | `many_conc` | Store scenario (s) | L5 `a60b` (s) |
|---|---:|---:|---:|---:|---:|
| `session:shell` | 3.191 | 2.567 / 0.804 | 3.36 | 0.95-3.19 | 0.51-1.74 |
| `session:idle-ready` | 3.721 | 2.703 / 1.211 | 3.35 | 1.11-3.72 | 0.56-1.90 |
| `app-chromium-1:start` | 2.247 | 1.559 / 0.700 | 3.08 | 0.73-2.25 | 0.28-0.87 |
| `app-firefox-1:start` | 1.855 | 2.132 / 1.011 | 2.43 | 0.76-1.86 | 0.43-1.07 |

Counting the remaining `peer_unknown` as peer would raise each upper end by at most 0.18 s. On these rows the serial-first
end equals `W` (each `W` fits within `one_host + one_refill`), so the ceiling is the whole confirmed-peer work.
