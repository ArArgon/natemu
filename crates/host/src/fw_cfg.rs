//! QEMU's firmware-config device (fw_cfg) for firmware boots (OVMF plan, P3 and P6): the traditional I/O-port
//! interface of QEMU's `docs/specs/fw_cfg.rst`, read as a specification only (no code adapted). OVMF's reader
//! (`OvmfPkg/Library/QemuFwCfgLib`) is the ground truth for what is served.
//!
//! **Ports.** Selector 510H: a 16-bit write selects an item and rewinds its read offset to 0. Data 511H: each byte
//! read returns the selected item's next byte and advances (OVMF reads with `IoReadFifo8`, REP INSB). A read past an
//! item's end, and every read of a selector no item has, returns 0: every selector is claimed, so natemu's unassigned
//! all-ones never reaches the firmware (the stock build's `QemuKernelLoaderFsDxe` reads the kernel, initrd and
//! command-line size items and would take all-ones as 4 GiB blobs). A selector names an item by its arch bit (8000H)
//! and low 14 bits; the write bit (4000H) is ignored for the lookup. No DMA (the feature word leaves bit 1 clear, so
//! OVMF never touches 514H) and no writes: a data write is accepted and ignored (as QEMU has done since 2.4).
//!
//! **Other widths**, as QEMU 11.1.2's x86 ports behave (its `hw/nvram/fw_cfg.c` and memory dispatch, read for
//! behaviour only; the spec leaves them open): the two ports are one region, so a byte read of 510H is a data read
//! (it advances), and a 16-bit read of 510H returns 0 without advancing (QEMU rejects it). A 16- or 32-bit read of
//! 511H is unaligned: QEMU makes it a byte read of 511H (which advances) and reads the rest from the unassigned ports
//! above (all-ones), as natemu's port bus does (`Devices::port`). A 16-bit write at 510H selects; other writes do
//! nothing. One difference: a 32-bit read of 510H returns 0 on QEMU, but here it spans 512H, so it is made byte by
//! byte (two data bytes, then all-ones); OVMF never makes it.
//!
//! **Items.** 0000H the signature "QEMU"; 0001H the feature word, 1 (traditional interface only); 0005H the boot CPU
//! count and 000FH the maximum CPU count, both 16-bit little-endian (OVMF's `PlatformMaxCpuCountInitialization` reads
//! 0005H, so MpInitLib waits for exactly that many CPUs instead of a 50 ms broadcast timeout); 0019H the file
//! directory: a big-endian 32-bit count, then per file a big-endian 32-bit size, a big-endian 16-bit selector, 16
//! reserved bits and a 56-byte NUL-padded name; files from 0020H in the order they were added.
//!
//! **API (for the board).**
//! - [`FwCfg::new`]`(cpus)`: the device with its fixed items.
//! - [`FwCfg::add_file`]`(name, bytes)`: a named file (at most 55 bytes of name, unique); returns its selector.
//! - [`e820`]`(low_end, high)`: the bytes of `etc/e820` in QEMU's shape (below).
//! - [`PCI_MMIO64_MB`]: the name of `opt/ovmf/X-PciMmio64Mb`, the 64-bit PCI window's size in MiB as ASCII decimal
//!   (`32768`, no NUL), so OVMF places that window by its classic rule where natemu forwards it
//!   (`crate::pci::platform::Window64`).
//! - [`FwCfg::add_acpi`]`(&Tables)`: the ACPI tables of a firmware boot ([`crate::boot::acpi::build_firmware`]) as
//!   `etc/acpi/tables`, `etc/acpi/rsdp` and the loader script `etc/table-loader` ([`crate::boot::table_loader`]).
//! - [`FwCfg::add_smbios`]`(&Smbios)`: the SMBIOS tables of a firmware boot ([`crate::boot::smbios::for_firmware`]) as
//!   `etc/smbios/smbios-tables` and `etc/smbios/smbios-anchor`.
//! - [`FwCfg::set_first`]`(program)`: an EFI program the firmware runs before its boot options (items 0008H and 0011H).
//! - [`FwCfg::install`]`(self, &mut Devices)`: registers ports 510H-511H.
//!
//! **`etc/e820`** is QEMU's map, not the kernel boot's ([`crate::boot::Layout::e820`]): one RAM entry `[0, low_end)`
//! and, with high RAM, one `[4 GiB, 4 GiB + high)`, nothing else; each entry 20 bytes, packed little-endian (address,
//! length, type), as OVMF's `EFI_E820_ENTRY64`. OVMF counts low RAM only from RAM entries starting exactly at its
//! running total from 0 (`PlatformInitLib/MemDetect.c`, `PlatformGetLowMemoryCB`) and turns other RAM entries into
//! high-memory resource HOBs; the kernel boot's reserved page 0 and 1-16 MiB carve-outs would leave it no low RAM. The
//! firmware keeps the legacy hole out of its own map.
use crate::devices::{Device, Devices};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The selector port (16-bit writes).
pub const SELECTOR: u16 = 0x510;
/// The data port (byte reads).
pub const DATA: u16 = 0x511;

