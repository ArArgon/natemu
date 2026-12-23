//! Legacy IBM VGA I/O register file (`0x3B0..=0x3DF`) for VGA-compatible display functions ([`super::Display::virtio`],
//! PCI class `030000H`).
//!
//! Covers the standard Sequencer (`3C4/3C5`), Graphics Controller (`3CE/3CF`), CRTC (`3B4/3B5`, `3D4/3D5`), Attribute
//! Controller (`3C0/3C1`), Miscellaneous Output (`3C2/3CC`), Feature Control (`3BA/3CA/3DA`), Input Status (`3C2/3BA/3DA`),
//! and DAC palette (`3C6..=3C9`) registers. Multi-byte accesses split little-endian byte by byte so 16-bit index+data
//! `outw` writes (e.g. `outw(0x3CE, ...)`) match consecutive byte writes.
use crate::devices::Device;

/// Base I/O port of the legacy VGA register range (`0x3B0..=0x3DF`).
pub const PORT_BASE: u32 = 0x3b0;
/// Number of legacy VGA I/O ports (`0x3B0..=0x3DF`).
pub const PORT_COUNT: u32 = 0x30;

/// Sequencer register write masks (`SR0..SR4`; indices `5..=7` read 0).
const SR_MASK: [u8; 8] = [0x03, 0x3d, 0x0f, 0x3f, 0x0e, 0x00, 0x00, 0x00];

/// Standard IBM VGA register state (no planar scanout; guests using VBE/GOP draw to BAR0).
pub struct Vga {
    msr: u8,
    fcr: u8,
    ar_index: u8,
    ar_flip_flop: bool,
    ar: [u8; 21],
    sr_index: u8,
    sr: [u8; 8],
    gr_index: u8,
    gr: [u8; 9],
    cr_index: u8,
    cr: [u8; 25],
    dac_mask: u8,
    dac_state: u8,
    dac_read_index: u8,
    dac_write_index: u8,
    dac_sub_index: u8,
    palette: [u8; 768],
    st01: u8,
}

impl Default for Vga {
    fn default() -> Self {
        Self::new()
    }
}

impl Vga {
    pub fn new() -> Self {
        Self {
            msr: 0,
            fcr: 0,
            ar_index: 0,
            ar_flip_flop: false,
            ar: [0; 21],
            sr_index: 0,
            sr: [0; 8],
            gr_index: 0,
            gr: [0; 9],
            cr_index: 0,
            cr: [0; 25],
            dac_mask: 0xff,
            dac_state: 0,
            dac_read_index: 0,
            dac_write_index: 0,
            dac_sub_index: 0,
            palette: [0; 768],
            st01: 0,
        }
    }

    /// Reads one byte from VGA I/O `port` (`0x3B0..=0x3DF`).
    pub fn read_port(&mut self, port: u16) -> u8 {
        match port {
            0x3c0 => self.ar_index,
            0x3c1 => {
                let idx = (self.ar_index & 0x1f) as usize;
                self.ar.get(idx).copied().unwrap_or(0)
            }
            0x3c2 => 0x00, // Input Status 0
            0x3c4 => self.sr_index,
            0x3c5 => self.sr.get(self.sr_index as usize).copied().unwrap_or(0),
            0x3c6 => self.dac_mask,
            0x3c7 => self.dac_state,
            0x3c8 => self.dac_write_index,
            0x3c9 => {
                let idx = usize::from(self.dac_read_index) * 3 + usize::from(self.dac_sub_index);
                let val = self.palette[idx];
                self.dac_sub_index += 1;
                if self.dac_sub_index == 3 {
                    self.dac_sub_index = 0;
                    self.dac_read_index = self.dac_read_index.wrapping_add(1);
                }
                val
            }
            0x3ca => self.fcr,
            0x3cc => self.msr,
            0x3ce => self.gr_index,
            0x3cf => self.gr.get(self.gr_index as usize).copied().unwrap_or(0),
            0x3b4 | 0x3d4 if (port == 0x3d4) == (self.msr & 1 != 0) => self.cr_index,
            0x3b5 | 0x3d5 if (port == 0x3d5) == (self.msr & 1 != 0) => {
                self.cr.get(self.cr_index as usize).copied().unwrap_or(0)
            }
            0x3ba | 0x3da if (port == 0x3da) == (self.msr & 1 != 0) => {
                self.ar_flip_flop = false;
                self.st01 ^= 0x09;
                self.st01
            }
            _ => 0xff,
        }
    }

