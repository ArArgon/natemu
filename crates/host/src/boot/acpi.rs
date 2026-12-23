//! ACPI tables of the virtual firmware (boot-features plan L2): RSDP, XSDT, FADT, FACS, DSDT, MADT and the AP wakeup
//! mailbox page, built by the host at load time into the map's ACPI NVS range and published through
//! `boot_params.acpi_rsdp_addr` ([`super::Inputs::acpi`]; the loader places every blob, so `Loaded::writes` carries them).
//!
//! Layouts: ACPI 6.5 (the plan's reference; the repo's snapshot is 6.6 chapter 5,
//! `artifacts/research/track01/source-snapshots/2026-09-03/acpi-6.6-ch05.txt`, whose offsets are the same for every
//! field written here). Contents: INV-03-03 claim 69 (the cold-boot manifest: RSDP/XSDT/FADT/FACS/DSDT/MADT; DSDT with
//! serial PNP0501, `_S5` and the enabled CPUs; MADT with the enabled APICs, the IOAPIC, the IRQ0 override and the
//! version-0 wakeup mailbox; PM base 0xb000; reset byte 0xb040 value 6; ACPI-only PM mode with a zero SMI command; no
//! S3/S4, hotplug, HPET or EFI tables), claims 22-24, and, where claim 69 names no value, QEMU 11.1.2's PC tables
//! (`-machine pc` under SeaBIOS, read back with `iasl -d`; owner decision: the Rust builder with QEMU's values): FADT
//! flags and the interrupt-model byte, century register, C2/C3 latencies, the SCI override (IRQ9 -> GSI9, level, active
//! high: QEMU's PIIX4 PM drives 1 = asserted), the LINT1 NMI entry, the RTC device. Nothing here knows a kernel.
//!
//! Deliberately absent: `_CST` and P_BLK (processors are `Device (ACPI0007)` objects without them, and the FADT's
//! P_LVL2/P_LVL3 latencies say C2/C3 are unsupported), so only C1 = HLT idle is reachable (plan §1a "Idle states");
//! GPE blocks (QEMU's PIIX4 has GPE0 at 0xafe0; a zero block is legal and no hotplug or GPE source is wired); the
//! disabled virtio-MMIO devices. Enabled devices are supplied by the same launch manifest as the MMIO registry.
//! Deviations from QEMU's PC tables, each for a stated reason, are
//! listed at [`fadt`] and in the plan's "Built (L2)" note. The platform constants below are the one description
//! L3/L4a/L4b/X3/X4 implement: if a device moves, change it here and the tables follow.

/// The machine the tables describe (claim 69, M23, M60; X3 for the local APIC).
pub mod platform {
    /// xAPIC MMIO base (IA32_APIC_BASE reset, X3).
    pub(crate) const LAPIC_BASE: u32 = 0xfee0_0000;
    /// The IOAPIC (L4a): ID 0 (QEMU's `ACPI_BUILD_IOAPIC_ID`), MMIO base, GSI base 0.
    pub(crate) const IOAPIC_BASE: u32 = 0xfec0_0000;
    pub(crate) const IOAPIC_ID: u8 = 0;
    /// ISA IRQ0 (PIT) enters the IOAPIC at GSI 2 (M23); every other ISA IRQ n is GSI n.
    pub(crate) const IRQ0_GSI: u32 = 2;
    /// COM1 (L3, M60): 8 ports at 0x3f8, ISA IRQ 4, edge, active high.
    pub const COM1_PORT: u16 = 0x3f8;
    pub(crate) const COM1_IRQ: u8 = 4;
    /// ACPI PM registers (L4b): PM1a event block (PM1_STS, PM1_EN) at PM_BASE, PM1a control at +4, the 24-bit PM timer
    /// at +8. The SCI is ISA IRQ 9 (FADT SCI_INT, ACPI 6.5 5.2.9: "a sharable, level, active low interrupt" unless an
    /// interrupt source override says otherwise); the MADT's override (5.2.12.5) makes it GSI 9, level, active high, as
    /// QEMU's PIIX4 PM drives it (1 = asserted).
    pub(crate) const PM_BASE: u16 = 0xb000;
    pub(crate) const PM1A_EVT: u16 = PM_BASE;
    pub(crate) const PM1_EVT_LEN: u8 = 4;
    pub(crate) const PM1A_CNT: u16 = PM_BASE + 4;
    pub(crate) const PM1_CNT_LEN: u8 = 2;
    pub(crate) const PM_TMR: u16 = PM_BASE + 8;
    pub(crate) const PM_TMR_LEN: u8 = 4;
    pub(crate) const SCI_IRQ: u8 = 9;
    /// MPS INTI flags of the SCI override: active high (01), level (11 << 2).
    pub(crate) const SCI_FLAGS: u16 = 0x000d;
    /// `_S5` sleep type for PM1a_CNT.SLP_TYP: SLP_TYP = 0 with SLP_EN is the shutdown request (M22).
    pub(crate) const S5_SLP_TYP: u8 = 0;
    /// The ACPI reset register (claim 69): a byte port; writing RESET_VALUE resets the machine.
    pub(crate) const RESET_PORT: u16 = 0xb040;
    pub(crate) const RESET_VALUE: u8 = 6;
    /// The RTC (L4b): index/data ports 0x70-0x71, ISA IRQ 8 (edge, active high); CMOS index of the century (QEMU's
    /// mc146818 `RTC_CENTURY`).
    pub(crate) const RTC_PORT: u16 = 0x70;
    pub(crate) const RTC_PORT_LEN: u8 = 2;
    pub(crate) const RTC_IRQ: u8 = 8;
    pub(crate) const RTC_CENTURY: u8 = 0x32;
}
use crate::pci::platform::{IO_WINDOW, Window, Window64};
use platform::*;

/// The built tables: the RSDP's address, the AP wakeup mailbox page (X4; 0 when the tables have none), and every blob at
/// its guest-physical address.
#[derive(Debug, Clone)]
pub struct Tables {
    pub(crate) rsdp: u64,
    #[allow(dead_code)] // X4's responder watches it
    pub mailbox: u64,
    pub(crate) blobs: Vec<(u64, Vec<u8>)>,
}
impl Tables {
    /// The end of the highest blob: the SMBIOS table follows (16-byte aligned, `smbios::build`).
    pub fn end(&self) -> u64 {
        self.blobs.iter().map(|(a, b)| a + b.len() as u64).max().unwrap_or(self.rsdp)
    }
}

/// The board's optional platform devices the tables describe (platform-devices plan). [`Board::default`] is all off: the
/// tables are then byte for byte those of the board without them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Board {
    /// The pvpanic device at port 505H ([`crate::pvpanic`]): `\_SB.PEVT`, `_HID` "QEMU0001".
    pub pvpanic: bool,
    /// The 8042 with a PS/2 keyboard and mouse ([`crate::ps2`]): `\_SB.KBD_` (PNP0303) and `\_SB.MOU_` (PNP0F13), and
    /// the FADT's IAPC_BOOT_ARCH 8042 bit.
    pub ps2: bool,
}

/// One enabled modern virtio-MMIO device, shared by launch discovery and the MMIO registry.
#[derive(Clone, Copy, Debug)]
pub struct VirtioMmio {
    pub uid: u8,
    pub base: u32,
    pub gsi: u32,
}

const OEM_ID: &[u8; 6] = b"NATEMU";
const OEM_TABLE_ID: &[u8; 8] = b"NATEMU  ";
const CREATOR_ID: &[u8; 4] = b"NTMU";
const HEADER: usize = 36;

fn checksum(b: &[u8]) -> u8 {
    0u8.wrapping_sub(b.iter().fold(0u8, |s, &x| s.wrapping_add(x)))
}
fn put(t: &mut [u8], at: usize, v: &[u8]) {
    t[at..at + v.len()].copy_from_slice(v);
}
/// A system description table: the 36-byte header (ACPI 6.5 5.2.6) over `body`, checksummed.
fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut t = vec![0u8; HEADER];
    put(&mut t, 0, signature);
    put(&mut t, 4, &((HEADER + body.len()) as u32).to_le_bytes());
    t[8] = revision;
    put(&mut t, 10, OEM_ID);
    put(&mut t, 16, OEM_TABLE_ID);
    put(&mut t, 24, &1u32.to_le_bytes()); // OEM revision
    put(&mut t, 28, CREATOR_ID);
    put(&mut t, 32, &1u32.to_le_bytes()); // creator revision
    t.extend_from_slice(body);
    t[9] = checksum(&t);
    t
}
/// Generic Address Structure (5.2.3.2): address space 1 = system I/O; access size 0 = undefined (legacy), 1 = byte, 2 = word, 3 = dword.
fn gas(bits: u8, access: u8, port: u16) -> [u8; 12] {
    let mut g = [0u8; 12];
    (g[0], g[1], g[2], g[3]) = (1, bits, 0, access);
    put(&mut g, 4, &u64::from(port).to_le_bytes());
    g
}

