//! Test driver: run x86-64 program descriptions in the VM, one per vCPU.
//!
//! Fixture setup (owned here, not by the emulator): user-mode 4-level page
//! tables mapping exactly the pages of the code and the memory regions, the
//! bytes, and the initial architectural state. A vCPU's program ends where the
//! body holding its start RIP ends: that RIP is its stop address. Prints the final
//! state as JSON. An optional block size limit makes every program run as several blocks;
//! `--code-cache BYTES` sets each code cache's capacity and `debug.run.watchdog`
//! (seconds, fractions allowed, else 10 s) sets the watchdog. The launch (`--config FILE`, `--set KEY=VALUE`; natemu's format,
//! [`PROGRAM_USES`] the keys read) gives the rest: M1's `machine.ram` is the VM's installed guest RAM (a 2 MiB multiple;
//! default 2 GiB), `machine.shadow_pool_pages`, `machine.shared_code_mib`, `engine.fp`, `engine.speculation_barriers`
//! (off by default) and the debug settings (the template pool off unless `debug.pool.enabled` is given).
//! `--place GPA` is the guest-physical page the driver places
//! tables and pages from, upwards (default 0x1000). After the run each vCPU's cache link points are
//! self-checked ([`execution::check_links`]). Run-time defence checks, which corrupt what admission or the resident
//! would never produce, on vCPU `--tamper-vcpu V` (default 0): `--forge-exit` makes every literal exit move another RIP than its link
//! point's target into x0, the last word of its move altered (the resident refuses the reply: `bad_reply`); `--tamper KIND` corrupts the cache when the
//! next block will not fit (KIND `offset`: a link point outside the code, so the reply is refused); `--tamper-after
//! KIND` corrupts after the run, and the host's self-check must refuse (`links_check`; KIND `word`: a linked word of a
//! link point made `b .`, a link to nothing; `probe-adr`: a split block's probing stub's
//! `adr`, re-pointed at its hot copy, aimed one word further; a link word has no run-time tamper since U3: nothing
//! reads one back before a flush); `--forge-stop` writes the stop word (`exec::STOP_WORD`) over the first
//! block's entry, a stop nobody armed (the resident must halt: `bad_stop`); `--forge-entry W[,W..]` writes those A64
//! words there instead (generated code runs at EL0, so a system instruction must halt `trapped` and an access to the
//! private window `private_access`); `--tamper target` changes a link point's target alone (its move unchanged: the reply
//! is refused, `bad_reply`); `--tamper dispatch` names the
//! first block's entry as its computed exit (the reply is refused: `bad_reply`); `--tamper system` makes the first system reply's decode malformed (the resident
//! must refuse it: `bad_reply`); `--tamper next-page` answers a block request with [`exec::REPLY_NEXT_PAGE`] twice (the
//! second after the next page was walked: `bad_reply`); `--tamper site` moves the native offsets of the first block with
//! a load or store site off the instruction grid (its first abort is at no site: `unknown_abort`), `--tamper site-kind`
//! makes its load and store sites claim to be guard stubs (a data abort there: `site_mismatch`); `--tamper mmio` makes the first
//! completed device access's reply status unknown (`bad_reply`, nothing committed). Containment:
//! `--ignore-kicks` leaves the vCPU's doorbells disabled and its watchdog off (it never stops or drains while in linked
//! code, a peer that never answers, so a peer waiting for its shadow reset is contained by that peer's watchdog);
//! `--kill-compiler N` kills its `fexc --serve` before the request after its first N
//! (the run fails with the server's exit), `--stall-compiler N` stops it there (SIGSTOP: alive, never answering; the
//! request's deadline, `--compile-deadline-ms`, default 30 s, kills it and fails the run). Each run ends with a `teardown:` line on stderr, written after the VM is
//! destroyed, success or failure: vCPUs joined and destroyed, the VM's destroy status, and whether any child process
//! (compile server) is left, alive or unreaped.
//!
//! L3: the VM has COM1, a 16550A UART at ports 3F8H-3FFH (`uart::Uart`), and no other port device. An unassigned port
//! reads all-ones at its width and ignores writes; an unassigned page is shadowed read-only onto the all-ones page at its
//! first read (every read form then runs natively) and ignores MOV stores; `--strict-unassigned` makes such accesses typed
//! stops (`unsupported_port`; `unsupported_mmio` status `unassigned`). `--device-at GPA` (repeatable) registers a test
//! device (`test_devices::TestDevice`) at that page, outside guest RAM, as an `mmio` item does without mapping it. Once any port
//! access, unassigned-page access or UART output happened, the output gains `ports` (per port touched: reads, writes,
//! unassigned), `unassigned_pages` (per page: reads = shadow fills, writes) and `uart` (the bytes transmitted, hex).
//!
//! Mapped device memory (docs/restructure/mapped-device-memory-plan.md): `--mapped-at GPA,LEN` (repeatable, in table
//! order) gives the VM a region of LEN bytes (a power of two, 2 MiB to 256 MiB; `natemu::pci::DeviceMemory`) enabled at
//! guest-physical GPA (page-aligned, below 4 GiB, outside RAM, the firmware image and legacy ROM, the driver's device pages
//! and the control page; regions may overlap each other: the lowest-numbered wins, and may cover the xAPIC page: the
//! APIC wins), its table entries published
//! before any vCPU runs; `--mapped-control-at GPA` registers region 0's control page (`test_devices::MappedControl`: `MOVE`
//! at +0, a new base for region 0 or 0 to disable it, published from the handler; `SUM` at +8, `FILL` at +16). The output
//! gains `mapped` (per region: `base` and `enabled` as the table holds them at the end, `len`, `accesses`, the [reads,
//! writes] of its initial range that reached the host, `sum`, its words' sum through a second mapping, `words`, its first
//! nonzero words as [offset, value], `publishes`, the `MOVE`s published, and `halted_at_publish`, the vCPUs parked in a HLT at the last one) and per vCPU `mapped_installs` (shadows
//! installed onto regions) and `remaps` (remap shootdowns run). `--mapped-hold SIG,ACK,GO,DONE` (io-test-hooks build): when
//! the guest stores 1 at SIG the driver arms vCPU 1's `MAPPED_BEFORE_INSTALL` hold and stores 1 at ACK; once vCPU 1 is
//! held there (after its table read, before its install) it stores 1 at GO, waits for the control page's publish and then
//! up to 300 ms for the guest's 1 at DONE, and releases; it writes one `mapped-hold:` line (`done_before_release`: DONE was
//! stored while vCPU 1 was still held).
//!
//! L4a: the VM has the I/O APIC at 0xFEC00000 and the 8259 pair with its ELCR (`irq`), the UART's IRQ4 wired into both.
//! `--irq-source PORT` registers the asynchronous test source (`test_devices::TestSource`) on PORT..PORT+7: a 32-bit OUT at PORT
//! asks a host thread to pulse (bit 8 clear) or assert (bit 8 set) line bits 7:0 after bits 31:16 microseconds, an OUT at
//! PORT+4 deasserts a line at once; a request vetoes ending halted vCPUs until it fired (`--irq-source-no-veto`: not, the
//! negative control of that rule).
//!
//! L4b/L5: the PIT, the RTC and the ACPI PM block (`clock::install`); `--lost-ticks pit=reinject|discard,rtc=..,lapic=..`
//! sets the lost-tick policies of the periodic sources (default `clock::LostTicks::DEFAULT`: PIT reinject, RTC and LAPIC
//! discard).
//!
//! X2: with `--kick-events E[,E..]` (vectors 16..255 or `nmi`) each kick first posts one of them, chosen at random, so
//! events arrive at random times. A halted vCPU (HLT) can be woken only by an event: once every kicker has ended and
//! every vCPU is halted or ended, the driver asks each halted one to end (`stop` `resident`, reason `halted`).
//!
//! Precise stops: `--kick-vcpu V` (repeatable) runs a host kicker thread per listed vCPU that rings its doorbell
//! `--kicks M` times (default 10,000), each after the previous kick was acknowledged and a stop taken (or the vCPU ended) and
//! `--kick-every-us P` (default 0) more, plus a random 0..`--kick-jitter-us J` (default 0); kicks while the vCPU is in the host or the resident are part of the stream.
//! Each vCPU's output has its `kicks` accounting: host kicks issued (of which found it in the host), its doorbell still
//! pending at its end, the resident's doorbells (IRQs, of which SGIs from peers, and those merged into a stop already wanted),
//! its stops by place (at a block entry, in the dispatcher or L1, at an exit, at a resident entry), SGIs it sent,
//! the mean acknowledge (IAR to EOI) and SGI send costs, and the latencies from each ring to the resident's stop.
//!
//! vCPUs run concurrently over shared guest RAM, each until its own stop. A vCPU that stops for any other reason than
//! reaching its end, a guest fault, code it cannot compile, a split lock or a refused device access (`unsupported_atomic`,
//! `unsupported_mmio`: precise stops before the instruction, like a guest fault) cancels the others (another resident halt, the watchdog).
//! The end rule's stops (`halted`, `wait_for_sipi`) are each vCPU's own end too. `--entry-ends` (test only, M2 Part 2):
//! a stop at the boot-time interpreter's entry (`unsupported_mode` or `unsupported_code_mode` with the vCPU in a state only
//! the interpreter runs, `Cpu::interpreted_mode`: the stop it makes with `debug.translation.interpreter = false`) is the
//! vCPU's own end as well, so every AP a SIPI started reports its start state while the others run on.
//!
//! M2 Part 2: a vCPU of a `wait-for-sipi` section, one with INIT or SIPI state in its pending word at the end, and one
//! that ended in a state the interpreter runs, gains `startup`: its pending word as its run ended (`pending`: NMI 1, INIT
//! 2, wait-for-SIPI 4, SIPI latched 8, the vector in bits 15:8) and at the run's end (`pending_after`: IPIs sent to it
//! since), where it waited (`waiting`: `sipi`, `mailbox`, `halted`, or null), its
//! IRR (`irr`, four words), and its final `cs` (selector), `cs_base`, `rip`, `rflags`, `cr0`, `efer`, `edx`.
//!
//! Description (text, one item per line). State items: rip ADDR | rflags VALUE | gpr V0 .. V15
//!   | cpl 0|3 (default 3) | wp 0|1 (CR0.WP, default 1) | smep 0|1 (CR4.SMEP, default 0) | nxe 0|1 (EFER.NXE, default 1)
//!   | fsbase ADDR | gsbase ADDR (FS.base, GS.base, default 0, canonical; no x86 instruction changes them yet)
//!   | sse 0|1 (CR4.OSFXSR and OSXMMEXCPT, default 0) | xmm N LO HI (XMMn's quadwords) | mxcsr VALUE (default 0x1f80; I5c:
//!     any masks) (I5a; the report lists `xmm` as 32 quadwords and `mxcsr`) | ne 0|1 (I5c: CR0.NE, x87 errors as #MF, as
//!     Linux sets it; default 0)
//!   | xcr0 1|3|7 (I5b: CR4.OSXSAVE set and XCR0 this value, as Linux leaves user mode; default OSXSAVE clear, XCR0 1)
//!   | switch ADDR 0|3 (repeatable: the one-byte instruction at ADDR, a `nop`, runs as a change of the CPL to the value,
//!     the resident's general CPL change; no x86 instruction changes the CPL yet. Blocks end before it.)
//!   | if 0|1 (RFLAGS.IF at the start, default 1; RFLAGS is the `rflags` value with bit 1 and this)
//!   | mailbox GPA (X4: the vCPU starts as an AP waiting on the ACPI wakeup mailbox at guest-physical GPA, page-aligned;
//!     its state is the firmware's wake state (`boot::ap_wake`: CPL 0, IF = 0, EFER.NXE, no IDT, GPRs 0) over the
//!     section's paging and segments, RIP replaced by the mailbox's wakeup vector when a Wakeup command
//!     for its APIC ID (its vCPU number) arrives; the report's `stats.mailbox` is [GPA still waited on (0: woken),
//!     sleeps while waiting, the guest TSC at the acknowledgement or 0, us spent marking the page])
//!   | wait-for-sipi (M2 Part 2: the vCPU starts as an AP the firmware did not start, in the wait-for-SIPI state: the SDM's
//!     power-on state (`natemu_abi::power_on::power_on`), the local APIC at its reset values (software disabled),
//!     published as waiting before any vCPU runs (`execution::wait_for_sipi`); every other state item and code of its own
//!     are refused, and so is the item on vCPU 0. A SIPI starts it at the SIPI's state (CS VV00H, base VV000H, IP 0),
//!     which the boot-time interpreter runs; ended by the end rule while it still waits, its stop is `resident`
//!     `wait_for_sipi`)
//!   | svr VALUE (X3: the local APIC's spurious-interrupt vector register at the start, default its reset value 0xff,
//!     software disabled; e.g. 0x1ff lets `post` items reach the core without guest APIC set-up)
//!   | post ADDR VECTOR | nmi ADDR | init ADDR (X2 event sources, repeatable: the one-byte instruction at ADDR, a `nop`,
//!     makes the host post the external interrupt VECTOR (16..255), an NMI or (M2 Part 2) an INIT into the vCPU's event
//!     record and ring its doorbell; the vCPU takes it when eligible. Blocks end before it. In interpreted code the
//!     instruction at ADDR is decoded and runs as itself, the event posted when the interpreter asks for its decode,
//!     after its boundary's own look at events: so the boundary after that instruction is the first to see it.)
//! CR0 is PE, ET, PG and WP as set, CR4 PAE and SMEP as set, EFER LME, LMA and NXE as set; CPL0 code may change them
//! with system instructions (the resident's transactions).
//! Address-space items: code HEX (a body at the section's rip) | body ADDR HEX | memory ADDR HEX
//!   | identity   (every page maps to the guest-physical page of its own address, inside guest RAM, outside the legacy hole; no `large`)
//!   | region ADDR SIZE   (zero-filled writable pages covering the byte range; eager: guest RAM bounds the total)
//!   | large ADDR   (the 2 MiB-aligned range holding ADDR is one present 2 MiB leaf (PDE with PS), writable if any page
//!     of the space in it is, not executable unless one is code; at most one per run: guest RAM holds one such frame)
//!   | unmap ADDR | readonly ADDR   (mutations: clear P or R/W in the leaf entry of ADDR's page after setup)
//!   | mmio ADDR GPA [unassigned]   (M3: ADDR's page maps the guest-physical page GPA, above guest RAM or in the legacy hole, writable, not
//!     executable, where the driver registers a test device (`test_devices::TestDevice`, one per distinct GPA; none with
//!     `unassigned`: the unassigned rule then answers, L3); `memory` items on that page preload
//!     its bytes and are reported from it; the mutations below apply to it. The output gains `devices` (each test
//!     device's per-vCPU reads and writes, order errors and access log) and per vCPU `mmio` (device accesses completed,
//!     the last status: `done` or the refusal). In identity spaces, only identical ADDR/GPA with `unassigned` is allowed.)
//!   | entry ADDR LEVEL set|clear BITS   (mutation: set or clear BITS in the paging-structure entry of ADDR's walk at
//!     LEVEL, 4 = PML4E .. 1 = PTE, after setup; mutations apply in order, and the levels above must be present).
//! Every entry is present and user; leaves of code pages are read-only and executable, the others writable and
//! (with NXE) not executable; the space's tables follow the NXE of the first vCPU using it.
//! The resident's walker refuses what it does not model (a refusal is a halt, never a wrong result): PS in a PML4E/PDPTE is
//! reserved (no 1 GiB pages); the A bit of a non-leaf entry is set but never compared. PWT, PCD and PAT bits (entry bits
//! 3, 4; bit 7 of a PTE; bit 12 of a 2 MiB leaf) select the page's memory type (M2); UC RAM's accesses run their instruction alone
//! (strong ordering), and the output's `memory_types` counts data shadows by type, `uncached` the UC accesses.
//!
//! Machine descriptions (M2 Part 2, the boot-time interpreter's per-instruction cases, docs/dev/interp-cases.md):
//! a line `machine` makes the whole description set each vCPU's architectural state directly, in any mode, with no
//! fixture of the driver's (no page tables, logging IDT, GDT or TSS, nothing derived): each section starts in the SDM's
//! power-on state (`natemu_abi::power_on::power_on`: CS F000H base FFFF0000H, EIP FFF0H, CR0 60000010H, EDX the
//! signature), which these items change: `rip EIP` (CS-relative), `rflags VALUE` (as given; bit 1 set), `gpr V0 .. V15`,
//! `cpl 0|3`, `xmm`, `mxcsr`, `svr`, `post`, `nmi`, `init` as above; `cr0 V`, `cr3 V`, `cr4 V`, `efer V` (as given, LMA included); `seg
//! es|cs|ss|ds|fs|gs SEL BASE LIMIT ATTR` (the register with its hidden part: `exec::Segment`'s attributes, descriptor
//! bits 47:40 in 7:0 and 55:52 in 15:12; the byte-granular limit); `gdtr BASE LIMIT`, `idtr BASE LIMIT`; `stop LINEAR`
//! (repeatable: the run ends when the vCPU is about to execute that linear address, stop ids 0.. in order, the first
//! instruction included); `window GPA LEN` (repeatable; LEN in hex, as every number here: bytes read back at the end).
//! The only address-space items are `memory GPA HEX`, bytes written at that guest-physical address (inside guest RAM;
//! code is memory too), and (M2 Part 2, docs/restructure/firmware-mode.md) `firmware HEX`, once, before the first `cpu`
//! line: a firmware image (whole 4 KiB pages) at guest-physical [4 GiB - its size, 4 GiB), read and fetched as RAM, its
//! stores dropped (the backing as the firmware boot mode's, `execution::prepare_with_firmware`; the MSRs stay the
//! firmware's, below), and (platform-devices plan, SMBIOS) `legacy_rom GPA HEX`, once, before the first `cpu` line, not with
//! `firmware`: bytes at GPA in the legacy hole, the whole pages they touch a read-only legacy ROM range
//! (`execution::Backing::write_legacy_rom`: read as memory, stores dropped, never fetched), as a direct boot's SMBIOS
//! entry point page. LDTR and TR are the reset values, DR0-DR7 too, FCW 0040H as the SDM says (QEMU and KVM start
//! with 037FH; no first-version instruction reads it; the rest of the x87 state, in the guest-state page, is FNINIT's).
//! The MSRs are the firmware's, as for every driver-started vCPU (`execution::set_cpu`: `reset_msrs`, the MTRRs on),
//! not power-on's (`cpu::power_on_msrs`). The vCPU's output gains `machine`: the fields `tests/interp/interp_rig.py`'s `fields()`
//! reads from its capture record, `stop` (the id of the stop reached, null when the run ended otherwise:
//! then `stop` and `reason` say why), `eax`..`edi` (the low 32 bits), `eflags`, `es`..`gs` (selectors), `cr0`, `cr3`,
//! `cr4` (low 32 bits), `efer`, `gdtr` and `idtr` ([limit, low 32 bits of the base]) and `window0`.. (hex). A stop is
//! answered at a translation request for its address (`execution::Hook::at`; blocks end before it): in 64-bit code the
//! address is RIP; interpreted code (16-bit and 32-bit modes, which the resident does not run yet: today `start()` halts
//! on such a state) must ask the hook the same way with CS.base + EIP before it decodes there.
//!
//! Without `cpu` lines the description is one program on one vCPU (output: one state object). Each `cpu` line starts
//! the next vCPU's section (vCPUs 0.., output `{"cpus": [...]}`); address-space items before the first `cpu` line
//! form the shared address space, which a section uses unless it has address-space items of its own (then it gets
//! its own tables and guest-physical pages, disjoint from every other space's).
use super::super::*;
use super::test_devices::TestDevice;
use crate::devices::Devices;
use crate::execution::{self, Area, Compiler, Stop};
use crate::owners;
use natemu::report::{Hex, Members, hexes};
use natemu_abi::execution::{self as exec, Cpu, State, cache};
use natemu_abi::guest_memory::GuestRam;
use natemu_abi::paging::Fault;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
#[path = "program_flush.rs"]
mod program_flush;
#[path = "program_io_stress.rs"]
mod program_io_stress;
#[path = "program_net.rs"]
mod program_net;
#[path = "program_pending.rs"]
mod program_pending;
#[path = "program_quiet.rs"]
mod program_quiet;
#[path = "program_s3b.rs"]
mod program_s3b;

/// One address space's contents.
#[derive(Default, Debug, PartialEq)]
struct Space {
    /// Code bytes at an address (`None`: at the section's rip).
    bodies: Vec<(Option<u64>, Vec<u8>)>,
    memory: Vec<(u64, Vec<u8>)>,
    /// Zero-filled writable ranges (address, length).
    regions: Vec<(u64, u64)>,
    /// 2 MiB-aligned linear ranges mapped by one PDE leaf.
    large: Vec<u64>,
    /// Entry mutations after setup, in order.
    edits: Vec<Edit>,
    /// Pages map to the guest-physical page of the same address.
    identity: bool,
    /// M3: (linear page, device page, a test device there) of `mmio` items.
    mmio: Vec<(u64, u64, bool)>,
    /// The shared firmware image (`firmware HEX`; empty: none).
    firmware: Vec<u8>,
    /// The shared legacy ROM bytes and their address (`legacy_rom GPA HEX`; `None`: none).
    legacy_rom: Option<(u64, Vec<u8>)>,
}
/// Set, then clear, bits of the entry at `level` (`None`: the leaf) of `va`'s walk.
#[derive(Debug, PartialEq)]
struct Edit {
    va: u64,
    level: Option<u32>,
    set: u64,
    clear: u64,
}
/// One vCPU's initial state and the address space it runs in (an index into `Description::spaces`).
#[derive(Debug, PartialEq)]
struct Section {
    rip: u64,
    rflags: u64,
    gpr: [u64; 16],
    cpl: u64,
    wp: bool,
    smep: bool,
    nxe: bool,
    fs_base: u64,
    gs_base: u64,
    /// I5a: CR4.OSFXSR and OSXMMEXCPT (SSE enabled, as Linux sets them), the XMM registers and MXCSR.
    sse: bool,
    /// S3: CR4.FSGSBASE (RDFSBASE..WRGSBASE enabled, as Linux sets it).
    fsgsbase: bool,
    /// I5c: CR0.NE.
    ne: bool,
    xmm: [[u64; 2]; 16],
    mxcsr: u64,
    /// I5b: XCR0 with CR4.OSXSAVE, or 0 (OSXSAVE clear, XCR0 at reset).
    xcr0: u64,
    space: usize,
    /// `switch` items: (RIP, CPL).
    switches: Vec<(u64, u64)>,
    /// `post`/`nmi`/`init` items (X2 event sources): (RIP, vector, `execution::NMI` or `execution::INIT`).
    posts: Vec<(u64, u64)>,
    /// RFLAGS.IF at the start (`if 0|1`, default 1).
    interrupts: bool,
    /// X3: the local APIC's SVR at the start (`svr VALUE`, default the reset value 0xff: software disabled).
    svr: u64,
    /// X4: the guest-physical ACPI mailbox the vCPU waits on before it runs (`mailbox GPA`), else 0.
    mailbox: u64,
    /// A `machine` description's state: set as given, no driver fixture (module doc).
    machine: Option<MachineState>,
    /// M2 Part 2: the vCPU starts waiting for a SIPI (`wait-for-sipi`, module doc).
    wait_sipi: bool,
    /// Start at CPL 3 in 32-bit compatibility mode (flat 32-bit CS 0x23 and flat DS/ES/SS 0x1b).
    compat32: bool,
}
/// M2 Part 2: a `machine` section's control registers, segments, tables, stops and windows (module doc).
#[derive(Debug, PartialEq, Clone)]
struct MachineState {
    cr0: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
    seg: [exec::Segment; 6],
    gdtr: exec::Table,
    idtr: exec::Table,
    /// Linear addresses where the run ends (`stop` items; the id is the index).
    stops: Vec<u64>,
    /// Guest-physical (address, length) read back at the end (`window` items).
    windows: Vec<(u64, u64)>,
}
impl MachineState {
    /// The power-on state's (`natemu_abi::power_on`), and that state.
    fn power_on() -> (Self, Cpu) {
        let mut c = Cpu {
            gpr: [0; 16],
            rip: 0,
            rflags: 2,
            cr0: 0,
            cr3: 0,
            cr4: 0,
            efer: 0,
            cpl: 0,
            cr2: 0,
            cr8: 0,
            dr: exec::DR_RESET,
            seg: [exec::Segment::NULL; 6],
            ldtr: exec::LDTR_RESET,
            tr: exec::TR_RESET,
            gdtr: exec::TABLE_RESET,
            idtr: exec::TABLE_RESET,
            mov_ss: 0,
            xmm: [[0; 2]; 16],
            mxcsr: exec::MXCSR_RESET,
            fcw: exec::FCW_INIT,
            xcr0: natemu_abi::cpu_profile::XCR0_RESET,
            no_afp: 0,
            accurate_fp: 0,
            stack_traps: 0,
        };
        natemu_abi::power_on::power_on(&mut c);
        let m = MachineState {
            cr0: c.cr0,
            cr3: c.cr3,
            cr4: c.cr4,
            efer: c.efer,
            seg: c.seg,
            gdtr: c.gdtr,
            idtr: c.idtr,
            stops: vec![],
            windows: vec![],
        };
        (m, c)
    }
    /// The vCPU's state: the power-on state with the section's and this machine state's items.
    fn cpu(&self, c: &Section) -> Cpu {
        let (_, mut cpu) = MachineState::power_on();
        (cpu.gpr, cpu.rip, cpu.rflags, cpu.cpl) = (c.gpr, c.rip, c.rflags | 2, c.cpl);
        (cpu.xmm, cpu.mxcsr) = (c.xmm, c.mxcsr);
        (cpu.cr0, cpu.cr3, cpu.cr4, cpu.efer) = (self.cr0, self.cr3, self.cr4, self.efer);
        (cpu.seg, cpu.gdtr, cpu.idtr) = (self.seg, self.gdtr, self.idtr);
        cpu
    }
}
/// [`Stop::Hooked`]'s code for a machine description's stop `id`: this | id.
const STOPPED: u32 = 1 << 31;
#[derive(Debug, PartialEq)]
struct Description {
    /// Space 0 is the shared one.
    spaces: Vec<Space>,
    cpus: Vec<Section>,
    /// Written with `cpu` lines.
    sections: bool,
    /// A `machine` description (module doc).
    machine: bool,
}

