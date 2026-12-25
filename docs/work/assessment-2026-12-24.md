# Core assessment, December 24, 2026

What a findings-only assessment of `main` at 96c51187 turned up, most important first. Nothing here is fixed. All runs were
experiments on the M2 Max (no FEAT_AFP) unless stated; the programs that show each problem are patches, not test cases, in the
untracked folder `.natemu/assessment-2026-12-24/` of the main checkout. "Reproduced" means the wrong result or stop was seen and a control was right.
How often real guests meet these was not measured, except for the installer hang.

The open Hyper-V TLB flush bug is separate: [test-migration-findings.md](test-migration-findings.md).

## Reproduced

### 1. The Fedora graphical installer hangs early in boot (cause unknown)

Case `boot/fw-installer-gui-fedora/fw-installer-gui-fedora-natemu` (campaign tier, 2 vCPUs, 4 GiB).

- **Symptom.** The serial log ends at the same bytes in every hang, just after systemd's "Relabeled /dev/..." line:
  `ESC[18t ESC7 ESC[32766;32766H ESC[6n ESC8`, systemd asking the serial terminal for its size. Nothing follows for the 35 minutes
  the case allows. A good boot goes on from there and finishes in about 2.5 minutes. The screen shows only a blinking cursor.
- **State of one hung guest** (Ctrl-T report twice, 3 s apart): both vCPUs in HLT in the kernel's idle routine, interrupts on, and
  registers that hold the time move on, so timers run. natemu uses about 4% CPU. The guest takes keys from the emulated keyboard, and the kernel still prints
  to the serial console. So something waits for an event that does not come; what, is not known. Fedora disables the SysRq
  command that lists blocked tasks; `sysrq_always_enabled=1` on the kernel command line should allow it.
- **How often.** Counts from one afternoon:

| Settings | Finished | Hung |
| --- | --- | --- |
| default | 6 | 4 |
| `debug.translation.promotion=false` | 6 | 0 |
| `debug.translation.tier0=false`, `promotion=false` | 4 | 0 |
| `machine.vcpus=1` | 4 | 0 |
| promotion sampling on, thresholds too high to promote | 1 | 0 |

- **What that suggests, not proves.** Promotion is involved. Four boots with one vCPU and one with sampling alone decide nothing.
- **Not new.** The same stop was seen on December 23 on 4afc96f2, before 32-bit Tier 0.

### 2. Old code keeps running after a program changes it

One vCPU, two address spaces that share a calling page but map different frames at the page it jumps to. After a switch away and back,
a write to the target page no longer reaches the saved code-TLB entry, and the old block runs, still after 200 more switches.
`check_live_stub` empties the page's invalidation chain without a generation bump, and `ctlb_restore` puts the entry back without a chain
item. 7 variants failed 5 of 5 runs, with and without PCID and with Tier 0 off; 11 controls passed 5 of 5. Patch `ctlb-stale.patch`.
The guest gets no error, only the old result.

### 3. A peer vCPU sees half-written REP STOS elements

Tier 0's string helper stores aligned 2-, 4- and 8-byte elements one byte at a time. A second vCPU read torn values: 10,642 of
5.1 million reads (STOSQ), 1,340 of 10.2 million (STOSD), 1,243 of 20.5 million (STOSW); none with Tier 0 off. Promotion was off in these runs.
A Ryzen 7 8845HS showed none in 358 million aligned reads. By reading, SCAS and CMPS have the same byte loops. Programs
`hlt-after-program-and-string-tests.patch`, `repstos-tear-native.py`.

### 4. Single-stepping can stop the VM (`no_progress`)

With TF set, `movzx eax, byte [rdi]` and later `mov [rdi], cl` on a page that is read-only or has D = 0 stops the whole VM: the store's
fault looks like a repeat of the load's. 48 of 48 runs, with Tier 0 on and off; controls clean. Wider operands did not fail. Shown in
the test driver at CPL 0, not with a debugger in Linux. Patch `singlestep-noprogress.patch`.

### 5. A vCPU blocked in the host for over 2 s can end the VM

If its console output is stuck (or a port access blocks) while a disk read completes into a page it has run code from, the copy times out
and the run is cancelled: 6 of 6 at 3 s, none at 1 s. [The guide](../guide/running.md) says such a run goes on. Shown on test ports, not
with COM1 of a booted Linux. Patch `host-stall.patch`.

### 6. A refused block ends the VM instead of the program

Two valid patterns are refused by admission. 4,096 `push rax` in a row stops the VM with default settings once the page is hot (object
over 128 KiB). A rotate by CL followed only by NOPs up to the page's end stops it only with Tier 0 off; 300 million passes by default were
fine. Neither is likely in real code; the rule that a refusal ends the VM is the point. 26.5 million mutated blocks gave no compiler crash or
hang, but the in-process compiler has no time limit and no report if either happens. Patch `inprocess-fuzz.patch`.

### 7. Smaller ones

- **32-bit x87, speed:** two callers that reach one x87 block at different stack depths trap on every call (1,000,000 of 1,000,000).
  Patch `x87-32bit.patch`.
- **32-bit x87 after a stepped indirect call, no FEAT_AFP:** exception flags are lost, and one form stops the VM. 30 of 30, by an unusual
  setup. Same patch.