pub const SIGNATURE: u16 = 0x0000;
pub const ID: u16 = 0x0001;
pub const NB_CPUS: u16 = 0x0005;
pub const MAX_CPUS: u16 = 0x000f;
/// The program the firmware runs before its boot options ([`FwCfg::set_first`]): size and bytes.
pub const KERNEL_SIZE: u16 = 0x0008;
pub const KERNEL_DATA: u16 = 0x0011;
pub const FILE_DIR: u16 = 0x0019;
pub const FILE_FIRST: u16 = 0x0020;
/// QEMU's write bit in a selector: not part of the item's name.
const WRITE_BIT: u16 = 0x4000;
/// Selectors from here on carry the write bit; files stay below it.
const FILE_END: u16 = WRITE_BIT;
/// The feature word: bit 0, the traditional interface; bit 1 (DMA) clear.
const FEATURES: u32 = 1;
/// OVMF's knob for the 64-bit PCI aperture's size, in MiB as ASCII decimal (`PlatformInitLib/MemDetect.c`,
/// `PlatformGetFirstNonAddress`), as QEMU's `-fw_cfg name=opt/ovmf/X-PciMmio64Mb,string=...` gives it.
pub const PCI_MMIO64_MB: &str = "opt/ovmf/X-PciMmio64Mb";
/// A directory entry's name field, NUL included.
pub const NAME_SIZE: usize = 56;

/// The device before it is installed: the fixed items and the files.
pub struct FwCfg {
    items: BTreeMap<u16, Vec<u8>>,
    files: Vec<(String, u16)>,
}

impl FwCfg {
    /// The device with its fixed items for `cpus` vCPUs (boot and maximum count alike: natemu has no CPU hotplug).
    pub fn new(cpus: u16) -> Self {
        let mut items = BTreeMap::new();
        items.insert(SIGNATURE, b"QEMU".to_vec());
        items.insert(ID, FEATURES.to_le_bytes().to_vec());
        items.insert(NB_CPUS, cpus.to_le_bytes().to_vec());
        items.insert(MAX_CPUS, cpus.to_le_bytes().to_vec());
        Self {
            items,
            files: Vec::new(),
        }
    }

    /// Adds the file `name` with contents `bytes`; returns its selector. Refused: an empty name, one of more than 55
    /// bytes or with a NUL, a name already added, a file of 4 GiB or more, or more files than selectors below 4000H.
    pub fn add_file(&mut self, name: &str, bytes: Vec<u8>) -> crate::Result<u16> {
        if name.is_empty() || name.len() >= NAME_SIZE || name.contains('\0') {
            return Err(format!(
                "fw_cfg file {name:?}: 1 to {} bytes, no NUL",
                NAME_SIZE - 1
            ));
        }
        if self.files.iter().any(|(n, _)| n == name) {
            return Err(format!("fw_cfg file {name:?} added twice"));
        }
        if u32::try_from(bytes.len()).is_err() {
            return Err(format!(
                "fw_cfg file {name:?}: {} bytes, over 4 GiB",
                bytes.len()
            ));
        }
        let select = FILE_FIRST + self.files.len() as u16;
        if select >= FILE_END {
            return Err(format!("fw_cfg file {name:?}: no selector left"));
        }
        self.items.insert(select, bytes);
        self.files.push((name.to_owned(), select));
        Ok(select)
    }

    /// Gives the firmware `program`, an EFI application, as QEMU's "kernel" item: OVMF loads it at every start of the
    /// machine before it looks at a boot option (`TryRunningQemuKernel` in its `PlatformBootManagerLib`), and goes on
    /// with its boot options when the program returns. No setup part, initrd or command line: those items read 0.
    pub fn set_first(&mut self, program: &[u8]) {
        self.items.insert(KERNEL_SIZE, (program.len() as u32).to_le_bytes().to_vec());
        self.items.insert(KERNEL_DATA, program.to_vec());
    }

