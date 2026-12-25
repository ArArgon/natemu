//! M3, device accesses from translated code. A guest-physical page that is not guest RAM is a device page if a device
//! claims it (the host's registry, or this vCPU's LAPIC page whatever its mode) and unassigned otherwise. Shadows never map
//! a device page, so every access to it aborts at its access site. An unassigned page is shadowed only for reads, read-only
//! onto the shared all-ones page, once a read touches it ([`ones`], L3's amendment: every read form then runs natively);
//! a write to it aborts as to a device page. The site's walk runs first ([`translate`]: #PF, and before
//! it the canonical #GP/#SS and #AC checks of [`access_aborted`]), so every fault the guest tables owe comes before the
//! device (its A/D updates stay, as on x86, also when the access is then refused). The instruction is completed from its
//! site's completion record (`code_object::completion`, fexc's decode of the instruction it translated, never the guest
//! bytes now): the state at the instruction is banked, the device access is made once ([`local`], else the host:
//! [`REQUEST_DEVICE`]), the load's register merged as x86 does and RIP moved past the instruction; it never runs again,
//! so the device sees each access exactly once. A peer rewriting the code meanwhile changes nothing here: the block ran
//! the old instruction, and a block a rewrite killed is stepped from the new bytes before any site is served
//! ([`aborted`]). Device pages are uncached (UC): the access is one operation in program order, every earlier access of
//! this vCPU complete before it (`dsb sy` before the exit) and every later one after its final reply. A deferred access
//! waits with owned completion data, releasing shadows and acknowledging host RAM windows; it never reissues the access.
//! Refused, before any device effect, with the state at the instruction (`unsupported_mmio`, the reason in
//! [`Mmio::status`]): atomic sites (LOCK forms, XCHG), pair/push/pop sites, accesses crossing a page with a device page on
//! either side, sites without a completion record, pages no device claims, accesses a device refuses, and system
//! instructions' and deliveries' own accesses to device pages ([`system_access`]).
//!
//! Mapped device memory (docs/restructure/mapped-device-memory-plan.md) is not a device page: a page of an enabled region
//! of the host's table ([`mapped`]) is shadowed onto the region by `translate` and accessed natively, as RAM is.
//!
//! Cost: each device access ends its block (the resident dispatches at the next RIP, an L1/L2 lookup, not a re-entry of
//! the rest of the block) and, unless [`local`] serves it, makes one host exit plus polls if completion is deferred.
use super::*;
use natemu_abi::execution::{
    MMIO_VA, Mmio, REPLY_DEVICE, REPLY_DEVICE_POLL, REPLY_PAGE, REQUEST_DEVICE,
    REQUEST_DEVICE_POLL, REQUEST_PAGE, mmio as status,
};

/// `gpa` is guest RAM (anything else is a device page, or ROM: [`rom`]).
pub(super) fn ram(gpa: u64) -> bool {
    guest_ram().range(gpa, 1).is_some()
}
/// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): an enabled region of the host's table, which the
/// resident reaches through its EL1 alias (`alias` backs guest-physical `base` .. `base + len`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Region {
    pub base: u64,
    pub len: u64,
    pub alias: u64,
}
impl Region {
    /// Guest RAM and this region: the memory of an access whose pages are RAM or in this region (`GuestRam` holds four
    /// regions; RAM takes three at most, so one mapped region fits and two never are joined: an access touching two
    /// regions is refused by its caller).
    pub fn memory(self) -> GuestRam {
        // SAFETY: the host maps the region's alias EL1 read/write for the VM's life (`Backing::machine`), disjoint from
        // RAM's; alias and base are page-aligned (so they agree modulo 8).
        unsafe { guest_ram().and(self.base, self.len, self.alias) }
    }
}
/// The enabled region holding `gpa`, a page that is not RAM (callers test RAM first: no RAM path reads the table), or
/// `None`. Overlapping regions: the lowest-numbered entry wins. The install protocol: this vCPU's holding flag
/// (`cache::holding`, SeqCst) is set before the table is read, so a host remap's shootdown (Task 3) either finds the flag
/// or this read sees the new table. A table never published (`seq` 0) has no region and never will: `Backing::machine`
/// publishes every region's entry (disabled) before any vCPU exists, so `seq` is nonzero exactly in a VM with regions,
/// and that case skips the flag.
#[inline(always)]
pub(super) fn pam_bits(gpa: u64) -> (bool, bool) {
    if !(0xc_0000..0x10_0000).contains(&gpa) {
        return (false, false);
    }
    let table = cache::mapped_regions();
    if table.seq.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return (false, false);
    }
    let (_, _, pam) = table.read_with_pam();
    natemu_abi::execution::pam_access(pam, gpa)
}
pub(super) fn mapped(gpa: u64) -> Option<Region> {
    use core::sync::atomic::Ordering::Relaxed;
    let table = cache::mapped_regions();
    if table.seq.load(Relaxed) == 0 {
        return None;
    }
    cache::holding();
    // The flag's store before the table's loads (store then load: the read's Acquire alone would not order them).
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    let (_, regions, pam) = table.read_with_pam();
    if let Some(r) = regions.iter().find(|r| r.enabled != 0 && gpa.wrapping_sub(r.base) < r.len) {
        return Some(Region { base: r.base, len: r.len, alias: r.alias });
    }
    if let Some((base, len)) = natemu_abi::execution::pam_rw_region(pam, gpa) {
        return Some(Region { base, len, alias: GUEST_RAM_VA + base });
    }
    live(gpa)
}
/// The live window's mapping holding `gpa` ([`mapped`], after its holding flag and fence: the window's base and entries are
/// read after both). Its shadow stays valid until this vCPU next parks: an entry goes only while every vCPU is parked.
fn live(gpa: u64) -> Option<Region> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed};
    let table = cache::live_regions();
    let base = table.base.load(Acquire);
    let offset = gpa.wrapping_sub(base);
    if base == 0 || offset >= table.len.load(Relaxed) {
        return None;
    }
    // Before the entries are read, and for a hole too. No fence: an unmap reads it only once this vCPU has parked.
    table.held[cache::vcpu()].store(1, core::sync::atomic::Ordering::SeqCst);
    let r = table.find(offset)?;
    Some(Region { base: base + r.offset, len: r.len, alias: natemu_abi::execution::LIVE_VA + r.pool })
}
/// `gpa`, which is not RAM, is ROM: read as RAM, a store to it dropped, as x86 drops a store to ROM. Asked only on the paths
/// that found a page outside RAM, so RAM's paths are as without one. Either the firmware image ([`image`]), an i440FX PAM
/// read-only shadow RAM region (`RE=1, WE=0` in `0xC0000..0x100000`), or the legacy ROM range (`Control::legacy_rom`,
/// when PAM has not enabled writes to that slice).
pub(super) fn rom(gpa: u64) -> bool {
    if image(gpa) {
        return true;
    }
    let (start, end) = cache::control().legacy_rom;
    if (0xc_0000..0x10_0000).contains(&gpa) {
        let table = cache::mapped_regions();
        if table.seq.load(core::sync::atomic::Ordering::Relaxed) != 0 {
            cache::holding();
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            let (_, _, pam) = table.read_with_pam();
            let (re, we) = natemu_abi::execution::pam_access(pam, gpa);
            if re && !we {
                return true;
            }
            if we {
                return false;
            }
        }
    }
    gpa.wrapping_sub(start) < end - start
}
/// M2 Part 2, the firmware boot mode (docs/restructure/firmware-mode.md): `gpa`, which is not RAM, is in the firmware image
/// (`exec::FIRMWARE_END` - `Control::firmware_bytes` .. 4 GiB; none when that is 0): ROM that is also fetched as RAM.
pub(super) fn image(gpa: u64) -> bool {
    let bytes = cache::control().firmware_bytes;
    gpa.wrapping_sub(natemu_abi::execution::FIRMWARE_END - bytes) < bytes
}
/// The ROM ([`rom`]: the firmware image, the legacy ROM range, and PAM shadow RAM `[0xC0000, 0x100000)`) through the
/// resident's alias. Backing `[0xC0000, 0x100000)` unconditionally avoids TOCTOU if a peer clears PAM concurrently, and
/// keeps `GuestRam` regions strictly disjoint from `Control::legacy_rom`.
pub(super) fn roms() -> GuestRam {
    let c = cache::control();
    let low_legacy = if c.legacy_rom.0 < 0xc_0000 && c.legacy_rom.1 > c.legacy_rom.0 {
        (c.legacy_rom.0, c.legacy_rom.1.min(0xc_0000))
    } else {
        (0, 0)
    };
    // SAFETY: the host maps the image's blocks of the alias at prepare, and the low span (the hole included), for the VM's
    // life; `[0xC0000, 0x100000)` is disjoint from both `firmware_bytes` and `low_legacy`.
    let m = unsafe { natemu_abi::execution::rom_ram(c.firmware_bytes, low_legacy, GUEST_RAM_VA) };
    unsafe { m.and(0xc_0000, 0x4_0000, GUEST_RAM_VA + 0xc_0000) }
}
fn exchange() -> *mut Mmio {
    MMIO_VA as *mut Mmio
}
/// A refusal made before any request: the record names no access (its request fields are cleared, the count kept).
pub(super) fn stop_with(s: &State, why: u64) -> ! {
    unsafe {
        let m = read_record(exchange());
        write_record(
            exchange(),
            &Mmio {
                status: why,
                completed: m.completed,
                ..Mmio::default()
            },
        );
    }
    halt(s, stop::UNSUPPORTED_MMIO)
}

