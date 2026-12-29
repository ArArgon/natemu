//! Intel 82093AA I/O APIC (version 0x20, with direct EOI register at offset 0x40).
//!
//! Provides 24 redirection entries (`IOREDTBL0..IOREDTBL23`) accessed indirectly through the
//! `IOREGSEL` (`0x00`) and `IOWIN` (`0x10`) MMIO registers, plus the version-0x20 write-only
//! `EOI` register (`0x40`) for directed level-triggered EOI broadcasts.

/// Number of interrupt input pins on the 82093AA I/O APIC.
pub(crate) const PINS: usize = 24;

/// I/O APIC version reported in `IOAPICVER[7:0]` (version 0x20 includes the EOI register).
pub(crate) const VERSION: u64 = 0x20;

// MMIO register offsets (aliased modulo 256 bytes).
const MMIO_IOREGSEL: u64 = 0x00;
const MMIO_IOWIN: u64 = 0x10;
const MMIO_EOI: u64 = 0x40;

// Indirect register indices selected via `IOREGSEL`.
const REG_ID: u8 = 0x00;
const REG_VER: u8 = 0x01;
const REG_ARB: u8 = 0x02;
const REG_REDTBL_BASE: u8 = 0x10;
const REG_REDTBL_END: u8 = REG_REDTBL_BASE + (PINS as u8) * 2 - 1;

// Redirection table entry bit definitions (Intel 82093AA §3.2.4).
const RED_VECTOR_MASK: u64 = 0xff;
const RED_DELIVERY_MODE_SHIFT: u32 = 8;
const RED_DELIVERY_MODE_MASK: u64 = 0x7;
const RED_DEST_LOGICAL: u64 = 1 << 11;
const RED_DELIVERY_STATUS: u64 = 1 << 12;
const RED_REMOTE_IRR: u64 = 1 << 14;
const RED_TRIGGER_LEVEL: u64 = 1 << 15;
const RED_MASKED: u64 = 1 << 16;
const RED_DEST_SHIFT: u32 = 56;

/// Writable bits in the low 32-bit half of a redirection entry: all bits except
/// read-only Delivery Status (bit 12) and Remote IRR (bit 14).
const RED_LOW_WRITABLE: u64 = 0xffff_ffff & !(RED_DELIVERY_STATUS | RED_REMOTE_IRR);

/// Writable bits in the high 32-bit half of a redirection entry: all 32 bits are stored.
const RED_HIGH_WRITABLE: u64 = 0xffff_ffff_0000_0000;

/// Delivery mode 7 (`ExtINT`): vector is fetched via an INTA cycle on the bus.
const DELIVERY_EXTINT: u8 = 7;

/// An interrupt message emitted by the I/O APIC onto the APIC bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) dest: u8,
    pub(crate) logical: bool,
    pub(crate) mode: u8,
    pub(crate) vector: u8,
    pub(crate) level: bool,
}

/// Platform interrupt bus connecting the I/O APIC to the Local APICs and legacy 8259 PIC.
pub(crate) trait Bus {
    /// Delivers an interrupt message to target Local APICs; returns `true` if at least one
    /// Local APIC accepted the message.
    fn send(&mut self, m: Message) -> bool;

    /// Performs an interrupt-acknowledge (INTA) cycle for an `ExtINT` redirection entry.
    fn inta(&mut self) -> u8;
}

/// Intel 82093AA I/O APIC state.
#[derive(Clone, Debug)]
pub(crate) struct Ioapic {
    id: u8,
    regsel: u8,
    pending: u32,
    pub(crate) redtbl: [u64; PINS],
}

impl Ioapic {
    /// Creates a new I/O APIC in its hardware reset state: ID 0, selector 0, no pending inputs,
    /// and all 24 redirection entries masked.
    pub(crate) fn new() -> Self {
        Self {
            id: 0,
            regsel: 0,
            pending: 0,
            redtbl: [RED_MASKED; PINS],
        }
    }

    /// Updates the logical active-high input level of `pin` (`0..PINS`) and triggers delivery
    /// evaluation when appropriate.
    pub(crate) fn set_irq(&mut self, pin: usize, level: bool, bus: &mut dyn Bus) {
        if pin >= PINS {
            return;
        }
        let bit = 1u32 << pin;
        let entry = self.redtbl[pin];

        if entry & RED_TRIGGER_LEVEL != 0 {
            if level {
                self.pending |= bit;
                if entry & RED_REMOTE_IRR == 0 {
                    self.deliver(bus);
                }
            } else {
                self.pending &= !bit;
            }
        } else if level && entry & RED_MASKED == 0 {
            self.pending |= bit;
            self.deliver(bus);
        }
    }

