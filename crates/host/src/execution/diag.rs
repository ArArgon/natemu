//! M2 task D, diagnostics: a vCPU's report (where it was, the guest RIP, mode and CPL, the instruction bytes, the
//! registers and the code identity), printed on standard error at a Linux boot's stops ([`Compiler::report`]), when a guest
//! hang ends the run (the watchdog forcing a vCPU out of the guest), when the host-side progress check finds a vCPU waiting
//! in the host (reported, the run goes on), and when the process is asked to inspect the VM ([`inspect_on_signal`]: SIGINFO, Ctrl-T on a terminal), after
//! which the vCPUs run on. Nothing here is on a vCPU's path between exits.
use super::*;
use natemu_abi::code_object::Site;

/// Where the vCPU was when its report was taken.
pub(crate) enum At<'a> {
    /// At an instruction boundary (a stop at a host exit or a resident stop): the bank is the guest state; not `exact` for a
    /// resident stop outside execution (stop 0: the bank is as the resident last wrote it).
    Stopped { exact: bool },
    /// Forced out of the VM (watchdog, cancel or inspection), read on the vCPU's own thread: in translated code (EL0; the
    /// guest registers are in the Arm registers, the RIP is mapped back through the block's access sites) or in the resident
    /// (EL1; the bank is as of its last entry).
    Forced(&'a Vcpu),
    /// In the host, serving `request` (the resident's request word) for `secs`; the bank is as of that exit.
    Host { request: u64, secs: f64 },
}

/// The inspection requests so far (SIGINFO), and whether a handler is installed.
pub(crate) static INSPECT: AtomicU64 = AtomicU64::new(0);
pub(crate) static INSPECTING: AtomicBool = AtomicBool::new(false);
/// How often each vCPU's watchdog thread looks for an inspection request while one can come.
pub(crate) const INSPECT_POLL: u64 = 100_000_000;

