//! ATAPI CD-ROM personality (ATA PACKET wrapper + SCSI MMC commands).

use super::{
    CommandPlan, D2hFis, STS_DRDY, STS_DSC,
    ata::{finalize_identify, put_ata_string, set_word},
};

pub(super) const SECTOR_SIZE: u64 = 2048;

const SENSE_NOT_READY: u8 = 0x02;
const SENSE_ILLEGAL_REQUEST: u8 = 0x05;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

fn atapi_ok() -> D2hFis {
    D2hFis {
        status: STS_DRDY | STS_DSC,
        lba_mid: 0x14,
        lba_high: 0xEB,
        count_low: 0x03, // CoD | IO: command completed
        ..Default::default()
    }
}

fn atapi_error(sense: &mut Sense, key: u8, asc: u8, ascq: u8) -> D2hFis {
    *sense = Sense { key, asc, ascq };
    D2hFis {
        lba_mid: 0x14,
        lba_high: 0xEB,
        count_low: 0x03,
        ..D2hFis::error(key << 4)
    }
}

pub(super) fn medium_error(sense: &mut Sense) -> D2hFis {
    atapi_error(sense, 0x03, 0x11, 0x00)
}

fn check_condition(sense: &mut Sense, key: u8, asc: u8, ascq: u8) -> CommandPlan {
    CommandPlan::Complete {
        data: Vec::new(),
        pio: false,
        fis: atapi_error(sense, key, asc, ascq),
    }
}

fn abrt_with_sig() -> CommandPlan {
    CommandPlan::Complete {
        data: Vec::new(),
        pio: false,
        fis: D2hFis {
            lba_low: 0x01,
            lba_mid: 0x14,
            lba_high: 0xEB,
            count_low: 0x01,
            ..D2hFis::error(0x04)
        },
    }
}

fn identify_packet_device(id: &[u8; 20]) -> [u8; 512] {
    let mut buf = [0u8; 512];
    set_word(&mut buf, 0, 0x85C0); // ATAPI CD-ROM (0x05), removable, 12B CDB
    put_ata_string(&mut buf[20..40], id);
    put_ata_string(&mut buf[46..54], b"1.0");
    put_ata_string(&mut buf[54..94], b"natemu SATA CD-ROM");
    set_word(&mut buf, 49, 0x0F00); // DMA + LBA + IORDY
    set_word(&mut buf, 53, 0x0007);
    set_word(&mut buf, 63, 0x0007); // MWDMA 0..2
    set_word(&mut buf, 64, 0x0003); // PIO 3..4
    set_word(&mut buf, 65, 120);
    set_word(&mut buf, 66, 120);
    set_word(&mut buf, 67, 120);
    set_word(&mut buf, 68, 120);
    set_word(&mut buf, 76, 0x000E); // SATA Gen1/Gen2/Gen3
    set_word(&mut buf, 80, 0x01F0);
    set_word(&mut buf, 82, 0x0010); // PACKET feature set supported
    set_word(&mut buf, 83, 0x4000);
    set_word(&mut buf, 84, 0x4000);
    set_word(&mut buf, 85, 0x0010);
    set_word(&mut buf, 86, 0x0000);
    set_word(&mut buf, 87, 0x4000);
    set_word(&mut buf, 88, 0x407F); // UDMA 0..6, mode 6 active
    set_word(&mut buf, 222, 0x107F); // SATA Rev 3.0
    finalize_identify(&mut buf);
    buf
}

fn lba_to_msf(lba: u32) -> [u8; 4] {
    let frames = lba.saturating_add(150);
    let m = (frames / (75 * 60)).min(255) as u8;
    let s = ((frames / 75) % 60) as u8;
    let f = (frames % 75) as u8;
    [0, m, s, f]
}

fn complete_data(data: Vec<u8>, alloc_len: usize, prdt_bytes: usize, pio: bool) -> CommandPlan {
    let n = data.len().min(alloc_len).min(prdt_bytes);
    CommandPlan::Complete {
        data: data[..n].to_vec(),
        pio: pio && n > 0,
        fis: atapi_ok(),
    }
}

