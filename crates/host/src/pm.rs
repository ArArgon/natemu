//! ACPI 6.5 §4.8 Fixed Hardware Power Management (PM) register block, FADT reset register,
//! and fallback 8042 keyboard-controller reset port (port `0x64` when no PS/2 controller is present).
//!
//! Register map (relative to offsets registered by [`crate::clock::install`]):
//! - `0x00..0x04`: `PM1a_EVT` (`0x00..0x02` `PM1_STS` W1C, `0x02..0x04` `PM1_EN` RW)
//! - `0x04..0x06`: `PM1a_CNT` (`SCI_EN` stuck at 1, `SLP_EN` write-only, `SLP_TYP` S5 poweroff)
//! - `0x08..0x0c`: `PM_TMR` (24-bit 3.579545 MHz free-running counter, read-only)
//! - `0x40..0x41`: FADT `RESET_REG` (write `platform::RESET_VALUE` to reset)
//! - `0x80..0x81`: Fallback port `0x64` (reads `0xff`; write `0xfe` to reset)

use crate::boot::acpi::platform;
use crate::clock::{self, Timed};
use crate::devices::{Device, mask};
use crate::irq::{Busy, Irqs, PortsTable};
use natemu_abi::clock::{PM_TIMER_HZ, count_at, scale};
use natemu_abi::execution::cache::PORTS_PM;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// Guest requested clean power-off (ACPI S5).
pub const POWEROFF: u8 = 1;
/// Guest requested system reset (ACPI reset register or keyboard-controller pulse).
pub const RESET: u8 = 2;
/// Guest wrote to the debug-exit device.
pub const DEBUG_EXIT: u8 = 3;
/// Guest signaled a panic event.
pub const PANIC: u8 = 4;

/// Device-local offset of `PM1a_CNT` (`4..6`).
pub(crate) const CNT: u64 = 4;
/// Device-local offset of `PM_TMR` (`8..12`).
pub(crate) const TIMER: u64 = 8;
/// Device-local offset of the FADT reset register (`0x40..0x41`).
pub(crate) const RESET_REG: u64 = 0x40;
/// Device-local offset of the fallback keyboard-controller command/status register (`0x80..0x81`).
pub(crate) const KBD_REG: u64 = 0x80;
/// Legacy x86 I/O port for the fallback keyboard-controller command/status register.
pub(crate) const KBD_PORT: u16 = 0x64;

// PM1_STS / PM1_EN bit positions (ACPI 6.5 §4.8.3.1).
const TMR_BIT: u16 = 1 << 0;
const GBL_BIT: u16 = 1 << 5;
const PWRBTN_BIT: u16 = 1 << 8;
const RTC_BIT: u16 = 1 << 10;
const SCI_EVENTS: u16 = TMR_BIT | GBL_BIT | PWRBTN_BIT | RTC_BIT;

// PM1a_CNT bit definitions (ACPI 6.5 §4.8.3.2.1).
const SCI_EN: u16 = 1 << 0;
const SLP_TYP_SHIFT: u32 = 10;
const SLP_TYP_MASK: u16 = 0x7;
const SLP_EN: u16 = 1 << 13;

// 24-bit PM timer constants (ACPI 6.5 §4.8.3.3).
const TMR_MASK: u64 = 0x00ff_ffff;
const TMR_HALF_PERIOD: u64 = 1 << 23;

// Fallback keyboard controller command to pulse CPU reset.
const KBD_CMD_RESET: u8 = 0xfe;

/// ACPI fixed-hardware PM block and platform power/reset registers.
pub(crate) struct Pm {
    irqs: Irqs,
    frequency: u64,
    start: u64,
    sts: u16,
    en: u16,
    cnt: u16,
    next_toggle: u64,
    busy: Option<Busy>,
    ports: Option<PortsTable>,
    power: Arc<AtomicU8>,
}