/// From now on SIGINFO (macOS; Ctrl-T on a terminal) makes every vCPU of a run report where it is, on standard error,
/// and run on: a vCPU in the guest is forced out and resumed unchanged, one in the host is reported as it is. The
/// handler only counts; each vCPU's watchdog thread acts on it within [`INSPECT_POLL`]. Once per process.
pub fn inspect_on_signal() {
    extern "C" fn asked(_: i32) {
        INSPECT.fetch_add(1, SeqCst);
    }
    unsafe extern "C" {
        fn signal(signal: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe { signal(SIGINFO, asked) };
    INSPECTING.store(true, SeqCst);
}
const SIGINFO: i32 = 29;
/// Blocks SIGINFO (and SIGUSR1 in a run that toggles sampling on it) on the calling thread (a vCPU's, and the watchdog
/// thread it starts), so the signal never lands during `hv_vcpu_run`; the process's other threads take it.
pub(crate) fn block_inspect_signal() {
    unsafe extern "C" {
        fn pthread_sigmask(how: i32, set: *const u32, old: *mut u32) -> i32;
    }
    const SIG_BLOCK: i32 = 1;
    let mut set: u32 = 1 << (SIGINFO - 1); // Darwin's sigset_t: one bit per signal
    // The EL0 sampler's toggle (`crate::sampler::on_signal`), when it is installed, likewise.
    if crate::sampler::SIGNAL_TOGGLES.load(SeqCst) {
        set |= 1 << (crate::sampler::SIGUSR1 - 1);
    }
    unsafe { pthread_sigmask(SIG_BLOCK, &set, std::ptr::null_mut()) };
}

/// The request word's name.
fn request(r: u64) -> &'static str {
    match r {
        exec::REQUEST_TRANSLATE => "a translation",
        exec::REQUEST_CHECK_TRANSLATE => "a reuse-check translation",
        exec::REQUEST_STEP => "a single step",
        exec::REQUEST_DEVICE => "a device access",
        exec::REQUEST_DEVICE_POLL => "a deferred device access",
        exec::REQUEST_ENTROPY => "an RDRAND refill",
        exec::REQUEST_PORT => "a port access",
        exec::REQUEST_PAGE => "a non-RAM page read",
        exec::REQUEST_IRQ => "an interrupt controller access",
        exec::REQUEST_POWER_POLL => "the power-off drain",
        _ => "no request",
    }
}

/// vCPU `area.vcpu`'s report: `what` (its stop, or why it was asked), then where it was and its guest state.
pub(crate) fn report(area: Area, what: &str, at: At) -> String {
    let state: State = area.read_record(exec::STATE_OFFSET);
    let mut cpu = state.cpu;
    let v = area.vcpu;
    let (place, rip_note) = match at {
        At::Stopped { exact: true } => ("stopped at an instruction boundary".to_string(), "exact".to_string()),
        At::Stopped { exact: false } => ("stopped outside execution".to_string(), "as of the bank".to_string()),
        At::Host { request: r, secs } => (
            format!("in the host for {secs:.1} s, serving {} (request {r:#x})", request(r)),
            "exact, as of that exit".to_string(),
        ),
        At::Forced(vcpu) => {
            let (pc, cpsr) = (vcpu.reg(PC).unwrap_or(0), vcpu.reg(CPSR).unwrap_or(0));
            if cpsr & 0xf == 0 {
                // (32-bit code holds EAX..EDI only: the registers of R8..R15 are its scratch registers, `SRA32`.)
                let held = if cpu.code_mode() == Some(exec::CodeMode::Bits64) { 16 } else { 8 };
                for (i, r) in exec::SRA[..held].iter().enumerate() {
                    cpu.gpr[i] = vcpu.reg(u32::from(*r)).unwrap_or(0);
                }
                let note = match locate(area, pc, vcpu.reg(0).ok()) {
                    Some((rip, note)) => {
                        cpu.rip = rip;
                        note
                    }
                    None => "unknown: the PC is in no block; the RIP is the last bank's".into(),
                };
                (format!("in translated code at native pc {pc:#x} (forced out; rflags are the last bank's)"), note)
            } else {
                let halted = event_word(area.memory, v, std::mem::offset_of!(cache::Events, halted)).load(SeqCst);
                (
                    format!(
                        "in the resident (EL1) at native pc {pc:#x}{} (forced out)",
                        if halted != 0 { ", halted" } else { "" }
                    ),
                    "as of the resident's last entry".into(),
                )
            }
        }
    };
    // (Not `natemu: `: runners read each such line as a stop.)
    let p = format!("natemu vCPU {v}");
    let mut out = format!("{p}: {what}\n{p}: {place}\n");
    out += &format!("{p}: rip {:#x} ({rip_note}), {}, CPL {}\n", cpu.rip, mode(&cpu), cpu.cpl);
    out += &format!("{p}: bytes at rip: {}\n", bytes(area, &cpu));
    const NAMES: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
    ];
    for row in NAMES.iter().zip(cpu.gpr).collect::<Vec<_>>().chunks(4) {
        let line: Vec<String> = row.iter().map(|(n, x)| format!("{n:<3} {x:#018x}")).collect();
        out += &format!("{p}: {}\n", line.join("  "));
    }
    let s = |i: usize| cpu.seg[i].selector;
    out += &format!(
        "{p}: rflags {:#x} cr0 {:#x} cr2 {:#x} cr3 {:#x} cr4 {:#x} efer {:#x}\n",
        cpu.rflags, cpu.cr0, cpu.cr2, cpu.cr3, cpu.cr4, cpu.efer
    );
    out += &format!(
        "{p}: cs {:#x} ss {:#x} ds {:#x} es {:#x} fs {:#x} gs {:#x} fs.base {:#x} gs.base {:#x}\n",
        s(exec::SREG_CS),
        s(exec::SREG_SS),
        s(3),
        s(exec::SREG_ES),
        s(4),
        s(5),
        cpu.seg[exec::SREG_FS].base,
        cpu.seg[exec::SREG_GS].base
    );
    out += &format!("{p}: code identity {:#x}\n", cpu.code_context());
    if let Some(line) = interpreted(&state) {
        out += &format!("{p}: {line}\n");
    }
    if state.stop == exec::stop::UNSUPPORTED_CODE_MODE && state.native[0] == exec::stop::code_mode::PAST_LIMIT {
        let [_, limit, rip] = state.native;
        out += &format!(
            "{p}: a 64-bit far JMP, CALL or RET into CPL-0 compatibility-mode code with RIP {rip:#x} above the new CS \
             limit {limit:#x}: x86 raises #GP(0) at the instruction; natemu stops after the transfer (its deviation)\n"
        );
    }
    out
}

