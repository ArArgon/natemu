//! The machine type's part of the bus, for the one machine type natemu has (QEMU's `pc`, i440FX): the host bridge's
//! identity at 00:00.0 ([`HostBridge`], every boot kind; OVMF picks its chipset path from it) and, in firmware boots,
//! the chipset functions firmware reads, config space only, the PIIX3 ISA bridge (00:01.0) and PIIX4 power management
//! function (00:01.3) at [`SLOT`], PIIX3's reset control register at port CF9H, and the 32-bit PCI window OVMF assigns
//! BARs in on this machine ([`window`]). Every i440FX constant is here, so another machine type (Q35) is a module of its
//! own beside it. QEMU's devices are the behaviour reference for the identities (no code copied);
//! OVMF's reads are the specification of what must be there (`PlatformInitLib/Platform.c`, `PlatformInitLib/MemDetect.c`,
//! `AcpiTimerLib/BaseRomAcpiTimerLib.c`, `ResetSystemLib.c`).
//!
//! **ISA bridge**: 8086H:7000H, class 0601H, header type 80H (the bus sets the multi-function bit of function 0 of a slot
//! with other functions, so `config_read` here shows 00H and the guest 80H), Command 0007H (I/O, memory, bus master, as
//! the chip resets). Registers 40H-FFH are stored and otherwise ignored; the PIRQ routing registers 60H-63H reset to 80H
//! (routing disabled): natemu's interrupt routing is its own (`_PRT`), not the PIIX3 links. No BARs.
//!
//! **PM function**: 8086H:7113H, revision 03H (QEMU's; below 3 Linux's acpi_pm clocksource calls the PIIX4 PM timer buggy), class 0680H, Command 0001H. Register 40H (PMBA) reads B001H and register 80H
//! (PMREGMISC) has bit 0 (PMIOSE) set, which is what makes OVMF's PEI skip programming them and read the PM timer at
//! B008H, natemu's. Natemu's PM block does not move, so writes to the dwords at 40H and 80H are dropped (a deviation
//! from the chip, whose PMBA and PMIOSE the guest can change). The other registers are stored and ignored. No BARs.
//!
//! **CF9H** (PIIX3's RCR): bits 3:1 are stored and read back; a write with bit 2 (RCPU) set requests the reset power
//! state, ending the run exactly as port 64H's FEH does. OVMF writes 06H here, then falls back to 64H. The register lies
//! inside the configuration ports (0xCF8..0xD00), so the bus routes byte accesses at CF9H to it ([`Bus::reset_control`]).
//!
//! The 64-bit window OVMF assigns 64-bit BARs in is not the machine type's: OVMF computes it the same way on both
//! chipsets from the RAM end and the aperture size natemu sends, and natemu uses the same rule in every boot
//! (`platform::Window64::above_ram`).
use super::configuration::{PciBridgeSubclass, PciClassCode, PciConfiguration, PciHeaderType};
use super::platform::Window;
use super::{BARS, Bar, BarKind, Bus, Function};
use crate::devices::{Access, Devices};
use crate::pm;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

/// The slot of the chipset functions: OVMF reads the PIIX4 PM function at 00:01.3 (`POWER_MGMT_REGISTER_PIIX4`), and
/// the ISA bridge is function 0 of the same device. Placement keeps it free of natemu's devices in a firmware boot.
pub const SLOT: u8 = 1;
/// The end of the 32-bit window OVMF gives the PCI host on i440FX: FC000000H, below the I/O APIC's and the HPET's fixed
/// pages (`Platform.c`, `PlatformMemMapInitialization`: `PciSize = 0xFC000000 - PciBase`).
pub const WINDOW_TOP: u32 = 0xFC00_0000;