impl Pm {
    /// Creates a new PM block anchored to `clock::now()` at tick rate `frequency`.
    pub(crate) fn new(irqs: &Irqs, frequency: u64, power: Arc<AtomicU8>) -> Self {
        let start = scale(clock::now(), PM_TIMER_HZ, frequency);
        let ports = irqs.ports_table();
        if let Some(p) = &ports {
            p.clock_freq.store(frequency, Ordering::Release);
            p.pm_timer_start.store(start, Ordering::Release);
            p.pm_cnt.store(u32::from(SCI_EN), Ordering::Release);
            p.enabled.fetch_or(PORTS_PM, Ordering::Release);
        }
        Self {
            irqs: irqs.clone(),
            frequency,
            start,
            sts: 0,
            en: 0,
            cnt: SCI_EN,
            next_toggle: TMR_HALF_PERIOD,
            busy: None,
            ports,
            power,
        }
    }

    fn elapsed_ticks(&self, v: u64) -> u64 {
        scale(v, PM_TIMER_HZ, self.frequency).saturating_sub(self.start)
    }

    fn sync_timer(&mut self, v: u64) -> u64 {
        let ticks = self.elapsed_ticks(v);
        if ticks >= self.next_toggle && self.sts & TMR_BIT == 0 {
            self.sts |= TMR_BIT;
            self.update_sci();
        }
        ticks
    }

    fn update_sci(&mut self) {
        let asserted = (self.sts & self.en & SCI_EVENTS) != 0;
        self.irqs.line(usize::from(platform::SCI_IRQ), asserted);

        let wait_timer = (self.en & TMR_BIT != 0) && (self.sts & TMR_BIT == 0);
        match (wait_timer, self.busy.is_some()) {
            (true, false) => self.busy = Some(self.irqs.busy()),
            (false, true) => self.busy = None,
            _ => {}
        }
    }
}

impl Device for Pm {
    fn read(&mut self, _vcpu: usize, offset: u64, size: u64) -> Option<u64> {
        if !matches!(size, 1 | 2 | 4) {
            return None;
        }
        let end = offset.checked_add(size)?;

        if end <= 4 {
            self.sync_timer(clock::now());
            let evt = u64::from(self.sts) | (u64::from(self.en) << 16);
            Some((evt >> (offset * 8)) & mask(size))
        } else if offset >= CNT && end <= CNT + 2 && size <= 2 {
            let shift = (offset - CNT) * 8;
            Some((u64::from(self.cnt) >> shift) & mask(size))
        } else if offset >= TIMER && end <= TIMER + 4 {
            let val24 = self.elapsed_ticks(clock::now()) & TMR_MASK;
            let shift = (offset - TIMER) * 8;
            Some((val24 >> shift) & mask(size))
        } else if offset == RESET_REG && size == 1 {
            Some(0)
        } else if offset == KBD_REG && size == 1 {
            Some(0xff)
        } else {
            None
        }
    }

    fn write(&mut self, _vcpu: usize, offset: u64, size: u64, value: u64) -> bool {
        if !matches!(size, 1 | 2 | 4) {
            return false;
        }
        let Some(end) = offset.checked_add(size) else {
            return false;
        };
        let v = value & mask(size);

        if end <= 4 {
            let ticks = self.elapsed_ticks(clock::now());
            if ticks >= self.next_toggle {
                self.sts |= TMR_BIT;
            }
            let shift = (offset * 8) as u32;
            let byte_mask = (mask(size) as u32) << shift;
            let written = (v as u32) << shift;

            let clear_sts = written as u16;
            if (clear_sts & TMR_BIT != 0) && (self.sts & TMR_BIT != 0) {
                self.next_toggle = (ticks + TMR_HALF_PERIOD) & !(TMR_HALF_PERIOD - 1);
            }
            self.sts &= !clear_sts;

            let en_mask = (byte_mask >> 16) as u16;
            let en_val = (written >> 16) as u16;
            self.en = (self.en & !en_mask) | (en_val & en_mask);

            self.update_sci();
            true
        } else if offset >= CNT && end <= CNT + 2 && size <= 2 {
            let shift = ((offset - CNT) * 8) as u32;
            let write_mask = (mask(size) as u16) << shift;
            let merged = (self.cnt & !write_mask) | ((v as u16) << shift);

            if merged & SLP_EN != 0 {
                let slp_typ = ((merged >> SLP_TYP_SHIFT) & SLP_TYP_MASK) as u8;
                if slp_typ != platform::S5_SLP_TYP {
                    return false;
                }
                let next_cnt = (merged | SCI_EN) & !SLP_EN;
                self.cnt = next_cnt;
                if let Some(p) = &self.ports {
                    p.pm_cnt.store(u32::from(next_cnt), Ordering::Release);
                }
                self.power.store(POWEROFF, Ordering::SeqCst);
            } else {
                let next_cnt = merged | SCI_EN;
                self.cnt = next_cnt;
                if let Some(p) = &self.ports {
                    p.pm_cnt.store(u32::from(next_cnt), Ordering::Release);
                }
            }
            true
        } else if offset >= TIMER && end <= TIMER + 4 {
            true
        } else if offset == RESET_REG && size == 1 {
            if v as u8 == platform::RESET_VALUE {
                self.power.store(RESET, Ordering::SeqCst);
            }
            true
        } else if offset == KBD_REG && size == 1 {
            if v as u8 == KBD_CMD_RESET {
                self.power.store(RESET, Ordering::SeqCst);
            }
            true
        } else {
            false
        }
    }
}