    /// Processes a level-triggered EOI broadcast for `vector`: clears Remote IRR on every
    /// level-triggered entry matching `vector` and immediately re-evaluates delivery if any
    /// cleared pin is unmasked and still asserted.
    pub(crate) fn eoi_broadcast(&mut self, vector: u64, bus: &mut dyn Bus) {
        let mut recheck = false;
        for pin in 0..PINS {
            let entry = self.redtbl[pin];
            if (entry & RED_VECTOR_MASK) == vector
                && entry & RED_TRIGGER_LEVEL != 0
                && entry & RED_REMOTE_IRR != 0
            {
                self.redtbl[pin] &= !RED_REMOTE_IRR;
                if entry & RED_MASKED == 0 && (self.pending & (1u32 << pin)) != 0 {
                    recheck = true;
                }
            }
        }
        if recheck {
            self.deliver(bus);
        }
    }

    /// Handles an MMIO read at `offset` of `size` bytes. Refuses 8-byte accesses (`None`).
    pub(crate) fn read(&self, offset: u64, size: u64) -> Option<u64> {
        if size == 8 {
            return None;
        }
        let val = match (offset & 0xff, size) {
            (MMIO_IOREGSEL, 1 | 2 | 4) => u64::from(self.regsel),
            (MMIO_IOWIN, 4) => self.read_indirect(),
            _ => 0,
        };
        Some(val)
    }

    /// Handles an MMIO write at `offset` of `size` bytes. Refuses 8-byte accesses (`false`).
    pub(crate) fn write(&mut self, offset: u64, size: u64, val: u64, bus: &mut dyn Bus) -> bool {
        if size == 8 {
            return false;
        }
        match (offset & 0xff, size) {
            (MMIO_IOREGSEL, 1 | 2 | 4) => {
                self.regsel = val as u8;
            }
            (MMIO_IOWIN, 4) => {
                self.write_indirect(u64::from(val as u32), bus);
            }
            (MMIO_EOI, 4) => {
                self.eoi_broadcast(val & RED_VECTOR_MASK, bus);
            }
            _ => {}
        }
        true
    }

    fn read_indirect(&self) -> u64 {
        match self.regsel {
            REG_ID | REG_ARB => u64::from(self.id) << 24,
            REG_VER => VERSION | ((PINS as u64 - 1) << 16),
            REG_REDTBL_BASE..=REG_REDTBL_END => {
                let pin = usize::from(self.regsel - REG_REDTBL_BASE) / 2;
                if self.regsel & 1 == 0 {
                    self.redtbl[pin] & 0xffff_ffff
                } else {
                    self.redtbl[pin] >> 32
                }
            }
            _ => 0,
        }
    }

    fn write_indirect(&mut self, val: u64, bus: &mut dyn Bus) {
        match self.regsel {
            REG_ID => {
                self.id = ((val >> 24) & 0x0f) as u8;
            }
            REG_REDTBL_BASE..=REG_REDTBL_END => {
                let pin = usize::from(self.regsel - REG_REDTBL_BASE) / 2;
                if self.regsel & 1 == 0 {
                    let preserved = self.redtbl[pin]
                        & (!0xffff_ffff | RED_DELIVERY_STATUS | RED_REMOTE_IRR);
                    self.redtbl[pin] = preserved | (val & RED_LOW_WRITABLE);
                } else {
                    self.redtbl[pin] =
                        (self.redtbl[pin] & 0xffff_ffff) | ((val << 32) & RED_HIGH_WRITABLE);
                }
                if self.redtbl[pin] & RED_TRIGGER_LEVEL == 0 {
                    self.redtbl[pin] &= !RED_REMOTE_IRR;
                }
                self.deliver(bus);
            }
            _ => {}
        }
    }

