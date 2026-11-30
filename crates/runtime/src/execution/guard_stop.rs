//! K1's exact SGI regression. Runs the guard from its first word with a test breakpoint at the stop PC,
//! or (layout == 3) arms a breakpoint at a region-3 block's live computed-exit dispatcher slot (`regions-irq`).
use super::{KICK_SGI, NativeFrame, SRA, State, cache, halt, load, resume_interrupted, stop};
use natemu_abi::execution::cache::{
    BLOCK_DEAD, BLOCK_READY, DEAD, DISPATCH, DISPATCH_BYTES, DISPATCH_SLOT_BYTES,
    GUARDED, GUARD_LEAD, PC_HINTS, SYSTEM, ctlb_entry, head_at, head_offset, region,
};

pub(super) const BRK_IMM: u64 = 0x53;
const BRK_WORD: u32 = 0xd420_0000 | (BRK_IMM as u32) << 5;
const BODY: u64 = GUARD_LEAD as u64 / 4;
const MISS: u64 = 16;
const LIVE_R10: u64 = 0x1122_3344_5566_7788;

pub(super) fn entry(s: &mut State, f: &mut NativeFrame, code_id: Option<u32>) -> Option<u64> {
    let c = cache::control();
    let [owner, trigger, layout, word] = c.guard_stop_test;
    if layout == 0 || s.cpu.rip != trigger {
        return None;
    }
    let code_ref = || code_id.map_or_else(cache::step_block, cache::block_by_id);
    let fail = |s: &mut State, detail, expected, actual| -> ! {
        s.native = [detail, expected, actual];
        halt(s, stop::BAD_REPLY)
    };
    if layout == 4 {
        if s.cpu.rflags & super::RFLAGS_RF == 0 || c.guard_stop_break[0] != 0 {
            return None;
        }
        let (code_ctx, code_rip) = {
            let code = code_ref();
            (code.context, code.rip)
        };
        let Some((owner_block, _)) = (if let Ok((gpa0, flags0)) = super::fetch_walk(s, owner & !4095) {
            let mut walk1 = None;
            cache::lookup(owner, code_ctx, gpa0, false, &mut |snap| {
                if !cache::gens_live_snap(snap) {
                    return cache::Mapped::No;
                }
                let f1 = if snap.paddr2 == u64::MAX {
                    cache::WALK_GLOBAL
                } else {
                    let (g1, f1) = match walk1 {
                        Some(pair) => pair,
                        None => {
                            let Ok(pair) = super::fetch_walk(s, (owner & !4095).wrapping_add(4096)) else {
                                return cache::Mapped::No;
                            };
                            walk1 = Some(pair);
                            pair
                        }
                    };
                    if g1 != snap.paddr2 {
                        return cache::Mapped::No;
                    }
                    f1
                };
                cache::Mapped::Yes(super::leaves(s, [flags0, f1]))
            })
            .ok()
            .flatten()
        } else {
            None
        }) else {
            fail(s, 14, owner, code_rip);
        };
        if cache::state_acquire(owner_block) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || owner_block.flags & (DEAD | GUARDED) != GUARDED
            || !cache::guards_on()
        {
            fail(s, 15, u64::from(GUARDED), u64::from(owner_block.flags));
        }
        // (The guard as this vCPU executes it: the store's code in store mode, through its writable alias.)
        let pc = cache::block_guard_entry(owner_block);
        let offset = pc - cache::exec_code_va();
        let original = cache::word(offset);
        if head_word(offset) {
            cache::rewrite_head(offset, BRK_WORD);
        } else {
            cache::rewrite(offset, BRK_WORD);
        }
        cache::control().guard_stop_break = [pc, u64::from(original), 0];
        return None;
    }
    if layout == 3 {
        if c.irq_dispatch_sample[0] != 0 || c.guard_stop_break[0] != 0 {
            return None;
        }
        let code = code_ref();
        if code.rip != owner || code.flags & DEAD != 0 || region(u64::from(code.code)) != 3 || code.dispatch_exit == 0 {
            fail(s, 10, owner, code.rip);
        }
        let exit_at = u64::from(code.code) + u64::from(code.dispatch_exit);
        let insn = cache::word(exit_at);
        if insn & 0xfc00_0000 != 0x1400_0000 {
            fail(s, 11, u64::from(insn), exit_at);
        }
        let branch_to = exit_at.wrapping_add((((insn << 6) as i32 >> 6) as i64 * 4) as u64);
        let code = code_ref();
        let slot_off = cache::dispatcher_for(code.context);
        if slot_off < (DISPATCH + DISPATCH_SLOT_BYTES) as u64
            || slot_off >= (DISPATCH + DISPATCH_BYTES) as u64
        {
            fail(s, 12, slot_off, branch_to);
        }
        let expected_slot = head_at(u64::from(code.code), slot_off);
        if branch_to != expected_slot || region(branch_to) != 3 {
            fail(s, 13, expected_slot, branch_to);
        }
        let slot_pc = cache::exec_code_va() + branch_to;
        let original = cache::word(branch_to);
        cache::rewrite_head(branch_to, BRK_WORD);
        cache::control().guard_stop_break = [slot_pc, u64::from(original), 0];
        return None;
    }
    let count = c.blocks as usize;
    if owner == trigger && cache::id_of(code_ref()) == c.last_placed_id {
        return None;
    }
    let Some(n) = count.checked_sub(3) else {
        fail(s, 1, 3, count as u64);
    };
    let (b_id, expected) = {
        let (b, zero, after) = (cache::block(n), cache::block(n + 1), cache::block(n + 2));
        if b.rip != owner {
            fail(s, 2, owner, b.rip);
        }
        if b.flags & (DEAD | GUARDED) != GUARDED || b.code_size != 24 || !cache::guards_on() {
            fail(s, 2, u64::from(GUARDED) << 32 | 24, u64::from(b.flags) << 32 | u64::from(b.code_size));
        }
        if zero.flags & SYSTEM == 0 || zero.code != b.code + b.code_size || zero.code_size != 0 {
            fail(s, 3, u64::from(b.code + b.code_size), u64::from(zero.code));
        }
        let correct = match layout {
            1 => after.flags & SYSTEM != 0 && after.code == zero.code && after.code_size == 0,
            2 => after.flags & GUARDED == 0 && after.code == b.code + 32 && after.code_size != 0,
            _ => false,
        };
        if !correct {
            fail(s, 4, u64::from(b.code), u64::from(after.code));
        }
        let (miss, word_check) = (word >= MISS, word % MISS);
        if !(if miss { word_check <= 6 || (8..BODY).contains(&word_check) } else { word_check <= 7 || word_check == BODY }) {
            fail(s, 5, layout, word_check);
        }
        let expected = if miss { 0 } else { ctlb_entry(b.rip, b.source_gpa[0]) };
        (cache::id_of(b), expected)
    };
    let (miss, word) = (word >= MISS, word % MISS);
    let Some(slot) = cache::guard_stop_ctlb(s, b_id, miss) else {
        fail(s, 6, expected, 0);
    };
    if slot != expected {
        fail(s, 6, expected, slot);
    }
    let b = cache::block_by_id(b_id);
    if cache::state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY || b.flags & DEAD != 0 {
        fail(s, 6, expected, slot);
    }
    let pc = if word == BODY { cache::block_entry(b) } else { cache::block_guard_entry(b) + word * 4 };
    let offset = pc - cache::exec_code_va();
    let hint = cache::control().pc_hints[(offset >> 2) as usize % PC_HINTS];
    if hint == cache::id_of(b) {
        fail(s, 7, pc, u64::from(hint));
    }
    let original = cache::word(offset);
    cache::rewrite(offset, BRK_WORD);
    cache::control().guard_stop_break = [pc, u64::from(original), 0];
    // Seed a live register in the entry frame without changing `s.cpu`: if an exact SGI at a guard word skips
    // banking (`at_once`), the recorded state keeps the stale `r10` instead of `LIVE_R10`.
    f.x[SRA[10] as usize] = LIVE_R10;
    Some(cache::block_guard_entry(b))
}
/// Whether code-area offset `off` is a head word (a region's head alias): the store's layout in store mode.
fn head_word(off: u64) -> bool {
    if cache::store_regions() != 0 {
        natemu_abi::execution::cache::store::in_region(off) < natemu_abi::execution::cache::REGION_HEAD
    } else {
        head_offset(off) != off || region(off) != 0
    }
}