/// Stops at `site`'s instruction with `why` ([`status`]): nothing of it done.
pub(super) fn refuse(mut s: State, f: &NativeFrame, b: &Block, site: &Site, why: u64) -> ! {
    bank_at(&mut s, f, b, site);
    stop_with(&s, why)
}
/// A system instruction's or a delivery's own access (`segments::linear`) to a device page: refused at the instruction.
pub(super) fn system_access(s: &State) -> ! {
    stop_with(s, status::SYSTEM)
}

/// L3 (amendment): a read at `site` whose non-RAM pages (`device`, of the linear pages `touched`; walked, so every fault
/// came first) are all unassigned or in the firmware image: each is shadowed read-only onto the shared all-ones page (the
/// image's onto the image) and `true` returned (the caller
/// retries the instruction, which then runs natively, any read form). `false`: a page is a device's (this vCPU's LAPIC page
/// whatever its mode, or one the host's registry claims): the device path. Under the strict switch the read stops
/// (`unassigned`). The host counts each page asked about as a read (a fill), also one then found next to a claimed page.
/// A claimed page is asked about once while it stays in this vCPU's small table (`cache::Control::claimed_pages`).
/// Asks the host about `gpa`'s page (`write`: true when classifying a dropped store), preserving recovery across cache invalidations.
fn classify_site_page(
    s: &mut State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    gpa: u64,
    write: bool,
) -> u64 {
    let recovery = BankSite::at(b, site);
    let generation = s.generation;
    let epoch = cache::store_epoch();
    let status = unsafe { page(s, gpa, write) };
    if s.generation != generation
        || cache::flush_pending()
        || cache::store_epoch() != epoch
        || (b.flags & cache::STEP == 0 && cache::is_dead(b))
    {
        recovery.bank(s, f);
        take_invalidations(s);
        // The guest already crossed this boundary (possibly under MOV SS or STI), so drop any
        // provisional data-watch hits from the discarded instruction before re-fetching via step.
        s.debug &= !(0xf << debug::HITS);
        step(s)
    }
    status
}

/// Drops a plain non-writeback vector/pair store (e.g. `MOVUPS` / `VMOVDQU`) to unassigned/ROM pages when no completion
/// record exists; returns if the access hit a claimed device, a newly mapped region (`reset_shadows` retries), or a
/// strict/disallowed form so `mmio::device` handles or refuses it.
pub(super) fn drop_unassigned_store(
    s: &mut State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    touched: [Option<u64>; 2],
    device: [Option<u64>; 2],
    elr: u64,
    spsr: u64,
) {
    if s.cpu.dr[5] & DR7_ENABLES != 0
        || !matches!(site.kind, object::kind::STORE | object::kind::STORE_PAIR)
        || site.rmw != object::RMW_NONE
        || site.writeback != object::WB_NONE
        || object::string_completion(site).is_some()
        || object::completion(site).is_some()
    {
        return;
    }
    if touched[0].is_none() || device[0].is_none() || (touched[1].is_some() && device[1].is_none()) {
        return;
    }
    // SAFETY: `elr` is the aborted native instruction of a live block in EL0 execute-only code.
    if !natemu_abi::execution::is_plain_store(unsafe { (elr as *const u32).read() }) {
        return;
    }
    let seq = super::mapped_seq();
    if device.iter().flatten().any(|&g| mapped(g).is_some() && !super::lapic::claims(g) && !rom(g)) {
        super::reset_shadows(s);
        return;
    }
    // Write-only PAM shadow RAM (RE=0, WE=1): must store to backing RAM via `emulate_mmio`, not drop.
    if device.iter().flatten().any(|&g| pam_bits(g).1) {
        return;
    }
    let pages = [device[0].map(|g| g & !4095), device[1].map(|g| g & !4095)];
    // Do not consult or populate `claimed_pages` here: a dynamic PCI memory-window page whose BAR
    // was enabled earlier and later disabled must be classified live so vector writes drop cleanly.
    if pages.iter().flatten().any(|&g| super::lapic::claims(g)) {
        return;
    }
    for (k, gpa) in pages.into_iter().enumerate() {
        let Some(gpa) = gpa else { continue };
        if k == 1 && pages[0] == Some(gpa) {
            continue;
        }
        if rom(gpa) {
            continue;
        }
        match classify_site_page(s, f, b, site, gpa, true) {
            status::DONE => {}
            status::CLAIMED => {
                // Re-check mapped regions (and `mapped_seq` for rapid 0->1->0 BAR flips) in case a peer
                // concurrently changed a mapped BAR before its shootdown reached us: reset shadows to retry.
                if super::mapped_seq() != seq
                    || device
                        .iter()
                        .flatten()
                        .any(|&g| mapped(g).is_some() && !super::lapic::claims(g) && !rom(g))
                {
                    super::reset_shadows(s);
                }
                return;
            }
            status::UNASSIGNED => refuse(*s, f, b, site, status::UNASSIGNED),
            _ => halt(s, stop::BAD_REPLY),
        }
    }
    s.last_retry = [0; 4];
    unsafe {
        write_record(record(), s);
        resume(s, &raw mut (*shared()).captured, elr + 4, spsr)
    }
}

pub(super) fn ones(
    s: &mut State,
    f: &NativeFrame,
    b: &Block,
    site: &Site,
    touched: [Option<u64>; 2],
    device: [Option<u64>; 2],
) -> bool {
    // Mapped device memory: the caller's walk found these pages in no enabled region (or found this vCPU's APIC page or
    // ROM, which decode first: `translate`); one found in a region now was published since (a remap race). Every shadow
    // goes and `true` is returned: `access_aborted` then retries the access, classifying the page again (the reset moves
    // the generation, so the retry is progress); `wrapped_load` goes on and reads the page as all-ones (its copy reads a
    // page outside RAM so), a read that linearizes before the publish (legal: it raced the move).
    if device.iter().flatten().any(|&g| mapped(g).is_some() && !super::lapic::claims(g) && !rom(g)) {
        super::reset_shadows(s);
        return true;
    }
    readable_pages(s, touched, device, |s, gpa| {
        classify_site_page(s, f, b, site, gpa, false)
    })
    .unwrap_or_else(|why| refuse(*s, f, b, site, why))
}

/// Share the native read-shadow classification with resident operations whose CPU bank already
/// describes the instruction. A strict unassigned stop is reported to the caller at its own fault root.
pub(super) fn readable_pages(
    s: &mut State,
    touched: [Option<u64>; 2],
    mut device: [Option<u64>; 2],
    mut classify: impl FnMut(&mut State, u64) -> u64,
) -> Result<bool, u64> {
    // M2 Part 2: a page of ROM (the firmware image, or the legacy ROM range) is shadowed read-only onto its own bytes (no
    // host request; not global, so a CR3 load drops it and the next read shadows it again); the caller retries the read,
    // which then runs natively.
    if device.iter().flatten().any(|&g| rom(g)) {
        for (va, gpa) in touched.into_iter().zip(device.iter_mut()) {
            if let (Some(va), Some(g)) = (va, *gpa)
                && rom(g)
            {
                super::install_rom(s, va, g, false);
                *gpa = None;
            }
        }
        if device == [None; 2] {
            return Ok(true);
        }
    }
    if device.iter().flatten().any(|&g| super::lapic::claims(g)) {
        return Ok(false);
    }
    // Mapped device memory: a page of an enabled region is never shadowed onto the all-ones page. Translated code's
    // accesses classify it first (`translate`) and never come here with one; the resident's own reads that do (a
    // compatibility FS/GS string) have no completion for it.
    if device.iter().flatten().any(|&g| mapped(g).is_some()) {
        return Err(status::FORM);
    }
    // A page already shadowed onto the all-ones page (the access aborted on its other page) is not asked about again.
    let cpl = s.cpu.cpl;
    let ones = |va: Option<u64>| {
        va.is_some_and(|va| {
            tables::descriptor(cpl, va) & 0xffff_ffff_f001 == natemu_abi::ALL_ONES_IPA | 1
        })
    };
    let fresh = [0, 1].map(|k| device[k].filter(|_| !ones(touched[k])));
    let mut claimed = false;
    for &gpa in fresh.iter().flatten() {
        let gpa = gpa & !4095;
        if cache::control().claimed(gpa) {
            claimed = true;
            continue;
        }
        match classify(s, gpa) {
            status::DONE => {}
            status::CLAIMED => {
                // The host's registry is frozen: remember the claim instead of asking again.
                cache::control().remember_claim(gpa);
                claimed = true;
            }
            status::UNASSIGNED => return Err(status::UNASSIGNED),
            _ => halt(s, stop::BAD_REPLY),
        }
    }
    if claimed {
        return Ok(false);
    }
    for (va, gpa) in touched.into_iter().zip(device) {
        if let (Some(va), Some(gpa)) = (va, gpa)
            && !ones(Some(va))
        {
            super::install_ones(s, va, gpa);
        }
    }
    Ok(true)
}
/// M2 Part 2, the boot-time interpreter's access to non-RAM page `gpa` (layer 3 of its memory model): `Ok` for an
/// unassigned page (reads all-ones, writes ignored), else the typed stop's detail: a device's page
/// (`stop::interp::DEVICE`: this vCPU's LAPIC page whatever its mode, a claim remembered, or the host's registry), or an
/// unassigned page under the strict switch (`stop::interp::UNASSIGNED`). The host counts the page asked about as a fill, as
/// for [`ones`]'s.
pub(super) fn unassigned(s: &mut State, gpa: u64) -> Result<(), u64> {
    let gpa = gpa & !4095;
    if super::lapic::claims(gpa) || cache::control().claimed(gpa) {
        return Err(stop::interp::DEVICE);
    }
    match unsafe { page(s, gpa, false) } {
        status::DONE => Ok(()),
        status::CLAIMED => {
            cache::control().remember_claim(gpa);
            Err(stop::interp::DEVICE)
        }
        status::UNASSIGNED => Err(stop::interp::UNASSIGNED),
        _ => halt(s, stop::BAD_REPLY),
    }
}
/// Asks the host about non-RAM page `gpa` ([`REQUEST_PAGE`]): its status.
pub(super) unsafe fn page(s: &mut State, gpa: u64, write: bool) -> u64 {
    unsafe {
        let completed = read_record(exchange()).completed;
        write_record(
            exchange(),
            &Mmio {
                gpa,
                write: u64::from(write),
                completed,
                ..Mmio::default()
            },
        );
        let prev = cache::barrier_leave_host(s);
        (s.request, s.reply) = (REQUEST_PAGE, NONE);
        write_record(record(), s);
        let p = crate::perf::enter(crate::perf::HOST);
        asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
        crate::perf::leave(p);
        *s = load();
        cache::barrier_return_host(s, prev);
        s.request = NONE;
        if s.reply != REPLY_PAGE {
            halt(s, stop::BAD_REPLY)
        }
        read_record(exchange()).status
    }
}

