//! EL1 Tier-0 asynchronous Tier-1 promotion rings: each vCPU's request and completion rings, in its lookup area at
//! [`crate::execution::cache::TIER0_RINGS`] (EL1 at `LOOKUP_VA` + that offset, host at the vCPU's block), and the
//! VM-wide "workers asleep" word in the global area at [`crate::execution::cache::TIER0_ASLEEP`]. EL1 is the only
//! producer of requests and the only consumer of completions; host workers consume requests (under one host lock) and
//! produce self-contained completions (under the vCPU's completion lock). Head and tail are free-running counters, read
//! and written as atomics; an entry is published by the release store of its tail and read after the acquire load of it.

/// Request ring entries per vCPU (`Request` is 72 bytes).
pub const REQUESTS: usize = 2048;
/// Completion ring entries per vCPU (`Completion` is 72 bytes).
pub const COMPLETIONS: usize = 4096;

/// Completion kinds.
pub const POOLED: u32 = 0;
pub const SYNC: u32 = 1;
pub const FAILED: u32 = 2;

/// `State::request` of the resident's `TRANSLATE_HVC` exits for asynchronous Tier-1 promotion: wake the workers (the
/// "workers asleep" word was set when a request was posted), and (`debug.translation.tier0_wait`) wake them and wait until
/// the completion of [`Header::wait_seq`] is in the ring. Both are answered [`REPLY_ASYNC`].
pub const REQUEST_ASYNC_WAKE: u64 = 0x40;
pub const REQUEST_ASYNC_WAIT: u64 = 0x41;
pub const REPLY_ASYNC: u64 = 0x40;

/// [`Request::controls`]: the control bits a compile reads besides what [`Request`] carries whole.
pub mod controls {
    pub const CR0_EM: u8 = 1;
    pub const CR0_TS: u8 = 2;
    pub const CR0_MP: u8 = 4;
    pub const CR4_OSFXSR: u8 = 8;
    pub const CR4_OSXSAVE: u8 = 16;
    pub const CR4_TSD: u8 = 32;
    pub const NO_AFP: u8 = 64;
    pub const ACCURATE_FP: u8 = 128;
}

/// [`Request::flags`].
pub mod flags {
    /// The vCPU is past `STACK_TRAP_LIMIT` stack-check firings (code without `--push-run`).
    pub const STACK_TRAPS: u8 = 1;
}

/// A promotion request (EL1 to host), 72 bytes: the block at `rip` under `context`, fetched from `frames` (`frames[1]`
/// may be `u64::MAX` when no page-1 frame is known at ask time), with the trusted compile inputs, store `generation`,
/// requester `slot_epoch`, ring `seq`, and originating `tier0_id`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub rip: u64,
    pub context: u64,
    pub frames: [u64; 2],
    /// `State::generation` (the store epoch) at the ask.
    pub generation: u64,
    /// [`slot_epoch`]: the shadow slot and its page-record epoch at the ask.
    pub slot_epoch: u64,
    pub mxcsr: u32,
    pub fcw: u16,
    pub xcr0: u8,
    /// [`controls`] bits.
    pub controls: u8,
    pub cpl: u8,
    /// [`flags`] bits.
    pub flags: u8,
    pub _pad: [u8; 2],
    pub seq: u32,
    /// Resident record ID of the Tier-0 block requesting promotion.
    pub tier0_id: u32,
    /// Shared Tier-0 epoch at the ask (`store::Header::tier0_epoch`).
    pub tier0_epoch: u32,
}
const _: () = assert!(core::mem::size_of::<Request>() == 72);

impl Request {
    /// `self` with `c`'s trusted compile inputs (what `translation` reads of a 64-bit vCPU's state).
    pub fn with_inputs(mut self, c: &crate::execution::Cpu) -> Self {
        use crate::execution as x;
        let bit = |on: bool, b: u8| if on { b } else { 0 };
        self.mxcsr = c.mxcsr as u32;
        self.fcw = c.fcw as u16;
        self.xcr0 = c.xcr0 as u8;
        self.controls = bit(c.cr0 & x::CR0_EM != 0, controls::CR0_EM)
            | bit(c.cr0 & x::CR0_TS != 0, controls::CR0_TS)
            | bit(c.cr0 & x::CR0_MP != 0, controls::CR0_MP)
            | bit(c.cr4 & x::CR4_OSFXSR != 0, controls::CR4_OSFXSR)
            | bit(c.cr4 & x::CR4_OSXSAVE != 0, controls::CR4_OSXSAVE)
            | bit(c.cr4 & x::CR4_TSD != 0, controls::CR4_TSD)
            | bit(c.no_afp != 0, controls::NO_AFP)
            | bit(c.accurate_fp != 0, controls::ACCURATE_FP);
        self.cpl = c.cpl as u8;
        self.flags = bit(c.stack_traps >= x::STACK_TRAP_LIMIT, flags::STACK_TRAPS);
        self
    }

