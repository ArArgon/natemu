//! Launch-time BAR placement: the addresses a firmware would assign (natemu boots without one), chosen once before the
//! registry freezes. Pure, so the rule is pinned by unit tests.
//!
//! - Memory, in the bus's windows ([`Windows`], a value per boot): function 0's memory BAR0 of at most 64 KiB keeps
//!   [`platform::Window::bar`] (the 64 KiB stride over the 32-bit window's first 2 MiB) whatever its kind, so virtio layouts do
//!   not move. Every other 32-bit memory BAR goes from the 32-bit window's start + 2 MiB upward, naturally aligned,
//!   largest first; every other 64-bit memory BAR goes the same way from the start of the 64-bit window above RAM
//!   ([`platform::Window64`]), as OVMF places them in a firmware boot.
//! - I/O: [`platform::IO_WINDOW`], naturally aligned, largest first.
//!
//! Ties (equal lengths) go lowest (slot, function, BAR) first. A BAR that does not fit is a launch error naming it.
use super::{BARS, BarKind, FUNCTIONS, SLOTS, platform, platform::Windows};

/// One launch-time BAR request: BAR `bar` of function `slot`.`function`, `len` bytes (a power of two, memory at least
/// 16, I/O at least 4: PCI 3.0 6.2.5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub slot: u8,
    pub function: u8,
    pub bar: u8,
    pub kind: BarKind,
    pub len: u64,
}
/// A request and the base it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub request: Request,
    pub base: u64,
}

/// The stride region [`Window::bar`] covers: slots 0-31 at 64 KiB each.
const STRIDE_REGION: u64 = 0x20_0000;
/// The largest BAR0 that keeps its slot's stride address.
const STRIDE: u64 = 0x1_0000;

/// Bases for `requests` in the memory windows `windows` and the I/O window, in their order; `Err` naming the first BAR
/// that is malformed or does not fit.
pub fn place(requests: &[Request], windows: Windows) -> crate::Result<Vec<Placed>> {
    let window = windows.low;
    for r in requests {
        let min = if r.kind == BarKind::Io { 4 } else { 16 };
        let last = usize::from(r.bar) + usize::from(r.kind == BarKind::Mem64);
        let at = usize::from(r.slot) < SLOTS && usize::from(r.function) < FUNCTIONS;
        if !at || last >= BARS || !r.len.is_power_of_two() || r.len < min {
            return Err(format!(
                "{}: at least {min} bytes, a power of two, in BAR0-BAR5 of a function on the bus",
                name(r)
            ));
        }
    }
    let mut base: Vec<Option<u64>> = requests
        .iter()
        .map(|r| {
            (r.kind != BarKind::Io && r.function == 0 && r.bar == 0 && r.len <= STRIDE)
                .then(|| u64::from(window.bar(r.slot)))
        })
        .collect();
    let memory = (
        u64::from(window.start()) + STRIDE_REGION,
        u64::from(window.end()),
    );
    let high = (windows.high.start(), windows.high.end());
    let io = (
        u64::from(platform::IO_WINDOW.0),
        u64::from(platform::IO_WINDOW.1) + 1,
    );
    for (window, kind) in [(memory, BarKind::Mem32), (high, BarKind::Mem64), (io, BarKind::Io)] {
        let mut order: Vec<usize> = (0..requests.len())
            .filter(|&i| base[i].is_none() && requests[i].kind == kind)
            .collect();
        order.sort_by_key(|&i| {
            let r = &requests[i];
            (std::cmp::Reverse(r.len), r.slot, r.function, r.bar)
        });
        // Upward, largest first: after the first BAR, every later (smaller, power-of-two) BAR is aligned where the last
        // ended, so they follow without gaps. The first is aligned up from the window's start, which for memory
        // (start + 2 MiB) is only 2 MiB aligned: a larger first BAR leaves a hole below it that nothing fills (a
        // 64 MiB BAR lands at E4000000H in the kernel window). Accepted: a direct kernel boot's 32-bit BARs are small
        // apart from the display's framebuffer, and a firmware assigns its own. The 64-bit window's start is aligned
        // to its size, so it has no such hole.
        let mut next = window.0;
        for i in order {
            let r = &requests[i];
            let at = next.next_multiple_of(r.len);
            if at.checked_add(r.len).is_none_or(|end| end > window.1) {
                return Err(format!(
                    "{}: no room left in the {} window {:X}H-{:X}H",
                    name(r),
                    match kind {
                        BarKind::Io => "I/O",
                        BarKind::Mem32 => "memory",
                        BarKind::Mem64 => "64-bit memory",
                    },
                    window.0,
                    window.1 - 1
                ));
            }
            base[i] = Some(at);
            next = at + r.len;
        }
    }
    Ok(requests
        .iter()
        .zip(base)
        .map(|(&request, base)| Placed {
            request,
            base: base.expect("every request placed"),
        })
        .collect())
}