/// The resident's own devices (fast path, no host exit): the access to `gpa` of `width` bytes (a store's `data`, or a
/// load), answered with the load's value (0 for a store), or `None` when no resident device claims the page: this vCPU's
/// local APIC in xAPIC mode (X3, [`super::lapic::mmio`]; an access it does not implement is refused as a device's).
fn local(s: &mut State, gpa: u64, width: u64, data: Option<u64>) -> Option<u64> {
    if (0xc_0000..0x10_0000).contains(&gpa) && (gpa & 4095) + width <= 4096 {
        let (re, we) = pam_bits(gpa);
        let addr = (GUEST_RAM_VA + gpa) as usize;
        if let Some(val) = data {
            if we {
                // SAFETY: [0xC0000, 0x100000) is backed in GUEST_RAM_VA for the VM's life; single-page access.
                unsafe {
                    asm!("dmb ish", options(nostack, preserves_flags));
                    match width {
                        1 => (addr as *mut u8).write_volatile(val as u8),
                        2 if addr & 1 == 0 => (addr as *mut u16).write_volatile(val as u16),
                        4 if addr & 3 == 0 => (addr as *mut u32).write_volatile(val as u32),
                        8 if addr & 7 == 0 => (addr as *mut u64).write_volatile(val),
                        _ => {
                            let bytes = val.to_le_bytes();
                            for (i, &b) in bytes.iter().take((width as usize).min(8)).enumerate() {
                                ((addr + i) as *mut u8).write_volatile(b);
                            }
                        }
                    }
                    asm!("dmb ish", options(nostack, preserves_flags));
                }
                return Some(0);
            }
        } else if re {
            // SAFETY: [0xC0000, 0x100000) is backed in GUEST_RAM_VA for the VM's life; single-page access.
            let out = unsafe {
                asm!("dmb ish", options(nostack, preserves_flags));
                let v = match width {
                    1 => u64::from((addr as *const u8).read_volatile()),
                    2 if addr & 1 == 0 => u64::from((addr as *const u16).read_volatile()),
                    4 if addr & 3 == 0 => u64::from((addr as *const u32).read_volatile()),
                    8 if addr & 7 == 0 => (addr as *const u64).read_volatile(),
                    _ => {
                        let mut bytes = [0u8; 8];
                        for (i, slot) in bytes.iter_mut().take((width as usize).min(8)).enumerate() {
                            *slot = ((addr + i) as *const u8).read_volatile();
                        }
                        u64::from_le_bytes(bytes)
                    }
                };
                asm!("dmb ish", options(nostack, preserves_flags));
                v
            };
            return Some(out);
        }
    }
    match super::lapic::mmio(s, gpa, width, data)? {
        Ok(v) => Some(v),
        Err(()) => stop_with(s, status::DEVICE),
    }
}

/// M2 task 4: a 4-byte load of a local APIC register, completed in place: the Arm load word that aborted (`ldr wT`, checked
/// here to be one: unsigned offset, register offset or unscaled, no writeback) gets the register's value in `wT` and the
/// block goes on after it, as after a load from RAM, where [`device`] would bank the state, end the block and dispatch at
/// the next RIP. The same access, made once: a read of an APIC register has no effect ([`super::lapic::peek`] answers only
/// those), and nothing [`device`] does after its access has anything to do here (no data breakpoint is armed, and the
/// instruction's end is the block's business as for any load). Linux reads the in-service register at every INT 0x80
/// system call (since 6.7, to tell the instruction from an external interrupt on its vector) and the timer's current
/// count from its clock event code. Returns when the access is not such a load.
pub(super) fn load_in_place(s: &State, site: &Site, gpa: u64, elr: u64, spsr: u64) {
    if site.kind != object::kind::LOAD
        || site.width != 4
        || site.writeback != object::WB_NONE
        || s.cpu.dr[5] & DR7_ENABLES != 0
        || object::string_completion(site).is_some()
    {
        return;
    }
    // SAFETY: `elr` is the aborted word of a live block (the caller found its site there).
    let word = unsafe { (elr as *const u32).read() };
    let plain = match word >> 21 {
        0x5ca | 0x5cb => true,                                        // ldr wT, [xN, #imm]
        0x5c3 => word >> 10 & 3 == 2,                                 // ldr wT, [xN, xM/wM, extend]
        0x5c2 => word >> 10 & 3 == 0,                                 // ldur wT, [xN, #imm]
        _ => false,
    };
    if !plain {
        return;
    }
    let Some(value) = super::lapic::peek(s, gpa) else {
        return;
    };
    unsafe {
        let frame = &raw mut (*shared()).captured;
        if word & 31 != 31 {
            (*frame).x[(word & 31) as usize] = value & 0xffff_ffff;
        }
        let mut m = read_record(exchange());
        m.completed += 1;
        write_record(exchange(), &m);
        write_record(record(), s);
        resume(s, frame, elr + 4, spsr)
    }
}

/// Performs one device or ROM access (`data`: `Some(v)` for a store of `width` bytes, `None` for a load) at `gpa`,
/// updates `Mmio::completed`, and returns the read value (0 for a store). Halts on refusal or bad reply.
pub(super) fn transfer(s: &mut State, gpa: u64, width: u64, data: Option<u64>) -> u64 {
    // M2 Part 2: a store to ROM (the firmware image, the legacy ROM range) is dropped here, with no host exit (x86's ROM); a
    // load reads it.
    let image = rom(gpa).then(|| match data {
        Some(_) => 0,
        None => {
            let mut v = [0u8; 8];
            if !roms().copy_out(gpa, &mut v[..(width as usize).min(8)]) {
                halt(s, stop::BAD_REPLY)
            }
            u64::from_le_bytes(v)
        }
    });
    let value = match image.or_else(|| local(s, gpa, width, data)) {
        Some(v) => v,
        None => unsafe {
            // Mapped device memory: the region table's `seq` before the request (compared once it is answered).
            let seq = super::mapped_seq();
            let done = read_record(exchange()).completed;
            let request = Mmio {
                gpa,
                width,
                write: u64::from(data.is_some()),
                value: data.unwrap_or(0),
                completed: done,
                ..Mmio::default()
            };
            write_record(exchange(), &request);
            let prev = cache::barrier_leave_host(s);
            (s.request, s.reply) = (REQUEST_DEVICE, NONE);
            write_record(record(), s);
            // Every earlier access of this vCPU is complete before the device sees this one (x86 UC ordering).
            let p = crate::perf::enter(crate::perf::HOST);
            asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
            crate::perf::leave(p);
            *s = load();
            s.request = NONE;
            let mut m = read_record(exchange());
            if s.reply != REPLY_DEVICE {
                halt(s, stop::BAD_REPLY)
            }
            let value = loop {
                match m.status {
                    status::DONE => break m.value,
                    status::UNASSIGNED | status::DEVICE | status::FAILED => {
                        halt(s, stop::UNSUPPORTED_MMIO)
                    }
                    status::PENDING => {}
                    _ => halt(s, stop::BAD_REPLY),
                }
                io_checkpoint(s);
                // A windowless I/O copy waits for this vCPU to drain the code pages it posted
                // here (cache.rs `drain`). Safe here as in `io_checkpoint`'s own drain after a
                // release: no guest access or block continuation is live until the access
                // finishes, and dispatch drains again before entering any block. Ordering: the
                // host posts with SeqCst before polling the stale bit; this drain's SeqCst
                // swaps either take the post or leave it for the next poll.
                take_invalidations(s);
                (s.request, s.reply) = (REQUEST_DEVICE_POLL, NONE);
                write_record(record(), s);
                let p = crate::perf::enter(crate::perf::HOST);
                asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
                crate::perf::leave(p);
                *s = load();
                s.request = NONE;
                if s.reply != REPLY_DEVICE_POLL {
                    halt(s, stop::BAD_REPLY)
                }
                m = read_record(exchange());
            };
            cache::barrier_return_host(s, prev);
            // The access (its polls included) spanned a publish of the region table (a test device's `MOVE`, a BAR
            // write): no vCPU keeps a shadow of the old table before this one runs the guest again.
            super::remapped(s, seq);
            value
        },
    };
    unsafe {
        let mut m = read_record(exchange());
        (m.status, m.completed) = (status::DONE, m.completed + 1);
        write_record(exchange(), &m);
    }
    value
}

