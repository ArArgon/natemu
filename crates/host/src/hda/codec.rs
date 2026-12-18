//! The HDA codec at address 0: one output path, written from the Intel High Definition Audio specification 1.0a
//! (section 7, "Codec Features and Requirements"). Four nodes: the root (NID 0), the audio function group (NID 1), a
//! stereo DAC (NID 2) and an output pin (NID 3) whose connection list is the DAC. No amplifiers, no presence detect, no
//! unsolicited responses: guests use software volume. Its vendor word 1AF4H with a device word no Linux codec table or
//! Windows INF claims, so both use their generic codec drivers. A pure function `verb -> response` over [`Codec`].

/// Vendor 1AF4H (the subsystem vendor natemu's PCI functions carry), device E001H.
pub const VENDOR_ID: u32 = 0x1af4_e001;
/// Revision 1.0, stepping 1.
const REVISION_ID: u32 = 0x0010_0100;
/// The audio function group's subsystem ID (F20H), as the controller's.
const SUBSYSTEM_ID: u32 = 0x1af4_1100;
/// Supported rates and sizes (parameter 0AH): 16-bit samples (bit 17), 48 kHz (bit 6).
pub const RATES: u32 = 0x0002_0040;
/// Supported stream formats (parameter 0BH): PCM.
const FORMATS: u32 = 0x1;
/// Supported power states (parameter 0FH): D0 and D3.
const POWER_STATES: u32 = 0x9;
/// The DAC's widget capabilities (parameter 09H): type 0 (audio output), stereo.
const DAC_CAPS: u32 = 0x0000_0001;
/// The pin's widget capabilities: type 4 (pin complex), connection list (bit 8), stereo.
const PIN_CAPS: u32 = 0x0040_0101;
/// The pin's capabilities (parameter 0CH): output capable (bit 4); no presence detect.
const PIN_OUTPUT: u32 = 0x10;
/// The pin's default configuration (F1CH): a jack (31:30 = 0) at the rear (29:24 = 01H), line out (23:20 = 0), 1/8"
/// (19:16 = 1), green (15:12 = 4), jack-detect override (bit 8), association 1, sequence 0.
pub const PIN_DEFAULT: u32 = 0x0101_4110;

pub const NID_ROOT: u8 = 0;
pub const NID_AFG: u8 = 1;
pub const NID_DAC: u8 = 2;
pub const NID_PIN: u8 = 3;

/// What the guest can set; everything else is fixed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Codec {
    /// Power state setting per node (705H), NIDs 1-3.
    power: [u8; 4],
    /// The DAC's stream and channel (706H).
    stream: u8,
    /// The DAC's converter format (2H).
    format: u16,
    /// The pin's widget control (707H).
    pin_control: u8,
    /// Unsolicited response control (708H) per node.
    unsol: [u8; 4],
    /// EAPD/BTL (70CH) per node.
    eapd: [u8; 4],
    /// Digital converter control (70DH/70EH) of the DAC.
    digital: u16,
    /// The pin's default configuration (71CH-71FH set its bytes).
    pin_default: u32,
    /// The AFG's subsystem ID (720H-723H set its bytes).
    subsystem: u32,
}
impl Default for Codec {
    fn default() -> Self {
        Codec {
            power: [0; 4],
            stream: 0,
            format: 0,
            pin_control: 0,
            unsol: [0; 4],
            eapd: [0; 4],
            digital: 0,
            pin_default: PIN_DEFAULT,
            subsystem: SUBSYSTEM_ID,
        }
    }
}

/// Byte `i` of `word` replaced by `b`.
fn set_byte(word: u32, i: u32, b: u8) -> u32 {
    word & !(0xff << (8 * i)) | u32::from(b) << (8 * i)
}

