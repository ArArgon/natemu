# Performance

natemu runs x86-64 Linux on an Apple Silicon Mac faster than QEMU's software emulation (TCG). How much faster depends
on the program: the [benchmarks](../dev/benchmarks.md) list each program's time on natemu and on QEMU, with the Mac, the
guest and the date. Compare only numbers from the same Mac; they differ from one chip to the next.

Some things to know when you expect speed:

- The first run of a program is the slowest, because natemu translates the x86 code it meets. A translation cache
  (see [configuration](configuration.md)) keeps the translated code, so later runs and boots start faster.
- More virtual CPUs help programs that use several threads; give the guest as many as it can use.
- On a busy Mac a running guest gets its share: its virtual CPUs run above compilers and other command-line programs,
  and below the windows of the Mac's apps. The parts of natemu that serve them, which mostly wait, run level with those windows. While the guest works hard, those programs get slower, because it takes about as many of the
  Mac's cores, usually the fast ones, as it has busy virtual CPUs.

## CPU vulnerability mitigations

Linux protects itself from the Meltdown CPU flaw by switching page tables on every system call and interrupt (PTI).
Those switches are slow under natemu: with them a busy Debian guest runs more than twice as slowly
([numbers](../dev/microbenchmarks.md#context-switches)).

By default natemu protects guest memory itself with speculation barriers and tells the guest its CPU is not affected,
so Linux skips PTI; all the guest's other protections stay on. This needs two CPU features. On a Mac without them the
barriers stay off, and the startup line `natemu: meltdown:` says `none` instead of `speculation barriers`.

On such a Mac, adding `mitigations=off` to the guest's kernel command line avoids the slowdown too, but it turns off
all of the guest's own protections, so use it only when everything in the guest is trusted.
`--set engine.speculation_barriers=false` turns the barriers off.
