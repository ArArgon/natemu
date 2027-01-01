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
        natemu_abi::mmio::REQUEST_DECODE => "an MMIO instruction decode",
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
    // A PC in the dispatcher or a dispatcher slot, in any region's head alias of either row: an exit on its way to the
    // next block, whose RIP x0 holds (the dispatcher uses only x1 and x2).
    if cache::is_dispatch_pc(pc) {
        let rip = x0?;
        return Some((rip, format!("exact: in the dispatcher, entering RIP {rip:#x}")));
    }
    let control: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
    let store = area.store;
    let (code_va, code_end) = (cache::store::CODE_VA, store.code_end());
    let tail: cache::Block = area.read_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD);
    let tail_va = tail.code_va_at(code_va);
    let (b, sites_at, native, base, prefix, reclaimed_note) = if tail.flags & cache::TAIL_FLAG != 0
        && pc.checked_sub(tail_va).is_some_and(|o| o < u64::from(tail.code_size))
    {
        let native = pc - tail_va;
        let base = if tail.flags & cache::PIC != 0 {
            let raw = if pc == tail_va {
                (x0? & !0xfff) | (tail.rip & 0xfff)
            } else {
                let slot = u64::from_le_bytes(area.read::<8>(exec::FRAME_OFFSET + exec::frame::PAGE_BASE as usize));
                (slot & !0xfff) | (tail.rip & 0xfff)
            };
            if exec::context_bits32(tail.context) { raw & 0xffff_ffff } else { raw }
        } else {
            tail.rip
        };
        let (sites_at, reclaimed) = if tail.sites_count == 0 {
            (None, false)
        } else {
            let hdr: cache::store::Header =
                area.memory.read_record(area.store_offset + store.lookup_at() as usize);
            let rec_limit = hdr.record_limit.min(store.records_bytes());
            let sites_bytes = (u64::from(tail.sites_count)).saturating_mul(size_of::<Site>() as u64);
            let valid_at = control
                .tail_origin
                .checked_sub(cache::store::RECORDS_VA)
                .filter(|&off| {
                    off >= cache::FIRST_RECORD_OFFSET
                        && (off as usize).is_multiple_of(align_of::<cache::Block>())
                        && off
                            .checked_add(size_of::<cache::Block>() as u64)
                            .and_then(|e| e.checked_add(sites_bytes))
                            .is_some_and(|end| end <= rec_limit)
                })
                .and_then(|off| {
                    let rec_off = area.store_offset + store.records_at() as usize + off as usize;
                    let origin: cache::Block = area.memory.read_record(rec_off);
                    let same = control.tail_origin_epoch == hdr.epoch
                        && origin.rip == tail.rip
                        && origin.sites_count == tail.sites_count
                        && (origin.flags & cache::REGION) == (tail.flags & cache::REGION)
                        && origin.span_lo == tail.span_lo;
                    same.then_some(rec_off + size_of::<cache::Block>())
                });
            (valid_at, valid_at.is_none())
        };
        (tail, sites_at, native, base, "tail ", reclaimed)
    } else {
        let offset = pc.checked_sub(code_va).filter(|&o| o < code_end)?;
        if offset < cache::SLOT_BYTES as u64 {
            let b: cache::Block = area.read_record(cache::LOOKUP_OFFSET + cache::STEP_RECORD);
            return (b.flags & cache::STEP != 0 && offset < u64::from(b.code_size))
                .then(|| (b.rip, "exact: the single-step block".into()));
        }
        let (b, sites_at) = {
            if cache::store::in_region(offset) < cache::REGION_HEAD as u64 {
                return None;
            }
            let hdr: cache::store::Header =
                area.memory.read_record(area.store_offset + store.lookup_at() as usize);
            let rec_limit = hdr.record_limit.min(store.records_bytes());
            let chunk_idx = cache::store::chunk_index(offset);
            if chunk_idx >= (store.regions * cache::store::CHUNKS_PER_REGION) as usize {
                return None;
            }
            let ct: cache::store::ChunkTable = area.memory.read_record(
                area.store_offset
                    + store.records_at() as usize
                    + store.chunks_offset() as usize
                    + chunk_idx * size_of::<cache::store::ChunkTable>(),
            );
            if ct.epoch != hdr.epoch {
                return None;
            }
            let count = (ct.count as usize).min(cache::store::CHUNK_MAX_RECORDS);
            let rec_for = |id: u32| -> Option<(cache::Block, usize)> {
                let off = u64::from(id) << 4;
                if id == 0
                    || off < cache::FIRST_RECORD_OFFSET
                    || off.checked_add(size_of::<cache::Block>() as u64)? > rec_limit
                {
                    return None;
                }
                let at = area.store_offset + store.records_at() as usize + off as usize;
                let b: cache::Block = area.memory.read_record(at);
                let sites_bytes = (u64::from(b.sites_count)).saturating_mul(size_of::<Site>() as u64);
                if off
                    .checked_add(size_of::<cache::Block>() as u64)?
                    .checked_add(sites_bytes)?
                    > rec_limit
                {
                    return None;
                }
                Some((b, at + size_of::<cache::Block>()))
            };
            let in_code = |b: &cache::Block| {
                b.code_size != 0 && u64::from(b.start()) <= offset && offset < u64::from(b.code) + u64::from(b.code_size)
            };
            let last = |x: u64, key: fn(&cache::Block) -> u32| -> Option<usize> {
                let (mut lo, mut hi) = (0usize, count);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let (b, _) = rec_for(ct.records[mid])?;
                    if u64::from(key(&b)) <= x {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                lo.checked_sub(1)
            };
            let found = last(offset, cache::Block::start)
                .and_then(|k| rec_for(ct.records[k]).filter(|(b, _)| in_code(b)))
                .or_else(|| {
                    let x = offset.checked_sub(4)?;
                    last(x, |b| b.hot).and_then(|k| rec_for(ct.records[k]).filter(|(b, _)| hot(b, offset)))
                })?;
            if found.0.state & cache::BLOCK_READY == 0 {
                return None;
            }
            found
        };
        let native = if hot(&b, offset) {
            match b.trampolines().find(|&(_, t)| t == offset) {
                Some((e, _)) => e - u64::from(b.code),
                None => offset.wrapping_sub(b.hot_body()),
            }
        } else if offset < u64::from(b.cold_start()) {
            offset.wrapping_sub(u64::from(b.cold_start()))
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
        (b, Some(sites_at), native, base, "", false)
    };
    let sites: Vec<Site> = match sites_at {
        Some(at) => (0..b.sites_count as usize)
            .map(|i| area.memory.read_record(at + i * size_of::<Site>()))
            .collect(),
        None => Vec::new(),
    };
    let is_region = b.flags & cache::REGION != 0;
    let page_base = if is_region { base & !0xfff } else { base };
    let span_start = if is_region { page_base.saturating_add(u64::from(b.span_lo)) } else { base };
    let span_last = span_start.saturating_add(u64::from(b.guest_bytes).saturating_sub(1));
    let end = base.wrapping_add(u64::from(b.guest_bytes));
    let tail_note = if reclaimed_note { " (origin reclaimed across store epoch)" } else { "" };
    let block = if is_region {
        format!(
            "in the {prefix}region at {base:#x} (span [{span_start:#x}, {span_last:#x}], {} guest bytes){tail_note}",
            b.guest_bytes
        )
    } else {
        format!("in the {prefix}block at {base:#x} ({} guest bytes){tail_note}", b.guest_bytes)
    };
    let at = |s: &Site| page_base.wrapping_add(u64::from(s.guest_offset));
    if native >= u64::from(b.code_size) {
        return Some((base, format!("exact: before block entry, {block}")));
    }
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
    if is_region {
        let approx = from.map_or(base, |s| at(s));
        let between = if sites.is_empty() {
            "the region has no access sites"
        } else {
            "between access sites/blocks"
        };
        return Some((
            approx,
            format!("approximate: unknown instruction in region [{span_start:#x}, {span_last:#x}], {between}, {block}"),
        ));
    }
    let to = inline.iter().filter(|s| u64::from(s.insn_native_offset) > native).min_by_key(|s| s.insn_native_offset);
    let (low, high) = (from.map_or(base, |s| at(s)), to.map_or(end, |s| at(s)));
    let between = if sites.is_empty() { "the block has no access sites" } else { "between access sites" };
    Some((low, format!("approximate: an instruction in [{low:#x}, {high:#x}), {between}, {block}")))
}

/// Code-area offset `x` is in split block `b`'s hot copy (the resident's `cache::in_hot`).
fn hot(b: &cache::Block, x: u64) -> bool {
    b.in_hot(x)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn locate_shared_store_chunk_step_and_reclaimed_tail() {
        let store = cache::store::Layout::new(4, 2 << 20);
        let ram_bytes = 2 << 20;
        let store_offset = exec::BACKING_BYTES;
        let ram_offset = store_offset + store.backing_bytes() as usize;
        let memory = Memory::with_size(ram_offset + ram_bytes).unwrap();
        let ram = unsafe { GuestRam::new(0, ram_bytes as u64, memory.0 as u64 + ram_offset as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store,
            store_offset,
            debug: crate::debug::Settings::defaults(),
        };
        let hdr_off = store_offset + store.lookup_at() as usize;
        let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
        hdr.regions = store.regions;
        hdr.guest_pages = store.guest_pages;
        hdr.epoch = 3;
        hdr.code_limit = store.code_bytes();
        hdr.record_limit = store.records_bytes();
        memory.write_record(hdr_off, hdr);

        // Chunk 0, record 1 at FIRST_RECORD_OFFSET (owned by vCPU 0 in region 0).
        let rec_off = cache::FIRST_RECORD_OFFSET;
        let id = (rec_off >> 4) as u32;
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        b.rip = 0x7000;
        b.code = cache::REGION_HEAD as u32;
        b.code_size = 0x40;
        b.sites_count = 1;
        b.guest_bytes = 8;
        b.state = cache::BLOCK_READY;
        b.owner = 0;
        let rec_mem = store_offset + store.records_at() as usize + rec_off as usize;
        memory.write_record(rec_mem, b);
        let mut s: Site = unsafe { std::mem::zeroed() };
        (s.insn_native_offset, s.native_offset, s.guest_offset, s.kind) = (0x10, 0x18, 2, 0);
        memory.write_record(rec_mem + size_of::<cache::Block>(), s);

        let ct_off = store_offset + store.records_at() as usize + store.chunks_offset() as usize;
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, epoch), 3u64);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, records), id);

        let pc = cache::store::CODE_VA + u64::from(b.code) + 0x14;
        let (rip, note) = locate(area, pc, None).unwrap();
        assert_eq!(rip, 0x7002);
        assert!(note.starts_with("exact"), "{note}");

        // Padding past `code_size` inside chunk 0 must return `None`.
        assert_eq!(locate(area, cache::store::CODE_VA + u64::from(b.code) + u64::from(b.code_size), None), None);

        // Late peer chunk in region 3 (chunk owner = 1, active epoch = 3) locates peer block.
        let r3_chunk = (3 * cache::store::CHUNKS_PER_REGION + 1) as usize;
        let peer_rec_off = rec_off + 0x200;
        let peer_id = (peer_rec_off >> 4) as u32;
        let peer_code = (3 * cache::REGION_BYTES + cache::REGION_HEAD + cache::store::CHUNK_BYTES) as u32;
        let mut pb: cache::Block = unsafe { std::mem::zeroed() };
        pb.rip = 0x9000;
        pb.code = peer_code;
        pb.code_size = 0x20;
        pb.guest_bytes = 4;
        pb.state = cache::BLOCK_READY;
        pb.owner = 1;
        memory.write_record(store_offset + store.records_at() as usize + peer_rec_off as usize, pb);
        let peer_ct_off = ct_off + r3_chunk * size_of::<cache::store::ChunkTable>();
        memory.write_record(peer_ct_off + std::mem::offset_of!(cache::store::ChunkTable, epoch), 3u64);
        memory.write_record(peer_ct_off + std::mem::offset_of!(cache::store::ChunkTable, owner), 1u32);
        memory.write_record(peer_ct_off + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
        memory.write_record(peer_ct_off + std::mem::offset_of!(cache::store::ChunkTable, records), peer_id);
        assert_eq!(locate(area, cache::store::CODE_VA + u64::from(peer_code) + 8, None).map(|(r, _)| r), Some(0x9000));

        // Reject region-0 & region-3 `DISPATCH`/`PROBES` head aliases and unmapped regions (`>= store.regions`).
        for r in [0u64, 3u64] {
            let head_base = cache::store::CODE_VA + r * cache::REGION_BYTES;
            assert_eq!(locate(area, head_base + cache::DISPATCH as u64, None), None);
            assert_eq!(locate(area, head_base + cache::PROBES as u64, None), None);
        }
        assert_eq!(locate(area, cache::store::CODE_VA + store.code_end(), None), None);
        assert_eq!(locate(area, cache::store::CODE_VA + 5 * cache::REGION_BYTES + cache::REGION_HEAD, None), None);

        // Region 0 `SLOT` STEP bounded to `code_size`; nonzero-region `SLOT` alias must return `None`.
        let mut step: cache::Block = unsafe { std::mem::zeroed() };
        (step.rip, step.code_size, step.flags) = (0x8000, 0x10, cache::STEP);
        area.write_record(cache::LOOKUP_OFFSET + cache::STEP_RECORD, step);
        assert_eq!(
            locate(area, cache::store::CODE_VA + cache::SLOT as u64 + 8, None).map(|(r, _)| r),
            Some(0x8000)
        );
        assert_eq!(
            locate(area, cache::store::CODE_VA + 2 * cache::REGION_BYTES + cache::SLOT as u64 + 8, None),
            None
        );
        assert_eq!(locate(area, cache::store::CODE_VA + cache::SLOT as u64 + 0x10, None), None);
        assert_eq!(locate(area, cache::store::CODE_VA + 2 * cache::REGION_BYTES + cache::SLOT as u64 + 0x10, None), None);

        // Reclaimed tail origin across epoch returns approximate tail location with note instead of failing.
        let mut tail = b;
        tail.code = cache::TAIL as u32;
        tail.flags = cache::TAIL_FLAG;
        area.write_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD, tail);
        let mut ctl: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        ctl.tail_origin = cache::store::RECORDS_VA + rec_off;
        ctl.tail_origin_epoch = 2; // stale epoch != hdr.epoch (3)
        area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl);
        let (t_rip, t_note) = locate(area, cache::store::CODE_VA + cache::TAIL as u64 + 4, None).unwrap();
        assert_eq!(t_rip, 0x7000);
        assert!(t_note.contains("origin reclaimed across store epoch"), "{t_note}");
    }

    #[test]
    fn locate_region_and_tail_region_blocks() {
        let store = cache::store::Layout::new(4, 2 << 20);
        let ram_bytes = 2 << 20;
        let store_offset = exec::BACKING_BYTES;
        let ram_offset = store_offset + store.backing_bytes() as usize;
        let memory = Memory::with_size(ram_offset + ram_bytes).unwrap();
        let ram = unsafe { GuestRam::new(0, ram_bytes as u64, memory.0 as u64 + ram_offset as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store,
            store_offset,
            debug: crate::debug::Settings::defaults(),
        };
        let hdr_off = store_offset + store.lookup_at() as usize;
        let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
        hdr.regions = store.regions;
        hdr.guest_pages = store.guest_pages;
        hdr.epoch = 5;
        hdr.code_limit = store.code_bytes();
        hdr.record_limit = store.records_bytes();
        memory.write_record(hdr_off, hdr);

        // Top canonical page `0xffff_ffff_ffff_f000`, entry `A = 0xf040`, `span_lo = 0x10`, `guest_bytes = 0xff0`
        // (covers up to `0xffff_ffff_ffff_ffff` inclusive without wrapping!), site at `guest_offset = 0x10` (`lo < A`).
        let rec_off = cache::FIRST_RECORD_OFFSET;
        let id = (rec_off >> 4) as u32;
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        b.rip = 0xffff_ffff_ffff_f040;
        b.code = cache::REGION_HEAD as u32;
        b.code_size = 0x60;
        b.sites_count = 1;
        b.guest_bytes = 0xff0;
        b.span_lo = 0x10;
        b.region_stops = 1;
        b.flags = cache::REGION;
        b.state = cache::BLOCK_READY;
        b.owner = 0;
        let rec_mem = store_offset + store.records_at() as usize + rec_off as usize;
        memory.write_record(rec_mem, b);
        let mut s: Site = unsafe { std::mem::zeroed() };
        (s.insn_native_offset, s.native_offset, s.guest_offset, s.kind) = (0x20, 0x28, 0x10, 0);
        memory.write_record(rec_mem + size_of::<cache::Block>(), s);

        let ct_off = store_offset + store.records_at() as usize + store.chunks_offset() as usize;
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, epoch), 5u64);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, records), id);

        // Exact site hit uses `page_base + guest_offset` (`0xffff_ffff_ffff_f010`, even though `lo < A`).
        let pc_exact = cache::store::CODE_VA + u64::from(b.code) + 0x24;
        let (rip, note) = locate(area, pc_exact, None).unwrap();
        assert_eq!(rip, 0xffff_ffff_ffff_f010);
        assert!(note.starts_with("exact") && note.contains("0xfffffffffffffff"), "{note}");

        // Between sites/blocks in a region reports inclusive span without bogus `[low, high)`.
        let pc_between = cache::store::CODE_VA + u64::from(b.code) + 0x34;
        let (rip_b, note_b) = locate(area, pc_between, None).unwrap();
        assert_eq!(rip_b, 0xffff_ffff_ffff_f010);
        assert!(note_b.contains("unknown instruction in region [0xfffffffffffff010, 0xffffffffffffffff]"), "{note_b}");

        // `TAIL_FLAG | REGION` preserving `span_lo` resolves exact site through its epoch-checked origin.
        let mut tail = b;
        tail.code = cache::TAIL as u32;
        tail.flags = cache::TAIL_FLAG | cache::REGION;
        area.write_record(cache::LOOKUP_OFFSET + cache::TAIL_RECORD, tail);
        let mut ctl: cache::Control = area.read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
        ctl.tail_origin = cache::store::RECORDS_VA + rec_off;
        ctl.tail_origin_epoch = 5;
        area.write_record(cache::LOOKUP_OFFSET + cache::CONTROL, ctl);
        let (t_rip, t_note) = locate(area, cache::store::CODE_VA + cache::TAIL as u64 + 0x24, None).unwrap();
        assert_eq!(t_rip, 0xffff_ffff_ffff_f010);
        assert!(t_note.starts_with("exact") && t_note.contains("tail region"), "{t_note}");
    }

    #[test]
    fn locate_split_pic_prologue_does_not_underflow_or_match_sites() {
        let store = cache::store::Layout::new(4, 2 << 20);
        let ram_bytes = 2 << 20;
        let store_offset = exec::BACKING_BYTES;
        let ram_offset = store_offset + store.backing_bytes() as usize;
        let memory = Memory::with_size(ram_offset + ram_bytes).unwrap();
        let ram = unsafe { GuestRam::new(0, ram_bytes as u64, memory.0 as u64 + ram_offset as u64) };
        let area = Area {
            memory: &memory,
            vcpu: 0,
            vcpus: 1,
            epoch: 0,
            base: 0,
            ram,
            store,
            store_offset,
            debug: crate::debug::Settings::defaults(),
        };
        area.write_record(exec::FRAME_OFFSET + exec::frame::PAGE_BASE as usize, 0x7f12_3456_7000u64);
        let hdr_off = store_offset + store.lookup_at() as usize;
        let mut hdr: cache::store::Header = unsafe { std::mem::zeroed() };
        hdr.regions = store.regions;
        hdr.guest_pages = store.guest_pages;
        hdr.epoch = 3;
        hdr.code_limit = store.code_bytes();
        hdr.record_limit = store.records_bytes();
        memory.write_record(hdr_off, hdr);

        let rec_off = cache::FIRST_RECORD_OFFSET;
        let id = (rec_off >> 4) as u32;
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        b.rip = 0x7f00_0000_1040;
        b.context = 3;
        b.source_gpa = [0x20_0000, u64::MAX];
        b.code = cache::REGION_HEAD as u32 + 0x2000;
        b.code_size = 0x60;
        b.sites_count = 2;
        b.guest_bytes = 16;
        b.owner = 0;
        b.flags = cache::TIER0 | cache::TRANSLATION | cache::PIC | cache::GUARDED;
        b.links[0] = exec::LinkPoint { offset: 0x18, word: natemu_abi::pic::load_base(0), target: 0x7f00_0000_1050 };
        b.hot = cache::REGION_HEAD as u32 + 0x100;
        b.hot_size = 0x18;
        b.hot_body = b.hot_body_for();
        b.state = cache::BLOCK_READY;
        b.page_generations = [1, 0];

        let rec_mem = store_offset + store.records_at() as usize + rec_off as usize;
        memory.write_record(rec_mem, b);
        let mut s_inline: Site = unsafe { std::mem::zeroed() };
        (s_inline.insn_native_offset, s_inline.native_offset, s_inline.guest_offset, s_inline.kind) = (0x8, 0xc, 4, 0);
        let mut s_stub: Site = unsafe { std::mem::zeroed() };
        (s_stub.insn_native_offset, s_stub.native_offset, s_stub.guest_offset, s_stub.kind) =
            (0x8, 0x40, 4, natemu_abi::code_object::kind::SPLIT);
        memory.write_record(rec_mem + size_of::<cache::Block>(), s_inline);
        memory.write_record(rec_mem + size_of::<cache::Block>() + size_of::<Site>(), s_stub);

        let ct_off = store_offset + store.records_at() as usize + store.chunks_offset() as usize;
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, epoch), 3u64);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, owner), 0u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, count), 1u32);
        memory.write_record(ct_off + std::mem::offset_of!(cache::store::ChunkTable, records), id);

        // PC at hot_body - 4 (AND_PAGE) wraps native to u64::MAX - 3: must not panic and must not match inline/stub sites.
        let pc_and = cache::store::CODE_VA + b.hot_body() - 4;
        let (rip_and, note_and) = locate(area, pc_and, None).unwrap();
        assert_eq!(rip_and, 0x7f12_3456_7040);
        assert!(note_and.contains("before block entry"), "{note_and}");
        assert!(!note_and.contains("check stub") && !note_and.contains("before its memory access"), "{note_and}");

        // PC at hot_body + 0 (STORE_BASE): native = 0 < inline site (0x8), does not match sites.
        let pc_str = cache::store::CODE_VA + b.hot_body();
        let (rip_str, note_str) = locate(area, pc_str, None).unwrap();
        assert_eq!(rip_str, 0x7f12_3456_7040);
        assert!(!note_str.contains("check stub"), "{note_str}");
    }
}
