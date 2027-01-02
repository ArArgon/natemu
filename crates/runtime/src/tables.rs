//! This owner's native translation tables: guest shadows through
//! `natemu_abi::shadow::Space`, with maintenance on this CPU. Two shadow spaces, one per x86 privilege class
//! (supervisor: CPL 0-2; user: CPL 3), each with its own roots and ASID; generated code always runs with the space of
//! the vCPU's CPL loaded ([`select`]), and every removal hits both ([`unmap_invlpg`], [`reset`]).
//! M2 checkpoint C: user code that is not 64-bit code runs under a third pair of roots with a third ASID, which reach the
//! user space's shadows below 4 GiB and no other guest address (`shadow::COMPAT_LOWER_ROOT`).
use super::*;
use natemu_abi::shadow::{
    ASID_RETAIN_OFFSET, CLASS_ROOTS, COMPAT_L1, COMPAT_LOWER_ROOT, CURRENT_SLOT_OFFSET, Error,
    Fill, HIGH_BASE, LOWER_ROOT, Maintenance, OWN_SUP_MASK_OFFSET, SLOTS_MAX, Space, Switch,
    USER_LOWER_ROOT, USER_UPPER_ROOT, asids, bank_root, pool_pages, retained_base, retained_decode,
    retained_own_sup, retained_slot_asids,
};

const OUTPUT: u64 = 0x0000_ffff_ffff_f000;

#[inline(always)]
fn retain_asids_on() -> bool {
    // SAFETY: host writes `ASID_RETAIN_OFFSET` in this vCPU's private `STATE_OFFSET` page before entry.
    unsafe { ((PRIVATE as usize + ASID_RETAIN_OFFSET) as *const u64).read_volatile() != 0 }
}
#[inline(always)]
fn current_slot_word() -> usize {
    // SAFETY: `CURRENT_SLOT_OFFSET` holds this vCPU's active shadow slot (`0..SLOTS_MAX`).
    unsafe { (((PRIVATE as usize + CURRENT_SLOT_OFFSET) as *const u64).read_volatile() as usize) & (SLOTS_MAX - 1) }
}
#[inline(always)]
fn own_sup_mask() -> u64 {
    // SAFETY: `OWN_SUP_MASK_OFFSET` holds the bitmask of slots promoted to dedicated supervisor ASIDs.
    unsafe { ((PRIVATE as usize + OWN_SUP_MASK_OFFSET) as *const u64).read_volatile() }
}

