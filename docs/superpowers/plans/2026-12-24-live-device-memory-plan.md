# Live device memory: build plan (December 24, 2026)

Status: approved by the owner December 24, 2026; steps 1 to 5 done ([1 to 3](#results-of-steps-1-to-3),
[4](#4-build-it-properly), [5](#5-the-pci-side-of-virtio-gpu)). Written against `main`
at `5c774dcb`.

> For agents: carry it out with superpowers:subagent-driven-development or superpowers:executing-plans, one step at a
> time. Steps 1 to 3 are experiments: do not start step 4 before the owner has seen their results.
> Step 6 waits for the owner's word.

## Goal

A device can place Mac memory in a running guest's PCI memory and take it away again, safely, at any vCPU count. The
guest reads and writes that memory directly, with no exit.

This is phase 1 of 3D. Venus (Vulkan for Linux guests) comes next, in its own plan; Neptune (Direct3D for Windows
guests) later. Both want the host's memory placed in the guest (owner direction, December 24, 2026: Venus first, and
memory and PCI before virtio-gpu 3D).

**Done when** the case `live-map` passes at 1, 4 and 8 vCPUs with no stale byte and no stopped VM, Linux's stock virtio-gpu driver
finds the memory window, and the gate passes.

## Words used here

- **Window:** a device's 64-bit PCI memory region (BAR) as the guest sees it. It is mostly holes.
- **Mapping:** one piece of Mac memory placed at an offset in the window. **Hole:** a part with no mapping.
- **Shadow:** natemu's own translation of one 4 KiB guest page, held per vCPU.
- **IPA:** the VM's physical address, which Hypervisor.framework maps to Mac memory. The guest never sees it.
- **Resident:** natemu's code inside the VM. It reaches device memory through its own address for it, the **alias**.

## What exists

Read in the code; none of it was run for this plan.

- A page of a mapped region gets a 4 KiB shadow to any IPA natemu picks (`install_mapped`,
  `crates/runtime/src/execution.rs`). So guest offsets need only 4 KiB alignment, though macOS maps 16 KiB pages.
- Regions are fixed when the VM is created: at most 8, 256 MiB together (`MAX_MAPPED_REGIONS`, `MAX_MAPPED_BYTES`,
  `crates/abi/src/execution.rs`). `hv_vm_unmap` is declared nowhere.
- vCPUs notice a changed region table only when its sequence word moved across their own port or device exit
  (`remapped`, `crates/runtime/src/execution.rs`). A change made on another thread at any other time is not seen.
- A host thread can park every vCPU (`window_with_flush`, `crates/host/src/execution/io.rs`). Parking keeps shadows, but a
  vCPU serves a posted "drop all shadows" request (`SHADOWS`) before it runs the guest again (`io_checkpoint`,
  `take_invalidations`). A halted vCPU does the same when it wakes.
- Any exit other than a hypercall or a forced exit ends the run (`run_until_exit`, `crates/host/src/vm.rs`). A guest access that
  reaches an unmapped IPA would therefore end the VM.
- The mapped-memory test function and its case `mapped-bar` exist (`crates/host/src/pci/mapped_testdev.rs`,
  `tests/devices/run_platform.py`), and so does a 32 GiB PCI window above RAM.
- QEMU and libkrun change mappings while vCPUs run. Apple's headers neither promise nor forbid it.

## Design choices

1. **Reserve once, map often.** At launch, a VM with a window reserves an IPA pool after the fixed regions, and one alias
   range at `PRIVATE + 82 GiB` (where the code store ends) made of 1 GiB blocks. Afterwards only `hv_vm_map` and
   `hv_vm_unmap` change anything. A VM without a window reserves nothing.
2. **Mapping stops nobody.** `hv_vm_map`, publish the entry, answer the guest. A hole of a decoding window never has a
   shadow, so there is nothing to drop.
3. **Unmapping parks every vCPU.** While they are parked: remove the entries, post `SHADOWS` to every vCPU, `hv_vm_unmap`,
   release. Then free the memory and answer the guest. Several unmaps share one pause.
   - If parking fails, nothing has changed: the mapping stays and its IPA is not reused.
   - If `hv_vm_unmap` itself fails, the VM ends with that error.
   - When the VM stops there is no pause: mappings go after the vCPU threads have ended.
4. **A table of its own**, sorted, looked up by binary search, with its own sequence word. Today's region table would
   make every vCPU in a device exit stop all the others at each change.
5. **Two owners, no shared lock.** The device thread owns the entries, which hold window offsets. The PCI bus owns the window's
   base, one atomic word. When the base or its decoding changes, the bus stores the word, then moves the region table's
   sequence word in the same exit, so today's notice drops the old shadows. That word starts nonzero in a VM with a window,
   and a window lookup sets the vCPU's holding flag, then fences (`SeqCst`), before it reads anything, as `mmio::mapped` does.
6. **Only a device thread unmaps**, holding no lock that a vCPU's exit needs, and keeping the VM marked busy meanwhile. A device
   reset, which arrives in a vCPU's exit, is completed later by that thread.
7. **A hole answers as any unused device address does:** reads give all-ones, writes are dropped. Unusual accesses there stop
   the VM, as they do on every device page today ([later](#later-before-3d-is-on-for-users)).

What later code uses: `map(offset, len, memory)`, `unmap(offsets)` and `clear()` on the window, called by the device
thread with a borrowed context (machine, vCPU stops, backing), where `memory` is a shared-memory descriptor from any
process or one of ours. Mapping can fail cleanly: bad range, overlap, table full, pool full.

## Steps

Branch `live-memory`, in its own worktree. Steps 1, 2 and 5 do not depend on each other and can run at the same time.
Each step ends with its check passing and a commit.

### 1. Can mappings change while vCPUs run? (experiment)

- [x] Declare `hv_vm_unmap`. From a device thread, map and unmap a reserved IPA range while vCPUs run a guest that takes
      interrupts and device doorbells. natemu has met one deadlock between Hypervisor.framework calls before
      (`crates/host/src/vm.rs`, the comment on `GIC`).
- [x] Time both calls. Read the largest IPA size on the M2 Max, M3 and M4.
- [x] Probe a shortcut: keep the `hv_vm_map` and replace the memory behind its Mac address (`mmap` with `MAP_FIXED`). If the
      guest sees the new bytes, unmapping might need no pause, and step 3 is redesigned.

**Stop and report** if a call errors, hangs or stalls the VM.

### 2. What does Venus hand out? (experiment, no VM)

- [x] Build UTM's virglrenderer fork (`utmapp/virglrenderer`, branch `macos-next`, a pinned commit) in a scratch folder,
      with only Venus on, OpenGL off and its helper process on.
- [x] A small Mac program creates a context, one shared blob and one blob backed by a Vulkan allocation, renders into the second
      and reads its pixels through an `mmap` of the descriptor.

**Record** the commit, the Vulkan driver, each blob's handle type and size. If a blob is not a shared-memory descriptor, the form of
`memory` above is settled again before step 4. If OpenGL-off does not work, say so and try it on.

### 3. Is unmapping safe? (prototype)

- [x] The pause of choice 3, a 1 GiB window, pool and alias, and a small version of the new table (8 entries, its own
      sequence word). Not today's table: its notice would hide a missing shadow drop.
- [x] The test function gets the window as a third BAR and a device thread, behind its own debug key, so that `mapped-bar`
      keeps its addresses.
- [x] A guest program in C, built as `kms_pattern.c` is, with one thread pinned to each vCPU. Every thread reads the mapping first,
      so every vCPU holds a shadow of it. Then one keeps reading while the others halt, run long `REP MOVS` on RAM, switch
      address spaces or take interrupts. They learn of completion from a word in the fixed BAR0, not from a register, so
      they make no exit in between.
- [x] Each round: guest and Mac write and check each other's patterns; unmap; **every thread reads the hole and must get
      all-ones**; map another object there; none of the old bytes may show.

**Check:** case `live-map` in `tests/devices` at 1, 4 and 8 vCPUs, its number of rounds a parameter. The device
thread also reads the region table's sequence word before the first round and after the last: it must not have moved, so today's notice
did not help. Two controls must fail, each with a stopped VM: no shadow drop at all, and none for halted vCPUs only.
**Record**, as an experiment on the M4: the pause's length and the guest's slowdown at several unmap rates.

**Then the owner sees the results of steps 1 to 3.** Whether the pause is cheap enough is decided in the Venus plan, with the
rate real programs unmap at. The finer versions fit behind the same calls.

### Results of steps 1 to 3

Experiments of December 24, 2026, on macOS 26.6.2 (M2 Max, M4) and 15.7.3 (M3).

1. **Mappings can change while vCPUs run.** A bare Hypervisor.framework program, at 1, 4 and 8 vCPUs on all three Macs: no
   error, deadlock or wrong byte while interrupts arrived; 20,000 mappings at once were accepted. Typical times are 1 to 2 µs
   to map 64 KiB and 2 to 8 µs to unmap it, with rare calls of several ms on the M2 Max and M3. The largest IPA size is 40 bits
   on each. Replacing the memory behind a mapped address does not work: the guest keeps the old memory, so the pause stays.
2. **Venus hands out shared-memory descriptors**, with OpenGL off, for its own blobs and for host-visible Vulkan memory, under
   MoltenVK 1.4.2 and KosmicKrisp (virglrenderer `dd0652b1`, no patch, M2 Max). What the GPU wrote was right through `mmap`, and
   `hv_vm_map` took every descriptor; no guest read one. Objects are rounded up to 16 KiB, so the size comes from `fstat`. A
   later Vulkan driver could make it return other handle types: refuse them.
3. **Unmapping is safe in a Linux guest** (cases `live-map-*`, M2 Max): 2,000 rounds each at 1, 4 and 8 vCPUs without a wrong
   read, today's notice never involved. Both controls stopped the VM at the removed memory's IPA.
4. **The pause is short; what follows costs more** (case `live-rate-4cpu`, M4). Parking 4 vCPUs takes about 13 µs and they are held
   about 6 µs (99th percentile: under 30 and 25 µs). But each vCPU then rebuilds every shadow it had. The three others, reading all over
   16 MiB each and never touching the window, ran at 97% of their speed at 60 unmaps a second, 88% at 250, 70% at 1,000 and 43%
   at 4,000.

### 4. Build it properly

- [x] The full table (1024 entries to begin with; a full table refuses the map). A reader clamps the count and uses a result
      only after re-reading the sequence word.
- [x] A pool and alias as large as the window, counted in the VM's IPA size. A window the Mac cannot hold is refused at launch,
      naming both sizes.
- [x] The guest sees exactly the length it asked for; the rest of a 16 KiB page stays invisible.
- [x] Memory from a descriptor: a too-short object is refused.
- [x] The interpreter keeps an alias across a device wait (`crates/runtime/src/execution/interpret.rs`): it re-checks a window page
      before using it.
- [x] Moving the window, turning decoding off, probing its size (choice 5); device reset (choice 6); VM stop.

**Check:** unit tests of the table (in `crates/abi`) and the pool, both without a VM: each refusal, neighbours sharing 16 KiB of the
window, no IPA reused before its unmap finished, a reader racing a writer. Cases: `live-map-move` (another vCPU keeps reading the
old address and must see all-ones), `live-map-reset`, and a stop in the middle of many unmaps. A test hook holds one
vCPU so the pause times out: the mapping still works, and a retry succeeds.

**Result (December 24, 2026).** Done, with one addition from step 3's numbers: an unmap asks only the vCPUs that may hold a
translation of the window to drop theirs. Each vCPU sets a mark of its own before every lookup inside the window, a hole's too; only a
full drop of its shadows clears it; the unmap reads the marks while every vCPU is parked. Three reviewers looked for an order of
events that breaks this, before it was built, and one more after; none found any.

- **Speed** (case `live-rate-4cpu`, M4, commit `40af4bb0`, one run; the quiet stretches differed by up to 5%): the three vCPUs that do
  not use the window ran at 103%, 100%, 97% and 96% of their speed at 60, 250, 1,000 and 4,000 unmaps a second. Step 3's build, which
  asked every vCPU, had 97%, 88%, 70% and 43%. A vCPU that does use the window still pays for its own drop.
- **Cases** (`devices-live`, M2 Max): the step 3 cases, and `live-move-1cpu/-4cpu`, `live-reset-4cpu` (1,024 mappings gone in one
  pause; the refusals), `live-late-4cpu` (a vCPU that does not park in time: nothing changes, and a second try works) and
  `live-stop-4cpu` (the run ends while an unmap waits).
- **Each new check was shown to fail:** without the mark, the VM stopped at the removed IPA; with every vCPU asked, `live-reset` failed;
  without the window's own notice, `live-move`; without the stop signal, `live-stop`; without the re-read of the sequence word, the
  table's race test.
- **Not tested: the interpreter's second look.** The interpreter runs only boot code (real mode, protected mode before 64-bit mode, and
  compatibility mode at CPL 0), never 32-bit programs under a 64-bit kernel. Of what it runs, only a far return with one stack slot on a
  slow device register and the other in the window needs the second look. It was checked by reading. A test would be a small bare
  program like case `mapped-interpreter`, whose driver has no live window.
- **Unit family** (M2 Max): passed, but for the listed known bug and `test_stop_kills_the_group`, which read a file between its creation
  and its first write; that file passed when run again. This branch does not touch it.
- **For step 5:** the VM has one live table, so one live window (step 5 makes the bus refuse a second).

### 5. The PCI side of virtio-gpu

Off by default, so installed guests keep their device layout.

- [x] Debug key `debug.display.memory_window_mib` (0: off), replaced by a user setting in the Venus plan.
- [x] With it on: the virtio structures move from BAR4 to BAR3, BAR4-5 becomes the window, and the function gains the
      shared-memory capability (type 8, id 1, 24 bytes). The window holds only holes until Venus.

**Check:** case `virtio-gpu-window`: Linux's stock driver logs `Host memory window` with the right address and length, and draws in 2D
as in case `virtio-gpu`. Case `fw-shell-natemu-virtio-gpu-window`: OVMF places a 4 GiB window and reaches its shell. With
the key off, a unit test shows the configuration space unchanged.

**Result (December 24, 2026).** Done as planned; the window is a power of two up to 8 GiB.

- **Linux** (case `virtio-gpu-window`, M2 Max): the stock driver logs `Host memory window: 0x800000000 +0x100000000` (4 GiB at 32 GiB) and
  draws as in `virtio-gpu`.
- **OVMF** (case `fw-shell-natemu-virtio-gpu-window`, M2 Max): places the 4 GiB window at the same address, where natemu decodes it, and
  reaches its shell.
- **Off:** unit tests show a kernel boot's registers unchanged, compared with digests recorded before the change.
- The bus now refuses a second live window, so the test device's window and this one cannot be on together.
- Two reviewers: nothing wrong in the code; one test gap, closed (the firmware case now checks the size OVMF gave the window).
- The unit family passes but for the listed known bug (M2 Max).
- Windows with the window on was not tried ([not in this plan](#not-in-this-plan)).

### 6. Finish

- [ ] An independent review of the whole branch by a different model.
- [ ] The gate, and `live-map` once on the M3 (8 GB).
- [ ] Update `docs/design/memory.md`, `docs/design/devices.md` and the roadmap's "Host-visible GPU memory" row. Retire
      this plan.

## Later, before 3D is on for users

Found while planning, and not needed to prove Venus. Each stops the whole VM today, on any device memory:

- **Some ordinary instructions on mapped memory:** AVX2 gathers and masked moves on first touch, `VCVTPS2PH` stores, rotates through
  carry, `XSAVE` and `FXSAVE` images, `LDMXCSR`/`STMXCSR`, `INS`, and locked operations that cross 16 bytes. Once Linux programs can
  map GPU memory, any of them could use one of these.
- **Unusual accesses to a hole.** A Linux program should not reach one, since its own mapping keeps the memory alive (inferred, not
  tested). UTM met late writes from guests during device resets, so this matters most for Windows.

## Not in this plan

virtio-gpu 3D commands, delayed fences, virglrenderer inside natemu, VirGL, Neptune, zero-copy display, the GPU reading
guest RAM, and Windows with the window on. The known race between device writes to RAM and translated code stays a
separate roadmap item: this memory is not guest RAM, and guest code in it stays unsupported.