/// M2 Part 2: what an interpreter's typed stop names (`exec::stop::INTERP_FAULT`'s record): the interpreted mode, the
/// instruction's bytes and operation, and the exception, address or event; `None` for any other stop.
fn interpreted(s: &State) -> Option<String> {
    use exec::stop::{self, interp};
    if !(stop::INTERP_FAULT..=stop::INTERP_MODE).contains(&s.stop) {
        return None;
    }
    let w = s.native[0];
    let (mode, op, count, detail) = (w & 0xff, w >> 8 & 0xff, (w >> 16 & 0xff).min(16) as usize, w >> 24 & 0xff);
    let mode = ["none", "real mode", "16-bit protected mode", "32-bit protected mode", "compatibility mode, 16-bit",
        "compatibility mode, 32-bit"]
        .get(mode as usize)
        .copied()
        .unwrap_or("?");
    let bytes: Vec<u8> = s.native[1].to_le_bytes().into_iter().chain(s.native[2].to_le_bytes()).take(count).collect();
    let bytes: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let op = if op == 0xff { "none decoded".to_string() } else { format!("operation {op}") };
    let [a, b, c, _] = s.fault;
    let what = match s.stop {
        stop::INTERP_FAULT => format!("exception {a} error code {c:#x} cr2 {b:#x}, nothing committed"),
        stop::INTERP_UNSUPPORTED => match detail {
            interp::GATE => "a far JMP through a call gate, a task gate or an available TSS (not in the first version)".into(),
            interp::OUTER => "a far RET to an outer privilege level (not in the first version)".into(),
            interp::TABLE => "a descriptor-table entry above 4 GiB in compatibility mode".into(),
            _ => "an instruction outside the first version".into(),
        },
        stop::INTERP_MEMORY => format!(
            "{} at linear {b:#x}, guest-physical page {c:#x}",
            match detail {
                interp::DEVICE => "a device page",
                interp::UNASSIGNED => "an unassigned page (strict)",
                _ => "a fetch from memory that is not guest RAM",
            }
        ),
        stop::INTERP_EVENT => format!(
            "{} (vector {a}), not delivered in interpreted modes",
            match detail {
                interp::NMI => "an NMI",
                interp::INTERRUPT => "an external interrupt",
                interp::EXTINT => "an ExtINT",
                _ => "an event",
            }
        ),
        stop::INTERP_DEBUG => match detail {
            interp::TRAP => format!("a pending debug trap (DR6 bits {a:#x})"),
            interp::TF => "RFLAGS.TF set".into(),
            _ => format!("a breakpoint armed (DR7 {a:#x})"),
        },
        _ if detail == interp::PAGING => {
            "MOV to CR0 enabling paging without IA-32e mode (legacy or PAE paging: not in the first version)".into()
        }
        _ => "a state the interpreter does not run (CPL > 0, or paging other than IA-32e's)".into(),
    };
    Some(format!("interpreted, {mode}: instruction {} ({op}): {what}", bytes.join(" ")))
}

