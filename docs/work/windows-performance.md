# Windows performance on natemu

**December 2026 · Checkout `bdcba347` · M2 Max · Windows 10 IoT Enterprise LTSC**

**The desktop has two distinct problems.** An 8 ms Windows timer request cut the median
[frame gap](#frame-pacing-and-display-work) during a drag from 30 to 16 ms. Reducing
[shadow resets](#desktop-cpu-cost) roughly halved shadow work in lighter trials but left
frame gaps near 30 ms.

The first [32-bit PowerShell command](#application-startup) took 11.57 s versus 5.55 s
on x64. Warm pipeline times were similar. Floating-point mode changes slowed
[Cinebench preparation](#cinebench-202616). **The reported multicore render deficit remains
unexplained.** See [measurement notes](#measurement-notes) for scope and limitations.

## Frame pacing and display work

Windows selected a simulated 64 Hz refresh when the driver left it unspecified. Even
without a viewer, updates arrived roughly one or two 15.625 ms ticks apart.

A background process requested finer timer resolution through WinMM. The control client
dragged Notepad for 12 seconds at 60 positions/s on the release build. Selected trials
in order show how often the guest published a new framebuffer.

| Timer request | Updates/s | Median gap | 95th percentile | Host process CPU time |
|---|---:|---:|---:|---:|
| Default | 42.05 | 29.99 ms | 32.54 ms | 29.11 s |
| 1 ms | 58.88 | 16.21 ms | 30.41 ms | 28.57 s |
| Default restored | 40.27 | 30.30 ms | 32.03 ms | 30.15 s |
| 8 ms | 60.97 | 16.29 ms | 17.78 ms | 23.00 s |

**8 ms was enough in this trial**, with no observed increase in CPU time. A temporary
workaround is to call `timeBeginPeriod(8)` during interaction and `timeEndPeriod(8)` afterward.
Each requested period had one drag. Background activity varied, and
[Windows gives no cross-process guarantee](https://learn.microsoft.com/en-us/windows/win32/api/timeapi/nf-timeapi-timebeginperiod).
Power use and input-to-display latency remain unmeasured.

**Pointer motion.** The Windows driver defaults to a software cursor.
[`HWCursor = 1`](../guide/configuration.md#a-display) enables a separate cursor image.
Once Windows supplies it, the [viewer](../../crates/viewer/src/app.rs#L805) uses the native
Mac pointer in absolute mode, so it can move between guest frames. Captured mode draws the
pointer into the picture. Window movement and shape changes still depend on Windows.
These runs received no hardware cursor image, so the latency benefit remains untested.

[virtio-gpu](../../crates/host/src/display/virtio_gpu.rs) copies the damaged rectangle on
flush, with a full refresh possible after a scanout change. Median fresh damage covered
76.7% of the screen during a large drag, 13.1% during a small drag and 0.049% for pointer motion.

## Desktop CPU cost

CR3 holds the root of the guest page tables. Even when a [CR3 load](../../crates/runtime/src/execution.rs#L4898)
restores a validated address-space slot, natemu discards two kinds of state.

- **Code.** The [dispatcher](../../crates/runtime/src/cache.rs#L2106) drops non-global direct
  entries. The compiled Arm code usually survives, but reaching it again can require a fresh
  lookup and validation.
- **Data.** natemu clears non-global upper-half kernel [shadow mappings](../../crates/abi/src/shadow.rs#L909)
  used for guest memory access. If the [64-page list](../../crates/abi/src/shadow.rs#L98)
  overflows, the next switch resets the entire shadow space, including saved slots and global mappings.

Windows ran with PCID off. We saw no page-table switch on ordinary syscall entry or return
that would indicate kernel page-table isolation. Yet Windows marked GUI kernel code non-global.
In a separate drag, **all 33,265 sampled kernel dispatcher refills after CR3 removal** came
from `win32kbase.sys`, `win32kfull.sys`, `win32k.sys` and `cdd.dll`. Guest page-table walks
confirmed these pages were non-global and the sampled `ntoskrnl.exe` pages were global.

### How much work followed a CR3 load

The instrumented runtime matched refills to entries removed by a CR3 write on the same
vCPU. Each percentage is the share of time in that column spent on matches.

| Interval | Miss + lookup | Shadow handling | Both as share of all busy time |
|---|---:|---:|---:|
| Nine warm Explorer launches to first window | 21.9% | 62.8% | 12.1% |
| Two least busy launches within those nine | 44.2% | 85.0% | 21.7% |
| Two eight-second Explorer drags | 54.1% | 82.1% | 23.6% |

During the drags, matches took 2.80 vCPU-seconds in miss + lookup and 3.04 in shadow
handling out of 24.74 busy vCPU-seconds. This excludes direct TLB maintenance. Later
invalidations may still require refills, so matched time cannot predict savings.

**The scheduler accounted for 80% of matched dispatcher time** across nine launches
despite issuing only 20% of CR3 writes. Windows also switches roots briefly for Registry
access. Two launches contributed 339,943 of 455,322 Registry writes. Excluding those
launches raises the scheduler share of writes to 42% and its share of matched time to 83%.

### What happens across idle

On another boot the probe paired consecutive CR3 writes into and out of idle on each vCPU,
comparing thread pointers and page-table roots. It attributed **scheduler-linked dispatcher
refill time** to the switch that removed each entry, counting both legs of idle pairs.

| Switch | Nine warm launches (1.966 vCPU-s) | Two drags (2.695 vCPU-s) |
|---|---:|---:|
| Idle, then same address space and thread | 69.2% | 19.5% |
| Idle, then same address space but different thread | 7.4% | 4.1% |
| Idle, then different address space | 14.4% | 27.6% |
| Directly between non-idle threads | 8.3% | 47.3% |
| Unresolved idle transition | 0.7% | 1.5% |

**natemu removes useful entries even when the same thread resumes.** Direct switches also
include ordinary GUI work, such as Explorer handing off to Desktop Window Manager. A refill
can occur later under another root. This probe cannot see thread switches without CR3 writes
and did not split shadow time by switch.

### How to test retention

In eight-second drags at 100 input positions/s, raising the shadow list limit from 64 to
384 cut full resets from 3,110 and 3,372 to 13 and 36 in two lighter repeats. Shadow time
fell from 1.72–1.99 to 0.94–0.96 vCPU-s. A busier trial had six resets yet spent 3.36 vCPU-s
on shadows. Median frame gaps stayed near 30 ms throughout.

**Proposed test.** With PCID off and global pages enabled, run non-global kernel code under
root A. Touch 64 non-global upper-half data pages, then repeat the trial with 65. In each
trial, switch to B for a global-only loop and return to A. Compare against the same work
under A throughout. Measure both refill paths and time per iteration. Include a remapped
page to catch stale reuse. A CR3 value alone cannot validate code, permissions or session
isolation. The existing
[`pcid-nonglobal-kept` case](../../tests/system/run_pcid.py#L780) reads data with PCID on.

Keep [Linux handoffs](../dev/microbenchmarks.md#context-switches) and `hackbench` as regression
checks. Use Windows for occasional validation of launch latency and frame gaps with timer and
protection settings fixed. Preparing the image is expensive, and background activity makes
Windows timings too variable for a routine pass/fail threshold.

## Application startup

### PowerShell and CPU-Z

The release run started x64 first. Each `powershell -NoProfile` invocation printed pointer
width and process count, then exited. Warm passes ran `Get-Process | sort Id | select -First 20`
ten times each in an existing process. The first pass in each process was excluded.

| Operation | x86 | x64 |
|---|---:|---:|
| First command | 11.57 s | 5.55 s |
| Median of three more commands | 3.75 s | 1.56 s |
| Median warm pass, ten pipelines | 85.56 ms | 86.66 ms |
| ISE repeat launch to prompt, profiled | ~13 s | ~7 s |
| CPU-Z 3.02.1 main panel after elevation, profiled | ~6 s | ~6 s |
| CPU-Z median tab change, 12 clicks, profiled | 89 ms | 86 ms |

**32-bit startup.** The x86 path skips the fast [Tier 0 compiler](../../crates/runtime/src/execution.rs#L3848)
and [hot-page promotion](../../crates/runtime/src/cache_s1.rs#L2016). In a separate first-launch
profile, the main x86 PowerShell address space generated 202,725 compiler source requests and
4.48 aggregate vCPU-seconds in handlers. Prototype x86 Tier 0 and compare time to prompt with
fixed cache state and launch order. Keep the warm pipeline as a control.

**x64 translation.** Four profiled boots each ran five fresh x64 commands.
The [persistent cache](../design/translation.md#answers-reuse-and-the-persistent-cache) saves
eligible answers from the optimizing compiler, `fexc`. Tier 0 starts fresh each boot.
First processes needed 149,000–169,000 successful Tier 0 translations (0.386–0.398 vCPU-s).
On three boots the second process was the slowest repeat and needed another 93,000–193,000.
On the other boot it needed 8,820. Processes three through five needed 5,606–22,803 each.
Why the second process varies so much remains open.

**File waits and Defender.** First use took 4.19, 4.25 and 4.55 s with real-time protection on and
3.04 s in one disposable clone with it off. Only the 4.55 s run used the same Windows
Security setup. In that pair, file-open or create waits overlapped 762 versus 4 ms when
no vCPU had PowerShell's page tables loaded. The probe required the same thread to resume.
Defender was active during 744 of the 762 ms. Scanning may contribute, but the trace
cannot identify a blocking scan. Boot age and background activity varied.

The 5.55 s release invocation lacked a process trace. Warm x64 commands typically took
1–1.6 s on this VM. No matched native Windows measurement establishes a target.

### Explorer, Edge and Windows Security

The control client compared changed pixels with the final image. First window means 10%
agreement and content means 90% agreement on darker changed pixels. These are visual
milestones. Input readiness was unmeasured.

| App | Observed timings |
|---|---|
| Explorer, release | First window in 2.26 s, content in 3.21 s. Repeat windows in 1.29–1.38 s. |
| Edge, release | Blank window in 1.96 s, menu in 276–398 ms, cached offline new-tab content in 3.84–4.50 s. |
| Windows Security, profiled | Dashboard content in 4.68 and 3.55 s with protection on. Both the UI and Defender engine consumed CPU. |
| Settings, profiled | Content in 1.19 and 2.53 s. |

## Cinebench 2026.1.6

The CPU Multi Core run stopped during the first render pass. The reported score of about
300 remains unverified. This version rejected startup with AVX and AVX2 disabled.
Screenshots separated the two phases. The transition is excluded. Percentages are shares
of busy vCPU time.

| Sample | Mean busy vCPUs | Generated code | Shadow | Kernel `LDMXCSR` steps | Estimated `LDMXCSR` host time |
|---|---:|---:|---:|---:|---:|
| Preparation, 51.18 s | 4.13 | 56.0% | 7.2% | 8,643,692 | 15–16% |
| Rendering, 47.62 s | 7.86 | 78.7% | 15.8% | 168,817 | 0.3% |

**Preparation.** Windows changes floating-point modes on page-fault and syscall entry and
restores them on return. Changes to denormal and flush modes send [`LDMXCSR`](../../tools/fexc/shim/fexc_sites.inc#L419)
to the host for a single step. Estimated host time includes scheduling and profiling overhead
but excludes resident work saving state, executing the instruction and dispatching again.
The same steps cost an estimated 23–25% of busy time during automatic warm-up and 2.3%
in a later menu sample. A resident fast path targets warm-up and preparation. A baseline
desktop drag had zero matching steps.

**Rendering.** Samples showed arithmetic on all eight vCPUs. Useful throughput is unknown.
Three Embree traversal ranges accounted for 26.0% of 27,964 located generated-code samples.
The following instruction-level shares use the same denominator and can overlap those ranges.

- **Reciprocal and reciprocal-square-root estimates (12.7%).** Sampled XMM translations used
  division or square root plus division, with special cases and status preservation.
  A separate native M4 mini experiment
  passed the tested accuracy and edge cases with `FEAT_RPRES`, AFP and alternate handling.
  Saving and restoring status largely erased the benefit on independent operations. The
  vCPU path still needs validation.
- **YMM upper halves (8.55%).** Check which clears and transfers can be removed while
  preserving state at joins, alternate entries and faults.

Linking, misses and lookups together took 1.45% of render busy time. Inline branches and
guards are separate. The desktop CR3 probe did not run here. To test a change, replay
traversal nodes in a fixed order, verify output and compare throughput with a matched
native control. Then check a short confirmed render interval.

## Geekbench 7.1.2

The offline AVX2 run stopped during multicore Clang without a score.

| Multicore sample | Miss + lookup as share of busy time | Dispatcher slots as share of located samples |
|---|---:|---:|
| Photo Library, 16.51 s | 2.1% | 3.7% |
| Clang, 15.07 s | 8.6% | 15.9% |

Even after 50 ms without a CR3 load on the sampled vCPU, 17.8% of located Clang samples
landed in dispatcher slots. Those include hits. Check indirect target prediction and probes
of the second cache entry. In Photo Library, 792 of 7,397 samples landed in scalar min/max
translations in one region.

## Measurement notes

- **Setup.** macOS 26.6.2 on AC without sleep, eight vCPUs, 8 GiB RAM, 1024 × 768.
  The exclusive testkit queue ran offline APFS clones with the existing compile cache via
  `testkit.launch` and `testkit.control_client`. These installed apps have no checked-in
  [benchmark case](../dev/benchmarks.md). The original VM and security settings stayed unchanged.
- **Time.** Busy time sums non-halted time across vCPUs, including host scheduling delays.
  Application profiles sampled each vCPU every 10 ms. Located samples are those mapped to
  generated code. Profiling adds overhead.
- **Refills.** Counters were sampled about every 5 ms. Dispatcher matches
  require the same guest address, code context and block ID. Shadow matches require the
  same virtual page, physical mapping and permissions, plus root and privilege class for
  saved slots. A finite history can miss reuse.