fn number(text: &str) -> Result<u64> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    u64::from_str_radix(digits, 16).map_err(|_| format!("bad number {text}"))
}
/// `--mapped-at GPA,LEN` (hex).
fn mapped_at(text: &str) -> Result<(u64, u64)> {
    let (gpa, len) = text.split_once(',').ok_or(format!("{text}: GPA,LEN"))?;
    Ok((number(gpa)?, number(len)?))
}
fn hex(text: &str) -> Result<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(text.get(i..i + 2).ok_or("odd hex")?, 16)
                .map_err(|_| "bad hex".into())
        })
        .collect()
}
fn parse(text: &str) -> Result<Description> {
    let machine = text.lines().any(|l| l.trim() == "machine");
    let read = if machine { machine_items } else { items };
    let mut chunks = vec![vec![]];
    for line in text
        .lines()
        .filter(|l| !l.trim().is_empty() && l.trim() != "machine")
    {
        match line.split_whitespace().collect::<Vec<_>>()[..] {
            ["cpu"] => chunks.push(vec![]),
            _ => chunks.last_mut().unwrap().push(line),
        }
    }
    let (reset, on) = MachineState::power_on();
    let new = |space| Section {
        rip: if machine { on.rip } else { 0 },
        rflags: if machine { on.rflags } else { 0 },
        gpr: if machine { on.gpr } else { [0; 16] },
        cpl: if machine { 0 } else { 3 },
        wp: true,
        smep: false,
        nxe: true,
        fs_base: 0,
        gs_base: 0,
        sse: false,
        fsgsbase: false,
        ne: false,
        xmm: [[0; 2]; 16],
        mxcsr: exec::MXCSR_RESET,
        xcr0: 0,
        space,
        switches: vec![],
        posts: vec![],
        interrupts: true,
        svr: natemu_abi::lapic::SVR_RESET,
        mailbox: 0,
        machine: machine.then(|| reset.clone()),
        wait_sipi: false,
        compat32: false,
    };
    let mut d = Description {
        spaces: vec![Space::default()],
        cpus: vec![],
        sections: chunks.len() > 1,
        machine,
    };
    if d.sections {
        read(&chunks[0], &mut d.spaces[0], None)?;
        if d.spaces[0].bodies.iter().any(|(at, _)| at.is_none()) {
            return Err("code in the shared space: write it as body ADDR HEX".into());
        }
        for chunk in &chunks[1..] {
            let (mut own, mut cpu) = (Space::default(), new(0));
            read(chunk, &mut own, Some(&mut cpu))?;
            if own != Space::default() {
                cpu.space = d.spaces.len();
                d.spaces.push(own);
            }
            d.cpus.push(cpu);
        }
    } else {
        let mut cpu = new(0);
        read(&chunks[0], &mut d.spaces[0], Some(&mut cpu))?;
        d.cpus.push(cpu);
    }
    for (v, c) in d.cpus.iter().enumerate() {
        if c.wait_sipi {
            // Its state is the power-on state, its code what a SIPI starts: nothing of a running section's.
            let alone = Section {
                wait_sipi: true,
                ..new(0)
            };
            if v == 0 || machine || *c != alone {
                return Err(format!(
                    "cpu {v}: wait-for-sipi with other items, its own space, on vCPU 0 or in a machine description"
                ));
            }
        } else if !machine && bodies(&d.spaces[c.space], c.rip).all(|(_, code)| code.is_empty()) {
            return Err("no code".into());
        }
    }
    Ok(d)
}
fn state<'a>(cpu: &'a mut Option<&mut Section>, line: &str) -> Result<&'a mut Section> {
    cpu.as_deref_mut()
        .ok_or(format!("state line outside a cpu section: {line}"))
}
/// Reads address-space items into `space` and state items into `cpu` (refused without one).
fn items(lines: &[&str], space: &mut Space, mut cpu: Option<&mut Section>) -> Result<()> {
    for line in lines {
        let words: Vec<_> = line.split_whitespace().collect();
        match (words[0], &words[1..]) {
            ("rip", [v]) => state(&mut cpu, line)?.rip = number(v)?,
            ("rflags", [v]) => state(&mut cpu, line)?.rflags = number(v)?,
            ("gpr", values) if values.len() == 16 => {
                for (r, v) in state(&mut cpu, line)?.gpr.iter_mut().zip(values) {
                    *r = number(v)?;
                }
            }
            ("fsbase" | "gsbase", [v]) => {
                let (c, base) = (state(&mut cpu, line)?, number(v)?);
                if !natemu_abi::paging::canonical(base) {
                    return Err(format!("non-canonical segment base: {line}"));
                }
                *if words[0] == "fsbase" {
                    &mut c.fs_base
                } else {
                    &mut c.gs_base
                } = base;
            }
            ("xmm", [n, lo, hi]) if number(n)? < 16 => {
                state(&mut cpu, line)?.xmm[number(n)? as usize] = [number(lo)?, number(hi)?]
            }
            ("mxcsr", [v]) if number(v)? & !exec::MXCSR_MASK == 0 => {
                state(&mut cpu, line)?.mxcsr = number(v)?
            }
            ("xcr0", [v]) if natemu_abi::cpu_profile::XCR0_VALID.contains(&number(v)?) => {
                state(&mut cpu, line)?.xcr0 = number(v)?
            }
            ("cpl", ["0"]) => state(&mut cpu, line)?.cpl = 0,
            ("cpl", ["3"]) => state(&mut cpu, line)?.cpl = 3,
            ("switch", [a, c @ ("0" | "3")]) => state(&mut cpu, line)?
                .switches
                .push((number(a)?, c.parse().unwrap())),
            ("post", [a, v]) if (16..256).contains(&number(v)?) => {
                state(&mut cpu, line)?.posts.push((number(a)?, number(v)?))
            }
            // Fast-miss tests: `qpost` posts without ringing the doorbell (a ring taken at the `eret` would hide a path that skipped
            // its event check; the quiet bit is `QUIET`).
            ("qpost", [a, v]) if (16..256).contains(&number(v)?) => {
                state(&mut cpu, line)?.posts.push((number(a)?, number(v)? | QUIET))
            }
            ("nmi", [a]) => state(&mut cpu, line)?
                .posts
                .push((number(a)?, execution::NMI)),
            ("init", [a]) => state(&mut cpu, line)?
                .posts
                .push((number(a)?, execution::INIT)),
            ("if", [v @ ("0" | "1")]) => state(&mut cpu, line)?.interrupts = *v == "1",
            ("svr", [v]) if number(v)? & !natemu_abi::lapic::SVR_WRITABLE == 0 => {
                state(&mut cpu, line)?.svr = number(v)?
            }
            ("mailbox", [g]) if number(g)? % 4096 == 0 && number(g)? != 0 => {
                state(&mut cpu, line)?.mailbox = number(g)?
            }
            ("wait-for-sipi", []) => state(&mut cpu, line)?.wait_sipi = true,
            ("compat32", []) => state(&mut cpu, line)?.compat32 = true,
            ("wp" | "smep" | "nxe" | "sse" | "fsgsbase" | "ne", [v @ ("0" | "1")]) => {
                let c = state(&mut cpu, line)?;
                *match words[0] {
                    "wp" => &mut c.wp,
                    "smep" => &mut c.smep,
                    "sse" => &mut c.sse,
                    "fsgsbase" => &mut c.fsgsbase,
                    "ne" => &mut c.ne,
                    _ => &mut c.nxe,
                } = *v == "1";
            }
            ("code", [h]) => space.bodies.push((None, hex(h)?)),
            ("body", [a, h]) => space.bodies.push((Some(number(a)?), hex(h)?)),
            ("memory", [a, h]) => space.memory.push((number(a)?, hex(h)?)),
            ("firmware", [h]) if space.firmware.is_empty() => space.firmware = hex(h)?,
            ("legacy_rom", [a, h]) if space.legacy_rom.is_none() => space.legacy_rom = Some((number(a)?, hex(h)?)),
            ("region", [a, n]) if number(n)? > 0 => space.regions.push((number(a)?, number(n)?)),
            ("large", [a]) => space.large.push(number(a)? & !(LARGE - 1)),
            ("identity", []) => space.identity = true,
            ("mmio", [a, g, rest @ ..])
                if number(g)? % 4096 == 0 && matches!(rest, [] | ["unassigned"]) =>
            {
                space
                    .mmio
                    .push((number(a)? & !4095, number(g)?, rest.is_empty()))
            }
            ("unmap", [a]) => space.edits.push(Edit {
                va: number(a)?,
                level: None,
                set: 0,
                clear: PRESENT,
            }),
            ("readonly", [a]) => space.edits.push(Edit {
                va: number(a)?,
                level: None,
                set: 0,
                clear: WRITABLE,
            }),
            ("entry", [a, l @ ("1" | "2" | "3" | "4"), op @ ("set" | "clear"), bits]) => {
                let (va, bits, level) = (number(a)?, number(bits)?, Some(l.parse().unwrap()));
                let set = if *op == "set" { bits } else { 0 };
                space.edits.push(Edit {
                    va,
                    level,
                    set,
                    clear: if *op == "clear" { bits } else { 0 },
                });
            }
            _ => return Err(format!("bad description line: {line}")),
        }
    }
    Ok(())
}
/// A machine section's state ([`state`] for its machine items).
fn machine<'a>(cpu: &'a mut Option<&mut Section>, line: &str) -> Result<&'a mut MachineState> {
    Ok(state(cpu, line)?.machine.as_mut().unwrap())
}
/// A `machine` description's items (module doc): its own, and the state items of [`items`] it shares; `memory` is the
/// only address-space item.
fn machine_items(lines: &[&str], space: &mut Space, mut cpu: Option<&mut Section>) -> Result<()> {
    for line in lines {
        let words: Vec<_> = line.split_whitespace().collect();
        let table = |base: &str, limit: &str| -> Result<exec::Table> {
            Ok(exec::Table {
                base: number(base)?,
                limit: number(limit)?,
            })
        };
        match (words[0], &words[1..]) {
            ("memory" | "firmware" | "legacy_rom" | "rip" | "rflags" | "gpr" | "cpl" | "xmm" | "mxcsr" | "svr" | "post" | "nmi" | "init", _) => {
                items(&[*line], space, cpu.as_deref_mut())?
            }
            ("cr0" | "cr3" | "cr4" | "efer", [v]) => {
                let (m, v) = (machine(&mut cpu, line)?, number(v)?);
                *match words[0] {
                    "cr0" => &mut m.cr0,
                    "cr3" => &mut m.cr3,
                    "cr4" => &mut m.cr4,
                    _ => &mut m.efer,
                } = v;
            }
            ("seg", [r, sel, base, limit, attr]) => {
                let i = ["es", "cs", "ss", "ds", "fs", "gs"]
                    .iter()
                    .position(|n| n == r)
                    .ok_or(format!("bad segment register: {line}"))?;
                let wide = |v: u64, bits: u32| {
                    (v >> bits == 0)
                        .then_some(v)
                        .ok_or(format!("value too wide: {line}"))
                };
                machine(&mut cpu, line)?.seg[i] = exec::Segment {
                    selector: wide(number(sel)?, 16)? as u16,
                    base: number(base)?,
                    limit: wide(number(limit)?, 32)? as u32,
                    attributes: wide(number(attr)?, 16)? as u16,
                };
            }
            ("gdtr", [b, l]) => machine(&mut cpu, line)?.gdtr = table(b, l)?,
            ("idtr", [b, l]) => machine(&mut cpu, line)?.idtr = table(b, l)?,
            ("stop", [a]) => machine(&mut cpu, line)?.stops.push(number(a)?),
            ("window", [a, n]) if number(n)? > 0 => {
                machine(&mut cpu, line)?.windows.push((number(a)?, number(n)?))
            }
            _ => return Err(format!("not a machine description line: {line}")),
        }
    }
    Ok(())
}
/// The bodies of `space` with their addresses, for a vCPU starting at `rip`.
fn bodies(space: &Space, rip: u64) -> impl Iterator<Item = (u64, &[u8])> {
    space
        .bodies
        .iter()
        .map(move |(at, code)| (at.unwrap_or(rip), code.as_slice()))
}
/// A vCPU's stop address: the end of the body holding its start.
fn stop_at(space: &Space, rip: u64) -> Result<u64> {
    bodies(space, rip)
        .find(|&(at, code)| (at..at + code.len() as u64).contains(&rip))
        .map(|(at, code)| at + code.len() as u64)
        .ok_or_else(|| format!("rip {rip:#x} is in no body"))
}

const PRESENT: u64 = 1;
const WRITABLE: u64 = 2;
const USER: u64 = 4;
const LARGE_PAGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const LARGE: u64 = 0x20_0000;
const ADDRESS: u64 = natemu_abi::paging::PA_MASK;

/// Guest-physical page allocation (shared by every address space): 4 KiB pages upwards from `next`, 2 MiB frames
/// downwards from `top`, never one of the `reserved` pages (identity-mapped pages).
struct Builder {
    ram: GuestRam,
    next: u64,
    top: u64,
    reserved: std::collections::BTreeSet<u64>,
}
impl Builder {
    fn page(&mut self) -> Result<u64> {
        loop {
            if exec::LEGACY_HOLE.contains(&self.next) {
                self.next = exec::LEGACY_HOLE.end;
            }
            if (exec::LOW_RAM_END..exec::HIGH_RAM_START).contains(&self.next) {
                self.next = exec::HIGH_RAM_START;
            }
            if !self.reserved.contains(&self.next) {
                break;
            }
            self.next += 4096;
        }
        let gpa = self.next;
        if gpa + 4096 > self.top {
            return Err("guest RAM exhausted".into());
        }
        self.next += 4096;
        Ok(gpa)
    }
    fn large(&mut self) -> Result<u64> {
        if self.top > exec::LOW_RAM_END && self.top <= exec::HIGH_RAM_START {
            self.top = exec::LOW_RAM_END;
        }
        let gpa = self.top.saturating_sub(LARGE) & !(LARGE - 1);
        if gpa == 0 || gpa < self.next {
            return Err("guest RAM exhausted (2 MiB frame)".into());
        }
        self.top = gpa;
        Ok(gpa)
    }
}
/// One address space: 4-level user mappings.
struct Tables {
    ram: GuestRam,
    cr3: u64,
    /// M3: test devices by guest-physical page (`mmio` items): `copy_in`/`copy_out` reach their bytes.
    devices: BTreeMap<u64, Arc<Mutex<TestDevice>>>,
    /// Linear page -> (physical page, leaf entry address).
    pages: BTreeMap<u64, (u64, u64)>,
    /// A `machine` description's space: no tables, every address its own guest-physical one (`pages` empty).
    physical: bool,
}
impl Tables {
    fn new(b: &mut Builder) -> Result<Self> {
        Ok(Self {
            ram: b.ram,
            cr3: b.page()?,
            pages: BTreeMap::new(),
            devices: BTreeMap::new(),
            physical: false,
        })
    }
    /// A `machine` description's space: its memory written at its guest-physical addresses, each inside guest RAM
    /// (`ram_bytes` of it), as every window is.
    fn physical(
        b: &Builder,
        ram_bytes: u64,
        space: &Space,
        windows: impl Iterator<Item = (u64, u64)>,
        devices: &BTreeMap<u64, Arc<Mutex<TestDevice>>>,
    ) -> Result<Self> {
        let t = Self {
            ram: b.ram,
            cr3: 0,
            pages: BTreeMap::new(),
            devices: devices.clone(),
            physical: true,
        };
        let ranges = space.memory.iter().map(|(a, d)| (*a, d.len() as u64));
        for (a, n) in ranges.chain(windows) {
            let end = a.checked_add(n).ok_or(format!("{a:#x}+{n:#x}: wraps"))?;
            if !(a..end).step_by(4096).chain([end - 1]).all(|g| exec::ram_contains(ram_bytes, g)) {
                return Err(format!(
                    "machine memory or window {a:#x}+{n:#x} outside guest RAM (or in a hole)"
                ));
            }
        }
        for (address, data) in &space.memory {
            t.copy_in(*address, data);
        }
        Ok(t)
    }
    /// The address of the entry at `level` of `va`'s walk, creating missing tables above it with a builder (without
    /// one, a non-present entry above it is an error: mutations never create tables).
    fn entry(&mut self, mut b: Option<&mut Builder>, va: u64, level: u32) -> Result<u64> {
        let mut table = self.cr3;
        for l in (level + 1..=4).rev() {
            let at = table + ((va >> (12 + 9 * (l - 1))) & 511) * 8;
            let entry = self.ram.read::<u64>(at).unwrap();
            table = if entry & PRESENT == 0 {
                let next = b
                    .as_deref_mut()
                    .ok_or(format!(
                        "{va:#x}: no level-{level} entry (level {l} is not present)"
                    ))?
                    .page()?;
                assert!(self.ram.write(at, next | PRESENT | WRITABLE | USER));
                next
            } else if l == 2 && entry & LARGE_PAGE != 0 {
                return Err(format!(
                    "{va:#x} is in a 2 MiB page: no level-{level} entry"
                ));
            } else {
                entry & ADDRESS
            };
        }
        Ok(table + ((va >> (12 + 9 * (level - 1))) & 511) * 8)
    }
    /// Maps `va` to a new page, or (`identity`) to its own address.
    fn map(&mut self, b: &mut Builder, va: u64, flags: u64, identity: bool) -> Result<()> {
        let gpa = if identity { va } else { b.page()? };
        self.map_at(b, va, gpa, USER | flags)
    }
    /// Maps `va` to guest-physical page `gpa` with the leaf's `flags` (USER among them or not).
    fn map_at(&mut self, b: &mut Builder, va: u64, gpa: u64, flags: u64) -> Result<()> {
        let leaf = self.entry(Some(b), va, 1)?;
        assert!(self.ram.write(leaf, gpa | PRESENT | flags));
        self.pages.insert(va, (gpa, leaf));
        Ok(())
    }
    /// Maps the 2 MiB range at `va` with one PDE leaf; its `pages` (those the space uses) are listed.
    fn map_large(
        &mut self,
        b: &mut Builder,
        va: u64,
        flags: u64,
        pages: impl Iterator<Item = u64>,
    ) -> Result<()> {
        let pde = self.entry(Some(b), va, 2)?;
        let gpa = b.large()?;
        assert!(
            self.ram
                .write(pde, gpa | PRESENT | USER | LARGE_PAGE | flags)
        );
        for page in pages {
            self.pages.insert(page, (gpa + (page - va), pde));
        }
        Ok(())
    }
    /// Physical address of mapped linear `va` (in a `machine` space, `va` itself).
    fn gpa(&self, va: u64) -> u64 {
        if self.physical {
            return va;
        }
        self.pages[&(va & !4095)].0 | (va & 4095)
    }
    fn copy_in(&self, va: u64, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            let gpa = self.gpa(va + i as u64);
            match self.devices.get(&(gpa & !4095)) {
                Some(d) => d.lock().unwrap().bytes[(gpa & 4095) as usize] = b,
                None => assert!(self.ram.write(gpa, b)),
            }
        }
    }
    fn copy_out(&self, va: u64, length: usize) -> Vec<u8> {
        let byte = |gpa: u64| match self.devices.get(&(gpa & !4095)) {
            Some(d) => d.lock().unwrap().bytes[(gpa & 4095) as usize],
            None => self.ram.read::<u8>(gpa).unwrap(),
        };
        (0..length as u64)
            .map(|i| byte(self.gpa(va + i)))
            .collect()
    }
}
/// Builds `space` (for a vCPU starting at `rip` when its bodies sit at the rip): code pages are read-only and
/// executable, region pages writable and not executable (any region covering a code page leaves it executable;
/// without `nxe` nothing is marked not executable).
/// With `identity`, every page maps to the guest-physical page of its own address (the space's guest code can then
/// build page tables of its own: its physical addresses are its linear ones); no `large` pages.
fn build(
    b: &mut Builder,
    space: &Space,
    rip: u64,
    nxe: bool,
    devices: &BTreeMap<u64, Arc<Mutex<TestDevice>>>,
) -> Result<Tables> {
    let no_execute = if nxe { NO_EXECUTE } else { 0 };
    if space.identity && !space.large.is_empty() {
        return Err("identity space with a large page".into());
    }
    if space.identity && space.mmio.iter().any(|&(va, gpa, test)| va != gpa || test) {
        return Err("identity MMIO must map its own non-RAM GPA without a test device".into());
    }
    let mut flags = BTreeMap::new();
    let code_pages: Vec<u64> = bodies(space, rip)
        .flat_map(|(at, code)| page_span(at, code.len()))
        .collect();
    for &page in &code_pages {
        flags.insert(page, 0);
    }
    let ranges = space
        .memory
        .iter()
        .map(|(a, d)| (*a, d.len() as u64))
        .chain(space.regions.iter().copied());
    for (address, length) in ranges {
        if length > b.top {
            return Err("guest RAM exhausted".into());
        }
        for page in page_span(address, length as usize) {
            flags.insert(
                page,
                WRITABLE
                    | if code_pages.contains(&page) {
                        0
                    } else {
                        no_execute
                    },
            );
        }
    }
    let mut t = Tables::new(b)?;
    t.devices = devices.clone();
    for &(va, gpa, _) in &space.mmio {
        flags.remove(&va);
        t.map_at(b, va, gpa, USER | WRITABLE | no_execute)?;
    }
    for &region in &space.large {
        let inside: Vec<(u64, u64)> = flags
            .range(region..region + LARGE)
            .map(|(&p, &f)| (p, f))
            .collect();
        let writable = inside.iter().fold(0, |w, &(_, f)| w | f & WRITABLE);
        let code = inside.iter().any(|(p, _)| code_pages.contains(p));
        t.map_large(
            b,
            region,
            writable | if code { 0 } else { no_execute },
            inside.iter().map(|&(p, _)| p),
        )?;
    }
    for (&page, &f) in &flags {
        if !space.large.contains(&(page & !(LARGE - 1))) {
            t.map(b, page, f, space.identity)?;
        }
    }
    for (at, code) in bodies(space, rip) {
        t.copy_in(at, code);
    }
    for (address, data) in &space.memory {
        t.copy_in(*address, data);
    }
    for e in &space.edits {
        let at = match e.level {
            None => {
                t.pages
                    .get(&(e.va & !4095))
                    .ok_or(format!("{:#x} is not mapped", e.va))?
                    .1
            }
            Some(level) => t.entry(None, e.va, level)?,
        };
        let entry = t.ram.read::<u64>(at).unwrap();
        assert!(t.ram.write(at, (entry | e.set) & !e.clear));
    }
    Ok(t)
}
/// The pages an identity space maps (as [`build`]: its code, memory and regions).
fn identity_pages(space: &Space, rip: u64) -> Vec<u64> {
    let code = bodies(space, rip).map(|(at, code)| (at, code.len()));
    let data = space
        .memory
        .iter()
        .map(|(a, d)| (*a, d.len()))
        .chain(space.regions.iter().map(|&(a, n)| (a, n as usize)));
    code.chain(data)
        .flat_map(|(at, n)| page_span(at, n))
        .collect()
}
fn page_span(start: u64, length: usize) -> impl Iterator<Item = u64> {
    (start & !4095..start + length as u64).step_by(4096)
}

/// The driver's logging IDT (X1a; boot-features plan, X1a "Old corpora"). Every space gets, at `log_base`, a GDT
/// (QEMU stub's layout: 0x08 code64 DPL 0, 0x10 data DPL 0, 0x18 data DPL 3, 0x20 code64 DPL 3, 0x28 code32 DPL 0, the
/// TSS of vCPU v at 0x30 + 16v; accessed bits preset), the TSSs (RSP0 and IST1 = vCPU v's own stack page), and an IDT of
/// 256 present 64-bit interrupt gates (CS 0x08, DPL 3 so INT n logs at any CPL, IST 1) whose handler for vector n is
/// `log_base + 0x2000 + 16n`. Each vCPU starts with GDTR, IDTR and TR (hidden part, busy) naming them. The handler page is
/// never mapped or fetched: reaching it ends the run (`Stop::Hooked(LOGGED)`, before any fetch) and the report reads the frame
/// from the vCPU's stack, as a handler that logs and halts would. A program that loads its own GDT, IDT, TSS or tables
/// owns delivery from then on. Pages: GDT and the first 16 TSSs at +0, IDT at +0x1000, stacks at +0x3000 + 0x1000v,
/// further TSSs after the maximum stack range. Old fixture addresses remain unchanged. All pages are
/// writable, supervisor-only (CPL 3 code cannot change them), not executable; at `LOG_BASE` (its own PML4 entry) in driver-built spaces, identity-mapped at
/// `LOG_IDENTITY` in identity spaces (inside the ranges `tools/bench/smp/programs.py` `sys_tables` maps, so programs
/// that load those tables keep them).
const LOG_BASE: u64 = 0xffff_ff00_0000_0000;
const LOG_IDENTITY: u64 = 0x3e_8000;
const LOG_HANDLERS: u64 = 0x2000;
const LOG_TSS: u64 = 0x800;
const LOG_EXTRA_TSS: u64 = 0x3000 + cache::MAX_VCPUS as u64 * 4096;
fn log_tss(v: usize) -> u64 {
    if v < 16 {
        LOG_TSS + 0x80 * v as u64
    } else {
        LOG_EXTRA_TSS + 0x80 * (v - 16) as u64
    }
}
fn log_pages(n: usize) -> Vec<u64> {
    let mut pages = vec![0, 0x1000];
    pages.extend((0..n.max(4)).map(|v| 0x3000 + v as u64 * 4096));
    if n > 16 {
        pages.extend((LOG_EXTRA_TSS..(log_tss(n - 1) + 0x80).next_multiple_of(4096)).step_by(4096));
    }
    pages
}
fn log_base(identity: bool) -> u64 {
    if identity { LOG_IDENTITY } else { LOG_BASE }
}
/// The GDT/TSS page and the IDT page at `base`.
fn log_images(base: u64, n: usize) -> Vec<(u64, Vec<u8>)> {
    let mut gdt: Vec<u64> = vec![
        0,
        0x00af_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x00cf_f300_0000_ffff,
        0x00af_fb00_0000_ffff,
        0x00cf_9b00_0000_ffff,
    ];
    let mut page = vec![0u8; (log_tss(n.max(4) - 1) + 0x80).next_multiple_of(4096) as usize];
    for v in 0..n.max(4) {
        let tss = base + log_tss(v);
        gdt.push(0x67 | (tss & 0xff_ffff) << 16 | 0x8b << 40 | (tss >> 24 & 0xff) << 56);
        gdt.push(tss >> 32);
        let stack = (base + 0x4000 + 0x1000 * v as u64).to_le_bytes();
        let at = log_tss(v) as usize;
        page[at + 4..at + 12].copy_from_slice(&stack); // RSP0
        page[at + 0x24..at + 0x2c].copy_from_slice(&stack); // IST1
    }
    for (k, d) in gdt.iter().enumerate() {
        page[8 * k..8 * k + 8].copy_from_slice(&d.to_le_bytes());
    }
    let mut idt = vec![0u8; 4096];
    for n in 0..256u64 {
        let offset = base + LOG_HANDLERS + 16 * n;
        let lo = offset & 0xffff
            | 0x08 << 16
            | 1 << 32
            | 0xe << 40
            | 3 << 45
            | 1 << 47
            | (offset >> 16 & 0xffff) << 48;
        idt[16 * n as usize..16 * n as usize + 8].copy_from_slice(&lo.to_le_bytes());
        idt[16 * n as usize + 8..16 * n as usize + 16]
            .copy_from_slice(&(offset >> 32).to_le_bytes());
    }
    let mut images = vec![(0, page[..4096].to_vec()), (0x1000, idt)];
    if n > 16 {
        images.push((LOG_EXTRA_TSS, page[LOG_EXTRA_TSS as usize..].to_vec()));
    }
    images
}

