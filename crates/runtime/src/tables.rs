//! This owner's native translation tables: guest shadows through
//! `natemu_abi::shadow::Space`, with maintenance on this CPU. Two shadow spaces, one per x86 privilege class
//! (supervisor: CPL 0-2; user: CPL 3), each with its own roots and ASID; generated code always runs with the space of
//! the vCPU's CPL loaded ([`select`]), and every removal hits both ([`unmap_large`], [`reset`]).
//! M2 checkpoint C: user code that is not 64-bit code runs under a third pair of roots with a third ASID, which reach the
//! user space's shadows below 4 GiB and no other guest address (`shadow::COMPAT_LOWER_ROOT`).
use super::*;
use natemu_abi::shadow::{CLASS_ROOTS, Error, Fill, Maintenance, Space, Switch, asids, pool_pages};

const OUTPUT: u64 = 0x0000_ffff_ffff_f000;

/// Local (non-broadcast) maintenance of this owner's ASIDs: each owner's tables are
/// walked only by its own vCPU, and its entries are not global (they carry the ASID of
/// their space, TTBR0_EL1[63:48]), so no other vCPU's entries are hit or invalidated.
/// Shared tables would need the inner-shareable TLBI forms.
pub struct Tlb {
    /// The space's ASID and the owner's three (supervisor, user, compat), in TLBI operand position (bits 63:48).
    asid: u64,
    all: [u64; 3],
}
impl Maintenance for Tlb {
    /// Shadow-cost experiment (docs/work/shadow-fault-cost.md): no `isb`. A publish makes an empty slot (or a link
    /// to a zeroed table) valid, which needs no TLB maintenance (an invalid descriptor is never cached); the `dsb ishst`
    /// completes the store for the walker. Nothing at EL1 translates a guest address through the shadow tables (the
    /// resident reaches guest memory through its alias, whose tables no install changes), so the only instructions that
    /// use the new entry are generated code's after the `eret`, a context synchronization event (SCTLR_EL1.EOS, checked at
    /// start: docs/restructure/isb-eret.md).
    fn publish(&mut self) {
        unsafe { asm!("dsb ishst") }
    }
    /// Shadow-cost experiment: DC ZVA by the block size DCZID_EL0 gives (64 bytes on Apple silicon), unless DC ZVA is
    /// prohibited (DZP) or the block is outside 16..=2048 bytes: then the default stores. The window is Normal write-back
    /// memory, so DC ZVA zeroes it like stores; the `dsb ishst` of the publish that links the table completes both alike.
    fn zero_table(&mut self, page: *mut u64) {
        let dczid: u64;
        unsafe { asm!("mrs {0}, dczid_el0", out(reg) dczid, options(nomem, nostack)) };
        let block = 4usize << (dczid & 15);
        if dczid & 16 != 0 || !(16..=2048).contains(&block) {
            for index in 0..512 {
                unsafe { page.add(index).write_volatile(0) }
            }
            return;
        }
        let mut at = page as usize;
        let end = at + 4096;
        while at < end {
            unsafe { asm!("dc zva, {0}", in(reg) at, options(nostack, preserves_flags)) };
            at += block;
        }
    }
    fn invalidate(&mut self, va: u64) {
        // TLBI VAE1 takes VA[55:12] and the ASID. M2 checkpoint C: a user shadow below 4 GiB is also reached through the
        // compat root (the same leaf entry, `shadow::COMPAT_L1`), under its ASID.
        let page = (va >> 12) & ((1 << 44) - 1);
        unsafe { asm!("dsb ishst", "tlbi vae1, {0}", in(reg) page | self.asid) };
        if self.asid == self.all[1] && va >> 32 == 0 {
            unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.all[2]) };
        }
        unsafe { asm!("dsb ish", "isb") }
    }
    fn invalidate_many(&mut self, base: u64, pages: &[u64; 8]) {
        // One `dsb ishst` for the batch's stores, a TLBI VAE1 per page (and its compat alias, as `invalidate`), one
        // `dsb ish; isb` (fault-around plan chunk 2).
        let compat = self.asid == self.all[1] && base >> 32 == 0;
        unsafe { asm!("dsb ishst") };
        for (w, &bits) in pages.iter().enumerate() {
            let mut bits = bits;
            while bits != 0 {
                let i = (w * 64) as u64 + u64::from(bits.trailing_zeros());
                bits &= bits - 1;
                let page = ((base + 4096 * i) >> 12) & ((1 << 44) - 1);
                unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.asid) };
                if compat {
                    unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.all[2]) };
                }
            }
        }
        unsafe { asm!("dsb ish", "isb") }
    }
    fn invalidate_all(&mut self) {
        let [s, u, c] = self.all;
        unsafe {
            asm!("dsb ishst", "tlbi aside1, {0}", "tlbi aside1, {1}", "tlbi aside1, {2}", "dsb ish", "isb",
                 in(reg) s, in(reg) u, in(reg) c)
        }
    }
}

