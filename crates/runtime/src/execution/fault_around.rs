//! Shadow fault-around (docs/restructure/fault-around-plan.md, chunk 2; its review 9.1 for the desktop): at a demand
//! shadow install of linear page `va` ([`super::translate`]), the shadows of the other pages of `va`'s aligned window of
//! W pages (`Control::fault_around`) inside the same guest leaf table, or the same 2 MiB leaf, that the guest tables
//! already justify. The rules without the machine are `natemu_abi::fault_around`'s; this file applies them:
//! - a neighbour is looked at only if its shadow slot is empty (nothing is replaced: no break-before-make, no TLBI);
//! - a 4 KiB leaf's neighbour entry is one plain load from the leaf table (no observer: the demand walk recorded the
//!   table page, and nothing is written), present, reserved-clean, A = 1, U/S at CPL 3 ([`natemu_abi::fault_around::pte`]);
//!   a 2 MiB leaf's neighbours share its one entry (one A, one D);
//! - guest RAM only (no device, mapped-region, ROM or unassigned page); its memory type per page: UC never, WT and WP
//!   read-only;
//! - not a page a peer's split lock holds (this vCPU's holding flag is set: the demand install's `split_wait`);
//! - in the kept half (the supervisor space's upper half) global pages only;
//! - writable only with D = 1 and the write granted, on WB or WC memory, by the read-side protocol (plan 3.3 item 6:
//!   `translated`, then the writable bit, then `translated` again), in the user space only; a supervisor neighbour that
//!   would be writable but for that rule is not installed (review 9.1, B2);
//! - each writable shadow installed goes into the reverse map of writable shadows (`cache::writable_installed`,
//!   docs/writable-drop.md invariant W; review 9.1, B1) before the resident returns to the guest.
//! No guest-visible bit is written: A and D read back exactly as without the fill (plan section 4).
use super::*;
use natemu_abi::fault_around::{self as fa, count};
use natemu_abi::shadow::Fill;

/// Neighbours installed per [`tables::fill_table`] (one publish each): a window of up to 64 pages is one batch.
const BATCH: usize = 64;