    /// Adds the ACPI tables `t` (built by [`crate::boot::acpi::build_firmware`]) as QEMU's table loader serves them:
    /// `etc/acpi/tables`, `etc/acpi/rsdp` and `etc/table-loader` ([`crate::boot::table_loader`]).
    pub fn add_acpi(&mut self, t: &crate::boot::acpi::Tables) -> crate::Result<()> {
        use crate::boot::table_loader as tl;
        let files = tl::files(t)?;
        self.add_file(tl::TABLES, files.tables)?;
        self.add_file(tl::RSDP, files.rsdp)?;
        self.add_file(tl::LOADER, files.loader)?;
        Ok(())
    }

    /// Adds the SMBIOS tables `s` (built by [`crate::boot::smbios::for_firmware`]): `etc/smbios/smbios-tables`, the
    /// structure table, and `etc/smbios/smbios-anchor`, its 24-byte SMBIOS 3.0 entry point. OVMF's
    /// `DetectSmbiosVersion` accepts the pair when the anchor is `_SM3_`, version 3 and its maximum size the table's
    /// size; `SmbiosPlatformDxe` then installs each structure with its handle, adding its own type 0 when the table has
    /// none.
    pub fn add_smbios(&mut self, s: &crate::boot::smbios::Smbios) -> crate::Result<()> {
        self.add_file("etc/smbios/smbios-tables", s.table.clone())?;
        self.add_file("etc/smbios/smbios-anchor", s.entry.to_vec())?;
        Ok(())
    }

    /// The file directory (item 0019H) of the files added so far.
    fn directory(&self) -> Vec<u8> {
        let mut dir = (self.files.len() as u32).to_be_bytes().to_vec();
        for (name, select) in &self.files {
            dir.extend((self.items[select].len() as u32).to_be_bytes());
            dir.extend(select.to_be_bytes());
            dir.extend([0, 0]);
            let mut field = [0u8; NAME_SIZE];
            field[..name.len()].copy_from_slice(name.as_bytes());
            dir.extend(field);
        }
        dir
    }

    /// The device with its directory built from the files added so far.
    fn into_port(mut self) -> Port {
        let dir = self.directory();
        self.items.insert(FILE_DIR, dir);
        Port {
            items: self.items,
            selected: 0,
            offset: 0,
        }
    }

    /// Registers the device at ports 510H-511H of `devices`.
    pub fn install(self, devices: &mut Devices) -> crate::Result<()> {
        devices.register_ports(SELECTOR.into(), 2, Arc::new(Mutex::new(self.into_port())))
    }
}

/// The bytes of `etc/e820` for low RAM ending at `low_end` and `high` bytes of RAM from 4 GiB (module comment).
pub fn e820(low_end: u64, high: u64) -> Vec<u8> {
    const RAM: u32 = 1;
    let mut map = Vec::new();
    let mut entry = |addr: u64, len: u64| {
        map.extend(addr.to_le_bytes());
        map.extend(len.to_le_bytes());
        map.extend(RAM.to_le_bytes());
    };
    entry(0, low_end);
    if high > 0 {
        entry(4 << 30, high);
    }
    map
}

/// Ports 510H (offset 0) and 511H (offset 1).
struct Port {
    items: BTreeMap<u16, Vec<u8>>,
    selected: u16,
    offset: usize,
}

impl Device for Port {
    fn read(&mut self, _vcpu: usize, offset: u64, size: u64) -> Option<u64> {
        // A byte read of either port is a data read; the one wider read inside the range (16 bits at 510H) is
        // rejected by QEMU and reads 0. A wider read at 511H crosses 512H and reaches here byte by byte.
        if size != 1 {
            debug_assert_eq!((offset, size), (0, 2));
            return Some(0);
        }
        let byte = self
            .items
            .get(&(self.selected & !WRITE_BIT))
            .and_then(|item| item.get(self.offset))
            .copied()
            .unwrap_or(0);
        self.offset = self.offset.saturating_add(1);
        Some(byte.into())
    }