/// The owner's `user` (CPL 3) or supervisor space; the window's IPA and the ASIDs come from its TTBR0 (whichever
/// root it holds: `shadow::asids`), and the upper half is in use unless TCR_EL1.EPD1 (bit 23) disables TTBR1 walks. Every
/// owner has ASIDs of its own (never 0) and tags each space's shadows with that space's. The compat root has no space
/// of its own: its shadows are the user space's below 4 GiB. Its tables come from the first `Control::shadow_pool_pages`
/// pages of the owner's pool reservation (`shadow::POOL_OFFSET`, after the resident's text block).
pub fn space(user: bool) -> Space<Tlb> {
    let (root, tcr): (u64, u64);
    unsafe { asm!("mrs {0}, ttbr0_el1", "mrs {1}, tcr_el1", out(reg) root, out(reg) tcr) };
    let (class, all) = asids(root >> 48);
    let all = all.map(|a| a << 48);
    Space {
        window: PRIVATE as *mut u8,
        ipa: (root & OUTPUT) - CLASS_ROOTS[class][0] as u64,
        // The launch's pool size (checked at start), bounded by the reservation whatever the field holds.
        pool_pages: pool_pages(crate::cache::control().shadow_pool_pages),
        upper: tcr & 1 << 23 == 0,
        user,
        tlb: Tlb { asid: all[user as usize], all },
    }
}
/// The space of an access at `cpl`: x86 grants supervisor rights at CPL 0-2, user rights at 3.
fn user(cpl: u64) -> bool {
    cpl == 3
}

/// Loads the roots of `cpl` (TTBR0 with its ASID, and TTBR1), unless they are loaded: called before every entry
/// into generated code, so a CPL change needs no flush. M2 checkpoint C: with `compat` (code that is not 64-bit) CPL 3
/// runs under the compat root, which maps the user space's shadows below 4 GiB and no other guest address, so a native
/// address above 4 GiB always aborts and the resident makes the access at the wrapped address (`access_aborted`). All
/// lower roots map the resident's private region alike,
/// and all upper roots the guest-state page's EL0 alias (G1, `cache::Control::guest_state_va`, an upper-root entry below 256
/// that no shadow uses). TTBR1 carries no ASID (TCR_EL1.A1 = 0: TTBR0's tags both halves), so TTBR1 walks are disabled
/// (EPD1) while the roots change: no walk ever pairs one space's upper root with the other's ASID. EPD1 is set only
/// inside this function, at EL1 with generated code not running, and its clear is written before it returns, so the alias is
/// walkable whenever generated code runs. That clear has no `isb` of its own (docs/restructure/isb-eret.md): every caller
/// goes on to the `eret` into generated code, a context synchronization event (SCTLR_EL1.EOS, checked at start), and
/// nothing at EL1 in between walks TTBR1 or reads TCR_EL1 but directly: the resident lives in the lower half, IRQs masked.
#[inline]
pub fn select(cpl: u64, compat: bool) {
    let root: u64;
    unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
    // Select the ASID with its class. Indexing the three ASIDs dynamically spills all three even on a hit.
    let (loaded, [supervisor, user64, user32]) = asids(root >> 48);
    let (class, asid) = if !user(cpl) { (0, supervisor) } else if compat { (2, user32) } else { (1, user64) };
    if loaded == class {
        return;
    }
    let ipa = (root & OUTPUT) - CLASS_ROOTS[loaded][0] as u64;
    let [lower, upper] = CLASS_ROOTS[class];
    let (ttbr0, ttbr1) = ((ipa + lower as u64) | asid << 48, ipa + upper as u64);
    unsafe {
        asm!("mrs {t}, tcr_el1", "orr {d}, {t}, #0x800000", "msr tcr_el1, {d}", "isb",
             "msr ttbr1_el1, {t1}", "msr ttbr0_el1, {t0}", "isb", "msr tcr_el1, {t}",
             t = out(reg) _, d = out(reg) _, t0 = in(reg) ttbr0, t1 = in(reg) ttbr1);
    }
}