/// After the demand install of `va` (walk `t`) by block `b`: installs the window's justified neighbours. Nothing in a
/// step block (a UC page shadowed for one instruction) or while a data breakpoint is armed (the watchpoint paths stay
/// exactly as they were); nothing when the window is off.
pub(super) fn fill(s: &mut State, b: &Block, va: u64, t: &paging::Translation) {
    let w = cache::control().fault_around;
    if w == 0 {
        return;
    }
    if b.flags & cache::STEP != 0 || s.cpu.dr[5] & DR7_ENABLES != 0 {
        cache::control().fault_around_counts[count::DECLINED] += 1;
        return;
    }
    let c = controls(s);
    let cpl = s.cpu.cpl;
    let user = c.cpl == 3;
    // Review 9.1 B2: a supervisor 2 MiB leaf with D = 1 granting the write (the kernel's direct map) offers only neighbours the
    // rule below would skip: none is looked at.
    if t.leaf_bytes != 4096 && !user && t.writable && t.dirty && !fa::SUPERVISOR_WRITABLE {
        count(count::SUPERVISOR_READ_ONLY);
        return;
    }
    let mut adapt = fa::Adaptive(cache::control().pc_hints[1]);
    let eff_w = adapt.effective_window(w);
    if eff_w == 0 {
        adapt.record_skip();
        cache::control().pc_hints[1] = adapt.0;
        return;
    }
    cache::control().fault_around_counts[count::FILLS] += 1;
    let window = fa::window(va, eff_w);
    let (table, valid) = match tables::valid_table(cpl, va, window.clone()) {
        Ok(Some(v)) => v,
        Ok(None) | Err(shadow::Error::Noncanonical) => return,
        Err(_) => halt(s, stop::SHADOW),
    };
    let own = (va >> 12 & 511) as usize;
    let region = va & !0x1f_ffff;
    let ram = guest_ram();
    let ptes: *const u64 = if t.leaf_bytes == 4096 {
        let Some(p) = ram.range(t.table, 4096) else {
            return;
        };
        p as *const u64
    } else {
        core::ptr::null()
    };
    let (ram_ipa, ram_ipa_mode) = {
        let cc = cache::control();
        (cc.ram_ipa, cc.ram_ipa_mode)
    };
    let fast_ipa = ram_ipa != 0 && ram_ipa_mode != area::RAM_IPA_CHECK;
    let m = msrs();
    let uniform_2m = cpu::mtrrs_2m_uniform(m);
    let pge = s.cpu.cr4 & CR4_PGE != 0;
    let split_owner = cache::split_owner();
    let mut last_2m = (u64::MAX, 0u8);

    // For a 2 MiB guest leaf above 1 MiB, RAM membership and (under uniform MTRRs) memory type are constant for all 512 pages.
    let gpa_2m = t.gpa & !0x1f_ffff;
    let large_writable = t.writable && t.dirty;
    let large_uniform = t.leaf_bytes != 4096 && gpa_2m >= 0x10_0000;
    let large_kind = if large_uniform {
        if !mmio::ram(gpa_2m) {
            count_empty(&window, &valid, own, count::NOT_RAM);
            adapt.record_fill(0);
            cache::control().pc_hints[1] = adapt.0;
            return;
        }
        if uniform_2m {
            let k = cpu::memory_type(m, gpa_2m, t.pat);
            if k == cpu::memory_type::UC {
                count_empty(&window, &valid, own, count::UNCACHED);
                adapt.record_fill(0);
                cache::control().pc_hints[1] = adapt.0;
                return;
            }
            Some(k)
        } else {
            None
        }
    } else {
        None
    };

    let mut batch = [Fill::default(); BATCH];
    let mut gpas = [0u64; BATCH];
    let mut raw_ptes = [0u64; BATCH];
    let mut want_write = [false; BATCH];
    let mut any_want_write = false;
    let mut n = 0usize;
    let mut total_written = 0usize;

    let first_word = window.start / 64;
    let last_word = (window.end - 1) / 64;
    for w_idx in first_word..=last_word {
        let lo = window.start.saturating_sub(w_idx * 64);
        let hi = (window.end - w_idx * 64).min(64);
        let win_mask = (!0u64 >> (64 - (hi - lo))) << lo;
        let own_bit = if own / 64 == w_idx { 1u64 << (own % 64) } else { 0 };
        let present = valid[w_idx] & win_mask;
        let shadowed = (present & !own_bit).count_ones() as u64;
        if shadowed != 0 {
            cache::control().fault_around_counts[count::SHADOWED] += shadowed;
        }
        let mut empty = (!present) & !own_bit & win_mask;
        while empty != 0 {
            let bit = empty.trailing_zeros() as usize;
            empty &= empty - 1;
            let j = w_idx * 64 + bit;
            let (page, raw_pte) = if t.leaf_bytes == 4096 {
                // SAFETY: `ptes` points into the 4 KiB guest leaf table resolved above; `j < 512`.
                let entry = unsafe { ptes.add(j).read_volatile() };
                let page = match fa::pte(entry, &c, t.parent_rw, t.parent_user) {
                    Ok(p) => p,
                    Err(e) => {
                        count(e);
                        continue;
                    }
                };
                if page.writable && !user && !fa::SUPERVISOR_WRITABLE {
                    count(count::SUPERVISOR_READ_ONLY);
                    continue;
                }
                (page, entry)
            } else {
                // One entry for the 2 MiB leaf (its A set by the demand walk, its D the walk's): the same rights for every page.
                (
                    fa::Page { gpa: gpa_2m + 4096 * j as u64, pat: t.pat, global: t.global, writable: large_writable },
                    0,
                )
            };
            if !large_uniform && !mmio::ram(page.gpa) {
                count(count::NOT_RAM);
                continue;
            }
            let kind = match large_kind {
                Some(k) => k,
                None => {
                    let mtrr = if uniform_2m && page.gpa >= 0x10_0000 {
                        let pfn2m = page.gpa >> 21;
                        if pfn2m != last_2m.0 {
                            last_2m = (pfn2m, cpu::mtrr_type(m, page.gpa & !0x1f_ffff));
                        }
                        last_2m.1
                    } else {
                        cpu::mtrr_type(m, page.gpa)
                    };
                    let k = cpu::memory_type_with_mtrr(m, mtrr, page.pat);
                    if k == cpu::memory_type::UC {
                        count(count::UNCACHED);
                        continue;
                    }
                    k
                }
            };
            let global = page.global && pge;
            let nva = region + 4096 * j as u64;
            if !user && nva >> 47 != 0 && !global {
                count(count::KEPT);
                continue;
            }
            let target = if fast_ipa {
                (page.gpa & !4095) + ram_ipa
            } else {
                let Some(t) = tables::ipa(&ram, page.gpa) else {
                    count(count::NOT_RAM);
                    continue;
                };
                t
            };
            let want_w = if page.writable {
                if !matches!(kind, cpu::memory_type::WB | cpu::memory_type::WC) {
                    count(count::NOT_WRITABLE_TYPE);
                    false
                } else if cache::translated(page.gpa) {
                    count(count::TRANSLATED);
                    false
                } else {
                    any_want_write = true;
                    true
                }
            } else {
                false
            };
            batch[n] = Fill { index: j as u16, target, writable: false, global, written: false };
            gpas[n] = page.gpa;
            raw_ptes[n] = raw_pte;
            want_write[n] = want_w;
            n += 1;
            if n == BATCH {
                total_written += flush_batch(
                    s,
                    table,
                    region,
                    t,
                    split_owner,
                    any_want_write,
                    &mut batch[..n],
                    &mut gpas[..n],
                    &mut raw_ptes[..n],
                    &mut want_write[..n],
                );
                n = 0;
                any_want_write = false;
            }
        }
    }
    if n != 0 {
        total_written += flush_batch(
            s,
            table,
            region,
            t,
            split_owner,
            any_want_write,
            &mut batch[..n],
            &mut gpas[..n],
            &mut raw_ptes[..n],
            &mut want_write[..n],
        );
    }
    adapt.record_fill(total_written);
    cache::control().pc_hints[1] = adapt.0;
}