fn decode_inquiry(
    acmd: &[u8; 16],
    id: &[u8; 20],
    sense: &mut Sense,
) -> Result<Vec<u8>, CommandPlan> {
    let evpd = acmd[1] & 1 != 0;
    let page = acmd[2];
    if !evpd {
        if page != 0 {
            return Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00));
        }
        let mut resp = vec![0u8; 36];
        resp[0] = 0x05; // CD/DVD-ROM
        resp[1] = 0x80; // RMB = 1 (removable)
        resp[2] = 0x05; // SPC-3
        resp[3] = 0x02; // Response data format 2
        resp[4] = 31; // Additional length (36 - 5)
        resp[8..16].copy_from_slice(b"natemu  ");
        resp[16..32].copy_from_slice(b"natemu CD-ROM   ");
        resp[32..36].copy_from_slice(b"1.0 ");
        return Ok(resp);
    }

    match page {
        0x00 => Ok(vec![0x05, 0x00, 0x00, 0x03, 0x00, 0x80, 0x83]),
        0x80 => {
            let mut resp = Vec::with_capacity(24);
            resp.extend_from_slice(&[0x05, 0x80, 0x00, 20]);
            resp.extend_from_slice(id);
            Ok(resp)
        }
        0x83 => {
            // T10 Vendor ID designator (8B vendor + 20B serial = 28B)
            let mut resp = Vec::with_capacity(36);
            resp.extend_from_slice(&[0x05, 0x83, 0x00, 32]);
            resp.extend_from_slice(&[0x02, 0x01, 0x00, 28]);
            resp.extend_from_slice(b"natemu  ");
            resp.extend_from_slice(id);
            Ok(resp)
        }
        _ => Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00)),
    }
}

fn mode_page(page: u8, changeable: bool) -> Option<Vec<u8>> {
    let mut p = match page {
        0x01 => vec![0x01, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        0x2A => {
            let mut m = vec![0u8; 28];
            m[0] = 0x2A;
            m[1] = 26;
            m[2] = 0x3F; // CD-R/RW/DVD-ROM/R/RAM read
            m[4] = 0x71; // Mode 2 Form 1/2, multisession, audio play
            m[6] = 0x29; // Tray loading, eject, lock
            m[8..10].copy_from_slice(&0x1B90u16.to_be_bytes()); // Max speed KB/s
            m[10..12].copy_from_slice(&0x0100u16.to_be_bytes()); // Volume levels
            m[12..14].copy_from_slice(&0x0800u16.to_be_bytes()); // Buffer 2048 KB
            m[14..16].copy_from_slice(&0x1B90u16.to_be_bytes()); // Current speed
            m
        }
        _ => return None,
    };
    if changeable {
        p[2..].fill(0);
    }
    Some(p)
}

fn decode_mode_sense(
    acmd: &[u8; 16],
    ten_byte: bool,
    sense: &mut Sense,
) -> Result<Vec<u8>, CommandPlan> {
    let pc = (acmd[2] >> 6) & 0x03;
    let page = acmd[2] & 0x3F;
    if pc == 3 {
        return Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x39, 0x00));
    }
    let changeable = pc == 1;
    let mut pages = Vec::new();
    if page == 0x3F {
        pages.extend(mode_page(0x01, changeable).unwrap());
        pages.extend(mode_page(0x2A, changeable).unwrap());
    } else {
        let Some(p) = mode_page(page, changeable) else {
            return Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00));
        };
        pages.extend(p);
    }

    let mut resp = if ten_byte {
        let len = (6 + pages.len()) as u16;
        let mut hdr = vec![0u8; 8];
        hdr[0..2].copy_from_slice(&len.to_be_bytes());
        hdr[2] = 0x70; // CD-ROM media type
        hdr[3] = 0x80; // WP = 1 (read-only medium)
        hdr
    } else {
        let len = (3 + pages.len()) as u8;
        vec![len, 0x70, 0x80 /* WP = 1 */, 0x00]
    };
    resp.extend(pages);
    Ok(resp)
}