/// Every literal exit's RIP move puts another RIP in x0: bit 0 of the immediate of its last word (the one before its
/// `svc #LINK`) flips. A one-word move would change the link point's first word itself, which the host's self-check
/// refuses after the run; the RIPs of test programs need two words.
fn forge_exit(object: &mut [u8]) {
    let h: natemu_abi::code_object::Header =
        unsafe { std::ptr::read_unaligned(object.as_ptr().cast()) };
    let link = (0xd400_0001u32 | u32::from(exec::svc::LINK) << 5).to_le_bytes();
    let code = h.code_offset as usize;
    for at in (code + exec::ENTRY_OFFSET as usize + 4..code + h.code_region_end as usize).step_by(4)
    {
        if object[at..at + 4] == link {
            object[at - 4] ^= 1 << 5;
        }
    }
}

/// `--tamper-after word`: the first linked word of a placed block's link point (U3: its trampoline, L-b, or its `svc`
/// word, L-s) becomes `b .`, a branch to itself: no block's entry, guard stub or dispatcher slot (`b .+4` could be the
/// next block's entry, right after the block's last `svc`). The host's audit,
/// [`execution::check_links`], must refuse it); false when no link was made.
fn corrupt_link_word(area: Area) -> bool {
    let word = |at: u64| area.cache_word(at);
    for (_, b, _) in execution::placed_entries(area) {
        if b.code_size == 0 || b.flags & (cache::INSTANCE | cache::SYSTEM | cache::DEAD) != 0 {
            continue;
        }
        for p in b.links.iter().filter(|p| p.offset != 0) {
            let at_b = b.link_at(p.offset);
            let at_s = u64::from(b.code) + natemu_abi::pic::svc_slot(|o| word(u64::from(b.code) + o), p);
            let linked = [(at_b, word(at_b) != b.admitted_at(p)), (at_s, word(at_s) != natemu_abi::pic::SVC_LINK)];
            if let Some(&(at, _)) = linked.iter().find(|&&(_, l)| l) {
                area.write_store_word(at, 0x1400_0000); // b .
                return true;
            }
        }
    }
    false
}
/// Split-check plan step A (`--tamper-after probe-adr`): the first probing split stub of a split block whose `adr` the
/// resident re-pointed at its hot copy is aimed one word further (the probe would return past the word after the check);
/// false when there is none.
fn corrupt_probe_adr(area: Area) -> bool {
    use natemu_abi::execution::probe;
    let word = |at: u64| area.cache_word(at);
    for (_, b, sites_at) in execution::placed_entries(area) {
        if b.hot_size == 0 || b.code_size == 0 || b.flags & (cache::INSTANCE | cache::SYSTEM) != 0 {
            continue;
        }
        for k in 0..b.sites_count as usize {
            let site: natemu_abi::code_object::Site =
                area.read_backing(sites_at + k * size_of::<natemu_abi::code_object::Site>());
            let at = u64::from(b.code) + u64::from(site.native_offset);
            if site.kind != natemu_abi::code_object::kind::SPLIT {
                continue;
            }
            if let Some(w) = probe::adr_x0_target(word(at), at).filter(|&t| t >= b.hot_body() && b.hot_word(t - b.hot_body()) == Some(t)).and_then(|t| probe::adr_x0(at, t + 4)) {
                area.write_store_word(at, w);
                return true;
            }
        }
    }
    false
}
fn tamper_offset(area: Area, state: &mut State) -> bool {
    if !admitted(state) {
        return false;
    }
    let h: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
    let Some(p) = state.link_points.iter_mut().find(|p| p.offset != 0) else {
        return false;
    };
    p.offset = h.code_size; // a whole exit no longer fits
    true
}
/// M3: a completed device access's reply with a status the resident does not know: it must refuse it (`bad_reply`) and
/// commit nothing.
fn tamper_mmio(area: Area, state: &mut State) -> bool {
    let mut m: exec::Mmio = area.read_record(exec::MMIO_OFFSET);
    let done = state.reply == exec::REPLY_DEVICE && m.status == exec::mmio::DONE;
    if done {
        m.status = 0x7f;
        area.write_record(exec::MMIO_OFFSET, m);
    }
    done
}
/// A system reply whose decode the resident must refuse (`bad_reply`): an instruction length of 16.
fn tamper_system(_: Area, state: &mut State) -> bool {
    let reply = state.reply == exec::REPLY_SYSTEM;
    if reply {
        state.system.length = 16;
    }
    reply
}
/// A block reply turned into a next-page reply, and the request that follows (its next page walked or its walk failed)
/// answered with one again: a second next-page reply, which the resident must refuse (`bad_reply`).
fn tamper_next_page(_: Area, state: &mut State) -> bool {
    if state.reply != exec::REPLY_ADMITTED {
        return false;
    }
    state.reply = exec::REPLY_NEXT_PAGE;
    state.fetch[1] != u64::MAX || state.fetch_fault[0] != exec::fetch::NONE
}
fn admitted(state: &State) -> bool {
    state.reply == exec::REPLY_ADMITTED
}
/// Rewrites every site of the staged block with `f`, once it has a load or store site (the block's first access to a
/// page it has no shadow of aborts there).
fn tamper_sites(area: Area, state: &State, f: fn(&mut natemu_abi::code_object::Site)) -> bool {
    use natemu_abi::code_object::{Header, Site, kind};
    // Staging holds a block only with a block reply.
    if !admitted(state) {
        return false;
    }
    let h: Header = area.read_record(exec::STAGING_OFFSET);
    let at = |i: usize| exec::STAGING_OFFSET + h.sites_offset as usize + i * size_of::<Site>();
    let sites: Vec<Site> = (0..h.sites_count as usize)
        .map(|i| area.read_record(at(i)))
        .collect();
    if !sites
        .iter()
        .any(|s| matches!(s.kind, kind::LOAD | kind::STORE))
    {
        return false;
    }
    for (i, mut site) in sites.into_iter().enumerate() {
        f(&mut site);
        area.write_record(at(i), site);
    }
    true
}
/// No site at any native PC of the block (offsets moved off the instruction grid): its first abort is `unknown_abort`.
fn tamper_site(area: Area, state: &mut State) -> bool {
    tamper_sites(area, state, |s| s.native_offset += 2)
}
/// Every load and store site claims to be a guard stub (a BRK): its first data abort is `site_mismatch`.
fn tamper_site_kind(area: Area, state: &mut State) -> bool {
    use natemu_abi::code_object::kind;
    tamper_sites(area, state, |s| {
        if matches!(s.kind, kind::LOAD | kind::STORE) {
            s.kind = kind::GUARD;
        }
    })
}
/// The words `--forge-entry` (or `--forge-stop`) puts over the first staged block's entry.
static FORGED_ENTRY: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
/// [`FORGED_ENTRY`] over the staged block's entry (admission never saw them; the block keeps its length). The stop word
/// traps with no stop armed (`bad_stop`); words the hardware refuses at EL0, or that touch the private window, show
/// that EL0 isolation is the hardware's (`trapped`, `private_access`).
fn tamper_forge_entry(area: Area, state: &mut State) -> bool {
    let words = FORGED_ENTRY.get().map_or(&[][..], Vec::as_slice);
    let h: natemu_abi::code_object::Header = area.read_record(exec::STAGING_OFFSET);
    if !admitted(state) || exec::ENTRY_OFFSET as usize + 4 * words.len() > h.code_size as usize {
        return false;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    area.copy(
        exec::STAGING_OFFSET + (h.code_offset + exec::ENTRY_OFFSET) as usize,
        &bytes,
    );
    true
}
/// A link point's target changed alone (its move still builds the old RIP): the reply is refused (`bad_reply`).
fn tamper_target(_: Area, state: &mut State) -> bool {
    if !admitted(state) {
        return false;
    }
    let Some(p) = state.link_points.iter_mut().find(|p| p.offset != 0) else {
        return false;
    };
    p.target ^= 1 << 4;
    true
}
/// The staged block's entry named as its computed exit (no `b .` there): the reply is refused (`bad_reply`).
fn tamper_dispatch(_: Area, state: &mut State) -> bool {
    let reply = admitted(state);
    if reply {
        state.dispatch_exit = u64::from(exec::ENTRY_OFFSET);
    }
    reply
}
/// Signals sent to a vCPU's compile server (`--kill-compiler`, `--stall-compiler`); macOS numbers.
const SIGKILL: i32 = 9;
const SIGSTOP: i32 = 17;

/// A reply tamper: called with the vCPU stopped, the reply (`State::reply`) and its block or decode in place but not yet
/// seen by the resident, until it returns true (it corrupted something, possibly the reply kind).
type Tamper = fn(Area, &mut State) -> bool;
/// A `qpost` item's marker on its event (no doorbell ring).
const QUIET: u64 = 1 << 32;
/// [`Stop::Hooked`]'s code for the logging IDT.
const LOGGED: u32 = 0;
/// The driver's [`execution::Hook`] for one vCPU: its program's hooks and, on the tampered vCPU, the run-time defence
/// checks.
struct ProgramHook {
    /// RIPs whose one-byte instruction is executed as a CPL change to the value ([`exec::system::SET_CPL`]).
    switches: BTreeMap<u64, u64>,
    /// X2 event sources: RIPs whose one-byte instruction (a `nop`) posts an event into the vCPU's record
    /// ([`execution::post`]: a vector, or [`execution::NMI`]) and rings its doorbell, then completes as
    /// [`exec::system::EVENT_HOOK`].
    posts: BTreeMap<u64, u64>,
    /// The logging IDT's handler range: reaching it ends the run ([`LOGGED`]) before anything there is fetched.
    handlers: std::ops::Range<u64>,
    /// A machine section's `stop` items: reaching one ends the run ([`STOPPED`] | its index) before anything there is
    /// fetched.
    stops: Vec<u64>,
    doorbell: Doorbell,
    /// `--forge-exit`: rewrites each admitted object before it is staged ([`forge_exit`]).
    forge_exit: bool,
    /// `--kill-compiler`/`--stall-compiler`: once `.0` requests have reached the server, it gets signal `.1` before the next
    /// (SIGKILL: the server dies mid-run; SIGSTOP: it stays alive and never answers). The run must fail with the cause.
    signal_at: Option<(u64, i32)>,
    /// The translation reply tamper (kept armed across retries) and the device reply tamper (M3, one-shot).
    tamper: Option<Tamper>,
    tamper_device: Option<Tamper>,
    rewrite_mmio: Option<(u64, GuestRam)>,
    tampered: bool,
    io_control: Option<Arc<natemu::virtio::testing::Control>>,
    net_hold: Option<Arc<program_net::Hold>>,
    io_participants: usize,
    flush_peers: Option<(usize, Arc<program_flush::Peers>)>,
    pending_compiler: Option<Arc<program_pending::Control>>,
    s3b: Option<(usize, Arc<program_s3b::S3bHook>)>,
}
impl execution::Hook for ProgramHook {
    fn at(&mut self, area: Area, rip: u64) -> Result<Option<execution::At>> {
        if self.handlers.contains(&rip) {
            return Ok(Some(execution::At::Stop(LOGGED)));
        }
        if let Some(id) = self.stops.iter().position(|&s| s == rip) {
            return Ok(Some(execution::At::Stop(STOPPED | id as u32)));
        }
        if let Some(&cpl) = self.switches.get(&rip) {
            return Ok(Some(execution::At::System(exec::System {
                kind: exec::system::SET_CPL,
                length: 1,
                cr: cpl as u32,
                ..exec::System::NONE
            })));
        }
        if let Some(&posted) = self.posts.get(&rip) {
            let event = posted & !QUIET;
            let _ = execution::post(area.memory(), area.vcpu(), event, false);
            if posted & QUIET == 0 {
                self.doorbell.ring(area.vcpu())?;
            }
            return Ok(Some(execution::At::System(exec::System {
                kind: exec::system::EVENT_HOOK,
                length: 1,
                ..exec::System::NONE
            })));
        }
        Ok(None)
    }
    fn boundary(&self, rip: u64) -> Option<u64> {
        use std::ops::Bound::{Excluded, Unbounded};
        let after =
            |m: &BTreeMap<u64, u64>| m.range((Excluded(rip), Unbounded)).next().map(|(&r, _)| r);
        let stop = self.stops.iter().copied().filter(|&s| s > rip).min();
        after(&self.switches)
            .into_iter()
            .chain(after(&self.posts))
            .chain(stop)
            .min()
    }
    fn fences(&self) -> Vec<std::ops::Range<u64>> {
        let points = self
            .switches
            .keys()
            .chain(self.posts.keys())
            .chain(&self.stops)
            .map(|&r| r..r + 1);
        std::iter::once(self.handlers.clone())
            .filter(|h| !h.is_empty())
            .chain(points)
            .collect()
    }
    fn admitted(&mut self, object: &mut [u8]) {
        if self.forge_exit {
            forge_exit(object);
        }
    }
    fn needs_subprocess(&self) -> bool {
        self.signal_at.is_some() || self.pending_compiler.is_some() || self.flush_peers.is_some()
    }
    fn compiler_posted(&mut self, compiles: u64, rip: u64, server: u32) -> std::io::Result<()> {
        if let Some((3, peers)) = &self.flush_peers {
            peers.posted(rip);
        }
        if let Some(control) = &self.pending_compiler {
            control.posted(compiles, rip, server)?;
        }
        Ok(())
    }
    fn before_compile(&mut self, compiles: u64, server: u32) {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        if let Some((_, signal)) = self.signal_at.filter(|s| s.0 == compiles) {
            unsafe { kill(server as i32, signal) };
        }
    }
    fn reply(&mut self, kind: execution::ReplyKind, area: Area, state: &mut State) {
        if let Some((reply, ram)) = self.rewrite_mmio
            && state.reply == reply
            && (reply == exec::REPLY_PAGE || area.read_record::<exec::Mmio>(exec::MMIO_OFFSET).status == exec::mmio::DONE)
        {
            // The only vCPU is stopped and its code is identity-mapped. Change the
            // load/compare at DR0 to MOV EAX,EDX and enable its instruction breakpoint.
            let rip = state.cpu.dr[0];
            let mut old = [0; 2];
            if ram.copy_out(rip, &mut old)
                && matches!(old, [0x8b, 0x03] | [0xa6, 0x90])
                && ram.copy_in(rip, &[0x89, 0xd0])
            {
                state.cpu.dr[5] |= 1;
                execution::guest_ram_written(area.memory());
                self.rewrite_mmio = None;
                self.tampered = true;
            }
        }
        if matches!(kind, execution::ReplyKind::Device) {
            if let Some((_, peers)) = &self.flush_peers {
                peers.device_reply(area, self.io_participants);
            }
        }
        if matches!(
            kind,
            execution::ReplyKind::Page | execution::ReplyKind::Port | execution::ReplyKind::Translation
        ) {
            if let Some((v, s3b)) = &self.s3b {
                s3b.reply(&kind, *v, state.request, state.cpu.rip);
            }
        }
        if matches!(kind, execution::ReplyKind::Power) {
            if let Some(hold) = &self.net_hold {
                hold.release(true);
            }
            if let Some(control) = &self.io_control {
                control.event("power-poll");
                if self.io_participants > 1
                    && (0..self.io_participants)
                        .filter(|&v| v != area.vcpu())
                        .all(|v| execution::idle(execution::park_state(area.memory(), v)))
                {
                    control.event("peer-halted");
                }
            }
            return;
        }
        match kind {
            execution::ReplyKind::Translation => {
                if self.tamper.is_some_and(|t| t(area, state)) {
                    self.tampered = true;
                }
            }
            execution::ReplyKind::Device => {
                if self.tamper_device.is_some_and(|t| t(area, state)) {
                    (self.tamper_device, self.tampered) = (None, true);
                }
            }
            execution::ReplyKind::Page | execution::ReplyKind::Port => return,
            execution::ReplyKind::Power => unreachable!(),
        }
    }
}

/// What one vCPU's thread returns.
struct Ran {
    stop: Stop,
    compiles: u64,
    region_compiles: u64,
    region_declined: u64,
    region_decline_reasons: std::collections::BTreeMap<String, u64>,
    region_admission_failures: u64,
    slowest: std::time::Duration,
    blocks: u64,
    ordinary_blocks: u64,
    /// The distinct RIPs of the blocks the host translated for it.
    rips: std::collections::HashSet<u64>,
    /// The distinct `(rip, code_context, [gpa0, gpa1])` tuples the host translated for it.
    distinct_mappings: usize,
    tampered: bool,
    /// K2: the host's system decodes by kind, and entropy refills.
    decodes: std::collections::BTreeMap<u32, u64>,
    entropy: u64,
    /// M2 Part 2: its pending word as its run ended (read at once: later IPIs to it change the word but not its run).
    pending: u64,
}
/// L4b: a power stop's name (`pm::POWEROFF`, `pm::RESET`, `pm::DEBUG_EXIT`, `pm::PANIC`).
pub(crate) fn power_name(p: u8) -> &'static str {
    match p {
        crate::pm::RESET => "reset",
        crate::pm::DEBUG_EXIT => "debug_exit",
        crate::pm::PANIC => "panic",
        _ => "poweroff",
    }
}
/// A vCPU's own end (it parks; peers run on). Any other stop cancels the peers.
fn finished(stop: &Stop) -> bool {
    matches!(
        stop,
        Stop::Reached
            | Stop::Hooked(_)
            | Stop::FetchFault(_)
            | Stop::NoCode(_)
            | Stop::Resident {
                stop: exec::stop::SHUTDOWN
                    | exec::stop::UNSUPPORTED_ATOMIC
                    | exec::stop::HALTED
                    | exec::stop::WAIT_FOR_SIPI
                    | exec::stop::UNSUPPORTED_MMIO
                    | exec::stop::UNSUPPORTED_PORT,
                ..
            }
    )
}

/// `--entry-ends`: the vCPU stopped at the boot-time interpreter's entry (the stop it makes with `debug.translation.interpreter = false`,
/// `stop::UNSUPPORTED_MODE`'s doc), in a state only the interpreter runs.
fn interpreter_entry(stop: &Stop, area: Area) -> bool {
    matches!(
        stop,
        Stop::Resident {
            stop: exec::stop::UNSUPPORTED_MODE | exec::stop::UNSUPPORTED_CODE_MODE,
            ..
        }
    ) && area
        .read_record::<State>(exec::STATE_OFFSET)
        .cpu
        .interpreted_mode()
        .is_some()
}

/// Run a program description in the VM, one program per vCPU, and print the final state as JSON. ADDR, GPA and PORT
/// values are hex (0x optional); counts, sizes and times decimal.
#[derive(clap::Args)]
pub(crate) struct Args {
    /// The fexc compiler
    fexc: String,
    /// The program description
    description: String,
    /// The work directory (unused)
    work: String,
    /// Block size limit: every program runs as blocks of at most this many instructions
    max_instructions: Option<u32>,
    /// Deterministic frame-alias VA for isolation/deviation probes (test driver only; default OS-random per VM)
    #[arg(long, value_name = "VA", value_parser = number)]
    guest_state_alias: Option<u64>,
    /// Admission's code-shape check on every object; also checks every answer reused at another RIP
    #[arg(long)]
    code_shape: bool,
    #[arg(long = "strict-unassigned")]
    strict: bool,
    /// Test only (M2 Part 2): a stop at the boot-time interpreter's entry is the vCPU's own end (module doc)
    #[arg(long)]
    entry_ends: bool,
    /// A test device's page (repeatable)
    #[arg(long, value_name = "GPA", value_parser = number)]
    device_at: Vec<u64>,
    /// Mapped device memory (repeatable, in table order): a region of LEN bytes enabled at GPA (module doc)
    #[arg(long, value_name = "GPA,LEN", value_parser = mapped_at)]
    mapped_at: Vec<(u64, u64)>,
    /// The control page of the first mapped region (`test_devices::MappedControl`)
    #[arg(long, value_name = "GPA", value_parser = number, requires = "mapped_at")]
    mapped_control_at: Option<u64>,
    /// The holder race's controller (io-test-hooks build; module doc): `SIG,ACK,GO,DONE` guest-physical words (hex)
    #[arg(long, value_name = "SIG,ACK,GO,DONE", requires = "mapped_control_at")]
    mapped_hold: Option<String>,
    /// Hold a halted peer and, at four vCPUs, completed MMIO and posted compile replies across capacity flushes.
    #[arg(long)]
    flush_peers: bool,
    /// The asynchronous test source's ports
    #[arg(long, value_name = "PORT", value_parser = number)]
    irq_source: Option<u64>,
    #[arg(long)]
    irq_source_no_veto: bool,
    /// pit=reinject|discard,rtc=..,lapic=..
    #[arg(long = "lost-ticks", value_name = "SPEC", value_parser = crate::clock::LostTicks::parse)]
    lost: Option<crate::clock::LostTicks>,
    #[arg(long = "code-cache", value_name = "BYTES", default_value_t = exec::cache::CODE_BYTES)]
    code_bytes: usize,
    /// Where the driver places pages from, hex [default: 0x1000]
    #[arg(long, value_name = "GPA", value_parser = number, default_value = "0x1000")]
    place: u64,
    #[arg(long = "tamper-vcpu", value_name = "V", default_value_t = 0)]
    target: usize,
    #[arg(long = "forge-exit")]
    forge: bool,
    #[arg(long)]
    forge_stop: bool,
    #[arg(long, value_name = "HEX[,HEX]...")]
    forge_entry: Option<String>,
    #[arg(long)]
    ignore_kicks: bool,
    #[arg(long = "compile-deadline-ms", value_name = "MS", default_value_t = execution::COMPILE_DEADLINE.as_millis() as u64)]
    deadline_ms: u64,
    /// Kill the compile server before the request after its first N
    #[arg(long, value_name = "N", conflicts_with = "stall_compiler")]
    kill_compiler: Option<u64>,
    /// Stop (SIGSTOP) the compile server before the request after its first N
    #[arg(long, value_name = "N")]
    stall_compiler: Option<u64>,
    /// Run a kicker on vCPU V (repeatable)
    #[arg(long = "kick-vcpu", value_name = "V")]
    kicked: Vec<usize>,
    #[arg(long, value_name = "M", default_value_t = 10_000)]
    kicks: usize,
    #[arg(long = "kick-every-us", value_name = "P", default_value_t = 0)]
    every_us: u64,
    #[arg(long = "kick-jitter-us", value_name = "J", default_value_t = 0)]
    jitter_us: u64,
    /// Vectors (hex, 0x10..0xff) or `nmi`, comma-separated
    #[arg(long, value_name = "E,..")]
    kick_events: Vec<String>,
    #[arg(long, value_name = "KIND", value_parser = ["offset", "system", "mmio", "next-page", "site", "site-kind", "dispatch", "target"])]
    tamper: Option<String>,
    /// Rewrite the stopped instruction at DR0 on the first MMIO page or completed device reply (one identity-mapped vCPU).
    #[arg(long, value_parser = ["page", "device"], conflicts_with_all = ["io_disk", "io_net", "io_windows", "io_pending", "io_quiet", "io_stress", "mapped_hold", "miss_hold", "tamper", "tamper_after"])]
    rewrite_mmio: Option<String>,
    #[arg(long, value_name = "KIND", value_parser = ["word", "probe-adr"])]
    tamper_after: Option<String>,
    /// A real block device in the program fixture, with an optional finite backend schedule
    #[arg(long, requires = "io_script")]
    io_disk: Option<String>,
    #[arg(long, requires = "io_disk", value_parser = ["normal", "hold-reset", "hold-disable", "hold-power", "hold-power-halt", "power-sync-error", "read-error", "write-error", "batch-error", "flush-error", "cycle-reset", "cycle-disable", "out-of-order", "reset-mixed", "cancel-batch", "hold-publish-reset", "hold-publish-disable", "hold-publish-power"])]
    io_script: Option<String>,
    /// Fast-miss tests (io-test-hooks build): `KIND,SIG,ACK[,ARG...]`. When the guest stores 1 at guest-physical SIG the driver arms the
    /// fast miss path's hold point on vCPU 0 and stores 1 at ACK (the guest spins on it); at the point KIND acts and releases: `io`
    /// publishes an I/O window request (a read of SIG), `pending,GPA,HEXBYTES` rewrites guest bytes and posts their page (no
    /// doorbell), `event[,VECTOR]` posts an interrupt (no doorbell; default vector 0x30). `wait` holds 300 ms.
    #[arg(long)]
    miss_hold: Option<String>,
    /// Production network frontend with an independent owned-packet loopback endpoint
    #[arg(long, conflicts_with_all = ["io_disk", "io_windows"])]
    io_net: bool,
    /// Deliver one owned frame only after the real idle observer sees a quiet halted guest
    #[arg(long, requires = "io_net")]
    io_net_arrival: Option<String>,
    /// Hold the first owned TX callback until a guest port write or committed power wait
    #[arg(long, requires = "io_net", conflicts_with = "io_net_arrival", value_parser = ["guest", "power"])]
    io_net_hold: Option<String>,
    /// Hold consumption of two real compiler replies while production RAM windows run
    #[arg(long, conflicts_with_all = ["io_disk", "io_windows", "io_net", "stall_compiler", "kill_compiler"])]
    io_pending: bool,
    /// HLT quiescence spans a table/code write and a later read-only epoch before IRQ wake
    #[arg(long, conflicts_with_all = ["io_disk", "io_windows", "io_net", "io_pending", "kicked", "stall_compiler", "kill_compiler"])]
    io_quiet: bool,
    /// Repeated split-atomic/HLT/table-code currency fixture (test driver only)
    #[arg(long, conflicts_with_all = ["io_disk", "io_windows", "io_net", "io_pending", "io_quiet", "kicked", "stall_compiler", "kill_compiler"])]
    io_stress: bool,
    #[arg(long, requires = "io_stress", default_value_t = 512)]
    io_stress_cycles: u64,
    #[arg(long, requires = "io_stress", default_value_t = 0x15a4e35u64)]
    io_stress_seed: u64,
    #[arg(long, requires = "io_stress")]
    io_stress_forced: bool,
    /// Live copy-window fixture's shared data GPA (test driver only; see run_io_windows.py)
    #[arg(long, value_parser = number, requires = "io_window_code")]
    io_windows: Option<u64>,
    /// GPA of the fixture's shared `mov eax, imm32; ret` function
    #[arg(long, value_parser = number, requires = "io_windows")]
    io_window_code: Option<u64>,
    /// S3b barrier verification fixture (`MODE[,HEX_ARG...]`, test driver only).
    #[arg(long, value_name = "SPEC")]
    s3b_test: Option<String>,
}