#[inline(never)] // Like `interrupted`, this path banks its own exception-stack state.
pub(super) unsafe fn breakpoint(frame: &NativeFrame, elr: u64, spsr: u64) -> ! {
    let [pc, _, rung] = cache::control().guard_stop_break;
    let mut s = unsafe { load() };
    if pc == 0 || pc != elr || rung > 1 {
        s.native = [8, pc, elr];
        halt(&s, stop::BAD_REPLY)
    }
    // Leave the breakpoint in place until the SGI arrives. Ring once on the first hit (`rung == 0`);
    // if EL0 resumes before the GIC delivers the SGI and hits the same BRK again (`rung == 1`),
    // resume at `elr` without ringing a second time so the SGI cannot land at a later word.
    if rung == 0 {
        cache::control().guard_stop_break[2] = 1;
        cache::kick(s.vcpu as usize);
    }
    unsafe { resume_interrupted(&s, frame, elr, spsr) }
}

pub(super) fn interrupt(s: &State, intid: u64, elr: u64) -> bool {
    let [pc, original, rung] = cache::control().guard_stop_break;
    if pc == 0 {
        return false;
    }
    if intid != KICK_SGI || pc != elr || rung != 1 {
        let mut s = *s;
        s.native = [9, pc, elr];
        halt(&s, stop::BAD_REPLY)
    }
    let off = pc - cache::exec_code_va();
    if head_word(off) {
        cache::rewrite_head(off, original as u32);
    } else {
        cache::rewrite(off, original as u32);
    }
    cache::control().guard_stop_break = [0; 3];
    true
}