fn decode_read_toc(
    acmd: &[u8; 16],
    blocks: u64,
    sense: &mut Sense,
) -> Result<Vec<u8>, CommandPlan> {
    let msf = acmd[1] & 0x02 != 0;
    let fmt = if acmd[2] & 0x0F != 0 {
        acmd[2] & 0x0F
    } else {
        acmd[9] >> 6
    };
    let track = acmd[6];
    let leadout = blocks.min(u32::MAX as u64) as u32;
    let addr = |lba: u32| -> [u8; 4] {
        if msf {
            lba_to_msf(lba)
        } else {
            lba.to_be_bytes()
        }
    };

    match fmt {
        0 => {
            if track > 1 && track != 0xAA {
                return Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00));
            }
            let mut resp = vec![0u8; 4];
            if track <= 1 {
                resp.extend_from_slice(&[0x00, 0x14, 0x01, 0x00]);
                resp.extend_from_slice(&addr(0));
            }
            resp.extend_from_slice(&[0x00, 0x14, 0xAA, 0x00]);
            resp.extend_from_slice(&addr(leadout));
            let len = (resp.len() - 2) as u16;
            resp[0..2].copy_from_slice(&len.to_be_bytes());
            resp[2] = 1;
            resp[3] = 1;
            Ok(resp)
        }
        1 => {
            let mut resp = vec![0x00, 0x0A, 0x01, 0x01, 0x00, 0x14, 0x01, 0x00];
            resp.extend_from_slice(&addr(0));
            Ok(resp)
        }
        2 => {
            // Full TOC (always MSF in Q-subchannel descriptors)
            let lo = lba_to_msf(leadout);
            let mut resp = vec![0x00, 46, 0x01, 0x01];
            resp.extend_from_slice(&[1, 0x14, 0, 0xA0, 0, 0, 0, 0, 1, 0, 0]);
            resp.extend_from_slice(&[1, 0x14, 0, 0xA1, 0, 0, 0, 0, 1, 0, 0]);
            resp.extend_from_slice(&[1, 0x14, 0, 0xA2, 0, 0, 0, 0, lo[1], lo[2], lo[3]]);
            resp.extend_from_slice(&[1, 0x14, 0, 0x01, 0, 0, 0, 0, 0, 2, 0]);
            Ok(resp)
        }
        _ => Err(check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00)),
    }
}

fn decode_get_configuration(acmd: &[u8; 16], capacity: u64) -> Vec<u8> {
    let rt = acmd[1] & 0x03;
    let start = u16::from_be_bytes([acmd[2], acmd[3]]);
    let profile: u16 = if capacity == 0 {
        0x0000 // no disc
    } else if capacity > 700 * 1024 * 1024 {
        0x0010 // DVD-ROM
    } else {
        0x0008 // CD-ROM
    };

    let dvd_cur = u8::from(profile == 0x0010);
    let cd_cur = u8::from(profile == 0x0008);
    let features: &[(u16, bool, &[u8])] = &[
        (
            0x0000,
            true,
            &[
                0x00, 0x00, 0x03, 8, // Profile List
                0x00, 0x10, dvd_cur, 0, // DVD-ROM
                0x00, 0x08, cd_cur, 0, // CD-ROM
            ],
        ),
        (
            0x0001,
            true,
            &[
                0x00, 0x01, 0x0B, 8, // Core
                0x00, 0x00, 0x00, 0x02, // ATAPI physical interface
                0x00, 0x00, 0x00, 0x00,
            ],
        ),
        (
            0x0002,
            true,
            &[0x00, 0x02, 0x07, 4, 0x02, 0x00, 0x00, 0x00], // Morphing
        ),
        (
            0x0003,
            true,
            &[0x00, 0x03, 0x03, 4, 0x29, 0x00, 0x00, 0x00], // Removable Medium
        ),
        (
            0x001E,
            profile == 0x0008,
            &[0x00, 0x1E, 0x02 | cd_cur, 4, 0x00, 0x00, 0x00, 0x00], // CD Read
        ),
        (
            0x001F,
            profile == 0x0010,
            &[0x00, 0x1F, 0x02 | dvd_cur, 4, 0x00, 0x00, 0x00, 0x00], // DVD Read
        ),
    ];

    let mut resp = vec![0u8; 8];
    for &(code, current, desc) in features {
        let include = match rt {
            0 => code >= start,
            1 => current && code >= start,
            2 => code == start,
            _ => false,
        };
        if include {
            resp.extend_from_slice(desc);
        }
    }
    let data_len = (resp.len() - 4) as u32;
    resp[0..4].copy_from_slice(&data_len.to_be_bytes());
    resp[6..8].copy_from_slice(&profile.to_be_bytes());
    resp
}

