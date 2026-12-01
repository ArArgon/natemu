# The space switch's last ISB: the `eret` stands for it

Status: built on `isb-eret` (stacked on `fexc-cheap` 1473709a), November 30, 2026. The cheaper alternative of
[syscall-inline](syscall-inline.md) section 7 (the reviewer's proposal): `tables::select` changes the shadow roots at a
privilege-class change with three ISBs,

```
msr tcr_el1 (EPD1 set); isb; msr ttbr1_el1; msr ttbr0_el1; isb; msr tcr_el1 (EPD1 back); isb
```

and the last one is dropped: the `eret` into generated code is the context synchronization event that makes the
restored TCR_EL1 visible to it.

## Why it is sound

**The rule.** A direct write to a System register such as TCR_EL1 is guaranteed to affect later instructions only after
a context synchronization event (Arm ARM, synchronization of System registers); until then a later instruction may
use either value. A direct read of the same register later in program order sees the write without one. With
FEAT_ExS an `eret` is a context synchronization event only while SCTLR_EL1.EOS is 1 (without FEAT_ExS always).

**EOS is set.** The host starts every vCPU with SCTLR_EL1 = 0x30d00980 (`crates/host/src/vm.rs`): EOS (bit 11) and EIS
(bit 22) set. Nothing in the resident clears them: its only SCTLR_EL1 writes are M/C/I at boot and A (bit 1) around
generated code (`gates.S`). The resident's start check (`runtime_main`) now also requires bit 11, so a host that
cleared it stops the VM at start (`PANIC`, detail 10) instead of running with the switch unsynchronized.
(`cache::synced_of` already relied on EOS and EIS.)

**Only EPD1 differs.** The last write restores the value read at the function's start (`t`), which differs from the
current one in bit 23 alone. A translation that does not use TTBR1 is the same under either value. So the only
instruction that could tell an unsynchronized write from a synchronized one is an EL1 access, AT instruction or
direct TCR_EL1 reading that needs a TTBR1 walk (which would fault while EPD1 is still in effect).

**Nothing at EL1 between `select` and the `eret` uses the upper half.** Every caller is one of six exits
(`select_guest_space`, `crates/runtime/src/execution.rs`): `sys_fast`/`miss_fast`'s entry, `enter`, `resume`,
`resume_interrupted`, `step_from_frame` and the doorbell's resume. Each is a `-> !` path from `select` to
`resume_exception`/`enter_allocated` (`gates.S`), which ends in the `eret`. In between the resident does only
`perf::enter`, `write_record`, `cache::control()` fields, `step_ss` (its own `isb`), `alignment_check`, the SCTLR_EL1.A
write, the `synced` store and the frame's loads. All of these addresses are in the private region (`PRIVATE` =
0x0000_8000_4000_0000: the record, control, lookup area, stacks, the frame's EL1 alias `FRAME_VA`), lower half, TTBR0;
the resident's text is there too. The guest-state page's upper alias (`GUEST_STATE_VA`) is only ever handed to generated
code in x28; the resident reaches the page through `FRAME_VA`. The resident's only AT instruction (`tables::native`, `at
s1e1r` on a resident address) is lower half and not on these paths. `tables::space` reads TCR_EL1 directly (sees the
write) and is not on them either.

**No exception sees the stale value.** The resident runs at EL1 with D, A, I and F masked (exception entry masks them,
and it never unmasks), so no interrupt or SError is taken in the window. A synchronous fault there is the resident's own
and halts (`resident_fault`); its handler only stores into the private region and calls the host (`hvc`). An exception
entry is itself a context synchronization event (EIS set), so a handler would see EPD1 clear anyway.

**The other two ISBs stay.** The first makes EPD1 set before either TTBR write can be used; the second makes both new
roots used before EPD1 clears, so no TTBR1 walk ever pairs a root with the other space's ASID (TCR_EL1.A1 = 0). Dropping
the second would let a walk after the clear use the old TTBR1 with the new TTBR0's ASID. Only the last ISB orders nothing
the resident depends on.

**A second `select` before the `eret`** cannot happen (each path is `-> !`); if a later change adds one, its `mrs` sees
the restored value (direct read after direct write) and its own first `isb` synchronizes everything before it.

## Results

Experiment (rented M4, both sides there, `TESTKIT_BENCH_AT=1473709a` for the base, 1 vCPU; two rounds, base and tip
alternating; each value is the case's two timed passes):

| Bench case | base `fexc-cheap` | this | change |
| --- | --- | --- | --- |
| `guest-hackbench` | 10.844, 10.820 / 10.816, 10.894 s | 10.667, 10.622 / 10.773, 10.695 s | -1.4% (ranges do not overlap) |
| `guest-hackbench32-int80` | 25.534, 25.559 / 25.000, 25.238 s | 25.154, 25.226 / 25.439, 25.274 s | -0.2%, inside the noise |
| `guest-mem` | 6.379, 6.132 / 6.342, 6.210 s | 6.315, 6.177 / 6.328, 6.200 s | -0.2%, inside the noise |

`guest-hackbench32-int80-profile` (one run each side, perf resident built at each commit): the `enter` bucket, where
`select` is charged, 81.1 to 73.0 ns an entry (66.1 M entries, nearly all a class change here: 65.8 M system
transactions; 5.37 to 4.83 s); the `guest` bucket 149.8 to 140.2 ns an entry (not explained by this change: one run
each, not repeated); the other buckets within 3%. So about 8 ns a privilege-class change on the M4, a wall-clock gain
beyond the noise only on `guest-hackbench`.
