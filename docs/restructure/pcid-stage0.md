# PCID stage 0: the pcid-study resident on Speedometer

Status: December 1, 2026, experiment (not a gate case). Stage 0 of [pcid-design.md](pcid-design.md) (branch `pcid-design-2`).
Case `speedometer-pcid-study` (tier `debug`, `tests/bench/family.toml`): `speedometer-profile` with the resident built with
feature `pcid-study` (`artifacts.pcid_runtime`, placeholder `{runtime_pcid}`), one boot, 4 vCPUs. Run 20261201-004046-8844
on the rented Mac M4 (108 s of measurement), natemu `3542a144` (main `4fc4cd68` plus the case). A measurement build: its
buckets are perturbed and decide nothing; the counters are `k1.pcid_study` summed over the vCPUs in the timing log
(`perf_summary`'s `pcid_study`; ticks are the 24 MHz counter, checked against the `tlb` bucket: 8.51M flush ticks = 0.355 s,
bucket 0.407 s). One run, no noise estimate; counts are exact for that boot, times are an upper bound (the study's own
caveats: no pool limit, no `tlb_gen` flushes).

## Result

CR3 loads 76,502 (`k1.cr3_loads`; loads of the study's three kinds sum to it).

| What | Count | vCPU-s (entry) | vCPU-s (lookup + revalidate + shadow alone) | us each (entry / alone) |
|---|---|---|---|---|
| Data refills (shadow miss or revalidation of a page the space held before the load), entries holding one | 6,438,471 (shadow misses 6,435,595 + 2,890 kept-global) | **11.94** | 9.25 | 1.85 / 1.44 |
| Data first uses | 5,785,993 | 8.69 | 6.43 | 1.50 / 1.11 |
| Code refills (block revalidations) | 1,334,905 | 0.72 | 0.22 | 0.54 / 0.17 |
| Code first uses | 56,751,044 | 41.75 | 7.65 | 0.74 / 0.13 |

Per load: 84.1 data refills a load over all loads, 97.8 over the loads to a space still held (all refills follow those, the
model clears the set of a new or same-value load). Refills are 53% of the data fills after loads (6.44M of 12.2M).
Most-regions peak 1,811 of the 3,072 limit; no set found full (`FULL` 0).

Split by load form: the resident counts the refills by what the entry was, not by the load's form. Because a load to a new
space or of the current value clears the set, every refill follows a load to a held space except 2,890 kept-global ones, so
the whole refill time belongs to that form. The flush cost itself by form (`TLB_TICKS`): held space 0.275 s, new space
0.014 s, same value 0.065 s.

## Returns to a recently used address space (the h bound)

Loads by form: to a space among the six modelled (by CR3 value, round-robin replacement as Linux's 6 dynamic ASIDs) 65,776
(**86.0%**), to a new space 2,637 (3.4%), of the current value 8,089 (10.6%; Linux flushes there). So Linux's NOFLUSH share
h is at most 0.86 on this boot (and 771 lazily held spaces left for a kernel-only root were cleared). It counts a return by
CR3 value only: a flush of a space by `tlb_gen` (another CPU's change) would make some of these flushing loads, which the
study cannot see. The stage 1 per-form counters will measure the real share.

## Stop rule

Data refills are 11.94 vCPU-s (9.25 alone) against the 4 vCPU-s threshold: **continue, do not stop PCID**. The design's
no-flush gate (4 vCPU-s of installs after no-flush loads) would be met at h = 0.34 of the entry time (0.43 of the time
alone). The number is an upper bound: the reduction PCID gives is h times it, and `shadow` + `abort` on this run are 22.1
vCPU-s.