/// Local (non-broadcast) maintenance of this owner's 8-bit ASIDs: per-slot ASIDs when
/// `retain_asids` is enabled (`vcpus <= 10`), else the classic 3-ASID/vCPU scheme (up to 64 vCPUs).
pub struct Tlb {
    /// Active space's ASID and the current slot's `[supervisor, user, compat]` ASIDs, in bits 63:48.
    asid: u64,
    all: [u64; 3],
    user: bool,
    retain_asids: bool,
    ipa: u64,
}
impl Maintenance for Tlb {
    fn dedicated_roots(&self) -> bool {
        self.retain_asids
    }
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
        let page = (va >> 12) & ((1 << 44) - 1);
        if self.retain_asids && !self.user && va >= HIGH_BASE && own_sup_mask() != 0 {
            // Shared `UPPER_ROOT` may be cached under both `sup_shared` and promoted `sup_own(s)`:
            // local `TLBI VAAE1` invalidates `va` across all ASIDs on this vCPU in one instruction.
            unsafe { asm!("dsb ishst", "tlbi vaae1, {0}", "dsb ish", "isb", in(reg) page) };
            return;
        }
        unsafe { asm!("dsb ishst", "tlbi vae1, {0}", in(reg) page | self.asid) };
        if self.user && va >> 32 == 0 {
            unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.all[2]) };
        }
        unsafe { asm!("dsb ish", "isb") }
    }
    fn invalidate_many(&mut self, base: u64, pages: &[u64; 8]) {
        let shared_upper = self.retain_asids && !self.user && base >= HIGH_BASE && own_sup_mask() != 0;
        let compat = self.user && base >> 32 == 0;
        unsafe { asm!("dsb ishst") };
        for (w, &bits) in pages.iter().enumerate() {
            let mut bits = bits;
            while bits != 0 {
                let i = (w * 64) as u64 + u64::from(bits.trailing_zeros());
                bits &= bits - 1;
                let page = ((base + 4096 * i) >> 12) & ((1 << 44) - 1);
                if shared_upper {
                    unsafe { asm!("tlbi vaae1, {0}", in(reg) page) };
                } else {
                    unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.asid) };
                    if compat {
                        unsafe { asm!("tlbi vae1, {0}", in(reg) page | self.all[2]) };
                    }
                }
            }
        }
        unsafe { asm!("dsb ish", "isb") }
    }
    fn invalidate_all(&mut self) {
        crate::cache::control().fast_sys.armed = 0;
        if !self.retain_asids {
            let [s, u, c] = self.all;
            unsafe {
                asm!("dsb ishst", "tlbi aside1, {0}", "tlbi aside1, {1}", "tlbi aside1, {2}", "dsb ish", "isb",
                     in(reg) s, in(reg) u, in(reg) c)
            }
            return;
        }
        let base = retained_base(self.all[0] >> 48);
        // Full reset clears `OWN_SUP_MASK`; if currently holding a promoted supervisor ASID, switch
        // `TTBR0_EL1` back to `sup_shared` so hardware matches `OWN_SUP_MASK == 0`.
        let root: u64;
        unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
        let loaded = root >> 48;
        if loaded > base && loaded <= base + SLOTS_MAX as u64 {
            let new_ttbr0 = (root & OUTPUT) | (base << 48);
            unsafe { asm!("msr ttbr0_el1, {0}", "isb", in(reg) new_ttbr0) };
            self.all[0] = base << 48;
            if !self.user {
                self.asid = base << 48;
            }
        }
        unsafe { asm!("dsb ishst", "tlbi aside1, {0}", in(reg) base << 48) };
        for s in 0..SLOTS_MAX as u64 {
            unsafe {
                asm!(
                    "tlbi aside1, {0}",
                    "tlbi aside1, {1}",
                    "tlbi aside1, {2}",
                    in(reg) (base + 1 + s) << 48,
                    in(reg) (base + 9 + s) << 48,
                    in(reg) (base + 17 + s) << 48,
                );
            }
        }
        unsafe { asm!("dsb ish", "isb") }
    }
    fn invalidate_slot(&mut self, slot: usize) {
        crate::cache::control().fast_sys.armed = 0;
        if !self.retain_asids {
            self.invalidate_all();
            return;
        }
        let base = retained_base(self.all[0] >> 48);
        let sup_own = retained_own_sup(base, slot);
        let [_, u, c] = retained_slot_asids(base, slot, false).map(|a| a << 48);
        // `empty_current` cleared bit `slot` in `OWN_SUP_MASK`; switch back to `sup_shared` if needed.
        let root: u64;
        unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
        if root >> 48 == sup_own {
            let new_ttbr0 = (root & OUTPUT) | (base << 48);
            unsafe { asm!("msr ttbr0_el1, {0}", "isb", in(reg) new_ttbr0) };
            self.all[0] = base << 48;
            if !self.user {
                self.asid = base << 48;
            }
        }
        unsafe {
            asm!(
                "dsb ishst",
                "tlbi aside1, {0}",
                "tlbi aside1, {1}",
                "tlbi aside1, {2}",
                "tlbi aside1, {3}",
                "dsb ish",
                "isb",
                in(reg) base << 48,
                in(reg) sup_own << 48,
                in(reg) u,
                in(reg) c,
            );
        }
    }
    fn invalidate_kept_and_slot(&mut self, slot: usize) {
        crate::cache::control().fast_sys.armed = 0;
        if !self.retain_asids {
            self.invalidate_all();
            return;
        }
        let base = retained_base(self.all[0] >> 48);
        let sup_own = retained_own_sup(base, slot);
        let [_, u, c] = retained_slot_asids(base, slot, false).map(|a| a << 48);
        let root: u64;
        unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
        if root >> 48 == sup_own {
            let new_ttbr0 = (root & OUTPUT) | (base << 48);
            unsafe { asm!("msr ttbr0_el1, {0}", "isb", in(reg) new_ttbr0) };
            self.all[0] = base << 48;
            if !self.user {
                self.asid = base << 48;
            }
        }
        let mut promoted = own_sup_mask() | (1u64 << slot);
        unsafe { asm!("dsb ishst", "tlbi aside1, {0}", in(reg) base << 48) };
        while promoted != 0 {
            let s = u64::from(promoted.trailing_zeros());
            promoted &= promoted - 1;
            unsafe { asm!("tlbi aside1, {0}", in(reg) (base + 1 + s) << 48) };
        }
        unsafe {
            asm!(
                "tlbi aside1, {0}",
                "tlbi aside1, {1}",
                "dsb ish",
                "isb",
                in(reg) u,
                in(reg) c,
            );
        }
    }
    fn promote_slot_sup(&mut self, slot: usize, old_lower_vas: &[u64], flush_shared_all: bool) {
        crate::cache::control().fast_sys.armed = 0;
        if !self.retain_asids {
            return;
        }
        let base = retained_base(self.all[0] >> 48);
        let sup_shared = base << 48;
        let sup_own = retained_own_sup(base, slot);
        let root: u64;
        unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
        unsafe { asm!("dsb ishst") };
        if root >> 48 == base {
            // Currently running under `sup_shared`: switch to `sup_own(slot)` before invalidating
            // `sup_shared` entries so speculation cannot re-fill `sup_shared`.
            let new_ttbr0 = (root & OUTPUT) | (sup_own << 48);
            unsafe { asm!("msr ttbr0_el1, {0}", "isb", in(reg) new_ttbr0) };
        }
        unsafe { asm!("tlbi aside1, {0}", in(reg) sup_own << 48) };
        if flush_shared_all {
            unsafe { asm!("tlbi aside1, {0}", in(reg) sup_shared) };
        } else {
            for &va in old_lower_vas {
                let page = (va >> 12) & ((1 << 44) - 1);
                unsafe { asm!("tlbi vae1, {0}", in(reg) page | sup_shared) };
            }
        }
        unsafe { asm!("dsb ish", "isb") };
        self.all[0] = sup_own << 48;
        if !self.user {
            self.asid = sup_own << 48;
        }
    }
    fn finish_switch(
        &mut self,
        old_slot: usize,
        new_slot: usize,
        retained: bool,
        old_own_sup: bool,
        new_own_sup: bool,
        sup_flush_all: bool,
        sup_vas: &[u64],
    ) {
        crate::cache::control().fast_sys.armed = 0;
        if !self.retain_asids {
            self.invalidate_all();
            return;
        }
        let base = retained_base(self.all[0] >> 48);
        let old_sup = (if old_own_sup { base + 1 + old_slot as u64 } else { base }) << 48;
        let new_asids = retained_slot_asids(base, new_slot, new_own_sup);
        let [sup_new, u_new, c_new] = new_asids.map(|a| a << 48);
        let need_tlbi = sup_flush_all || !sup_vas.is_empty() || !retained;
        if need_tlbi {
            unsafe { asm!("dsb ishst") };
        }
        let root: u64;
        unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
        let loaded = root >> 48;
        let (class, _, _) = retained_decode(loaded, old_slot, if old_own_sup { 1u64 << old_slot } else { 0 });
        if new_slot != old_slot || loaded != new_asids[class] {
            load_roots_for(self.ipa, old_slot, class, new_slot, class, new_asids[class]);
            self.all = [sup_new, u_new, c_new];
            self.asid = self.all[self.user as usize];
        }
        if need_tlbi {
            if sup_flush_all {
                unsafe { asm!("tlbi aside1, {0}", in(reg) old_sup) };
            } else {
                for &va in sup_vas {
                    let page = (va >> 12) & ((1 << 44) - 1);
                    unsafe { asm!("tlbi vae1, {0}", in(reg) page | old_sup) };
                }
            }
            if !retained {
                unsafe {
                    asm!(
                        "tlbi aside1, {0}",
                        "tlbi aside1, {1}",
                        in(reg) u_new,
                        in(reg) c_new,
                    );
                }
            }
            unsafe { asm!("dsb ish", "isb") };
        }
    }
}