/// Shadow-cost fix (docs/work/shadow-fault-cost.md): sets `Control::ram_ipa`, the IPA of guest-physical 0 through
/// the guest-RAM alias. The guarantee is the host's: `prepare` maps the whole backing at one IPA range
/// (`hv_vm_map(base, IPA, bytes)`) and the alias's low and high RAM spans as data spans at `ram_offset + gpa`, so every
/// RAM page's IPA is that constant plus its address (host test `ram_alias_is_ipa_linear`). AT S1E1R of the first page
/// gives the constant; the first and last page of each span, probed the same way, are a sanity check: a mismatch leaves
/// `ram_ipa` 0 and [`native`] keeps using AT for every page, as it does when the host asks so (`RAM_IPA_OFF`).
pub fn init_ram_ipa() {
    use natemu_abi::execution::{GUEST_RAM_VA, HIGH_RAM_START, LOW_RAM_END};
    let c = crate::cache::control();
    c.ram_ipa = 0;
    if c.ram_ipa_mode == natemu_abi::execution::cache::RAM_IPA_OFF {
        return;
    }
    let ram = c.ram_bytes;
    let low = ram.min(LOW_RAM_END);
    if low < 4096 {
        return;
    }
    let Some(base) = at(GUEST_RAM_VA) else { return };
    let mut probes = [low - 4096; 3];
    if ram > LOW_RAM_END {
        probes[1] = HIGH_RAM_START;
        probes[2] = HIGH_RAM_START + (ram - LOW_RAM_END) - 4096;
    }
    for offset in probes {
        if at(GUEST_RAM_VA + offset) != Some(base + offset) {
            return;
        }
    }
    c.ram_ipa = base;
}
/// Whether resident address `va` lies in the guest-RAM alias's RAM spans (low RAM `[0, min(R, 3 GiB))`, high RAM
/// `[4 GiB, 4 GiB + R - 3 GiB)`): its offset from `GUEST_RAM_VA` if so. Not the firmware blocks or mapped regions between.
#[inline(always)]
fn ram_offset(va: u64, ram: u64) -> Option<u64> {
    use natemu_abi::execution::{GUEST_RAM_VA, HIGH_RAM_START, LOW_RAM_END};
    let off = va.wrapping_sub(GUEST_RAM_VA);
    (off < ram.min(LOW_RAM_END) || (off >= HIGH_RAM_START && ram > LOW_RAM_END && off - HIGH_RAM_START < ram - LOW_RAM_END))
        .then_some(off)
}
/// IPA behind resident address `va`: a guest-RAM page by arithmetic when [`init_ram_ipa`] found the spans linear, else
/// from the resident's own private mapping ([`at`]).
fn native(va: u64) -> Option<u64> {
    let c = crate::cache::control();
    if c.ram_ipa != 0 {
        if let Some(off) = ram_offset(va, c.ram_bytes) {
            let ipa = c.ram_ipa + off;
            if c.ram_ipa_mode == natemu_abi::execution::cache::RAM_IPA_CHECK {
                let checked = at(va);
                if checked != Some(ipa) {
                    crate::execution::halt_native([va, ipa, checked.unwrap_or(0)], natemu_abi::execution::stop::RAM_IPA)
                }
            }
            return Some(ipa);
        }
    }
    at(va)
}
/// IPA behind resident address `va` by AT S1E1R, from the resident's own private mapping.
fn at(va: u64) -> Option<u64> {
    let par: u64;
    unsafe { asm!("at s1e1r, {0}", "isb", "mrs {1}, par_el1", in(reg) va, out(reg) par) };
    (par & 1 == 0).then_some((par & OUTPUT) | (va & 4095))
}