    fn deliver(&mut self, bus: &mut dyn Bus) {
        if self.pending == 0 {
            return;
        }
        for pin in 0..PINS {
            let bit = 1u32 << pin;
            if self.pending & bit == 0 {
                continue;
            }
            let entry = self.redtbl[pin];
            if entry & RED_MASKED != 0 {
                continue;
            }
            let is_level = entry & RED_TRIGGER_LEVEL != 0;
            if is_level {
                if entry & RED_REMOTE_IRR != 0 {
                    continue;
                }
                self.redtbl[pin] |= RED_REMOTE_IRR;
            } else {
                self.pending &= !bit;
            }

            let mode = ((entry >> RED_DELIVERY_MODE_SHIFT) & RED_DELIVERY_MODE_MASK) as u8;
            let vector = if mode == DELIVERY_EXTINT {
                bus.inta()
            } else {
                (entry & RED_VECTOR_MASK) as u8
            };
            let msg = Message {
                dest: (entry >> RED_DEST_SHIFT) as u8,
                logical: entry & RED_DEST_LOGICAL != 0,
                mode,
                vector,
                level: is_level,
            };

            let accepted = bus.send(msg);
            if is_level && !accepted {
                self.redtbl[pin] &= !RED_REMOTE_IRR;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBus {
        sent: Vec<Message>,
        accept: bool,
        inta_vector: u8,
        inta_calls: usize,
    }

    impl MockBus {
        fn new() -> Self {
            Self {
                sent: Vec::new(),
                accept: true,
                inta_vector: 0x20,
                inta_calls: 0,
            }
        }
    }

    impl Bus for MockBus {
        fn send(&mut self, m: Message) -> bool {
            self.sent.push(m);
            self.accept
        }

        fn inta(&mut self) -> u8 {
            self.inta_calls += 1;
            self.inta_vector
        }
    }

    fn read_reg(ioapic: &mut Ioapic, idx: u8, bus: &mut MockBus) -> u64 {
        assert!(ioapic.write(MMIO_IOREGSEL, 4, u64::from(idx), bus));
        ioapic.read(MMIO_IOWIN, 4).unwrap()
    }

    fn write_reg(ioapic: &mut Ioapic, idx: u8, val: u64, bus: &mut MockBus) {
        assert!(ioapic.write(MMIO_IOREGSEL, 4, u64::from(idx), bus));
        assert!(ioapic.write(MMIO_IOWIN, 4, val, bus));
    }

    #[test]
    fn reset_state_and_identification_registers() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();

        assert_eq!(ioapic.read(MMIO_IOREGSEL, 4), Some(0));
        assert_eq!(read_reg(&mut ioapic, REG_ID, &mut bus), 0);
        assert_eq!(
            read_reg(&mut ioapic, REG_VER, &mut bus),
            VERSION | ((PINS as u64 - 1) << 16)
        );
        assert_eq!(read_reg(&mut ioapic, REG_ARB, &mut bus), 0);

        for pin in 0..PINS {
            assert_eq!(ioapic.redtbl[pin], RED_MASKED);
            assert_eq!(
                read_reg(&mut ioapic, REG_REDTBL_BASE + 2 * pin as u8, &mut bus),
                RED_MASKED
            );
            assert_eq!(
                read_reg(&mut ioapic, REG_REDTBL_BASE + 2 * pin as u8 + 1, &mut bus),
                0
            );
        }

        // Write ID (4-bit field at bits 27:24); IOAPICARB mirrors IOAPICID.
        write_reg(&mut ioapic, REG_ID, 0xff00_0000, &mut bus);
        assert_eq!(read_reg(&mut ioapic, REG_ID, &mut bus), 0x0f00_0000);
        assert_eq!(read_reg(&mut ioapic, REG_ARB, &mut bus), 0x0f00_0000);

        // VER and ARB are read-only.
        write_reg(&mut ioapic, REG_VER, 0, &mut bus);
        write_reg(&mut ioapic, REG_ARB, 0, &mut bus);
        assert_eq!(
            read_reg(&mut ioapic, REG_VER, &mut bus),
            VERSION | ((PINS as u64 - 1) << 16)
        );
        assert_eq!(read_reg(&mut ioapic, REG_ARB, &mut bus), 0x0f00_0000);

        // Unknown indirect registers read 0 and ignore writes.
        write_reg(&mut ioapic, 0x03, 0xffff_ffff, &mut bus);
        assert_eq!(read_reg(&mut ioapic, 0x03, &mut bus), 0);
        write_reg(&mut ioapic, 0x40, 0xffff_ffff, &mut bus);
        assert_eq!(read_reg(&mut ioapic, 0x40, &mut bus), 0);
    }

    #[test]
    fn mmio_widths_and_aliasing() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();

        // 8-byte accesses are refused everywhere.
        assert_eq!(ioapic.read(0x00, 8), None);
        assert!(!ioapic.write(0x00, 8, 1, &mut bus));
        assert_eq!(ioapic.read(0x10, 8), None);
        assert!(!ioapic.write(0x10, 8, 1, &mut bus));
        assert_eq!(ioapic.read(0x40, 8), None);
        assert!(!ioapic.write(0x40, 8, 1, &mut bus));

        // IOREGSEL supports 1-, 2-, and 4-byte accesses and aliases every 256 bytes.
        assert!(ioapic.write(0x100, 1, 0x01, &mut bus));
        assert_eq!(ioapic.read(0x200, 2), Some(0x01));
        assert_eq!(ioapic.read(0x310, 4), Some(VERSION | ((PINS as u64 - 1) << 16)));

        // Non-32-bit accesses to IOWIN read 0 and ignore writes.
        assert!(ioapic.write(0x00, 1, 0x00, &mut bus));
        assert!(ioapic.write(0x10, 2, 0x0500_0000, &mut bus));
        assert_eq!(ioapic.read(0x10, 1), Some(0));
        assert_eq!(ioapic.read(0x10, 2), Some(0));
        assert_eq!(ioapic.read(0x10, 4), Some(0));

        // Unassigned MMIO offsets and EOI read return 0.
        assert_eq!(ioapic.read(0x04, 4), Some(0));
        assert_eq!(ioapic.read(0x40, 4), Some(0));
        assert!(ioapic.write(0x04, 4, 0xdead_beef, &mut bus));
    }

    #[test]
    fn edge_triggered_delivery_and_masking() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();

        // Program pin 3: vector 0x45, Fixed (0), physical, edge, masked.
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 3, RED_MASKED | 0x45, &mut bus);
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 3 + 1, 0x0200_0000, &mut bus);

        // Rising edge while masked is ignored and does not latch.
        ioapic.set_irq(3, true, &mut bus);
        assert!(bus.sent.is_empty());

        // Unmasking after a masked edge delivers nothing.
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 3, 0x45, &mut bus);
        assert!(bus.sent.is_empty());

        // Rising edge while unmasked delivers immediately with level=false.
        ioapic.set_irq(3, true, &mut bus);
        assert_eq!(
            bus.sent,
            [Message {
                dest: 2,
                logical: false,
                mode: 0,
                vector: 0x45,
                level: false,
            }]
        );

        // Falling edge does nothing.
        ioapic.set_irq(3, false, &mut bus);
        assert_eq!(bus.sent.len(), 1);
    }

    #[test]
    fn level_triggered_remote_irr_eoi_and_rejection() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();

        // Pin 9: vector 0x60, logical dest 0x03, level-triggered, masked initially.
        write_reg(
            &mut ioapic,
            REG_REDTBL_BASE + 2 * 9,
            RED_MASKED | RED_TRIGGER_LEVEL | RED_DEST_LOGICAL | 0x60,
            &mut bus,
        );
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 9 + 1, 0x0300_0000, &mut bus);

        // Asserting while masked latches pending without delivering.
        ioapic.set_irq(9, true, &mut bus);
        assert!(bus.sent.is_empty());
        assert_eq!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);

        // Unmasking delivers immediately and sets Remote IRR.
        write_reg(
            &mut ioapic,
            REG_REDTBL_BASE + 2 * 9,
            RED_TRIGGER_LEVEL | RED_DEST_LOGICAL | 0x60,
            &mut bus,
        );
        assert_eq!(
            bus.sent,
            [Message {
                dest: 3,
                logical: true,
                mode: 0,
                vector: 0x60,
                level: true,
            }]
        );
        assert_ne!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);

        // Re-asserting while Remote IRR is set is coalesced.
        ioapic.set_irq(9, true, &mut bus);
        assert_eq!(bus.sent.len(), 1);

        // Writing low word preserves Remote IRR and Delivery Status (RO bits).
        write_reg(
            &mut ioapic,
            REG_REDTBL_BASE + 2 * 9,
            RED_TRIGGER_LEVEL | RED_DEST_LOGICAL | RED_DELIVERY_STATUS | 0x60,
            &mut bus,
        );
        assert_eq!(ioapic.redtbl[9] & RED_DELIVERY_STATUS, 0);
        assert_ne!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);

        // EOI via MMIO register 0x40 while line still asserted clears Remote IRR and re-delivers.
        assert!(ioapic.write(MMIO_EOI, 4, 0x60, &mut bus));
        assert_eq!(bus.sent.len(), 2);
        assert_ne!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);

        // Deassert line, then EOI: clears Remote IRR without re-delivering.
        ioapic.set_irq(9, false, &mut bus);
        ioapic.eoi_broadcast(0x60, &mut bus);
        assert_eq!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);
        assert_eq!(bus.sent.len(), 2);

        // Rejected level delivery clears Remote IRR and keeps line pending for re-evaluation.
        bus.accept = false;
        ioapic.set_irq(9, true, &mut bus);
        assert_eq!(bus.sent.len(), 3);
        assert_eq!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);

        // Once a LAPIC accepts, updating high word triggers re-evaluation and delivers.
        bus.accept = true;
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 9 + 1, 0x05aa_1234, &mut bus);
        assert_eq!(bus.sent.len(), 4);
        assert_eq!(bus.sent[3].dest, 5);
        assert_ne!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);
        // All 32 bits of the high word are stored and read back verbatim.
        assert_eq!(
            read_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 9 + 1, &mut bus),
            0x05aa_1234
        );

        // Switching trigger mode from level to edge clears Remote IRR.
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 9, 0x60, &mut bus);
        assert_eq!(ioapic.redtbl[9] & RED_REMOTE_IRR, 0);
    }

    #[test]
    fn extint_calls_inta_only_when_delivering() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();
        bus.inta_vector = 0x27;

        // Pin 0: ExtINT (mode 7), level-triggered, masked.
        write_reg(
            &mut ioapic,
            REG_REDTBL_BASE,
            RED_MASKED | RED_TRIGGER_LEVEL | (u64::from(DELIVERY_EXTINT) << 8),
            &mut bus,
        );
        ioapic.set_irq(0, true, &mut bus);
        assert_eq!(bus.inta_calls, 0);
        assert!(bus.sent.is_empty());

        // Unmask -> single INTA and delivery.
        write_reg(
            &mut ioapic,
            REG_REDTBL_BASE,
            RED_TRIGGER_LEVEL | (u64::from(DELIVERY_EXTINT) << 8),
            &mut bus,
        );
        assert_eq!(bus.inta_calls, 1);
        assert_eq!(bus.sent.len(), 1);
        assert_eq!(bus.sent[0].mode, DELIVERY_EXTINT);
        assert_eq!(bus.sent[0].vector, 0x27);

        // Coalesced while Remote IRR is set -> no additional INTA.
        ioapic.set_irq(0, true, &mut bus);
        assert_eq!(bus.inta_calls, 1);
        assert_eq!(bus.sent.len(), 1);
    }

    #[test]
    fn shared_vector_eoi_aliasing_and_out_of_range_pin() {
        let mut ioapic = Ioapic::new();
        let mut bus = MockBus::new();

        // Out-of-range pin is safely ignored.
        ioapic.set_irq(PINS, true, &mut bus);
        assert!(bus.sent.is_empty());

        // Configure pins 4 and 5 as level-triggered with the same vector 0x72, plus pin 6 as edge 0x72.
        for pin in [4usize, 5] {
            write_reg(
                &mut ioapic,
                REG_REDTBL_BASE + 2 * pin as u8,
                RED_TRIGGER_LEVEL | (1 << 13) | 0x72,
                &mut bus,
            );
            // Polarity bit (13) is stored in the register.
            assert_ne!(
                read_reg(&mut ioapic, REG_REDTBL_BASE + 2 * pin as u8, &mut bus) & (1 << 13),
                0
            );
        }
        write_reg(&mut ioapic, REG_REDTBL_BASE + 2 * 6, 0x72, &mut bus);

        ioapic.set_irq(4, true, &mut bus);
        ioapic.set_irq(5, true, &mut bus);
        ioapic.set_irq(6, true, &mut bus);
        assert_eq!(bus.sent.len(), 3);
        assert_ne!(ioapic.redtbl[4] & RED_REMOTE_IRR, 0);
        assert_ne!(ioapic.redtbl[5] & RED_REMOTE_IRR, 0);
        assert_eq!(ioapic.redtbl[6] & RED_REMOTE_IRR, 0);

        // Non-32-bit EOI write is ignored.
        assert!(ioapic.write(MMIO_EOI, 2, 0x72, &mut bus));
        assert_eq!(bus.sent.len(), 3);

        // Non-matching EOI vector does nothing.
        assert!(ioapic.write(MMIO_EOI, 4, 0x73, &mut bus));
        assert_eq!(bus.sent.len(), 3);

        // Aliased 32-bit EOI write re-delivers both level-triggered pins (and not edge pin 6).
        assert!(ioapic.write(0x100 + MMIO_EOI, 4, 0x72, &mut bus));
        assert_eq!(bus.sent.len(), 5);
    }
}