impl Timed for Pm {
    fn next(&self) -> Option<u64> {
        self.busy.as_ref().map(|_| {
            count_at(
                self.start.saturating_add(self.next_toggle),
                PM_TIMER_HZ,
                self.frequency,
            )
        })
    }

    fn fire(&mut self, at: u64) {
        self.sync_timer(clock::now().max(at));
        self.update_sci();
    }
}

/// Handle for asserting the fixed-hardware ACPI power button from host threads.
#[derive(Clone)]
pub struct PowerButton(Arc<clock::Inner<Pm>>);

impl PowerButton {
    /// Creates a power-button handle bound to the given PM timer instance.
    pub(crate) fn of(pm: &clock::Timer<Pm>) -> Self {
        Self(pm.inner())
    }

    /// Latches `PWRBTN_STS` and updates the SCI line.
    pub fn press(&self) {
        self.0.access(|pm| {
            pm.sts |= PWRBTN_BIT;
            pm.update_sci();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Devices;
    use crate::memory::Memory;
    use crate::uart::Uart;
    use std::sync::Mutex;

    const FREQ: u64 = 24_000_000;

    fn make_pm(full_backing: bool) -> (Pm, Irqs, Arc<AtomicU8>) {
        let mut devices = Devices::new(64 << 20);
        let (bytes, vcpus) = if full_backing {
            (natemu_abi::execution::BACKING_BYTES, 1)
        } else {
            (4096, 0)
        };
        let memory = Arc::new(Memory::with_size(bytes).unwrap());
        let uart = Arc::new(Mutex::new(Uart::new()));
        let irqs = crate::irq::install(&mut devices, &memory, vcpus, &uart).unwrap();
        let power = Arc::new(AtomicU8::new(0));
        let pm = Pm::new(&irqs, FREQ, power.clone());
        (pm, irqs, power)
    }

    #[test]
    fn initial_state_and_ports_table_mirror() {
        let (mut pm, irqs, _) = make_pm(true);
        assert_eq!(pm.read(0, 0, 2), Some(0));
        assert_eq!(pm.read(0, 2, 2), Some(0));
        assert_eq!(pm.read(0, CNT, 2), Some(u64::from(SCI_EN)));
        assert_eq!(pm.read(0, RESET_REG, 1), Some(0));
        assert_eq!(pm.read(0, KBD_REG, 1), Some(0xff));
        assert_eq!(pm.next(), None);
        assert_eq!(irqs.live(), 0);

        let ports = irqs.ports_table().expect("full backing has PortsTable");
        assert_ne!(ports.enabled.load(Ordering::Acquire) & PORTS_PM, 0);
        assert_eq!(ports.clock_freq.load(Ordering::Acquire), FREQ);
        assert_eq!(ports.pm_timer_start.load(Ordering::Acquire), pm.start);
        assert_eq!(ports.pm_cnt.load(Ordering::Acquire), u32::from(SCI_EN));
    }

    #[test]
    fn boundary_and_width_validation() {
        let (mut pm, _, _) = make_pm(false);
        for &(offset, size) in &[
            (0, 8),
            (3, 2),
            (4, 4),
            (5, 2),
            (6, 1),
            (7, 1),
            (8, 8),
            (10, 4),
            (11, 2),
            (RESET_REG, 2),
            (RESET_REG, 4),
            (KBD_REG, 2),
            (KBD_REG, 4),
            (0x20, 1),
        ] {
            assert_eq!(pm.read(0, offset, size), None, "read {offset:#x}+{size}");
            assert!(!pm.write(0, offset, size, 0), "write {offset:#x}+{size}");
        }
    }

    #[test]
    fn pm1_cnt_sci_en_sticky_and_s5_poweroff() {
        let (mut pm, irqs, power) = make_pm(true);
        let ports = irqs.ports_table().unwrap();

        // Attempting to clear SCI_EN keeps it set and mirrors to PortsTable.
        assert!(pm.write(0, CNT, 2, 0x0004));
        assert_eq!(pm.read(0, CNT, 2), Some(0x0005));
        assert_eq!(ports.pm_cnt.load(Ordering::Acquire), 0x0005);
        assert_eq!(power.load(Ordering::SeqCst), 0);

        // Unsupported sleep type (SLP_TYP != S5_SLP_TYP) with SLP_EN is refused without mutation.
        let bad_slp = u64::from(SLP_EN | (3 << SLP_TYP_SHIFT));
        assert!(!pm.write(0, CNT, 2, bad_slp));
        assert_eq!(pm.read(0, CNT, 2), Some(0x0005));
        assert_eq!(power.load(Ordering::SeqCst), 0);

        // Byte write to high byte of PM1a_CNT requesting S5 sets POWEROFF and clears write-only SLP_EN.
        let s5_hi = u64::from(((SLP_EN | (u16::from(platform::S5_SLP_TYP) << SLP_TYP_SHIFT)) >> 8) as u8);
        assert!(pm.write(0, CNT + 1, 1, s5_hi));
        assert_eq!(power.load(Ordering::SeqCst), POWEROFF);
        assert_eq!(pm.read(0, CNT, 2), Some(0x0005));
        assert_eq!(ports.pm_cnt.load(Ordering::Acquire), 0x0005);
    }

    #[test]
    fn reset_and_fallback_kbd_ports() {
        let (mut pm, _, power) = make_pm(false);

        // Non-matching writes are ignored.
        assert!(pm.write(0, RESET_REG, 1, u64::from(platform::RESET_VALUE ^ 1)));
        assert_eq!(power.load(Ordering::SeqCst), 0);
        assert!(pm.write(0, RESET_REG, 1, u64::from(platform::RESET_VALUE)));
        assert_eq!(power.load(Ordering::SeqCst), RESET);

        power.store(0, Ordering::SeqCst);
        assert!(pm.write(0, KBD_REG, 1, 0x00));
        assert_eq!(power.load(Ordering::SeqCst), 0);
        assert!(pm.write(0, KBD_REG, 1, 0xfe));
        assert_eq!(power.load(Ordering::SeqCst), RESET);
    }

    #[test]
    fn pm_timer_carry_sci_busy_guard_and_next_toggle() {
        let (mut pm, irqs, _) = make_pm(false);

        // PM_TMR writes are ignored and reads mask to 24 bits.
        assert!(pm.write(0, TIMER, 4, 0xdead_beef));
        assert_eq!(pm.read(0, TIMER + 3, 1), Some(0));

        // Enabling TMR_EN while TMR_STS is clear acquires the busy guard and schedules next().
        assert!(pm.write(0, 2, 2, u64::from(TMR_BIT)));
        assert_eq!(irqs.live(), 1);
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));
        let first_due = pm.next().expect("timer armed");

        // Firing at due time sets TMR_STS, asserts SCI, and drops the busy guard.
        pm.fire(first_due);
        assert_eq!(pm.read(0, 0, 2).unwrap() & u64::from(TMR_BIT), u64::from(TMR_BIT));
        assert!(irqs.level(usize::from(platform::SCI_IRQ)));
        assert_eq!(irqs.live(), 0);
        assert_eq!(pm.next(), None);

        // Simulate elapsed time past 2^23 + 123 ticks so clearing TMR_STS advances next_toggle to 2 * 2^23.
        pm.start = pm.start.saturating_sub(TMR_HALF_PERIOD + 123);
        let prev_toggle = pm.next_toggle;
        assert_eq!(prev_toggle, TMR_HALF_PERIOD);

        // Write-1-to-clear TMR_STS clears status, deasserts SCI, advances next_toggle, and re-arms busy guard.
        assert!(pm.write(0, 0, 2, u64::from(TMR_BIT)));
        assert_eq!(pm.read(0, 0, 2).unwrap() & u64::from(TMR_BIT), 0);
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));
        assert_eq!(pm.next_toggle, 2 * TMR_HALF_PERIOD);
        assert_eq!(irqs.live(), 1);
        assert!(pm.next().is_some());