    /// The vCPU state a worker compiles under (64-bit code, at `rip`): `None` when it does not give `context` back.
    pub fn cpu(&self) -> Option<crate::execution::Cpu> {
        use crate::execution as x;
        let on = |b: u8| self.controls & b != 0;
        let pick = |b: u8, v: u64| if on(b) { v } else { 0 };
        // SAFETY: `Cpu` is plain integers.
        let mut c: x::Cpu = unsafe { core::mem::zeroed() };
        c.rip = self.rip;
        c.cpl = u64::from(self.cpl);
        c.cr0 = x::CR0_PE
            | x::CR0_PG
            | pick(controls::CR0_EM, x::CR0_EM)
            | pick(controls::CR0_TS, x::CR0_TS)
            | pick(controls::CR0_MP, x::CR0_MP);
        c.cr4 = x::CR4_PAE
            | pick(controls::CR4_OSFXSR, x::CR4_OSFXSR)
            | pick(controls::CR4_OSXSAVE, x::CR4_OSXSAVE)
            | pick(controls::CR4_TSD, x::CR4_TSD);
        c.efer = x::EFER_LME | x::EFER_LMA;
        c.xcr0 = u64::from(self.xcr0);
        c.fcw = self.fcw.into();
        c.mxcsr = self.mxcsr.into();
        c.no_afp = u64::from(on(controls::NO_AFP));
        c.accurate_fp = u64::from(on(controls::ACCURATE_FP));
        c.stack_traps = if self.flags & flags::STACK_TRAPS != 0 {
            x::STACK_TRAP_LIMIT
        } else {
            0
        };
        c.seg[x::SREG_CS].attributes = x::ATTR_L | 0x9b;
        (c.code_context() == self.context && c.code_mode() == Some(x::CodeMode::Bits64)).then_some(c)
    }
}

/// A self-contained completion (host to EL1), 72 bytes: carries each requester's own `frames`, `generation`,
/// `slot_epoch`, and `tier0_id` so the consumer never re-reads the bounded 512-slot request ring (`stale_seq == 0`
/// structurally). For [`POOLED`], `pool` holds bits 47:0 = template pool offset, bits 63:48 = `guest_bytes` ([`pooled`]).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    pub rip: u64,
    pub context: u64,
    pub frames: [u64; 2],
    pub generation: u64,
    pub slot_epoch: u64,
    pub pool: u64,
    pub tier0_id: u32,
    pub seq: u32,
    pub kind: u32,
    /// Shared Tier-0 epoch copied from [`Request::tier0_epoch`].
    pub tier0_epoch: u32,
}
const _: () = assert!(core::mem::size_of::<Completion>() == 72);

/// [`Completion::pool`] for a block of `guest_bytes` published at `position`.
pub const fn pooled(position: u64, guest_bytes: u32) -> u64 {
    position & ((1 << 48) - 1) | ((guest_bytes as u64 & 0xffff) << 48)
}

/// The rings' header: each producer/consumer counter on its own cache line.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct Header {
    /// Requests posted (EL1 writes).
    pub request_tail: u64,
    pub _p0: [u64; 7],
    /// Requests taken (host writes).
    pub request_head: u64,
    pub _p1: [u64; 7],
    /// Completions appended (host writes).
    pub completion_tail: u64,
    pub _p2: [u64; 7],
    /// Completions consumed (EL1 writes) and the `tier0_wait` target seq (EL1 writes).
    pub completion_head: u64,
    pub wait_seq: u64,
    pub _p3: [u64; 6],
    /// Host-worker counters for this vCPU (ring full drops, in-process fexc compiles attributed here, merged requests).
    pub lost: u64,
    pub fexc_compiles: u64,
    pub merged: u64,
    pub _p4: [u64; 5],
    /// EL1's detailed ring counters ([`count`]).
    pub counts: [u64; count::COUNT],
}