/// The owner's `user` (CPL 3) or supervisor space.
pub fn space(user: bool) -> Space<Tlb> {
    let root: u64;
    unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
    let retain_asids = retain_asids_on();
    let (class, slot, all) = if retain_asids {
        retained_decode(root >> 48, current_slot_word(), own_sup_mask())
    } else {
        let (c, a) = asids(root >> 48);
        (c, 0, a)
    };
    let lower = if retain_asids {
        bank_root(slot, CLASS_ROOTS[class][0])
    } else {
        CLASS_ROOTS[class][0]
    };
    let ipa = (root & OUTPUT) - lower as u64;
    let all = all.map(|a| a << 48);
    Space {
        window: PRIVATE as *mut u8,
        ipa,
        // The launch's pool size (checked at start), bounded by the reservation whatever the field holds.
        pool_pages: pool_pages(crate::cache::control().shadow_pool_pages),
        upper: has_upper(),
        user,
        tlb: Tlb { asid: all[user as usize], all, user, retain_asids, ipa },
    }
}
/// The space of an access at `cpl`: x86 grants supervisor rights at CPL 0-2, user rights at 3.
fn user(cpl: u64) -> bool {
    cpl == 3
}

/// Returns `(ttbr0_cpl0, ttbr1_cpl0, ttbr0_cpl3, ttbr1_cpl3, tcr_epd1_off, tcr_epd1_on)` for the
/// current shadow slot when `has_upper()` is true (so `TTBR1_EL1` maps `guest_state_va`/`DL1`/`CTLB`
/// per privilege class).
pub fn fast_cpl_roots() -> Option<(u64, u64, u64, u64, u64, u64)> {
    if !has_upper() {
        return None;
    }
    let (root, tcr): (u64, u64);
    unsafe { asm!("mrs {0}, ttbr0_el1", "mrs {1}, tcr_el1", out(reg) root, out(reg) tcr) };
    let retain_asids = retain_asids_on();
    let (loaded, slot, [supervisor, user64, _]) = if retain_asids {
        retained_decode(root >> 48, current_slot_word(), own_sup_mask())
    } else {
        let (c, a) = asids(root >> 48);
        (c, 0, a)
    };
    if loaded > 1 {
        return None;
    }
    let ipa = (root & OUTPUT) - bank_root(slot, CLASS_ROOTS[loaded][0]) as u64;
    let ttbr0_cpl0 = (ipa + bank_root(slot, CLASS_ROOTS[0][0]) as u64) | (supervisor << 48);
    let ttbr1_cpl0 = ipa + bank_root(slot, CLASS_ROOTS[0][1]) as u64;
    let ttbr0_cpl3 = (ipa + bank_root(slot, CLASS_ROOTS[1][0]) as u64) | (user64 << 48);
    let ttbr1_cpl3 = ipa + bank_root(slot, CLASS_ROOTS[1][1]) as u64;
    let tcr_epd1_off = tcr & !(1u64 << 23);
    let tcr_epd1_on = tcr | (1u64 << 23);
    Some((ttbr0_cpl0, ttbr1_cpl0, ttbr0_cpl3, ttbr1_cpl3, tcr_epd1_off, tcr_epd1_on))
}