impl Codec {
    /// The response to `verb` (the CORB entry without the codec address: NID in bits 27:20, the verb in 19:0). A
    /// verb this codec does not implement answers 0, as an unimplemented verb of a real codec does.
    pub fn verb(&mut self, verb: u32) -> u32 {
        let nid = (verb >> 20 & 0xff) as u8;
        let payload = verb & 0xf_ffff;
        if nid > NID_PIN {
            return 0;
        }
        let n = usize::from(nid);
        // Verbs with a 16-bit payload have a 4-bit ID (19:16): 2H/AH converter format, 3H/BH amplifier.
        match payload >> 16 {
            0x2 if nid == NID_DAC => {
                self.format = payload as u16;
                return 0;
            }
            0xa if nid == NID_DAC => return u32::from(self.format),
            0x2..=0x5 | 0xa..=0xd => return 0,
            _ => {}
        }
        let (id, data) = (payload >> 8, (payload & 0xff) as u8);
        match id {
            0xf00 => self.parameter(nid, data),
            // Connection select: the pin's list has one entry, so the selection is always 0.
            0xf01 | 0x701 => 0,
            // The connection list: the pin's one entry, the DAC (short form, four entries per answer from `data`).
            0xf02 if nid == NID_PIN && data == 0 => u32::from(NID_DAC),
            0xf02 => 0,
            // Power state: the setting (3:0) and the actual state (7:4), which follows it at once.
            0xf05 if nid != NID_ROOT => u32::from(self.power[n]) * 0x11,
            0x705 if nid != NID_ROOT => {
                self.power[n] = data & 0xf;
                0
            }
            0xf06 if nid == NID_DAC => u32::from(self.stream),
            0x706 if nid == NID_DAC => {
                self.stream = data;
                0
            }
            0xf07 if nid == NID_PIN => u32::from(self.pin_control),
            0x707 if nid == NID_PIN => {
                self.pin_control = data;
                0
            }
            0xf08 => u32::from(self.unsol[n]),
            0x708 => {
                self.unsol[n] = data;
                0
            }
            // Pin sense: nothing present (no presence detect; the default configuration overrides jack detection).
            0xf09 => 0,
            0xf0c => u32::from(self.eapd[n]),
            0x70c => {
                self.eapd[n] = data;
                0
            }
            0xf0d if nid == NID_DAC => u32::from(self.digital),
            0x70d if nid == NID_DAC => {
                self.digital = self.digital & 0xff00 | u16::from(data);
                0
            }
            0x70e if nid == NID_DAC => {
                self.digital = self.digital & 0x00ff | u16::from(data) << 8;
                0
            }
            0xf1c if nid == NID_PIN => self.pin_default,
            0x71c..=0x71f if nid == NID_PIN => {
                self.pin_default = set_byte(self.pin_default, id - 0x71c, data);
                0
            }
            0xf20 if nid == NID_AFG => self.subsystem,
            0x720..=0x723 if nid == NID_AFG => {
                self.subsystem = set_byte(self.subsystem, id - 0x720, data);
                0
            }
            // Function reset of the AFG: every setting back to its power-on value.
            0x7ff if nid == NID_AFG => {
                *self = Codec::default();
                0
            }
            _ => 0,
        }
    }

