# Many small programs in one natemu-host process (proposal)

Separate from [the test drivers](../dev/testing.md#a-test-driver), which do not depend on it. It
would run several programs in one process, each in a new VM, behind `ctx.programs`, so no test changes. A program shares
a process only when it is marked safe. The cost split was measured as an experiment (idle Mac mini M4, 6d80edfb, 200
programs each from `i10-faults` and `faults@1`):

| One small program | Time |
| --- | --- |
| today | 26.1 ms |
| after two fixes in natemu-host (joining a sleeping thread, copying whole tables for the report); prototype, not reviewed | 11.5 ms |
| many programs in one process, a new VM each, with those fixes | 3.5 ms |

The two host fixes come first, on their own branch with their own gate. Keeping the VM between programs, or giving it
less memory, is not worth it.

Known reasons why a run needs its own process: a cold code store, the exit report itself,
wall-clock time around the process, per-process randomness, a held or forged host action (`--s3b-test`, `--mapped-hold`,
`--tamper`, kicks), `--io-*` devices, an output file named by a setting.

What must be proven before a batched pass counts. No time saving may weaken a test, so a program for which this cannot
be shown keeps its own process:

1. **Every process-wide variable has a decision:** reset, harmless, or its option is refused. A test lists each `static`
   and `thread_local!` in `crates/host`, `driver`, `abi` and `qcow`; a new one fails it. A text search at 6d80edfb
   finds, among others: `execution.rs` `LIBS`, `COUNT`, `LOGGED`, `SAID`, `OUT`, `PREFIX_HASHES`; `perf.rs` `LOG`;
   `compile_cache.rs` `SHARED`; `sampler.rs`; `diag.rs` `INSPECT`; `linux.rs` `TARGET`; `virtio/profile.rs`;
   `hda/wav.rs` `SINKS`; `program.rs` `FORGED_ENTRY`; `fptrap.rs` `PAGE`.
2. **The compiler is covered.** Since aa2030c9 `libfexc.dylib` runs inside natemu-host, so its state outlives a program:
   the kept contexts, the last applied configuration, `MmioAccesses`, the abandon state, the other statics of
   `tools/fexc/fexc.cpp`, and FEX's own globals. Either every program compiles to identical bytes whether first or after
   others, over the whole corpus in changed orders; or the library is reloaded; or compiling keeps a process of its own.
3. **State read back equals a fresh process's** (memory, vCPU and system registers, interrupt controller, timer). What
   cannot be read back is recreated.
4. **Reports are equal,** batched against fresh, over the whole corpus, also right after a program that leaves as much
   behind as possible. The fields that may differ are listed, each with its reason: times, the random alias, and
   `k1.tier0`, which differed in 3 of 200 programs and also between two fresh runs. Threads, descriptors and mappings do
   not grow over thousands of VMs.
5. **Each of these checks fails** when one reset is skipped on purpose.
6. **The same deliberate natemu faults are caught.** A set of broken natemu builds, the mutation scripts' patches among
   them, fails the same checks batched and fresh.

A crash fails the program in flight and the rest run in a new process. `run --repro RUN:UNIT` repeats a unit in its
order.