/// The processor mode the bank describes.
fn mode(c: &Cpu) -> &'static str {
    if c.cr0 & exec::CR0_PE == 0 {
        "real mode"
    } else if c.efer & exec::EFER_LMA == 0 {
        let d = c.seg[exec::SREG_CS].attributes & exec::ATTR_D != 0;
        if d { "32-bit protected mode" } else { "16-bit protected mode" }
    } else {
        match c.code_mode() {
            Some(exec::CodeMode::Bits64) => "64-bit mode",
            Some(exec::CodeMode::Compat32) => "compatibility mode, 32-bit",
            Some(exec::CodeMode::Compat16) => "compatibility mode, 16-bit",
            None => "IA-32e mode with a reserved CS (L = D = 1)",
        }
    }
}

/// Up to 15 bytes at the bank's RIP, through a read-only walk of its page tables (A/D bits untouched): CS.base + EIP with the
/// 32-bit wrap outside 64-bit mode.
fn bytes(area: Area, c: &Cpu) -> String {
    let cs = c.seg[exec::SREG_CS];
    let long = c.efer & exec::EFER_LMA != 0 && c.code_mode() == Some(exec::CodeMode::Bits64);
    let mut out = Vec::new();
    for i in 0..15u64 {
        let va = if long { c.rip.wrapping_add(i) } else { cs.base.wrapping_add(c.rip).wrapping_add(i) & 0xffff_ffff };
        match physical(area, c, va).and_then(|gpa| area.ram.read::<u8>(gpa)) {
            Some(b) => out.push(format!("{b:02x}")),
            None => break,
        }
    }
    if out.is_empty() { "(not readable: unmapped or not guest RAM)".into() } else { out.join(" ") }
}

/// The guest-physical address of linear `va` (4-level paging, or none), read only. Not through [`Cpu::paging`]: a report
/// still wants the bytes at CPL 1 or 2, under SMAP or with a CR3 the resident refuses.
fn physical(area: Area, c: &Cpu, va: u64) -> Option<u64> {
    if c.cr0 & exec::CR0_PG == 0 {
        return Some(va);
    }
    if c.efer & exec::EFER_LMA == 0 {
        return None; // ponytail: 32-bit paging is not walked here; M2 task 3 adds it with 32-bit code
    }
    const PA: u64 = 0x000f_ffff_ffff_f000;
    let mut table = c.cr3 & PA;
    for level in (1..=4u32).rev() {
        let e: u64 = area.ram.read(table + (va >> (12 + 9 * (level - 1)) & 511) * 8)?;
        if e & 1 == 0 {
            return None;
        }
        if level == 1 || (level <= 3 && e & 0x80 != 0) {
            let size = 1u64 << (12 + 9 * (level - 1));
            return Some(e & PA & !(size - 1) | va & (size - 1));
        }
        table = e & PA;
    }
    None
}