    /// Get Parameter (F00H) `param` of node `nid`.
    fn parameter(&self, nid: u8, param: u8) -> u32 {
        match (nid, param) {
            (NID_ROOT, 0x00) => VENDOR_ID,
            (NID_ROOT, 0x02) => REVISION_ID,
            // Subordinate node count: the first node (23:16) and how many (7:0).
            (NID_ROOT, 0x04) => 1 << 16 | 1,
            (NID_AFG, 0x04) => u32::from(NID_DAC) << 16 | 2,
            // Function group type: audio (1), no unsolicited responses.
            (NID_AFG, 0x05) => 0x01,
            (NID_AFG, 0x08) => 0,
            (NID_AFG | NID_DAC, 0x0a) => RATES,
            (NID_AFG | NID_DAC, 0x0b) => FORMATS,
            (NID_AFG | NID_DAC | NID_PIN, 0x0f) => POWER_STATES,
            (NID_DAC, 0x09) => DAC_CAPS,
            (NID_PIN, 0x09) => PIN_CAPS,
            (NID_PIN, 0x0c) => PIN_OUTPUT,
            (NID_PIN, 0x0e) => 1,
            // GPIO count (11H), amplifier capabilities (0DH input, 12H output) and everything else: none.
            _ => 0,
        }
    }
    /// The converter format the guest set on the DAC.
    pub fn format(&self) -> u16 {
        self.format
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(c: &mut Codec, nid: u8, verb: u32) -> u32 {
        c.verb(u32::from(nid) << 20 | verb)
    }

    /// Every parameter a generic driver asks, per node.
    #[test]
    fn parameters_describe_one_output_path() {
        let mut c = Codec::default();
        assert_eq!(v(&mut c, 0, 0xf0000), VENDOR_ID);
        assert_eq!(v(&mut c, 0, 0xf0002), 0x0010_0100);
        assert_eq!(v(&mut c, 0, 0xf0004), 0x0001_0001);
        assert_eq!(v(&mut c, 1, 0xf0004), 0x0002_0002);
        assert_eq!(v(&mut c, 1, 0xf0005), 1);
        assert_eq!(v(&mut c, 1, 0xf0008), 0);
        assert_eq!(v(&mut c, 1, 0xf000a), 0x0002_0040);
        assert_eq!(v(&mut c, 1, 0xf000b), 1);
        assert_eq!(v(&mut c, 1, 0xf000f), 0x9);
        assert_eq!(v(&mut c, 1, 0xf0011), 0);
        assert_eq!(v(&mut c, 1, 0xf000d), 0);
        assert_eq!(v(&mut c, 1, 0xf0012), 0);
        assert_eq!(v(&mut c, 2, 0xf0009), 1, "DAC: audio output, stereo");
        assert_eq!(v(&mut c, 3, 0xf0009), 0x0040_0101, "pin complex, connection list, stereo");
        assert_eq!(v(&mut c, 3, 0xf000c), 0x10, "output capable, no presence detect");
        assert_eq!(v(&mut c, 3, 0xf000e), 1);
        assert_eq!(v(&mut c, 3, 0xf0012), 0, "no output amplifier");
        assert_eq!(v(&mut c, 3, 0xf0200), 2, "the connection list: the DAC");
        assert_eq!(v(&mut c, 3, 0xf0204), 0);
        assert_eq!(v(&mut c, 3, 0xf1c00), PIN_DEFAULT);
        assert_eq!(v(&mut c, 1, 0xf2000), 0x1af4_1100);
        assert_eq!(v(&mut c, 4, 0xf0000), 0, "no node 4");
        assert_eq!(v(&mut c, 3, 0xf0900), 0, "nothing present");
    }

    /// The settable verbs read back what was set; amplifier verbs answer 0; function reset clears every setting.
    #[test]
    fn settings_read_back_and_function_reset_clears_them() {
        let mut c = Codec::default();
        assert_eq!(v(&mut c, 2, 0x20011), 0);
        assert_eq!((v(&mut c, 2, 0xa0000), c.format()), (0x0011, 0x0011));
        assert_eq!(v(&mut c, 2, 0x70610), 0);
        assert_eq!(v(&mut c, 2, 0xf0600), 0x10);
        assert_eq!(v(&mut c, 3, 0x70740), 0);
        assert_eq!(v(&mut c, 3, 0xf0700), 0x40);
        assert_eq!(v(&mut c, 1, 0x70503), 0);
        assert_eq!(v(&mut c, 1, 0xf0500), 0x33, "setting and actual state D3");
        assert_eq!(v(&mut c, 3, 0x70802), 0);
        assert_eq!(v(&mut c, 3, 0xf0800), 0x02);
        assert_eq!(v(&mut c, 3, 0x70c02), 0);
        assert_eq!(v(&mut c, 3, 0xf0c00), 0x02);
        assert_eq!(v(&mut c, 2, 0x70d01), 0);
        assert_eq!(v(&mut c, 2, 0x70e05), 0);
        assert_eq!(v(&mut c, 2, 0xf0d00), 0x0501);
        assert_eq!(v(&mut c, 3, 0x71f40), 0);
        assert_eq!(v(&mut c, 3, 0xf1c00), 0x4001_4110);
        assert_eq!(v(&mut c, 1, 0x72034), 0);
        assert_eq!(v(&mut c, 1, 0xf2000), 0x1af4_1134);
        assert_eq!(v(&mut c, 3, 0x70100), 0);
        assert_eq!(v(&mut c, 3, 0xf0100), 0);
        assert_eq!(v(&mut c, 3, 0x3b07f), 0, "set amplifier: ignored");
        assert_eq!(v(&mut c, 3, 0xba000), 0, "get amplifier: 0");
        assert_ne!(c, Codec::default());
        assert_eq!(v(&mut c, 1, 0x7ff00), 0);
        assert_eq!(c, Codec::default());
        assert_eq!(v(&mut c, 0, 0x12345), 0, "an unknown verb answers 0");
    }
}