/// A firmware boot's PCI memory window on i440FX: the one OVMF assigns 32-bit BARs in, bottom up, for low RAM (RAM
/// contiguous from address 0, as the firmware's `etc/e820` gives it) ending at `low_end`. OVMF's rule (`MemDetect.c`,
/// `PlatformQemuUc32BaseInitialization`, the same on both of QEMU's chipsets): Uc32Size = the largest power of two not
/// above 4 GiB - `low_end`, so one variable MTRR covers [Uc32Base, 4 GiB) uncached, Uc32Base = 4 GiB - Uc32Size; the
/// window starts there (`Platform.c`, `PlatformMemMapInitialization`: `PciBase` = Uc32Base) and ends, exclusive, at
/// [`WINDOW_TOP`] on i440FX (`PciSize = 0xFC000000 - PciBase`); Q35's ends at its ECAM base instead
/// (`PciSize = PciExBarBase - PciBase`). So low RAM above 2 GiB (up to natemu's 3 GiB) gives C0000000H, and 2 GiB or
/// less gives 80000000H. `Err` when `low_end` is 0, above 3 GiB (natemu's low RAM ends there,
/// `natemu_abi::execution::LOW_RAM_END`) or not 2 MiB aligned.
pub fn window(low_end: u64) -> crate::Result<Window> {
    const GIB: u64 = 1 << 30;
    if low_end == 0 || low_end > natemu_abi::execution::LOW_RAM_END || low_end % (2 << 20) != 0 {
        return Err(format!(
            "low RAM end {low_end:#x}: a 2 MiB multiple, nonzero, at most {:#x}",
            natemu_abi::execution::LOW_RAM_END
        ));
    }
    // 4 GiB - low_end is below 4 GiB (low_end > 0): its highest set bit is the power of two, at least 1 GiB here, so
    // the start lies at or below C0000000H, far below the top.
    let size = 1u64 << (63 - (4 * GIB - low_end).leading_zeros());
    Window::new((4 * GIB - size) as u32, WINDOW_TOP)
}

const VENDOR: u16 = 0x8086;
/// PM base address (natemu's PM block, which OVMF's `PIIX4_PMBA_VALUE` also names) and the register's I/O space
/// indicator (bit 0).
const PMBA: u32 = crate::boot::acpi::platform::PM_BASE as u32 | 1;
const _: () = assert!(PMBA == 0xb001);
const PMREGMISC_PMIOSE: u32 = 1;
const PMBA_REG: usize = 0x40 / 4;
const PMREGMISC_REG: usize = 0x80 / 4;
/// First register past the standard header and the number of registers of the 256-byte space.
const HEADER: usize = 16;
const REGISTERS: usize = 64;
/// PIRQ routing registers 60H-63H: bit 7 set disables the link (the chip's reset value).
const PIRQ_REG: usize = 0x60 / 4;
const PIRQ_DISABLED: u32 = 0x8080_8080;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    IsaBridge,
    Pm,
}

struct State {
    header: PciConfiguration,
    /// Registers 40H-FFH (index from HEADER).
    rest: [u32; REGISTERS - HEADER],
}

/// i440FX PAM0..PAM6 PCI config space offsets (`0x59..=0x5F`) live in dwords `0x16` (`0x58..0x5B`) and `0x17` (`0x5C..0x5F`).
const PAM_REG_LO: usize = 0x58 / 4;
const PAM_REG_HI: usize = 0x5c / 4;

struct HostBridgeState {
    header: PciConfiguration,
    /// PAM0 (`0x59`, mask `0x30`) and PAM1..PAM6 (`0x5A..=0x5F`, mask `0x33`).
    pam: [u8; 7],
    table: Option<super::Table>,
}