/// The guest RIP of native `pc` in translated code, and how exact it is: the block holding it (the single-step slot or a
/// placed block, newest first) and the access sites recorded for it. Exact inside an instruction's translation up to its
/// access; between sites, a range of guest instructions.
fn locate(area: Area, pc: u64, x0: Option<u64>) -> Option<(u64, String)> {
    let tail: cache::Block = area.read_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD);
    let (b, sites_at, native, base, prefix) = if tail.flags & cache::TAIL_FLAG != 0
        && pc.checked_sub(tail.code_va()).is_some_and(|o| o < u64::from(tail.code_size))
    {
        let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        let sites_at = if tail.sites_count == 0 {
            0
        } else {
            let offset = usize::try_from(control.tail_origin.checked_sub(cache::META_VA)?).ok()?;
            cache::META_OFFSET + offset + size_of::<cache::Block>()
        };
        let native = pc - tail.code_va();
        let base = if tail.flags & cache::PIC != 0 {
            let raw = if pc == tail.code_va() {
                (x0? & !0xfff) | (tail.rip & 0xfff)
            } else {
                let slot = u64::from_le_bytes(area.read::<8>(exec::FRAME_OFFSET + exec::frame::PAGE_BASE as usize));
                (slot & !0xfff) | (tail.rip & 0xfff)
            };
            if exec::context_bits32(tail.context) { raw & 0xffff_ffff } else { raw }
        } else {
            tail.rip
        };
        (tail, sites_at, native, base, "tail ")
    } else {
        let offset = cache::head_pc(pc).checked_sub(cache::CODE_VA)?;
        if offset < cache::SLOT_BYTES as u64 {
            let b: cache::Block = area.read_record(cache::LOOKUP_OFFSET + cache::STEP_RECORD);
            return (b.flags & cache::STEP != 0).then(|| (b.rip, "exact: the single-step block".into()));
        }
        let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        let (b, sites_at) = (0..control.blocks as usize).rev().find_map(|n| {
            let meta = u32::from_le_bytes(area.read::<4>(cache::LOOKUP_OFFSET + cache::INDEX + 4 * n)) as usize;
            let b: cache::Block = area.read_record(cache::META_OFFSET + meta);
            let own = u64::from(b.start()) <= offset && offset < u64::from(b.code) + u64::from(b.code_size);
            (b.code_size != 0 && (own || hot(&b, offset))).then_some((b, cache::META_OFFSET + meta + size_of::<cache::Block>()))
        })?;
        let native = if hot(&b, offset) {
            match b.trampolines().find(|&(_, t)| t == offset) {
                Some((e, _)) => e - u64::from(b.code),
                None => offset - b.hot_body(),
            }
        } else {
            offset.wrapping_sub(u64::from(b.code))
        };
        // A position-independent translation runs for the page its guest-state slot names (`cache::running_rip`).
        let base = if b.flags & cache::PIC != 0 {
            let slot = u64::from_le_bytes(area.read::<8>(exec::FRAME_OFFSET + exec::frame::PAGE_BASE as usize));
            let raw = (slot & !0xfff) | (b.rip & 0xfff);
            if exec::context_bits32(b.context) { raw & 0xffff_ffff } else { raw }
        } else {
            b.rip
        };
        (b, sites_at, native, base, "")
    };
    let sites: Vec<Site> =
        (0..b.sites_count as usize).map(|i| area.read_record(sites_at + i * size_of::<Site>())).collect();
    let end = base.wrapping_add(u64::from(b.guest_bytes));
    let block = format!("in the {prefix}block at {base:#x} ({} guest bytes)", b.guest_bytes);
    let at = |s: &Site| base.wrapping_add(u64::from(s.guest_offset));
    // Check stubs sit after the body (their native offset in the cold tail, their instruction's start in the body): a PC at
    // or past the first one is in the stub it follows, which stands for its instruction with the state before it.
    let (stubs, inline): (Vec<&Site>, Vec<&Site>) =
        sites.iter().partition(|s| natemu_abi::code_object::kind::is_stub_kind(s.kind));
    if let Some(s) = stubs.iter().filter(|s| u64::from(s.native_offset) <= native).max_by_key(|s| s.native_offset) {
        return Some((at(s), format!("exact: in the check stub of this instruction, {block}")));
    }
    // In the body: the instruction is the one with the latest translation start at or before the PC; exact when one of its
    // inline sites is at or after the PC (it is still before that access).
    let from = inline.iter().filter(|s| u64::from(s.insn_native_offset) <= native).max_by_key(|s| s.insn_native_offset);
    if let Some(f) = from
        && inline
            .iter()
            .any(|s| s.insn_native_offset == f.insn_native_offset && native <= u64::from(s.native_offset))
    {
        return Some((at(f), format!("exact: in this instruction, before its memory access, {block}")));
    }
    let to = inline.iter().filter(|s| u64::from(s.insn_native_offset) > native).min_by_key(|s| s.insn_native_offset);
    let (low, high) = (from.map_or(base, |s| at(s)), to.map_or(end, |s| at(s)));
    let between = if sites.is_empty() { "the block has no access sites" } else { "between access sites" };
    Some((low, format!("approximate: an instruction in [{low:#x}, {high:#x}), {between}, {block}")))
}