fn name(r: &Request) -> String {
    format!(
        "PCI {:02x}.{} BAR{} ({:?}, {:#x} bytes)",
        r.slot, r.function, r.bar, r.kind, r.len
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(slot: u8, function: u8, bar: u8, kind: BarKind, len: u64) -> Request {
        Request {
            slot,
            function,
            bar,
            kind,
            len,
        }
    }
    fn bases(requests: &[Request]) -> Vec<u64> {
        place(requests, K).unwrap().iter().map(|p| p.base).collect()
    }
    /// A direct kernel boot's windows (RAM below 4 GiB).
    const K: Windows = Windows::kernel(0);
    const W: u64 = K.low.start() as u64;
    /// The 64-bit window's start: 32 GiB.
    const H: u64 = 0x8_0000_0000;
    /// No two placed BARs of one space overlap, and each is naturally aligned inside its window (memory: `K`): a 32-bit
    /// BAR in the 32-bit window, a 64-bit one in the 64-bit window unless it keeps its stride.
    fn check(placed: &[Placed]) {
        check_in(placed, K)
    }
    /// [`check`] in memory windows `windows`.
    fn check_in(placed: &[Placed], windows: Windows) {
        let window = windows.low;
        for (i, a) in placed.iter().enumerate() {
            let (r, b) = (a.request, a.base);
            assert_eq!(b % r.len, 0, "{r:?} at {b:#x}: aligned");
            let stride = r.function == 0 && r.bar == 0 && r.len <= STRIDE;
            let (lo, hi) = match r.kind {
                BarKind::Io => (0xc000, 0x1_0000),
                BarKind::Mem64 if !stride => (windows.high.start(), windows.high.end()),
                _ => (u64::from(window.start()), u64::from(window.end())),
            };
            assert!(b >= lo && b + r.len <= hi, "{r:?} at {b:#x}: inside");
            for c in &placed[i + 1..] {
                let same_space = (c.request.kind == BarKind::Io) == (r.kind == BarKind::Io);
                assert!(
                    !same_space || b + r.len <= c.base || c.base + c.request.len <= b,
                    "{a:?} overlaps {c:?}"
                );
            }
        }
    }

    #[test]
    fn function0_memory_bar0_keeps_slot_stride() {
        // virtio's BAR0 (32 KiB) at slots 1, 2, 3 and 31; a 64 KiB BAR0 (64-bit) keeps its stride too
        let r = [
            req(1, 0, 0, BarKind::Mem32, 0x8000),
            req(2, 0, 0, BarKind::Mem32, 0x8000),
            req(3, 0, 0, BarKind::Mem32, 0x8000),
            req(31, 0, 0, BarKind::Mem32, 0x8000),
            req(5, 0, 0, BarKind::Mem64, 0x1_0000),
        ];
        assert_eq!(
            bases(&r),
            [W + 0x1_0000, W + 0x2_0000, W + 0x3_0000, W + 0x1f_0000, W + 0x5_0000]
        );
        // what keeps it: function 0, BAR0, memory, at most 64 KiB; anything else goes above the stride region
        let r = [
            req(4, 0, 0, BarKind::Mem32, 0x2_0000),
            req(6, 1, 0, BarKind::Mem32, 0x8000),
            req(7, 0, 1, BarKind::Mem32, 0x8000),
        ];
        assert!(bases(&r).iter().all(|&b| b >= W + 0x20_0000), "{:x?}", bases(&r));
    }

    #[test]
    fn others_naturally_aligned_above_2mib() {
        let r = [
            req(3, 0, 0, BarKind::Mem32, 0x8000),
            req(3, 0, 1, BarKind::Mem32, 0x1000),
            // 4 MiB, 64-bit: at the 64-bit window's start
            req(3, 1, 2, BarKind::Mem64, 0x40_0000),
            req(3, 1, 0, BarKind::Mem32, 16),
            req(3, 1, 4, BarKind::Mem64, 0x1000),
        ];
        let placed = place(&r, K).unwrap();
        check(&placed);
        assert_eq!(placed[0].base, W + 0x3_0000, "the stride");
        assert_eq!(placed[2].base, H);
        assert_eq!(placed[4].base, H + 0x40_0000);
        assert_eq!(placed[1].base, W + 0x20_0000);
        assert_eq!(placed[3].base, W + 0x20_1000);
        assert_eq!(placed.iter().map(|p| p.request).collect::<Vec<_>>(), r, "in request order");
    }

    #[test]
    fn largest_first_no_overlap() {
        let r = [
            req(1, 0, 0, BarKind::Mem32, 0x8000),
            req(2, 1, 0, BarKind::Mem32, 0x100),
            req(2, 1, 1, BarKind::Mem32, 0x2_0000),
            req(2, 0, 3, BarKind::Mem64, 0x2_0000),
            req(9, 2, 5, BarKind::Mem32, 0x10),
            req(2, 0, 1, BarKind::Mem32, 0x1_0000),
            req(2, 0, 0, BarKind::Io, 0x100),
        ];
        let placed = place(&r, K).unwrap();
        check(&placed);
        let up = W + 0x20_0000;
        // 32-bit: 128 KiB, 64 KiB, 256 bytes, 16 bytes, gap-free; the 64-bit 128 KiB at the 64-bit window's start
        assert_eq!(
            placed.iter().map(|p| p.base).collect::<Vec<_>>(),
            [W + 0x1_0000, up + 0x3_0000, up, H, up + 0x3_0100, up + 0x2_0000, 0xc000]
        );
    }

    #[test]
    fn io_bars_in_io_window() {
        assert_eq!(platform::IO_WINDOW, (0xc000, 0xffff));
        let r = [
            req(4, 0, 1, BarKind::Io, 0x40),
            req(4, 1, 1, BarKind::Io, 0x100),
            req(5, 0, 0, BarKind::Io, 4),
            req(6, 0, 4, BarKind::Io, 0x2000),
        ];
        let placed = place(&r, K).unwrap();
        check(&placed);
        assert_eq!(
            placed.iter().map(|p| p.base).collect::<Vec<_>>(),
            [0xe100, 0xe000, 0xe140, 0xc000]
        );
        // the window's 16 KiB fill exactly
        let full = [req(4, 0, 0, BarKind::Io, 0x2000), req(4, 0, 1, BarKind::Io, 0x2000)];
        assert_eq!(bases(&full), [0xc000, 0xe000]);
        // an I/O function 0 BAR0 does not take the memory stride
        assert_eq!(bases(&[req(1, 0, 0, BarKind::Io, 0x20)]), [0xc000]);
    }

    #[test]
    fn exhaustion_names_the_bar() {
        // memory: 254 MiB above the stride region; a 128 MiB BAR fits, a second does not
        let r = [
            req(3, 0, 2, BarKind::Mem32, 0x800_0000),
            req(3, 2, 4, BarKind::Mem32, 0x800_0000),
        ];
        let e = place(&r, K).unwrap_err();
        assert!(e.contains("PCI 03.2 BAR4"), "{e}");
        assert!(e.contains("memory window E0200000H-EFFFFFFFH"), "{e}");
        // 64-bit memory: 32 GiB; one BAR of 32 GiB fills it, and the 32-bit window keeps its room
        let r = [
            req(3, 0, 2, BarKind::Mem64, 0x8_0000_0000),
            req(3, 2, 0, BarKind::Mem32, 0x800_0000),
            req(3, 2, 4, BarKind::Mem64, 16),
        ];
        let e = place(&r, K).unwrap_err();
        assert!(e.contains("PCI 03.2 BAR4"), "{e}");
        assert!(e.contains("64-bit memory window 800000000H-FFFFFFFFFH"), "{e}");
        // I/O: 16 KiB, then one more port range
        let r = [
            req(7, 0, 0, BarKind::Io, 0x4000),
            req(7, 1, 3, BarKind::Io, 4),
        ];
        let e = place(&r, K).unwrap_err();
        assert!(e.contains("PCI 07.1 BAR3") && e.contains("I/O window C000H-FFFFH"), "{e}");
        // malformed requests are named too
        for (bad, what) in [
            (req(2, 0, 1, BarKind::Mem32, 0x3000), "not a power of two"),
            (req(2, 0, 1, BarKind::Mem32, 8), "memory below 16"),
            (req(2, 0, 1, BarKind::Io, 2), "I/O below 4"),
            (req(2, 0, 5, BarKind::Mem64, 0x1000), "64-bit at BAR5"),
            (req(2, 0, 6, BarKind::Mem32, 0x1000), "BAR6"),
            (req(2, 8, 0, BarKind::Mem32, 0x1000), "function 8"),
        ] {
            let e = place(&[bad], K).unwrap_err();
            let named = format!("PCI 02.{} BAR{}", bad.function, bad.bar);
            assert!(e.contains(&named), "{what}: {e}");
        }
        // a length no window holds fails without overflow
        let e = place(&[req(2, 0, 1, BarKind::Mem64, 1 << 63)], K).unwrap_err();
        assert!(e.contains("PCI 02.0 BAR1"), "{e}");
    }
}

#[cfg(test)]
mod windows {
    use super::*;
    use platform::Window64;

    const GIB: u64 = 1 << 30;

    /// OVMF's classic rule (`MemDetect.c`, `PlatformGetFirstNonAddress`): first = max(4 GiB, RAM end), aligned to
    /// 1 GiB, then to the aperture's size (32 GiB). natemu's RAM: low RAM up to 3 GiB, the rest from 4 GiB.
    #[test]
    fn the_64_bit_window_follows_ovmfs_rule() {
        let ovmf = |ram_end: u64| ram_end.max(4 * GIB).next_multiple_of(GIB).next_multiple_of(32 * GIB);
        for ram in [1, 3, 8, 31, 32, 34] {
            let ram_end = if ram <= 3 { ram * GIB } else { (ram + 1) * GIB };
            let w = Window64::above_ram(ram_end);
            assert_eq!(w.start(), ovmf(ram_end), "{ram} GiB");
            assert_eq!(w.end() - w.start(), 32 * GIB);
            let want = if ram <= 31 { 32 * GIB } else { 64 * GIB };
            assert_eq!(w.start(), want, "{ram} GiB of RAM");
        }
        // a RAM end just past a GiB rounds up before the size alignment
        assert_eq!(Window64::above_ram(32 * GIB + 1).start(), 64 * GIB);
        assert_eq!(Window64::above_ram(32 * GIB).start(), 32 * GIB);
    }

    /// The display's 128 MiB 64-bit BAR0 lands at the 64-bit window's start (32 GiB, or 64 GiB with 32 GiB of RAM or
    /// more); its 32-bit BAR2 stays in the kernel window.
    #[test]
    fn a_64_bit_framebuffer_goes_high() {
        let r = [
            Request { slot: 3, function: 0, bar: 0, kind: BarKind::Mem64, len: 128 << 20 },
            Request { slot: 3, function: 0, bar: 2, kind: BarKind::Mem32, len: 0x1000 },
        ];
        for (ram_end, high) in [(2 * GIB, 32 * GIB), (35 * GIB, 64 * GIB)] {
            let placed = place(&r, Windows::kernel(ram_end)).unwrap();
            assert_eq!(placed[0].base, high);
            assert_eq!(placed[1].base, 0xE020_0000);
        }
    }
}