/// The host bridge, 00:00.0: QEMU `pc`'s i440FX (vendor 0x8086 Intel, device 0x1237 "440FX - 82441FX PMC"), class 0x06
/// (bridge), subclass 0x00 (host bridge) (PCI Code and ID Assignment spec, Base Class 06h), header type 0 (PCI 3.0
/// 6.2.1), no BARs, no capabilities, plus the i440FX PAM0..PAM6 shadow-RAM control registers (`0x59..=0x5F`). Every
/// boot kind's bus has it ([`Bus::with_window`]); OVMF picks its i440FX path from this ID and `LegacyRegion2Dxe`
/// unlocks/locks `0xC0000..0xFFFFF` through PAM0..PAM6.
pub(super) struct HostBridge(Mutex<HostBridgeState>);
impl HostBridge {
    pub(super) fn new() -> Self {
        HostBridge(Mutex::new(HostBridgeState {
            header: PciConfiguration::new(
                0x8086,
                0x1237,
                0,
                PciClassCode::BridgeDevice,
                &PciBridgeSubclass::HostBridge,
                None,
                PciHeaderType::Device,
                0,
                0,
                None,
            ),
            pam: [0; 7],
            table: None,
        }))
    }
    pub(super) fn attach_table(&self, table: super::Table) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        table.publish_pam(Self::pack_pam(&s.pam));
        s.table = Some(table);
    }
    fn pack_pam(pam: &[u8; 7]) -> u64 {
        let mut out = 0u64;
        for (i, &b) in pam.iter().enumerate() {
            out |= u64::from(b) << (i * 8);
        }
        out
    }
}
impl Function for HostBridge {
    fn config_read(&self, reg_idx: usize) -> u32 {
        let s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match reg_idx {
            0..HEADER => s.header.read_reg(reg_idx),
            PAM_REG_LO => u32::from_le_bytes([0, s.pam[0], s.pam[1], s.pam[2]]),
            PAM_REG_HI => u32::from_le_bytes([s.pam[3], s.pam[4], s.pam[5], s.pam[6]]),
            _ => 0,
        }
    }
    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if reg_idx < HEADER {
            // No BARs, so there is no reprogramming to act on.
            s.header.write_config_register(reg_idx, offset, data);
            return;
        }
        if (reg_idx == PAM_REG_LO || reg_idx == PAM_REG_HI) && offset as usize + data.len() <= 4 {
            let base = reg_idx * 4 + offset as usize;
            let prev = s.pam;
            for (k, &byte) in data.iter().enumerate() {
                let reg_off = base + k;
                if (0x59..=0x5f).contains(&reg_off) {
                    let idx = reg_off - 0x59;
                    let mask = if idx == 0 { 0x30 } else { 0x33 };
                    s.pam[idx] = byte & mask;
                }
            }
            if s.pam != prev
                && let Some(table) = &s.table
            {
                table.publish_pam(Self::pack_pam(&s.pam));
            }
        }
    }
    fn bars(&self) -> [Option<Bar>; BARS] {
        [None; BARS]
    }
    fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
        Vec::new()
    }
    fn assign(&self, index: u8, _: u64) {
        panic!("the host bridge has no BAR {index}")
    }
    fn bar_access(&self, _: usize, _: u8, _: u64, _: u64, _: Option<u64>) -> Access {
        Access::Refused
    }
    fn bar_poll(&self, _: usize, _: u8, _: u64) -> Access {
        Access::Refused
    }
    fn quiesce(&self) -> crate::Result<bool> {
        Ok(true)
    }
}

/// One function: [`Chipset::isa_bridge`] or [`Chipset::pm`].
pub struct Chipset {
    kind: Kind,
    state: Mutex<State>,
}