/// Completes the access at `site` of `b` to device byte `gpa` (`None`: the access crosses a page, refused).
pub(super) fn device(mut s: State, f: &NativeFrame, b: &Block, site: &Site, gpa: Option<u64>) -> ! {
    if let Some(sc) = object::string_completion(site) {
        bank_at(&mut s, f, b, site);
        super::strings::mmio_step(s, sc)
    }
    if matches!(site.kind, object::kind::LOAD | object::kind::STORE)
        && let Some(c) = object::completion(site)
    {
        let Some(gpa) = gpa else {
            refuse(s, f, b, site, status::CROSSING)
        };
        let width = u64::from(c.width);
        let mask = if width == 8 {
            u64::MAX
        } else {
            (1 << (8 * width)) - 1
        };
        // A store's data: the site's transfer register as the translated instruction holds it (xzr: 0).
        let data = c.store.then(|| if site.data_reg[0] == 31 { 0 } else { f.x[site.data_reg[0] as usize] } & mask);
        // A deferred reply can flush the cache while parked. Retain only owned completion data and
        // the linear address, never a Site/Block reference into cache metadata across that wait.
        let linear = site_address(site, f);
        bank_at(&mut s, f, b, site);
        let value = transfer(&mut s, gpa, width, data);
        // Committed: the load's register with x86's merge, RIP past the instruction (it completed: shadows and RF end with it).
        if !c.store {
            let bits = 64 - 8 * u32::from(c.width);
            let v = if c.signed {
                (((value << bits) as i64) >> bits) as u64
            } else {
                value & mask
            };
            let old = s.cpu.gpr[c.reg as usize];
            s.cpu.gpr[c.reg as usize] = match (c.dest, c.high) {
                (1, true) => old & !0xff00 | (v & 0xff) << 8,
                (1, false) => old & !0xff | v & 0xff,
                (2, _) => old & !0xffff | v & 0xffff,
                (4, _) => v & 0xffff_ffff,
                _ => v,
            };
        }
        (s.cpu.mov_ss, s.sti_shadow, s.mid_string) = (0, 0, 0);
        // S4: the device access meets data breakpoints as any (the linear address, x86's width).
        super::watch::access(&mut s, linear, width, c.store);
        completed(&mut s);
        s.cpu.rip = s.cpu.rip.wrapping_add(u64::from(c.length));
        unsafe { dispatch(&mut s) }
    }
    if !matches!(
        site.kind,
        object::kind::LOAD
            | object::kind::STORE
            | object::kind::SWAP
            | object::kind::ATOMIC
            | object::kind::LOAD_PAIR
            | object::kind::STORE_PAIR
            | object::kind::PUSH
            | object::kind::POP
            | object::kind::PUSH_PAIR
            | object::kind::POP_PAIR
    ) {
        refuse(s, f, b, site, status::SITE)
    }
    let linear = site_address(site, f);
    let site_width = u64::from(site.width);
    let site_kind = site.kind;
    let site_write = site.intent == object::INTENT_WRITE;
    bank_at(&mut s, f, b, site);
    emulate_mmio(&mut s, linear, site_width, site_kind, site_write, gpa)
}

#[inline(always)]
fn default_refusal(site_kind: u8) -> u64 {
    match site_kind {
        object::kind::SWAP | object::kind::ATOMIC => status::ATOMIC,
        object::kind::LOAD | object::kind::STORE => status::FORM,
        _ => status::SITE,
    }
}

#[cold]
#[inline(never)]
fn fault_out(s: &mut State, exc: segments::Exception) -> ! {
    deliver(s, Event::Exception(exc));
    unsafe { dispatch(s) }
}

fn copy_code_bytes(gpa: u64, dst: &mut [u8]) -> bool {
    if ram(gpa) {
        guest_ram().copy_out(gpa, dst)
    } else if image(gpa) {
        roms().copy_out(gpa, dst)
    } else {
        false
    }
}

/// Fetches guest instruction bytes at RIP/CS:EIP, probes the per-vCPU EL1 [`MmioCache`], and on a
/// miss asks the host (`REQUEST_DECODE`) to decode them once and caches the result.
#[cold]
#[inline(never)]
fn decode_mmio(s: &mut State, bits: u32) -> Option<natemu_abi::mmio::MmioInsn> {
    use natemu_abi::mmio::{
        MmioCache, MmioDecodeReq, MmioInsn, REPLY_DECODE, REPLY_OFFSET, REQ_OFFSET, REQUEST_DECODE,
        op,
    };
    let (ip_va, max_bytes) = if bits == 64 {
        let va = s.cpu.rip;
        if !paging::canonical(va) {
            return None;
        }
        (va, 15usize)
    } else {
        let cs = s.cpu.seg[SREG_CS];
        let eip = s.cpu.rip as u32;
        if eip > cs.limit {
            return None;
        }
        let avail = (u64::from(cs.limit) - u64::from(eip) + 1).min(15) as usize;
        (u64::from((cs.base as u32).wrapping_add(eip)), avail)
    };
    let off0 = (ip_va & 4095) as usize;
    let len0 = (4096 - off0).min(max_bytes);
    let Ok((page0, _)) = super::fetch_walk(s, ip_va) else {
        return None;
    };
    let mut fetched = [0u8; 16];
    if !copy_code_bytes(page0 | (ip_va & 4095), &mut fetched[..len0]) {
        return None;
    }
    let mut n = len0;
    if n < max_bytes {
        let va1 = if bits == 32 {
            u64::from((ip_va as u32).wrapping_add(len0 as u32))
        } else {
            ip_va.wrapping_add(len0 as u64)
        };
        if (bits == 32 || paging::canonical(va1))
            && let Ok((page1, _)) = super::fetch_walk(s, va1)
        {
            let len1 = max_bytes - n;
            if copy_code_bytes(page1 | (va1 & 4095), &mut fetched[n..n + len1]) {
                n += len1;
            }
        }
    }
    // SAFETY: `MMIO_CACHE` is this vCPU's 4 KiB direct-mapped cache in its private lookup area.
    if let Some(insn) = unsafe { (&*cache::lookup_area::<MmioCache>(area::MMIO_CACHE)).lookup(bits, ip_va, &fetched[..n]) } {
        return Some(insn);
    }
    let req = MmioDecodeReq {
        bits,
        len: n as u32,
        bytes: fetched,
    };
    let prev = cache::barrier_leave_host(s);
    // SAFETY: `STAGING_VA` is this vCPU's EL1 staging page; the host reads the request and writes the reply during `hvc`.
    unsafe {
        write_record((STAGING_VA + REQ_OFFSET as u64) as *mut MmioDecodeReq, &req);
        (s.request, s.reply) = (REQUEST_DECODE, NONE);
        write_record(record(), s);
        let p = crate::perf::enter(crate::perf::HOST);
        asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
        crate::perf::leave(p);
        *s = load();
    }
    cache::barrier_return_host(s, prev);
    s.request = NONE;
    if s.reply != REPLY_DECODE {
        halt(s, stop::BAD_REPLY);
    }
    // SAFETY: host wrote `MmioInsn` at `STAGING_VA + REPLY_OFFSET` before replying with `REPLY_DECODE`.
    let insn = unsafe { read_record((STAGING_VA + REPLY_OFFSET as u64) as *const MmioInsn) };
    if insn.op == op::UNSUPPORTED || insn.len == 0 || usize::from(insn.len) > n {
        return None;
    }
    // SAFETY: private per-vCPU lookup area.
    unsafe {
        (&mut *cache::lookup_area::<MmioCache>(area::MMIO_CACHE))
            .insert(bits, ip_va, &fetched[..n], insn);
    }
    Some(insn)
}

#[inline(always)]
fn read_gpr(cpu: &Cpu, reg: u8, width: u8, high: bool) -> u64 {
    let r = usize::from(reg & 15);
    if width == 1 && high {
        (cpu.gpr[r & 3] >> 8) & 0xff
    } else {
        cpu.gpr[r] & natemu_abi::tier0::flags::mask(width)
    }
}

#[inline(always)]
fn write_gpr(cpu: &mut Cpu, reg: u8, width: u8, high: bool, val: u64) {
    let r = usize::from(reg & 15);
    if width == 1 && high {
        let dst = &mut cpu.gpr[r & 3];
        *dst = (*dst & !0xff00) | ((val & 0xff) << 8);
    } else {
        let m = natemu_abi::tier0::flags::mask(width);
        match width {
            1 | 2 => {
                let dst = &mut cpu.gpr[r];
                *dst = (*dst & !m) | (val & m);
            }
            4 => cpu.gpr[r] = val & 0xffff_ffff,
            _ => cpu.gpr[r] = val,
        }
    }
}