/// The FADT (5.2.9, revision 6, minor 5: 276 bytes): not hardware-reduced (the PM1/PM timer registers of L4b exist).
/// `ps2`: the board has the 8042 ([`Board::ps2`]). `firmware`: a firmware boot, whose X_PM1a_EVT_BLK and X_PM1a_CNT_BLK give word
/// access and X_PM_TMR_BLK dword access (5.2.3.2), the widths of the registers themselves (the PM1 status, enable and control
/// registers are 16 bits, the PM timer 32): with the undefined size (0) Windows' HAL stopped with bugcheck 0x5C
/// (HAL_INITIALIZATION_FAILED) in the exp-winpe experiment (December 2, 2026). (QEMU 11.1.2 leaves the size 0 in its revision-3
/// FADT, hw/i386/acpi-build.c; its `pc` machine's is revision 1, without X_ registers.) Linux boots and powers off through these
/// registers as before (`fw-debian-natemu` checks them), and a kernel boot's tables stay as they were.
fn fadt(facs: u64, dsdt: u64, ps2: bool, firmware: bool) -> Vec<u8> {
    let mut f = vec![0u8; 276 - HEADER];
    let mut at = |o: usize, v: &[u8]| put(&mut f, o - HEADER, v);
    at(36, &(facs as u32).to_le_bytes()); // FIRMWARE_CTRL (X_FIRMWARE_CTRL stays 0: "must be zero" when this is used)
    at(40, &(dsdt as u32).to_le_bytes()); // DSDT, and X_DSDT below
    // 44: ACPI 1.0's INT_MODEL, reserved since 2.0 ("should be zero but ... one should also be supported"); QEMU's 1.
    at(44, &[1]);
    // 45 Preferred_PM_Profile 0 (unspecified); 48 SMI_CMD 0 with ACPI_ENABLE/DISABLE 0: ACPI-only mode (claim 69; QEMU's
    // PC tables have SMI_CMD 0xb2 with SeaBIOS's SMM, which this machine has not).
    at(46, &u16::from(SCI_IRQ).to_le_bytes());
    at(56, &u32::from(PM1A_EVT).to_le_bytes());
    at(64, &u32::from(PM1A_CNT).to_le_bytes());
    at(76, &u32::from(PM_TMR).to_le_bytes());
    at(88, &[PM1_EVT_LEN, PM1_CNT_LEN, 0, PM_TMR_LEN]); // PM1_EVT_LEN, PM1_CNT_LEN, PM2_CNT_LEN, PM_TMR_LEN; no GPE blocks
    // P_LVL2_LAT > 100 and P_LVL3_LAT > 1000: C2 and C3 unsupported (QEMU's 0xfff).
    at(96, &0x0fffu16.to_le_bytes());
    at(98, &0x0fffu16.to_le_bytes());
    at(108, &[RTC_CENTURY]);
    // IAPC_BOOT_ARCH: LEGACY_DEVICES (COM1 is an ISA device), VGA Not Present, CMOS RTC present; the 8042 (bit 1) only
    // with PS/2 (Linux then probes it; without the bit and without its PNP devices it does not). QEMU's PC FADT is
    // revision 1, which has no such field (Linux reads it from revision 2): these bits describe this machine.
    at(109, &(if ps2 { 0x0007u16 } else { 0x0005 }).to_le_bytes());
    // Flags, QEMU's 0x80a5 except where noted: WBINVD (0), PROC_C1 (2), PWR_BUTTON clear (4: the fixed power button
    // of PM1, which the PIIX4 model has), SLP_BUTTON (5: none), FIX_RTC clear (6: RTC_STS/RTC_EN in PM1),
    // USE_PLATFORM_CLOCK (15); TMR_VAL_EXT clear: a 24-bit PM timer. Deviations: RESET_REG_SUP (10) set, for claim
    // 69's reset register; RTC_S4 (7) clear, since S4 is not supported (claim 22).
    at(
        112,
        &(1u32 | 1 << 2 | 1 << 5 | 1 << 10 | 1 << 15).to_le_bytes(),
    );
    at(116, &gas(8, 1, RESET_PORT));
    at(128, &[RESET_VALUE]);
    at(131, &[5]); // FADT minor version
    at(140, &dsdt.to_le_bytes());
    let (word, dword) = if firmware { (2, 3) } else { (0, 0) };
    at(148, &gas(8 * PM1_EVT_LEN, word, PM1A_EVT));
    at(172, &gas(8 * PM1_CNT_LEN, word, PM1A_CNT));
    at(208, &gas(8 * PM_TMR_LEN, dword, PM_TMR));
    table(b"FACP", 6, &f)
}

/// The FACS (5.2.10, version 3): 64 bytes, no checksum, nothing else set (no S4BIOS, no 64-bit wake).
fn facs() -> Vec<u8> {
    let mut f = vec![0u8; 64];
    put(&mut f, 0, b"FACS");
    put(&mut f, 4, &64u32.to_le_bytes());
    f[32] = 3;
    f
}

/// AML (ACPI 6.5 chapter 20) for the few objects the DSDT needs.
mod aml {
    /// PkgLength (20.2.4): the encoded length counts its own bytes.
    fn pkg_length(body: usize) -> Vec<u8> {
        for n in 1..=4usize {
            let total = body + n;
            if n == 1 && total < 0x40 {
                return vec![total as u8];
            }
            if n > 1 && total < 1 << (4 + 8 * (n - 1)) {
                let mut v = vec![((n - 1) << 6 | (total & 0xf)) as u8];
                v.extend((0..n - 1).map(|i| (total >> (4 + 8 * i)) as u8));
                return v;
            }
        }
        panic!("AML package too long");
    }
    /// `op PkgLength body`.
    pub(super) fn package_op(op: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = op.to_vec();
        v.extend(pkg_length(body.len()));
        v.extend_from_slice(body);
        v
    }
    pub(super) fn name(seg: &[u8; 4], value: Vec<u8>) -> Vec<u8> {
        [&[0x08][..], seg, &value].concat()
    }
    pub(super) fn integer(v: u64) -> Vec<u8> {
        match v {
            0 => vec![0x00],
            1 => vec![0x01],
            2..=0xff => vec![0x0a, v as u8],
            0x100..=0xffff => [&[0x0b][..], &(v as u16).to_le_bytes()].concat(),
            0x1_0000..=0xffff_ffff => [&[0x0c][..], &(v as u32).to_le_bytes()].concat(),
            _ => [&[0x0e][..], &v.to_le_bytes()].concat(),
        }
    }
    pub(super) fn string(s: &str) -> Vec<u8> {
        [&[0x0d][..], s.as_bytes(), &[0]].concat()
    }
    /// EISAID (19.6.44): three compressed letters and four hex digits, as a DWord constant.
    pub(super) fn eisa_id(id: &str) -> Vec<u8> {
        let b = id.as_bytes();
        let l = |c: u8| u16::from(c - b'@');
        let hex = u16::from_str_radix(&id[3..], 16).unwrap();
        let v = [
            (l(b[0]) << 10 | l(b[1]) << 5 | l(b[2])).to_be_bytes(),
            hex.to_be_bytes(),
        ]
        .concat();
        [&[0x0c][..], &v].concat()
    }
    pub(super) fn package(elements: &[u64]) -> Vec<u8> {
        let mut body = vec![elements.len() as u8];
        body.extend(elements.iter().flat_map(|&e| integer(e)));
        package_op(&[0x12], &body)
    }
    /// A package of arbitrary (already encoded) elements.
    pub(super) fn package_of(elements: &[Vec<u8>]) -> Vec<u8> {
        package_op(
            &[0x12],
            &[&[elements.len() as u8][..], &elements.concat()].concat(),
        )
    }
    pub(super) fn buffer(bytes: &[u8]) -> Vec<u8> {
        package_op(
            &[0x11],
            &[integer(bytes.len() as u64), bytes.to_vec()].concat(),
        )
    }
    pub(super) fn device(seg: &[u8; 4], terms: &[Vec<u8>]) -> Vec<u8> {
        package_op(&[0x5b, 0x82], &[seg.to_vec(), terms.concat()].concat())
    }
    /// `Scope (\SEG)`.
    pub(super) fn root_scope(seg: &[u8; 4], terms: &[Vec<u8>]) -> Vec<u8> {
        package_op(&[0x10], &[&[b'\\'][..], seg, &terms.concat()].concat())
    }
}

/// The PCI bus as the tables describe it: each INTx function's (slot, GSI) for `_PRT`, whether the root bridge
/// forwards the I/O window ([`IO_WINDOW`]: some function has an I/O BAR), and the memory window it forwards (the bus's,
/// `pci::Bus::window`: [`Window::KERNEL`] in a direct kernel boot, `pci::chipset::window`'s in a firmware boot), and
/// the 64-bit window above RAM it forwards (`pci::Bus::windows`, [`Window64::above_ram`] in both boots).
#[derive(Clone, Copy, Debug)]
pub struct RootBridge<'a> {
    pub functions: &'a [(u8, u32)],
    pub io_window: bool,
    pub window: Window,
    pub high: Window64,
}