impl Chipset {
    /// PIIX3 ISA bridge, function 0 of its slot.
    pub fn isa_bridge() -> Arc<Self> {
        Self::new(Kind::IsaBridge)
    }
    /// PIIX4 power management function, function 3 of its slot.
    pub fn pm() -> Arc<Self> {
        Self::new(Kind::Pm)
    }
    fn new(kind: Kind) -> Arc<Self> {
        // Revisions as QEMU's `piix3` (0: it sets none) and `PIIX4_PM` (3) report them: Linux's acpi_pm clocksource
        // blacklists a PIIX4 PM function below revision 3 as having the buggy PM timer.
        let (device, subclass, command, revision) = match kind {
            Kind::IsaBridge => (0x7000, PciBridgeSubclass::IsaBridge, 0x0007, 0),
            Kind::Pm => (0x7113, PciBridgeSubclass::OtherBridgeDevice, 0x0001, 3),
        };
        let mut header = PciConfiguration::new(
            VENDOR,
            device,
            revision,
            PciClassCode::BridgeDevice,
            &subclass,
            None,
            PciHeaderType::Device,
            0,
            0,
            None,
        );
        header.write_reg(1, command);
        let mut rest = [0; REGISTERS - HEADER];
        match kind {
            Kind::IsaBridge => rest[PIRQ_REG - HEADER] = PIRQ_DISABLED,
            Kind::Pm => {
                rest[PMBA_REG - HEADER] = PMBA;
                rest[PMREGMISC_REG - HEADER] = PMREGMISC_PMIOSE;
            }
        }
        Arc::new(Chipset {
            kind,
            state: Mutex::new(State { header, rest }),
        })
    }
    /// Whether the guest can write register `reg` (of 16..64).
    fn writable(&self, reg: usize) -> bool {
        !(self.kind == Kind::Pm && (reg == PMBA_REG || reg == PMREGMISC_REG))
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Function for Chipset {
    fn config_read(&self, reg_idx: usize) -> u32 {
        let s = self.lock();
        match reg_idx {
            0..HEADER => s.header.read_reg(reg_idx),
            HEADER..REGISTERS => s.rest[reg_idx - HEADER],
            _ => 0,
        }
    }
    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let mut s = self.lock();
        if reg_idx < HEADER {
            // No BARs, so there is no reprogramming to act on.
            s.header.write_config_register(reg_idx, offset, data);
        } else if reg_idx < REGISTERS && self.writable(reg_idx) && offset as usize + data.len() <= 4 {
            let mut bytes = s.rest[reg_idx - HEADER].to_le_bytes();
            bytes[offset as usize..][..data.len()].copy_from_slice(data);
            s.rest[reg_idx - HEADER] = u32::from_le_bytes(bytes);
        }
    }
    fn bars(&self) -> [Option<Bar>; BARS] {
        [None; BARS]
    }
    fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
        Vec::new()
    }
    fn assign(&self, index: u8, _: u64) {
        panic!("the chipset functions have no BAR {index}")
    }
    fn bar_access(&self, _: usize, _: u8, _: u64, _: u64, _: Option<u64>) -> Access {
        Access::Refused
    }
    fn bar_poll(&self, _: usize, _: u8, _: u64) -> Access {
        Access::Refused
    }
    fn quiesce(&self) -> crate::Result<bool> {
        Ok(true)
    }
}

/// PIIX3's reset control register (RCR), port CF9H.
pub struct ResetControl {
    value: u8,
    power: Arc<AtomicU8>,
}
/// RCR bits kept: SRST (1), RCPU (2) and FULL_RST (3, not on the PIIX3 but ICH9's, so Q35 can reuse this).
const RCR_KEPT: u8 = 0x0e;
const RCR_RCPU: u8 = 1 << 2;
impl ResetControl {
    /// A register whose reset request goes to `power` (`Devices::power`).
    pub fn new(power: Arc<AtomicU8>) -> Self {
        ResetControl { value: 0, power }
    }
    pub fn read(&self) -> u8 {
        self.value
    }
    pub fn write(&mut self, value: u8) {
        self.value = value & RCR_KEPT;
        if value & RCR_RCPU != 0 {
            self.power.store(pm::RESET, SeqCst);
        }
    }
}