fn count(k: usize) {
    cache::control().fault_around_counts[k] += 1;
}

fn count_empty(window: &core::ops::Range<usize>, valid: &[u64; 8], own: usize, reason: usize) {
    let first_word = window.start / 64;
    let last_word = (window.end - 1) / 64;
    let mut n = 0u64;
    for w_idx in first_word..=last_word {
        let lo = window.start.saturating_sub(w_idx * 64);
        let hi = (window.end - w_idx * 64).min(64);
        let win_mask = (!0u64 >> (64 - (hi - lo))) << lo;
        let own_bit = if own / 64 == w_idx { 1u64 << (own % 64) } else { 0 };
        let present = valid[w_idx] & win_mask;
        n += ((!present) & !own_bit & win_mask).count_ones() as u64;
    }
    if n != 0 {
        cache::control().fault_around_counts[reason] += n;
    }
}

/// Applies split-lock check, batched writable-on-read protocol (`shadowed_writable_release` + `SeqCst` fence +
/// `translated`), installs `batch` into `table`, and records reverse-map entries and counters.
#[allow(clippy::too_many_arguments)]
fn flush_batch(
    s: &State,
    table: usize,
    region: u64,
    t: &paging::Translation,
    split_owner: u64,
    mut any_want_write: bool,
    batch: &mut [Fill],
    gpas: &mut [u64],
    raw_ptes: &mut [u64],
    want_write: &mut [bool],
) -> usize {
    let mut n = batch.len();
    if split_owner != 0 || cache::split_owner() != 0 {
        let mut kept = 0;
        any_want_write = false;
        for i in 0..n {
            if cache::split_held(gpas[i]) {
                count(count::SPLIT);
                continue;
            }
            batch[kept] = batch[i];
            gpas[kept] = gpas[i];
            raw_ptes[kept] = raw_ptes[i];
            want_write[kept] = want_write[i];
            any_want_write |= want_write[kept];
            kept += 1;
        }
        n = kept;
        if n == 0 {
            return 0;
        }
    }
    if any_want_write {
        // Plan 3.3 item 6 batched: `translated` was checked above; set every writable bit not already set,
        // complete with one `SeqCst` fence if any bit was newly set, then re-check `translated` per page
        // before installing writable. When all bits were already set, an earlier `SeqCst` already published
        // them before the `translated` check above, so neither a fence nor a second `translated` load is needed.
        let mut any_newly_set = false;
        for i in 0..n {
            if want_write[i] {
                any_newly_set |= cache::shadowed_writable_release(gpas[i]);
            }
        }
        if any_newly_set {
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            for i in 0..n {
                if want_write[i] {
                    if !cache::translated(gpas[i]) {
                        batch[i].writable = true;
                    } else {
                        count(count::TRANSLATED);
                    }
                }
            }
        } else {
            for i in 0..n {
                if want_write[i] {
                    batch[i].writable = true;
                }
            }
        }
    }
    let cpl = s.cpu.cpl;
    let user = cpl == 3;
    if tables::fill_table(cpl, table, region, &mut batch[..n]) == 0 {
        return 0;
    }
    let mut pt_page = if t.leaf_bytes == 4096 && (user || region >> 47 == 0) {
        super::root_cache::prepare_pt_page(s, t.table, region)
    } else {
        None
    };
    let mut written = 0u64;
    let mut writable = 0u64;
    let mut large = 0u64;
    for ((e, &gpa), &raw_pte) in batch[..n].iter().zip(&gpas[..n]).zip(&raw_ptes[..n]) {
        if !e.written {
            continue;
        }
        let va = region + 4096 * u64::from(e.index);
        if let Some(pt) = pt_page.as_deref_mut() {
            pt.record_entry(usize::from(e.index), raw_pte);
        }
        if e.writable {
            cache::writable_installed(user, va, gpa);
            writable += 1;
        }
        written += 1;
        if t.leaf_bytes != 4096 {
            large += 1;
        }
        crate::study::installed(user, va, e.writable, e.global);
    }
    if written != 0 {
        let counts = &mut cache::control().fault_around_counts;
        counts[count::WRITABLE] += writable;
        counts[if user { count::USER } else { count::SUPERVISOR }] += written;
        counts[count::LARGE] += large;
    }
    written as usize
}