#[inline(always)]
fn bswap(v: u64, width: u8) -> u64 {
    match width {
        2 => u64::from((v as u16).swap_bytes()),
        4 => u64::from((v as u32).swap_bytes()),
        8 => v.swap_bytes(),
        _ => v & 0xff,
    }
}

fn mem_range(seg: u8) -> segments::OperandRange {
    match usize::from(seg) {
        SREG_FS | SREG_GS => segments::OperandRange::Based,
        SREG_SS => segments::OperandRange::Flat([12, 0, 0]),
        _ => segments::OperandRange::Flat([13, 0, 0]),
    }
}

fn compute_mem_ea(
    cpu: &Cpu,
    insn: &natemu_abi::mmio::MmioInsn,
    sp_override: Option<u64>,
) -> Result<u64, segments::Exception> {
    use natemu_abi::mmio::{NO_REG, RIP_REG, flags as mf, op};
    use natemu_abi::tier0::flags;
    let mut offset = match insn.base {
        NO_REG => 0u64,
        RIP_REG => cpu.rip.wrapping_add(u64::from(insn.len)),
        4 if sp_override.is_some() => sp_override.unwrap(),
        r => cpu.gpr[usize::from(r & 15)],
    };
    if insn.index != NO_REG {
        offset = offset.wrapping_add(
            cpu.gpr[usize::from(insn.index & 15)].wrapping_shl(u32::from(insn.scale & 3)),
        );
    }
    offset = offset.wrapping_add(insn.disp);
    if insn.op == op::BIT && !insn.has(mf::IMM_SRC) {
        let bits = u32::from(insn.mem_width) * 8;
        let bit_idx = flags::sext(read_gpr(cpu, insn.reg, insn.mem_width, false), insn.mem_width) as i64;
        let word_off = bit_idx >> bits.trailing_zeros();
        offset = offset.wrapping_add((word_off as u64).wrapping_mul(u64::from(insn.mem_width)));
    }
    if insn.has(mf::ADDR32) {
        offset &= 0xffff_ffff;
    } else if insn.has(mf::ADDR16) {
        offset &= 0xffff;
    }
    let seg = u32::from(insn.seg).min(SREG_GS as u32);
    segments::operand(cpu, seg, offset, u64::from(insn.mem_width), insn.has(mf::WRITE_MEM))
}

/// Preflights a RAM/ROM stack slot (`PUSH m`, `POP m`, `CALL m`) before touching any MMIO device.
fn preflight_stack(s: &mut State, slot_sp: u64, width: u64, write: bool) -> Result<u64, segments::Exception> {
    const SS0: segments::Exception = [12, 0, 0];
    let stack_ea = segments::operand(&s.cpu, SREG_SS as u32, slot_sp, width, write)?;
    if segments::outside(&s.cpu, stack_ea, width) {
        return Err(SS0);
    }
    if alignment_check(&s.cpu) != 0 && stack_ea & (width - 1) != 0 {
        return Err([17, 0, 0]);
    }
    let spages = segments::pages(s, stack_ea, width, write, false, SS0)?;
    let first = (4096 - (stack_ea & 4095)).min(width) as usize;
    if (!ram(spages[0]) && !rom(spages[0]))
        || (first < width as usize && !ram(spages[1]) && !rom(spages[1]))
    {
        stop_with(s, status::SYSTEM);
    }
    Ok(stack_ea)
}

fn alu_compute(alu: u8, dst: u64, src: u64, cf_in: bool, width: u8) -> (u64, u64) {
    use natemu_abi::tier0::flags;
    let m = flags::mask(width);
    let top = flags::sign(width);
    let (a, b) = (dst & m, src & m);
    match alu {
        0 | 2 => {
            let cin = u64::from(alu == 2 && cf_in);
            let full = u128::from(a) + u128::from(b) + u128::from(cin);
            let r = (full as u64) & m;
            let cf = u64::from((full >> (u32::from(width) * 8)) != 0) * flags::CF;
            let of = u64::from(((a ^ r) & (b ^ r)) & top != 0) * flags::OF;
            let af = (a ^ b ^ r) & flags::AF;
            (r, cf | of | af | flags::szp(r, width))
        }
        3 | 5 | 7 => {
            let cin = u64::from(alu == 3 && cf_in);
            let borrow = u128::from(a) < u128::from(b) + u128::from(cin);
            let r = a.wrapping_sub(b).wrapping_sub(cin) & m;
            let cf = u64::from(borrow) * flags::CF;
            let of = u64::from(((a ^ b) & (a ^ r)) & top != 0) * flags::OF;
            let af = (a ^ b ^ r) & flags::AF;
            (r, cf | of | af | flags::szp(r, width))
        }
        1 => {
            let r = a | b;
            (r, flags::szp(r, width))
        }
        4 => {
            let r = a & b;
            (r, flags::szp(r, width))
        }
        _ => {
            let r = a ^ b;
            (r, flags::szp(r, width))
        }
    }
}

fn shift_compute(sop: u8, old: u64, raw_count: u8, cf_in: bool, w: u8) -> (u64, u64, u64) {
    use natemu_abi::tier0::flags;
    let m = flags::mask(w);
    let bits = u32::from(w) * 8;
    let count = u32::from(raw_count & if w == 8 { 63 } else { 31 });
    if count == 0 {
        return (old, 0, 0);
    }
    match sop {
        0 => {
            let rc = count % bits;
            let r = if rc == 0 { old } else { ((old << rc) | (old >> (bits - rc))) & m };
            let cf = r & 1;
            let of = ((r >> (bits - 1)) & 1) ^ cf;
            let fmask = flags::CF | if count == 1 { flags::OF } else { 0 };
            (r, cf * flags::CF | of * flags::OF, fmask)
        }
        1 => {
            let rc = count % bits;
            let r = if rc == 0 { old } else { ((old >> rc) | (old << (bits - rc))) & m };
            let cf = (r >> (bits - 1)) & 1;
            let of = cf ^ ((r >> (bits - 2)) & 1);
            let fmask = flags::CF | if count == 1 { flags::OF } else { 0 };
            (r, cf * flags::CF | of * flags::OF, fmask)
        }
        2 | 3 => {
            let span = bits + 1;
            let rc = count % span;
            if rc == 0 {
                return (old, 0, 0);
            }
            let wide0 = u128::from(old) | (u128::from(u64::from(cf_in)) << bits);
            let wide = if sop == 3 {
                (wide0 >> rc) | (wide0 << (span - rc))
            } else {
                (wide0 << rc) | (wide0 >> (span - rc))
            } & ((1u128 << span) - 1);
            let r = (wide as u64) & m;
            let cf = (wide >> bits) as u64 & 1;
            let of = if sop == 3 {
                ((wide >> (bits - 1)) ^ (wide >> (bits - 2))) as u64 & 1
            } else {
                ((wide >> (bits - 1)) ^ (wide >> bits)) as u64 & 1
            };
            let fmask = flags::CF | if count == 1 { flags::OF } else { 0 };
            (r, cf * flags::CF | of * flags::OF, fmask)
        }
        4 | 6 => {
            let r = if count >= bits { 0 } else { (old << count) & m };
            let cf = if count > bits { 0 } else { (old >> (bits - count)) & 1 };
            let of = ((r >> (bits - 1)) & 1) ^ cf;
            (r, flags::szp(r, w) | cf * flags::CF | of * flags::OF, flags::ARITHMETIC)
        }
        5 => {
            let r = if count >= bits { 0 } else { old >> count };
            let cf = if count > bits { 0 } else { (old >> (count - 1)) & 1 };
            let of = (old >> (bits - 1)) & 1;
            (r, flags::szp(r, w) | cf * flags::CF | of * flags::OF, flags::ARITHMETIC)
        }
        _ => {
            let sv = flags::sext(old, w) as i64;
            let r = if count >= bits { (sv >> 63) as u64 & m } else { (sv >> count) as u64 & m };
            let cf = ((sv >> (count - 1).min(bits - 1)) as u64) & 1;
            (r, flags::szp(r, w) | cf * flags::CF, flags::ARITHMETIC)
        }
    }
}

fn shld_shrd_compute(right: bool, old: u64, src: u64, raw_count: u8, w: u8) -> (u64, u64, u64) {
    use natemu_abi::tier0::flags;
    let m = flags::mask(w);
    let bits = u32::from(w) * 8;
    let count = u32::from(raw_count & if w == 8 { 63 } else { 31 });
    if count == 0 {
        return (old, 0, 0);
    }
    let c = if count > bits { count % bits } else { count };
    let (r, cf) = if right {
        let r = if c == bits { src & m } else { ((old >> c) | (src << (bits - c))) & m };
        let cf = (old >> (c - 1)) & 1;
        (r, cf)
    } else {
        let r = if c == bits { src & m } else { ((old << c) | (src >> (bits - c))) & m };
        let cf = (old >> (bits - c)) & 1;
        (r, cf)
    };
    let of = ((old ^ r) >> (bits - 1)) & 1;
    let fmask = flags::CF | flags::PF | flags::ZF | flags::SF | flags::OF;
    (r, flags::szp(r, w) | cf * flags::CF | of * flags::OF, fmask)
}