/// Puts the PIIX3 ISA bridge at 00:[`SLOT`].0 and the PIIX4 PM function at 00:[`SLOT`].3, and the reset control
/// register at CF9H (a byte-wide part of `bus`'s configuration ports).
pub fn install(bus: &mut Bus, devices: &Devices) -> crate::Result<()> {
    bus.add(SLOT, 0, Chipset::isa_bridge())?;
    bus.add(SLOT, 3, Chipset::pm())?;
    bus.reset_control(ResetControl::new(devices.power.clone()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine() -> Devices {
        let mut bus = Bus::new();
        let mut d = Devices::new(1 << 30);
        install(&mut bus, &d).unwrap();
        bus.install(&mut d).unwrap();
        d
    }
    fn cfg(function: u32, offset: u32) -> u64 {
        1 << 31 | u64::from(SLOT) << 11 | u64::from(function) << 8 | u64::from(offset & 0xfc)
    }
    /// A config read of `size` bytes at byte `offset`, the way firmware's PciRead8/16/32 do it.
    fn read(d: &Devices, function: u32, offset: u32, size: u64) -> u64 {
        d.port(0, 0xcf8, 4, Some(cfg(function, offset))).unwrap();
        d.port(0, 0xcfc + (offset & 3) as u16, size, None).unwrap()
    }
    fn write(d: &Devices, function: u32, offset: u32, size: u64, value: u64) {
        d.port(0, 0xcf8, 4, Some(cfg(function, offset))).unwrap();
        d.port(0, 0xcfc + (offset & 3) as u16, size, Some(value)).unwrap();
    }

    #[test]
    fn isa_bridge_identity_as_firmware_reads_it() {
        let d = machine();
        assert_eq!(read(&d, 0, 0, 4), 0x7000_8086);
        assert_eq!(read(&d, 0, 0x0a, 2), 0x0601, "class: bridge, ISA");
        assert_eq!(read(&d, 0, 0x08, 1), 0x00, "revision, as QEMU's piix3");
        assert_eq!(read(&d, 0, 0x0e, 1), 0x80, "header type 0, multi-function");
        assert_eq!(read(&d, 0, 4, 2) & 1, 1, "I/O enabled");
        assert_eq!(read(&d, 0, 0x10, 4), 0, "no BAR");
    }
    #[test]
    fn pm_identity_and_the_registers_that_skip_pei_programming() {
        let d = machine();
        assert_eq!(read(&d, 3, 0, 4), 0x7113_8086);
        assert_eq!(read(&d, 3, 0x0a, 2), 0x0680, "class: bridge, other");
        assert_eq!(read(&d, 3, 0x08, 4) & 0xffff, 0x0003, "revision 3, programming interface 0");
        assert_eq!(read(&d, 3, 0x0e, 1), 0x00);
        assert_eq!(read(&d, 3, 4, 2) & 1, 1, "I/O enabled");
        assert_eq!(read(&d, 3, 0x40, 4), 0xb001, "PMBA: B000H, I/O");
        assert_eq!(read(&d, 3, 0x80, 1) & 1, 1, "PMREGMISC: PM I/O enabled");
        // OVMF's AND-then-OR of the PMBA, and OR of PMIOSE, leave both as they were
        write(&d, 3, 0x40, 4, 0x1234_5601);
        write(&d, 3, 0x80, 1, 0);
        write(&d, 3, 0x41, 1, 0xff);
        assert_eq!(read(&d, 3, 0x40, 4), 0xb001, "writes to 40H dropped");
        assert_eq!(read(&d, 3, 0x80, 4), 1, "writes to 80H dropped");
        // other registers are stored
        write(&d, 3, 0x90, 4, 0x1234);
        assert_eq!(read(&d, 3, 0x90, 4), 0x1234);
    }
    #[test]
    fn absent_neighbours_stay_absent() {
        let d = machine();
        for f in [1, 2, 4] {
            assert_eq!(read(&d, f, 0, 4), 0xffff_ffff);
        }
    }
    #[test]
    fn pirq_routing_and_other_registers_are_stored() {
        let d = machine();
        assert_eq!(read(&d, 0, 0x60, 4), 0x8080_8080, "disabled at reset");
        write(&d, 0, 0x60, 1, 0x0a);
        write(&d, 0, 0x61, 1, 0x0b);
        write(&d, 0, 0x62, 2, 0x0c0d);
        assert_eq!(read(&d, 0, 0x60, 4), 0x0c0d_0b0a);
        write(&d, 0, 0x4c, 4, 0xdead_beef);
        assert_eq!(read(&d, 0, 0x4c, 4), 0xdead_beef);
        write(&d, 0, 4, 2, 0x0005);
        assert_eq!(read(&d, 0, 4, 2), 0x0005, "command stores");
    }
    #[test]
    fn cf9_stores_and_resets_on_bit_2() {
        let d = machine();
        assert_eq!(d.port(0, 0xcf9, 1, None), Ok(0));
        d.port(0, 0xcf9, 1, Some(0x02)).unwrap();
        assert_eq!(d.port(0, 0xcf9, 1, None), Ok(0x02), "SRST alone: stored, no reset");
        assert_eq!(d.power(), 0);
        // the address register is untouched by it
        d.port(0, 0xcf8, 4, Some(cfg(0, 0))).unwrap();
        d.port(0, 0xcf9, 1, Some(0x02)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 4, None), Ok(cfg(0, 0)));
        d.port(0, 0xcf9, 1, Some(0x06)).unwrap();
        assert_eq!(d.power(), pm::RESET, "OVMF's 06H");
        assert_eq!(d.port(0, 0xcf9, 1, None), Ok(0x06));
    }
    /// OVMF's window on i440FX (`MemDetect.c` `PlatformQemuUc32BaseInitialization`, `Platform.c`
    /// `PlatformMemMapInitialization`): from 4 GiB minus the largest power of two not above 4 GiB - low RAM end, to
    /// FC000000H, never over low RAM; low RAM ends natemu cannot have are refused.
    #[test]
    fn window_is_ovmfs() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        for (low_end, start) in [
            (3 * GIB, 0xc000_0000u32),
            (2 * GIB + GIB / 2, 0xc000_0000),
            (2 * GIB + 2 * MIB, 0xc000_0000),
            (2 * GIB, 0x8000_0000),
            (GIB, 0x8000_0000),
            (16 * MIB, 0x8000_0000),
            (2 * MIB, 0x8000_0000),
        ] {
            let w = window(low_end).unwrap();
            assert_eq!((w.start(), w.end()), (start, 0xfc00_0000), "low RAM end {low_end:#x}");
            assert!(u64::from(w.start()) >= low_end, "above low RAM");
        }
        for bad in [0, 3 * GIB + 2 * MIB, GIB + 4096] {
            assert!(window(bad).unwrap_err().contains("low RAM end"), "{bad:#x}");
        }
    }
    #[test]
    fn host_bridge_pam_registers_mask_and_publish() {
        let table: crate::pci::Table =
            Arc::new(Box::new(unsafe { core::mem::zeroed::<natemu_abi::execution::cache::MappedRegions>() }));
        let hb = HostBridge::new();
        hb.attach_table(table.clone());
        assert_eq!(hb.config_read(PAM_REG_LO), 0);
        assert_eq!(hb.config_read(PAM_REG_HI), 0);
        // Byte write to PAM0 (0x59) masks reserved bits to 0x30.
        hb.config_write(PAM_REG_LO, 1, &[0xff]);
        assert_eq!(hb.config_read(PAM_REG_LO), 0x0000_3000);
        // Word write to PAM1..PAM2 (0x5A..0x5B) masks to 0x33 each.
        hb.config_write(PAM_REG_LO, 2, &[0x13, 0xff]);
        assert_eq!(hb.config_read(PAM_REG_LO), 0x3313_3000);
        // Dword write to PAM3..PAM6 (0x5C..0x5F).
        hb.config_write(PAM_REG_HI, 0, &[0x01, 0x20, 0x33, 0xfe]);
        assert_eq!(hb.config_read(PAM_REG_HI), 0x3233_2001);
        let (seq, _, pam) = table.read_with_pam();
        assert_eq!(seq, 8);
        assert_eq!(pam, 0x0032_3320_0133_1330);
        // Writing the same value again does not bump seq.
        hb.config_write(PAM_REG_HI, 0, &[0x01, 0x20, 0x33, 0xfe]);
        assert_eq!(table.read_with_pam().0, 8);
    }
}