        // Clearing TMR_STS when already clear does not advance next_toggle.
        assert!(pm.write(0, 0, 2, u64::from(TMR_BIT)));
        assert_eq!(pm.next_toggle, 2 * TMR_HALF_PERIOD);

        // Disabling TMR_EN releases the busy guard.
        assert!(pm.write(0, 2, 2, 0));
        assert_eq!(irqs.live(), 0);
        assert_eq!(pm.next(), None);
    }

    #[test]
    fn power_button_and_partial_evt_accesses() {
        let (pm, irqs, _) = make_pm(false);
        let mut timer = clock::Timer::new(pm, "pm-test");
        let button = PowerButton::of(&timer);

        // Enable PWRBTN_EN via a single-byte write to offset 3 (high byte of PM1_EN).
        assert!(timer.write(0, 3, 1, 0x01));
        assert_eq!(timer.read(0, 2, 2), Some(u64::from(PWRBTN_BIT)));
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));

        // Pressing the power button latches PWRBTN_STS and raises SCI on IRQ 9.
        button.press();
        assert_eq!(timer.read(0, 1, 1), Some(0x01));
        assert!(irqs.level(usize::from(platform::SCI_IRQ)));

        // Dword read of 0..4 returns PM1_STS | (PM1_EN << 16).
        assert_eq!(
            timer.read(0, 0, 4),
            Some(u64::from(PWRBTN_BIT) | (u64::from(PWRBTN_BIT) << 16))
        );

        // W1C via byte write to offset 1 clears PWRBTN_STS and drops SCI.
        assert!(timer.write(0, 1, 1, 0x01));
        assert_eq!(timer.read(0, 0, 2), Some(0));
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));
    }

    #[test]
    fn write_clears_tmr_sts_after_evaluating_pending_toggle() {
        let (mut pm, irqs, _) = make_pm(false);
        assert!(pm.write(0, 2, 2, u64::from(TMR_BIT)));
        assert_eq!(pm.next_toggle, TMR_HALF_PERIOD);

        // Advance past the first toggle without calling fire() or read() first.
        pm.start = pm.start.saturating_sub(TMR_HALF_PERIOD + 50);

        // Writing TMR_STS W1C evaluates ticks >= next_toggle first, so it advances next_toggle.
        assert!(pm.write(0, 0, 2, u64::from(TMR_BIT)));
        assert_eq!(pm.next_toggle, 2 * TMR_HALF_PERIOD);
        assert_eq!(pm.read(0, 0, 2).unwrap() & u64::from(TMR_BIT), 0);
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));
        assert_eq!(irqs.live(), 1);
    }

    #[test]
    fn sci_mask_and_non_sci_enable_bits() {
        let (mut pm, irqs, _) = make_pm(false);

        // All 16 bits of PM1_EN are stored; non-SCI bits do not assert SCI.
        assert!(pm.write(0, 2, 2, 0xffff));
        assert_eq!(pm.read(0, 2, 2), Some(0xffff));
        pm.sts = !SCI_EVENTS;
        pm.update_sci();
        assert!(!irqs.level(usize::from(platform::SCI_IRQ)));

        // Each SCI-capable bit asserts IRQ 9 when both status and enable are set.
        for bit in [TMR_BIT, GBL_BIT, PWRBTN_BIT, RTC_BIT] {
            pm.sts = bit;
            pm.en = bit;
            pm.update_sci();
            assert!(irqs.level(usize::from(platform::SCI_IRQ)), "bit {bit:#x}");

            assert!(pm.write(0, 0, 2, u64::from(bit)));
            assert!(!irqs.level(usize::from(platform::SCI_IRQ)), "cleared {bit:#x}");
        }
    }
}