fn decode_packet(
    acmd: &[u8; 16],
    prdt_bytes: usize,
    capacity: u64,
    id: &[u8; 20],
    pio: bool,
    sense: &mut Sense,
) -> CommandPlan {
    let blocks = capacity.div_ceil(SECTOR_SIZE);
    let ok_zero = |sense: &mut Sense| {
        *sense = Sense::default();
        CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: atapi_ok(),
        }
    };

    match acmd[0] {
        // An empty drive (capacity 0): whatever needs the disc is refused with MEDIUM NOT PRESENT.
        0x00 | 0x25 | 0x28 | 0x42 | 0x43 | 0x51 | 0x52 | 0x9E | 0xA8 if capacity == 0 => {
            check_condition(sense, SENSE_NOT_READY, 0x3A, 0x00)
        }
        // TEST UNIT READY
        0x00 => ok_zero(sense),
        // REQUEST SENSE
        0x03 => {
            let alloc_len = acmd[4] as usize;
            let mut resp = vec![0u8; 18];
            resp[0] = 0x70;
            resp[2] = sense.key & 0x0F;
            resp[7] = 10;
            resp[12] = sense.asc;
            resp[13] = sense.ascq;
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // INQUIRY
        0x12 => {
            let alloc_len = u16::from_be_bytes([acmd[3], acmd[4]]) as usize;
            match decode_inquiry(acmd, id, sense) {
                Ok(resp) => {
                    *sense = Sense::default();
                    complete_data(resp, alloc_len, prdt_bytes, pio)
                }
                Err(plan) => plan,
            }
        }
        // MODE SENSE (6) / MODE SENSE (10)
        0x1A => {
            let alloc_len = acmd[4] as usize;
            match decode_mode_sense(acmd, false, sense) {
                Ok(resp) => {
                    *sense = Sense::default();
                    complete_data(resp, alloc_len, prdt_bytes, pio)
                }
                Err(plan) => plan,
            }
        }
        0x5A => {
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            match decode_mode_sense(acmd, true, sense) {
                Ok(resp) => {
                    *sense = Sense::default();
                    complete_data(resp, alloc_len, prdt_bytes, pio)
                }
                Err(plan) => plan,
            }
        }
        // START STOP UNIT / PREVENT ALLOW MEDIUM REMOVAL
        0x1B | 0x1E => ok_zero(sense),
        // READ CAPACITY (10)
        0x25 => {
            let last_lba = blocks.saturating_sub(1).min(u32::MAX as u64) as u32;
            let mut resp = Vec::with_capacity(8);
            resp.extend_from_slice(&last_lba.to_be_bytes());
            resp.extend_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
            *sense = Sense::default();
            complete_data(resp, 8, prdt_bytes, pio)
        }
        // READ CAPACITY (16)
        0x9E => {
            if acmd[1] & 0x1F != 0x10 {
                return check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00);
            }
            let alloc_len = u32::from_be_bytes(acmd[10..14].try_into().unwrap()) as usize;
            let last_lba = blocks.saturating_sub(1);
            let mut resp = vec![0u8; 32];
            resp[0..8].copy_from_slice(&last_lba.to_be_bytes());
            resp[8..12].copy_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // READ (10) / READ (12)
        0x28 | 0xA8 => {
            let lba = u64::from(u32::from_be_bytes(acmd[2..6].try_into().unwrap()));
            let count = if acmd[0] == 0x28 {
                u64::from(u16::from_be_bytes(acmd[7..9].try_into().unwrap()))
            } else {
                u64::from(u32::from_be_bytes(acmd[6..10].try_into().unwrap()))
            };
            if lba.checked_add(count).is_none_or(|end| end > blocks) {
                return check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x21, 0x00);
            }
            let Some(byte_len) = count.checked_mul(SECTOR_SIZE) else {
                return check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x21, 0x00);
            };
            let xfer_len = (byte_len as usize).min(prdt_bytes);
            *sense = Sense::default();
            if xfer_len == 0 {
                return CommandPlan::Complete {
                    data: Vec::new(),
                    pio: false,
                    fis: atapi_ok(),
                };
            }
            CommandPlan::Read {
                offset: lba * SECTOR_SIZE,
                xfer_len,
                read_cap: capacity,
                pio,
                fis: atapi_ok(),
            }
        }
        // READ SUB-CHANNEL
        0x42 => {
            let subq = acmd[2] & 0x40 != 0;
            let fmt = acmd[3];
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            let resp = if subq && fmt == 0x01 {
                let mut r = vec![0u8; 16];
                r[1] = 0x15; // No current audio status
                r[3] = 12; // Sub-channel data length
                r[4] = 0x01; // Format 1: current position
                r[5] = 0x14; // Data track
                r[6] = 0x01; // Track 1
                r[7] = 0x01; // Index 1
                if acmd[1] & 0x02 != 0 {
                    let msf = lba_to_msf(0);
                    r[8..12].copy_from_slice(&msf);
                    r[12..16].copy_from_slice(&[0, 0, 0, 0]);
                }
                r
            } else {
                vec![0x00, 0x15, 0x00, 0x00]
            };
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // READ TOC/PMA/ATIP
        0x43 => {
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            match decode_read_toc(acmd, blocks, sense) {
                Ok(resp) => {
                    *sense = Sense::default();
                    complete_data(resp, alloc_len, prdt_bytes, pio)
                }
                Err(plan) => plan,
            }
        }
        // GET CONFIGURATION
        0x46 => {
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            let resp = decode_get_configuration(acmd, capacity);
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // GET EVENT STATUS NOTIFICATION
        0x4A => {
            if acmd[1] & 0x01 == 0 {
                return check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00);
            }
            let notify_mask = acmd[4];
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            let resp = if notify_mask & 0x10 != 0 {
                vec![
                    0x00, 0x04, 0x04, 0x10, 0x00, if capacity == 0 { 0x00 } else { 0x02 }, /* Media Present */
                    0x00, 0x00,
                ]
            } else {
                vec![0x00, 0x00, 0x80 /* NEA */, 0x10]
            };
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // READ DISC INFORMATION
        0x51 => {
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            let mut resp = vec![0u8; 34];
            resp[0..2].copy_from_slice(&32u16.to_be_bytes());
            resp[2] = 0x02 | 0x0C; // Disc Status = Complete | Last Session Status = Complete
            resp[3] = 1; // First track
            resp[4] = 1; // Sessions LSB
            resp[5] = 1; // First track in last session
            resp[6] = 1; // Last track in last session
            resp[7] = 0x20; // URU = 1
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // READ TRACK INFORMATION
        0x52 => {
            let addr_type = acmd[1] & 0x03;
            let addr = u32::from_be_bytes(acmd[2..6].try_into().unwrap());
            let alloc_len = u16::from_be_bytes([acmd[7], acmd[8]]) as usize;
            let valid = match addr_type {
                0 => u64::from(addr) < blocks || addr == 0,
                1 | 2 => addr == 1,
                _ => false,
            };
            if !valid {
                return check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x24, 0x00);
            }
            let mut resp = vec![0u8; 36];
            resp[0..2].copy_from_slice(&34u16.to_be_bytes());
            resp[2] = 1; // Track 1
            resp[3] = 1; // Session 1
            resp[5] = 0x04; // Track Mode = Data
            resp[6] = 0x01; // Data Mode = 1
            let size = blocks.min(u32::MAX as u64) as u32;
            resp[24..28].copy_from_slice(&size.to_be_bytes());
            *sense = Sense::default();
            complete_data(resp, alloc_len, prdt_bytes, pio)
        }
        // MECHANISM STATUS
        0xBD => {
            let alloc_len = u16::from_be_bytes([acmd[8], acmd[9]]) as usize;
            *sense = Sense::default();
            complete_data(vec![0u8; 8], alloc_len, prdt_bytes, pio)
        }
        _ => check_condition(sense, SENSE_ILLEGAL_REQUEST, 0x20, 0x00),
    }
}

