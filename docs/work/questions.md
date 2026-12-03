# Open questions

Questions that are still worth answering, carried over from the research phase's question backlog
(`docs/research/question-backlog.md`, retired; identifiers kept). Each would be answered by a framework case, not a
study. Dropped as settled by the build, the test framework and AGENTS.md's benchmark rules: Q-04-01, Q-04-02, Q-05-01
to Q-05-07, Q-05-09, Q-06-01, Q-06-05, Q-06-06.

## Performance

- `Q-04-03`: What do shadow fills and flushes cost at 1/2/4/8 vCPUs under a real guest kernel's page-table traffic?
- `Q-04-04`: How often do hardware address-space tags recycle under a busy guest, and what does each recycle cost?
- `Q-04-05`: If a host generation lacks hardware accessed/dirty management, what does emulating the bits by fault cost?
- `Q-04-06`: What is the overhead of interrupt injection by per-block polling versus a forced boundary, and the
  resulting latency bound?
- `Q-04-07`: What are the translation-request round trip and throughput during boot, and do they force an in-VM
  cold-code tier?
- `Q-04-08`: What are the device exit rate and cost under the scoped workloads?
- `Q-04-09`: What idle-wait, host-exit and wake costs follow from the selected wait mechanism on each applicable host?
- `Q-04-10`: What does JIT warm-up (code-cache growth and call-site patching under a JVM or Node workload) cost?

## Measurement

- `Q-05-08`: Which host CPU-time, RSS, energy, thermal, and placement instruments are valid across the required macOS
  matrix?

## Users and cost

- `Q-06-02`: Which users have recurring Apple-Silicon workflows that require a full x86-64 Linux VM?
- `Q-06-03`: What lifecycle effort covers delivery, correctness validation, platform coverage, release engineering,
  support, maintenance, CI, test hardware, and distribution?
- `Q-06-04`: Which adjacent alternatives (other ways to do the same user job) are the economic comparators?

## Carried from retired pages

- Installer boot at 4 vCPUs shows a small unexplained cost after the 64-vCPU/34 GiB capacity change (paired median +0.06 s on a ~4.5 s boot, M-series, November 7); profile it (from `docs/restructure/capacity.md`, retired).
