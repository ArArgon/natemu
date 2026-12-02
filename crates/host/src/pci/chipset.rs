//! The chipset functions firmware reads, config space only: QEMU `pc`'s PIIX3 ISA bridge (00:01.0) and PIIX4 power
//! management function (00:01.3), and PIIX3's reset control register at port CF9H. QEMU's devices are the behaviour
//! reference for the identities (no code copied); OVMF's reads are the specification of what must be there
//! (`PlatformInitLib/Platform.c`, `AcpiTimerLib/BaseRomAcpiTimerLib.c`, `ResetSystemLib.c`).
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
use super::configuration::{PciBridgeSubclass, PciClassCode, PciConfiguration, PciHeaderType};
use super::{BARS, Bar, BarKind, Bus, Function};
use crate::devices::{Access, Devices};
use crate::pm;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

const VENDOR: u16 = 0x8086;
/// PM base address and the register's I/O space indicator (bit 0), as OVMF's `PIIX4_PMBA_VALUE` plus the indicator.
const PMBA: u32 = 0xb001;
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

/// Puts the PIIX3 ISA bridge at `slot`.0 and the PIIX4 PM function at `slot`.3 (the pair OVMF finds at 00:01 on an
/// i440FX machine), and the reset control register at CF9H (a byte-wide part of `bus`'s configuration ports).
pub fn install(bus: &mut Bus, devices: &Devices, slot: u8) -> crate::Result<()> {
    bus.add(slot, 0, Chipset::isa_bridge())?;
    bus.add(slot, 3, Chipset::pm())?;
    bus.reset_control(ResetControl::new(devices.power.clone()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT: u8 = 1;

    fn machine() -> Devices {
        let mut bus = Bus::new();
        let mut d = Devices::new(1 << 30);
        install(&mut bus, &d, SLOT).unwrap();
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
    #[test]
    fn slot_is_a_parameter() {
        let mut bus = Bus::new();
        let d = Devices::new(1 << 30);
        install(&mut bus, &d, 7).unwrap();
        assert!(install(&mut bus, &d, 7).is_err(), "slot taken");
    }
}