/// `--miss-hold` (see the option): the controller of the fast miss path's hold point. Writes one `miss-hold:` line.
#[cfg(feature = "io-test-hooks")]
fn miss_hold(
    backing: &execution::Backing,
    machine: &Machine,
    stops: &execution::Stops,
    spec: &str,
    ended: &AtomicBool,
) {
    use natemu::execution::io::Transfer::Read;
    use natemu::execution::io_test::{HITS, Hooks, MISS_FAST_CHECK, REACHED, TIMEOUT};
    use std::time::{Duration, Instant};
    let h = Hooks::new(backing);
    let began = Instant::now();
    let wait = |done: &dyn Fn() -> bool| {
        while !done() {
            if ended.load(SeqCst) || began.elapsed() > Duration::from_secs(20) {
                return false;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
        true
    };
    let parts: Vec<&str> = spec.split(',').collect();
    let num = |i: usize| parts.get(i).and_then(|t| u64::from_str_radix(t.trim_start_matches("0x"), 16).ok());
    let row = (|| -> Result<Value> {
        let (kind, sig, ack) = (parts[0], num(1).ok_or("miss-hold: SIG")?, num(2).ok_or("miss-hold: ACK")?);
        if !wait(&|| h.guest_u64(sig) == Some(1)) {
            return Err("miss-hold: the guest never signalled".into());
        }
        let tag = h.arm(0, MISS_FAST_CHECK)?;
        h.set_guest_u64(ack, 1);
        if !wait(&|| h.get(0, REACHED) == tag) {
            h.release(0, tag);
            return Err("miss-hold: the point was not reached".into());
        }
        let acted = match kind {
            "io" => {
                let mut buf = [0u8; 8];
                std::thread::scope(|s| {
                    let copy = s.spawn(|| {
                        backing.copy_guest(machine, stops, Duration::from_secs(8), &mut [Read { gpa: sig, bytes: &mut buf }])
                    });
                    // (The request is published within microseconds; the vCPU is held until it is.)
                    std::thread::sleep(Duration::from_millis(200));
                    h.release(0, tag);
                    copy.join().map_err(|_| "miss-hold: copy panicked")?.map(|_| true)
                })?
            }
            "pending" => {
                let bytes: Vec<u8> = (0..parts[4].len() / 2)
                    .map(|i| u8::from_str_radix(&parts[4][2 * i..2 * i + 2], 16).unwrap())
                    .collect();
                h.rewrite_quiet(num(3).ok_or("miss-hold: GPA")?, &bytes)
            }
            "event" => h.post_quiet(0, num(3).unwrap_or(0x30)),
            "wait" => {
                // (A LAPIC timer the guest armed expires while the vCPU is held.)
                std::thread::sleep(Duration::from_millis(300));
                true
            }
            other => return Err(format!("miss-hold: unknown kind {other}").into()),
        };
        h.release(0, tag);
        Ok(json!({"kind": kind, "acted": acted, "hits": h.get(0, HITS), "timeout": h.get(0, TIMEOUT)}))
    })();
    eprintln!("miss-hold: {}", row.unwrap_or_else(|e| json!({"error": e.to_string()})));
}

/// `--mapped-hold` (module doc): the controller of the holder race's point on vCPU 1. Writes one `mapped-hold:` line.
#[cfg(feature = "io-test-hooks")]
fn mapped_hold(backing: &execution::Backing, publishes: &std::sync::atomic::AtomicU64, spec: &str, ended: &AtomicBool) {
    use natemu::execution::io_test::{HITS, Hooks, MAPPED_BEFORE_INSTALL, REACHED, TIMEOUT};
    use std::time::{Duration, Instant};
    let h = Hooks::new(backing);
    let began = Instant::now();
    let wait = |done: &dyn Fn() -> bool, limit: Duration| {
        while !done() {
            if ended.load(SeqCst) || began.elapsed() > limit {
                return false;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
        true
    };
    let words: Vec<u64> = spec.split(',').filter_map(|t| u64::from_str_radix(t.trim_start_matches("0x"), 16).ok()).collect();
    let row = (|| -> Result<Value> {
        let [sig, ack, go, done] = words[..] else {
            return Err("mapped-hold: SIG,ACK,GO,DONE".into());
        };
        if !wait(&|| h.guest_u64(sig) == Some(1), Duration::from_secs(20)) {
            return Err("mapped-hold: the guest never signalled".into());
        }
        let tag = h.arm(1, MAPPED_BEFORE_INSTALL)?;
        let before = publishes.load(SeqCst);
        h.set_guest_u64(ack, 1);
        let reached = wait(&|| h.get(1, REACHED) == tag, Duration::from_secs(20));
        if reached {
            h.set_guest_u64(go, 1);
        }
        let published = reached && wait(&|| publishes.load(SeqCst) > before, Duration::from_secs(20));
        // The mover's shootdown waits for vCPU 1, which is held: DONE stays 0 until the release (the protocol), unless
        // the mover skipped it.
        let at = Instant::now();
        while published && h.guest_u64(done) != Some(1) && at.elapsed() < Duration::from_millis(300) && !ended.load(SeqCst) {
            std::thread::sleep(Duration::from_micros(100));
        }
        let done_before_release = h.guest_u64(done) == Some(1);
        h.release(1, tag);
        Ok(json!({"reached": reached, "published": published, "done_before_release": done_before_release,
                  "hits": h.get(1, HITS), "timeout": h.get(1, TIMEOUT)}))
    })();
    eprintln!("mapped-hold: {}", row.unwrap_or_else(|e| json!({"error": e.to_string()})));
}

/// `hold-publish-*`: once the backend schedule holds its first call, arm the host hook before a
/// windowless copy's publication, let the call go, and hold that completion (its body written,
/// its drains done) until the guest's lifecycle access records `release`. Port 600H reads
/// `held` once the hook is reached. Writes one `io-hold:` line.
#[cfg(feature = "io-test-hooks")]
fn publish_hold(
    backing: &execution::Backing,
    control: &natemu::virtio::testing::Control,
    held: &AtomicBool,
    release: &str,
    ended: &AtomicBool,
) {
    use natemu::execution::io_test::{BEFORE_PUBLISH, HITS, HOST, Hooks, REACHED, TIMEOUT};
    use std::time::{Duration, Instant};
    let h = Hooks::new(backing);
    let began = Instant::now();
    let wait = |done: &dyn Fn() -> bool| {
        while !done() {
            if ended.load(SeqCst) || began.elapsed() > Duration::from_secs(10) {
                return false;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        true
    };
    let row = if !wait(&|| control.seen("backend-held")) {
        json!({"release": release, "error": "backend never held"})
    } else {
        match h.arm(HOST, BEFORE_PUBLISH) {
            Err(e) => json!({"release": release, "error": e.to_string()}),
            Ok(tag) => {
                control.event("publish-armed");
                let reached = wait(&|| h.get(HOST, REACHED) == tag);
                held.store(reached, SeqCst);
                let released = reached && wait(&|| control.seen(release));
                h.release(HOST, tag);
                json!({"release": release, "reached": reached, "released": released,
                       "hits": h.get(HOST, HITS), "timeout": h.get(HOST, TIMEOUT)})
            }
        }
    };
    eprintln!("io-hold: {row}");
}

/// Exercise the production coordinator from an independent owner while translated loops run.
/// All addresses and the loop protocol belong to this opt-in fixture, never to production I/O.
fn io_windows(
    backing: &execution::Backing,
    machine: &Machine,
    stops: &execution::Stops,
    started: &[AtomicBool],
    ended: &AtomicBool,
    base: u64,
    code: u64,
) -> Result<Value> {
    use execution::io::Transfer::{Read, Write};
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(45);
    let live = || -> Result<()> {
        if ended.load(SeqCst) || (0..started.len()).any(|v| stops.ended(v)) {
            Err("I/O fixture participant ended before completion".into())
        } else if Instant::now() >= deadline {
            Err("I/O fixture deadline".into())
        } else {
            Ok(())
        }
    };
    while !started.iter().all(|s| s.load(SeqCst)) {
        live()?;
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut windows = 0usize;
    let mut copy = |transfers: &mut [execution::io::Transfer<'_>]| -> Result<()> {
        live()?;
        backing.copy_guest(machine, stops, Duration::from_secs(2), transfers)?;
        windows += 1;
        Ok(())
    };
    let word = |bytes: &[u8], offset: usize| {
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
    };
    let check = |bytes: &[u8]| -> Result<()> {
        let atomic = word(bytes, 0x3c);
        if !matches!(atomic, 0x5555_5555_5555_5555 | 0xaaaa_aaaa_aaaa_aaaa) {
            return Err(format!(
                "I/O fixture torn split-atomic snapshot: {atomic:#018x}"
            ));
        }
        Ok(())
    };
    let mut bytes = [0u8; 0x240];
    // First observe actual execution of the shared function on every participant, so patching
    // it later exercises invalidation of translated code rather than a first compilation.
    loop {
        copy(&mut [Read {
            gpa: base,
            bytes: &mut bytes,
        }])?;
        check(&bytes)?;
        if (0..started.len())
            .all(|v| word(&bytes, 0x100 + 8 * v) != 0 && word(&bytes, 0x200 + 8 * v) == 1)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let before: Vec<_> = (0..started.len())
        .map(|v| word(&bytes, 0x100 + 8 * v))
        .collect();
    for _ in 0..64 {
        std::thread::sleep(Duration::from_millis(1));
        copy(&mut [Read {
            gpa: base,
            bytes: &mut bytes,
        }])?;
        check(&bytes)?;
    }
    let mut overlap = [0u8; 8];
    copy(&mut [
        Write {
            gpa: base + 0x300,
            bytes: &[1, 2, 3, 4, 5, 6, 7, 8],
        },
        Write {
            gpa: base + 0x302,
            bytes: &[9, 10, 11, 12],
        },
        Read {
            gpa: base + 0x300,
            bytes: &mut overlap,
        },
    ])?;
    if overlap != [1, 2, 9, 10, 11, 12, 7, 8] {
        return Err("I/O fixture ordered overlap failed".into());
    }
    copy(&mut [Write {
        gpa: code + 1,
        bytes: &2u32.to_le_bytes(),
    }])?;
    loop {
        std::thread::sleep(Duration::from_millis(1));
        copy(&mut [Read {
            gpa: base,
            bytes: &mut bytes,
        }])?;
        check(&bytes)?;
        if (0..started.len()).all(|v| word(&bytes, 0x200 + 8 * v) == 2) {
            break;
        }
    }
    let after: Vec<_> = (0..started.len())
        .map(|v| word(&bytes, 0x100 + 8 * v))
        .collect();
    if before.iter().zip(&after).any(|(a, b)| b <= a) {
        return Err("I/O fixture no guest progress between snapshots".into());
    }
    // This is the last window: after release a participant may end immediately.
    copy(&mut [Write {
        gpa: base,
        bytes: &[1],
    }])?;
    Ok(json!({
        "windows": windows,
        "snapshots": 64,
        "progress_before": before,
        "progress_after": after,
        "ordered_overlap": true,
        "code_observed": 2,
    }))
}

/// The launch keys run-program uses ([`super::launch`] lists the others a launch gives as not used here): the program
/// description is the machine, so of the launch only RAM, the shadow pool, the store, the floating-point mode and the
/// debug settings that reach the library.
pub(crate) const PROGRAM_USES: &[&str] = &[
    "machine.ram",
    "machine.shadow_pool_pages",
    "machine.shared_code_mib",
    "engine.fp",
    "engine.speculation_barriers",
    "debug.translation",
    "debug.store",
    "debug.pool",
    "debug.pcid",
    "debug.memory",
    "debug.run.perf_log",
    "debug.run.watchdog",
    "debug.run.counters",
];

/// The template pool: off in run-program unless the launch gives `debug.pool.enabled` (natemu's default is on).
pub(crate) fn pool(cfg: &natemu_launch::config::Config) -> bool {
    cfg.gave("debug.pool.enabled") && cfg.debug.pool.enabled
}

pub(crate) fn run(resident: &str, args: Args, cfg: &natemu_launch::config::Config) -> Result<()> {
    let (t, capped) = (&cfg.debug.translation, args.max_instructions.is_some());
    super::not_overruled(cfg, "tier0", capped && t.tier0, "the block cap")?;
    super::not_overruled(cfg, "promotion", capped && t.promotion, "the block cap")?;
    super::not_overruled(cfg, "check_reuse", args.code_shape && !t.check_reuse, "--code-shape")?;
    // The launch's settings, with run-program's defaults where it gives none.
    let pool = pool(cfg);
    let check_reuse = cfg.debug.translation.check_reuse;
    let page_currency = cfg.debug.translation.page_currency.word();
    let fp = cfg.fp;
    let speculation_barriers = cfg.speculation_barriers.unwrap_or(false);
    let (shadow_pool_pages, shared_code_mib) =
        (cfg.shadow_pool_pages.unwrap_or(natemu_abi::shadow::POOL_MAX_PAGES), cfg.shared_code_mib);
    let watchdog_time = cfg.debug.run.watchdog_or(std::time::Duration::from_secs(10));
    if let Some(path) = &cfg.debug.run.perf_log {
        natemu::perf::enable(path)?;
        natemu::perf::mark("main");
    }
    let Args {
        fexc,
        description,
        max_instructions,
        code_shape,
        strict,
        entry_ends,
        device_at,
        mapped_at,
        mapped_control_at,
        irq_source,
        lost,
        code_bytes,
        target,
        forge,
        forge_stop,
        ignore_kicks,
        deadline_ms,
        kicked,
        kicks,
        every_us,
        jitter_us,
        ..
    } = args;
    let (fexc, description) = (&fexc, &description);
    // L4a: whether the asynchronous test source's requests veto ending halted vCPUs. L5: the lost-tick policies.
    let (irq_veto, lost) = (
        !args.irq_source_no_veto,
        lost.unwrap_or(crate::clock::LostTicks::DEFAULT),
    );
    // M1: the VM's guest RAM (`machine.ram`) and where the driver starts placing pages.
    let ram_bytes = cfg.ram.unwrap_or(2 << 30);
    let place = args.place;
    let forged = match &args.forge_entry {
        Some(words) => Some(
            words
                .split(',')
                .map(|w| u32::from_str_radix(w.trim_start_matches("0x"), 16))
                .collect::<std::result::Result<Vec<u32>, _>>()
                .map_err(|_| "--forge-entry: hex words")?,
        ),
        None => None,
    };
    let signal_at = args
        .kill_compiler
        .map(|n| (n, SIGKILL))
        .or(args.stall_compiler.map(|n| (n, SIGSTOP)));
    let mut kick_events: Vec<u64> = Vec::new();
    for e in args.kick_events.iter().flat_map(|e| e.split(',')) {
        kick_events.push(match e {
            "nmi" => execution::NMI,
            v => number(v)
                .ok()
                .filter(|v| (16..256).contains(v))
                .ok_or(format!("--kick-events {e}: a vector 0x10..0xff or nmi"))?,
        });
    }
    let device_tamper = args.tamper.as_deref() == Some("mmio");
    let tamper: Option<Tamper> = args.tamper.as_deref().map(|kind| match kind {
        "offset" => tamper_offset,
        "system" => tamper_system,
        "mmio" => tamper_mmio,
        "next-page" => tamper_next_page,
        "site" => tamper_site,
        "site-kind" => tamper_site_kind,
        "dispatch" => tamper_dispatch,
        "target" => tamper_target,
        other => unreachable!("--tamper {other}: not in its value parser"),
    });
    let tamper_after = args.tamper_after.as_deref();
    let forged_entry = if forge_stop {
        Some(vec![exec::STOP_WORD])
    } else {
        forged
    };
    if let Some(words) = &forged_entry {
        FORGED_ENTRY
            .set(words.clone())
            .map_err(|_| "forged entry set twice")?;
    }
    let d = parse(&fs::read_to_string(description).map_err(|e| e.to_string())?)?;
    let n = d.cpus.len();
    if args.rewrite_mmio.is_some() && (n != 1 || !d.spaces[d.cpus[0].space].identity) {
        return Err("--rewrite-mmio requires one identity-mapped vCPU".into());
    }
    if args.io_pending && n != 2 {
        return Err("pending compiler fixture requires two vCPUs".into());
    }
    if args.io_quiet && n != 2 {
        return Err("quiet fixture requires two vCPUs".into());
    }
    if args.io_stress
        && (!(n == 2 || n == 4)
            || !(1..=512).contains(&args.io_stress_cycles)
            || args.io_stress_seed == 0
            || (args.io_stress_forced && args.io_stress_cycles > 64))
    {
        return Err(
            "stress requires N2/N4, nonzero seed, 1..512 normal or 1..64 forced cycles".into(),
        );
    }
    if args.flush_peers && !matches!(n, 2 | 4) {
        return Err("--flush-peers requires 2 or 4 vCPUs".into());
    }
    let s3b_spec = args.s3b_test.as_deref().map(program_s3b::Spec::parse).transpose()?;
    let s3b_hook = s3b_spec.as_ref().map(|spec| {
        Arc::new(program_s3b::S3bHook {
            hold_page_vcpu: spec.hold_page_vcpu(),
            hold_port_vcpu: spec.hold_port_vcpu(),
            hold_step_vcpu: spec.hold_step_vcpu(),
            hold_step_rip: spec.hold_step_rip(),
            ..Default::default()
        })
    });
    let pending_compiler = args.io_pending.then(program_pending::Control::new);
    if args.io_disk.is_some() || args.io_net || args.io_pending || args.io_quiet || args.io_stress {
        let total = d
            .cpus
            .iter()
            .flat_map(|c| d.spaces[c.space].memory.iter())
            .try_fold(0usize, |n, (_, bytes)| n.checked_add(bytes.len()));
        if total.is_none_or(|n| n > 4 * 1024 * 1024) {
            return Err("I/O fixture post-VM snapshot exceeds 4 MiB".into());
        }
    }
    if let Some(base) = args.io_windows {
        if !(1..=4).contains(&n)
            || base.checked_add(0x308).is_none()
            || args.io_window_code.unwrap().checked_add(5).is_none()
        {
            return Err("I/O fixture requires 1..4 vCPUs and nonoverflowing addresses".into());
        }
    }
    if kicked.iter().any(|&v| v >= n) {
        return Err(format!("--kick-vcpu: {n} vCPUs"));
    }
    if place % 4096 != 0 || place == 0 || !exec::ram_contains(ram_bytes, place) {
        return Err(format!(
            "--place {place:#x}: a nonzero page inside guest RAM"
        ));
    }
    if let Some(&(_, gpa, _)) = d
        .spaces
        .iter()
        .flat_map(|s| &s.mmio)
        .find(|m| exec::ram_contains(ram_bytes, m.1))
    {
        return Err(format!("mmio page {gpa:#x} is guest RAM"));
    }
    require_vcpus(n)?;
    // M2 Part 2: the program description's firmware image, in its shared space only.
    if d.spaces.iter().skip(1).any(|s| !s.firmware.is_empty()) {
        return Err("firmware: an item of the shared space (before the first cpu line)".into());
    }
    let firmware = d.spaces[0].firmware.as_slice();
    if d.spaces.iter().skip(1).any(|s| s.legacy_rom.is_some()) {
        return Err("legacy_rom: an item of the shared space (before the first cpu line)".into());
    }
    if let Some((gpa, bytes)) = &d.spaces[0].legacy_rom {
        let range = (gpa & !4095, (gpa + bytes.len() as u64).next_multiple_of(4096));
        if bytes.is_empty() || !exec::legacy_rom_valid(range) || !firmware.is_empty() {
            return Err(format!("legacy_rom {gpa:#x}: nonempty bytes in whole pages inside the legacy hole, without a firmware image"));
        }
    }
    // The VM's debug settings: the launch's, with the run's own pool and reuse check (`--code-shape` checks reuse too).
    let debug = {
        let mut d = cfg.debug.clone();
        d.pool.enabled = pool;
        d.translation.check_reuse = code_shape || check_reuse;
        // A `--max-block` / `max_instructions` cap requires every block to obey the host compiler's
        // instruction-count limit; EL1 Tier-0 and Variant C multiblock regions do not implement that cap.
        if max_instructions.is_some() {
            d.translation.tier0 = false;
            d.translation.promotion = false;
        }
        std::sync::Arc::new(d)
    };
    let backing = match args.guest_state_alias {
        Some(va) => execution::prepare_with_guest_state_alias(
            resident,
            code_bytes,
            n,
            ram_bytes as usize,
            va,
            pool,
            firmware,
            shadow_pool_pages,
            shared_code_mib,
            debug.clone(),
        )?,
        None => execution::prepare_with_firmware(
            resident,
            code_bytes,
            n,
            ram_bytes as usize,
            pool,
            firmware,
            shadow_pool_pages,
            shared_code_mib,
            debug.clone(),
        )?,
    };
    if let Some((gpa, bytes)) = &d.spaces[0].legacy_rom {
        backing.write_legacy_rom(*gpa, bytes);
    }
    let flush_peers = args.flush_peers.then(|| {
        let mut bases = [0usize; cache::MAX_VCPUS];
        for v in 0..n {
            bases[v] = backing.vcpu_offset(v);
        }
        Arc::new(program_flush::Peers::new(Some(backing.store_header_offset()), bases))
    });
    // One answer map for the vCPUs under the pool (its entries are the answers other vCPUs compiled).
    let answers = std::sync::OnceLock::new();
    // SAFETY: the builder and the tables it makes are dropped before `backing` (this function owns both).
    let mut builder = Builder {
        ram: unsafe { backing.ram() },
        next: place,
        top: exec::ram_end(ram_bytes),
        reserved: Default::default(),
    };
    // Identity-mapped pages first: the allocator never hands them out (the logging pages of identity spaces too).
    for c in d.cpus.iter().filter(|c| d.spaces[c.space].identity) {
        for page in identity_pages(&d.spaces[c.space], c.rip) {
            if !exec::ram_contains(ram_bytes, page) || page == 0 {
                return Err(format!(
                    "identity page {page:#x} outside guest RAM (or page 0, or the legacy hole)"
                ));
            }
            if page == LOG_IDENTITY + LOG_HANDLERS
                || log_pages(n).contains(&(page.wrapping_sub(LOG_IDENTITY)))
            {
                return Err(format!(
                    "identity page {page:#x} is the driver's logging IDT"
                ));
            }
            builder.reserved.insert(page);
        }
        builder
            .reserved
            .extend(log_pages(n).into_iter().map(|o| LOG_IDENTITY + o));
    }
    // M3: one test device per distinct `mmio` page, registered for every vCPU.
    let mut test_devices: BTreeMap<u64, Arc<Mutex<TestDevice>>> = BTreeMap::new();
    let mut registry = Devices::new(ram_bytes);
    let items = d
        .spaces
        .iter()
        .flat_map(|s| s.mmio.iter().filter(|m| m.2))
        .map(|m| m.1);
    for gpa in items.chain(device_at.iter().copied()) {
        if !test_devices.contains_key(&gpa) {
            let device = Arc::new(Mutex::new(TestDevice::new()));
            registry.register(gpa, 4096, device.clone())?;
            test_devices.insert(gpa, device);
        }
    }
    let s3b_defer = if s3b_spec.as_ref().is_some_and(|s| s.mode == "deferred-device") {
        let first = test_devices
            .values()
            .next()
            .ok_or("--s3b-test deferred-device requires --device-at or mmio page")?;
        let defer = Arc::new(super::test_devices::DeferControl::new());
        first.lock().unwrap().defer = Some(defer.clone());
        Some(defer)
    } else {
        None
    };
    let s3b_port_reads = if s3b_spec.as_ref().is_some_and(|s| s.mode == "ins-split") {
        let reads = Arc::new(AtomicU64::new(0));
        registry.register_ports(
            0x220,
            4,
            Arc::new(Mutex::new(super::test_devices::FixedPortDevice {
                value: 0x5566_7788,
                reads: reads.clone(),
            })),
        )?;
        Some(reads)
    } else {
        None
    };
    // L3: COM1, a 16550A at 3F8H (output reported as `uart`); the unassigned rule, or with `--strict-unassigned` stops.
    let uart = Arc::new(Mutex::new(crate::uart::Uart::new()));
    // L4a: the I/O APIC, the 8259 pair and their wires; the UART's IRQ4 into them.
    let irqs = crate::irq::install(&mut registry, backing.memory(), n, &uart)?;
    // L4b: the PIT and port 61H, the RTC, the ACPI PM block and reset register.
    let board = crate::clock::install(&mut registry, &irqs, lost, &uart, false, false)?;
    if let Some(port) = irq_source {
        let mut source = super::test_devices::TestSource::new(&irqs);
        source.veto = irq_veto;
        registry.register_ports(port as u32, 8, Arc::new(Mutex::new(source)))?;
    }
    // Mapped device memory: each `--mapped-at` region's object, outside RAM and every device page of the driver's, page
    // aligned; the control page of region 0, a registered device.
    let mut mapped = Vec::new();
    for &(gpa, len) in &mapped_at {
        let memory = natemu::pci::DeviceMemory::new(len)?;
        let end = gpa.checked_add(len).filter(|&e| gpa % 4096 == 0 && e <= exec::FIRMWARE_END);
        // (ROM decodes before a region: the firmware image and the legacy ROM range are refused here.)
        let rom = |p: u64| {
            p >= exec::FIRMWARE_END - firmware.len() as u64
                || d.spaces[0].legacy_rom.as_ref().is_some_and(|(at, b)| (at & !4095..at + b.len() as u64).contains(&p))
        };
        let clear = |p: u64| {
            !exec::ram_contains(ram_bytes, p) && !rom(p) && registry.find(p).is_none() && Some(p) != mapped_control_at
        };
        if end.is_none() || !(gpa..end.unwrap()).step_by(4096).all(clear) {
            return Err(format!("--mapped-at {gpa:#x},{len:#x}: page-aligned, below 4 GiB, outside RAM, ROM, the control page and the devices"));
        }
        let view = memory.view()?;
        mapped.push((gpa, memory, view));
    }
    let mut mapped_control = None;
    if let Some(gpa) = mapped_control_at {
        // `MOVE`'s bases: page-aligned, below the chipset's pages (FEC00000H up), every page outside RAM, the firmware
        // image, the legacy ROM range, the test devices' pages and this page (the registry is fixed before any vCPU runs;
        // the I/O APIC, HPET and xAPIC pages lie above the limit).
        let len = mapped[0].1.len();
        let image = exec::FIRMWARE_END - firmware.len() as u64;
        let legacy = d.spaces[0].legacy_rom.as_ref().map(|(at, b)| (at & !4095, at + b.len() as u64));
        let devices: Vec<u64> = test_devices.keys().copied().collect();
        let allowed = move |base: u64| {
            base % 4096 == 0
                && base.checked_add(len).is_some_and(|end| end <= 0xFEC0_0000.min(image))
                && (base..base + len).step_by(4096).all(|p| {
                    !exec::ram_contains(ram_bytes, p)
                        && !legacy.is_some_and(|(a, b)| (a..b).contains(&p))
                        && !devices.contains(&p)
                        && p != gpa
                })
        };
        let control = super::test_devices::MappedControl::new(mapped[0].1.clone(), Box::new(allowed))?;
        mapped_control = Some((control.target.clone(), control.publishes.clone(), control.halted_at_publish.clone()));
        registry.register(gpa, 4096, Arc::new(Mutex::new(control)))?;
    }
    #[cfg(not(feature = "io-test-hooks"))]
    if args.mapped_hold.is_some() {
        return Err("--mapped-hold needs an io-test-hooks build".into());
    }
    let io_control = args
        .io_script
        .as_deref()
        .map(|s| {
            // `hold-publish-*`: the backend schedule holds the first call until this driver's
            // publication hook is armed (below); the suffix names the event that releases it.
            natemu::virtio::testing::Control::new(if s.starts_with("hold-publish-") {
                "hold-publish"
            } else {
                s
            })
        })
        .transpose()?;
    let publish_release = args
        .io_script
        .as_deref()
        .and_then(|s| s.strip_prefix("hold-publish-"))
        .map(|kind| match kind {
            "reset" => "reset-deferred",
            "disable" => "disable-deferred",
            _ => "power-poll",
        });
    #[cfg(not(feature = "io-test-hooks"))]
    if publish_release.is_some() {
        return Err("hold-publish schedules need an io-test-hooks build".into());
    }
    #[cfg(not(feature = "io-test-hooks"))]
    if args.miss_hold.is_some() {
        return Err("--miss-hold needs an io-test-hooks build".into());
    }
    let publish_held = publish_release.map(|_| Arc::new(AtomicBool::new(false)));
    let io_disk = if let Some(path) = &args.io_disk {
        let resource = natemu::virtio::BLOCK_RESOURCE;
        let disk =
            natemu::virtio::Virtio::block(irqs.clone(), resource.gsi as usize, Path::new(path))?;
        disk.test_control(io_control.as_ref().unwrap().clone())?;
        registry.register(resource.base.into(), 4096, disk.device())?;
        registry.register_ports(
            0x600,
            2,
            Arc::new(Mutex::new(super::test_devices::IoControl(
                io_control.as_ref().unwrap().clone(),
                publish_held.clone(),
            ))),
        )?;
        Some(disk)
    } else {
        None
    };
    let (io_net, packet_port) = if args.io_net {
        let resource = natemu::virtio::NET_RESOURCE;
        // The frontend fixtures' echo endpoint takes plain frames: no offloads.
        let (net, port) = natemu::virtio::Virtio::network(
            irqs.clone(),
            resource.gsi as usize,
            [2, 0, 0, 0, 0, 1],
            natemu::virtio::Offloads::default(),
        )?;
        registry.register(resource.base.into(), 4096, net.device())?;
        (Some(net), Some(port))
    } else {
        (None, None)
    };
    let packet_trace = Arc::new(program_net::Trace::default());
    let net_hold = args.io_net_hold.as_ref().map(|kind| {
        Arc::new(program_net::Hold::new(
            kind == "power",
            packet_trace.clone(),
        ))
    });
    if let Some(hold) = &net_hold {
        registry.register_ports(
            0x600,
            1,
            Arc::new(Mutex::new(program_net::HoldPort(hold.clone()))),
        )?;
    }
    let packet_arrival = args
        .io_net_arrival
        .as_ref()
        .map(|path| {
            std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(program_net::Arrival::new)
        })
        .transpose()?;
    registry.strict = strict;
    let registry = registry.freeze();
    // A space is built for the first vCPU using it (its rip places `code` bodies).
    let mut spaces: Vec<Option<Tables>> = d.spaces.iter().map(|_| None).collect();
    let mut ends = Vec::new();
    for c in &d.cpus {
        // A wait-for-SIPI section shares the space of an earlier one (`parse`) and has no end of its own.
        if c.wait_sipi {
            ends.push(None);
            continue;
        }
        if spaces[c.space].is_none() {
            spaces[c.space] = Some(match &c.machine {
                Some(m) => Tables::physical(
                    &builder,
                    ram_bytes,
                    &d.spaces[c.space],
                    m.windows.iter().copied(),
                    &test_devices,
                )?,
                None => build(
                    &mut builder,
                    &d.spaces[c.space],
                    c.rip,
                    c.nxe,
                    &test_devices,
                )?,
            });
        }
        // A machine section's ends are its `stop` items, answered by its hook.
        ends.push(match c.machine {
            Some(_) => None,
            None => Some(stop_at(&d.spaces[c.space], c.rip)?),
        });
    }
    let stop_at = ends;
    // The logging IDT's pages, after every space (the spaces' own pages keep their places): one set for the driver-built
    // spaces, the identity set for identity spaces.
    let mut log_gpa: Option<Vec<u64>> = None;
    for (k, t) in spaces.iter_mut().enumerate() {
        let Some(t) = t.as_mut().filter(|t| !t.physical) else {
            continue;
        };
        let identity = d.spaces[k].identity;
        let base = log_base(identity);
        let pages = log_pages(n);
        let gpas = match (identity, &log_gpa) {
            (true, _) => pages.iter().map(|o| base + o).collect(),
            (false, Some(g)) => g.clone(),
            (false, None) => log_gpa
                .insert(
                    pages
                        .iter()
                        .map(|_| builder.page())
                        .collect::<Result<Vec<_>>>()?,
                )
                .clone(),
        };
        let nx = if d.cpus.iter().find(|c| c.space == k).is_some_and(|c| c.nxe) {
            NO_EXECUTE
        } else {
            0
        };
        for (o, gpa) in pages.iter().zip(gpas) {
            t.map_at(&mut builder, base + o, gpa, WRITABLE | nx)?;
        }
        for (offset, bytes) in log_images(base, n) {
            t.copy_in(base + offset, &bytes);
        }
    }
    backing.host_flush();
    for (v, c) in d.cpus.iter().enumerate() {
        // 4-level paging; user mode, NX and WP on unless the section says otherwise. A machine section: as it says.
        let bit = |on: bool, value: u64| if on { value } else { 0 };
        let driver_cpu = || Cpu {
                gpr: c.gpr,
                rip: c.rip,
                rflags: c.rflags | 2 | if c.interrupts { 0x200 } else { 0 },
                cr0: exec::CR0_PE
                    | exec::CR0_ET
                    | exec::CR0_PG
                    | bit(c.wp, exec::CR0_WP)
                    | bit(c.ne, exec::CR0_NE),
                cr3: spaces[c.space].as_ref().unwrap().cr3,
                cr4: exec::CR4_PAE
                    | bit(c.smep, exec::CR4_SMEP)
                    | bit(c.sse, exec::CR4_OSFXSR | exec::CR4_OSXMMEXCPT)
                    | bit(c.fsgsbase, 1 << 16)
                    | bit(c.xcr0 != 0, exec::CR4_OSXSAVE),
                efer: exec::EFER_LME | exec::EFER_LMA | bit(c.nxe, exec::EFER_NXE),
                cpl: c.cpl,
                xmm: c.xmm,
                mxcsr: c.mxcsr,
                fcw: exec::FCW_INIT,
                xcr0: if c.xcr0 != 0 {
                    c.xcr0
                } else {
                    natemu_abi::cpu_profile::XCR0_RESET
                },
                no_afp: 0,
                accurate_fp: 0,
                stack_traps: 0,
                cr2: 0,
                cr8: 0,
                dr: exec::DR_RESET,
                seg: {
                    let mut seg = exec::flat_segments(c.cpl);
                    if c.compat32 && c.cpl == 3 {
                        let data = exec::Segment::loaded(0x1b, 0x00cf_f300_0000_ffff);
                        seg[exec::SREG_CS] = exec::Segment::loaded(0x23, 0x00cf_fb00_0000_ffff);
                        seg[exec::SREG_DS] = data;
                        seg[exec::SREG_ES] = data;
                    }
                    (seg[exec::SREG_FS].base, seg[exec::SREG_GS].base) = (c.fs_base, c.gs_base);
                    seg
                },
                ldtr: exec::LDTR_RESET,
                tr: exec::Segment {
                    selector: 0x30 + 16 * v as u16,
                    attributes: 0x8b,
                    limit: 0x67,
                    base: log_base(d.spaces[c.space].identity) + log_tss(v),
                },
                gdtr: exec::Table {
                    base: log_base(d.spaces[c.space].identity),
                    limit: (0x30 + 16 * n.max(4) - 1) as u64,
                },
                idtr: exec::Table {
                    base: log_base(d.spaces[c.space].identity) + 0x1000,
                    limit: 0xfff,
                },
                mov_ss: 0,
            };
        let start = match &c.machine {
            Some(m) => m.cpu(c),
            None if c.wait_sipi => MachineState::power_on().1,
            None => driver_cpu(),
        };
        execution::set_cpu(backing.vcpu(v), start, speculation_barriers)?;
        execution::set_lapic(
            backing.vcpu(v),
            natemu_abi::lapic::Lapic {
                svr: c.svr,
                reinject: u64::from(lost.lapic),
                ..natemu_abi::lapic::RESET
            },
        );
        let mut state: State = backing.vcpu(v).read_record(exec::STATE_OFFSET);
        state.mailbox = c.mailbox;
        if c.mailbox != 0 {
            // X4: the firmware's wake state (`boot::ap_wake`, as `boot-linux`'s APs), over the section's paging and segments.
            state.cpu = crate::boot::ap_wake(state.cpu);
            state.cpu.rip = c.rip;
            execution::set_wake(backing.vcpu(v), c.mailbox, state.cpu);
        }
        backing.vcpu(v).write_record(exec::STATE_OFFSET, state);
        if c.wait_sipi {
            execution::wait_for_sipi(backing.vcpu(v));
        }
    }

    let mut machine = backing.machine(&mapped.iter().map(|m| m.1.clone()).collect::<Vec<_>>())?;
    let promotion_bells = debug.translation.promotion;
    if promotion_bells {
        machine.bells()?;
        let bell_off = exec::cache::LOOKUP_OFFSET
            + exec::cache::CONTROL
            + std::mem::offset_of!(exec::cache::Control, bell_intid);
        for v in 0..n {
            backing
                .vcpu(v)
                .write_record(bell_off, u64::from(machine.bell_intid(v)));
        }
    }
    let machine = machine;
    // Every region's entry, before any vCPU runs (a table never published has no region: `mmio::mapped`).
    for (i, (gpa, memory, _)) in mapped.iter().enumerate() {
        backing.mapped_regions().publish(
            i,
            exec::cache::MappedRegion {
                base: *gpa,
                len: memory.len(),
                alias: machine.mapping().aliases[i].0,
                enabled: 1,
            },
        );
    }
    if let Some((target, ..)) = &mapped_control {
        let _ = target.set((backing.mapped_table(), machine.mapping().aliases[0].0, backing.halted_view(), n));
    }
    irqs.attach(machine.doorbell());
    // Pre-publish every vCPU's initial stop_at and hook fences before any vCPU runs so a
    // fast Tier-0 vCPU setting `direct_links_made()` never causes a slower peer's initial
    // `cache::publish_limits` call to trigger a spurious mid-run VM-wide store flush.
    for v in 0..n {
        let handlers = match d.cpus[v].machine {
            Some(_) => 0,
            None => log_base(d.spaces[d.cpus[v].space].identity) + LOG_HANDLERS,
        };
        let handler_range = handlers..handlers + if handlers == 0 { 0 } else { 0x1000 };
        let points = d.cpus[v]
            .switches
            .iter()
            .map(|&(r, _)| r)
            .chain(d.cpus[v].posts.iter().map(|&(r, _)| r))
            .chain(d.cpus[v].machine.iter().flat_map(|m| m.stops.iter().copied()))
            .map(|r| r..r + 1);
        let mut fences = [[0u64; 2]; exec::cache::store::LIMITS - 1];
        for (f, r) in fences
            .iter_mut()
            .zip(std::iter::once(handler_range).filter(|h| !h.is_empty()).chain(points))
        {
            *f = [r.start, r.end];
        }
        backing.pre_publish_limits(v, stop_at[v], fences);
    }
    let stops = execution::Stops::new(&backing);
    // vCPU v passed the start barrier: every vCPU exists. A kicker waits for it: an SPI rung while vCPUs are being
    // created would also find no vCPU to take it. Its end (`Stops::end`, under its kick mutex) stops its kicker.
    let started: Vec<AtomicBool> = (0..n).map(|_| AtomicBool::new(false)).collect();
    let watchdog = watchdog_time;
    let run_vcpu = |v: usize,
                    cpu: &Vcpu,
                    cancelled: &AtomicBool|
     -> Result<(Stop, Compiler, execution::Requests, ProgramHook)> {
        let mut compiler = Compiler::new(Path::new(fexc), cpu, max_instructions, backing.debug())?;
        compiler.deadline = std::time::Duration::from_millis(deadline_ms);
        compiler.shape = code_shape;
        // The suites' code-shape option also checks every answer reused at another RIP (perf chunk 4).
        compiler.check_reuse = code_shape || check_reuse;
        compiler.page_currency = page_currency;
        compiler.accurate_fp = fp;
        // PIC study: the test programs run at CPL 0 too; every privilege level's templates are shared when a second address
        // needs them, so the suites run shared code (`debug.translation.pic` overrides).
        compiler.pic = cache::PIC_ALL;
        if pool {
            compiler.attach_pool(&backing);
            compiler.share_for_backing(&answers, &backing);
        } else {
            compiler.use_backing_allowance(&backing);
        }
        // A machine section has no logging IDT: an empty handler range.
        let handlers = match d.cpus[v].machine {
            Some(_) => 0,
            None => log_base(d.spaces[d.cpus[v].space].identity) + LOG_HANDLERS,
        };
        let mut requests = execution::Requests {
            devices: Some(registry.clone()),
            rips: Some(Default::default()),
            mappings: Some(Default::default()),
            ..Default::default()
        };
        let mut hook = ProgramHook {
            switches: d.cpus[v].switches.iter().copied().collect(),
            posts: d.cpus[v].posts.iter().copied().collect(),
            handlers: handlers..handlers + if handlers == 0 { 0 } else { 0x1000 },
            stops: d.cpus[v]
                .machine
                .as_ref()
                .map_or(vec![], |m| m.stops.clone()),
            doorbell: machine.doorbell(),
            forge_exit: false,
            signal_at: None,
            tamper: None,
            tamper_device: None,
            rewrite_mmio: args.rewrite_mmio.as_deref().map(|phase| {
                (if phase == "page" { exec::REPLY_PAGE } else { exec::REPLY_DEVICE }, builder.ram)
            }),
            tampered: false,
            io_control: io_control.clone(),
            net_hold: net_hold.clone(),
            io_participants: n,
            flush_peers: flush_peers.as_ref().map(|peers| (v, peers.clone())),
            pending_compiler: if v == 0 {
                pending_compiler.clone()
            } else {
                None
            },
            s3b: s3b_hook.as_ref().map(|h| (v, h.clone())),
        };
        if v == target {
            (hook.forge_exit, hook.signal_at) = (forge, signal_at);
            hook.tamper = if forged_entry.is_some() {
                Some(tamper_forge_entry)
            } else {
                tamper
            };
            // M3: the device reply tamper runs on device replies only.
            if device_tamper {
                (hook.tamper, hook.tamper_device) = (None, tamper);
            }
        }
        // A peer that never answers: alive (no watchdog of its own), never stopping.
        let watchdog = if v == target && ignore_kicks {
            std::time::Duration::from_secs(86_400)
        } else {
            watchdog
        };
        let stop = execution::run(
            cpu,
            backing.vcpu(v),
            &mut compiler,
            stop_at[v],
            watchdog,
            &mut requests,
            &stops,
            cancelled,
            &mut hook,
        )?;
        Ok((stop, compiler, requests, hook))
    };
    let body = |v: usize, cpu: &Vcpu, cancelled: &AtomicBool| -> Result<Ran> {
        started[v].store(true, SeqCst);
        let ran = run_vcpu(v, cpu, cancelled);
        let pending = execution::pending_word(backing.memory(), v);
        if let Some(control) = &pending_compiler {
            control.abort();
        }
        if let Some(disk) = &io_disk {
            disk.stop();
        }
        if let Some(net) = &io_net {
            net.stop();
        }
        stops.end(v);
        let (stop, compiler, requests, hook) = ran?;
        if !finished(&stop) && !(entry_ends && interpreter_entry(&stop, backing.vcpu(v))) {
            owners::cancel_owners(cancelled);
        }
        Ok(Ran {
            stop,
            compiles: compiler.compiles,
            region_compiles: compiler.region_compiles,
            region_declined: compiler.region_declined,
            region_decline_reasons: compiler.region_decline_reasons.clone(),
            region_admission_failures: compiler.region_admission_failures,
            slowest: compiler.slowest,
            blocks: requests.blocks,
            ordinary_blocks: requests.ordinary_blocks,
            rips: requests.rips.unwrap_or_default(),
            distinct_mappings: requests.mappings.map_or(0, |m| m.len()),
            tampered: hook.tampered,
            decodes: requests.decodes,
            entropy: requests.entropy,
            pending,
        })
    };
    // HVF's GIC calls never race vCPU create/destroy (`vm.rs`, one lock).
    let prepare = |v: usize| -> Result<Vcpu> {
        let cpu = Vcpu::create()?;
        let answers = !(ignore_kicks && v == target);
        execution::enter(&cpu, backing.vcpu(v), answers)?;
        machine.route(v)?;
        if !answers {
            machine.silence(v)?;
        }
        Ok(cpu)
    };
    // One kicker per kicked vCPU, joined before the VM goes (a protect needs the VM). With `--kick-events`, each kick
    // first posts an event (X2), chosen at random from the list.
    let kickers_left = std::sync::atomic::AtomicUsize::new(kicked.len());
    let all_ended = AtomicBool::new(false);
    let io_active = AtomicBool::new(
        args.io_windows.is_some() || args.io_pending || args.io_quiet || args.io_stress,
    );
    let cancelled = AtomicBool::new(false);
    let promotion_done = AtomicBool::new(false);
    if s3b_spec.as_ref().is_some_and(|s| s.mode == "store-epoch-rollover") {
        backing.set_store_epoch(u64::MAX);
    }
    if s3b_spec.as_ref().is_some_and(|s| s.mode == "store-test-reclaim") {
        let regions = Some(backing.store_regions())
            .filter(|&r| r >= 2)
            .ok_or("--s3b-test store-test-reclaim requires >= 2 store regions")?;
        let last_chunk = (regions - 1) * natemu_abi::execution::cache::store::CHUNKS_PER_REGION;
        let chunk = natemu_abi::execution::cache::store::CHUNK_BYTES;
        backing.set_store_code_fill(last_chunk * chunk);
        backing.set_store_code_limit((last_chunk + 1) * chunk);
    }
    let (kicked, supervision, io_result, disk_result, network_result, s3b_result) =
        std::thread::scope(|scope| {
            struct BellDone<'a>(&'a AtomicBool);
            impl Drop for BellDone<'_> {
                fn drop(&mut self) {
                    self.0.store(true, SeqCst);
                }
            }
            let bell_off = BellDone(&promotion_done);
            let promotion_bell = promotion_bells.then(|| {
                let (blocks, bell, done) = (backing.blocks(), machine.bell(), &promotion_done);
                let interval_us = debug.translation.effective_promotion_interval_us();
                scope.spawn(move || {
                    natemu::sampler::ring_promotion(&blocks, bell, done, n, interval_us)
                })
            });
            let network_worker = io_net.as_ref().map(|net| {
                scope.spawn(|| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        net.run(&backing, &machine, &stops, &cancelled)
                    }))
                    .unwrap_or_else(|_| Err("network owner panicked".into()));
                    if result.is_err() {
                        net.stop();
                        owners::cancel_owners(&cancelled);
                    }
                    result
                })
            });
            let packet_worker = packet_port.map(|port| {
                let (trace, cancelled, net) = (&packet_trace, &cancelled, io_net.as_ref().unwrap());
                let arrival = packet_arrival.as_ref();
                let hold = net_hold.as_deref();
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        program_net::echo(port, trace, arrival, hold)
                    }))
                    .unwrap_or_else(|_| Err("packet endpoint panicked".into()));
                    if result.is_err() {
                        net.stop();
                        owners::cancel_owners(cancelled);
                    }
                    result
                })
            });
            let disk_worker = io_disk.as_ref().map(|disk| {
                scope.spawn(|| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        disk.run(&backing, &machine, &stops, &cancelled)
                    }))
                    .unwrap_or_else(|_| Err("disk owner panicked".into()));
                    if result.is_err() {
                        owners::cancel_owners(&cancelled);
                    }
                    result
                })
            });
            #[cfg(feature = "io-test-hooks")]
            if let (Some(spec), Some((_, publishes, _))) = (args.mapped_hold.as_deref(), &mapped_control) {
                let (backing, ended) = (&backing, &all_ended);
                scope.spawn(move || mapped_hold(backing, publishes, spec, ended));
            }
            #[cfg(feature = "io-test-hooks")]
            if let Some(spec) = args.miss_hold.as_deref() {
                let (backing, machine, stops, ended) = (&backing, &machine, &stops, &all_ended);
                scope.spawn(move || miss_hold(backing, machine, stops, spec, ended));
            }
            #[cfg(feature = "io-test-hooks")]
            if let Some(release) = publish_release {
                let (backing, control, held, ended) = (
                    &backing,
                    io_control.as_deref().unwrap(),
                    publish_held.as_deref().unwrap(),
                    &all_ended,
                );
                scope.spawn(move || publish_hold(backing, control, held, release, ended));
            }
            let s3b_worker = s3b_spec.as_ref().map(|spec| {
                let (backing, machine, stops, ended, cancelled, hook, defer, port_reads) = (
                    &backing,
                    &machine,
                    &stops,
                    &all_ended,
                    &cancelled,
                    s3b_hook.as_deref().unwrap(),
                    s3b_defer.as_ref(),
                    s3b_port_reads.as_ref(),
                );
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        program_s3b::run(spec, backing, machine, stops, ended, hook, defer, port_reads)
                    }))
                    .unwrap_or_else(|_| Err("S3b test controller panicked".into()));
                    if result.is_err() {
                        hook.aborted.store(true, SeqCst);
                        if let Some(d) = defer {
                            d.aborted.store(true, SeqCst);
                        }
                        owners::cancel_owners(cancelled);
                    }
                    result
                })
            });
            let io_worker = args
                .io_windows
                .or(args.io_pending.then_some(program_pending::BASE))
                .or(args.io_quiet.then_some(program_quiet::BASE))
                .or(args.io_stress.then_some(program_io_stress::BASE))
                .map(|base| {
                    let (backing, machine, stops, started, all_ended, cancelled, io_active) = (
                        &backing, &machine, &stops, &started, &all_ended, &cancelled, &io_active,
                    );
                    let code = args.io_window_code;
                    let pending = pending_compiler.as_ref();
                    let quiet = args.io_quiet;
                    let stress = args.io_stress;
                    let (cycles, seed, forced) = (
                        args.io_stress_cycles,
                        args.io_stress_seed,
                        args.io_stress_forced,
                    );
                    scope.spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(control) = pending {
                                program_pending::run(
                                    control, backing, machine, stops, started, all_ended,
                                )
                            } else if quiet {
                                program_quiet::run(backing, machine, stops, started, all_ended)
                            } else if stress {
                                program_io_stress::run(
                                    backing, machine, stops, started, all_ended, cycles, seed,
                                    forced,
                                )
                            } else {
                                io_windows(
                                    backing,
                                    machine,
                                    stops,
                                    started,
                                    all_ended,
                                    base,
                                    code.unwrap(),
                                )
                            }
                        }))
                        .unwrap_or_else(|_| Err("I/O fixture owner panicked".into()));
                        if result.is_err() {
                            owners::cancel_owners(cancelled);
                        }
                        io_active.store(false, SeqCst);
                        result
                    })
                });
            let kickers: Vec<_> = kicked
                .iter()
                .map(|&v| {
                    let (stops, started, machine, backing, kick_events, kickers_left) = (
                        &stops,
                        &started,
                        &machine,
                        &backing,
                        &kick_events,
                        &kickers_left,
                    );
                    scope.spawn(move || -> Result<()> {
                        struct Done<'a>(&'a std::sync::atomic::AtomicUsize);
                        impl Drop for Done<'_> {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, SeqCst);
                            }
                        }
                        let _done = Done(kickers_left);
                        let mut rng = 0x2545_f491_4f6c_dd1d_u64 ^ (v as u64 + 1) << 32;
                        while !started[v].load(SeqCst) && !stops.ended(v) {
                            std::thread::sleep(std::time::Duration::from_micros(20));
                        }
                        for _ in 0..kicks {
                            let area = backing.vcpu(v);
                            let (taken, acknowledged) = (stops.taken(area), stops.acknowledged(area));
                            if !kick_events.is_empty() && !stops.ended(v) {
                                let _ = execution::post(
                                    backing.memory(),
                                    v,
                                    kick_events[(rng >> 33) as usize % kick_events.len()],
                                    false,
                                );
                            }
                            if !stops.kick(machine, v)? {
                                break;
                            }
                            // Spin briefly, then sleep: a spinning kicker would take a core from the vCPUs.
                            for spins in 0.. {
                                // Acknowledged (a doorbell rung again before that would merge into this one in the GIC) and a
                                // stop taken since (peers' doorbells stop the vCPU too); or the vCPU ended.
                                let moved = stops.taken(area) != taken;
                                if stops.ended(v) {
                                    break;
                                }
                                if moved && stops.acknowledged(area) != acknowledged {
                                    stops.followed(area);
                                    break;
                                }
                                if spins < 1000 {
                                    std::hint::spin_loop();
                                } else {
                                    std::thread::sleep(std::time::Duration::from_micros(20));
                                }
                            }
                            // A random extra 0..J us (xorshift seeded by the vCPU), so kicks land anywhere.
                            rng ^= rng << 13;
                            rng ^= rng >> 7;
                            rng ^= rng << 17;
                            std::thread::sleep(std::time::Duration::from_micros(
                                every_us + rng % (jitter_us + 1),
                            ));
                        }
                        Ok(())
                    })
                })
                .collect();
            // X2: a halted vCPU can only be woken by an event; in this driver every source is a kicker, a vCPU's own
            // `post`/`nmi` items (which a halted vCPU cannot reach), a running vCPU's IPI or a vCPU's own LAPIC timer (X3).
            // X3: once every kicker has ended, the park state of every vCPU not ended is read twice: when both reads are
            // equal and idle (halted, its timer unable to wake it, every post to it seen), no vCPU can run again. (A vCPU
            // that runs again must leave its park, which needs a post it has not seen, made by a vCPU running then, which
            // left its park the same way; the first to leave did so between the reads, which changes its post count.) Each
            // is then asked to end its run (`halted`). One read alone could take a vCPU just woken by a peer as idle.
            // The argument covers only sources that are vCPUs or that veto the decision while they can still fire: every
            // asynchronous host source (the kickers here; L4a's PIT, RTC, UART and device SPIs) must post through
            // `execution::post`, so the posts count sees it, and must keep the decision off while it may still post, as
            // `kickers_left` does.
            let (stops, backing, machine, kickers_left, all_ended, irqs, io_active) = (
                &stops,
                &backing,
                &machine,
                &kickers_left,
                &all_ended,
                &irqs,
                &io_active,
            );
            let (arrival, packet_trace) = (packet_arrival.as_ref(), &packet_trace);
            let idle = scope.spawn(move || -> Result<()> {
                let mut asked = vec![false; n];
                let mut idle_since: Option<(std::time::Instant, Vec<[u64; 2]>)> = None;
                while !all_ended.load(SeqCst) {
                    // (Not `sleep`: the end of the run ends the wait. On an efficiency core macOS stretches it to tens of ms.)
                    std::thread::park_timeout(std::time::Duration::from_millis(1));
                    let read = || {
                        (0..n)
                            .map(|v| {
                                (!stops.ended(v))
                                    .then(|| execution::park_state(backing.memory(), v))
                            })
                            .collect::<Vec<_>>()
                    };
                    let (first, second) = (read(), read());
                    let halted: Vec<usize> = (0..n).filter(|&v| first[v].is_some()).collect();
                    // The vetoes are read after the two reads (L4a): a source that may still fire (a kicker, or an
                    // asynchronous interrupt source's `Irqs::busy` guard) vetoes. A guard is taken by a vCPU's device access,
                    // before that vCPU can halt, or held continuously by a host source while armed; so if every vCPU was idle
                    // across both reads, any guard taken before then is visible here, and none can be taken after (no vCPU
                    // runs). Checked before the reads instead, a guard taken between the check and the reads by a vCPU that
                    // then halted went unseen and its vCPU was ended (`run_l4a.py halt` with a 30 ms delay forced there: red
                    // 5/5; this order: green 5/5).
                    let live = irqs.live();
                    let other_sources = kickers_left.load(SeqCst) != 0 || io_active.load(SeqCst);
                    let vetoed = other_sources || live != 0;
                    if let Some(arrival) = arrival {
                        // Only the production endpoint's lifetime guard may remain. This observer
                        // does not veto termination, touch guest RAM, or ring a doorbell itself.
                        if !other_sources
                            && live == 1
                            && halted.len() == n
                            && halted.iter().all(|&v| {
                                first[v] == second[v] && first[v].is_some_and(execution::idle)
                            })
                        {
                            let states: Vec<_> = first
                                .iter()
                                .map(|p| {
                                    let (word, posts) = p.unwrap();
                                    [word, posts]
                                })
                                .collect();
                            if idle_since
                                .as_ref()
                                .is_none_or(|(_, previous)| *previous != states)
                            {
                                idle_since = Some((std::time::Instant::now(), states.clone()));
                            }
                            let (since, previous) = idle_since.as_ref().unwrap();
                            if since.elapsed() >= std::time::Duration::from_millis(100) {
                                arrival.release(since.elapsed(), previous, &states, packet_trace);
                            }
                        } else {
                            idle_since = None;
                        }
                    }
                    if !vetoed
                        && !halted.is_empty()
                        && halted.iter().all(|&v| {
                            first[v] == second[v] && first[v].is_some_and(execution::idle)
                        })
                    {
                        for &v in halted
                            .iter()
                            .filter(|&&v| !std::mem::replace(&mut asked[v], true))
                        {
                            execution::end_when_halted(backing.memory(), v);
                            stops.kick(machine, v)?;
                        }
                    }
                }
                Ok(())
            });
            let supervision = owners::supervise(n, &prepare, &body, &cancelled);
            drop(bell_off);
            if let Some(t) = promotion_bell {
                t.thread().unpark();
                let _ = t.join();
            }
            if let Some(report) = backing.pool_report() {
                eprintln!("{report}");
            }
            all_ended.store(true, SeqCst);
            idle.thread().unpark();
            if let Some(hook) = &s3b_hook {
                hook.aborted.store(true, SeqCst);
            }
            if let Some(defer) = &s3b_defer {
                defer.aborted.store(true, SeqCst);
            }
            if let Some(control) = &pending_compiler {
                control.abort();
            }
            if let Some(net) = &io_net {
                net.stop();
            }
            let network_result = network_worker
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|_| Err("network owner panicked".into()))
                })
                .transpose();
            let packet_result = packet_worker
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|_| Err("packet endpoint panicked".into()))
                })
                .transpose();
            let network_result = network_result.and(packet_result);
            if let Some(disk) = &io_disk {
                disk.stop();
            }
            let disk_result = disk_worker
                .map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("disk owner panicked".into()))
                })
                .transpose();
            let s3b_result = s3b_worker
                .map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("S3b test controller panicked".into()))
                })
                .transpose();
            let io_result = io_worker
                .map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("I/O fixture owner panicked".into()))
                })
                .transpose();
            let idle = idle.join().unwrap_or(Err("idle watcher panicked".into()));
            for v in 0..n {
                stops.end(v); // a vCPU that never started
            }
            let kicked: Result<()> = kickers
                .into_iter()
                .map(|k| k.join().unwrap_or(Err("kicker panicked".into())))
                .collect();
            let kicked = kicked.and(idle);
            // Every vCPU and kicker has ended: a doorbell still pending is a kick no stop followed.
            let kicked =
                kicked.and_then(|()| (0..n).try_for_each(|v| stops.pending_at_end(&machine, v)));
            (kicked, supervision, io_result, disk_result, network_result, s3b_result)
        });
    // Every vCPU is destroyed (or never created): the VM goes next (no device rings it after this), then the host reads
    // the backing.
    irqs.detach();
    board.stop();
    let destroyed = machine.destroy();
    eprintln!("{}", teardown(n, supervision.as_ref().ok(), destroyed));
    if debug.run.counters {
        backing.report_counters();
        if let Ok(sup) = &supervision {
            for (v, out) in sup.outputs.iter().enumerate() {
                if let Some(ran) = out
                    && (debug.translation.promotion
                        || (ran.region_compiles | ran.region_declined | ran.region_admission_failures)
                            != 0)
                {
                    eprintln!(
                        "natemu-region vcpu {v} compiles {} declined {} admission_failures {}{}",
                        ran.region_compiles,
                        ran.region_declined,
                        ran.region_admission_failures,
                        natemu::execution::format_region_decline_reasons(&ran.region_decline_reasons),
                    );
                }
            }
        }
    }
    if let Some(control) = &io_control {
        eprintln!(
            "io-disk: {}",
            serde_json::to_string(&control.report()).unwrap()
        );
        // Windowless-copy evidence (posts, drain waits, fallbacks) for the lifecycle judge.
        eprintln!(
            "io-counts: {}",
            serde_json::to_string(&backing.io_window_counts()).unwrap()
        );
    }
    if let Some(peers) = &flush_peers {
        peers.check(n)?;
    }
    let supervision = supervision?;
    if let Some(e) = supervision.error {
        if let Err(s3b_err) = s3b_result {
            return Err(format!("{e} (s3b: {s3b_err})"));
        }
        return Err(e);
    }
    let s3b_res = match s3b_result {
        Ok(res) => res,
        Err(e) => {
            let stops: Vec<_> = supervision
                .outputs
                .iter()
                .map(|r| r.as_ref().map(|x| format!("{:?}", x.stop)))
                .collect();
            return Err(format!("{e} [stops: {stops:?}]"));
        }
    };
    if let Some(s3b_res) = s3b_res {
        eprintln!("s3b: {s3b_res}");
    }
    if args.io_net {
        eprintln!("io-net: {}", packet_trace.json());
    }
    if let Some(control) = &pending_compiler {
        eprintln!("io-pending: {}", control.json());
    }
    if io_control.is_some() || args.io_net || args.io_pending || args.io_quiet || args.io_stress {
        // All vCPUs have joined: report architectural progress even when final sync failed.
        let states: Vec<_> = (0..n)
            .map(|v| {
                let cpu = backing.vcpu(v).read_record::<State>(exec::STATE_OFFSET).cpu;
                json!({"rip": Hex(cpu.rip), "gpr": cpu.gpr})
            })
            .collect();
        eprintln!("io-state: {}", Value::Array(states));
        let memories: Vec<Vec<_>> = d
            .cpus
            .iter()
            .map(|c| {
                let table = spaces[c.space].as_ref().unwrap();
                d.spaces[c.space]
                    .memory
                    .iter()
                    .map(|(address, data)| {
                        MemoryBytes::new(*address, &table.copy_out(*address, data.len()))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        eprintln!("io-memory: {}", serde_json::to_string(&memories).unwrap());
    }
    hv(destroyed, "destroy VM")?;
    disk_result?;
    network_result?;
    let io_result = io_result?;
    kicked?;
    let mut out = Vec::new();
    for (v, ran) in supervision.outputs.into_iter().enumerate() {
        let ran = ran.ok_or("vCPU without a result")?;
        let tables = spaces[d.cpus[v].space].as_ref().unwrap();
        let tampering = v == target && (tamper.is_some() || tamper_after.is_some());
        let tampering = tampering || (v == target && forged_entry.is_some());
        let log = log_base(d.spaces[d.cpus[v].space].identity);
        let pending = ran.pending;
        let mut result = report(
            backing.vcpu(v),
            &d.spaces[d.cpus[v].space],
            tables,
            log,
            ran,
            tampering,
            tamper_after.filter(|_| v == target),
        )?;
        if let Some(m) = &d.cpus[v].machine {
            result.machine = Some(machine_result(backing.vcpu(v), m, tables, &result));
        }
        result.startup = startup_result(backing.vcpu(v), d.cpus[v].wait_sipi, pending);
        if !mapped.is_empty() {
            let control: cache::Control = backing.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
            result.mapped_installs = Some(control.mapped_installs);
            result.remaps = Some(control.remaps);
        }
        let m: exec::Mmio = backing.vcpu(v).read_record(exec::MMIO_OFFSET);
        result.kicks = Some(kick_report(backing.vcpu(v), &stops));
        // With test devices, or once the vCPU made a device access (X3: its xAPIC page) or had one refused.
        if !(test_devices.is_empty() && m.completed == 0 && m.status == 0) {
            result.mmio = Some(MmioState {
                completed: m.completed,
                status: exec::mmio::name(m.status),
                // The address only where the host answered for it (a refusal before any request names none).
                address: matches!(m.status, exec::mmio::UNASSIGNED | exec::mmio::DEVICE)
                    .then_some(Hex(m.gpa)),
            });
        }
        out.push(result);
    }
    let devices = test_devices
        .iter()
        .map(|(gpa, d)| {
            let d = d.lock().unwrap();
            TestDeviceReport {
                gpa: Hex(*gpa),
                reads: d.reads[..n].to_vec(),
                writes: d.writes[..n].to_vec(),
                order_errors: d.order_errors,
                log: d
                    .log
                    .iter()
                    .map(|e| (e[0], e[1], e[2], e[3], Hex(e[4])))
                    .collect(),
            }
        })
        .collect::<Vec<_>>();
    let fixture = io_result.map(|result| {
        let name = if args.io_pending {
            "io_pending"
        } else if args.io_quiet {
            "io_quiet"
        } else if args.io_stress {
            "io_stress"
        } else {
            "io_windows"
        };
        Members(vec![(name, result)])
    });
    // L3: port and unassigned-page counts and the UART's output, once there are any.
    let counts = registry.report();
    let output = std::mem::take(&mut uart.lock().unwrap_or_else(|e| e.into_inner()).output);
    let (counts, uart) = if counts.is_empty() && output.is_empty() {
        (None, None)
    } else {
        (
            Some(counts),
            Some(output.iter().map(|b| format!("{b:02x}")).collect()),
        )
    };
    // Mapped device memory: each region, the accesses to its range that reached the host (the unassigned rule's counts:
    // none when every access ran natively), the sum of its words through the second mapping, and its nonzero words.
    let (_, table) = backing.mapped_regions().read();
    let mapped = mapped
        .iter()
        .enumerate()
        .map(|(i, (gpa, memory, view))| {
            let mut words = vec![0u64; (memory.len() / 8) as usize];
            view.read_words(0, &mut words);
            MappedReport {
                base: Hex(table[i].base),
                enabled: table[i].enabled != 0,
                publishes: if i == 0 { mapped_control.as_ref().map_or(0, |(_, n, _)| n.load(SeqCst)) } else { 0 },
                halted_at_publish: if i == 0 {
                    mapped_control.as_ref().map_or(vec![], |(.., h)| h.lock().unwrap().clone())
                } else {
                    vec![]
                },
                len: Hex(memory.len()),
                accesses: registry.page_accesses(*gpa, gpa + memory.len()),
                sum: Hex(super::test_devices::region_sum(view, memory.len())),
                words: words
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| **w != 0)
                    .take(MappedReport::WORDS)
                    .map(|(k, w)| (Hex(8 * k as u64), Hex(*w)))
                    .collect(),
            }
        })
        .collect::<Vec<_>>();
    let extra = RunExtra {
        devices: (!devices.is_empty()).then_some(devices),
        mapped: (!mapped.is_empty()).then_some(mapped),
        fixture,
        io_disk: io_control.as_ref().map(|control| control.report()),
        io_net: args.io_net.then(|| packet_trace.json()),
        counts,
        uart,
    };
    let line = if d.sections {
        serde_json::to_string(&Sections { cpus: out, extra })
    } else {
        serde_json::to_string(&One {
            cpu: out.swap_remove(0),
            extra,
        })
    };
    println!("{}", line.unwrap());
    Ok(())
}
/// A test device's per-vCPU reads and writes, ordering errors and access log `[vcpu, offset, width, write, value]`.
#[derive(Serialize)]
struct TestDeviceReport {
    gpa: Hex,
    reads: Vec<u64>,
    writes: Vec<u64>,
    order_errors: u64,
    log: Vec<(u64, u64, u64, u64, Hex)>,
}
/// A mapped region at the run's end: its base and length, [reads, writes] that reached the host for its range, the sum of
/// its words (read through the object's second mapping) and its first nonzero words, (offset, value).
#[derive(Serialize)]
struct MappedReport {
    base: Hex,
    enabled: bool,
    publishes: u64,
    /// The vCPUs parked in a HLT at the last `MOVE`'s publish.
    halted_at_publish: Vec<usize>,
    len: Hex,
    accesses: [u64; 2],
    sum: Hex,
    words: Vec<(Hex, Hex)>,
}
impl MappedReport {
    const WORDS: usize = 4096;
}
/// The run's members after the vCPUs' results, each where there is one.
#[derive(Serialize)]
struct RunExtra {
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<Vec<TestDeviceReport>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapped: Option<Vec<MappedReport>>,
    /// An I/O fixture's result, under its name.
    #[serde(flatten)]
    fixture: Option<Members<&'static str, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    io_disk: Option<natemu::virtio::testing::ControlReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    io_net: Option<Value>,
    #[serde(flatten)]
    counts: Option<natemu::devices::AccessCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uart: Option<String>,
}
#[derive(Serialize)]
struct Sections {
    cpus: Vec<CpuResult>,
    #[serde(flatten)]
    extra: RunExtra,
}
#[derive(Serialize)]
struct One {
    #[serde(flatten)]
    cpu: CpuResult,
    #[serde(flatten)]
    extra: RunExtra,
}

/// The `teardown:` line, written after the joins (every vCPU thread has returned) and the VM's destroy: of `n` vCPUs,
/// how many joined with a result and how many were destroyed with status 0 (`None`: [`owners::supervise`] failed in
/// setup, before the start barrier, so no vCPU entered and none reports), the VM's destroy status, and the child
/// processes left (`waitpid(-1, WNOHANG)` failing with ECHILD: none, alive or unreaped). A kicker's failure does not
/// change it (it is returned after the line).
fn teardown(n: usize, s: Option<&owners::Supervision<Ran>>, vm: i32) -> String {
    unsafe extern "C" {
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    const WNOHANG: i32 = 1;
    let mut status = 0;
    let children = match unsafe { waitpid(-1, &mut status, WNOHANG) } {
        -1 if std::io::Error::last_os_error().raw_os_error() == Some(10) => "none".to_string(), // ECHILD
        -1 => format!("unknown ({})", std::io::Error::last_os_error()),
        0 => "alive".into(),
        pid => format!("unreaped (pid {pid})"),
    };
    let (joined, destroyed) = s.map_or((0, 0), |s| {
        (
            s.outputs.len(),
            s.destroyed.iter().filter(|d| d.1 == 0).count(),
        )
    });
    format!(
        "teardown: vcpus {n} joined {joined} destroyed {destroyed} vm_destroy {vm} children {children}"
    )
}

/// One vCPU's final state, its space's memory and A/D bits, and its counters, as JSON. With `tamper_after`, corrupts
/// its cache first; with `tampering` the link self-check's verdict is reported, not fatal.
/// `n` bytes at linear `va` through the 4-level tables at `cr3` (the vCPU's own, which a program may have loaded), read
/// only: no A/D update; `None` when a byte is not mapped.
fn linear_bytes(ram: GuestRam, cr3: u64, va: u64, n: usize) -> Option<Vec<u8>> {
    (va..va + n as u64)
        .map(|a| {
            let mut table = cr3 & ADDRESS;
            for level in (1..=4u32).rev() {
                let entry = ram.read::<u64>(table + ((a >> (12 + 9 * (level - 1))) & 511) * 8)?;
                if entry & PRESENT == 0 {
                    return None;
                }
                if level == 2 && entry & LARGE_PAGE != 0 {
                    return ram.read::<u8>(entry & ADDRESS & !(LARGE - 1) | a & (LARGE - 1));
                }
                table = entry & ADDRESS;
            }
            ram.read::<u8>(table | a & 4095)
        })
        .collect()
}
/// A run that reached the logging IDT (`log`: its base) reports the state its frame saved, as the faulting instruction
/// found it (GPRs with RSP from the frame, RIP and RFLAGS from the frame, RF left out), `stop` `guest_fault` with the
/// record (vector, CR2 for #PF, error code, RIP), and `delivered`: the vector, the raw frame (RIP, CS, RFLAGS, RSP, SS,
/// error code or 0), whether it has an error code, the handler's RSP and CPL, and CR2.
fn report(
    area: Area,
    space: &Space,
    guest: &Tables,
    log: u64,
    ran: Ran,
    tampering: bool,
    tamper_after: Option<&str>,
) -> Result<CpuResult> {
    let mut s: State = area.read_record(exec::STATE_OFFSET);
    let mut delivered = None;
    if matches!(ran.stop, Stop::Hooked(LOGGED)) {
        let vector = (s.cpu.rip - log - LOG_HANDLERS) / 16;
        // From the event, not the vector: INT n to an error-code vector pushes none.
        if s.delivered[0] != vector {
            return Err(format!(
                "logged vector {vector}, but the last delivery was vector {}",
                s.delivered[0]
            ));
        }
        let error = s.delivered[1] != u64::MAX;
        let n = if error { 6 } else { 5 };
        let at = s.cpu.gpr[4];
        let frame = linear_bytes(guest.ram, s.cpu.cr3, at, 8 * n).ok_or(format!(
            "logged vector {vector}: its frame at {at:#x} is not mapped"
        ))?;
        let mut w: Vec<u64> = frame
            .chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect();
        if !error {
            w.insert(0, 0);
        }
        let [e, rip, cs, rflags, rsp, ss] = w[..] else {
            unreachable!()
        };
        s.fault = [vector, if vector == 14 { s.cpu.cr2 } else { 0 }, e, rip];
        delivered = Some(Delivered {
            vector,
            frame: hexes(&[rip, cs, rflags, rsp, ss, e]),
            error_code: error,
            handler_rsp: Hex(at),
            cpl: s.cpu.cpl,
            cr2: Hex(s.cpu.cr2),
        });
        (s.cpu.gpr[4], s.cpu.rip, s.cpu.rflags) = (rsp, rip, rflags & !(1 << 16));
    }
    let shared: Shared = area.read_record(SHARED_OFFSET);
    let mut tampered = ran.tampered;
    match tamper_after {
        Some("word") => tampered = corrupt_link_word(area),
        Some(_) => tampered = corrupt_probe_adr(area),
        None => {}
    }
    let (link_points, linked, links_check) = match execution::check_links(area) {
        Ok((points, linked)) => (points, linked, "ok".to_string()),
        Err(e) if tampering => (0, 0, e),
        Err(e) => return Err(e),
    };

    // A guest exception (resident: at an access site or stub; host: instruction fetch) with its record.
    let (kind, reason, fault) = match &ran.stop {
        Stop::Reached => ("reached", String::new(), [0; 4]),
        Stop::Hooked(code) if code & STOPPED != 0 => {
            ("reached", format!("stop {}", code & !STOPPED), [0; 4])
        }
        Stop::FetchFault(Fault::Page { address, error }) => (
            "guest_fault",
            "fetch".into(),
            [14, *address, *error, s.cpu.rip],
        ),
        Stop::FetchFault(Fault::Noncanonical) => {
            ("guest_fault", "fetch".into(), [13, 0, 0, s.cpu.rip])
        }
        Stop::FetchFault(f) => ("fetch_fault", format!("{f:?}"), [0; 4]),
        Stop::NoCode(reason) => ("no_code", reason.clone(), [0; 4]),
        Stop::Hooked(_) => ("guest_fault", "delivered".into(), s.fault),
        Stop::Resident {
            stop: exec::stop::SHUTDOWN,
            ..
        } => ("shutdown", "triple fault".into(), s.fault),
        // (M2 Part 2: an interpreter's typed stop holds its exception or address in the record's `fault`.)
        Stop::Resident {
            stop,
            status,
            detail,
        } => (
            "resident",
            format!(
                "{} status={status} detail={detail}",
                exec::stop::name(*stop)
            ),
            if (exec::stop::INTERP_FAULT..=exec::stop::INTERP_MODE).contains(stop) {
                s.fault
            } else {
                [0; 4]
            },
        ),
        Stop::Watchdog { pc, el0, asked } => {
            let place = if *el0 { "guest" } else { "resident" };
            let asked: Vec<u32> = (0..8).filter(|p| asked & 1 << p != 0).collect();
            // M1: the walk retries (lost A/D races) so far, to tell a retry storm from a stall at one instruction.
            (
                "watchdog",
                format!(
                    "{place} pc={pc:#x} shadows_asked={asked:?} retries={}",
                    s.retries
                ),
                [0; 4],
            )
        }
        Stop::Cancelled => ("cancelled", String::new(), [0; 4]),
        Stop::Power(p) => (power_name(*p), String::new(), [0; 4]),
    };
    let mut rips: Vec<u64> = ran.rips.iter().copied().collect();
    rips.sort_unstable();
    // K2: decodes by kind ("0x7": n).
    let decodes: Members<String, u64> = ran
        .decodes
        .iter()
        .map(|(k, &n)| (format!("{k:#x}"), n))
        .collect();
    // S4's counters live in the cache's control record (not copied with the state).
    let control: natemu_abi::execution::cache::Control = area.read_record(
        natemu_abi::execution::cache::LOOKUP_OFFSET + natemu_abi::execution::cache::CONTROL,
    );
    let memory = space
        .memory
        .iter()
        .map(|(address, data)| MemoryBytes::new(*address, &guest.copy_out(*address, data.len())))
        .collect();
    // I6: the x87 state (FCW from the bank; the rest from the guest-state page: TOP, C0..C3, FEX's IE byte, the exception
    // word, the abridged tag byte, ST's physical registers mm[0..8] as doubles).
    let frame: [u8; exec::frame::BYTES] = area.read_record(exec::FRAME_OFFSET);
    let byte = |at: u32| u64::from(frame[at as usize]);
    let word = |at: u32| {
        u64::from(u32::from_le_bytes(
            frame[at as usize..at as usize + 4].try_into().unwrap(),
        ))
    };
    let quad = |at: u32| u64::from_le_bytes(frame[at as usize..][..8].try_into().unwrap());
    let mm: Vec<u64> = (0..8).map(|r| quad(exec::frame::X87_MM + 16 * r)).collect();
    // I8: YMM0..15's upper halves (the guest-state page's avx_high, two quadwords per register).
    let ymmh: Vec<u64> = (0..32)
        .map(|q| quad(exec::frame::AVX_HIGH + 8 * q))
        .collect();
    // Perf chunk 17: GS.base (the bank's) and IA32_KERNEL_GS_BASE (the MSR record's), which an inline SWAPGS exchanges.
    let msrs: natemu_abi::cpu::Msrs = area.read_record(exec::MSRS_OFFSET);
    let l = execution::lapic(area);
    let logging = log_pages(s.vcpus as usize);
    let pages = guest
        .pages
        .iter()
        .filter(|(va, _)| !logging.contains(&va.wrapping_sub(log)))
        .map(|(&va, &(_, leaf))| {
            let entry = guest.ram.read::<u64>(leaf).unwrap();
            PageBits {
                va: Hex(va),
                accessed: entry & natemu_abi::paging::ACCESSED != 0,
                dirty: entry & natemu_abi::paging::DIRTY != 0,
            }
        })
        .collect();
    Ok(CpuResult {
        vcpu: area.vcpu(),
        tso: shared.actlr & 2 != 0,
        afp: s.cpu.no_afp == 0,
        fp: fp_mode(s.cpu.accurate_fp & 1 != 0),
        stop: kind,
        reason,
        gpr: hexes(&s.cpu.gpr),
        rip: Hex(s.cpu.rip),
        rflags: Hex(s.cpu.rflags),
        xmm: hexes(s.cpu.xmm.as_flattened()),
        mxcsr: Hex(s.cpu.mxcsr),
        memory,
        x87: X87 {
            fcw: Hex(s.cpu.fcw),
            top: byte(exec::frame::X87_TOP),
            c: [
                byte(exec::frame::X87_C0),
                byte(exec::frame::X87_C1),
                byte(exec::frame::X87_C2),
                byte(exec::frame::X87_C3),
            ],
            ie: byte(exec::frame::X87_IE),
            pe: byte(exec::frame::X87_PE),
            sf: byte(exec::frame::X87_SF),
            exceptions: Hex(word(exec::frame::X87_EXCEPTIONS)),
            ftw: Hex(byte(exec::frame::X87_FTW)),
            mm: hexes(&mm),
        },
        ymmh: hexes(&ymmh),
        // Test output only: lets probes verify which page is actually mapped rather than testing a stale fixed address.
        guest_state_alias: Hex(control.guest_state_va),
        compat_segment_records: compat_segment_records(area),
        segment_checks: control.segment_checks,
        gs_base: Hex(s.cpu.seg[exec::SREG_GS].base),
        kernel_gs_base: Hex(
            msrs[natemu_abi::cpu::msr(natemu_abi::cpu::MSR_KERNEL_GS_BASE).unwrap()]
        ),
        lapic: LapicState {
            cntfrq: l.frequency,
            svr: Hex(l.svr),
            tpr: Hex(s.cpu.cr8),
            isr: hexes(&l.isr),
            esr: Hex(l.esr),
        },
        pages,
        stats: CpuStats {
            blocks: s.blocks,
            l2_hits: s.l2_hits,
            requests: s.requests,
            distinct: ran.rips.len(),
            distinct_mappings: ran.distinct_mappings,
            ordinary_requests: ran.ordinary_blocks,
            host_requests: ran.blocks,
            flushes: s.generation,
            compiles: ran.compiles,
            region_compiles: ran.region_compiles,
            region_declined: ran.region_declined,
            region_admission_failures: ran.region_admission_failures,
            compile_max_us: ran.slowest.as_micros(),
            steps: s.steps,
            shootdowns: s.shootdowns,
            stops: s.stops,
            systems: s.systems,
            invalidations: s.invalidations,
            retries: s.retries,
            upgrades: s.upgrades,
            evictions: s.evictions,
            shadow_resets: execution::shadow_resets(area),
            splits: s.splits,
            linker: s.linker,
            links: s.links,
            stale_links: s.stale_links,
            full_links: s.full_links,
            link_points,
            linked,
            dispatch_exits: execution::placed_blocks(area)
                .iter()
                .filter(|b| b.dispatch_exit != 0)
                .count(),
            interrupts: s.interrupts,
            nmis: s.nmis,
            halts: s.halts,
            shadow_steps: s.shadow_steps,
            debug_steps: control.debug_steps,
            debug_traps: control.debug_traps,
            code_breaks: control.code_breaks,
            watch_hits: control.watch_hits,
            watchpoints: control.watchpoints,
            fp_traps: control.fp_traps,
            fp_steps: control.fp_steps,
            mailbox: [
                s.mailbox,
                s.mailbox_wakes,
                // As the guest's TSC (ns since the VM's epoch, the MSR's offset), 0 if never acknowledged.
                if s.mailbox_acked == 0 {
                    0
                } else {
                    execution::ticks_ns(s.mailbox_acked) - execution::ticks_ns(area.epoch())
                },
                execution::ticks_ns(s.mailbox_mark_ticks) / 1000,
            ],
            decode_exits: ran.decodes.values().sum::<u64>(),
            decodes,
            entropy_exits: ran.entropy,
            k1: execution::k1_stats(area),
        },
        fault: hexes(&fault),
        native: hexes(&s.native),
        frame_intact: frame_intact(area),
        tampered,
        links_check,
        block_rips: hexes(&rips),
        delivered,
        kicks: None,
        mmio: None,
        machine: None,
        startup: None,
        mapped_installs: None,
        remaps: None,
    })
}
/// M2 Part 2: a vCPU's `startup` output (module doc), for a `wait-for-sipi` section, a pending word with INIT or SIPI state,
/// or a final state only the interpreter runs; else `None`.
fn startup_result(area: Area, wait_sipi: bool, word: u64) -> Option<Value> {
    use exec::cache::pending;
    let s: State = area.read_record(exec::STATE_OFFSET);
    let c = s.cpu;
    let after = execution::pending_word(area.memory(), area.vcpu());
    if !wait_sipi && (word | after) & !pending::NMI == 0 && c.interpreted_mode().is_none() {
        return None;
    }
    let cs = c.seg[exec::SREG_CS];
    Some(json!({
        "pending": word, "pending_after": after, "waiting": execution::waiting(area),
        "irr": execution::irr(area.memory(), area.vcpu()),
        "cs": cs.selector, "cs_base": cs.base, "rip": c.rip, "rflags": c.rflags, "cr0": c.cr0, "efer": c.efer,
        "edx": c.gpr[2],
    }))
}
/// A machine section's `machine` output (module doc): `interp_rig.fields()`'s names and widths.
fn machine_result(area: Area, m: &MachineState, space: &Tables, result: &CpuResult) -> Value {
    let s: State = area.read_record(exec::STATE_OFFSET);
    let c = s.cpu;
    let low = |v: u64| v & 0xffff_ffff;
    let stop = result
        .reason
        .strip_prefix("stop ")
        .filter(|_| result.stop == "reached")
        .and_then(|id| id.parse::<u64>().ok());
    let mut out = serde_json::Map::new();
    out.insert("stop".into(), json!(stop));
    for (i, r) in ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"].iter().enumerate() {
        out.insert((*r).into(), json!(low(c.gpr[i])));
    }
    out.insert("eflags".into(), json!(low(c.rflags)));
    for (i, r) in ["es", "cs", "ss", "ds", "fs", "gs"].iter().enumerate() {
        out.insert((*r).into(), json!(c.seg[i].selector));
    }
    for (k, v) in [("cr0", c.cr0), ("cr3", c.cr3), ("cr4", c.cr4)] {
        out.insert(k.into(), json!(low(v)));
    }
    out.insert("efer".into(), json!(c.efer));
    out.insert("gdtr".into(), json!([c.gdtr.limit, low(c.gdtr.base)]));
    out.insert("idtr".into(), json!([c.idtr.limit, low(c.idtr.base)]));
    for (i, &(a, n)) in m.windows.iter().enumerate() {
        let bytes = space.copy_out(a, n as usize);
        out.insert(
            format!("window{i}"),
            json!(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        );
    }
    Value::Object(out)
}

/// One vCPU's result line (or `cpus` entry): its final state, its space's memory and A/D bits, and its counters; the
/// run adds its kicks and, where it made a device access, `mmio`.
/// The result's `fp`: the mode the vCPU ran in (`Cpu::accurate_fp`, set from `engine.fp` in `execution::run`).
const fn fp_mode(accurate: bool) -> &'static str {
    if accurate { "accurate" } else { "fast" }
}

#[derive(Serialize)]
struct CpuResult {
    vcpu: usize,
    tso: bool,
    /// What the probe decided (after `debug.translation.hide_features`): the host has FEAT_AFP. AFP accurate plan chunk 0: the runners
    /// judge the documented deviations from this and `fp`, not from their own environment.
    afp: bool,
    /// The floating-point mode the vCPU ran in: `fast` or `accurate` (what `Cpu::accurate_fp` says, whatever the host).
    fp: &'static str,
    stop: &'static str,
    reason: String,
    gpr: Vec<Hex>,
    rip: Hex,
    rflags: Hex,
    xmm: Vec<Hex>,
    mxcsr: Hex,
    memory: Vec<MemoryBytes>,
    x87: X87,
    ymmh: Vec<Hex>,
    guest_state_alias: Hex,
    compat_segment_records: Option<[Hex; 2]>,
    /// M2 checkpoint C: operand checks the resident decided (`cache::Control::segment_checks`).
    segment_checks: u64,
    gs_base: Hex,
    kernel_gs_base: Hex,
    lapic: LapicState,
    pages: Vec<PageBits>,
    stats: CpuStats,
    fault: Vec<Hex>,
    native: Vec<Hex>,
    frame_intact: bool,
    tampered: bool,
    links_check: String,
    block_rips: Vec<Hex>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivered: Option<Delivered>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kicks: Option<Kicks>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mmio: Option<MmioState>,
    /// A machine section's final state in `interp_rig.fields()`'s form (module doc).
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<Value>,
    /// M2 Part 2: INIT and SIPI (module doc).
    #[serde(skip_serializing_if = "Option::is_none")]
    startup: Option<Value>,
    /// Mapped device memory: shadows installed onto a region's pages (`cache::Control::mapped_installs`), with regions.
    #[serde(skip_serializing_if = "Option::is_none")]
    mapped_installs: Option<u64>,
    /// Mapped device memory: remap shootdowns run (`cache::Control::remaps`), with regions.
    #[serde(skip_serializing_if = "Option::is_none")]
    remaps: Option<u64>,
}
/// Guest bytes at `addr`, as lowercase hex.
#[derive(Serialize)]
struct MemoryBytes {
    addr: Hex,
    data: String,
}
impl MemoryBytes {
    fn new(addr: u64, bytes: &[u8]) -> Self {
        Self {
            addr: Hex(addr),
            data: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        }
    }
}
#[derive(Serialize)]
struct X87 {
    fcw: Hex,
    top: u64,
    c: [u64; 4],
    ie: u64,
    pe: u64,
    sf: u64,
    exceptions: Hex,
    ftw: Hex,
    mm: Vec<Hex>,
}
#[derive(Serialize)]
struct LapicState {
    cntfrq: u64,
    svr: Hex,
    tpr: Hex,
    isr: Vec<Hex>,
    esr: Hex,
}
#[derive(Serialize)]
struct PageBits {
    va: Hex,
    accessed: bool,
    dirty: bool,
}
#[derive(Serialize)]
struct CpuStats {
    blocks: u64,
    l2_hits: u64,
    requests: u64,
    distinct: usize,
    distinct_mappings: usize,
    ordinary_requests: u64,
    host_requests: u64,
    flushes: u64,
    compiles: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    region_compiles: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    region_declined: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    region_admission_failures: u64,
    compile_max_us: u128,
    steps: u64,
    shootdowns: u64,
    stops: u64,
    systems: u64,
    invalidations: u64,
    retries: u64,
    upgrades: u64,
    evictions: u64,
    shadow_resets: u64,
    splits: u64,
    linker: u64,
    links: u64,
    stale_links: u64,
    full_links: u64,
    link_points: u64,
    linked: u64,
    dispatch_exits: usize,
    interrupts: u64,
    nmis: u64,
    halts: u64,
    shadow_steps: u64,
    debug_steps: u64,
    debug_traps: u64,
    code_breaks: u64,
    watch_hits: u64,
    watchpoints: u64,
    /// AFP accurate plan chunk 3: trapped FP exceptions handled, and the software steps that re-ran their words.
    fp_traps: u64,
    fp_steps: u64,
    /// Address, wakes, acknowledged (guest TSC ns) and the mark's us.
    mailbox: [u64; 4],
    decode_exits: u64,
    decodes: Members<String, u64>,
    entropy_exits: u64,
    k1: execution::K1,
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
#[derive(Serialize)]
struct Delivered {
    vector: u64,
    frame: Vec<Hex>,
    error_code: bool,
    handler_rsp: Hex,
    cpl: u64,
    cr2: Hex,
}
/// A vCPU's last device access: completed accesses, the status and, where the host answered, the address.
#[derive(Serialize)]
struct MmioState {
    completed: u64,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<Hex>,
}
/// vCPU `area.vcpu`'s host kicks, the resident's doorbells and stops, and the latency distribution from each ring to
/// the stop that followed.
#[derive(Serialize)]
struct Kicks {
    issued: u64,
    in_host: u64,
    pending: bool,
    irqs: u64,
    irq_sgis: u64,
    merged: u64,
    arms: u64,
    stops: u64,
    stops_entry: u64,
    stops_dispatch: u64,
    stops_l1: u64,
    stops_exit: u64,
    stops_resident: u64,
    irqs_step: u64,
    rearms: u64,
    sgis_sent: u64,
    ack_ns_mean: u64,
    sgi_ns_mean: u64,
    ring_ns_mean: u64,
    latency_ns: Quantiles,
    latency_in_host_ns: Quantiles,
}
#[derive(Serialize)]
struct Quantiles {
    n: usize,
    min: u64,
    p50: u64,
    p90: u64,
    p99: u64,
    p999: u64,
    max: u64,
}
impl Quantiles {
    fn new(mut ns: Vec<u64>) -> Self {
        ns.sort_unstable();
        let q = |f: f64| {
            ns.get(((ns.len() as f64 - 1.0) * f).round() as usize)
                .copied()
                .unwrap_or(0)
        };
        Self {
            n: ns.len(),
            min: q(0.0),
            p50: q(0.5),
            p90: q(0.9),
            p99: q(0.99),
            p999: q(0.999),
            max: q(1.0),
        }
    }
}
fn kick_report(area: Area, stops: &execution::Stops) -> Kicks {
    let k = stops.report(area.vcpu());
    let s: State = area.read_record(exec::STATE_OFFSET);
    let c: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    let latency = |host: bool| {
        Quantiles::new(
            k.latency
                .iter()
                .filter(|l| l.1 == host)
                .map(|l| l.0)
                .collect(),
        )
    };
    let mean = |ticks: u64, n: u64| {
        if n == 0 {
            0
        } else {
            execution::ticks_ns(ticks) / n
        }
    };
    Kicks {
        issued: k.issued,
        in_host: k.in_host,
        pending: k.pending,
        irqs: c.irqs,
        irq_sgis: c.irq_sgis,
        merged: s.merged,
        arms: s.arms,
        stops: s.stops,
        stops_entry: s.stops_entry,
        stops_dispatch: s.stops_dispatch,
        stops_l1: s.stops_l1,
        stops_exit: s.stops_exit,
        stops_resident: s.stops_resident,
        irqs_step: s.irqs_step,
        rearms: c.rearms,
        sgis_sent: c.sgis,
        ack_ns_mean: mean(c.irq_ticks, c.irqs),
        sgi_ns_mean: mean(c.sgi_ticks, c.sgis),
        ring_ns_mean: if k.issued == 0 {
            0
        } else {
            k.ring_ns / k.issued
        },
        latency_ns: latency(false),
        latency_in_host_ns: latency(true),
    }
}

/// Stopped-vCPU observation for the storage fixture. A damaged reservation is reported as null
/// instead of accepting its tag as a segment view.
fn compat_segment_records(area: Area) -> Option<[Hex; 2]> {
    let mut tags = [0; 2];
    let code_va = cache::store::CODE_VA;
    for (tag, slot) in tags.iter_mut().zip(cache::SEGMENT_SLOTS) {
        let index = cache::SEGMENT_TABLE * cache::L1_ENTRIES + slot;
        let [value, target]: [u64; 2] = area.read_record(cache::LOOKUP_OFFSET + cache::DL1 + index * 16);
        let owner: u32 = area.read_record(cache::LOOKUP_OFFSET + cache::L1_OWNERS + index * 4);
        if owner != 0 || target != code_va + cache::DISPATCH_MISS as u64 {
            return None;
        }
        *tag = value;
    }
    Some(tags.map(Hex))
}

/// Checks that frame padding remains zero outside the admitted guest-state fields. Selected-alias deviation probes
/// intentionally write that padding and must report false. Trusted frame-relative accesses include YMM_Hi128 (I8),
/// KERNEL_GS_BASE (CPL-0 SWAPGS), the PIC page base (written at every position-independent entry), CR2 (CPL-0 MOV CR2), and the GDT base/limit (CPL-0 VERW); ordinary guest accesses
/// to the selected alias are not constrained by those instruction-specific admission rules.
fn frame_intact(area: Area) -> bool {
    let frame: [u8; exec::frame::BYTES] = area.read_record(exec::FRAME_OFFSET);
    let field = |at: u32| at as usize..at as usize + 8;
    let admitted = |i: usize| {
        field(exec::frame::KERNEL_GS_BASE).contains(&i)
            || field(exec::frame::PAGE_BASE).contains(&i)
            || field(exec::frame::CR2).contains(&i)
            || field(exec::frame::VERW_GDT_BASE).contains(&i)
            || field(exec::frame::VERW_GDT_LIMIT).contains(&i)
            || (i == exec::frame::CR8 as usize || i == exec::frame::IRR_ANY as usize)
            || exec::frame::GUEST_STATE
                .iter()
                .any(|&(at, len)| (at as usize..(at + len) as usize).contains(&i))
    };
    frame
        .iter()
        .enumerate()
        .all(|(i, &b)| b == 0 || admitted(i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use natemu::memory::Memory;
    #[test]
    fn logging_tables_cover_every_cpu() {
        for n in [1, 4, 16, 17, 32, 64] {
            let pages = log_pages(n);
            let images = log_images(LOG_BASE, n);
            for v in 0..n {
                let tss = log_tss(v);
                let (offset, image) = images
                    .iter()
                    .find(|(o, data)| *o <= tss && tss + 0x80 <= *o + data.len() as u64)
                    .unwrap();
                let at = (tss - offset) as usize;
                assert_eq!(
                    u64::from_le_bytes(image[at + 4..at + 12].try_into().unwrap()),
                    LOG_BASE + 0x4000 + v as u64 * 4096
                );
                assert!(pages.contains(&(tss & !4095)));
                assert!(pages.contains(&(0x3000 + v as u64 * 4096)));
                let gdt = &images[0].1;
                let at = 0x30 + 16 * v;
                let lo = u64::from_le_bytes(gdt[at..at + 8].try_into().unwrap());
                let hi = u64::from_le_bytes(gdt[at + 8..at + 16].try_into().unwrap());
                assert_eq!(
                    (lo >> 16 & 0xff_ffff) | (lo >> 56 << 24) | (hi << 32),
                    LOG_BASE + tss
                );
            }
        }
        assert_eq!(
            log_pages(4),
            vec![0, 0x1000, 0x3000, 0x4000, 0x5000, 0x6000]
        );
    }
    #[test]
    fn description_parses_and_rejects_malformed_lines() {
        let d = parse("rip 0x100000\nrflags 0x1\ngpr 0 1 2 3 4 5 6 7 8 9 a b c d e f\ncode 90c3\nmemory 0x200000 0102\nunmap 0x200010\nreadonly 0x201000\ncpl 0\nwp 0\nsmep 1\nnxe 0\nlarge 0x3fffff\nentry 0x200000 2 set 0x10000000000\nentry 0x200000 4 clear 4\n").unwrap();
        let (c, p) = (&d.cpus[0], &d.spaces[0]);
        assert_eq!(
            (d.cpus.len(), d.sections, c.rip, c.rflags, c.gpr[15]),
            (1, false, 0x100000, 1, 15)
        );
        assert_eq!(
            (&p.bodies, &p.memory),
            (
                &vec![(None, vec![0x90, 0xc3])],
                &vec![(0x200000, vec![1, 2])]
            )
        );
        assert_eq!(stop_at(p, c.rip), Ok(0x100002));
        assert_eq!(
            parse("region 1000 2000\ncode 90").unwrap().spaces[0].regions,
            vec![(0x1000, 0x2000)]
        );
        assert_eq!(
            (c.cpl, c.wp, c.smep, c.nxe, &p.large),
            (0, false, true, false, &vec![0x200000])
        );
        let edit = |va, level, set, clear| Edit {
            va,
            level,
            set,
            clear,
        };
        let edits = [
            edit(0x200010, None, 0, PRESENT),
            edit(0x201000, None, 0, WRITABLE),
            edit(0x200000, Some(2), 1 << 40, 0),
            edit(0x200000, Some(4), 0, 4),
        ];
        assert_eq!(p.edits, edits);
        assert_eq!(
            (
                parse("code 90").unwrap().cpus[0].cpl,
                parse("code 90").unwrap().cpus[0].nxe
            ),
            (3, true)
        );
        let c = &parse("code 90\nfsbase 0xffff800000001000\ngsbase 0x10")
            .unwrap()
            .cpus[0];
        assert_eq!((c.fs_base, c.gs_base), (0xffff_8000_0000_1000, 0x10));
        assert!(parse("code 90\ngsbase 0x800000000000").is_err());
        assert!(
            parse("identity\ncode 90").unwrap().spaces[0].identity
                && !parse("code 90").unwrap().spaces[0].identity
        );
        assert_eq!(
            parse("code 9090\nswitch 0x1001 3\nswitch 1000 0")
                .unwrap()
                .cpus[0]
                .switches,
            vec![(0x1001, 3), (0x1000, 0)]
        );
        for bad in [
            "switch 0x1000 1\ncode 90",
            "body 0x1000 90\nswitch 0x1000 0\ncpu\nrip 0x1000",
            "rip\ncode 90",
            "code 9",
            "gpr 1 2\ncode 90",
            "",
            "frob 1\ncode 90",
            "region 1 0\ncode 90",
            "cpl 1\ncode 90",
            "wp 2\ncode 90",
            "entry 0x1000 5 set 1\ncode 90",
            "entry 0x1000 1 flip 1\ncode 90",
            "body 0x1000 90\nsmep 1\ncpu\nrip 0x1000",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn next_page_tamper_answers_a_block_request_twice() {
        let memory = Memory::with_size(4096).unwrap();
        let area = Area::over(&memory);
        let mut s = State::new(
            0,
            Cpu {
                gpr: [0; 16],
                rip: 0x1000,
                rflags: 2,
                cr0: 0,
                cr3: 0,
                cr4: 0,
                efer: 0,
                cpl: 3,
                cr2: 0,
                cr8: 0,
                dr: exec::DR_RESET,
                seg: exec::flat_segments(3),
                ldtr: exec::LDTR_RESET,
                tr: exec::TR_RESET,
                gdtr: exec::TABLE_RESET,
                idtr: exec::TABLE_RESET,
                mov_ss: 0,
                xmm: [[0; 2]; 16],
                mxcsr: exec::MXCSR_RESET,
                fcw: exec::FCW_INIT,
                xcr0: 1,
                no_afp: 0,
                accurate_fp: 0,
                stack_traps: 0,
            },
        );
        s.fetch = [0x5000, u64::MAX];
        s.reply = exec::REPLY_SYSTEM;
        assert!(!tamper_next_page(area, &mut s) && s.reply == exec::REPLY_SYSTEM);
        s.reply = exec::REPLY_ADMITTED;
        assert!(!tamper_next_page(area, &mut s) && s.reply == exec::REPLY_NEXT_PAGE); // first: not yet refused
        (s.reply, s.fetch[1]) = (exec::REPLY_ADMITTED, 0x6000);
        assert!(tamper_next_page(area, &mut s) && s.reply == exec::REPLY_NEXT_PAGE); // second, after the walk
    }
    /// A machine description (one of the interp cases' shape, R mode): the state as given over the power-on state, the
    /// memory physical, the stops and windows; items of the driver's fixture refused.
    #[test]
    fn machine_descriptions_set_the_state_directly() {
        let text = "machine\nmemory 0x10100 b8341200\nmemory 0x1000 0000000000000000\nrip 0x100\nrflags 0x46\n\
                    gpr 1 2 3 4 0xfe0 6 7 8 0 0 0 0 0 0 0 0\ncr0 0x10\ncr4 0\nefer 0\n\
                    seg es 0x3000 0x30000 0xffff 0x93\nseg cs 0x1000 0x10000 0xffff 0x9b\n\
                    seg ss 0x6000 0x60000 0xffff 0x93\nseg ds 0x2000 0x20000 0xffff 0x93\n\
                    seg fs 0x4000 0x40000 0xffff 0x93\nseg gs 0x5000 0x50000 0xffff 0x93\n\
                    gdtr 0x1000 0x67\nidtr 0 0x3ff\nstop 0x10104\nstop 0x11000\nwindow 0x20100 0x40\n";
        let d = parse(text).unwrap();
        assert!(d.machine && !d.sections);
        let (c, m) = (&d.cpus[0], d.cpus[0].machine.as_ref().unwrap());
        assert_eq!(
            d.spaces[0].memory,
            [(0x10100, vec![0xb8, 0x34, 0x12, 0]), (0x1000, vec![0; 8])]
        );
        assert_eq!((m.stops.clone(), m.windows.clone()), (vec![0x10104, 0x11000], vec![(0x20100, 0x40)]));
        let cpu = m.cpu(c);
        assert_eq!((cpu.rip, cpu.rflags, cpu.cpl, cpu.gpr[4]), (0x100, 0x46, 0, 0xfe0));
        assert_eq!((cpu.cr0, cpu.cr3, cpu.cr4, cpu.efer), (0x10, 0, 0, 0));
        assert_eq!(
            cpu.seg[exec::SREG_CS],
            exec::Segment {
                selector: 0x1000,
                attributes: 0x9b,
                limit: 0xffff,
                base: 0x10000
            }
        );
        assert_eq!(cpu.seg[exec::SREG_GS].base, 0x50000);
        assert_eq!((cpu.gdtr.base, cpu.gdtr.limit, cpu.idtr.limit), (0x1000, 0x67, 0x3ff));
        assert_eq!((cpu.ldtr, cpu.tr, cpu.dr), (exec::LDTR_RESET, exec::TR_RESET, exec::DR_RESET));
        // An empty machine section is the power-on state: the reset vector, EDX the signature, FCW 0040H.
        let d = parse("machine\n").unwrap();
        let cpu = d.cpus[0].machine.as_ref().unwrap().cpu(&d.cpus[0]);
        let mut want = cpu;
        natemu_abi::power_on::power_on(&mut want);
        assert_eq!((cpu, cpu.fcw), (want, 0x40));
        assert_eq!((cpu.rip, cpu.seg[exec::SREG_CS].base, cpu.gpr[2]), (0xfff0, 0xffff_0000, 0x306c3));
        // Sections, each with its own state; the memory shared.
        let d = parse("machine\nmemory 0x10000 90\ncpu\nrip 1\ncpu\nrip 2\ncr0 0x11\n").unwrap();
        assert_eq!(d.cpus.iter().map(|c| (c.rip, c.space)).collect::<Vec<_>>(), [(1, 0), (2, 0)]);
        assert_eq!(d.cpus[1].machine.as_ref().unwrap().cr0, 0x11);
        // The legacy ROM page (SMBIOS's entry point): its address and bytes, once.
        let d = parse("machine\nlegacy_rom 0xf0000 5f534d335f\n").unwrap();
        assert_eq!(d.spaces[0].legacy_rom, Some((0xf_0000, b"_SM3_".to_vec())));
        assert!(parse("machine\nlegacy_rom 0xf0000 00\nlegacy_rom 0xf0000 00\n").is_err());
        for bad in [
            "machine\ncode 90",
            "machine\nbody 0x1000 90",
            "machine\nregion 0x1000 0x1000",
            "machine\nidentity",
            "machine\nif 0",
            "machine\nwp 0",
            "machine\nseg xs 0 0 0 0",
            "machine\nseg cs 0x10000 0 0 0",
            "machine\nseg cs 0 0 0x100000000 0",
            "machine\nwindow 0x1000 0",
            "machine\ncr0 0x11\ncpu\nrip 0",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn cpu_sections_share_the_preamble_space_or_own_one() {
        let d = parse("body 0x1000 90c3\nmemory 0x5000 01\ncpu\nrip 0x1001\ncpu\nrip 0x2000\ncode 90\ncpu\nrip 0x1000\n").unwrap();
        assert!(d.sections);
        assert_eq!(
            d.cpus.iter().map(|c| (c.rip, c.space)).collect::<Vec<_>>(),
            [(0x1001, 0), (0x2000, 1), (0x1000, 0)]
        );
        assert_eq!(d.spaces[1].bodies, vec![(None, vec![0x90])]);
        assert_eq!(
            (stop_at(&d.spaces[0], 0x1001), stop_at(&d.spaces[1], 0x2000)),
            (Ok(0x1002), Ok(0x2001))
        );
        assert!(stop_at(&d.spaces[0], 0x3000).is_err());
        // State before the first section, a section without code, code at a rip in the shared space.
        for bad in [
            "rip 1\nbody 0x1000 90\ncpu\nrip 0x1000",
            "body 0x1000 90\ncpu\nrip 0x1000\ncpu\nmemory 0x5000 01",
            "code 90\ncpu\nrip 0x1000",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}

/// Each JSON line against the former formatters (their format strings copied), over the same values.
#[cfg(test)]
mod json_tests {
    use super::*;
    use std::fmt::Write as _;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }
    fn list(v: &[Hex]) -> String {
        v.iter()
            .map(|x| format!("\"{x:#x}\"", x = x.0))
            .collect::<Vec<_>>()
            .join(",")
    }
    fn quantiles(ns: &[u64]) -> Quantiles {
        Quantiles::new(ns.to_vec())
    }
    fn quantiles_old(q: &Quantiles) -> String {
        format!(
            "{{\"n\":{},\"min\":{},\"p50\":{},\"p90\":{},\"p99\":{},\"p999\":{},\"max\":{}}}",
            q.n, q.min, q.p50, q.p90, q.p99, q.p999, q.max
        )
    }
    fn cpu_result(
        seed: u64,
        reason: &str,
        delivered: bool,
        mmio: Option<Option<u64>>,
    ) -> CpuResult {
        let mut n = seed;
        let mut next = || {
            n += 1_000_003;
            n
        };
        let mut decodes = BTreeMap::new();
        decodes.insert(7u32, next());
        decodes.insert(0x1f, next());
        let decodes: Members<String, u64> = decodes
            .iter()
            .map(|(k, &n)| (format!("{k:#x}"), n))
            .collect();
        CpuResult {
            vcpu: 1,
            tso: true,
            afp: false,
            fp: fp_mode(false),
            stop: "guest_fault",
            reason: reason.into(),
            gpr: (0..16).map(|_| Hex(next())).collect(),
            rip: Hex(next()),
            rflags: Hex(0x202),
            xmm: (0..32).map(|_| Hex(next())).collect(),
            mxcsr: Hex(0x1f80),
            memory: vec![
                MemoryBytes::new(0x1000, &[0, 0xab, 0x10]),
                MemoryBytes::new(0x2000, &[]),
            ],
            x87: X87 {
                fcw: Hex(0x37f),
                top: 7,
                c: [0, 1, 0, 1],
                ie: 1,
                pe: 0,
                sf: 1,
                exceptions: Hex(0x41),
                ftw: Hex(0xff),
                mm: (0..8).map(|_| Hex(next())).collect(),
            },
            ymmh: (0..32).map(|_| Hex(next())).collect(),
            guest_state_alias: Hex(next()),
            compat_segment_records: Some([Hex(1), Hex(2)]),
            segment_checks: 0,
            gs_base: Hex(next()),
            kernel_gs_base: Hex(u64::MAX),
            lapic: LapicState {
                cntfrq: 24_000_000,
                svr: Hex(0x1ff),
                tpr: Hex(0),
                isr: hexes(&[0, 1 << 63, 0, 2]),
                esr: Hex(0),
            },
            pages: vec![
                PageBits {
                    va: Hex(0x40_0000),
                    accessed: true,
                    dirty: false,
                },
                PageBits {
                    va: Hex(0x40_1000),
                    accessed: false,
                    dirty: true,
                },
            ],
            stats: CpuStats {
                blocks: next(),
                l2_hits: next(),
                requests: next(),
                distinct: 4,
                distinct_mappings: 4,
                ordinary_requests: next(),
                host_requests: next(),
                flushes: next(),
                compiles: next(),
                region_compiles: 0,
                region_declined: 0,
                region_admission_failures: 0,
                compile_max_us: 123_456,
                steps: next(),
                shootdowns: next(),
                stops: next(),
                systems: next(),
                invalidations: next(),
                retries: next(),
                upgrades: next(),
                evictions: next(),
                shadow_resets: next(),
                splits: next(),
                linker: next(),
                links: next(),
                stale_links: next(),
                full_links: next(),
                link_points: next(),
                linked: next(),
                dispatch_exits: 3,
                interrupts: next(),
                nmis: next(),
                halts: next(),
                shadow_steps: next(),
                debug_steps: next(),
                debug_traps: next(),
                code_breaks: next(),
                watch_hits: next(),
                watchpoints: next(),
                fp_traps: next(),
                fp_steps: next(),
                mailbox: [next(), next(), next(), next()],
                decode_exits: next(),
                decodes,
                entropy_exits: next(),
                k1: execution::K1::default(),
            },
            fault: hexes(&[14, 0xdead, 2, 0x1000]),
            native: hexes(&[1, 2, 3]),
            frame_intact: true,
            tampered: false,
            links_check: "ok".into(),
            block_rips: hexes(&[0x1000, 0x1010]),
            delivered: delivered.then(|| Delivered {
                vector: 14,
                frame: hexes(&[0x1000, 0x8, 0x202, 0x7ff0, 0x10, 2]),
                error_code: true,
                handler_rsp: Hex(0x7fc8),
                cpl: 0,
                cr2: Hex(0xdead),
            }),
            kicks: Some(Kicks {
                issued: next(),
                in_host: next(),
                pending: true,
                irqs: next(),
                irq_sgis: next(),
                merged: next(),
                arms: next(),
                stops: next(),
                stops_entry: next(),
                stops_dispatch: next(),
                stops_l1: next(),
                stops_exit: next(),
                stops_resident: next(),
                irqs_step: next(),
                rearms: next(),
                sgis_sent: next(),
                ack_ns_mean: next(),
                sgi_ns_mean: next(),
                ring_ns_mean: next(),
                latency_ns: quantiles(&[5, 1, 9, 3]),
                latency_in_host_ns: quantiles(&[]),
            }),
            mmio: mmio.map(|address| MmioState {
                completed: 9,
                status: "device",
                address: address.map(Hex),
            }),
            machine: None,
            startup: None,
            mapped_installs: None,
            remaps: None,
        }
    }
    /// The former `report` + `kick_report` + mmio line for `r`.
    fn cpu_result_old(r: &CpuResult) -> String {
        let s = &r.stats;
        let kind = r.stop;
        let reason = &r.reason;
        let mut out = format!(
            "{{\"vcpu\":{},\"tso\":{},\"afp\":{},\"fp\":\"{}\",\"stop\":\"{kind}\",\"reason\":\"{reason}\",\"gpr\":[{}],\"rip\":\"{:#x}\",\"rflags\":\"{:#x}\",\"xmm\":[{}],\"mxcsr\":\"{:#x}\",\"memory\":[",
            r.vcpu,
            r.tso,
            r.afp,
            r.fp,
            list(&r.gpr),
            r.rip.0,
            r.rflags.0,
            list(&r.xmm),
            r.mxcsr.0
        );
        for (i, m) in r.memory.iter().enumerate() {
            let (address, bytes) = (m.addr.0, &m.data);
            let _ = write!(
                out,
                "{}{{\"addr\":\"{address:#x}\",\"data\":\"{bytes}\"}}",
                if i > 0 { "," } else { "" }
            );
        }
        let x = &r.x87;
        let _ = write!(
            out,
            "],\"x87\":{{\"fcw\":\"{:#x}\",\"top\":{},\"c\":[{},{},{},{}],\"ie\":{},\"pe\":{},\"sf\":{},\"exceptions\":\"{:#x}\",\"ftw\":\"{:#x}\",\"mm\":[{}]}}",
            x.fcw.0,
            x.top,
            x.c[0],
            x.c[1],
            x.c[2],
            x.c[3],
            x.ie,
            x.pe,
            x.sf,
            x.exceptions.0,
            x.ftw.0,
            list(&x.mm)
        );
        let _ = write!(out, ",\"ymmh\":[{}]", list(&r.ymmh));
        let _ = write!(
            out,
            ",\"guest_state_alias\":\"{:#x}\"",
            r.guest_state_alias.0
        );
        let views = r.compat_segment_records.as_ref().map_or_else(|| "null".into(), |v| format!("[{}]", list(v)));
        let _ = write!(out, ",\"compat_segment_records\":{views},\"segment_checks\":{}", r.segment_checks);
        let _ = write!(
            out,
            ",\"gs_base\":\"{:#x}\",\"kernel_gs_base\":\"{:#x}\"",
            r.gs_base.0, r.kernel_gs_base.0
        );
        let l = &r.lapic;
        let _ = write!(
            out,
            ",\"lapic\":{{\"cntfrq\":{},\"svr\":\"{:#x}\",\"tpr\":\"{:#x}\",\"isr\":[{}],\"esr\":\"{:#x}\"}}",
            l.cntfrq,
            l.svr.0,
            l.tpr.0,
            list(&l.isr),
            l.esr.0
        );
        out += ",\"pages\":[";
        for (i, p) in r.pages.iter().enumerate() {
            let va = p.va.0;
            let _ = write!(
                out,
                "{}{{\"va\":\"{va:#x}\",\"accessed\":{},\"dirty\":{}}}",
                if i > 0 { "," } else { "" },
                p.accessed,
                p.dirty
            );
        }
        let decodes = s
            .decodes
            .0
            .iter()
            .map(|(k, n)| {
                format!(
                    r#""{k:#x}":{n}"#,
                    k = u64::from_str_radix(&k[2..], 16).unwrap()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let delivered = r.delivered.as_ref().map_or(String::new(), |d| {
            let (vector, error, at) = (d.vector, d.error_code, d.handler_rsp.0);
            format!(",\"delivered\":{{\"vector\":{vector},\"frame\":[{}],\"error_code\":{error},\"handler_rsp\":\"{at:#x}\",\"cpl\":{},\"cr2\":\"{:#x}\"}}", list(&d.frame), d.cpl, d.cr2.0)
        });
        let _ = write!(
            out,
            "],\"stats\":{{\"blocks\":{},\"l2_hits\":{},\"requests\":{},\"distinct\":{},\"distinct_mappings\":{},\"ordinary_requests\":{},\"host_requests\":{},\"flushes\":{},\"compiles\":{},\"compile_max_us\":{},\"steps\":{},\"shootdowns\":{},\"stops\":{},\"systems\":{},\"invalidations\":{},\"retries\":{},\"upgrades\":{},\"evictions\":{},\"shadow_resets\":{},\"splits\":{},\"linker\":{},\"links\":{},\"stale_links\":{},\"full_links\":{},\"link_points\":{},\"linked\":{},\"dispatch_exits\":{},\"interrupts\":{},\"nmis\":{},\"halts\":{},\"shadow_steps\":{},\"debug_steps\":{},\"debug_traps\":{},\"code_breaks\":{},\"watch_hits\":{},\"watchpoints\":{},\"fp_traps\":{},\"fp_steps\":{},\"mailbox\":[{},{},{},{}],\"decode_exits\":{},\"decodes\":{{{}}},\"entropy_exits\":{},\"k1\":{}}},\"fault\":[{}],\"native\":[{}],\"frame_intact\":{},\"tampered\":{},\"links_check\":\"{}\",\"block_rips\":[{}]{}}}",
            s.blocks,
            s.l2_hits,
            s.requests,
            s.distinct,
            s.distinct_mappings,
            s.ordinary_requests,
            s.host_requests,
            s.flushes,
            s.compiles,
            s.compile_max_us,
            s.steps,
            s.shootdowns,
            s.stops,
            s.systems,
            s.invalidations,
            s.retries,
            s.upgrades,
            s.evictions,
            s.shadow_resets,
            s.splits,
            s.linker,
            s.links,
            s.stale_links,
            s.full_links,
            s.link_points,
            s.linked,
            s.dispatch_exits,
            s.interrupts,
            s.nmis,
            s.halts,
            s.shadow_steps,
            s.debug_steps,
            s.debug_traps,
            s.code_breaks,
            s.watch_hits,
            s.watchpoints,
            s.fp_traps,
            s.fp_steps,
            s.mailbox[0],
            s.mailbox[1],
            s.mailbox[2],
            s.mailbox[3],
            s.decode_exits,
            decodes,
            s.entropy_exits,
            serde_json::to_string(&s.k1).unwrap(),
            list(&r.fault),
            list(&r.native),
            r.frame_intact,
            r.tampered,
            r.links_check.replace('"', "'"),
            list(&r.block_rips),
            delivered
        );
        out.pop();
        let k = r.kicks.as_ref().unwrap();
        let kicks = format!(
            ",\"kicks\":{{\"issued\":{},\"in_host\":{},\"pending\":{},\"irqs\":{},\"irq_sgis\":{},\"merged\":{},\"arms\":{},\"stops\":{},\"stops_entry\":{},\"stops_dispatch\":{},\"stops_l1\":{},\"stops_exit\":{},\"stops_resident\":{},\"irqs_step\":{},\"rearms\":{},\"sgis_sent\":{},\"ack_ns_mean\":{},\"sgi_ns_mean\":{},\"ring_ns_mean\":{},\"latency_ns\":{},\"latency_in_host_ns\":{}}}",
            k.issued,
            k.in_host,
            k.pending,
            k.irqs,
            k.irq_sgis,
            k.merged,
            k.arms,
            k.stops,
            k.stops_entry,
            k.stops_dispatch,
            k.stops_l1,
            k.stops_exit,
            k.stops_resident,
            k.irqs_step,
            k.rearms,
            k.sgis_sent,
            k.ack_ns_mean,
            k.sgi_ns_mean,
            k.ring_ns_mean,
            quantiles_old(&k.latency_ns),
            quantiles_old(&k.latency_in_host_ns)
        );
        let mmio = r.mmio.as_ref().map_or(String::new(), |m| {
            let address = m
                .address
                .map_or(String::new(), |a| format!(",\"address\":\"{:#x}\"", a.0));
            format!(
                ",\"mmio\":{{\"completed\":{},\"status\":\"{}\"{address}}}",
                m.completed, m.status
            )
        });
        out + &kicks + &mmio + "}"
    }

    #[test]
    fn cpu_results_match_the_former_format() {
        for (delivered, mmio) in [
            (false, None),
            (true, Some(None)),
            (true, Some(Some(0xfee0_0300))),
        ] {
            let r = cpu_result(5, "delivered", delivered, mmio);
            assert_eq!(
                parse(&cpu_result_old(&r)),
                serde_json::to_value(&r).unwrap()
            );
        }
        let q = quantiles(&[7]);
        assert_eq!(parse(&quantiles_old(&q)), serde_json::to_value(&q).unwrap());
    }

    /// The former report wrote `reason` unescaped and replaced `"` in `links_check` with `'`.
    #[test]
    fn free_text_round_trips() {
        let text = "Error { message: \"q\\b\u{1}\" }";
        let mut r = cpu_result(1, text, false, None);
        r.links_check = text.into();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            (&v["reason"], &v["links_check"]),
            (&Value::from(text), &Value::from(text))
        );
        assert!(serde_json::from_str::<Value>(&cpu_result_old(&r)).is_err());
    }

    #[test]
    fn run_lines_match_the_former_format() {
        let reads = [3u64, 1, 0];
        let writes = [0u64, 2, 0];
        let n = 2;
        let gpa = 0xf000_0000u64;
        let log = vec![[0u64, 8, 4, 1, 0x1234], [1, 0, 1, 0, 0xff]];
        let device = TestDeviceReport {
            gpa: Hex(gpa),
            reads: reads[..n].to_vec(),
            writes: writes[..n].to_vec(),
            order_errors: 1,
            log: log
                .iter()
                .map(|e| (e[0], e[1], e[2], e[3], Hex(e[4])))
                .collect(),
        };
        let old_log: Vec<String> = log
            .iter()
            .map(|e| format!("[{},{},{},{},\"{:#x}\"]", e[0], e[1], e[2], e[3], e[4]))
            .collect();
        let old_device = format!(
            "{{\"gpa\":\"{gpa:#x}\",\"reads\":{:?},\"writes\":{:?},\"order_errors\":{},\"log\":[{}]}}",
            &reads[..n],
            &writes[..n],
            1,
            old_log.join(",")
        );
        let fixture = json!({"windows": 3, "snapshots": 64});
        let net = json!({"events": ["closed"]});
        let disk = natemu::virtio::testing::Control::new("normal").unwrap();
        disk.event("backend-held");
        let uart = "6869";
        for sections in [true, false] {
            for full in [true, false] {
                let cpus = vec![
                    cpu_result(1, "", false, None),
                    cpu_result(2, "x", true, Some(None)),
                ];
                let mut devices = String::new();
                if full {
                    devices = format!(",\"devices\":[{}]", old_device);
                    let (name, result) = ("io_stress", &fixture);
                    let _ = write!(devices, ",\"{name}\":{result}");
                    let _ = write!(
                        devices,
                        ",\"io_disk\":{}",
                        serde_json::to_string(&disk.report()).unwrap()
                    );
                    let _ = write!(devices, ",\"io_net\":{}", net);
                    let counts = "\"ports\":[],\"unassigned_pages\":[]";
                    let hex = uart;
                    let _ = write!(devices, ",{counts},\"uart\":\"{hex}\"");
                }
                let out: Vec<String> = cpus.iter().map(cpu_result_old).collect();
                let old = if sections {
                    format!("{{\"cpus\":[{}]{devices}}}", out.join(","))
                } else {
                    let mut one = out[0].clone();
                    one.pop();
                    format!("{one}{devices}}}")
                };
                let extra = RunExtra {
                    mapped: None,
                    devices: full.then(|| {
                        vec![TestDeviceReport {
                            gpa: Hex(gpa),
                            reads: device.reads.clone(),
                            writes: device.writes.clone(),
                            order_errors: 1,
                            log: device.log.clone(),
                        }]
                    }),
                    fixture: full.then(|| Members(vec![("io_stress", fixture.clone())])),
                    io_disk: full.then(|| disk.report()),
                    io_net: full.then(|| net.clone()),
                    counts: full.then(Default::default),
                    uart: full.then(|| uart.into()),
                };
                let new = if sections {
                    serde_json::to_string(&Sections { cpus, extra })
                } else {
                    serde_json::to_string(&One {
                        cpu: cpus.into_iter().next().unwrap(),
                        extra,
                    })
                }
                .unwrap();
                assert_eq!(parse(&old), parse(&new));
            }
        }
    }

    #[test]
    fn fixture_and_stderr_lines_match_the_former_format() {
        // io_windows' result.
        let (windows, before, after) = (5u64, vec![1u64, 2], vec![3u64, 4]);
        let old = format!(
            "{{\"windows\":{windows},\"snapshots\":64,\"progress_before\":{before:?},\"progress_after\":{after:?},\"ordered_overlap\":true,\"code_observed\":2}}"
        );
        let new = json!({
            "windows": windows,
            "snapshots": 64,
            "progress_before": before,
            "progress_after": after,
            "ordered_overlap": true,
            "code_observed": 2,
        });
        assert_eq!(parse(&old), new);
        // io-state and io-memory.
        let (rip, gpr) = (0x1234u64, [7u64; 16]);
        let old = format!(
            "[{}]",
            format!("{{\"rip\":\"{:#x}\",\"gpr\":{:?}}}", rip, gpr)
        );
        assert_eq!(
            parse(&old),
            Value::Array(vec![json!({"rip": Hex(rip), "gpr": gpr})])
        );
        let (address, bytes) = (0x2000u64, "00ff");
        let old = format!(
            "[[{}],[]]",
            format!("{{\"addr\":\"{address:#x}\",\"data\":\"{bytes}\"}}")
        );
        let new = vec![vec![MemoryBytes::new(address, &[0, 0xff])], vec![]];
        assert_eq!(
            parse(&old),
            serde_json::to_value(&new).unwrap()
        );
    }

    #[test]
    fn program_hook_needs_subprocess_covers_flush_peers() {
        let mut hook = ProgramHook {
            switches: BTreeMap::new(),
            posts: BTreeMap::new(),
            handlers: 0..0,
            stops: Vec::new(),
            doorbell: natemu::vm::Doorbell::none(),
            forge_exit: false,
            signal_at: None,
            tamper: None,
            tamper_device: None,
            rewrite_mmio: None,
            tampered: false,
            io_control: None,
            net_hold: None,
            io_participants: 0,
            flush_peers: None,
            pending_compiler: None,
            s3b: None,
        };
        assert!(!execution::Hook::needs_subprocess(&hook));
        hook.flush_peers = Some((
            3,
            Arc::new(program_flush::Peers::new(None, [0; exec::cache::MAX_VCPUS])),
        ));
        assert!(execution::Hook::needs_subprocess(&hook));
    }
}
