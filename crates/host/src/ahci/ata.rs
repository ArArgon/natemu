//! SATA ATA hard disk command decoding and IDENTIFY DEVICE generation.

use super::{CommandPlan, D2hFis, SECTOR_SIZE, STS_DRDY, STS_DSC};

const ERR_ABRT: u8 = 0x04;
const ERR_IDNF: u8 = 0x10;

/// Copies an ASCII string into an ATA IDENTIFY field, space-padded and byte-swapped per 16-bit word.
pub(super) fn put_ata_string(dst: &mut [u8], src: &[u8]) {
    let mut padded = vec![b' '; dst.len()];
    let n = src.len().min(dst.len());
    padded[..n].copy_from_slice(&src[..n]);
    for (out, pair) in dst.chunks_exact_mut(2).zip(padded.chunks_exact(2)) {
        out[0] = pair[1];
        out[1] = pair[0];
    }
}

pub(super) fn set_word(buf: &mut [u8; 512], index: usize, value: u16) {
    buf[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
}

/// Writes the ATA-8 checksum signature (0xA5) and complement into word 255.
pub(super) fn finalize_identify(buf: &mut [u8; 512]) {
    buf[510] = 0xA5;
    let sum = buf[..511].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    buf[511] = 0u8.wrapping_sub(sum);
}

fn abrt() -> CommandPlan {
    CommandPlan::Complete {
        data: Vec::new(),
        pio: false,
        fis: D2hFis::error(ERR_ABRT),
    }
}

fn idnf() -> CommandPlan {
    CommandPlan::Complete {
        data: Vec::new(),
        pio: false,
        fis: D2hFis::error(ERR_IDNF),
    }
}

fn identify_device(capacity: u64, read_only: bool, discard: bool, id: &[u8; 20]) -> [u8; 512] {
    let mut buf = [0u8; 512];
    let sectors = capacity / SECTOR_SIZE;
    let chs_sectors = sectors.min(16383 * 16 * 63);
    let cyls = (chs_sectors / (16 * 63)).clamp(1, 16383) as u16;
    let current_sectors = chs_sectors.min(u32::MAX as u64) as u32;
    let lba28 = sectors.min(0x0FFF_FFFF) as u32;

    set_word(&mut buf, 0, 0x0040); // Fixed non-removable disk
    set_word(&mut buf, 1, cyls);
    set_word(&mut buf, 3, 16); // Logical heads
    set_word(&mut buf, 6, 63); // Sectors per track
    put_ata_string(&mut buf[20..40], id);
    put_ata_string(&mut buf[46..54], b"1.0");
    put_ata_string(&mut buf[54..94], b"natemu SATA Disk");

    set_word(&mut buf, 47, 0x8010); // Max 16 sectors per READ/WRITE MULTIPLE
    set_word(&mut buf, 49, 0x0F00); // DMA + LBA + IORDY supported
    set_word(&mut buf, 50, 0x4000);
    set_word(&mut buf, 53, 0x0007); // Words 54..58, 64..70, 88 valid
    set_word(&mut buf, 54, cyls);
    set_word(&mut buf, 55, 16);
    set_word(&mut buf, 56, 63);
    set_word(&mut buf, 57, current_sectors as u16);
    set_word(&mut buf, 58, (current_sectors >> 16) as u16);
    set_word(&mut buf, 59, 0x0110); // Current multiple = 16 sectors
    set_word(&mut buf, 60, lba28 as u16);
    set_word(&mut buf, 61, (lba28 >> 16) as u16);
    set_word(&mut buf, 63, 0x0007); // MWDMA 0..2 supported
    set_word(&mut buf, 64, 0x0003); // PIO modes 3..4 supported
    set_word(&mut buf, 65, 120);
    set_word(&mut buf, 66, 120);
    set_word(&mut buf, 67, 120);
    set_word(&mut buf, 68, 120);
    // Word 69 bit 5 (RZAT) intentionally left 0: discard holes are not guaranteed deterministic zeros.
    set_word(&mut buf, 76, 0x000E); // SATA Gen1/Gen2/Gen3 supported
    set_word(&mut buf, 80, 0x01F0); // ATA/ATAPI-4 .. ACS-2
    set_word(&mut buf, 82, 0x0020); // Volatile write cache supported
    set_word(&mut buf, 83, 0x7400); // LBA48 + FLUSH CACHE + FLUSH CACHE EXT
    set_word(&mut buf, 84, 0x4000);
    set_word(&mut buf, 85, 0x0020); // Write cache enabled
    set_word(&mut buf, 86, 0x7400); // LBA48 + FLUSH + FLUSH EXT enabled
    set_word(&mut buf, 87, 0x4000);
    set_word(&mut buf, 88, 0x407F); // UDMA 0..6 supported, UDMA 6 active
    set_word(&mut buf, 100, sectors as u16);
    set_word(&mut buf, 101, (sectors >> 16) as u16);
    set_word(&mut buf, 102, (sectors >> 32) as u16);
    set_word(&mut buf, 103, (sectors >> 48) as u16);
    if !read_only && discard {
        set_word(&mut buf, 105, 1); // Max 1 x 512B block per DSM TRIM command
        set_word(&mut buf, 169, 0x0001); // Data Set Management TRIM supported
    }
    set_word(&mut buf, 106, 0x4000); // 512B physical = logical sector
    set_word(&mut buf, 217, 0x0001); // Non-rotating media
    set_word(&mut buf, 222, 0x107F); // SATA Rev 3.0 transport
    finalize_identify(&mut buf);
    buf
}

fn lba28(cfis: &[u8; 64]) -> (u64, u64) {
    let lba = u64::from(cfis[4])
        | (u64::from(cfis[5]) << 8)
        | (u64::from(cfis[6]) << 16)
        | (u64::from(cfis[7] & 0x0F) << 24);
    let count = if cfis[12] == 0 {
        256
    } else {
        u64::from(cfis[12])
    };
    (lba, count)
}

fn lba48(cfis: &[u8; 64]) -> (u64, u64) {
    let lba = u64::from(cfis[4])
        | (u64::from(cfis[5]) << 8)
        | (u64::from(cfis[6]) << 16)
        | (u64::from(cfis[8]) << 24)
        | (u64::from(cfis[9]) << 32)
        | (u64::from(cfis[10]) << 40);
    let raw = u16::from_le_bytes([cfis[12], cfis[13]]);
    let count = if raw == 0 { 65536 } else { u64::from(raw) };
    (lba, count)
}

pub(super) fn decode(
    cfis: &[u8; 64],
    prdt_bytes: usize,
    capacity: u64,
    read_only: bool,
    discard: bool,
    id: &[u8; 20],
) -> CommandPlan {
    let cmd = cfis[2];
    let features = cfis[3];
    let total_sectors = capacity / SECTOR_SIZE;

    let rw_plan = |lba: u64, count: u64, write: bool, pio: bool| -> CommandPlan {
        if write && read_only {
            return abrt();
        }
        if lba.checked_add(count).is_none_or(|end| end > total_sectors) {
            return idnf();
        }
        let Some(byte_len) = count.checked_mul(SECTOR_SIZE) else {
            return idnf();
        };
        let xfer_len = (byte_len as usize).min(prdt_bytes);
        let offset = lba * SECTOR_SIZE;
        if xfer_len == 0 {
            return CommandPlan::Complete {
                data: Vec::new(),
                pio: false,
                fis: D2hFis::ok(),
            };
        }
        if write {
            CommandPlan::Write {
                offset,
                xfer_len,
                pio,
                fis: D2hFis::ok(),
            }
        } else {
            CommandPlan::Read {
                offset,
                xfer_len,
                read_cap: capacity,
                pio,
                fis: D2hFis::ok(),
            }
        }
    };

    match cmd {
        0xEC => {
            let ident = identify_device(capacity, read_only, discard, id);
            CommandPlan::Complete {
                data: ident[..prdt_bytes.min(512)].to_vec(),
                pio: true,
                fis: D2hFis::ok(),
            }
        }
        // Reads: DMA (0xC8/0x25) and PIO SECTORS/MULTIPLE (0x20/0x24/0xC4/0x29)
        0xC8 | 0x20 | 0xC4 => {
            let (lba, count) = lba28(cfis);
            rw_plan(lba, count, false, cmd != 0xC8)
        }
        0x25 | 0x24 | 0x29 => {
            let (lba, count) = lba48(cfis);
            rw_plan(lba, count, false, cmd != 0x25)
        }
        // Writes: DMA (0xCA/0x35) and PIO SECTORS/MULTIPLE (0x30/0x34/0xC5/0x39)
        0xCA | 0x30 | 0xC5 => {
            let (lba, count) = lba28(cfis);
            rw_plan(lba, count, true, cmd != 0xCA)
        }
        0x35 | 0x34 | 0x39 => {
            let (lba, count) = lba48(cfis);
            rw_plan(lba, count, true, cmd != 0x35)
        }
        // FLUSH CACHE / FLUSH CACHE EXT
        0xE7 | 0xEA => {
            if read_only {
                CommandPlan::Complete {
                    data: Vec::new(),
                    pio: false,
                    fis: D2hFis::ok(),
                }
            } else {
                CommandPlan::Flush { fis: D2hFis::ok() }
            }
        }
        // DATA SET MANAGEMENT (TRIM, Features = 0x01)
        0x06 => {
            if read_only || !discard || features != 0x01 {
                return abrt();
            }
            let blocks = u16::from_le_bytes([cfis[12], cfis[13]]) as usize;
            if blocks != 1 {
                return abrt();
            }
            let xfer_len = 512usize.min(prdt_bytes);
            CommandPlan::Trim {
                xfer_len,
                total_sectors,
                fis: D2hFis::ok(),
            }
        }
        // SET FEATURES
        0xEF => match features {
            0x02 | 0x82 | 0x03 | 0x05 | 0x85 | 0x10 | 0x90 | 0x55 | 0xAA | 0x66 | 0xCC => {
                CommandPlan::Complete {
                    data: Vec::new(),
                    pio: false,
                    fis: D2hFis::ok(),
                }
            }
            _ => abrt(),
        },
        // SET MULTIPLE MODE
        0xC6 => {
            let n = cfis[12];
            if n == 0 || (n.is_power_of_two() && n <= 16) {
                CommandPlan::Complete {
                    data: Vec::new(),
                    pio: false,
                    fis: D2hFis::ok(),
                }
            } else {
                abrt()
            }
        }
        // CHECK POWER MODE
        0xE5 => CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: D2hFis {
                status: STS_DRDY | STS_DSC,
                count_low: 0xFF,
                ..Default::default()
            },
        },
        // STANDBY IMMEDIATE / IDLE IMMEDIATE / STANDBY / IDLE / SLEEP
        0xE0 | 0xE1 | 0xE2 | 0xE3 | 0xE6 => CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: D2hFis::ok(),
        },
        // EXECUTE DEVICE DIAGNOSTIC
        0x90 => CommandPlan::Complete {
            data: Vec::new(),
            pio: false,
            fis: D2hFis {
                status: STS_DRDY | STS_DSC,
                error: 0x01,
                lba_low: 0x01,
                count_low: 0x01,
                ..Default::default()
            },
        },
        _ => abrt(),
    }
}

/// Parses 512-byte DSM TRIM range blocks into 4 KiB-aligned byte `(offset, len)` ranges.
pub(super) fn parse_trim_ranges(payload: &[u8], total_sectors: u64) -> Result<Vec<(u64, u64)>, ()> {
    const HOLE: u64 = 4096;
    let mut ranges = Vec::new();
    for entry in payload.chunks_exact(8) {
        let raw = u64::from_le_bytes(entry.try_into().unwrap());
        let lba = raw & 0x0000_FFFF_FFFF_FFFF;
        let sectors = raw >> 48;
        if sectors == 0 {
            continue;
        }
        if lba
            .checked_add(sectors)
            .is_none_or(|end| end > total_sectors)
        {
            return Err(());
        }
        let byte_start = lba * SECTOR_SIZE;
        let byte_end = (lba + sectors) * SECTOR_SIZE;
        // Align inward to host 4 KiB blocks so unaligned edge sectors are never zeroed.
        let aligned_start = (byte_start + HOLE - 1) & !(HOLE - 1);
        let aligned_end = byte_end & !(HOLE - 1);
        if aligned_end > aligned_start {
            ranges.push((aligned_start, aligned_end - aligned_start));
        }
    }
    Ok(ranges)
}