/// `\_SB.PCI0` (ACPI 6.5 6.1.5, 6.2.13; PCI Firmware 3.x 4.1): the root bridge of the one bus, with its resources and
/// the interrupt routing of `root.functions`, each function's (slot, GSI), forwarding `root.window` (the kernel window
/// in kernel boots, the firmware's in firmware boots: [`build_firmware`]). In firmware boots, `isa` holds the legacy ISA
/// devices under the PIIX3 ISA bridge (`Device (ISA_)` at `_ADR = SLOT << 16`) so their I/O ports sit downstream of
/// `PCI0`'s decoded window rather than conflicting as `\_SB` siblings.
fn pci0(root: RootBridge, firmware: bool, isa: &[Vec<u8>]) -> Vec<u8> {
    use aml::*;
    let pci = root.functions;
    // WordBusNumber (ResourceProducer, MinFixed, MaxFixed, PosDecode, 0, 0, 0, 0, 1): 6.4.3.5.3, type 2, flags 0x0c (bit 0 clear: producer).
    let bus = [
        0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0,
    ];
    // IO (Decode16, 0xCF8, 0xCF8, 1, 8): 6.4.2.5.
    let io = [0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08];
    // DWordMemory (ResourceProducer, PosDecode, MinFixed, MaxFixed, NonCacheable, ReadWrite, 0, start, end - 1, 0,
    // end - start; the kernel window: 0xE0000000, 0xEFFFFFFF, 0x10000000): 6.4.3.5.2, type 0, general flags 0x0c,
    // type-specific flags 0x01.
    let mut mem = Vec::new();
    if firmware {
        // Legacy VGA memory aperture 0xA0000-0xBFFFF (as QEMU's i440FX DSDT declares in PCI0._CRS), so an OS PCI
        // arbiter can assign fixed VGA resources to a class 030000 display device.
        mem.extend([0x87, 0x17, 0x00, 0x00, 0x0c, 0x03]);
        for v in [0u32, 0x000a_0000, 0x000b_ffff, 0, 0x0002_0000] {
            mem.extend(v.to_le_bytes());
        }
    }
    mem.extend([0x87, 0x17, 0x00, 0x00, 0x0c, 0x01]);
    let w = root.window;
    for v in [0, w.start(), w.end() - 1, 0, w.end() - w.start()] {
        mem.extend(v.to_le_bytes());
    }
    // QWordMemory (ResourceProducer, PosDecode, MinFixed, MaxFixed, Cacheable, ReadWrite, 0, start, end - 1, 0,
    // length): 6.4.3.5.1, tag 8AH, length 43, type 0, general flags 0x0c, type-specific flags 0x03 (cacheable,
    // read-write), as QEMU's i440FX DSDT declares its 64-bit hole. Both boots, with or without a 64-bit BAR.
    let h = root.high;
    mem.extend([0x8a, 0x2b, 0x00, 0x00, 0x0c, 0x03]);
    for v in [0, h.start(), h.end() - 1, 0, Window64::SIZE] {
        mem.extend(v.to_le_bytes());
    }
    // With an I/O BAR: WordIO (ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange, 0, 0xC000, 0xFFFF, 0,
    // 0x4000): 6.4.3.5.3, type 1, general flags 0x0c, type-specific flags 0x03 (EntireRange).
    let mut window = Vec::new();
    if root.io_window {
        let (first, last) = IO_WINDOW;
        window = vec![0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03];
        for v in [0, first, last, 0, last - first + 1] {
            window.extend(v.to_le_bytes());
        }
    }
    // A firmware boot declares the I/O space as QEMU's i440FX does (its WordIO ranges 0000H-0CF7H and 0D00H-FFFFH, the
    // configuration ports consumed between them), so an OS can claim a function's fixed I/O, such as the PIIX4 PM
    // block at B000H, inside the root bridge's windows (Linux's PIIX4 quirk); it replaces the C000H-FFFFH window.
    if firmware {
        window.clear();
        for (first, last) in [(0u16, 0x0cf7u16), (0x0d00, 0xffff)] {
            window.extend([0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03]);
            for v in [0, first, last, 0, last - first + 1] {
                window.extend(v.to_le_bytes());
            }
        }
    }
    let crs = [&bus[..], &io, &window, &mem, &[0x79, 0x00]].concat();
    // Package (4) { (slot << 16) | 0xFFFF (any function), 0 (INTA#), 0 (hardwired source), GSI } per function (6.2.13).
    let prt = package_of(
        &pci.iter()
            .map(|&(slot, gsi)| {
                package_of(&[
                    integer(u64::from(slot) << 16 | 0xffff),
                    integer(0),
                    integer(0),
                    integer(gsi.into()),
                ])
            })
            .collect::<Vec<_>>(),
    );
    let mut children = vec![
        name(b"_HID", eisa_id("PNP0A03")),
        name(b"_UID", integer(0)),
        name(b"_CRS", buffer(&crs)),
        name(b"_PRT", prt),
    ];
    if firmware && !isa.is_empty() {
        let mut isa_body = vec![name(
            b"_ADR",
            integer(u64::from(crate::pci::chipset::SLOT) << 16),
        )];
        isa_body.extend_from_slice(isa);
        children.push(device(b"ISA_", &isa_body));
    }
    device(b"PCI0", &children)
}

/// The DSDT (5.2.11.1, revision 2: 64-bit integers): `\_S5`, COM1, the RTC, the `board`'s optional devices and one
/// processor device per vCPU, and the root bridge `pci` ([`pci0`]).
fn dsdt(
    vcpus: usize,
    virtio: &[VirtioMmio],
    pci: Option<RootBridge>,
    board: Board,
    firmware: bool,
) -> Vec<u8> {
    use aml::*;
    // COM1's resources (6.4): IO (Decode16, 0x3f8, 0x3f8, 1, 8), IRQNoFlags () {4} (edge, active high), end tag.
    let [lo, hi] = COM1_PORT.to_le_bytes();
    let irq = (1u16 << COM1_IRQ).to_le_bytes();
    let crs = [
        0x47, 0x01, lo, hi, lo, hi, 0x01, 0x08, 0x22, irq[0], irq[1], 0x79, 0x00,
    ];
    let com1 = device(
        b"COM1",
        &[
            name(b"_HID", eisa_id("PNP0501")),
            name(b"_UID", integer(1)),
            name(b"_CRS", buffer(&crs)),
        ],
    );
    // RTC (QEMU's `Device (RTC)` under its ISA bridge): IO (Decode16, 0x70, 0x70, 1, 2), IRQNoFlags () {8}.
    let [lo, hi] = RTC_PORT.to_le_bytes();
    let irq = (1u16 << RTC_IRQ).to_le_bytes();
    let crs = [
        0x47,
        0x01,
        lo,
        hi,
        lo,
        hi,
        0x01,
        RTC_PORT_LEN,
        0x22,
        irq[0],
        irq[1],
        0x79,
        0x00,
    ];
    let rtc = device(
        b"RTC_",
        &[
            name(b"_HID", eisa_id("PNP0B00")),
            name(b"_CRS", buffer(&crs)),
        ],
    );
    let mut isa = vec![com1, rtc];
    if board.pvpanic {
        // pvpanic (QEMU's ISA device): IO (Decode16, 0x505, 0x505, 1, 1), end tag; present and functioning.
        let [lo, hi] = crate::pvpanic::PORT.to_le_bytes();
        let crs = [0x47, 0x01, lo, hi, lo, hi, 0x01, 0x01, 0x79, 0x00];
        isa.push(device(
            b"PEVT",
            &[
                name(b"_HID", string("QEMU0001")),
                name(b"_CRS", buffer(&crs)),
                name(b"_STA", integer(0x0f)),
            ],
        ));
    }
    if board.ps2 {
        // The 8042 and its mouse port (QEMU's `pc`: `Device (KBD)`, `Device (MOU)`): IO (Decode16, 0x60, 0x60, 1, 1),
        // IO (Decode16, 0x64, 0x64, 1, 1), IRQNoFlags () {1}; IRQNoFlags () {12}; each with its end tag.
        let io = |port: u16| {
            let [lo, hi] = port.to_le_bytes();
            [0x47, 0x01, lo, hi, lo, hi, 0x01, 0x01]
        };
        let irq = |n: usize| {
            let [lo, hi] = (1u16 << n).to_le_bytes();
            [0x22, lo, hi]
        };
        let kbd = [
            &io(crate::ps2::DATA_PORT)[..],
            &io(crate::ps2::COMMAND_PORT),
            &irq(crate::ps2::KEYBOARD_IRQ),
            &[0x79, 0x00],
        ]
        .concat();
        let mou = [&irq(crate::ps2::MOUSE_IRQ)[..], &[0x79, 0x00]].concat();
        isa.push(device(
            b"KBD_",
            &[name(b"_HID", eisa_id("PNP0303")), name(b"_CRS", buffer(&kbd))],
        ));
        isa.push(device(
            b"MOU_",
            &[name(b"_HID", eisa_id("PNP0F13")), name(b"_CRS", buffer(&mou))],
        ));
    }
    let mut sb = Vec::new();
    if firmware {
        if let Some(root) = pci {
            sb.push(pci0(root, true, &isa));
        } else {
            sb.extend(isa);
        }
    } else {
        sb.extend(isa);
        if let Some(root) = pci {
            sb.push(pci0(root, false, &[]));
        }
    }
    for d in virtio {
        // Memory32Fixed(ReadWrite, base, 4096), ExtendedInterrupt(ResourceConsumer,
        // Level, ActiveHigh, Exclusive, GSI), EndTag. ACPI 6.5 6.4.3.4/6.4.3.6.
        let mut crs = vec![0x86, 9, 0, 1];
        crs.extend(d.base.to_le_bytes());
        crs.extend(4096u32.to_le_bytes());
        crs.extend([0x89, 6, 0, 1, 1]);
        crs.extend(d.gsi.to_le_bytes());
        crs.extend([0x79, 0]);
        let seg: [u8; 4] = format!("V{:03X}", d.uid).into_bytes().try_into().unwrap();
        sb.push(device(
            &seg,
            &[
                name(b"_HID", string("LNRO0005")),
                name(b"_UID", integer(d.uid.into())),
                name(b"_CCA", integer(1)),
                name(b"_CRS", buffer(&crs)),
            ],
        ));
    }
    for v in 0..vcpus {
        let seg: [u8; 4] = format!("C{v:03X}").into_bytes().try_into().unwrap();
        sb.push(device(
            &seg,
            &[
                name(b"_HID", string("ACPI0007")),
                name(b"_UID", integer(v as u64)),
            ],
        ));
    }
    let s5 = name(
        b"_S5_",
        package(&[S5_SLP_TYP.into(), S5_SLP_TYP.into(), 0, 0]),
    );
    table(b"DSDT", 2, &[s5, root_scope(b"_SB_", &sb)].concat())
}