    fn write(&mut self, _vcpu: usize, offset: u64, size: u64, value: u64) -> bool {
        if offset == 0 && size == 2 {
            self.selected = value as u16;
            self.offset = 0;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn board(fw: FwCfg) -> Devices {
        let mut devices = Devices::new(GIB);
        fw.install(&mut devices).unwrap();
        devices
    }

    fn select(devices: &Devices, item: u16) {
        assert_eq!(devices.port(0, SELECTOR, 2, Some(item.into())), Ok(0));
    }

    fn read(devices: &Devices, n: usize) -> Vec<u8> {
        (0..n)
            .map(|_| devices.port(0, DATA, 1, None).unwrap() as u8)
            .collect()
    }

    /// The fixed items byte-exact, and reads past their end are zeros.
    #[test]
    fn fixed_items() {
        let devices = board(FwCfg::new(4));
        select(&devices, SIGNATURE);
        assert_eq!(read(&devices, 6), b"QEMU\0\0");
        select(&devices, ID);
        assert_eq!(read(&devices, 5), [1, 0, 0, 0, 0]);
        select(&devices, NB_CPUS);
        assert_eq!(read(&devices, 3), [4, 0, 0]);
        select(&devices, MAX_CPUS);
        assert_eq!(read(&devices, 2), [4, 0]);
        // Selecting again rewinds.
        select(&devices, SIGNATURE);
        assert_eq!(read(&devices, 2), b"QE");
        select(&devices, SIGNATURE);
        assert_eq!(read(&devices, 4), b"QEMU");
    }

    /// Unknown selectors (the kernel, initrd and command-line items among them) read as zeros, never all-ones.
    #[test]
    fn unknown_selectors_read_zero() {
        let devices = board(FwCfg::new(1));
        for item in [
            0x0002, 0x0003, 0x0008, 0x000b, 0x0014, 0x0017, 0x0020, 0x3fff, 0x8000, 0x8019, 0xc000,
            0xffff,
        ] {
            select(&devices, item);
            assert_eq!(read(&devices, 8), [0; 8], "{item:#x}");
        }
    }

    /// The program for the firmware: its size and bytes, no setup part, initrd or command line, and no file.
    #[test]
    fn first_program() {
        let mut fw = FwCfg::new(1);
        fw.set_first(b"MZab");
        let devices = board(fw);
        select(&devices, KERNEL_SIZE);
        assert_eq!(read(&devices, 5), [4, 0, 0, 0, 0]);
        select(&devices, KERNEL_DATA);
        assert_eq!(read(&devices, 5), b"MZab\0");
        for item in [0x000b, 0x0014, 0x0017, FILE_DIR] {
            select(&devices, item);
            assert_eq!(read(&devices, 4), [0; 4], "{item:#x}");
        }
    }

    /// The directory and file reads byte-exact, as OVMF's `QemuFwCfgFindFile` parses them.
    #[test]
    fn directory_and_files() {
        let mut fw = FwCfg::new(2);
        assert_eq!(fw.add_file("etc/e820", e820(256 << 20, 0)), Ok(0x20));
        assert_eq!(fw.add_file("opt/x", vec![1, 2, 3]), Ok(0x21));
        assert!(fw.add_file("opt/x", vec![]).is_err());
        assert!(fw.add_file(&"n".repeat(NAME_SIZE), vec![]).is_err());
        assert!(fw.add_file("", vec![]).is_err());
        let devices = board(fw);

        select(&devices, FILE_DIR);
        let dir = read(&devices, 4 + 2 * 64 + 4);
        assert_eq!(dir[..4], [0, 0, 0, 2]);
        let mut first = vec![0, 0, 0, 20, 0, 0x20, 0, 0];
        first.extend(b"etc/e820");
        first.resize(64, 0);
        assert_eq!(dir[4..68], first);
        let mut second = vec![0, 0, 0, 3, 0, 0x21, 0, 0];
        second.extend(b"opt/x");
        second.resize(64, 0);
        assert_eq!(dir[68..132], second);
        assert_eq!(dir[132..], [0; 4], "past the end");

        select(&devices, 0x21);
        assert_eq!(read(&devices, 5), [1, 2, 3, 0, 0]);
        select(&devices, 0x20);
        assert_eq!(read(&devices, 20), e820(256 << 20, 0));
    }

    /// An empty directory is a zero count.
    #[test]
    fn empty_directory() {
        let devices = board(FwCfg::new(1));
        select(&devices, FILE_DIR);
        assert_eq!(read(&devices, 8), [0; 8]);
    }

    /// The write bit (4000H) is not part of an item's name: 4000H reads the signature, 4019H the directory.
    #[test]
    fn write_bit_ignored_for_lookup() {
        let mut fw = FwCfg::new(1);
        fw.add_file("opt/x", vec![7]).unwrap();
        let devices = board(fw);
        select(&devices, 0x4000);
        assert_eq!(read(&devices, 4), b"QEMU");
        select(&devices, 0x4000 | FILE_DIR);
        assert_eq!(read(&devices, 4), [0, 0, 0, 1]);
        select(&devices, 0x4020);
        assert_eq!(read(&devices, 2), [7, 0]);
        // Data writes stay inert.
        assert_eq!(devices.port(0, DATA, 1, Some(0x55)), Ok(0));
        select(&devices, 0x4020);
        assert_eq!(read(&devices, 1), [7]);
    }

    /// Port widths as QEMU's: a byte read of 510H is a data read; a 16-bit read of 510H reads 0 and does not advance;
    /// a 16-bit read of 511H is a data byte, then unassigned 512H; data writes and byte selector writes change
    /// nothing.
    #[test]
    fn other_accesses() {
        let devices = board(FwCfg::new(1));
        select(&devices, SIGNATURE);
        assert_eq!(
            devices.port(0, SELECTOR, 2, None),
            Ok(0),
            "rejected, no advance"
        );
        assert_eq!(
            devices.port(0, SELECTOR, 1, None),
            Ok(u64::from(b'Q')),
            "a data read"
        );
        assert_eq!(devices.port(0, DATA, 1, Some(0x55)), Ok(0));
        assert_eq!(devices.port(0, SELECTOR, 1, Some(0x19)), Ok(0));
        assert_eq!(read(&devices, 1), b"E");
        assert_eq!(
            devices.port(0, DATA, 2, None),
            Ok(0xff4d),
            "'M' then unassigned 512H"
        );
        assert_eq!(read(&devices, 2), b"U\0");
    }

    fn entries(map: &[u8]) -> Vec<(u64, u64, u32)> {
        assert_eq!(map.len() % 20, 0);
        map.chunks(20)
            .map(|e| {
                (
                    u64::from_le_bytes(e[0..8].try_into().unwrap()),
                    u64::from_le_bytes(e[8..16].try_into().unwrap()),
                    u32::from_le_bytes(e[16..20].try_into().unwrap()),
                )
            })
            .collect()
    }

    /// `etc/e820` in QEMU's shape for 256 MiB, 2 GiB, 3 GiB and 3 GiB + 1 GiB high.
    #[test]
    fn e820_shapes() {
        assert_eq!(entries(&e820(256 << 20, 0)), [(0, 256 << 20, 1)]);
        assert_eq!(entries(&e820(2 * GIB, 0)), [(0, 2 * GIB, 1)]);
        assert_eq!(entries(&e820(3 * GIB, 0)), [(0, 3 * GIB, 1)]);
        assert_eq!(
            entries(&e820(3 * GIB, GIB)),
            [(0, 3 * GIB, 1), (4 * GIB, GIB, 1)]
        );
        // Byte layout of one entry: address, length, type, packed little-endian.
        let mut one = vec![0; 8];
        one.extend((256u64 << 20).to_le_bytes());
        one.extend([1, 0, 0, 0]);
        assert_eq!(e820(256 << 20, 0), one);
    }

    /// OVMF's low-memory scan (`PlatformGetLowMemoryCB`: RAM entries extending a running total from 0) finds all of low
    /// RAM, and its first non-address (`PlatformGetFirstNonAddressCB`, starting from 4 GiB as `PlatformGetFirstNonAddress`
    /// sets it) is 4 GiB, plus the high RAM.
    #[test]
    fn e820_as_ovmf_scans_it() {
        for (low, high) in [(256 << 20, 0), (2 * GIB, 0), (3 * GIB, 0), (3 * GIB, GIB)] {
            let map = entries(&e820(low, high));
            let mut low_memory = 0;
            let mut first_non = 4 * GIB;
            for &(base, len, kind) in &map {
                assert_eq!(kind, 1);
                if base == low_memory {
                    low_memory += len;
                }
                first_non = first_non.max(base + len);
            }
            assert_eq!(low_memory, low);
            assert_eq!(first_non, 4 * GIB + high);
        }
    }
}