/// Loads the roots and ASID for `(new_slot, new_class)`. When TTBR1's upper root does not change
/// (e.g., supervisor-to-supervisor slot switches where `UPPER_ROOT` is shared), updating TTBR0 alone
/// switches both the lower root and the active ASID with a single `msr ttbr0_el1; isb`.
#[inline]
fn load_roots_for(
    ipa: u64,
    old_slot: usize,
    old_class: usize,
    new_slot: usize,
    new_class: usize,
    asid: u64,
) {
    let old_upper = bank_root(old_slot, CLASS_ROOTS[old_class][1]);
    let [lower, upper] = CLASS_ROOTS[new_class].map(|r| bank_root(new_slot, r));
    let (ttbr0, ttbr1) = ((ipa + lower as u64) | asid << 48, ipa + upper as u64);
    unsafe {
        if upper == old_upper {
            asm!("msr ttbr0_el1, {0}", "isb", in(reg) ttbr0);
            return;
        }
        asm!("mrs {t}, tcr_el1", "orr {d}, {t}, #0x800000", "msr tcr_el1, {d}", "isb",
             "msr ttbr1_el1, {t1}", "msr ttbr0_el1, {t0}", "isb", "msr tcr_el1, {t}",
             t = out(reg) _, d = out(reg) _, t0 = in(reg) ttbr0, t1 = in(reg) ttbr1);
        if old_slot != new_slot {
            asm!("isb");
        }
    }
}