/// The MADT (5.2.12, revision 6): APIC IDs = processor UIDs = vCPU index (CPUID 1/0xB, X3), enabled; the IOAPIC;
/// ISA IRQ0 -> GSI 2 (flags 0: conforms to ISA, edge/high) and the SCI, IRQ9 -> GSI 9 level/high (QEMU's; not its PCI
/// link overrides for IRQs 5, 10, 11: no PCI devices); LINT1 of every processor is NMI; the version-0
/// multiprocessor wakeup mailbox (5.2.12.19 as of 6.5: 16 bytes), unless `mailbox` is `None` (then the OS starts its
/// other processors with INIT and SIPI, boot-interpreter plan section 6). PCAT_COMPAT: the dual 8259 is present (L4a).
fn madt(vcpus: usize, mailbox: Option<u64>) -> Vec<u8> {
    let mut m = [LAPIC_BASE.to_le_bytes(), 1u32.to_le_bytes()].concat();
    for v in 0..vcpus as u8 {
        m.extend([0, 8, v, v, 1, 0, 0, 0]);
    }
    m.extend([1, 12, IOAPIC_ID, 0]);
    m.extend(IOAPIC_BASE.to_le_bytes());
    m.extend(0u32.to_le_bytes());
    m.extend([2, 10, 0, 0]);
    m.extend(IRQ0_GSI.to_le_bytes());
    m.extend(0u16.to_le_bytes());
    m.extend([2, 10, 0, SCI_IRQ]);
    m.extend(u32::from(SCI_IRQ).to_le_bytes());
    m.extend(SCI_FLAGS.to_le_bytes());
    m.extend([4, 6, 0xff, 0, 0, 1]);
    if let Some(mailbox) = mailbox {
        // Version 1 (ACPI 6.6), 24 bytes: the ResetVector after the mailbox address.
        m.extend([0x10, 24, 1, 0, 0, 0, 0, 0]);
        m.extend(mailbox.to_le_bytes());
        m.extend(super::AP_RESET.to_le_bytes());
    }
    table(b"APIC", 6, &m)
}

/// Builds the tables for `vcpus` processors with the RSDP at `base`, each next table 64-byte aligned after it, then
/// the mailbox page. Addresses wrap rather than overflow; the loader refuses any blob outside the ACPI NVS range.
pub fn build(vcpus: usize, base: u64) -> Tables {
    build_with_virtio(vcpus, base, &[])
}

/// As [`build`], advertising exactly the enabled devices from the launch manifest.
pub fn build_with_virtio(vcpus: usize, base: u64, virtio: &[VirtioMmio]) -> Tables {
    build_with_devices(vcpus, base, virtio, &[])
}

/// As [`build_with_virtio`], plus the PCI functions as (slot, GSI): `\_SB.PCI0` with a `_PRT` entry for each (none
/// when `pci` is empty), forwarding the kernel boot's window. A device is listed once: as a virtio-MMIO device or as a function.
pub fn build_with_devices(
    vcpus: usize,
    base: u64,
    virtio: &[VirtioMmio],
    pci: &[(u8, u32)],
) -> Tables {
    let root = RootBridge {
        functions: pci,
        io_window: false,
        window: Window::KERNEL,
        high: Window64::above_ram(0),
    };
    build_tables(
        vcpus,
        base,
        virtio,
        (!pci.is_empty()).then_some(root),
        true,
        Board::default(),
    )
}

/// As [`build_with_devices`], with `\_SB.PCI0` when the launch has a bus (`pci`); with `mailbox` false, without the
/// multiprocessor wakeup structure and its mailbox page ([`Tables::mailbox`] 0): the OS then starts its other
/// processors with INIT and SIPI (boot-interpreter plan section 6). `board` names the optional platform devices the
/// DSDT lists ([`Board`]).
pub fn build_tables(
    vcpus: usize,
    base: u64,
    virtio: &[VirtioMmio],
    pci: Option<RootBridge>,
    mailbox: bool,
    board: Board,
) -> Tables {
    build_in(vcpus, base, virtio, pci, mailbox, board, false)
}

/// The tables of a firmware boot (OVMF plan P6), for QEMU's table loader ([`super::table_loader`]): built at base 0,
/// without the multiprocessor wakeup mailbox (the firmware parks its own APs; the OS starts them with INIT and SIPI) and
/// without virtio-MMIO devices (OVMF discovers virtio on PCI only), with `\_SB.PCI0` when the boot has a bus (`pci`),
/// whose `_CRS` forwards the bus's 32-bit memory window where the firmware places BARs ([`RootBridge::window`]:
/// `pci::chipset::window`'s, the bus's `pci::Bus::window`); `board` as in [`build_tables`]. The PS/2,
/// pvpanic, RTC and COM1 entries are those of a kernel boot. The root bridge's `_CRS` also declares the I/O space as
/// QEMU's i440FX does (WordIO 0000H-0CF7H and 0D00H-FFFFH), whether or not a function has an I/O BAR.
pub fn build_firmware(vcpus: usize, pci: Option<RootBridge>, board: Board) -> Tables {
    build_in(vcpus, 0, &[], pci, false, board, true)
}

/// [`build_firmware`]'s tables at `base` (the loader's replay test compares them where the loader puts them).
#[cfg(test)]
pub(crate) fn build_firmware_at(vcpus: usize, base: u64, pci: Option<RootBridge>, board: Board) -> Tables {
    build_in(vcpus, base, &[], pci, false, board, true)
}

