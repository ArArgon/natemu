# Review of `distro-boot-design.md`

December 1, 2026. Reviewer: a different model from the author's, by reading only (the design, `git diff main...HEAD --
crates/`, the code around it). Nothing was run. Line numbers are the branch's at fbc509fb.

Verdict: section 2.1 (virtio) is right as written. Section 2.2 works for the Linux flows it was tested with; two points
of the proposed-changes list cannot be carried out as written (B1, B2), and the rest are narrow races and state gaps
with cheap fixes. A simpler shape for the re-arm is in "Alternatives".

## Blocking

**B1. Proposal 1's second option and proposal 4's tests do not fit the program driver.**
`crates/driver/src/drivers/program.rs:517, 2446` set only `state.mailbox`; `rearm`, `rearm_cr3` and `rearm_gdt` are set
only by `crates/host/src/linux.rs:754`. So under a program-driver case (`tests/system`, where proposal 4 puts the new
K1-style cases) `watch` is always false and none of the listed cases (re-wake, Test, NMI and INIT during the wait) can
exercise the path. Deriving CR3 and the GDT from the loader's constants (`PAGE_TABLES`, `AP_GDT`) makes it worse: a
driver `mailbox` section builds its wake state from its own base (`boot::ap_wake(base)`, boot.rs:450), so a re-wake
would load page tables and a GDT that the test never placed.
Fix: the host (loader and program driver alike) writes the whole first-wake `Cpu` image, the one it already puts in
the AP's bank, to a record beside the MSRs, with the mailbox address; `rewake` copies it. That is proposal 1's first
option and it also settles proposal 2 (no selectors or descriptors written out in the resident) and N3.

**B2. The design and the model text say "an AP the mailbox woke"; the code watches every AP.**
`linux.rs:754` sets `rearm` for every AP of a mailbox machine and `startup::reset` (startup.rs:92) clears `mailbox` but
not `rearm`. An AP started by INIT/SIPI (every kernel before 6.0 on the default machine), or one that took an INIT
later, also takes a Wakeup and acknowledges a Test when it halts with IF = 0. Proposal 4's model sentence ("ignored
unless the AP is halted with IF = 0 after its first wakeup") would then disagree with the resident, and its negative
controls would be written against the wrong rule.
Fix: decide, then say it in one place. I recommend the code's behaviour (any AP halted with IF = 0 in a translated
mode): it is what makes a kexec from an INIT/SIPI kernel into a mailbox kernel work, and the page is ACPI NVS, so no
OS writes it by accident. The model and the deviation entry then say "any AP", and a case covers SIPI start, HLT with
IF = 0, Wakeup.

## Non-blocking

**N1. The acknowledgement is a blind 16-bit store** (`events.rs` `rearm_command`, the `2 =>` arm; `rewake`'s last
lines; also `wait_mailbox`). Linux's `acpi_mp_cpu_die` gives a Test one second, then goes on. If the AP's vCPU thread
is descheduled between its load of the head and its store (or sits in `mark`'s shootdown wait), the BSP may by then
have written the next command (a Wakeup for another CPU), and the late store of 0 erases it: the BSP reads that as an
acknowledgement and waits for a CPU that never starts. Fix: acknowledge with a compare-exchange of the 64-bit head
(`head` to `head & !0xffff`); on failure read again.

**N2. A Wakeup written just before the writer halts can be lost to the host's end rule** (`park`, the `watch` block
before `halted.store`). `wait_mailbox` reads `end` first and the mailbox after it, so a command written before the
decision to end is served. `park` reads the mailbox, publishes `halted`, then reads `end` and looks again only with
`next`. A guest that writes Wakeup and halts at once (Linux spins, so not Linux) can end as all-halted with the
command unserved. Fix: after `end` is seen, run the mark-and-read once more, as `next` is. "The host's end rule is
unchanged" in section 2.2 is true only with this.

**N3. `rewake`'s state is INIT's plus an overlay, not the first wake's.** `power_on::init` keeps the x87/SSE state,
XCR0 and every MSR; the first wake has power-on values for all of them, and FS/GS, DR, LDTR and TR from the loader's
record. `rewake` also drops CR0.CD/NW that `init` just kept. Linux sets everything it uses, so no failure is known,
but a second OS (kexec) inherits the first one's XCR0, PAT, LSTAR, KERNEL_GS_BASE and x2APIC enable where the first
wake's table says firmware state. Fix: B1's stored image; state which MSRs are kept, and model it.

**N4. `rewake` runs inside the HLT step, not at a boundary.** INIT, which does the same reset, is only found in
`park` and taken by `take` (events.rs:129) at the boundary. `rewake` calls `startup::reset` and `tlb(s, true)` from
inside `park`, under `step`'s `system::HLT` arm (execution.rs:4612), then returns into the step's tail. It passes
today; it is a second context for a global flush and a full state replacement that nothing else uses. See A1.

**N5. An NMI or interrupt reaches a CPU the firmware holds.** In the version-1 stub the CPU is on Linux's identity
map with Linux's IDT base (a kernel virtual address). `next` is looked at before the mailbox, so an NMI sent to a
parked AP is delivered through that IDT: page fault, double fault, shutdown. In the first wait (`wait_mailbox`) the
same NMI stays pending until after the wakeup. Linux masks offline CPUs out of its NMI broadcasts, so this is an edge
(a crash-dump shootdown by shorthand). A2 removes it.

**N6. `wait_mailbox` does not acknowledge Test.** An AP never woken is also in the firmware's hands. Linux only
tests CPUs it offlined, so nothing fails; check ACPI 6.6's wording and acknowledge there too if it says "any AP the
firmware holds". With N1's fix this is two lines.

**N7. The BSP has no re-arm state** (`v > 0` only). A kexec started on an AP parks vCPU 0 in the stub for good.
Linux migrates to CPU 0 before kexec, so it is not reached today; the deviation entry should say it.

**Checked and found right.**
- Version-1 entry: type 0x10, length 24, version u16 = 1, reserved u32, mailbox u64, reset vector u64 matches Linux's
  `acpi_madt_multiproc_wakeup`; 6.0 to 6.10 accept a longer entry (`BAD_MADT_ENTRY` checks length below `sizeof`).
- Stub `fa f4 eb fd`: the jump lands on the HLT.
- `PAGE_TABLES` is e820-reserved and `AP_GDT`/`AP_RESET` are NVS, so the wake state survives the OS.
- Mark, then read, then re-mark after the Test acknowledgement loses no store; another APIC ID is ignored; an INIT
  wins over a Wakeup and leaves it unacknowledged (consistent with the first wait).
- A stale Wakeup restarting a CPU wrongly needs an OS that wrote Wakeup for a CPU it believed offline and then left
  it unacknowledged; panic, `stop_this_cpu` and shutdown write nothing, so they stay parked.

**virtio (2.1): no defect found.**
- `write_status` runs under the state lock and is deferred behind a closing reset (`mod.rs:1354`), so `went_live`
  cannot race one; a deferred DRIVER_OK runs `went_live` when it is applied.
- `old & DRIVER_OK == 0` makes it once per incarnation; FAILED or NEEDS_RESET in the same state skips it.
- A queue not ready is refused by `accepting`.
- Gates: `notified` is set under the lock and the gates are republished when the lock drops; a lock-free kick that
  saw the old gate takes the locked path, and a second notification of a notified queue is idempotent.
- RX: `rx_kicked` set here is cleared at the next admission, `rx_starved` is already false after a reset. Block,
  entropy and a model's DeviceReads queue return `Empty` for a queue with no chain.
- One visible change: a queue enabled with rings outside RAM now fails the device at DRIVER_OK (`check_rings`), not
  at its first kick. The spec allows it; say it in the commit.
- Not covered: a queue made ready after DRIVER_OK with buffers already in it. Linux does not do that.

## Alternatives

**A1. Make the re-wake an event, taken where INIT is taken (recommended).** `park` only detects: when `watch` finds a
Wakeup it stores the cached vector in the state and breaks. `next` reports `Next::Rewake` (after INIT, before NMI) and
`take` performs it beside `Next::Init`: one place for priority against INIT and NMI, the reset and the flush run at
a boundary as INIT's do, the model gains one event kind. The Test acknowledgement stays in `park`.

**A2. A firmware hand-back for version 1, the IF = 0 rule only for 6.0 to 6.10.** The stub's first instruction tells
natemu the CPU is back (a write to a natemu port, or the resident recognising a fetch at `AP_RESET`), and the
resident puts the vCPU in the existing `wait_mailbox` state (`s.mailbox = gpa`, the stored first-wake image in the
bank), which then also acknowledges Test. Version 1 is then the specified protocol with no heuristic: events stay
pending (N5 gone), the state is the first wake's (N3 gone), `park` is untouched for these kernels. The "HLT with
IF = 0" rule remains only as the documented deviation for 6.0 to 6.10, which have no hand-back, and can be dropped
with them.

**A3. No re-arm: default `machine.mailbox = false`.** Section 1 says every kernel passed with INIT/SIPI from the
start, as on KVM and TCG, and M3 (UEFI) and M4 (Windows) need INIT/SIPI anyway. With the default off, version 1 plus
A2 covers 6.11 and later for those who turn the mailbox on, 6.0 to 6.10 with the mailbox are a documented limit, and
`park`, `State` and the model stay as they are on `main`. What it costs is whatever the mailbox bought (the 16-bit
trampoline through the boot interpreter on every AP start); the design should put that number, from a bench case,
beside the owner's decision in 2.3.

**A4. If the prototype's shape is kept:** B1's record, N1 and N2, and B2 decided, are the minimum.

## Editorial

- `acpi.rs` builds the MADT with table revision 6; ACPI 6.6's MADT revision is 7. Linux does not check.
- Section 2.2 should say the stub's `CLI` is redundant after Linux's `play_dead_common` and why it is kept.