/// Loads the roots of `cpl` (TTBR0 with its ASID, and TTBR1), unless they are loaded: called before every entry
/// into generated code, so a CPL change needs no flush.
#[inline]
pub fn select(cpl: u64, compat: bool) {
    let root: u64;
    unsafe { asm!("mrs {0}, ttbr0_el1", out(reg) root) };
    let retain_asids = retain_asids_on();
    let (loaded, slot, [supervisor, user64, user32]) = if retain_asids {
        retained_decode(root >> 48, current_slot_word(), own_sup_mask())
    } else {
        let (c, a) = asids(root >> 48);
        (c, 0, a)
    };
    let (class, asid) = if !user(cpl) { (0, supervisor) } else if compat { (2, user32) } else { (1, user64) };
    if loaded == class && (root >> 48) == asid {
        return;
    }
    if loaded == 2 || class == 2 {
        crate::cache::control().fast_sys.armed = 0;
    }
    let ipa = (root & OUTPUT) - bank_root(slot, CLASS_ROOTS[loaded][0]) as u64;
    load_roots_for(ipa, slot, loaded, slot, class, asid);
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
    large: bool,
) -> Result<(), Error> {
    install_returning(cpl, va, ram, gpa, writable, global, large).map(|_| ())
}
/// Elastic capacity recovery (PCID stage 2): when a non-kept install hits `Error::Capacity`, first
/// reclaim LRU inactive slots (freeing their tables back to the shared pool) so the active slot can
/// grow across idle slots without wiping itself. Only if no inactive slot holds pages (or the slot hit
/// a test `SUBPOOL_LIMIT`) does it empty the current slot alone (`empty_current_for_capacity`).
/// A full kept half returns `Error::Capacity` directly to the caller (full shadow reset).
fn notify_inactive_reclaimed(dropped: u64) {
    if dropped != 0 {
        crate::cache::writers_dropped(dropped);
        crate::execution::page_record::drop_slots(dropped);
        crate::execution::root_cache::drop_slots(dropped);
        crate::cache::control().pcid_switch[natemu_abi::execution::cache::pcid_switch::EVICTED] +=
            u64::from(dropped.count_ones());
    }
}
fn empty_current_slot(space: &mut Space<Tlb>) {
    let slot = space.empty_current_for_capacity();
    crate::cache::writers_dropped(1 << slot);
    crate::execution::root_cache::mark_unretainable(slot);
    crate::cache::control().pcid_switch[natemu_abi::execution::cache::pcid_switch::CAPACITY] += 1;
}