fn exec_mul_div(s: &mut State, aux: u8, w: u8, old: u64) -> (u64, u64) {
    use natemu_abi::tier0::flags;
    let m = flags::mask(w);
    let bits = u32::from(w) * 8;
    match aux {
        0 => {
            let acc = read_gpr(&s.cpu, 0, w, false);
            let prod = u128::from(acc) * u128::from(old);
            let lo = (prod as u64) & m;
            let hi = (prod >> bits) as u64 & m;
            if w == 1 {
                write_gpr(&mut s.cpu, 0, 2, false, (prod as u64) & 0xffff);
            } else {
                write_gpr(&mut s.cpu, 0, w, false, lo);
                write_gpr(&mut s.cpu, 2, w, false, hi);
            }
            let over = u64::from(hi != 0);
            (over * (flags::CF | flags::OF), flags::CF | flags::OF)
        }
        1 => {
            let acc = flags::sext(read_gpr(&s.cpu, 0, w, false), w) as i64 as i128;
            let src = flags::sext(old, w) as i64 as i128;
            let prod = acc * src;
            let lo = (prod as u64) & m;
            let hi = ((prod as u128) >> bits) as u64 & m;
            if w == 1 {
                write_gpr(&mut s.cpu, 0, 2, false, (prod as u64) & 0xffff);
            } else {
                write_gpr(&mut s.cpu, 0, w, false, lo);
                write_gpr(&mut s.cpu, 2, w, false, hi);
            }
            let over = u64::from(prod != flags::sext(lo, w) as i64 as i128);
            (over * (flags::CF | flags::OF), flags::CF | flags::OF)
        }
        2 => {
            if old == 0 {
                fault_out(s, [0, 0, 0]);
            }
            match w {
                1 => {
                    let num = read_gpr(&s.cpu, 0, 2, false);
                    let (q, r) = (num / old, num % old);
                    if q > 0xff {
                        fault_out(s, [0, 0, 0]);
                    }
                    write_gpr(&mut s.cpu, 0, 2, false, (r << 8) | q);
                }
                2 => {
                    let num = (read_gpr(&s.cpu, 2, 2, false) << 16) | read_gpr(&s.cpu, 0, 2, false);
                    let (q, r) = (num / old, num % old);
                    if q > 0xffff {
                        fault_out(s, [0, 0, 0]);
                    }
                    write_gpr(&mut s.cpu, 0, 2, false, q);
                    write_gpr(&mut s.cpu, 2, 2, false, r);
                }
                4 => {
                    let num = (read_gpr(&s.cpu, 2, 4, false) << 32) | read_gpr(&s.cpu, 0, 4, false);
                    let (q, r) = (num / old, num % old);
                    if q > 0xffff_ffff {
                        fault_out(s, [0, 0, 0]);
                    }
                    write_gpr(&mut s.cpu, 0, 4, false, q);
                    write_gpr(&mut s.cpu, 2, 4, false, r);
                }
                _ => {
                    let Some((q, r)) = divide(false, s.cpu.gpr[2], s.cpu.gpr[0], old) else {
                        fault_out(s, [0, 0, 0]);
                    };
                    s.cpu.gpr[0] = q;
                    s.cpu.gpr[2] = r;
                }
            }
            (0, 0)
        }
        _ => {
            if old == 0 {
                fault_out(s, [0, 0, 0]);
            }
            match w {
                1 => {
                    let num = i64::from(read_gpr(&s.cpu, 0, 2, false) as i16);
                    let den = i64::from(old as i8);
                    let Some(q) = num.checked_div(den) else {
                        fault_out(s, [0, 0, 0]);
                    };
                    if q < i64::from(i8::MIN) || q > i64::from(i8::MAX) {
                        fault_out(s, [0, 0, 0]);
                    }
                    let r = num % den;
                    write_gpr(&mut s.cpu, 0, 2, false, (u64::from(r as u8) << 8) | u64::from(q as u8));
                }
                2 => {
                    let num = i64::from(((read_gpr(&s.cpu, 2, 2, false) << 16) | read_gpr(&s.cpu, 0, 2, false)) as i32);
                    let den = i64::from(old as i16);
                    let Some(q) = num.checked_div(den) else {
                        fault_out(s, [0, 0, 0]);
                    };
                    if q < i64::from(i16::MIN) || q > i64::from(i16::MAX) {
                        fault_out(s, [0, 0, 0]);
                    }
                    let r = num % den;
                    write_gpr(&mut s.cpu, 0, 2, false, u64::from(q as u16));
                    write_gpr(&mut s.cpu, 2, 2, false, u64::from(r as u16));
                }
                4 => {
                    let num = ((read_gpr(&s.cpu, 2, 4, false) << 32) | read_gpr(&s.cpu, 0, 4, false)) as i64;
                    let den = i64::from(old as i32);
                    let Some(q) = num.checked_div(den) else {
                        fault_out(s, [0, 0, 0]);
                    };
                    if q < i64::from(i32::MIN) || q > i64::from(i32::MAX) {
                        fault_out(s, [0, 0, 0]);
                    }
                    let r = num % den;
                    write_gpr(&mut s.cpu, 0, 4, false, u64::from(q as u32));
                    write_gpr(&mut s.cpu, 2, 4, false, u64::from(r as u32));
                }
                _ => {
                    let Some((q, r)) = divide(true, s.cpu.gpr[2], s.cpu.gpr[0], old) else {
                        fault_out(s, [0, 0, 0]);
                    };
                    s.cpu.gpr[0] = q;
                    s.cpu.gpr[2] = r;
                }
            }
            (0, 0)
        }
    }
}

fn exec_sse_mov(s: &mut State, insn: &natemu_abi::mmio::MmioInsn, gpa: u64, refuse_why: u64) {
    use natemu_abi::mmio::{NO_REG, flags as mf};
    let w = insn.mem_width;
    if insn.reg >= 16 || (insn.reg2 != NO_REG && insn.reg2 >= 16) || insn.aux > 2 {
        stop_with(s, refuse_why);
    }
    if insn.aux != 0 && w != 8 {
        stop_with(s, refuse_why);
    }
    let r = usize::from(insn.reg);
    let vex = insn.has(mf::VEX);
    if insn.has(mf::MEM_DST) {
        match insn.aux {
            0 => match w {
                4 => {
                    transfer(s, gpa, 4, Some(s.cpu.xmm[r][0] & 0xffff_ffff));
                }
                8 => {
                    transfer(s, gpa, 8, Some(s.cpu.xmm[r][0]));
                }
                16 => {
                    let [q0, q1] = s.cpu.xmm[r];
                    transfer(s, gpa, 8, Some(q0));
                    transfer(s, gpa + 8, 8, Some(q1));
                }
                32 => {
                    let [q0, q1] = s.cpu.xmm[r];
                    let q2 = super::xsave::ymm_hi(2 * r);
                    let q3 = super::xsave::ymm_hi(2 * r + 1);
                    transfer(s, gpa, 8, Some(q0));
                    transfer(s, gpa + 8, 8, Some(q1));
                    transfer(s, gpa + 16, 8, Some(q2));
                    transfer(s, gpa + 24, 8, Some(q3));
                }
                _ => stop_with(s, refuse_why),
            },
            1 => {
                transfer(s, gpa, 8, Some(s.cpu.xmm[r][0]));
            }
            _ => {
                transfer(s, gpa, 8, Some(s.cpu.xmm[r][1]));
            }
        }
    } else {
        match insn.aux {
            0 => {
                match w {
                    4 => {
                        let v = transfer(s, gpa, 4, None) & 0xffff_ffff;
                        s.cpu.xmm[r] = [v, 0];
                    }
                    8 => {
                        let v = transfer(s, gpa, 8, None);
                        s.cpu.xmm[r] = [v, 0];
                    }
                    16 => {
                        let q0 = transfer(s, gpa, 8, None);
                        let q1 = transfer(s, gpa + 8, 8, None);
                        s.cpu.xmm[r] = [q0, q1];
                    }
                    32 => {
                        let q0 = transfer(s, gpa, 8, None);
                        let q1 = transfer(s, gpa + 8, 8, None);
                        let q2 = transfer(s, gpa + 16, 8, None);
                        let q3 = transfer(s, gpa + 24, 8, None);
                        s.cpu.xmm[r] = [q0, q1];
                        super::xsave::set_ymm_hi(2 * r, q2);
                        super::xsave::set_ymm_hi(2 * r + 1, q3);
                    }
                    _ => stop_with(s, refuse_why),
                }
                if w != 32 && vex {
                    super::xsave::set_ymm_hi(2 * r, 0);
                    super::xsave::set_ymm_hi(2 * r + 1, 0);
                }
            }
            1 => {
                let v = transfer(s, gpa, 8, None);
                let src_r = if insn.reg2 != NO_REG { usize::from(insn.reg2) } else { r };
                s.cpu.xmm[r] = [v, s.cpu.xmm[src_r][1]];
                if vex {
                    super::xsave::set_ymm_hi(2 * r, 0);
                    super::xsave::set_ymm_hi(2 * r + 1, 0);
                }
            }
            _ => {
                let v = transfer(s, gpa, 8, None);
                let src_r = if insn.reg2 != NO_REG { usize::from(insn.reg2) } else { r };
                s.cpu.xmm[r] = [s.cpu.xmm[src_r][0], v];
                if vex {
                    super::xsave::set_ymm_hi(2 * r, 0);
                    super::xsave::set_ymm_hi(2 * r + 1, 0);
                }
            }
        }
    }
}