    /// Writes one byte to VGA I/O `port` (`0x3B0..=0x3DF`).
    pub fn write_port(&mut self, port: u16, val: u8) {
        match port {
            0x3c0 => {
                if !self.ar_flip_flop {
                    self.ar_index = val & 0x3f;
                } else {
                    let idx = (self.ar_index & 0x1f) as usize;
                    if let Some(slot) = self.ar.get_mut(idx) {
                        *slot = val;
                    }
                }
                self.ar_flip_flop = !self.ar_flip_flop;
            }
            0x3c2 => self.msr = val,
            0x3c4 => self.sr_index = val & 7,
            0x3c5 => {
                let idx = self.sr_index as usize;
                if let Some(slot) = self.sr.get_mut(idx) {
                    *slot = val & SR_MASK[idx];
                }
            }
            0x3c6 => self.dac_mask = val,
            0x3c7 => {
                self.dac_read_index = val;
                self.dac_sub_index = 0;
                self.dac_state = 3;
            }
            0x3c8 => {
                self.dac_write_index = val;
                self.dac_sub_index = 0;
                self.dac_state = 0;
            }
            0x3c9 => {
                let idx = usize::from(self.dac_write_index) * 3 + usize::from(self.dac_sub_index);
                self.palette[idx] = val & 0x3f;
                self.dac_sub_index += 1;
                if self.dac_sub_index == 3 {
                    self.dac_sub_index = 0;
                    self.dac_write_index = self.dac_write_index.wrapping_add(1);
                }
            }
            0x3ce => self.gr_index = val,
            0x3cf => {
                if let Some(slot) = self.gr.get_mut(self.gr_index as usize) {
                    *slot = val;
                }
            }
            0x3b4 | 0x3d4 if (port == 0x3d4) == (self.msr & 1 != 0) => self.cr_index = val,
            0x3b5 | 0x3d5 if (port == 0x3d5) == (self.msr & 1 != 0) => {
                if let Some(slot) = self.cr.get_mut(self.cr_index as usize) {
                    *slot = val;
                }
            }
            0x3ba | 0x3da if (port == 0x3da) == (self.msr & 1 != 0) => self.fcr = val,
            _ => {}
        }
    }
}

impl Device for Vga {
    fn read(&mut self, _vcpu: usize, offset: u64, size: u64) -> Option<u64> {
        if !matches!(size, 1 | 2 | 4) || offset + size > u64::from(PORT_COUNT) {
            return None;
        }
        let mut out = 0u64;
        for k in 0..size {
            let port = (PORT_BASE as u64 + offset + k) as u16;
            out |= u64::from(self.read_port(port)) << (8 * k);
        }
        Some(out)
    }

    fn write(&mut self, _vcpu: usize, offset: u64, size: u64, value: u64) -> bool {
        if !matches!(size, 1 | 2 | 4) || offset + size > u64::from(PORT_COUNT) {
            return false;
        }
        for k in 0..size {
            let port = (PORT_BASE as u64 + offset + k) as u16;
            self.write_port(port, (value >> (8 * k)) as u8);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_vga_is_present_probe_reads_back() {
        let mut v = Vga::new();
        // Graphics Controller Read Map Select (GR4) and Bit Mask (GR8).
        v.write_port(0x3ce, 4);
        assert_eq!(v.read_port(0x3ce), 4);
        v.write_port(0x3cf, 3);
        assert_eq!(v.read_port(0x3cf), 3);
        v.write_port(0x3ce, 8);
        for pat in [0xbbu8, 0x5d, 0x2e, 0x17, 0x0b, 0x05, 0x02, 0x01] {
            v.write_port(0x3cf, pat);
            assert_eq!(v.read_port(0x3cf), pat);
        }
        // Sequencer Memory Mode (SR4) via 16-bit outw.
        assert!(v.write(0, 0x3c4 - u64::from(PORT_BASE), 2, 0x0804));
        assert_eq!(v.read(0, 0x3c4 - u64::from(PORT_BASE), 2), Some(0x0804));
    }

    #[test]
    fn attribute_flip_flop_resets_on_3da_and_dac_auto_increments() {
        let mut v = Vga::new();
        v.write_port(0x3c2, 0x01); // color CRTC / 3DA
        assert_eq!(v.read_port(0x3cc), 0x01);
        let a = v.read_port(0x3da);
        let b = v.read_port(0x3da);
        assert_ne!(a & 0x09, b & 0x09, "retrace status toggles");
        v.write_port(0x3c0, 0x10);
        v.write_port(0x3c0, 0x41);
        assert_eq!(v.read_port(0x3c1), 0x41);
        // DAC palette round-trip.
        v.write_port(0x3c8, 1);
        v.write_port(0x3c9, 0x10);
        v.write_port(0x3c9, 0x20);
        v.write_port(0x3c9, 0x30);
        v.write_port(0x3c7, 1);
        assert_eq!((v.read_port(0x3c9), v.read_port(0x3c9), v.read_port(0x3c9)), (0x10, 0x20, 0x30));
    }
}
