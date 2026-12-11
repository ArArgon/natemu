//! K1's exact SGI regression. Runs the guard from its first word with a test breakpoint at the stop PC (layout == 4),
//! or (layout == 3) arms a breakpoint at a region-3 block's live computed-exit dispatcher slot (`regions-irq`).
use super::{KICK_SGI, NativeFrame, State, cache, halt, load, resume_interrupted, stop};
use natemu_abi::execution::cache::{
    BLOCK_DEAD, BLOCK_READY, DEAD, DISPATCH, DISPATCH_BYTES, DISPATCH_SLOT_BYTES,
    GUARDED, TIER0, head_at, region,
};

pub(super) const BRK_IMM: u64 = 0x53;
const BRK_WORD: u32 = 0xd420_0000 | (BRK_IMM as u32) << 5;

pub(super) fn entry(s: &mut State, _f: &mut NativeFrame, code_id: Option<u32>) -> Option<u64> {
    let c = cache::control();
    let [owner, trigger, layout_word, word_spec] = c.guard_stop_test;
    let layout = layout_word & 0xffff_ffff;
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
        // (The guard as this vCPU executes it: the store's code, through its writable alias.)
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
    if layout == 5 {
        if c.guard_stop_break[0] != 0 {
            return None;
        }
        let code = code_ref();
        let owner_block = if code.flags & TIER0 != 0 && code.rip == owner {
            code
        } else if let Ok((gpa0, _)) = super::fetch_walk(s, owner & !4095) {
            cache::find_tier0_for_test(owner, code.context, gpa0)
                .unwrap_or_else(|| fail(s, 14, owner, code.rip))
        } else {
            fail(s, 14, owner, code.rip)
        };
        if cache::state_acquire(owner_block) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || owner_block.flags & (DEAD | TIER0) != TIER0
        {
            fail(s, 15, u64::from(TIER0), u64::from(owner_block.flags));
        }
        let code_base = u64::from(owner_block.code);
        let entry_off = u64::from(natemu_abi::execution::ENTRY_OFFSET);
        let body_off = owner_block.body_entry_at(0);
        let word_off = match word_spec {
            0 | 8 => code_base + entry_off,
            1..=6 => {
                let off = code_base + entry_off + 4 * word_spec;
                if off >= body_off {
                    fail(s, 16, body_off, off);
                }
                off
            }
            7 => body_off,
            0x10..=0x13 => {
                if owner_block.relink_stub == 0 {
                    fail(s, 17, 1, word_spec);
                }
                code_base + u64::from(owner_block.relink_stub) + 4 * (word_spec - 0x10)
            }
            0x20 => {
                let Some((p_start, p_end)) = owner_block.promote_stub_offsets() else {
                    fail(s, 18, 0, word_spec);
                };
                if p_end != p_start + 4 {
                    fail(s, 18, u64::from(p_start), u64::from(p_end));
                }
                code_base + u64::from(p_start)
            }
            _ => fail(s, 19, word_spec, 0),
        };
        let pc = cache::exec_code_va() + word_off;
        let original = cache::word(word_off);
        if word_spec == 8 && original & 0xfc00_0000 != 0x1400_0000 {
            fail(s, 20, 0x1400_0000, u64::from(original));
        }
        if head_word(word_off) {
            cache::rewrite_head(word_off, BRK_WORD);
        } else {
            cache::rewrite(word_off, BRK_WORD);
        }
        cache::control().guard_stop_break = [pc, u64::from(original), 0];
        return None;
    }
    // (Layouts 1 and 2 read the private placement order, which U1 removed with the private code rows.)
    fail(s, 1, 3, layout)
}
/// Whether code-area offset `off` is a head word (a region's head alias in the store's row).
fn head_word(off: u64) -> bool {
    natemu_abi::execution::cache::store::in_region(off) < natemu_abi::execution::cache::REGION_HEAD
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