fn emulate_stack_mmio(
    s: &mut State,
    insn: &natemu_abi::mmio::MmioInsn,
    linear: u64,
    site_width: u64,
    site_write: bool,
    gpa: Option<u64>,
    refuse_why: u64,
) -> ! {
    use natemu_abi::mmio::{NO_REG, flags as mf, op};
    use natemu_abi::tier0::flags;
    let is_push = match insn.op {
        op::PUSH => true,
        op::POP => false,
        _ => stop_with(s, refuse_why),
    };
    let stack_w = if insn.mem_width != 0 { insn.mem_width } else { insn.reg_width };
    if !matches!(stack_w, 2 | 4 | 8) {
        stop_with(s, refuse_why);
    }
    if !insn.has(mf::IMM_SRC) && insn.reg >= 16 {
        stop_with(s, refuse_why);
    }
    let width = u64::from(stack_w);
    let old_sp = segments::wrap(&s.cpu, s.cpu.gpr[4]);
    let slot_sp = if is_push {
        segments::wrap(&s.cpu, old_sp.wrapping_sub(width))
    } else {
        old_sp
    };
    let ea = match segments::operand(&s.cpu, SREG_SS as u32, slot_sp, width, is_push) {
        Ok(a) => a,
        Err(e) => fault_out(s, e),
    };
    if ea != linear || width != site_width || is_push != site_write {
        stop_with(s, refuse_why);
    }
    let Some(gpa) = gpa else {
        stop_with(s, status::CROSSING);
    };
    if is_push {
        let val = if insn.has(mf::IMM_SRC) {
            insn.imm
        } else {
            read_gpr(&s.cpu, insn.reg, stack_w, false)
        } & flags::mask(stack_w);
        transfer(s, gpa, width, Some(val));
        s.cpu.gpr[4] = slot_sp;
    } else {
        let val = transfer(s, gpa, width, None) & flags::mask(stack_w);
        s.cpu.gpr[4] = segments::wrap(&s.cpu, old_sp.wrapping_add(width));
        if insn.reg != NO_REG {
            write_gpr(&mut s.cpu, insn.reg, stack_w, false, val);
        }
    }
    (s.cpu.mov_ss, s.sti_shadow, s.mid_string) = (0, 0, 0);
    super::watch::access(s, ea, width, is_push);
    completed(s);
    s.cpu.rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(insn.len)));
    unsafe { dispatch(s) }
}