- **32-bit code with a 0x67 prefix** (CALL rel32, JCXZ, `mov eax, fs:[disp16]`) gets #UD. Deliberate, but not in
  [the accepted deviations](../design/decisions.md#accepted-deviations-from-x86).
- **Keyboard:** after a 5 s stall with a release already owed, further releases are lost and keys stay down (unit test).

## Found by reading, not run

- **A second way to run old code** (no PCID). `reset_shadows` clears the current slot's page-table records but keeps the code TLB entries
  they protect. After a later page-table change, an ordinary CR3 reload can accept the old entries. A second address space is not needed.
  Next: a directed test beside `pcid-nonpcid-roots`; the likely fix is not to reuse that slot's saved state after such a reset.
- The check after a DMA copy into a code page misses a drain owed to another writer. Very rare; two writers must meet on one page.
- Held keys do not repeat: the viewer, the control API and the PS/2 keyboard each leave it to another layer.
- The guest's clocks fall behind by the length of a Mac sleep; re-reading the RTC does not help.
- `abort_fast` lacks the slow path's exemption after a shadow reset and could stop a healthy VM; needs a rare race.
- AVX2 gathers and masked moves on framebuffer memory stop the VM (a test pins this; not an accepted deviation).
- SATA write and flush errors are untested, and natemu prints no reason for them.
- With macOS's default limit of 256 open files, only the newest 128 compile-cache packs are read (one build here had 3,980).
- Idle VMs wake the host some hundreds of times a second (estimate).

## What the tests cover

- **Small x86 comparisons mostly skipped Tier 0**, because it declines a block that holds the test's stop address. Of 3,144 `tests/programs`
  tests, 34 ran on it entirely. With a HLT after each program 774 did, and all still passed. In `tests/faults` the number went from 789 to
  14,628; 24 of the 26 failures were the check on which compiler ran, and 2 tests that corrupt compiled code were not looked into.
- **Promoted regions:** 1,876 looped programs, 1,493 with a region installed, gave the same results with promotion on and off, and integer
  programs matched a real x86 machine. Not covered: faults in regions, several vCPUs. Patch `regions-diff.patch`.
- `region_compiles` also counts declined compiles, so a check on it alone can pass with no region.
- The race-forcing build (`io-test-hooks`) leaves out seven fast paths that users run.
- **Not read:** upstream FEX code, the viewer, firmware tables, most of `crates/qcow`. Not assessed: long sessions, disk contents after
  natemu is killed, Windows.

## Surfacing more ordering bugs

The weakness is structural but narrow: "this address runs this code" is kept in several caches, and an entry goes stale when the record
that protects it is cleared without the entry being told. The rule to review against: whoever clears an index or a record also voids what relied
on it. Cheapest first:

1. Run the existing link checker over more programs. In the saved runs of item 2's program it stopped in all 8 variants that reach the bad
   state and in none of the 10 others. Five cases use it today; none boots an OS. Its speed on a full boot is unknown.
2. Assert, where saved code-TLB entries are restored, that each is on its frame's chain and, without PCID, has a page-table record.
3. Only then, one small random multi-vCPU program (remap, switch, code write, flush, reset). Keep it only if it finds the bugs already known.

## Devices

By reading, sound for ordinary Linux and Windows guests: no lost interrupt or repeated register access was found. Open points:

- Item 5 may have a small fix: `drained()` could accept a vCPU that is away in a port or device exit, as it does a halted one. Needs a
  memory-order review.
- The Ctrl-T report shows no pending or in-service interrupts, timer deadlines, I/O APIC or serial state, so it cannot say whether natemu owes a
  hung guest an event.
- No test takes a real guest through a SATA reset or recovery.
- The DMA-into-code protocol is the most fragile part; it depends on the order of marks, posts and drains across several writers.

## Speed

Computed from stored profiles and code; no new timing run.

- **Serial console:** each polled byte waits 20 us (`TX_READY_US`): at most 0.39 s of a 1.1 s bare kernel boot, about 0.3 s of a 3.7 s Debian boot.
- **System calls:** entering and leaving the kernel is 38% of busy time in 64-bit hackbench (1 vCPU, M4, 4afc96f2). Break it down first.
- **Profiles missing on this commit:** a browser or desktop session, and Windows.
- **Not worth work:** compile speed and the shared compile lock. fexc is about 1% of busy time or less in the unsampled runs.

## Memory

One Fedora installer boot (4 GiB, 2 vCPUs) reached a 4.4 GB footprint within 102 s. At least 0.3 GB is natemu's own; the split is not known,
because memory touched only inside the VM includes natemu's tables. From size limits, natemu's own part could reach about 3.2 GiB.

- **Template pool:** up to 274 MiB; it answered 2.9% of lookups in the December 23 logs. Compare with `debug.pool.enabled=false`, then
  delete it if nothing slows down.
- **Compile-cache index:** 164 MiB for the largest build on this Mac if every pack is opened. Cap it before raising the open-file limit.
- **Store rounding:** a 4 GiB guest with 4 vCPUs reserves 450 MiB too much, mostly untouched. `stage0-lifecycle` has a fix.
- **Freed guest memory** never goes back to macOS. Free page reporting would not return Linux's file cache, so its gain is unknown.
- [The configuration guide](../guide/configuration.md) describes the store's memory wrongly: it says nothing uses the room yet.

## Around the code

- Nothing says whether an untrusted guest is supported. The compiler that reads guest code runs inside natemu, without a sandbox, and the
  mutated-block run is not known to have had memory checking on.
- No test boots Windows, and none leaves a VM running for hours.
- Problem reports do not name the natemu commit, the chip or the macOS version.
- The public repository has no licence of its own.
- `tests/fp/tests.lock` and `tests/programs/tests.lock` name a private machine's address and user, against the rule in AGENTS.md.
- The programs behind this page exist only on one Mac.

## Cleanup

- [overview.md](../design/overview.md) does not mention Tier 0 or promotion; [roadmap.md](../roadmap.md) lists both 32-bit items as open;
  [configuration.md](../guide/configuration.md) says a region threshold of 0 disables regions, which natemu refuses.
- About 170 lines of product code are unused and safe to delete, by reading.