/// Code-area offset `x` is in split block `b`'s hot copy (the resident's `cache::in_hot`).
fn hot(b: &cache::Block, x: u64) -> bool {
    b.hot_size != 0 && u64::from(b.hot) + 4 <= x && x < b.hot_body() + u64::from(b.hot_size) + 4
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block of two access sites: a PC inside an instruction's translation up to its access is exact; anywhere else in
    /// the block it is the range between the sites around it.
    #[test]
    fn native_pc_maps_through_the_sites() {
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram = unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        let area = Area { memory: &memory, vcpu: 0, vcpus: 1, epoch: 0, base: 0, ram };
        let at = cache::LOOKUP_OFFSET + cache::CONTROL;
        let mut control: cache::Control = area.read_record(at);
        control.blocks = 1;
        area.write_record(at, control);
        area.write_record(cache::LOOKUP_OFFSET + cache::INDEX, 0u32);
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        (b.rip, b.code, b.code_size, b.sites_count, b.guest_bytes) = (0x5000, 0x2_0000, 0x100, 3, 12);
        area.write_record(cache::META_OFFSET, b);
        // Two inline sites, and the check stub of the first instruction in the tail (sorted by native offset).
        let stub = natemu_abi::code_object::kind::GUARD;
        for (i, (insn, native, guest, kind)) in [(0x10, 0x18, 2, 0), (0x40, 0x48, 7, 0), (0x10, 0xc0, 2, stub)].into_iter().enumerate() {
            let mut s: Site = unsafe { std::mem::zeroed() };
            (s.insn_native_offset, s.native_offset, s.guest_offset, s.kind) = (insn, native, guest, kind);
            area.write_record(cache::META_OFFSET + size_of::<cache::Block>() + i * size_of::<Site>(), s);
        }
        let pc = |o: u64| cache::CODE_VA + 0x2_0000 + o;
        for (o, rip) in [(0x14, 0x5002), (0x44, 0x5007), (0xc0, 0x5002), (0xc8, 0x5002)] {
            let (r, note) = locate(area, pc(o), None).unwrap();
            assert!(r == rip && note.starts_with("exact"), "{o:#x}: {note}");
        }
        // (0x60: past the second instruction's access, before the stub: not exact, though the stub's instruction starts before.)
        for (o, low, high) in [(0x8, 0x5000, 0x5002), (0x30, 0x5002, 0x5007), (0x60, 0x5007, 0x500c)] {
            let (rip, note) = locate(area, pc(o), None).unwrap();
            assert!(rip == low && note.contains(&format!("[{low:#x}, {high:#x})")), "{o:#x}: {note}");
        }
        assert!(locate(area, pc(0x100), None).is_none());
    }

    #[test]
    fn native_pc_locates_pic_tail_across_regions_and_rejects_wrong_aliases() {
        let memory = Memory::with_size(exec::BACKING_BYTES + (2 << 20)).unwrap();
        let ram = unsafe { GuestRam::new(0, 2 << 20, memory.0 as u64 + exec::BACKING_BYTES as u64) };
        let area = Area { memory: &memory, vcpu: 0, vcpus: 1, epoch: 0, base: 0, ram };
        let origin_at = 0x40usize;
        let mut origin: cache::Block = unsafe { std::mem::zeroed() };
        origin.rip = 0x5000_0234;
        origin.code = (3 * cache::REGION_BYTES + cache::REGION_HEAD) as u32;
        origin.code_size = 0x40;
        origin.sites_count = 1;
        origin.guest_bytes = 10;
        origin.flags = cache::PIC | cache::TRANSLATION;
        area.write_record(cache::META_OFFSET + origin_at, origin);
        let mut s: Site = unsafe { std::mem::zeroed() };
        (s.insn_native_offset, s.native_offset, s.guest_offset, s.kind) = (0x10, 0x18, 4, 0);
        area.write_record(cache::META_OFFSET + origin_at + size_of::<cache::Block>(), s);

        let mut tail = origin;
        tail.code = cache::head_at(u64::from(origin.code), cache::TAIL as u64) as u32;
        tail.flags = (origin.flags & !(cache::RELOCATABLE | cache::GUARDED)) | cache::TAIL_FLAG;
        area.write_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD, tail);

        let mut control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        control.tail_origin = cache::META_VA + origin_at as u64;
        area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, control);

        let slot_base = 0x0000_7f12_3456_7000u64;
        area.write_record(exec::FRAME_OFFSET + exec::frame::PAGE_BASE as usize, slot_base);

        // At STORE_BASE (`tail.code_va()`): requires live x0 (None -> None, Some(x0) -> alias RIP).
        assert_eq!(locate(area, tail.code_va(), None), None);
        let (r0, note0) = locate(area, tail.code_va(), Some(0x0000_7abc_def0_1234)).unwrap();
        assert_eq!(r0, 0x0000_7abc_def0_1234);
        assert!(note0.contains("tail block at 0x7abcdef01234"), "{note0}");

        // Past STORE_BASE: uses `PAGE_BASE` + site lookup.
        let (r1, note1) = locate(area, tail.code_va() + 0x14, None).unwrap();
        assert_eq!(r1, 0x0000_7f12_3456_7238);
        assert!(note1.starts_with("exact") && note1.contains("tail block at 0x7f1234567234"), "{note1}");

        // Wrong-region TAIL alias, store::CODE_VA TAIL alias, and past tail end must return None.
        assert_eq!(locate(area, cache::TAIL_VA + 0x14, None), None);
        assert_eq!(locate(area, cache::store::CODE_VA + 3 * cache::REGION_BYTES + cache::TAIL as u64 + 0x14, None), None);
        assert_eq!(locate(area, tail.code_va() + u64::from(tail.code_size), None), None);

        // Compat32 PIC tail truncates resolved RIP to 32 bits.
        let mut tail32 = tail;
        tail32.context = (exec::CodeMode::Compat32 as u64) << 2;
        area.write_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD, tail32);
        let (r32_entry, _) = locate(area, tail32.code_va(), Some(0xffff_0000_0040_2234)).unwrap();
        assert_eq!(r32_entry, 0x0040_2234);
        let (r32_post, _) = locate(area, tail32.code_va() + 0x14, None).unwrap();
        assert_eq!(r32_post, 0x3456_7238);
    }

    /// M2 Part 2: an interpreter's typed stop is reported with its mode, bytes, operation and record; other stops add no
    /// line.
    #[test]
    fn interpreter_stops_name_mode_bytes_and_record() {
        let mut s = State::new(0, unsafe { std::mem::zeroed() });
        s.stop = exec::stop::INTERP_FAULT;
        s.native = [exec::stop::interp::word(5, 0xff, 3, 0), 0x56_78b8, 0];
        s.fault = [14, 0x11000, 0, 0x10ffd];
        let line = interpreted(&s).unwrap();
        assert!(line.contains("compatibility mode, 32-bit") && line.contains("instruction b8 78 56 (none decoded)"), "{line}");
        assert!(line.contains("exception 14 error code 0x0 cr2 0x11000"), "{line}");
        s.stop = exec::stop::INTERP_UNSUPPORTED;
        s.native[0] = exec::stop::interp::word(3, 37, 1, exec::stop::interp::GATE);
        assert!(interpreted(&s).unwrap().contains("operation 37): a far JMP through a call gate"));
        s.stop = exec::stop::INTERP_MODE;
        s.native[0] = exec::stop::interp::word(3, 43, 3, exec::stop::interp::PAGING);
        assert!(interpreted(&s).unwrap().contains("operation 43): MOV to CR0 enabling paging without IA-32e mode"));
        s.stop = exec::stop::INTERP_MEMORY;
        (s.native[0], s.fault) = (exec::stop::interp::word(1, 19, 0, exec::stop::interp::DEVICE), [0, 0xfee0_00b0, 0xfee0_0000, 0]);
        assert!(interpreted(&s).unwrap().contains("a device page at linear 0xfee000b0, guest-physical page 0xfee00000"));
        s.stop = exec::stop::HALTED;
        assert_eq!(interpreted(&s), None);
    }
}