/// Unified 32/64-bit EL1 MMIO executor backed by host `iced-x86` decode and the per-vCPU `MmioCache`.
#[cold]
#[inline(never)]
fn emulate_mmio(
    s: &mut State,
    linear: u64,
    site_width: u64,
    site_kind: u8,
    site_write: bool,
    gpa: Option<u64>,
) -> ! {
    use natemu_abi::mmio::{flags as mf, op};
    use natemu_abi::tier0::flags;
    let refuse_why = default_refusal(site_kind);
    let bits = match s.cpu.code_mode() {
        Some(CodeMode::Bits64) => 64u32,
        Some(CodeMode::Compat32) => 32u32,
        _ => stop_with(s, refuse_why),
    };
    let Some(insn) = decode_mmio(s, bits) else {
        stop_with(s, refuse_why);
    };
    if !insn.has(mf::HAS_MEM) {
        emulate_stack_mmio(s, &insn, linear, site_width, site_write, gpa, refuse_why);
    }
    let w = insn.mem_width;
    let width_ok = if insn.op == op::SSE_MOV {
        matches!(w, 4 | 8 | 16 | 32)
    } else {
        matches!(w, 1 | 2 | 4 | 8)
    };
    if !width_ok {
        stop_with(s, refuse_why);
    }
    let width = u64::from(w);
    let is_write = insn.has(mf::WRITE_MEM);
    if !is_write && site_write {
        stop_with(s, refuse_why);
    }
    // SDM Vol.2 POP m: when RSP/ESP is the base register of the destination memory operand,
    // the effective address uses the post-incremented stack pointer.
    let pop_sp_override = (insn.op == op::POP)
        .then(|| segments::wrap(&s.cpu, s.cpu.gpr[4].wrapping_add(width)));
    let ea = match compute_mem_ea(&s.cpu, &insn, pop_sp_override) {
        Ok(a) => a,
        Err(e) => fault_out(s, e),
    };
    let range = mem_range(insn.seg);
    if range.outside(&s.cpu, ea, width) {
        fault_out(s, range.fault());
    }
    if insn.has(mf::ALIGNED) && ea & (width - 1) != 0 {
        fault_out(s, [13, 0, 0]);
    }
    let off = if bits == 32 {
        u64::from((linear as u32).wrapping_sub(ea as u32))
    } else {
        linear.wrapping_sub(ea)
    };
    if off >= width {
        stop_with(s, refuse_why);
    }
    let gpa = if ea == linear && width == site_width && is_write == site_write {
        match gpa {
            Some(g) => g,
            None => stop_with(s, status::CROSSING),
        }
    } else {
        let ac_align = width.min(8);
        if alignment_check(&s.cpu) != 0 && ea & (ac_align - 1) != 0 {
            fault_out(s, [17, 0, 0]);
        }
        let pages = match segments::pages(s, ea, width, is_write, false, range) {
            Ok(p) => p,
            Err(e) => fault_out(s, e),
        };
        if (ea & 4095) + width > 4096 {
            stop_with(s, status::CROSSING);
        }
        if ram(pages[0]) {
            unsafe { dispatch(s) }
        }
        pages[0]
    };
    if !super::lapic::claims(gpa) && !rom(gpa) && mapped(gpa).is_some() {
        super::reset_shadows(s);
        unsafe { dispatch(s) }
    }

    let m = flags::mask(w);
    let high = insn.has(mf::HIGH_REG);
    let cf_in = s.cpu.rflags & flags::CF != 0;
    let mut fval: u64 = 0;
    let mut fmask: u64 = 0;
    let mut next_rip_override: Option<u64> = None;

    match insn.op {
        op::MOV => {
            if insn.aux > 1 {
                stop_with(s, refuse_why);
            }
            if insn.has(mf::MEM_DST) {
                let raw = if insn.has(mf::IMM_SRC) {
                    insn.imm & m
                } else {
                    if insn.reg >= 16 {
                        stop_with(s, refuse_why);
                    }
                    read_gpr(&s.cpu, insn.reg, w, high)
                };
                let v = if insn.aux == 1 { bswap(raw, w) } else { raw };
                transfer(s, gpa, width, Some(v));
            } else {
                if insn.reg >= 16 {
                    stop_with(s, refuse_why);
                }
                let raw = transfer(s, gpa, width, None) & m;
                let v = if insn.aux == 1 { bswap(raw, w) } else { raw };
                let extended = if insn.has(mf::SIGNED) { flags::sext(v, w) } else { v };
                let dst_w = if insn.reg_width != 0 { insn.reg_width } else { w };
                write_gpr(&mut s.cpu, insn.reg, dst_w, high, extended);
            }
        }
        op::ALU => {
            if insn.aux > 7 || (!insn.has(mf::IMM_SRC) && insn.reg >= 16) {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let rhs = if insn.has(mf::IMM_SRC) {
                insn.imm & m
            } else {
                read_gpr(&s.cpu, insn.reg, w, high)
            };
            let mem_dst = insn.has(mf::MEM_DST);
            let (dst, src) = if mem_dst { (old, rhs) } else { (rhs, old) };
            let (res, f) = alu_compute(insn.aux, dst, src, cf_in, w);
            (fval, fmask) = (f, flags::ARITHMETIC);
            if insn.aux != 7 {
                if mem_dst {
                    transfer(s, gpa, width, Some(res));
                } else {
                    write_gpr(&mut s.cpu, insn.reg, w, high, res);
                }
            }
        }
        op::TEST => {
            if !insn.has(mf::IMM_SRC) && insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let rhs = if insn.has(mf::IMM_SRC) {
                insn.imm & m
            } else {
                read_gpr(&s.cpu, insn.reg, w, high)
            };
            let (_, f) = alu_compute(4, old, rhs, false, w);
            (fval, fmask) = (f, flags::ARITHMETIC);
        }
        op::NOT => {
            let old = transfer(s, gpa, width, None) & m;
            transfer(s, gpa, width, Some((!old) & m));
        }
        op::NEG => {
            let old = transfer(s, gpa, width, None) & m;
            let (res, f) = alu_compute(5, 0, old, false, w);
            transfer(s, gpa, width, Some(res));
            (fval, fmask) = (f, flags::ARITHMETIC);
        }
        op::INC_DEC => {
            if insn.aux > 1 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let (res, f) = alu_compute(if insn.aux != 0 { 5 } else { 0 }, old, 1, false, w);
            transfer(s, gpa, width, Some(res));
            (fval, fmask) = (f, flags::ARITHMETIC & !flags::CF);
        }
        op::SHIFT => {
            if insn.aux > 7 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let raw_count = if insn.has(mf::IMM_SRC) {
                insn.imm as u8
            } else {
                s.cpu.gpr[1] as u8
            };
            let (res, f, fm) = shift_compute(insn.aux, old, raw_count, cf_in, w);
            transfer(s, gpa, width, Some(res));
            (fval, fmask) = (f, fm);
        }
        op::SHLD_SHRD => {
            if insn.aux > 1 || !matches!(w, 2 | 4 | 8) || insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let src = read_gpr(&s.cpu, insn.reg, w, false);
            let raw_count = if insn.has(mf::IMM_SRC) {
                insn.imm as u8
            } else {
                s.cpu.gpr[1] as u8
            };
            let (res, f, fm) = shld_shrd_compute(insn.aux != 0, old, src, raw_count, w);
            transfer(s, gpa, width, Some(res));
            (fval, fmask) = (f, fm);
        }
        op::BIT => {
            if insn.aux > 3 || !matches!(w, 2 | 4 | 8) || (!insn.has(mf::IMM_SRC) && insn.reg >= 16) {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let bits_w = u32::from(w) * 8;
            let bit = if insn.has(mf::IMM_SRC) {
                insn.imm as u32
            } else {
                read_gpr(&s.cpu, insn.reg, w, false) as u32
            } & (bits_w - 1);
            let bit_mask = 1u64 << bit;
            let cf = u64::from(old & bit_mask != 0);
            (fval, fmask) = (cf * flags::CF, flags::CF);
            if insn.aux != 0 {
                let res = match insn.aux {
                    1 => old | bit_mask,
                    2 => old & !bit_mask,
                    _ => old ^ bit_mask,
                };
                transfer(s, gpa, width, Some(res));
            }
        }
        op::XCHG => {
            if insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let rv = read_gpr(&s.cpu, insn.reg, w, high);
            transfer(s, gpa, width, Some(rv));
            write_gpr(&mut s.cpu, insn.reg, w, high, old);
        }
        op::XADD => {
            if insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let rv = read_gpr(&s.cpu, insn.reg, w, high);
            let (sum, f) = alu_compute(0, old, rv, false, w);
            transfer(s, gpa, width, Some(sum));
            write_gpr(&mut s.cpu, insn.reg, w, high, old);
            (fval, fmask) = (f, flags::ARITHMETIC);
        }
        op::CMPXCHG => {
            if insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let acc = read_gpr(&s.cpu, 0, w, false);
            let (_, f) = alu_compute(7, acc, old, false, w);
            if acc == old {
                let rv = read_gpr(&s.cpu, insn.reg, w, high);
                transfer(s, gpa, width, Some(rv));
            } else {
                transfer(s, gpa, width, Some(old));
                write_gpr(&mut s.cpu, 0, w, false, old);
            }
            (fval, fmask) = (f, flags::ARITHMETIC);
        }
        op::CMOV => {
            if insn.aux > 15 || !matches!(w, 2 | 4 | 8) || insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            if flags::condition(insn.aux, s.cpu.rflags) {
                write_gpr(&mut s.cpu, insn.reg, w, false, old);
            } else if w == 4 {
                s.cpu.gpr[usize::from(insn.reg)] &= 0xffff_ffff;
            }
        }
        op::SETCC => {
            if insn.aux > 15 || w != 1 {
                stop_with(s, refuse_why);
            }
            let v = u64::from(flags::condition(insn.aux, s.cpu.rflags));
            transfer(s, gpa, 1, Some(v));
        }
        op::BITSCAN => {
            if insn.aux > 3 || !matches!(w, 2 | 4 | 8) || insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let bits_w = u32::from(w) * 8;
            match insn.aux {
                0 | 1 => {
                    if old == 0 {
                        (fval, fmask) = (flags::ZF, flags::ZF);
                    } else {
                        let idx = if insn.aux == 1 {
                            63 - old.leading_zeros()
                        } else {
                            old.trailing_zeros()
                        };
                        write_gpr(&mut s.cpu, insn.reg, w, false, u64::from(idx));
                        (fval, fmask) = (0, flags::ZF);
                    }
                }
                2 => {
                    let cnt = if old == 0 { bits_w } else { old.trailing_zeros() };
                    write_gpr(&mut s.cpu, insn.reg, w, false, u64::from(cnt));
                    fval = u64::from(old == 0) * flags::CF | u64::from(cnt == 0) * flags::ZF;
                    fmask = flags::CF | flags::ZF;
                }
                _ => {
                    let cnt = if old == 0 {
                        bits_w
                    } else {
                        old.leading_zeros() - (64 - bits_w)
                    };
                    write_gpr(&mut s.cpu, insn.reg, w, false, u64::from(cnt));
                    fval = u64::from(old == 0) * flags::CF | u64::from(cnt == 0) * flags::ZF;
                    fmask = flags::CF | flags::ZF;
                }
            }
        }
        op::IMUL => {
            if !matches!(w, 2 | 4 | 8) || insn.reg >= 16 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            let a = flags::sext(old, w) as i64 as i128;
            let b = if insn.has(mf::IMM_SRC) {
                flags::sext(insn.imm, w) as i64 as i128
            } else {
                flags::sext(read_gpr(&s.cpu, insn.reg, w, false), w) as i64 as i128
            };
            let prod = a * b;
            let res = (prod as u64) & m;
            let over = u64::from(prod != flags::sext(res, w) as i64 as i128);
            write_gpr(&mut s.cpu, insn.reg, w, false, res);
            (fval, fmask) = (over * (flags::CF | flags::OF), flags::CF | flags::OF);
        }
        op::MUL_DIV => {
            if insn.aux > 3 {
                stop_with(s, refuse_why);
            }
            let old = transfer(s, gpa, width, None) & m;
            (fval, fmask) = exec_mul_div(s, insn.aux, w, old);
        }
        op::PUSH => {
            if !matches!(w, 2 | 4 | 8) {
                stop_with(s, refuse_why);
            }
            let new_sp = segments::wrap(&s.cpu, s.cpu.gpr[4].wrapping_sub(width));
            let stack_ea = match preflight_stack(s, new_sp, width, true) {
                Ok(a) => a,
                Err(e) => fault_out(s, e),
            };
            let val = transfer(s, gpa, width, None) & m;
            let mut buf = val.to_le_bytes();
            if let Err(e) = segments::linear(s, stack_ea, &mut buf[..usize::from(w)], true, false, [12, 0, 0]) {
                fault_out(s, e);
            }
            s.cpu.gpr[4] = new_sp;
        }
        op::POP => {
            if !matches!(w, 2 | 4 | 8) {
                stop_with(s, refuse_why);
            }
            let old_sp = segments::wrap(&s.cpu, s.cpu.gpr[4]);
            let new_sp = segments::wrap(&s.cpu, old_sp.wrapping_add(width));
            let stack_ea = match preflight_stack(s, old_sp, width, false) {
                Ok(a) => a,
                Err(e) => fault_out(s, e),
            };
            let mut buf = [0u8; 8];
            if let Err(e) = segments::linear(s, stack_ea, &mut buf[..usize::from(w)], false, false, [12, 0, 0]) {
                fault_out(s, e);
            }
            let val = u64::from_le_bytes(buf) & m;
            transfer(s, gpa, width, Some(val));
            s.cpu.gpr[4] = new_sp;
        }
        op::CALL_JMP => {
            if insn.aux > 1 || !matches!(w, 2 | 4 | 8) {
                stop_with(s, refuse_why);
            }
            let is_call = insn.aux == 1;
            let (new_sp, stack_ea) = if is_call {
                let nsp = segments::wrap(&s.cpu, s.cpu.gpr[4].wrapping_sub(width));
                let sea = match preflight_stack(s, nsp, width, true) {
                    Ok(a) => a,
                    Err(e) => fault_out(s, e),
                };
                (nsp, sea)
            } else {
                (0, 0)
            };
            let target = transfer(s, gpa, width, None) & m;
            if bits == 64 {
                if !paging::canonical(target) {
                    fault_out(s, [13, 0, 0]);
                }
            } else if target > u64::from(s.cpu.seg[SREG_CS].limit) {
                fault_out(s, [13, 0, 0]);
            }
            if is_call {
                let ret_rip = segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(insn.len)));
                let mut buf = ret_rip.to_le_bytes();
                if let Err(e) = segments::linear(s, stack_ea, &mut buf[..usize::from(w)], true, false, [12, 0, 0]) {
                    fault_out(s, e);
                }
                s.cpu.gpr[4] = new_sp;
            }
            next_rip_override = Some(target);
        }
        op::SSE_MOV => {
            exec_sse_mov(s, &insn, gpa, refuse_why);
        }
        _ => stop_with(s, refuse_why),
    }

    if fmask != 0 {
        s.cpu.rflags = (s.cpu.rflags & !fmask) | (fval & fmask);
    }
    (s.cpu.mov_ss, s.sti_shadow, s.mid_string) = (0, 0, 0);
    super::watch::access(s, ea, width, is_write);
    completed(s);
    s.cpu.rip = match next_rip_override {
        Some(target) => target,
        None => segments::wrap(&s.cpu, s.cpu.rip.wrapping_add(u64::from(insn.len))),
    };
    unsafe { dispatch(s) }
}