/// EL1's detailed ring counters in [`Header::counts`].
pub mod count {
    pub const ASKS: usize = 0;
    pub const IN_L2: usize = 1;
    pub const POSTED: usize = 2;
    pub const RING_FULL: usize = 3;
    pub const NO_FRAME: usize = 4;
    pub const WAKES: usize = 5;
    pub const WAITS: usize = 6;
    pub const POOLED: usize = 7;
    pub const SYNC: usize = 8;
    pub const FAILED: usize = 9;
    pub const INSTALLED: usize = 10;
    pub const DROP_SLOT: usize = 11;
    pub const DROP_EPOCH: usize = 12;
    pub const DROP_INPUTS: usize = 13;
    pub const DROP_L2: usize = 14;
    pub const DROP_FRAMES: usize = 15;
    pub const DROP_REFUSED: usize = 16;
    pub const DROP_STORE: usize = 17;
    pub const STALE_SEQ: usize = 18;
    pub const COUNT: usize = 19;
    pub const NAMES: [&str; COUNT] = [
        "asks",
        "in_l2",
        "posted",
        "ring_full",
        "no_frame",
        "wakes",
        "waits",
        "pooled",
        "sync",
        "failed",
        "installed",
        "drop_slot",
        "drop_epoch",
        "drop_inputs",
        "drop_l2",
        "drop_frames",
        "drop_refused",
        "drop_store",
        "stale_seq",
    ];
}

pub const HEADER_BYTES: usize = 4096;
const _: () = assert!(core::mem::size_of::<Header>() <= HEADER_BYTES);
/// Offsets in the rings' area (`cache::TIER0_RINGS`).
pub const REQUESTS_AT: usize = HEADER_BYTES;
pub const COMPLETIONS_AT: usize = REQUESTS_AT + REQUESTS * core::mem::size_of::<Request>();
pub const BYTES: usize = COMPLETIONS_AT + COMPLETIONS * core::mem::size_of::<Completion>();

/// The shadow slot and its page-record epoch as a request carries them.
pub const fn slot_epoch(slot: usize, epoch: u64) -> u64 {
    ((slot as u64) << 56) | (epoch & ((1 << 56) - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution as x;

    #[test]
    fn inputs_give_the_context_back() {
        // SAFETY: `Cpu` is plain integers.
        let mut c: x::Cpu = unsafe { core::mem::zeroed() };
        c.seg[x::SREG_CS].attributes = x::ATTR_L | 0x9b;
        c.efer = x::EFER_LME | x::EFER_LMA;
        for cpl in [0, 3] {
            for (cr0, cr4, xcr0) in [
                (0, x::CR4_OSFXSR, 0),
                (x::CR0_TS | x::CR0_MP, x::CR4_OSFXSR | x::CR4_OSXSAVE, 7),
                (x::CR0_EM, x::CR4_TSD, 3),
            ] {
                for (fcw, mxcsr, no_afp, accurate, traps) in [
                    (0x37f, x::MXCSR_RESET, 0, 0, 0),
                    (0xc7f, x::MXCSR_DAZ | (1 << 15), 1, 1, x::STACK_TRAP_LIMIT),
                    (0x27a, 0x1f00, 1, 0, 3),
                ] {
                    (c.cpl, c.cr0, c.cr4, c.xcr0) = (cpl, x::CR0_PE | x::CR0_PG | cr0, x::CR4_PAE | cr4, xcr0);
                    (c.fcw, c.mxcsr, c.no_afp, c.accurate_fp, c.stack_traps) =
                        (fcw, mxcsr, no_afp, accurate, traps);
                    let r = Request {
                        rip: 0x40_1000,
                        context: c.code_context(),
                        tier0_id: 42,
                        ..Request::default()
                    }
                    .with_inputs(&c);
                    let back = r.cpu().expect("inputs give the context back");
                    assert_eq!(back.code_context(), c.code_context());
                    let mut forged = r;
                    forged.context ^= 1 << 9;
                    assert!(forged.cpu().is_none());
                }
            }
        }
    }

    #[test]
    fn ring_structs_and_pooled_encoding() {
        assert_eq!(core::mem::size_of::<Request>(), 72);
        assert_eq!(core::mem::size_of::<Completion>(), 72);
        let p = pooled(0x1234_5678_9abc, 0x3ef);
        assert_eq!(p & ((1 << 48) - 1), 0x1234_5678_9abc);
        assert_eq!((p >> 48) & 0xffff, 0x3ef);
    }
}