/// Shadow guest linear page `va` with guest-physical page `gpa` of `ram` in the space of `cpl` (whose rights the walk
/// granted), read-only unless `writable` (the walk granted W and D is set); `global`: the walk's translation is global
/// (its leaf's G with CR4.PGE), so the shadow may outlive a CR3 load ([`switch`]).
pub fn install(
    cpl: u64,
    va: u64,
    ram: &GuestRam,
    gpa: u64,
    writable: bool,
    global: bool,
) -> Result<(), Error> {
    install_returning(cpl, va, ram, gpa, writable, global).map(|_| ())
}
/// [`install`], returning `(old_descriptor, new_descriptor)` (`old` is 0 after a slot capacity empty).
pub fn install_returning(
    cpl: u64,
    va: u64,
    ram: &GuestRam,
    gpa: u64,
    writable: bool,
    global: bool,
) -> Result<(u64, u64), Error> {
    let page = ram.range(gpa & !4095, 4096).ok_or(Error::OutsideRam)?;
    let ipa = native(page as u64).ok_or(Error::OutsideRam)?;
    let mut space = space(user(cpl));
    match space.map_returning(va & !4095, ipa, writable, global) {
        Err(Error::Capacity) if space.current_full() => {
            let slot = space.empty_current_for_capacity();
            crate::cache::writers_dropped(1 << slot);
            crate::execution::root_cache::mark_unretainable(slot);
            crate::cache::control().pcid_switch[natemu_abi::execution::cache::pcid_switch::CAPACITY] += 1;
            space.map_returning(va & !4095, ipa, writable, global).map(|(_, new)| (0, new))
        }
        other => other,
    }
}
/// PCID stage 2 (design 2.2's capacity rule): an install that found the current slot's sub-pool full empties that slot
/// alone and tries once more ([`Space::empty_current_for_capacity`]; the writable-shadow map's entries of the slot die);
/// a second failure, or a full kept half, is the caller's (every shadow reset).
fn retry_capacity(space: &mut Space<Tlb>, mut install: impl FnMut(&mut Space<Tlb>) -> Result<(), Error>) -> Result<(), Error> {
    match install(space) {
        Err(Error::Capacity) if space.current_full() => {
            let slot = space.empty_current_for_capacity();
            crate::cache::writers_dropped(1 << slot);
            crate::execution::root_cache::mark_unretainable(slot);
            crate::cache::control().pcid_switch[natemu_abi::execution::cache::pcid_switch::CAPACITY] += 1;
            install(space)
        }
        other => other,
    }
}
/// PCID stage 2: `va` may hold a global translation in a slot (an all-ones or ROM shadow, whose leaf's G is not known):
/// [`Space::mark_global`].
pub fn mark_global(va: u64) {
    space(false).mark_global(va)
}
/// [`mark_global`] in the space of `cpl` (a CPL 3 upper-half shadow is outside the supervisor space's kept half).
pub fn mark_global_in(cpl: u64, va: u64) {
    space(user(cpl)).mark_global(va)
}
/// PCID stage 3: the current slot's global filter gains `mask` ([`Space::mark_globals`]).
pub fn mark_globals(mask: u64) {
    space(false).mark_globals(mask)
}
/// The IPA of guest-physical page `gpa` of `ram` (its resident alias's, through the resident's own mapping), `None` outside it.
pub fn ipa(ram: &GuestRam, gpa: u64) -> Option<u64> {
    native(ram.range(gpa & !4095, 4096)? as u64)
}
/// Fault-around plan 3.4: installs the neighbour shadows `entries` (targets from [`ipa`]) in the leaf table offset
/// returned by [`valid_table`] for `va`'s 2 MiB region in the space of `cpl` ([`Space::fill_in`]: empty slots only, no
/// allocation, one publish).
pub fn fill_table(cpl: u64, table: usize, va: u64, entries: &mut [Fill]) -> usize {
    space(user(cpl)).fill_in(table, va, entries)
}
/// Fault-around plan 3.2: the valid slots of `range` in `va`'s 2 MiB region's leaf table in the space of `cpl`
/// ([`Space::valid_table`]), returning `(table, valid_mask)`.
pub fn valid_table(cpl: u64, va: u64, range: core::ops::Range<usize>) -> Result<Option<(usize, [u64; 8])>, Error> {
    space(user(cpl)).valid_table(va, range)
}
/// L3 (amendment): shadow guest linear page `va`, which maps an unassigned guest-physical page, read-only onto the shared
/// all-ones page (`natemu_abi::ALL_ONES_IPA`, read-only at stage 2 too; never executable: `PAGE` has PXN/UXN).
pub fn install_ones(cpl: u64, va: u64) -> Result<(), Error> {
    let mut space = space(user(cpl));
    space.mark_global(va);
    retry_capacity(&mut space, |space| space.map(va & !4095, natemu_abi::ALL_ONES_IPA, false))
}
/// Removes the shadows of the 2 MiB-aligned range holding `va` from both spaces (an INVLPG). An address no space can map
/// (the gap, or the upper half with TTBR1 walks off) has no shadow: nothing to remove.
pub fn unmap_large(va: u64) -> Result<(), Error> {
    for user in [false, true] {
        match space(user).unmap_large(va) {
            Ok(()) | Err(Error::Noncanonical) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
/// Removes the shadow of linear page `va` from both spaces (M2: a UC page shadowed for one instruction).
pub fn unmap(va: u64) -> Result<(), Error> {
    for user in [false, true] {
        match space(user).unmap(va) {
            Ok(()) | Err(Error::Noncanonical) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
/// Removes every shadow of both spaces; the current slot holds PCID `pcid`'s from now on ([`Space::reset`]).
pub fn reset(pcid: u64) {
    space(false).reset(pcid)
}
/// Removes every shadow in the kept half and current slot while preserving inactive slots
/// ([`Space::reset_current_and_kept`]); returns the current slot index.
pub fn reset_current_and_kept(pcid: u64) -> usize {
    space(false).reset_current_and_kept(pcid)
}
/// PCID stage 2: `k` shadow slots ([`Space::init_slots`], at start; everything reset).
pub fn init_slots(k: usize) {
    space(false).init_slots(k)
}
/// PCID stage 2: a CR3 load of PCID `pcid` that may keep its entries (`keep`): [`Space::switch`].
pub fn switch(pcid: u64, keep: bool) -> Switch {
    space(false).switch(pcid, keep)
}
/// PCID stage 3: slot `slot`'s saved code TLB base pointer and entry capacity ([`Space::code_save`]).
pub fn code_save(slot: usize) -> Option<(*mut u64, usize)> {
    space(false).code_save(slot)
}
/// The slot the roots hold.
pub fn current_slot() -> usize {
    space(false).current_slot()
}
/// Finds a retained slot holding `key` without mutating any slot state.
pub fn find_slot(pcid: u64) -> Option<usize> {
    space(false).find_slot(pcid)
}
/// Drops slot `slot` if it is not current ([`Space::drop_slot`]).
pub fn drop_slot(slot: usize) -> bool {
    space(false).drop_slot(slot)
}
/// Drops PCID `pcid`'s slot if it is not current; the slots dropped ([`Space::drop_pcid`]).
pub fn drop_pcid(pcid: u64) -> u64 {
    space(false).drop_pcid(pcid)
}
/// Drops every slot but the current one; the slots dropped ([`Space::drop_others`]).
pub fn drop_others() -> u64 {
    space(false).drop_others()
}
/// An INVLPG or #PF of `va`: the other slots go when one may hold a global translation in its region
/// ([`Space::drop_globals_elsewhere`]); the slots dropped.
pub fn drop_globals_elsewhere(va: u64) -> u64 {
    space(false).drop_globals_elsewhere(va)
}
/// The native leaf descriptor shadowing `va` in the space of `cpl` (0 when none).
pub fn descriptor(cpl: u64, va: u64) -> u64 {
    space(user(cpl)).descriptor(va)
}
/// PCID check mode: the current slot's leaves ([`Space::slot_leaves`]).
pub fn slot_leaves(f: impl FnMut(u64, u64)) {
    space(false).slot_leaves(f)
}
/// PCID check mode: the current slot's label ([`Space::current_label`]); its number of slots.
pub fn current_label() -> u64 {
    space(false).current_label()
}
pub fn slots() -> usize {
    space(false).slots()
}
/// Small limits (tests only, [`Space::set_limits`]).
pub fn set_limits(list: usize, subpool: usize) {
    space(false).set_limits(list, subpool)
}
