//! EL1 Tier-0 template compiler shared decoder, boundary flags, and helpers.
//! `no_std`, no allocation, no panics on any input.

pub mod decode;
pub mod flags;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    PageFault,
    Gp,
    Ss,
    Ud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Fetch,
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    pub address: u64,
    pub access: Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeOutcome {
    Stop,
    System,
    Fault(Fault),
}

/// Guest instruction-byte reader used by [`decode::decode`].
pub trait Fetch {
    fn fetch(&mut self, va: u64, buf: &mut [u8]) -> Result<(), Fault>;
}

/// The lazy flags: the last flag-setting operation, enough to compute any arithmetic flag on demand.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LazyFlags {
    pub op: u8,
    pub size: u8,
    pub cf_in: u8,
    pub _pad: [u8; 5],
    pub result: u64,
    pub src: u64,
    pub dst: u64,
}

/// Minimal flag-state container for [`flags`] round-trips and verification.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlagState {
    pub flags: LazyFlags,
    pub rflags_other: u64,
}

/// Whether `i` is a valid `LOCK`-prefixed memory read-modify-write instruction.
pub const fn lockable(i: &decode::Insn) -> bool {
    i.mem()
        && match i.op {
            0x00 | 0x01 | 0x08 | 0x09 | 0x10 | 0x11 | 0x18 | 0x19 | 0x20 | 0x21 | 0x28 | 0x29 | 0x30 | 0x31 => true,
            0x80 | 0x81 | 0x83 => i.group() != 7,
            0x86 | 0x87 | 0x1ab | 0x1b3 | 0x1bb | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => true,
            0xf6 | 0xf7 => matches!(i.group(), 2 | 3),
            0xfe | 0xff => i.group() < 2,
            0x1ba => i.group() >= 5,
            _ => false,
        }
}

/// Fallback-histogram index for an instruction's bytes: first byte after legacy/REX prefixes,
/// or `256 + b` after a `0F` escape (range `0..512`).
pub fn stop_index(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len()
        && matches!(bytes[i], 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3 | 0x40..=0x4f)
    {
        i += 1;
    }
    match (bytes.get(i), bytes.get(i + 1)) {
        (Some(0x0f), Some(&b)) => 256 + b as usize,
        (Some(&b), _) => b as usize,
        _ => 0,
    }
}