fn build_in(
    vcpus: usize,
    base: u64,
    virtio: &[VirtioMmio],
    pci: Option<RootBridge>,
    mailbox: bool,
    board: Board,
    firmware: bool,
) -> Tables {
    assert!(
        (1..=254).contains(&vcpus),
        "xAPIC MADT entries hold APIC IDs below 255"
    );
    let next = |at: u64, len: usize, align: u64| {
        (at.wrapping_add(len as u64)).wrapping_add(align - 1) & !(align - 1)
    };
    let (rsdp, xsdt) = (base, next(base, 36, 64));
    let fadt_at = next(xsdt, HEADER + 16, 64);
    let facs_at = next(fadt_at, 276, 64);
    let dsdt_at = next(facs_at, 64, 64);
    let dsdt = dsdt(vcpus, virtio, pci, board, firmware);
    let madt_at = next(dsdt_at, dsdt.len(), 64);
    let madt_len = 44 + 8 * vcpus + 12 + 2 * 10 + 6 + if mailbox { 24 } else { 0 };
    let mailbox = mailbox.then(|| next(madt_at, madt_len, 4096));
    let madt = madt(vcpus, mailbox);
    debug_assert_eq!(madt.len(), madt_len);
    // RSDP (5.2.5.3, revision 2): no RSDT (RsdtAddress 0), the XSDT; checksum over 0..20, extended over all 36.
    let mut r = vec![0u8; 36];
    put(&mut r, 0, b"RSD PTR ");
    put(&mut r, 9, OEM_ID);
    r[15] = 2;
    put(&mut r, 20, &36u32.to_le_bytes());
    put(&mut r, 24, &xsdt.to_le_bytes());
    r[8] = checksum(&r[..20]);
    r[32] = checksum(&r);
    let xsdt_body = [fadt_at.to_le_bytes(), madt_at.to_le_bytes()].concat();
    let mut blobs = vec![
        (rsdp, r),
        (xsdt, table(b"XSDT", 1, &xsdt_body)),
        (fadt_at, fadt(facs_at, dsdt_at, board.ps2, firmware)),
        (facs_at, facs()),
        (dsdt_at, dsdt),
        (madt_at, madt),
    ];
    // The mailbox starts as Noop (all zero): written so the dump and the QEMU image carry it.
    blobs.extend(mailbox.map(|m| (m, vec![0u8; 4096])));
    Tables {
        rsdp,
        mailbox: mailbox.unwrap_or(0),
        blobs,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ACPI_NVS, E820_NVS, E820_RESERVED, Layout};
    use super::*;
    use natemu_abi::cpu::{Dynamic, cpuid};

    fn u32_at(b: &[u8], o: usize) -> u32 {
        u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
    }
    fn u64_at(b: &[u8], o: usize) -> u64 {
        u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
    }
    fn at(t: &Tables, gpa: u64) -> &[u8] {
        &t.blobs
            .iter()
            .find(|(a, _)| *a == gpa)
            .expect("a table at the pointer")
            .1
    }
    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |s, &x| s.wrapping_add(x))
    }

    /// Signatures, lengths, checksums and the pointer graph.
    #[test]
    fn checksums_lengths_pointers() {
        for n in 1..=4 {
            let t = build(n, ACPI_NVS.0);
            let r = at(&t, t.rsdp);
            assert_eq!(
                (&r[..8], r[15], u32_at(r, 16), u32_at(r, 20)),
                (&b"RSD PTR "[..], 2, 0, 36)
            );
            assert_eq!((sum(&r[..20]), sum(r)), (0, 0));
            for (gpa, b) in &t.blobs[1..6] {
                let len = if &b[..4] == b"FACS" {
                    64
                } else {
                    u32_at(b, 4) as usize
                };
                assert_eq!(len, b.len(), "{gpa:#x}");
                if &b[..4] != b"FACS" {
                    assert_eq!(sum(b), 0, "{}", String::from_utf8_lossy(&b[..4]));
                }
            }
            let x = at(&t, u64_at(r, 24));
            assert_eq!(&x[..4], b"XSDT");
            let (f, m) = (at(&t, u64_at(x, 36)), at(&t, u64_at(x, 44)));
            assert_eq!((&f[..4], f.len(), f[8], f[131]), (&b"FACP"[..], 276, 6, 5));
            assert_eq!((&m[..4], m[8]), (&b"APIC"[..], 6));
            assert_eq!(&at(&t, u32_at(f, 36).into())[..4], b"FACS");
            assert_eq!(
                u64_at(f, 132),
                0,
                "X_FIRMWARE_CTRL zero when FIRMWARE_CTRL is used"
            );
            assert_eq!(u64::from(u32_at(f, 40)), u64_at(f, 140));
            assert_eq!(&at(&t, u64_at(f, 140))[..4], b"DSDT");
            assert_eq!(t.mailbox % 4096, 0);
            assert!(
                t.blobs
                    .windows(2)
                    .all(|w| w[0].0 + w[0].1.len() as u64 <= w[1].0),
                "disjoint, in order"
            );
        }
    }

    /// MADT entries, read back by type.
    fn madt_entries(m: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut o = 44;
        while o < m.len() {
            out.push(&m[o..o + m[o + 1] as usize]);
            o += m[o + 1] as usize;
        }
        assert_eq!(o, m.len());
        out
    }

    /// MADT <-> CPUID <-> LAPIC model <-> DSDT processors <-> mailbox <-> e820 through the CPU-mask capacity.
    #[test]
    fn cross_agreement() {
        let map = Layout::DEFAULT.e820().unwrap();
        let kind = |a: u64, len: u64| {
            map.iter()
                .find(|e| e.addr <= a && a + len <= e.addr + e.size)
                .map(|e| e.kind)
        };
        for n in [1, 2, 3, 4, 10, 16, 17, 32, 64] {
            let t = build(n, ACPI_NVS.0);
            let x = at(&t, u64_at(at(&t, t.rsdp), 24));
            let (f, m) = (at(&t, u64_at(x, 36)), at(&t, u64_at(x, 44)));
            let e = madt_entries(m);
            // LAPIC address = IA32_APIC_BASE's reset base (X3); IDs = CPUID's initial and x2APIC IDs per vCPU.
            assert_eq!(
                u64::from(u32_at(m, 36)),
                natemu_abi::cpu_profile::APIC_BASE_BSP_RESET & !0xfff
            );
            let lapics: Vec<_> = e
                .iter()
                .filter(|s| s[0] == 0)
                .map(|s| (s[2], s[3], u32_at(s, 4)))
                .collect();
            assert_eq!(lapics.len(), n);
            for (v, &(uid, id, flags)) in lapics.iter().enumerate() {
                let d = Dynamic {
                    vcpus: n as u64,
                    vcpu: v as u64,
                    cr4: 0,
                    apic_base: 0xfee0_0800,
                    misc_enable: 0,
                    xcr0: 1,
                };
                assert_eq!(u32::from(id), cpuid(1, 0, &d)[1] >> 24);
                assert_eq!(u32::from(id), cpuid(0xb, 0, &d)[3]);
                assert_eq!(
                    cpuid(1, 0, &d)[1] >> 16 & 0xff,
                    n as u32,
                    "logical processor count"
                );
                assert_eq!((uid, flags), (v as u8, 1));
                assert_ne!(
                    cpuid(1, 0, &d)[2] & 1 << 21,
                    0,
                    "x2APIC advertised; IDs < 255 use xAPIC entries"
                );
            }
            // The DSDT's processors: one ACPI0007 device per MADT UID, in order.
            let d = at(&t, u64_at(f, 140));
            for v in 0..n {
                let dev = [
                    &b"\x08_HID\x0dACPI0007\x00\x08_UID"[..],
                    &aml::integer(v as u64),
                ]
                .concat();
                assert!(d.windows(dev.len()).any(|w| w == dev), "processor {v}");
            }
            assert_eq!(d.windows(4).filter(|w| w == b"ACPI").count(), n);
            // IOAPIC, IRQ0 override, LINT1 NMI, mailbox.
            let io: Vec<_> = e.iter().filter(|s| s[0] == 1).collect();
            assert_eq!(
                (io.len(), io[0][2], u32_at(io[0], 4), u32_at(io[0], 8)),
                (1, IOAPIC_ID, IOAPIC_BASE, 0)
            );
            let iso: Vec<_> = e
                .iter()
                .filter(|s| s[0] == 2)
                .map(|s| (s[2], s[3], u32_at(s, 4), s[8]))
                .collect();
            assert_eq!(
                iso,
                [(0, 0, 2, 0), (0, 9, 9, 0x0d)],
                "IRQ0 -> GSI2 and the SCI, level/high"
            );
            assert_eq!(
                e.iter()
                    .filter(|s| s[0] == 4)
                    .map(|s| s.to_vec())
                    .collect::<Vec<_>>(),
                [vec![4, 6, 0xff, 0, 0, 1]]
            );
            let wake: Vec<_> = e.iter().filter(|s| s[0] == 0x10).collect();
            assert_eq!(
                (wake.len(), wake[0].len(), u64_at(wake[0], 8)),
                (1, 24, t.mailbox)
            );
            assert_eq!(&wake[0][2..8], &[1, 0, 0, 0, 0, 0], "mailbox version 1");
            assert_eq!(u64_at(wake[0], 16), super::super::AP_RESET, "the reset vector");
            // e820: every blob (tables and mailbox) in the ACPI NVS extent; the APICs in the reserved aperture.
            for (gpa, b) in &t.blobs {
                assert_eq!(kind(*gpa, b.len() as u64), Some(E820_NVS), "{gpa:#x}");
                assert!(ACPI_NVS.0 <= *gpa && gpa + b.len() as u64 <= ACPI_NVS.1);
            }
            assert_eq!(kind(LAPIC_BASE.into(), 4096), Some(E820_RESERVED));
            assert_eq!(kind(IOAPIC_BASE.into(), 4096), Some(E820_RESERVED));
            // FADT <-> the device set.
            assert_eq!(
                (
                    u16::from_le_bytes([f[46], f[47]]),
                    u32_at(f, 56),
                    u32_at(f, 64),
                    u32_at(f, 76)
                ),
                (9, 0xb000, 0xb004, 0xb008)
            );
            assert_eq!(
                (
                    u64_at(f, 152),
                    u64_at(f, 176),
                    u64_at(f, 212),
                    u64_at(f, 120),
                    f[128]
                ),
                (0xb000, 0xb004, 0xb008, 0xb040, 6)
            );
            assert_eq!(
                (u32_at(f, 48), u32_at(f, 80), u32_at(f, 84), f[92]),
                (0, 0, 0, 0),
                "no SMI command, no GPE blocks"
            );
            assert_eq!(
                (u32_at(f, 112), f[44]),
                (0x80a5 & !(1 << 7) | 1 << 10, 1),
                "QEMU's flags less RTC_S4, plus RESET_REG_SUP"
            );
            let rtc = [
                &b"RTC_\x08_HID"[..],
                &aml::eisa_id("PNP0B00"),
                b"\x08_CRS\x11\x10\x0a\x0d\x47\x01\x70\x00\x70\x00\x01\x02\x22\x00\x01",
            ]
            .concat();
            assert!(
                d.windows(rtc.len()).any(|w| w == rtc),
                "RTC: 0x70 length 2, IRQ 8"
            );
        }
    }

    /// Without the mailbox: the same tables at the same addresses, the MADT 16 bytes shorter with no wakeup structure
    /// (every other entry as with it), and no mailbox page.
    #[test]
    fn tables_without_the_mailbox() {
        for n in [1, 2, 4, 64] {
            let (with, without) = (
                build_tables(n, ACPI_NVS.0, &[], None, true, Board::default()),
                build_tables(n, ACPI_NVS.0, &[], None, false, Board::default()),
            );
            assert_eq!((without.mailbox, without.rsdp), (0, with.rsdp));
            assert_eq!(without.blobs.len() + 1, with.blobs.len());
            for ((a, x), (b, y)) in without.blobs.iter().zip(&with.blobs) {
                assert_eq!(a, b);
                if &x[..4] != b"APIC" {
                    assert_eq!(x, y);
                }
            }
            assert_eq!(with.blobs.last().unwrap(), &(with.mailbox, vec![0; 4096]));
            let madt = |t: &Tables| {
                let x = at(t, u64_at(at(t, t.rsdp), 24));
                at(t, u64_at(x, 44)).to_vec()
            };
            let (m, m0) = (madt(&without), madt(&with));
            assert_eq!((u32_at(&m, 4) as usize, m.len() + 24), (m.len(), m0.len()));
            assert_eq!(checksum(&m), 0);
            let (e, e0) = (madt_entries(&m), madt_entries(&m0));
            assert!(e.iter().all(|s| s[0] != 0x10));
            assert_eq!(
                e,
                e0.into_iter()
                    .filter(|s| s[0] != 0x10)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// `\_SB.PCI0`'s `_CRS` (the ASL is in `pci0`), as the descriptor bytes.
    const PCI0_CRS: [u8; 98] = [
        // WordBusNumber: producer, min/max fixed, bus 0..0, length 1
        0x88, 0x0d, 0x00, 0x02, 0x0c, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, //
        // IO (Decode16, 0xCF8, 0xCF8, 1, 8)
        0x47, 0x01, 0xf8, 0x0c, 0xf8, 0x0c, 0x01, 0x08, //
        // DWordMemory: producer, min/max fixed, non-cacheable, read-write, 0xE0000000..0xEFFFFFFF, length 0x10000000
        0x87, 0x17, 0x00, 0x00, 0x0c, 0x01, 0, 0, 0, 0, 0x00, 0x00, 0x00, 0xe0, 0xff, 0xff, 0xff,
        0xef, 0, 0, 0, 0, 0x00, 0x00, 0x00, 0x10, //
        // QWordMemory: producer, min/max fixed, cacheable, read-write, 0x800000000..0xFFFFFFFFF, length 0x800000000
        0x8a, 0x2b, 0x00, 0x00, 0x0c, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, //
        0, 0, 0, 0, 8, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0, //
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, //
        0x79, 0x00,
    ];
    /// `Name (_CRS, Buffer (98) { PCI0_CRS })`: two-byte PkgLength 66H (46H, 06H), then BytePrefix 98.
    const CRS_NAME: &[u8] = b"\x08_CRS\x11\x46\x06\x0a\x62";
    fn dsdt_of(t: &Tables) -> &[u8] {
        t.blobs
            .iter()
            .map(|(_, b)| &b[..])
            .find(|b| &b[..4] == b"DSDT")
            .unwrap()
    }
    fn has(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }
    fn count(hay: &[u8], needle: &[u8]) -> usize {
        hay.windows(needle.len()).filter(|w| *w == needle).count()
    }
    /// One `_PRT` entry: Package (4) { (slot << 16) | 0xFFFF, 0, 0, gsi }.
    fn prt_entry(slot: u8, gsi: u8) -> Vec<u8> {
        let a = (u32::from(slot) << 16 | 0xffff).to_le_bytes();
        [&[0x12, 0x0b, 0x04, 0x0c][..], &a, &[0, 0, 0x0a, gsi]].concat()
    }

    #[test]
    fn pci_dsdt_has_pci0_and_no_virtio_mmio_devices() {
        use crate::virtio::{BLOCK_RESOURCE, NET_RESOURCE, RNG_RESOURCE};
        let none = build_with_virtio(1, ACPI_NVS.0, &[]);
        assert!(!has(dsdt_of(&none), b"PCI0"), "no PCI0 without functions");
        let pci = [(1, 16), (2, 17), (3, 18)];
        let t = build_with_devices(1, ACPI_NVS.0, &[], &pci);
        let d = dsdt_of(&t);
        assert_eq!(sum(d), 0);
        assert_eq!(u32_at(d, 4) as usize, d.len());
        assert_eq!(count(d, b"PCI0"), 1);
        assert!(has(
            d,
            &[&b"\x08_HID"[..], &aml::eisa_id("PNP0A03")].concat()
        ));
        assert!(
            has(d, &[CRS_NAME, &PCI0_CRS].concat()),
            "_CRS"
        );
        assert!(!has(d, b"LNRO0005"), "no virtio-MMIO device");
        for r in [BLOCK_RESOURCE, NET_RESOURCE, RNG_RESOURCE] {
            assert!(!has(d, &r.base.to_le_bytes()));
        }
        // FADT is the same with and without PCI.
        let fadt = |t: &Tables| {
            t.blobs
                .iter()
                .find(|(_, b)| &b[..4] == b"FACP")
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(fadt(&t), fadt(&none));
    }

    #[test]
    fn pci_prt_routes_each_slot_to_its_gsi() {
        let pci = [(1, 16), (2, 17), (3, 18)];
        let t = build_with_devices(2, ACPI_NVS.0, &[], &pci);
        let entries: Vec<u8> = pci
            .iter()
            .flat_map(|&(s, g)| prt_entry(s, g as u8))
            .collect();
        let prt = aml::package_op(&[0x12], &[&[3u8][..], &entries].concat());
        assert!(has(dsdt_of(&t), &[&b"\x08_PRT"[..], &prt].concat()));
        // One slot: one entry, the slot in the address's high word, INTA# (0), hardwired source (0), the GSI.
        let t = build_with_devices(1, ACPI_NVS.0, &[], &[(2, 17)]);
        assert!(has(dsdt_of(&t), &prt_entry(2, 17)));
        assert_eq!(count(dsdt_of(&t), &[0x12, 0x0b, 0x04]), 1);
    }

    #[test]
    fn mixed_tables_list_each_device_once() {
        use crate::virtio::NET_RESOURCE;
        let t = build_with_devices(1, ACPI_NVS.0, &[NET_RESOURCE], &[(1, 16)]);
        let d = dsdt_of(&t);
        assert_eq!(count(d, b"LNRO0005"), 1, "the network device on MMIO");
        assert!(has(d, &NET_RESOURCE.base.to_le_bytes()));
        assert_eq!(count(d, &[0x12, 0x0b, 0x04]), 1, "the disk once, in _PRT");
        assert!(has(d, &prt_entry(1, 16)));
        assert!(!has(d, &prt_entry(2, 17)));
        // The PCI device's base and GSI do not appear as an MMIO device: its GSI (16) is not in the one
        // ExtendedInterrupt descriptor (the network device's 17).
        assert!(!has(d, &crate::virtio::BLOCK_RESOURCE.base.to_le_bytes()));
        assert!(has(d, &[0x89, 6, 0, 1, 1, 17, 0, 0, 0]));
        assert!(!has(d, &[0x89, 6, 0, 1, 1, 16, 0, 0, 0]));
    }

    /// Firmware-boot tables: at base 0, no mailbox (the MADT without the wakeup structure), the root bridge's `_CRS`
    /// with the given window in place of the fixed one, everything else byte for byte the kernel boot's tables without
    /// the mailbox.
    #[test]
    fn firmware_tables_take_the_window() {
        let functions = [(2, 10), (3, 11)];
        let root = |window| RootBridge {
            functions: &functions,
            io_window: false,
            window,
            high: Window64::above_ram(0),
        };
        let board = Board {
            pvpanic: true,
            ps2: true,
        };
        let kernel = build_tables(4, 0, &[], Some(root(Window::KERNEL)), false, board);
        let windows = [(0xC000_0000, 0xFC00_0000), (0x8000_0000, 0xFC00_0000), (0xE000_0000, 0xF000_0000)];
        for window in windows.map(|(start, end)| Window::new(start, end).unwrap()) {
            let t = build_firmware(4, Some(root(window)), board);
            assert_eq!((t.rsdp, t.mailbox), (0, 0));
            assert_eq!(t.blobs.len(), 6, "no mailbox page");
            let d = dsdt_of(&t);
            assert_eq!(sum(d), 0);
            let mut crs = PCI0_CRS;
            for (i, v) in [window.start(), window.end() - 1, 0, window.len() as u32].iter().enumerate() {
                put(&mut crs, 34 + 4 * i, &v.to_le_bytes());
            }
            let crs = [&crs[..24], &FIRMWARE_IO_CRS[..], &FIRMWARE_VGA_CRS[..], &crs[24..]].concat();
            assert!(has(d, &crs), "_CRS with {window:x?}");
            assert!(!has(d, &PCI0_CRS), "not the kernel boot's _CRS");
            for ((a, x), (b, y)) in t.blobs.iter().zip(&kernel.blobs) {
                // the tables after the DSDT sit further on by the I/O descriptors' length
                assert_eq!(a == b, &x[..4] != b"APIC", "{}", String::from_utf8_lossy(&x[..4]));
                // the XSDT and FADT hold the tables' addresses, which move with the DSDT's length
                if ![&b"DSDT"[..], b"XSDT", b"FACP"].contains(&&x[..4]) {
                    assert_eq!(x, y, "{}", String::from_utf8_lossy(&x[..4]));
                }
            }
            let m = &t.blobs.iter().find(|(_, b)| &b[..4] == b"APIC").unwrap().1;
            assert!(madt_entries(m).iter().all(|e| e[0] != 0x10), "no wakeup structure");
        }
        // with the kernel boot's window the tables differ in the DSDT only (the I/O ranges)
        let same = build_firmware(4, Some(root(Window::KERNEL)), board).blobs;
        for ((_, a), (_, b)) in same.iter().zip(&kernel.blobs) {
            // the DSDT's content and the XSDT's pointer to the MADT, which sits further on
            let moved = [&b"DSDT"[..], b"XSDT", b"FACP"].contains(&&a[..4]);
            assert_eq!(a == b, !moved, "{}", String::from_utf8_lossy(&a[..4]));
        }
        // the FADT differs in the access sizes of X_PM1a_EVT_BLK, X_PM1a_CNT_BLK and X_PM_TMR_BLK only (word, word, dword), which
        // Windows' HAL requires (bugcheck 0x5C otherwise), and the checksum
        let fadt = |t: &[(u64, Vec<u8>)]| t.iter().find(|(_, b)| &b[..4] == b"FACP").unwrap().1.clone();
        let (f, k) = (fadt(&same), fadt(&kernel.blobs));
        let diff: Vec<usize> = (0..f.len()).filter(|&i| f[i] != k[i]).collect();
        assert_eq!(diff, [9, 148 + 3, 172 + 3, 208 + 3], "FADT bytes that differ (checksum, then the three GAS access sizes)");
        assert_eq!((f[151], f[175], f[211]), (2, 2, 3));
    }

    /// The two WordIO descriptors of a firmware boot (ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange):
    /// 0000H-0CF7H and 0D00H-FFFFH, QEMU's i440FX `_CRS` (the configuration ports sit between them, as consumed).
    const FIRMWARE_IO_CRS: [u8; 32] = [
        0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03, 0, 0, 0x00, 0x00, 0xf7, 0x0c, 0, 0, 0xf8, 0x0c, //
        0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03, 0, 0, 0x00, 0x0d, 0xff, 0xff, 0, 0, 0x00, 0xf3,
    ];
    /// Legacy VGA memory aperture `0xA0000..=0xBFFFF` declared in a firmware boot's `PCI0._CRS` (as QEMU's i440FX).
    const FIRMWARE_VGA_CRS: [u8; 26] = [
        0x87, 0x17, 0x00, 0x00, 0x0c, 0x03, //
        0, 0, 0, 0, // granularity
        0x00, 0x00, 0x0a, 0x00, // min 0xA0000
        0xff, 0xff, 0x0b, 0x00, // max 0xBFFFF
        0, 0, 0, 0, // translation
        0x00, 0x00, 0x02, 0x00, // len 0x20000
    ];

    /// A firmware boot declares them without any I/O BAR (the PM block at B000H is fixed), a kernel boot does not.
    #[test]
    fn firmware_root_bridge_declares_the_io_space() {
        let board = Board::default();
        for io_window in [false, true] {
            let root = RootBridge {
                functions: &[(1, 16)],
                io_window,
                window: Window::KERNEL,
                high: Window64::above_ram(0),
            };
            let t = build_firmware(1, Some(root), board);
            let d = dsdt_of(&t);
            assert!(has(d, &FIRMWARE_IO_CRS), "{io_window}");
            assert_eq!(count(d, &IO_WINDOW_CRS[..6]), 2, "two WordIO descriptors, not the C000H window");
            assert!(!has(d, &IO_WINDOW_CRS));
            // B000H-B03FH lies inside the second range
            assert!(0x0d00 <= PM_BASE && u32::from(PM_BASE) + 0x3f <= 0xffff);
            let k = build_tables(1, ACPI_NVS.0, &[], Some(root), false, board);
            assert_eq!(count(dsdt_of(&k), &IO_WINDOW_CRS[..6]), usize::from(io_window));
        }
    }

    #[test]
    fn firmware_dsdt_nests_isa_devices_under_pci0() {
        let root = RootBridge {
            functions: &[(2, 17)],
            io_window: false,
            window: Window::KERNEL,
            high: Window64::above_ram(0),
        };
        let board = Board {
            pvpanic: true,
            ps2: true,
        };
        let fw = build_firmware(1, Some(root), board);
        let fw_dsdt = dsdt_of(&fw);
        let kern = build_tables(1, ACPI_NVS.0, &[], Some(root), false, board);
        let kern_dsdt = dsdt_of(&kern);
        assert!(has(fw_dsdt, b"ISA_\x08_ADR\x0c\x00\x00\x01\x00"));
        assert!(!has(kern_dsdt, b"ISA_"));
        let pci0_pos = fw_dsdt.windows(4).position(|w| w == b"PCI0").unwrap();
        let isa_pos = fw_dsdt.windows(4).position(|w| w == b"ISA_").unwrap();
        let c000_pos = fw_dsdt.windows(4).position(|w| w == b"C000").unwrap();
        assert!(pci0_pos < isa_pos && isa_pos < c000_pos);
        let kern_pci0_pos = kern_dsdt.windows(4).position(|w| w == b"PCI0").unwrap();
        for dev in [b"COM1", b"RTC_", b"PEVT", b"KBD_", b"MOU_"] {
            let pos = fw_dsdt.windows(4).position(|w| w == dev).unwrap();
            assert!(isa_pos < pos && pos < c000_pos, "{dev:?} must sit inside ISA_");
            let kpos = kern_dsdt.windows(4).position(|w| w == dev).unwrap();
            assert!(kpos < kern_pci0_pos, "{dev:?} must sit before PCI0 in kernel DSDT");
        }
    }

    /// WordIO (ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange, 0, 0xC000, 0xFFFF, 0, 0x4000), as iasl
    /// encodes it (ACPI 6.5 6.4.3.5.3).
    const IO_WINDOW_CRS: [u8; 16] = [
        0x88, 0x0d, 0x00, 0x01, 0x0c, 0x03, 0, 0, 0x00, 0xc0, 0xff, 0xff, 0, 0, 0x00, 0x40,
    ];

    #[test]
    fn pci0_crs_has_io_window_with_io_bars() {
        // after the configuration ports' IO descriptor, before the memory window
        let crs = [&PCI0_CRS[..24], &IO_WINDOW_CRS, &PCI0_CRS[24..]].concat();
        let named = [&b"\x08_CRS\x11\x46\x07\x0a\x72"[..], &crs].concat();
        for functions in [&[][..], &[(1, 16), (4, 19)]] {
            let root = RootBridge {
                functions,
                io_window: true,
                window: Window::KERNEL,
                high: Window64::above_ram(0),
            };
            let t = build_tables(1, ACPI_NVS.0, &[], Some(root), true, Board::default());
            let d = dsdt_of(&t);
            assert_eq!(sum(d), 0);
            assert_eq!(count(d, b"PCI0"), 1, "a bus without INTx functions has PCI0 too");
            assert!(has(d, &named), "_CRS with the I/O window: {functions:?}");
            assert_eq!(count(d, &IO_WINDOW_CRS[..6]), 1);
            for &(slot, gsi) in functions {
                assert!(has(d, &prt_entry(slot, gsi as u8)));
            }
            assert_eq!(count(d, &[0x12, 0x0b, 0x04]), functions.len());
        }
    }

    #[test]
    fn pci0_crs_unchanged_without_io_bars() {
        for functions in [&[(1, 16), (2, 17), (3, 18)][..], &[(4, 16)]] {
            let root = RootBridge {
                functions,
                io_window: false,
                window: Window::KERNEL,
                high: Window64::above_ram(0),
            };
            let t = build_tables(2, ACPI_NVS.0, &[], Some(root), true, Board::default());
            let d = dsdt_of(&t);
            assert!(has(d, &[CRS_NAME, &PCI0_CRS].concat()));
            assert!(!has(d, &IO_WINDOW_CRS[..6]), "no WordIO descriptor");
            assert_eq!(
                t.blobs,
                build_with_devices(2, ACPI_NVS.0, &[], functions).blobs
            );
        }
        // no bus: no PCI0, and the tables of a launch without functions
        let t = build_tables(1, ACPI_NVS.0, &[], None, true, Board::default());
        assert!(!has(dsdt_of(&t), b"PCI0"));
        assert_eq!(t.blobs, build_with_devices(1, ACPI_NVS.0, &[], &[]).blobs);
    }

    /// A firmware boot's window (OVMF's at 3 and at 2 GiB of low RAM) in the root bridge's DWordMemory: its start,
    /// its last byte and its length, the rest of `_CRS` as the kernel window's. The kernel window's bytes are
    /// [`PCI0_CRS`]'s.
    #[test]
    fn pci0_crs_declares_the_boot_window() {
        let dword = |w: Window| {
            let mut d = PCI0_CRS[24..50].to_vec();
            for (at, v) in [(10, w.start()), (14, w.end() - 1), (22, w.end() - w.start())] {
                d[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            d
        };
        assert_eq!(dword(Window::KERNEL), PCI0_CRS[24..50]);
        let gib = 1u64 << 30;
        for (low_end, start, len) in [(3 * gib, 0xc000_0000u32, 0x3c00_0000u32), (2 * gib, 0x8000_0000, 0x7c00_0000)] {
            let window = crate::pci::chipset::window(low_end).unwrap();
            assert_eq!((window.start(), window.end()), (start, 0xfc00_0000));
            let root = RootBridge { functions: &[(1, 16)], io_window: false, window, high: Window64::above_ram(0) };
            let t = build_tables(1, ACPI_NVS.0, &[], Some(root), true, Board::default());
            let d = dsdt_of(&t);
            assert_eq!(sum(d), 0);
            let crs = [&PCI0_CRS[..24], &dword(window), &PCI0_CRS[50..]].concat();
            assert!(has(d, &[CRS_NAME, &crs].concat()), "{window:x?}");
            assert_eq!(dword(window)[22..26], len.to_le_bytes());
            assert!(!has(d, &PCI0_CRS[24..50]), "not the kernel window");
        }
        // The 64-bit window in the QWordMemory (PCI0_CRS[50..96]): 32 GiB from 32 GiB above, 64 GiB with 32 GiB of RAM.
        let qword = &PCI0_CRS[50..96];
        assert_eq!(qword[14..22], (32 * gib).to_le_bytes());
        assert_eq!(qword[22..30], (64 * gib - 1).to_le_bytes());
        assert_eq!(qword[38..46], Window64::SIZE.to_le_bytes());
        let high = Window64::above_ram(36 * gib);
        let root = RootBridge { functions: &[(1, 16)], io_window: false, window: Window::KERNEL, high };
        let t = build_tables(1, ACPI_NVS.0, &[], Some(root), true, Board::default());
        let mut crs = PCI0_CRS;
        put(&mut crs, 50 + 14, &(64 * gib).to_le_bytes());
        put(&mut crs, 50 + 22, &(96 * gib - 1).to_le_bytes());
        assert!(has(dsdt_of(&t), &[CRS_NAME, &crs].concat()), "the 64-bit window at 64 GiB");
    }

    /// FNV-1a 64 (fixed, so the digests below are stable across runs and toolchains).
    fn fnv(parts: impl IntoIterator<Item = u8>) -> u64 {
        parts.into_iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        })
    }
    /// The default launch is unchanged: digests of every blob (address and bytes) `build_with_virtio` returns, and of
    /// the E820 maps, recorded on the tree before the PCI work (dcffe4b's tables).
    #[test]
    fn default_tables_and_map_are_unchanged() {
        use crate::virtio::{BLOCK_RESOURCE, NET_RESOURCE, RNG_RESOURCE};
        let manifests: [&[VirtioMmio]; 3] = [
            &[],
            &[RNG_RESOURCE],
            &[BLOCK_RESOURCE, NET_RESOURCE, RNG_RESOURCE],
        ];
        let mut got = Vec::new();
        let digest = |t: &Tables| {
            fnv(t.blobs.iter().flat_map(|(a, b)| {
                a.to_le_bytes().into_iter().chain(b.iter().copied())
            }))
        };
        for vcpus in [1, 4] {
            for m in manifests {
                let t = build_with_virtio(vcpus, ACPI_NVS.0, m);
                got.push(digest(&t));
                // The board without its optional devices builds the same tables.
                let board = build_tables(vcpus, ACPI_NVS.0, m, None, true, Board::default());
                assert_eq!(digest(&board), digest(&t));
                assert_eq!(board.blobs, t.blobs);
            }
        }
        let map = |l: Layout| {
            fnv(l.e820().unwrap().iter().flat_map(|e| {
                [e.addr, e.size, e.kind.into()]
                    .into_iter()
                    .flat_map(u64::to_le_bytes)
            }))
        };
        got.push(map(Layout::DEFAULT));
        got.push(map(Layout {
            low_end: 1 << 30,
            high: 2 << 30,
            pci: false,
        }));
        if got != DIGESTS {
            eprintln!("NATEMU-REPIN DIGESTS {got:?}"); // (the values to pin, when the change is intended)
        }
        assert_eq!(got, DIGESTS);
    }
    const DIGESTS: [u64; 8] = [
        13821628437927992522,
        18243817033286331741,
        7486039430403762193,
        16541631566896494581,
        11688079508673579061,
        16648615143367018618,
        11904427970829829364,
        10577683458271288932,
    ];

    /// pvpanic (platform-devices plan): `Device (PEVT)` with `_HID` "QEMU0001", `_CRS` IO (Decode16, 0x505, 0x505, 1, 1)
    /// and `_STA` 0x0F, in the DSDT only with `Board::pvpanic`; every other table as without it.
    #[test]
    fn dsdt_lists_pvpanic_when_enabled() {
        let hid = b"\x08_HID\x0dQEMU0001\x00";
        let io = [0x47, 0x01, 0x05, 0x05, 0x05, 0x05, 0x01, 0x01];
        let crs = [&b"\x08_CRS\x11\x0d\x0a\x0a"[..], &io, &[0x79, 0x00]].concat();
        let sta = b"\x08_STA\x0a\x0f";
        let on = Board {
            pvpanic: true,
            ..Board::default()
        };
        for n in [1, 4] {
            let (off, with) = (
                build_tables(n, ACPI_NVS.0, &[], None, true, Board::default()),
                build_tables(n, ACPI_NVS.0, &[], None, true, on),
            );
            let (d0, d) = (dsdt_of(&off), dsdt_of(&with));
            assert!(!has(d0, b"QEMU0001") && !has(d0, b"PEVT") && !has(d0, &io));
            assert_eq!((count(d, b"PEVT"), count(d, hid), count(d, &io)), (1, 1, 1));
            let dev = [&b"PEVT"[..], hid, &crs, sta].concat();
            assert!(has(d, &dev), "PEVT: _HID, _CRS, _STA");
            assert_eq!((sum(d), u32_at(d, 4) as usize), (0, d.len()));
            // The same tables otherwise (the MADT may move after the longer DSDT, so the XSDT's pointer to it is not
            // compared), the DSDT at the same address.
            assert_eq!(off.blobs.len(), with.blobs.len());
            for ((a, x), (b, y)) in off.blobs.iter().zip(&with.blobs) {
                match &x[..4] {
                    b"DSDT" => assert_eq!(a, b),
                    b"XSDT" => assert_eq!((a, x.len(), &x[36..44]), (b, y.len(), &y[36..44])),
                    _ => assert_eq!(x, y, "{}", String::from_utf8_lossy(&x[..4])),
                }
            }
        }
    }

    /// PS/2 (platform-devices plan Task 4): `Device (KBD)` with `_HID` PNP0303 and `_CRS` IO (Decode16, 0x60, 0x60, 1,
    /// 1), IO (Decode16, 0x64, 0x64, 1, 1), IRQNoFlags () {1}, and `Device (MOU)` with `_HID` PNP0F13 and `_CRS`
    /// IRQNoFlags () {12}, in the DSDT only with `Board::ps2`; the FADT's IAPC_BOOT_ARCH is then 0x0007 (the 8042 bit),
    /// else 0x0005. Every other table as without it.
    #[test]
    fn dsdt_lists_ps2_and_iapc_has_8042() {
        let kbd_crs = [
            0x47, 1, 0x60, 0, 0x60, 0, 1, 1, 0x47, 1, 0x64, 0, 0x64, 0, 1, 1, 0x22, 0x02, 0x00, 0x79, 0x00,
        ];
        let mou_crs = [0x22, 0x00, 0x10, 0x79, 0x00];
        let (pnp0303, pnp0f13) = (aml::eisa_id("PNP0303"), aml::eisa_id("PNP0F13"));
        let kbd = [&b"KBD_\x08_HID"[..], &pnp0303, b"\x08_CRS\x11\x18\x0a\x15", &kbd_crs].concat();
        let mou = [&b"MOU_\x08_HID"[..], &pnp0f13, b"\x08_CRS\x11\x08\x0a\x05", &mou_crs].concat();
        let fadt_of = |t: &Tables| -> Vec<u8> {
            t.blobs.iter().map(|(_, b)| b.clone()).find(|b| &b[..4] == b"FACP").unwrap()
        };
        let on = Board {
            ps2: true,
            ..Board::default()
        };
        for n in [1, 4] {
            let (off, with) = (
                build_tables(n, ACPI_NVS.0, &[], None, true, Board::default()),
                build_tables(n, ACPI_NVS.0, &[], None, true, on),
            );
            let (d0, d) = (dsdt_of(&off), dsdt_of(&with));
            for absent in [&b"KBD_"[..], b"MOU_", &pnp0303, &pnp0f13] {
                assert!(!has(d0, absent), "{absent:x?} without PS/2");
            }
            assert_eq!((count(d, b"KBD_"), count(d, b"MOU_")), (1, 1));
            assert!(has(d, &kbd), "KBD: _HID, _CRS");
            assert!(has(d, &mou), "MOU: _HID, _CRS");
            assert_eq!((sum(d), u32_at(d, 4) as usize), (0, d.len()));
            let (f0, f) = (fadt_of(&off), fadt_of(&with));
            assert_eq!(u16::from_le_bytes([f0[109], f0[110]]), 0x0005);
            assert_eq!(u16::from_le_bytes([f[109], f[110]]), 0x0007);
            assert_eq!(sum(&f), 0);
            // The same tables otherwise: the FADT but for IAPC_BOOT_ARCH and its checksum, the DSDT at the same address
            // (the MADT may move after the longer DSDT, so the XSDT's pointer to it is not compared).
            assert_eq!(off.blobs.len(), with.blobs.len());
            for ((a, x), (b, y)) in off.blobs.iter().zip(&with.blobs) {
                let masked = |t: &[u8]| -> Vec<u8> {
                    let mut t = t.to_vec();
                    (t[9], t[109]) = (0, 0);
                    t
                };
                match &x[..4] {
                    b"DSDT" => assert_eq!(a, b),
                    b"XSDT" => assert_eq!((a, x.len(), &x[36..44]), (b, y.len(), &y[36..44])),
                    b"FACP" => assert_eq!((a, masked(x)), (b, masked(y))),
                    _ => assert_eq!(x, y, "{}", String::from_utf8_lossy(&x[..4])),
                }
            }
        }
    }

    /// AML encodings with known iasl outputs.
    #[test]
    fn aml_encodings() {
        assert_eq!(aml::eisa_id("PNP0501"), [0x0c, 0x41, 0xd0, 0x05, 0x01]);
        assert_eq!(aml::package(&[0, 0, 0, 0]), [0x12, 0x06, 0x04, 0, 0, 0, 0]);
        let long = aml::buffer(&[0u8; 100]);
        assert_eq!(
            &long[..4],
            &[0x11, 0x40 | (100 + 2 + 2) & 0xf, (100 + 2 + 2) >> 4, 0x0a]
        );
        assert_eq!(aml::integer(0x3f8), [0x0b, 0xf8, 0x03]);
    }
}