pub(super) fn decode(
    cfis: &[u8; 64],
    acmd: &[u8; 16],
    prdt_bytes: usize,
    capacity: u64,
    id: &[u8; 20],
    sense: &mut Sense,
) -> CommandPlan {
    let cmd = cfis[2];
    let features = cfis[3];
    match cmd {
        0xA1 => {
            *sense = Sense::default();
            let ident = identify_packet_device(id);
            CommandPlan::Complete {
                data: ident[..prdt_bytes.min(512)].to_vec(),
                pio: true,
                fis: D2hFis::ok(),
            }
        }
        0x08 => {
            *sense = Sense::default();
            CommandPlan::Complete {
                data: Vec::new(),
                pio: false,
                fis: D2hFis {
                    status: STS_DRDY | STS_DSC,
                    error: 0x01,
                    lba_low: 0x01,
                    lba_mid: 0x14,
                    lba_high: 0xEB,
                    count_low: 0x01,
                    ..Default::default()
                },
            }
        }
        // Probing IDENTIFY DEVICE on an ATAPI device aborts and posts the ATAPI signature.
        0xEC => abrt_with_sig(),
        0xEF => match features {
            0x02 | 0x82 | 0x03 | 0x05 | 0x85 | 0x10 | 0x90 | 0x55 | 0xAA | 0x66 | 0xCC => {
                CommandPlan::Complete {
                    data: Vec::new(),
                    pio: false,
                    fis: D2hFis::ok(),
                }
            }
            _ => abrt_with_sig(),
        },
        0xE5 => CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: D2hFis {
                status: STS_DRDY | STS_DSC,
                count_low: 0xFF,
                ..Default::default()
            },
        },
        0xE0 | 0xE1 | 0xE2 | 0xE3 | 0xE6 => CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: D2hFis::ok(),
        },
        0xA0 => decode_packet(acmd, prdt_bytes, capacity, id, features & 1 == 0, sense),
        _ => abrt_with_sig(),
    }
}
