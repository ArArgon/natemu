# Running a VM

This page covers what happens after you start natemu: what it prints, how a run ends, what to do when the guest seems
stuck, and how to reach the guest from the Mac. For how to describe a launch, see [Configuration](configuration.md).

## What natemu prints

Before the guest starts, natemu prints a few lines beginning `natemu:` on standard error. They say how it will run on
this Mac:

- `natemu: cpu:` the CPU natemu shows the guest.
- `natemu: fp:` the floating-point mode (see [Floating point](floating-point.md)).
- `natemu: acceleration:` which hardware speed-ups of this Mac it uses (`+` used, `-` not available).
- `natemu: meltdown:` `speculation barriers` when natemu protects the guest against the Meltdown CPU flaw itself, or
  `none` (see [Performance](performance.md)).
- `natemu: code cache:` whether translated code is kept between runs, and where.
- `natemu: translation:` the translator mode (`fexc`, `tier0 (no promotion)`, or `tier0 (promotion ..., threshold ..., budget ...)`).
- `natemu: 3D:` with [3D graphics](graphics.md) on: the renderer, its driver and the macOS version; a second line on a Mac before
  macOS 26, where 3D is limited.

After that, the guest's serial console appears on standard output. Anything natemu has to say later, such as a network
problem (`natemu: network: ...`), a report of where a processor stopped, or end-of-run `natemu-fp-traps` /
`natemu-system-counts` / `natemu-unified` / `natemu-promotion` lines when `debug.run.counters = true` is set, goes to
standard error.

## How a run ends

| Exit status | Meaning |
| --- | --- |
| 0 | The guest powered off. |
| 2 | Any other stop: a guest kernel panic, a reboot that ends the run, a stop you asked for, the watchdog, or Ctrl-C / `kill` (SIGINT, SIGTERM). |
| 1 | natemu itself failed, for example a file it could not open or a command line it refused. |

A second Ctrl-C or `kill` while natemu is stopping ends it at once with status 130.

A reboot inside the guest restarts the machine when it was booted through UEFI, and ends the run (status 2) when natemu
started the kernel directly. `machine.on_reset = "restart"` or `"exit"` in the launch file chooses the other behaviour.
A guest kernel panic ends the run at once if the kernel has its pvpanic driver (Debian's kernels do).

With `--serial-stdin` your terminal is the guest's console and Ctrl-C goes to the guest; press Ctrl-A, then x, to stop
the run.

When natemu stops for a reason other than a power-off, a reboot, a kernel panic or a cancel, it prints on standard
error where each processor was: the address of the guest instruction, its bytes and the registers.

## When the guest seems stuck

Press Ctrl-T in the terminal natemu runs in, or run `kill -INFO PID` from another terminal (use this with
`--serial-stdin`, where the keys go to the guest). natemu prints the same report for every virtual processor and the
guest keeps running, so you can do it more than once to see whether anything moves.

natemu also has a watchdog: a virtual processor that stays in guest code for 60 seconds without natemu being involved
ends the run with that report. A processor that sits in natemu itself that long (for example because its output is
paused with Ctrl-S, or piped into a program that stopped reading) is reported once and the run goes on. Change the time
with `--set debug.run.watchdog=SECONDS`, or `watchdog` under `[debug.run]` in the launch file.

## Reaching the guest from the Mac

Give the guest a network device and forward a port. In the launch file:

```toml
[[nic]]
id = "net0"
forward = ["2222:22", "8080:8000"]   # Mac port : guest port
```

or on the command line, `--net --net-forward 2222:22`. The guest's port 22 is then at `127.0.0.1:2222` on the Mac:

```sh
ssh -p 2222 user@127.0.0.1
```

The guest's service must listen on all its interfaces (for example `python3 -m http.server 8000 --bind 0.0.0.0`), not
only on its own localhost. Each running VM needs its own Mac ports. UDP forwards are written `udp:HOST:GUEST` and need
`host_loopback = true`, which also lets the guest reach the Mac's own localhost at `10.0.2.2`; turn that on only if you
trust the guest, because it exposes every service listening on the Mac's localhost. The full rules are in
[Configuration](configuration.md).

## A bigger disk

A disk image file can be made bigger while the VM is stopped; the file only takes the space the guest uses. For
example, to make `disk.raw` 16 GiB:

```sh
python3 -c 'import os; os.truncate("disk.raw", 16 << 30)'
```

Then, once, inside a Debian guest: `apt install cloud-guest-utils && growpart /dev/vda 1 && resize2fs /dev/vda1`.

## The translation cache

natemu keeps the code it has translated in `~/Library/Caches/natemu/fexc`, so later runs start faster. It limits the
folder's size itself, dropping what no run has used for longest. To empty it, delete the folder while no natemu runs.
`engine.compile_cache` in the launch file names another folder, or `"off"` keeps nothing
([Configuration](configuration.md)).