/// [`install`], returning `(old_descriptor, new_descriptor)` (`old` is 0 after a slot capacity empty).
pub fn install_returning(
    cpl: u64,
    va: u64,
    ram: &GuestRam,
    gpa: u64,
    writable: bool,
    global: bool,
    large: bool,
) -> Result<(u64, u64), Error> {
    let page = ram.range(gpa & !4095, 4096).ok_or(Error::OutsideRam)?;
    let ipa = native(page as u64).ok_or(Error::OutsideRam)?;
    let mut space = space(user(cpl));
    let va_aligned = va & !4095;
    match space.map_returning_sized(va_aligned, ipa, writable, global, large) {
        Err(Error::Capacity) if space.slots() > 1 && !space.is_kept(va_aligned) => {
            let (dropped, ready) = space.reclaim_inactive_for_capacity(3);
            notify_inactive_reclaimed(dropped);
            if ready {
                match space.map_returning_sized(va_aligned, ipa, writable, global, large) {
                    Err(Error::Capacity) if space.current_full() => {}
                    other => return other,
                }
            }
            if space.current_full() {
                empty_current_slot(&mut space);
                space
                    .map_returning_sized(va_aligned, ipa, writable, global, large)
                    .map(|(_, new)| (0, new))
            } else {
                Err(Error::Capacity)
            }
        }
        other => other,
    }
}
/// Elastic capacity retry for [`install_ones`]: reclaim LRU inactive slots first, then fall back to
/// emptying the current slot alone; a full kept half returns `Error::Capacity` to the caller.
fn retry_capacity(
    space: &mut Space<Tlb>,
    va: u64,
    mut install: impl FnMut(&mut Space<Tlb>) -> Result<(), Error>,
) -> Result<(), Error> {
    match install(space) {
        Err(Error::Capacity) if space.slots() > 1 && !space.is_kept(va) => {
            let (dropped, ready) = space.reclaim_inactive_for_capacity(3);
            notify_inactive_reclaimed(dropped);
            if ready {
                match install(space) {
                    Err(Error::Capacity) if space.current_full() => {}
                    other => return other,
                }
            }
            if space.current_full() {
                empty_current_slot(space);
                install(space)
            } else {
                Err(Error::Capacity)
            }
        }
        other => other,
    }
}
/// PCID stage 2: `va` may hold a global translation in a slot in the space of `cpl` (a CPL 3 upper-half shadow is
/// outside the supervisor space's kept half): [`Space::mark_global`].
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
    retry_capacity(&mut space, va & !4095, |space| {
        space.mark_global(va);
        space.map_sized(va & !4095, natemu_abi::ALL_ONES_IPA, false, false, true)
    })
}
/// Removes shadows for an x86 `INVLPG` from both spaces: 4 KiB-exact when the 2 MiB leaf table
/// holds only 4 KiB shadows, or the entire 2 MiB region when a large shadow was installed there.
pub fn unmap_invlpg(va: u64) -> Result<(), Error> {
    for user in [false, true] {
        match space(user).unmap_invlpg(va) {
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
    crate::cache::control().fast_sys.armed = 0;
    space(false).reset(pcid);
}
/// Removes every shadow in the kept half and current slot while preserving inactive slots
/// ([`Space::reset_current_and_kept`]); returns the current slot index.
pub fn reset_current_and_kept(pcid: u64) -> usize {
    crate::cache::control().fast_sys.armed = 0;
    space(false).reset_current_and_kept(pcid)
}
/// PCID stage 2: `k` shadow slots ([`Space::init_slots`], at start; everything reset).
pub fn init_slots(k: usize) {
    crate::cache::control().fast_sys.armed = 0;
    let mut s = space(false);
    s.init_slots(k);
    if !s.tlb.retain_asids {
        return;
    }
    // Copy slot 0's empty template roots (which carry entry 256 private region and guest-state alias)
    // into slots 1..slots, linking each slot's compat root entry 0 to its own COMPAT_L1.
    for slot in 1..s.slots() {
        for root in [LOWER_ROOT, USER_LOWER_ROOT, USER_UPPER_ROOT, COMPAT_LOWER_ROOT, COMPAT_L1] {
            unsafe {
                s.window
                    .add(root)
                    .copy_to_nonoverlapping(s.window.add(bank_root(slot, root)), 4096);
            }
        }
        let l1 = s.ipa + bank_root(slot, COMPAT_L1) as u64;
        unsafe {
            s.window
                .add(bank_root(slot, COMPAT_LOWER_ROOT))
                .cast::<u64>()
                .write_volatile(l1 | 3);
        }
    }
    s.tlb.publish();
}
/// PCID stage 2: a CR3 load of PCID `pcid` that may keep its entries (`keep`): [`Space::switch`].
pub fn switch(pcid: u64, keep: bool) -> Switch {
    crate::cache::control().fast_sys.armed = 0;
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
/// Whether TTBR1 (`UPPER_ROOT`, the kept supervisor upper half) is enabled in this profile's boot `TCR_EL1` (`EPD1 == 0`).
pub fn has_upper() -> bool {
    // Read the immutable boot TCR_EL1 recorded in `Shared::tcr` rather than live `TCR_EL1`,
    // because the EPD1 fast CPL switch leaves live `TCR_EL1.EPD1 == 1` while running CPL 3.
    unsafe { ptr::read_volatile(&raw const (*crate::shared()).tcr) & (1 << 23) == 0 }
}
/// Small limits (tests only, [`Space::set_limits`]).
pub fn set_limits(list: usize, subpool: usize) {
    space(false).set_limits(list, subpool)
}
