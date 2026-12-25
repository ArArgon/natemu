//! Generic PCI layer adapted from cloud-hypervisor (see the header of each file), and natemu's own bus: configuration
//! mechanism #1 (PCI Local Bus 3.0 3.2.2.3.2), a host bridge at 00:00.0, up to eight functions per slot, launch-time BAR
//! placement ([`place`]), and routing of the PCI memory window, and of the I/O window when a function has an I/O BAR, to
//! whichever function's BAR currently decodes an address. A mapped BAR ([`Function::mapped`]) is not routed: the bus
//! publishes where it decodes into the VM's region table ([`Table`]) and the guest reads and writes its device memory
//! natively (docs/restructure/mapped-device-memory-plan.md).
pub mod chipset;
pub mod configuration;
pub mod live;
pub mod mapped_testdev;
pub mod memory;
pub mod msix;
pub mod place;
pub mod testdev;

pub use memory::DeviceMemory;
use crate::devices::{Access, Device, Devices, Direct, mask};
use configuration::{PciBarRegionType, PciConfiguration};
use natemu_abi::execution::cache::{MappedRegion, MappedRegions};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering::SeqCst},
};

/// The region table the bus publishes mapped BARs into: `execution::Backing::mapped_table`, an owned handle (unit tests
/// use a table of their own).
pub type Table = Arc<dyn std::ops::Deref<Target = MappedRegions> + Send + Sync>;

pub mod platform {
    /// A 32-bit PCI memory window, `[start, end)`: what the bus forwards, and what the ACPI root bridge's `_CRS` declares
    /// (`\_SB.PCI0`, ACPI 6.5 6.4.3.5). A value per boot (OVMF plan P5): the bus registers all of it as one range and
    /// decodes BARs itself ([`super::Bus::with_window`]); a BAR outside it never decodes, as the root bridge forwards only
    /// what `_CRS` declares. Nothing here knows a machine type: a firmware boot's window is the machine type's rule
    /// (i440FX's: [`super::chipset::window`]).
    /// Only [`Window::new`] makes one (and the constant [`Window::KERNEL`]), so every window has passed its checks: the
    /// slot stride ([`Window::bar`]) and the placement above it lie inside.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Window {
        start: u32,
        end: u32,
    }
    impl Window {
        /// A direct kernel boot's window, E0000000H-EFFFFFFFH (256 MiB): natemu's choice, there being no firmware to
        /// choose one. Kernel boots keep it whatever their RAM.
        pub const KERNEL: Window = Window { start: 0xE000_0000, end: 0xF000_0000 };
        /// The smallest a window may be, past the 64 KiB stride's 2 MiB ([`Window::bar`]): room for one more 2 MiB.
        const MIN_BYTES: u64 = 4 << 20;
        /// `[start, end)` as a window: `start` 2 MiB aligned (the stride region and the natural alignment of every
        /// smaller BAR follow from it), `end` page aligned, at least 4 MiB long. `Err` names the window.
        pub fn new(start: u32, end: u32) -> crate::Result<Window> {
            let w = Window { start, end };
            if start % (2 << 20) != 0 || end % 4096 != 0 || end < start || w.len() < Self::MIN_BYTES {
                return Err(format!(
                    "PCI memory window {start:X}H-{end:X}H: a 2 MiB-aligned start, a page-aligned end, at least 4 MiB"
                ));
            }
            Ok(w)
        }
        /// Its first byte.
        pub const fn start(self) -> u32 {
            self.start
        }
        /// The byte after its last.
        pub const fn end(self) -> u32 {
            self.end
        }
        /// Its length in bytes.
        pub const fn len(self) -> u64 {
            (self.end - self.start) as u64
        }
        /// Whether `[base, base + len)` lies wholly inside it.
        pub fn holds(self, base: u64, len: u64) -> bool {
            base >= u64::from(self.start) && base.checked_add(len).is_some_and(|end| end <= u64::from(self.end))
        }
        /// BAR0's launch-time address for the function in `slot`: the assignment a firmware would make before a direct
        /// kernel boot, at natemu's choice of a 64 KiB stride from the window's start; BAR format and sizing are PCI 3.0
        /// 6.2.5.1. A firmware boot's firmware assigns its own.
        pub const fn bar(self, slot: u8) -> u32 {
            self.start + 0x1_0000 * slot as u32
        }
    }
    /// The 64-bit PCI memory window above RAM, `[start, start + SIZE)`: where every 64-bit memory BAR goes, in both boot
    /// kinds. natemu places BARs there in a kernel boot; in a firmware boot OVMF does, by the same rule, and natemu tells
    /// it the size (fw_cfg `opt/ovmf/X-PciMmio64Mb`, [`Window64::FW_CFG_MB`]). The root bridge's `_CRS` declares it with a
    /// `QWordMemory` in both boots. Only [`Window64::above_ram`] makes one.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Window64 {
        start: u64,
    }
    impl Window64 {
        /// Its size, 32 GiB: QEMU's and OVMF's default aperture (`PcdPciMmio64Size`), room for a 16 GiB BAR.
        pub const SIZE: u64 = 32 << 30;
        /// The size as OVMF's fw_cfg knob takes it: MiB in ASCII decimal.
        pub const FW_CFG_MB: &'static str = "32768";
        /// The window for RAM ending at `ram_end` (the end of high RAM, or anything up to 4 GiB without high RAM):
        /// OVMF's classic rule (`PlatformInitLib/MemDetect.c`, `PlatformGetFirstNonAddress`, edk2-stable202608), used
        /// when the CPUID physical width is untrusted, as natemu's is. First = max(4 GiB, `ram_end`), aligned up to 1
        /// GiB, then to the largest power of two not above the size (the size itself). natemu's RAM (at most 34 GiB,
        /// ending at 35 GiB) gives 32 GiB for RAM up to 31 GiB and 64 GiB above.
        pub const fn above_ram(ram_end: u64) -> Window64 {
            const GIB: u64 = 1 << 30;
            let first = if ram_end > 4 * GIB { ram_end } else { 4 * GIB };
            let first = first.next_multiple_of(GIB);
            Window64 { start: first.next_multiple_of(Self::SIZE) }
        }
        /// Its first byte.
        pub const fn start(self) -> u64 {
            self.start
        }
        /// The byte after its last.
        pub const fn end(self) -> u64 {
            self.start + Self::SIZE
        }
        /// Whether `[base, base + len)` lies wholly inside it.
        pub fn holds(self, base: u64, len: u64) -> bool {
            base >= self.start && base.checked_add(len).is_some_and(|end| end <= self.end())
        }
    }
    /// The two memory windows a bus forwards: the 32-bit one below 4 GiB and the 64-bit one above RAM.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Windows {
        pub low: Window,
        pub high: Window64,
    }
    impl Windows {
        /// A direct kernel boot's windows for RAM ending at `ram_end` ([`Window64::above_ram`]).
        pub const fn kernel(ram_end: u64) -> Windows {
            Windows { low: Window::KERNEL, high: Window64::above_ram(ram_end) }
        }
        /// Whether `[base, base + len)` lies wholly inside one of them.
        pub fn holds(self, base: u64, len: u64) -> bool {
            self.low.holds(base, len) || self.high.holds(base, len)
        }
    }
    /// The I/O window the bus forwards, inclusive: C000H-FFFFH (16 KiB), natemu's choice, free on this board (the PM
    /// block at B000H, the debug and profile ports at F4H-FBH, pvpanic at 505H), and OVMF's on i440FX too (`Platform.c`:
    /// `PciIoBase` C000H, `PciIoSize` 4000H). The bus registers it, and the root bridge's `_CRS` declares it, only when
    /// some function requests an I/O BAR ([`super::Bus::io_window`]).
    pub const IO_WINDOW: (u16, u16) = (0xC000, 0xFFFF);
}

/// Device slots on the bus (PCI 3.0 3.2.2.3.2: the device number is 5 bits).
const SLOTS: usize = 32;
/// Functions per slot (the function number is 3 bits).
const FUNCTIONS: usize = 8;
/// Base address registers per function (PCI 3.0 6.2.5.1: registers 10H-24H of a header type 0).
pub const BARS: usize = 6;
/// A deferred token keeps this many bits of the function's own token; above them the BAR (3 bits), the function (3
/// bits) and the slot (5 bits).
const TOKEN_BITS: u32 = 52;
/// Configuration register 3 (header type in bits 23:16): bit 7 of the header type marks a multi-function device (PCI 3.0
/// 6.2.1).
const MULTI_FUNCTION: u32 = 1 << 23;
/// The Command register's I/O Space and Memory Space enables (PCI 3.0 6.2.2).
const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;

/// What a BAR decodes (PCI 3.0 6.2.5.1): 32-bit or 64-bit memory space, or I/O space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    Mem32,
    Mem64,
    Io,
}
impl From<BarKind> for PciBarRegionType {
    fn from(kind: BarKind) -> Self {
        match kind {
            BarKind::Mem32 => PciBarRegionType::Memory32BitRegion,
            BarKind::Mem64 => PciBarRegionType::Memory64BitRegion,
            BarKind::Io => PciBarRegionType::IoRegion,
        }
    }
}
/// A BAR as it decodes now: its kind, base address and length in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub kind: BarKind,
    pub base: u64,
    pub len: u64,
}

/// One function of a slot: its configuration space and its BARs. A 64-bit BAR occupies index n and n + 1; `bars()[n +
/// 1]` is then `None`.
pub trait Function: Send + Sync {
    /// Configuration register `reg_idx` (offset / 4).
    fn config_read(&self, reg_idx: usize) -> u32;
    /// A write of 1, 2 or 4 bytes at byte `offset` of register `reg_idx`, as `PciConfiguration::write_config_register`.
    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]);
    /// The BARs as they decode now: base masked with !(len - 1), the Command register's memory (`BarKind::Mem*`) or
    /// I/O (`BarKind::Io`) enable set; lock-free (a function publishes them from its configuration writes, as [`Bars`]
    /// does).
    fn bars(&self) -> [Option<Bar>; BARS];
    /// Launch-time BAR requests: (index, kind, len), len a power of two (memory at least 16, I/O at least 4).
    fn bar_requests(&self) -> Vec<(u8, BarKind, u64)>;
    /// The device memory that memory BAR `bar` maps, fixed at creation, its length the BAR's; `None` (the default): an
    /// emulated BAR. A mapped BAR is not routed: while it decodes, guest accesses inside it run natively on the object,
    /// and an access that still reaches the bus (`bar_access`) should read all-ones and drop its write. The bus publishes
    /// it into the region table on each effective decode change ([`Bus::install`]).
    fn mapped(&self, _bar: u8) -> Option<Arc<DeviceMemory>> {
        None
    }
    /// The live window behind one of its memory BARs, and which ([`live::Window`]). As a mapped BAR, it runs natively where
    /// something is mapped; its holes reach `bar_access`.
    fn live(&self) -> Option<(u8, Arc<live::Window>)> {
        None
    }
    /// Program BAR `index` to `base` at launch, decoding still off.
    fn assign(&self, index: u8, base: u64);
    /// An access inside BAR `bar`; `offset` from its base. Tokens must be below 2^52. An access to an I/O BAR must not
    /// defer (port accesses are synchronous, `Device::read`/`write`): the bus refuses a deferred one as a refused one,
    /// and the vCPU stops at the instruction (`unsupported_port`, status `device`).
    fn bar_access(&self, vcpu: usize, bar: u8, offset: u64, size: u64, value: Option<u64>) -> Access;
    /// Polls an access `bar_access` deferred on BAR `bar`, by the token it returned (as `Direct::poll`).
    fn bar_poll(&self, vcpu: usize, bar: u8, token: u64) -> Access;
    /// As `Device::quiesce`.
    fn quiesce(&self) -> crate::Result<bool>;
}

/// A function's BARs published for lock-free routing ([`Function::bars`]): their kinds and lengths fixed at creation,
/// their decoding bases republished from the live registers by [`Bars::publish`] under the function's configuration
/// lock after each configuration write. One atomic per BAR, so a 64-bit BAR's two halves are never read torn.
pub struct Bars {
    layout: [Option<(BarKind, u64)>; BARS],
    bases: [AtomicU64; BARS],
}
/// A base while the BAR does not decode (no decoding base has its low bits set).
const NO_BASE: u64 = u64::MAX;
impl Bars {
    /// The layout `requests` gives (as `Function::bar_requests`), nothing decoding yet. Panics on a malformed request:
    /// a length not a power of two or below the minimum (memory 16, I/O 4: PCI 3.0 6.2.5.1), an index past BAR5, or one
    /// a request already holds (a 64-bit BAR holds the next index too).
    pub fn new(requests: &[(u8, BarKind, u64)]) -> Self {
        let mut layout = [None; BARS];
        let mut held = [false; BARS];
        for &(index, kind, len) in requests {
            let i = usize::from(index);
            let upper = i + usize::from(kind == BarKind::Mem64);
            let min = if kind == BarKind::Io { 4 } else { 16 };
            assert!(
                upper < BARS && len.is_power_of_two() && len >= min && !held[i] && !held[upper],
                "BAR {index}: {kind:?} of {len:#x} bytes"
            );
            (held[i], held[upper]) = (true, true);
            layout[i] = Some((kind, len));
        }
        Bars {
            layout,
            bases: std::array::from_fn(|_| AtomicU64::new(NO_BASE)),
        }
    }
    /// Republish every BAR from `config`'s live registers, as hardware decodes them after any write width (the
    /// configuration's cached addresses follow only dword writes): each base masked with !(len - 1), since bits below
    /// the size are hardwired to zero (PCI 3.0 6.2.5.1), and nothing while the Command register's enable for its kind
    /// is clear. A size probe's all-ones then reads as the size mask, which decodes nothing unless it lies inside a
    /// window: the low half's probe of a 64-bit BAR in the 64-bit window can (as on hardware; guests size with decoding
    /// off).
    pub fn publish(&self, config: &PciConfiguration) {
        let command = config.command();
        for (i, slot) in self.layout.iter().enumerate() {
            let Some((kind, len)) = *slot else { continue };
            let low = config.read_reg(4 + i);
            let (on, address) = match kind {
                BarKind::Mem32 => (command & COMMAND_MEMORY, u64::from(low & !0xf)),
                BarKind::Mem64 => (
                    command & COMMAND_MEMORY,
                    u64::from(config.read_reg(5 + i)) << 32 | u64::from(low & !0xf),
                ),
                BarKind::Io => (command & COMMAND_IO, u64::from(low & !0x3)),
            };
            let base = if on != 0 {
                address & !(len - 1)
            } else {
                NO_BASE
            };
            self.bases[i].store(base, SeqCst);
        }
    }
    /// The BARs as they decode now (for `Function::bars`).
    pub fn get(&self) -> [Option<Bar>; BARS] {
        std::array::from_fn(|i| {
            let (kind, len) = self.layout[i]?;
            let base = self.bases[i].load(SeqCst);
            (base != NO_BASE).then_some(Bar { kind, base, len })
        })
    }
    /// Program BAR `index` of `config` to `base` (for `Function::assign`) and republish: both halves of a 64-bit BAR.
    /// Panics on a base not aligned to the BAR's length, or above 4 GiB for a 32-bit or I/O BAR.
    pub fn assign(&self, config: &mut PciConfiguration, index: u8, base: u64) {
        let i = usize::from(index);
        let Some((kind, len)) = self.layout[i] else {
            panic!("BAR {index} was not requested")
        };
        assert!(
            base & (len - 1) == 0 && (kind == BarKind::Mem64 || base >> 32 == 0),
            "BAR {index}: {kind:?} of {len:#x} bytes at {base:#x}"
        );
        config.write_config_register(4 + i, 0, &(base as u32).to_le_bytes());
        if kind == BarKind::Mem64 {
            config.write_config_register(5 + i, 0, &((base >> 32) as u32).to_le_bytes());
        }
        self.publish(config);
    }
}

type Slots = [[Option<Arc<dyn Function>>; FUNCTIONS]; SLOTS];

/// The functions on bus 0, by slot and function (00:00.0 is the host bridge), and the memory window it forwards.
pub struct Bus {
    slots: Slots,
    host_bridge: Arc<chipset::HostBridge>,
    /// Where mapped BARs and i440FX PAM updates are published ([`Bus::publish_to`]).
    table: Option<Table>,
    /// The reset control register at CF9H, which sits inside the configuration address register's ports ([`Bus::reset_control`]).
    reset: Option<chipset::ResetControl>,
    windows: platform::Windows,
}
impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}
impl Bus {
    /// A direct kernel boot's bus with RAM ending at or below 4 GiB: the windows [`platform::Windows::kernel`].
    pub fn new() -> Self {
        Self::with_windows(platform::Windows::kernel(0))
    }
    /// A bus forwarding the 32-bit window `window` (a firmware boot's: [`chipset::window`]) and the 64-bit window for
    /// RAM ending at or below 4 GiB.
    pub fn with_window(window: platform::Window) -> Self {
        Self::with_windows(platform::Windows { low: window, high: platform::Window64::above_ram(0) })
    }
    /// A bus forwarding the memory windows `windows`: launch-time placement, decoding, the mapped BARs' publishes and
    /// the registered ranges all follow them.
    pub fn with_windows(windows: platform::Windows) -> Self {
        let mut slots: Slots = std::array::from_fn(|_| std::array::from_fn(|_| None));
        let host_bridge = Arc::new(chipset::HostBridge::new());
        slots[0][0] = Some(host_bridge.clone()); // the machine type's (i440FX's) identity
        Bus {
            slots,
            host_bridge,
            table: None,
            reset: None,
            windows,
        }
    }
    /// The 32-bit memory window the bus forwards: the one the root bridge's `_CRS` declares with a `DWordMemory`.
    pub fn window(&self) -> platform::Window {
        self.windows.low
    }
    /// Both memory windows the bus forwards: what the root bridge's `_CRS` must declare.
    pub fn windows(&self) -> platform::Windows {
        self.windows
    }
    /// Function `function` of slot `slot`: slots 1-31 (slot 0 is the host bridge's), functions 0-7, function 0 before
    /// any other of its slot (PCI 3.0 6.2.1: a device implements function 0; software scans the others only when
    /// function 0 says it is multi-function).
    pub fn add(&mut self, slot: u8, function: u8, f: Arc<dyn Function>) -> crate::Result<()> {
        let (s, n) = (usize::from(slot), usize::from(function));
        if slot == 0 || s >= SLOTS || n >= FUNCTIONS {
            return Err(format!(
                "PCI {slot:02x}.{function}: slots 1..{SLOTS}, functions 0..{FUNCTIONS}"
            ));
        }
        let functions = &mut self.slots[s];
        if functions[n].is_some() {
            return Err(format!("PCI {slot:02x}.{function}: in use"));
        }
        if n != 0 && functions[0].is_none() {
            return Err(format!(
                "PCI {slot:02x}.{function}: function 0 of the slot first (PCI 3.0 6.2.1)"
            ));
        }
        functions[n] = Some(f);
        Ok(())
    }
    /// Whether some function requests an I/O BAR: then [`Bus::install`] registers the I/O window
    /// ([`platform::IO_WINDOW`]) and the root bridge's `_CRS` must declare it. Fixed by the functions added so far.
    pub fn io_window(&self) -> bool {
        self.requests().iter().any(|r| r.kind == BarKind::Io)
    }
    /// The BAR requests of the present functions, lowest (slot, function) first.
    fn requests(&self) -> Vec<place::Request> {
        let mut requests = Vec::new();
        for (s, functions) in self.slots.iter().enumerate() {
            for (n, f) in functions.iter().enumerate() {
                for (bar, kind, len) in f.iter().flat_map(|f| f.bar_requests()) {
                    requests.push(place::Request {
                        slot: s as u8,
                        function: n as u8,
                        bar,
                        kind,
                        len,
                    });
                }
            }
        }
        requests
    }
    /// The reset control register: byte accesses to port CF9H, inside the configuration address register's ports
    /// (0xCF8..0xCFC; the address register itself takes dword accesses only), go to it instead of being ignored.
    pub fn reset_control(&mut self, reset: chipset::ResetControl) {
        self.reset = Some(reset);
    }
    /// The region table mapped BARs and i440FX PAM updates are published into: required before [`Bus::install`] when some function has a mapped BAR.
    pub fn publish_to(&mut self, table: Table) {
        self.host_bridge.attach_table(table.clone());
        self.table = Some(table);
    }
    /// Places every requested BAR ([`place::place`]; `Err` names a BAR that does not fit) and programs it, decoding
    /// still off; then registers the configuration ports (0xCF8..0xD00), both memory windows (each one range) and, when some BAR is
    /// an I/O BAR ([`Bus::io_window`]), the whole I/O window. All are fixed from here on.
    ///
    /// Mapped BARs ([`Function::mapped`]): returned in (slot, function, BAR) order, which is their region table entry's
    /// index: the launch passes this list, in this order, to `execution::Backing::machine`, which maps each object and
    /// publishes every entry disabled before any vCPU exists. From then on the configuration ports publish entry i (base,
    /// length, the resident's alias of it, `vm::mapping_plan`'s for this order, and whether it decodes) after each
    /// configuration write to its function that changes whether or where it decodes: memory decoding on, and the BAR
    /// wholly inside one of the bus's windows ([`Bus::windows`], as the windows decode). That handler
    /// runs in the writing vCPU's port exit, under the ports' registry lock (the single writer), so the resident's remap
    /// trigger sees each publish. `Err` when a mapped BAR is not a memory BAR of its object's length, when one already
    /// decodes, or when there is no table ([`Bus::publish_to`]).
    pub fn install(self, devices: &mut Devices) -> crate::Result<Mapped> {
        let requests = self.requests();
        let ws = self.windows;
        let w = ws.low;
        for p in place::place(&requests, ws)? {
            let r = p.request;
            let f = self.slots[usize::from(r.slot)][usize::from(r.function)].as_ref();
            f.expect("a requesting function").assign(r.bar, p.base);
        }
        let mut found = Vec::new();
        for r in &requests {
            let f = self.slots[usize::from(r.slot)][usize::from(r.function)].as_ref().unwrap();
            let Some(m) = f.mapped(r.bar) else { continue };
            let what = format!("PCI {:02x}.{} BAR{}", r.slot, r.function, r.bar);
            if r.kind == BarKind::Io || m.len() != r.len {
                return Err(format!("{what}: a mapped BAR is a memory BAR of its device memory's length"));
            }
            if f.bars()[usize::from(r.bar)].is_some() {
                return Err(format!("{what}: a mapped BAR decodes before the launch"));
            }
            found.push((r.slot, r.function, r.bar, m));
        }
        // `requests` is in (slot, function) order, each function's in its request order: sort by BAR too.
        found.sort_by_key(|&(s, f, b, _)| (s, f, b));
        let lens: Vec<u64> = found.iter().map(|m| m.3.len()).collect();
        // The aliases do not depend on where the backing ends (any nonzero end).
        let aliases = crate::vm::mapping_plan(1, &lens).aliases;
        let publishes = Arc::new(AtomicU64::new(0));
        let live: Vec<_> = self
            .slots
            .iter()
            .enumerate()
            .flat_map(|(s, fs)| fs.iter().enumerate().map(move |(n, f)| ((s, n), f)))
            .filter_map(|(at, f)| f.as_ref()?.live().map(|(bar, w)| (at, bar, w)))
            .collect();
        // The VM has one table of live mappings ([`live::Window::new`]) and one pool.
        if live.len() > 1 {
            return Err(format!("PCI: {} live memory windows, at most one", live.len()));
        }
        let window = live.first().map(|(_, _, w)| w.clone());
        let mapped = match (&self.table, found.is_empty() && live.is_empty()) {
            (_, true) => None,
            (None, false) => return Err("PCI: mapped BARs without a region table".into()),
            (Some(table), false) => Some(MappedBars {
                table: table.clone(),
                entries: found
                    .iter()
                    .zip(&aliases)
                    .map(|((s, f, b, m), &(alias, _))| MappedBar {
                        at: (usize::from(*s), usize::from(*f)),
                        bar: *b,
                        len: m.len(),
                        alias,
                        decoding: None,
                    })
                    .collect(),
                live,
                publishes: publishes.clone(),
                windows: ws,
            }),
        };
        let installed = Mapped {
            regions: found.into_iter().map(|m| m.3).collect(),
            publishes,
            window,
        };
        let io = requests.iter().any(|r| r.kind == BarKind::Io);
        let (mut ports, window, io_window) = self.into_parts();
        ports.mapped = mapped;
        devices.register_ports(0xcf8, 8, Arc::new(Mutex::new(ports)))?;
        let high = MemoryWindow { start: ws.high.start(), ..window.clone() };
        devices
            .register(w.start().into(), w.len(), Arc::new(Mutex::new(window)))
            .map_err(|e| format!("PCI memory window {:X}H-{:X}H: {e}", w.start(), w.end() - 1))?;
        let h = ws.high;
        devices
            .register(h.start(), platform::Window64::SIZE, Arc::new(Mutex::new(high)))
            .map_err(|e| format!("PCI memory window {:X}H-{:X}H: {e}", h.start(), h.end() - 1))?;
        if io {
            let (first, last) = platform::IO_WINDOW;
            devices.register_ports(
                first.into(),
                u32::from(last - first) + 1,
                Arc::new(Mutex::new(io_window)),
            )?;
        }
        Ok(installed)
    }
    fn into_parts(self) -> (ConfigPorts, MemoryWindow, IoWindow) {
        // The present functions in (slot, function) order: the order the window decodes in.
        let mut present = Vec::new();
        for (s, functions) in self.slots.iter().enumerate() {
            for (n, f) in functions.iter().enumerate() {
                if let Some(f) = f {
                    present.push(Present {
                        at: (s << 3 | n) as u64,
                        f: f.clone(),
                    });
                }
            }
        }
        let slots = Arc::new(self.slots);
        let present: Arc<[Present]> = present.into();
        (
            ConfigPorts {
                address: 0,
                slots: slots.clone(),
                mapped: None,
                reset: self.reset,
                outside: Outside { windows: self.windows, reported: std::collections::HashMap::new() },
            },
            MemoryWindow {
                slots,
                present: present.clone(),
                start: self.windows.low.start().into(),
                windows: self.windows,
                mapped: self.table,
            },
            IoWindow { present },
        )
    }
}

/// Configuration mechanism #1 (PCI 3.0 3.2.2.3.2) on ports 0xCF8..0xD00: the address register at offsets 0-3, the
/// data register at 4-7. `Devices::port` delivers an access inside the range as one call with its offset; one that
/// runs past 0xCFF (e.g. 2 bytes at 0xCFF) it splits into bytes, the last of which falls on the unowned port 0xD00:
/// byte 3 of the data register is accessed alone and the rest reads as all-ones / is dropped.
struct ConfigPorts {
    address: u32,
    slots: Arc<Slots>,
    /// The mapped BARs and where they decode as last published ([`Bus::install`]); `None`: none.
    mapped: Option<MappedBars>,
    /// The reset control register at CF9H, when the machine has one.
    reset: Option<chipset::ResetControl>,
    /// Memory BARs that decode outside both windows, reported once each ([`Outside`]).
    outside: Outside,
}

/// Memory BARs a firmware (or guest) made decode outside both windows the bus forwards: such a BAR does not decode
/// (the root bridge forwards only its windows), and a display there stays black, so natemu says so on stderr, once per
/// BAR and base.
struct Outside {
    windows: platform::Windows,
    /// Per (slot, function, BAR), the base last reported.
    reported: std::collections::HashMap<(usize, usize, usize), u64>,
}
impl Outside {
    /// The lines to report for function `at`'s BARs `bars` as they decode now: one per memory BAR newly decoding
    /// outside both windows (a BAR that decodes inside again, or stops decoding, may be reported again later). A size
    /// probe with decoding on is no placement: a base whose low half is the BAR's size mask, or whose upper half is all
    /// ones (a 64-bit BAR's halves probed in turn), is not reported (Linux and OVMF size with decoding off anyway).
    fn note(&mut self, at: (usize, usize), bars: &[Option<Bar>; BARS]) -> Vec<String> {
        let w = self.windows;
        let mut lines = Vec::new();
        for (i, bar) in bars.iter().enumerate() {
            let key = (at.0, at.1, i);
            match bar {
                Some(b) if b.kind != BarKind::Io && !w.holds(b.base, b.len) && !Self::probe(b) => {
                    if self.reported.insert(key, b.base) != Some(b.base) {
                        lines.push(format!(
                            "natemu: PCI {:02x}.{} BAR{i} at {:#x}: outside the windows natemu forwards ({:X}H-{:X}H, \
                             {:X}H-{:X}H); it does not decode",
                            at.0,
                            at.1,
                            b.base,
                            w.low.start(),
                            w.low.end() - 1,
                            w.high.start(),
                            w.high.end() - 1
                        ));
                    }
                }
                _ => {
                    self.reported.remove(&key);
                }
            }
        }
        lines
    }
    /// Whether `b`'s base is what a size probe of either half leaves (the doc of [`Outside::note`]).
    fn probe(b: &Bar) -> bool {
        b.base as u32 == !(b.len as u32).wrapping_sub(1) & !0xf || b.base >> 32 == 0xffff_ffff
    }
}

/// What [`Bus::install`] gives the launch about mapped BARs.
pub struct Mapped {
    /// Their device memory, in region table order: the list `execution::Backing::machine` takes.
    pub regions: Vec<Arc<DeviceMemory>>,
    /// Publishes made so far (effective decode changes).
    pub publishes: Arc<AtomicU64>,
    /// The live memory window, if a function has one ([`Function::live`]).
    pub window: Option<Arc<live::Window>>,
}
/// The mapped BARs, entry i of the region table each, and where each decodes as last published.
struct MappedBars {
    table: Table,
    entries: Vec<MappedBar>,
    /// The live windows: (slot, function), BAR, window.
    live: Vec<((usize, usize), u8, Arc<live::Window>)>,
    publishes: Arc<AtomicU64>,
    /// The bus's windows: a BAR decodes only wholly inside one.
    windows: platform::Windows,
}
struct MappedBar {
    /// (slot, function).
    at: (usize, usize),
    bar: u8,
    len: u64,
    alias: u64,
    /// The base it decodes at, as last published (`None`: disabled; every entry starts so, as `Backing::machine`
    /// publishes it).
    decoding: Option<u64>,
}
impl MappedBars {
    /// After a configuration write to function `at`: publishes each of its mapped BARs whose decoding changed.
    fn update(&mut self, slots: &Slots, at: (usize, usize)) {
        for (i, e) in self.entries.iter_mut().enumerate().filter(|(_, e)| e.at == at) {
            let f = slots[at.0][at.1].as_ref().expect("a function with a mapped BAR");
            let now = f.bars()[usize::from(e.bar)].filter(|b| decodes(b, self.windows)).map(|b| b.base);
            if now == e.decoding {
                continue;
            }
            e.decoding = now;
            self.table.publish(
                i,
                MappedRegion {
                    base: now.unwrap_or(0),
                    len: e.len,
                    alias: e.alias,
                    enabled: u32::from(now.is_some()),
                },
            );
            self.publishes.fetch_add(1, SeqCst);
        }
        for (_, bar, window) in self.live.iter().filter(|(a, ..)| *a == at) {
            let f = slots[at.0][at.1].as_ref().expect("a function with a live window");
            if window.decode(f.bars()[usize::from(*bar)].filter(|b| decodes(b, self.windows)).map(|b| b.base)) {
                self.table.bump();
            }
        }
    }
}
/// Whether memory BAR `bar` lies wholly inside one of `windows`, so that it decodes.
fn decodes(bar: &Bar, windows: platform::Windows) -> bool {
    bar.kind != BarKind::Io && windows.holds(bar.base, bar.len)
}
impl ConfigPorts {
    /// The function the address register selects: enabled (bit 31), bus 0 (23:16), slot (15:11) and function (10:8)
    /// present; its register, and whether it is function 0 of a slot with other functions.
    fn selected(&self) -> Option<(&Arc<dyn Function>, usize, bool)> {
        let a = self.address;
        if a >> 31 != 1 || (a >> 16) & 0xff != 0 {
            return None;
        }
        let functions = &self.slots[((a >> 11) & 0x1f) as usize];
        let n = ((a >> 8) & 7) as usize;
        let multi = n == 0 && functions[1..].iter().any(Option::is_some);
        Some((functions[n].as_ref()?, ((a >> 2) & 0x3f) as usize, multi))
    }
}
impl ConfigPorts {
    /// After a configuration write to function `at`: one stderr line for each of its memory BARs that newly decodes
    /// outside both windows ([`Outside`]).
    fn warn_outside(&mut self, at: (usize, usize)) {
        let Some(f) = self.slots[at.0][at.1].as_ref() else { return };
        for line in self.outside.note(at, &f.bars()) {
            eprintln!("{line}");
        }
    }
}
impl Device for ConfigPorts {
    fn read(&mut self, _: usize, offset: u64, size: u64) -> Option<u64> {
        let ones = mask(size);
        Some(match offset {
            1 if size == 1 && self.reset.is_some() => self.reset.as_ref().map_or(ones, |r| r.read().into()),
            // The address register is read as a dword; narrower reads are not claimed (3.2.2.3.2).
            0 if size == 4 => self.address.into(),
            4..=7 if offset - 4 + size <= 4 => match self.selected() {
                Some((f, reg, multi)) => {
                    // The bus sets function 0's multi-function bit (QEMU does too), so functions need not know
                    // their neighbours.
                    let multi = if reg == 3 && multi { MULTI_FUNCTION } else { 0 };
                    let value = f.config_read(reg) | multi;
                    u64::from(value) >> (8 * (offset - 4)) & ones
                }
                None => ones,
            },
            _ => ones,
        })
    }
    fn write(&mut self, _: usize, offset: u64, size: u64, value: u64) -> bool {
        match offset {
            1 if size == 1 && self.reset.is_some() => {
                if let Some(r) = &mut self.reset {
                    r.write(value as u8);
                }
            }
            // Only a dword write reaches the address register (3.2.2.3.2); narrower ones are ignored. It keeps
            // only the defined bits: enable, bus, device, function, register (bits 30:24 and 1:0 read 0). QEMU's
            // i440FX stores the raw value; this follows the specification.
            0 if size == 4 => self.address = value as u32 & 0x80ff_fffc,
            4..=7 if offset - 4 + size <= 4 => {
                if let Some((f, reg, _)) = self.selected() {
                    f.config_write(reg, offset - 4, &value.to_le_bytes()[..size as usize]);
                    let a = self.address as usize;
                    let at = (a >> 11 & 0x1f, a >> 8 & 7);
                    if let Some(m) = &mut self.mapped {
                        m.update(&self.slots, at);
                    }
                    self.warn_outside(at);
                }
            }
            _ => {}
        }
        true
    }
}

/// A present function and its place: slot << 3 | function.
struct Present {
    at: u64,
    f: Arc<dyn Function>,
}

/// The memory window as one registered range: each access goes to the function whose memory BAR decodes it. `Direct`,
/// so the registry never takes a mutex around a slow function; the function lists are immutable and
/// `Function::bars` lock-free.
#[derive(Clone)]
struct MemoryWindow {
    /// By slot and function, for polls.
    slots: Arc<Slots>,
    /// The present functions, lowest (slot, function) first, for decoding.
    present: Arc<[Present]>,
    /// The start of the window registered: an access's offset is from it.
    start: u64,
    /// Both windows: a BAR decodes only wholly inside one of them.
    windows: platform::Windows,
    /// Published mapped BAR table (shared with the resident's `MappedRegions`). Checked for mapped BARs
    /// in `page_claim` so a mapped BAR is never reported claimed ahead of `MappedRegions::publish`.
    mapped: Option<Table>,
}
impl MemoryWindow {
    /// The function whose memory BAR decodes `[addr, addr + size)`, lowest (slot, function, BAR) first if BARs
    /// overlap (a guest error, kept deterministic): the function, its token prefix (slot << 6 | function << 3 | BAR),
    /// the BAR and the offset in it. A BAR not wholly inside the window does not decode; I/O BARs are not in it.
    fn decode(&self, addr: u64, size: u64) -> Option<(&Arc<dyn Function>, u64, u8, u64)> {
        self.present.iter().find_map(|p| {
            p.f.bars().iter().enumerate().find_map(|(i, bar)| {
                let bar = bar.filter(|b| decodes(b, self.windows))?;
                (addr >= bar.base && addr + size <= bar.base + bar.len)
                    .then(|| (&p.f, p.at << 3 | i as u64, i as u8, addr - bar.base))
            })
        })
    }
}
impl Direct for MemoryWindow {
    fn access(&self, vcpu: usize, offset: u64, size: u64, value: Option<u64>) -> Access {
        match self.decode(self.start + offset, size) {
            Some((f, prefix, bar, off)) => match f.bar_access(vcpu, bar, off, size, value) {
                Access::Deferred(t) => {
                    assert!(
                        t >> TOKEN_BITS == 0,
                        "function token {t:#x} uses the slot, function and BAR bits"
                    );
                    Access::Deferred(prefix << TOKEN_BITS | t)
                }
                other => other,
            },
            // As an unclaimed address on a PC: reads all-ones, writes are dropped.
            None => Access::Completed(if value.is_none() { mask(size) } else { 0 }),
        }
    }
    fn poll(&self, vcpu: usize, token: u64) -> Access {
        let prefix = token >> TOKEN_BITS;
        let (slot, function, bar) = (prefix >> 6, prefix >> 3 & 7, prefix & 7);
        let f = self
            .slots
            .get(slot as usize)
            .and_then(|fs| fs[function as usize].as_ref());
        match f {
            Some(f) if bar < BARS as u64 => {
                match f.bar_poll(vcpu, bar as u8, token & ((1 << TOKEN_BITS) - 1)) {
                    Access::Deferred(t) => Access::Deferred(prefix << TOKEN_BITS | t),
                    other => other,
                }
            }
            _ => Access::Refused,
        }
    }
    fn page_claim(&self, offset: u64) -> crate::devices::PageClaim {
        let page = self.start + offset;
        let end = page + 4096;
        let unmapped_claimed = self.present.iter().any(|p| {
            p.f.bars().iter().enumerate().any(|(i, bar)| {
                bar.filter(|b| decodes(b, self.windows))
                    .is_some_and(|b| b.base < end && page < b.base + b.len)
                    && p.f.mapped(i as u8).is_none()
            })
        });
        let mapped_claimed = self.mapped.as_ref().is_some_and(|table| {
            let (_, regions) = table.read();
            regions
                .iter()
                .any(|r| r.enabled != 0 && r.base < end && page < r.base + r.len)
        });
        if unmapped_claimed || mapped_claimed {
            crate::devices::PageClaim::DynamicClaimed
        } else {
            crate::devices::PageClaim::DynamicUnclaimed
        }
    }
}
impl Device for MemoryWindow {
    fn read(&mut self, _: usize, _: u64, _: u64) -> Option<u64> {
        None
    }
    fn write(&mut self, _: usize, _: u64, _: u64, _: u64) -> bool {
        false
    }
    fn access(&mut self, vcpu: usize, offset: u64, size: u64, value: Option<u64>) -> Access {
        Direct::access(self, vcpu, offset, size, value)
    }
    fn poll(&mut self, vcpu: usize, token: u64) -> Access {
        Direct::poll(self, vcpu, token)
    }
    /// Every function, even after one is not done (`Devices::quiesce` reaches only registered devices).
    fn quiesce(&mut self) -> crate::Result<bool> {
        let results: Vec<_> = self.present.iter().map(|p| p.f.quiesce()).collect();
        results.into_iter().try_fold(true, |done, r| Ok(done & r?))
    }
    fn direct(&self) -> Option<Arc<dyn Direct>> {
        Some(Arc::new(self.clone()))
    }
}

/// The I/O window ([`platform::IO_WINDOW`]) as one registered port range, present only when some function has an I/O
/// BAR: each access goes to the function whose I/O BAR decodes it, lowest (slot, function, BAR) first. An access lying
/// wholly in one BAR is one call; otherwise it is made byte by byte, each byte decoded on its own, as the registry does
/// at a range's end. A byte no BAR claims reads FFH and a write to it is dropped, as an unclaimed port on a PC (the
/// registry sees the whole window as owned, so under `strict_unassigned` such bytes are not refused, and the run report
/// counts them as owned). Port accesses are synchronous: a function's deferred or refused access is a refusal (the
/// vCPU stops), and earlier bytes of a split access stay made, as in the registry.
struct IoWindow {
    present: Arc<[Present]>,
}
impl IoWindow {
    /// The function whose I/O BAR decodes ports `[port, port + size)`: the BAR, and the offset in it. A BAR decodes
    /// only when it ends at or below 10000H: its upper 16 bits stay writable (PCI 3.0 6.2.5.1), and x86 port addresses
    /// have none.
    fn decode(&self, port: u64, size: u64) -> Option<(&Arc<dyn Function>, u8, u64)> {
        self.present.iter().find_map(|p| {
            p.f.bars().iter().enumerate().find_map(|(i, bar)| {
                let bar = bar.filter(|b| b.kind == BarKind::Io)?;
                let end = bar.base.checked_add(bar.len)?;
                (end <= 0x1_0000 && port >= bar.base && port + size <= end)
                    .then(|| (&p.f, i as u8, port - bar.base))
            })
        })
    }
    /// A read (`value` `None`, its value returned) or write of `size` bytes at `offset` in the window; `None` refused.
    fn serve(&self, vcpu: usize, offset: u64, size: u64, value: Option<u64>) -> Option<u64> {
        let port = u64::from(platform::IO_WINDOW.0) + offset;
        let call = |(f, bar, off): (&Arc<dyn Function>, u8, u64), size, value| {
            match f.bar_access(vcpu, bar, off, size, value) {
                Access::Completed(v) => Some(v & mask(size)),
                Access::Deferred(_) | Access::Refused => None,
            }
        };
        if let Some(d) = self.decode(port, size) {
            return call(d, size, value);
        }
        let mut out = 0;
        for k in 0..size {
            let byte = match self.decode(port + k, 1) {
                Some(d) => call(d, 1, value.map(|v| v >> (8 * k) & 0xff))?,
                None => 0xff,
            };
            out |= byte << (8 * k);
        }
        Some(out)
    }
}
impl Device for IoWindow {
    fn read(&mut self, vcpu: usize, offset: u64, size: u64) -> Option<u64> {
        self.serve(vcpu, offset, size, None)
    }
    fn write(&mut self, vcpu: usize, offset: u64, size: u64, value: u64) -> bool {
        self.serve(vcpu, offset, size, Some(value)).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{Device, Direct};
    use configuration::{PciBarConfiguration, PciBarPrefetchable, PciBridgeSubclass, PciClassCode, PciHeaderType};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};

    /// A function with movable BARs that records its accesses: writes are stored (`bar << 48 | offset << 8 | value`),
    /// reads return `id << 32 | bar << 24 | offset`, a read at [`DEFER`] defers with token 5, and polls are stored
    /// (`bar << 52 | token`) and defer again with the token plus one.
    struct Stub {
        id: u64,
        layout: [Option<(BarKind, u64)>; BARS],
        base: [AtomicU64; BARS],
        on: AtomicBool,
        quiesced: AtomicBool,
        done: bool,
        last_write: AtomicU64,
        last_config: AtomicU64,
        polled: AtomicU64,
    }
    const OFF: u64 = u64::MAX;
    const DEFER: u64 = 0xd0;
    impl Stub {
        /// BAR0 alone: 32 KiB of 32-bit memory at `base`.
        fn new(id: u64, base: u64) -> Arc<Self> {
            Self::with(id, &[(0, BarKind::Mem32, 0x8000, base)])
        }
        /// BARs (index, kind, len, base).
        fn with(id: u64, bars: &[(u8, BarKind, u64, u64)]) -> Arc<Self> {
            let mut layout = [None; BARS];
            let base: [AtomicU64; BARS] = std::array::from_fn(|_| AtomicU64::new(OFF));
            for &(i, kind, len, b) in bars {
                layout[usize::from(i)] = Some((kind, len));
                base[usize::from(i)].store(b, SeqCst);
            }
            Arc::new(Stub {
                id,
                layout,
                base,
                on: AtomicBool::new(true),
                quiesced: AtomicBool::new(false),
                done: true,
                last_write: AtomicU64::new(OFF),
                last_config: AtomicU64::new(OFF),
                polled: AtomicU64::new(OFF),
            })
        }
    }
    impl Function for Stub {
        fn config_read(&self, reg_idx: usize) -> u32 {
            (self.id as u32) << 24 | reg_idx as u32
        }
        fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
            self.last_config
                .store((reg_idx as u64) << 16 | offset << 8 | u64::from(data[0]), SeqCst);
        }
        fn bars(&self) -> [Option<Bar>; BARS] {
            std::array::from_fn(|i| {
                let (kind, len) = self.layout[i]?;
                self.on.load(SeqCst).then(|| Bar {
                    kind,
                    base: self.base[i].load(SeqCst),
                    len,
                })
            })
        }
        fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
            (0..BARS)
                .filter_map(|i| self.layout[i].map(|(k, len)| (i as u8, k, len)))
                .collect()
        }
        fn assign(&self, index: u8, base: u64) {
            self.base[usize::from(index)].store(base, SeqCst);
        }
        fn bar_access(&self, _: usize, bar: u8, offset: u64, _: u64, value: Option<u64>) -> Access {
            let bar = u64::from(bar);
            match value {
                Some(v) => {
                    self.last_write.store(bar << 48 | offset << 8 | v, SeqCst);
                    Access::Completed(0)
                }
                None if offset == DEFER => Access::Deferred(5),
                None => Access::Completed(self.id << 32 | bar << 24 | offset),
            }
        }
        fn bar_poll(&self, _: usize, bar: u8, token: u64) -> Access {
            self.polled.store(u64::from(bar) << 52 | token, SeqCst);
            Access::Deferred(token + 1)
        }
        fn quiesce(&self) -> crate::Result<bool> {
            self.quiesced.store(true, SeqCst);
            Ok(self.done)
        }
    }

    /// A function as the real ones are built: a `PciConfiguration` with its BARs, published through [`Bars`] from
    /// each configuration write (reads and writes as `Stub`'s).
    struct Live {
        id: u64,
        config: Mutex<PciConfiguration>,
        requests: Vec<(u8, BarKind, u64)>,
        bars: Bars,
        last_write: AtomicU64,
    }
    impl Live {
        /// BARs (index, kind, len, base), decoding off.
        fn new(id: u64, bars: &[(u8, BarKind, u64, u64)]) -> Arc<Self> {
            let mut config = PciConfiguration::new(
                0x1234,
                0x5678,
                0,
                PciClassCode::BridgeDevice,
                &PciBridgeSubclass::HostBridge,
                None,
                PciHeaderType::Device,
                0,
                0,
                None,
            );
            for &(i, kind, len, base) in bars {
                let bar = PciBarConfiguration::new(
                    i.into(),
                    len,
                    kind.into(),
                    PciBarPrefetchable::NotPrefetchable,
                )
                .set_address(base);
                config.add_pci_bar(&bar).unwrap();
            }
            let requests: Vec<_> = bars.iter().map(|&(i, k, len, _)| (i, k, len)).collect();
            let bars = Bars::new(&requests);
            bars.publish(&config);
            Arc::new(Live {
                id,
                config: Mutex::new(config),
                requests,
                bars,
                last_write: AtomicU64::new(OFF),
            })
        }
        fn write(&self, offset: usize, bytes: &[u8]) {
            self.config_write(offset / 4, (offset % 4) as u64, bytes);
        }
        fn reg(&self, reg_idx: usize) -> u32 {
            self.config_read(reg_idx)
        }
    }
    impl Function for Live {
        fn config_read(&self, reg_idx: usize) -> u32 {
            self.config.lock().unwrap().read_reg(reg_idx)
        }
        fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
            let mut c = self.config.lock().unwrap();
            c.write_config_register(reg_idx, offset, data);
            self.bars.publish(&c);
        }
        fn bars(&self) -> [Option<Bar>; BARS] {
            self.bars.get()
        }
        fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
            self.requests.clone()
        }
        fn assign(&self, index: u8, base: u64) {
            self.bars
                .assign(&mut self.config.lock().unwrap(), index, base);
        }
        fn bar_access(&self, _: usize, bar: u8, offset: u64, _: u64, value: Option<u64>) -> Access {
            let bar = u64::from(bar);
            match value {
                Some(v) => {
                    self.last_write.store(bar << 48 | offset << 8 | v, SeqCst);
                    Access::Completed(0)
                }
                None => Access::Completed(self.id << 32 | bar << 24 | offset),
            }
        }
        fn bar_poll(&self, _: usize, _: u8, _: u64) -> Access {
            Access::Refused
        }
        fn quiesce(&self) -> crate::Result<bool> {
            Ok(true)
        }
    }

    fn ports() -> Devices {
        ports_with(&[])
    }
    /// The configuration ports of a bus with functions (slot, function, f).
    fn ports_with(fs: &[(u8, u8, Arc<dyn Function>)]) -> Devices {
        let mut b = Bus::new();
        for (s, n, f) in fs {
            b.add(*s, *n, f.clone()).unwrap();
        }
        let mut d = Devices::new(1 << 30);
        b.install(&mut d).unwrap();
        d
    }
    fn win(fs: &[(u8, &Arc<Stub>)]) -> MemoryWindow {
        let fs: Vec<_> = fs.iter().map(|&(s, f)| (s, 0, f.clone() as Arc<dyn Function>)).collect();
        win_at(&fs)
    }
    /// The window of a bus with functions (slot, function, f).
    fn win_at(fs: &[(u8, u8, Arc<dyn Function>)]) -> MemoryWindow {
        win_in(platform::Window::KERNEL, fs)
    }
    /// [`win_at`] of a bus forwarding `window`.
    fn win_in(window: platform::Window, fs: &[(u8, u8, Arc<dyn Function>)]) -> MemoryWindow {
        let mut b = Bus::with_window(window);
        for (s, n, f) in fs {
            b.add(*s, *n, f.clone()).unwrap();
        }
        b.into_parts().1
    }
    /// The I/O window of a bus with functions (slot, function, f), BARs where the functions have them.
    fn io_at(fs: &[(u8, u8, Arc<dyn Function>)]) -> IoWindow {
        let mut b = Bus::new();
        for (s, n, f) in fs {
            b.add(*s, *n, f.clone()).unwrap();
        }
        b.into_parts().2
    }
    /// A read of `size` bytes at window address `addr`.
    fn read(w: &MemoryWindow, addr: u64, size: u64) -> u64 {
        match w.access(0, addr - w.start, size, None) {
            Access::Completed(v) => v,
            other => panic!("read {addr:#x}: {other:?}"),
        }
    }
    const BASE: u64 = platform::Window::KERNEL.start() as u64;
    const ONES: u64 = 0xffff_ffff;
    fn bar(slot: u8) -> u64 {
        platform::Window::KERNEL.bar(slot).into()
    }
    /// Configuration address of register `reg` of slot.function.
    fn address(slot: u32, function: u32, reg: u32) -> u64 {
        u64::from(0x8000_0000 | slot << 11 | function << 8 | reg << 2)
    }

    #[test]
    fn type1_probe_as_linux_does_it() {
        let d = ports();
        assert_eq!(d.port(0, 0xcfb, 1, Some(0x80)), Ok(0)); // the probe's first, byte-wide write
        d.port(0, 0xcf8, 4, Some(0x8000_0000)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 4, None), Ok(0x8000_0000));
        // pci_sanity_check: class 0x0600 at 00:00.0 (register 2, bits 31:16)
        d.port(0, 0xcf8, 4, Some(0x8000_0008)).unwrap();
        assert_eq!(d.port(0, 0xcfe, 2, None), Ok(0x0600));
        d.port(0, 0xcf8, 4, Some(0x8000_0000)).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0x1237_8086));
        d.port(0, 0xcf8, 4, Some(0x8000_000c)).unwrap();
        assert_eq!(d.port(0, 0xcfe, 1, None), Ok(0)); // header type 0
    }
    #[test]
    fn absent_function_reads_all_ones_and_ignores_writes() {
        let d = ports();
        d.port(0, 0xcf8, 4, Some(0x8000_0000 | 5 << 11)).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0xffff_ffff));
        assert_eq!(d.port(0, 0xcfd, 1, None), Ok(0xff));
        assert_eq!(d.port(0, 0xcfc, 2, None), Ok(0xffff));
        d.port(0, 0xcfc, 4, Some(0x1234)).unwrap();
        d.port(0, 0xcf8, 4, Some(0x8000_0000)).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0x1237_8086));
    }
    #[test]
    fn byte_and_word_data_accesses_address_within_the_register() {
        let d = ports();
        d.port(0, 0xcf8, 4, Some(0x8000_0000)).unwrap();
        assert_eq!(d.port(0, 0xcfd, 1, None), Ok(0x80));
        assert_eq!(d.port(0, 0xcfe, 2, None), Ok(0x1237));
        assert_eq!(d.port(0, 0xcfd, 2, None), Ok(0x3780)); // 2 bytes at byte 1
        // A 2-byte access at 0xCFF crosses the end of the range: Devices::port splits it into byte 3 of the data
        // register and the unowned port 0xD00 (all-ones).
        assert_eq!(d.port(0, 0xcff, 2, None), Ok(0xff12));
    }
    #[test]
    fn address_without_enable_bit_reads_ones() {
        let d = ports();
        d.port(0, 0xcf8, 4, Some(0)).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0xffff_ffff));
        assert_eq!(d.port(0, 0xcfc, 1, None), Ok(0xff));
    }
    #[test]
    fn byte_write_to_cf9_does_not_change_the_address() {
        let d = ports();
        d.port(0, 0xcf8, 4, Some(0x8000_0008)).unwrap();
        d.port(0, 0xcf9, 1, Some(0xff)).unwrap();
        d.port(0, 0xcf8, 2, Some(0)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 4, None), Ok(0x8000_0008));
    }
    #[test]
    fn nonzero_bus_or_function_is_absent() {
        let d = ports();
        for addr in [0x8001_0000u64, 0x8000_0100] {
            d.port(0, 0xcf8, 4, Some(addr)).unwrap();
            assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0xffff_ffff));
        }
    }
    #[test]
    fn only_a_dword_write_changes_the_address_and_cf8_reads_as_unclaimed_below_dword() {
        let d = ports();
        d.port(0, 0xcf8, 4, Some(0x8000_0800)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 1, None), Ok(0xff));
        assert_eq!(d.port(0, 0xcf9, 1, None), Ok(0xff));
        assert_eq!(d.port(0, 0xcfa, 2, None), Ok(0xffff));
        d.port(0, 0xcfb, 1, Some(0)).unwrap();
        d.port(0, 0xcfa, 2, Some(0)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 4, None), Ok(0x8000_0800));
        d.port(0, 0xcf8, 4, Some(0xffff_ffff)).unwrap();
        assert_eq!(d.port(0, 0xcf8, 4, None), Ok(0x80ff_fffc));
    }

    /// The BAR0-only routing tests from before functions per slot and BARs beyond BAR0, unchanged but for the call
    /// signatures and the token layout.
    mod bar0_routing_unchanged {
        use super::*;

        #[test]
        fn installed_window_serves_accesses_through_the_registry() {
            let a = Stub::new(1, bar(1));
            let mut b = Bus::new();
            b.add(1, 0, a.clone()).unwrap();
            let mut d = Devices::new(1 << 30);
            b.install(&mut d).unwrap();
            // the registry's own lookup, then the handle it would call without the mutex
            let (dev, off) = d.find(bar(1) + 0x10).unwrap();
            assert_eq!(off, 0x1_0010);
            let direct = dev.lock().unwrap().direct().unwrap();
            assert_eq!(
                direct.access(0, off, 4, None),
                Access::Completed(1 << 32 | 0x10)
            );
            assert_eq!(direct.access(0, off, 4, Some(9)), Access::Completed(0));
            assert_eq!(a.last_write.load(SeqCst), 0x10 << 8 | 9);
        }
        #[test]
        fn window_routes_to_the_bar_that_decodes_the_address() {
            let (a, b) = (Stub::new(1, bar(1)), Stub::new(2, bar(2)));
            let w = win(&[(1, &a), (2, &b)]);
            assert_eq!(
                w.access(0, 0x1_0010, 4, None),
                Access::Completed(1 << 32 | 0x10)
            );
            assert_eq!(
                w.access(0, 0x2_7ff8, 8, None),
                Access::Completed(2 << 32 | 0x7ff8)
            );
            w.access(0, 0x2_0004, 4, Some(7));
            assert_eq!(b.last_write.load(SeqCst), 4 << 8 | 7);
            assert_eq!(a.last_write.load(SeqCst), OFF);
        }
        #[test]
        fn a_moved_bar_decodes_at_its_new_address_only() {
            let a = Stub::new(1, bar(1));
            let w = win(&[(1, &a)]);
            a.base[0].store(BASE + 0x8_0000, SeqCst);
            assert_eq!(
                w.access(0, 0x1_0000, 4, None),
                Access::Completed(0xffff_ffff)
            );
            assert_eq!(
                w.access(0, 0x8_0008, 4, None),
                Access::Completed(1 << 32 | 8)
            );
        }
        #[test]
        fn memory_decoding_off_reads_all_ones_and_ignores_writes() {
            let a = Stub::new(1, bar(1));
            let w = win(&[(1, &a)]);
            a.on.store(false, SeqCst);
            assert_eq!(w.access(0, 0x1_0000, 2, None), Access::Completed(0xffff));
            assert_eq!(w.access(0, 0x1_0000, 4, Some(5)), Access::Completed(0));
            assert_eq!(a.last_write.load(SeqCst), OFF);
        }
        #[test]
        fn window_addresses_no_bar_claims_read_all_ones() {
            let a = Stub::new(1, bar(1));
            let w = win(&[(1, &a)]);
            for (off, size, want) in [
                (0x1_8000, 4, 0xffff_ffff),
                (0x0, 1, 0xff),
                (0xfff_fff8, 8, u64::MAX),
            ] {
                assert_eq!(w.access(0, off, size, None), Access::Completed(want));
            }
            assert_eq!(w.access(0, 0x1_8000, 4, Some(1)), Access::Completed(0));
            assert_eq!(a.last_write.load(SeqCst), OFF);
        }
        #[test]
        fn overlapping_bars_route_to_the_lowest_slot() {
            let (a, b) = (Stub::new(1, BASE + 0x4_0000), Stub::new(2, BASE + 0x4_0000));
            let w = win(&[(5, &b), (3, &a)]);
            assert_eq!(
                w.access(0, 0x4_0008, 4, None),
                Access::Completed(1 << 32 | 8)
            );
        }
        #[test]
        fn a_bar_outside_the_window_does_not_decode() {
            let a = Stub::new(1, 0xf000_0000);
            let w = win(&[(1, &a)]);
            assert_eq!(
                w.access(0, 0x0fff_fff8, 4, None),
                Access::Completed(0xffff_ffff)
            );
            // straddling the end of the window: the part inside must not decode either
            a.base[0].store(0xf000_0000 - 0x4000, SeqCst);
            assert_eq!(
                w.access(0, 0x0fff_c000, 4, None),
                Access::Completed(0xffff_ffff)
            );
        }
        #[test]
        fn deferred_tokens_carry_the_slot() {
            let a = Stub::new(1, bar(4));
            let w = win(&[(4, &a)]);
            assert_eq!(w.poll(0, 4 << 58 | 9), Access::Deferred(4 << 58 | 10));
            assert_eq!(w.poll(0, 7 << 58), Access::Refused);
        }
    }

    #[test]
    fn routes_to_bar_n_with_offset() {
        // BARs 1, 3 (64-bit, with 4) and 5 of one function, and BAR0 of another.
        let a = Stub::with(
            1,
            &[
                (1, BarKind::Mem32, 0x1000, BASE + 0x10_0000),
                (3, BarKind::Mem64, 0x1_0000, BASE + 0x20_0000),
                (5, BarKind::Mem32, 0x100, BASE + 0x30_0000),
            ],
        );
        let b = Stub::new(2, bar(2));
        let w = win(&[(1, &a), (2, &b)]);
        assert_eq!(read(&w, BASE + 0x10_0ffc, 4), 1 << 32 | 1 << 24 | 0xffc);
        assert_eq!(read(&w, BASE + 0x20_8000, 8), 1 << 32 | 3 << 24 | 0x8000);
        assert_eq!(read(&w, BASE + 0x30_0010, 2), 1 << 32 | 5 << 24 | 0x10);
        assert_eq!(read(&w, bar(2) + 0x20, 4), 2 << 32 | 0x20);
        // past BAR5's end, and one access straddling it: unclaimed
        assert_eq!(read(&w, BASE + 0x30_0100, 4), ONES);
        assert_eq!(read(&w, BASE + 0x30_00fe, 4), ONES);
        w.access(0, 0x20_0040, 4, Some(3));
        assert_eq!(a.last_write.load(SeqCst), 3 << 48 | 0x40 << 8 | 3);
        // an I/O BAR is not in the memory window, even at an address inside it
        let c = Stub::with(3, &[(0, BarKind::Io, 0x100, BASE + 0x40_0000)]);
        let w = win(&[(3, &c)]);
        assert_eq!(read(&w, BASE + 0x40_0000, 4), ONES);
    }

    #[test]
    fn mem64_halves_written_in_either_order() {
        // a: a 64-bit BAR2-3 of 64 KiB at E010_0000; b: BAR0 elsewhere, in a higher slot, so a would win an overlap.
        let a = Live::new(1, &[(2, BarKind::Mem64, 0x1_0000, 0xe010_0000)]);
        let b = Live::new(2, &[(0, BarKind::Mem32, 0x8000, bar(2))]);
        let fs: [(u8, u8, Arc<dyn Function>); 2] = [(1, 0, a.clone()), (2, 0, b.clone())];
        let w = win_at(&fs);
        for f in [&a, &b] {
            f.write(4, &[COMMAND_MEMORY as u8]);
        }
        let at = |addr: u64| read(&w, addr + 0x10, 4);
        let a_bar2 = 1 << 32 | 2 << 24 | 0x10;
        assert_eq!(at(0xe010_0000), a_bar2);
        // Upper half first: the BAR is at 1_E010_0000, outside the window; its low 32 bits must not decode, even when
        // another function's BAR sits there.
        a.write(0x1c, &1u32.to_le_bytes());
        assert_eq!(at(0xe010_0000), ONES);
        b.write(0x10, &0xe010_0000u32.to_le_bytes());
        assert_eq!(at(0xe010_0000), 2 << 32 | 0x10);
        // then the lower half: still above 4 GiB
        a.write(0x18, &0xe030_0000u32.to_le_bytes());
        assert_eq!(at(0xe030_0000), ONES);
        a.write(0x1c, &0u32.to_le_bytes());
        assert_eq!(at(0xe030_0000), a_bar2);
        assert_eq!(at(0xe010_0000), 2 << 32 | 0x10);
        // Sizing, lower half first: neither the probe nor the restore of the lower half decodes until the upper is back.
        let probe = |order: [usize; 2]| {
            for off in order {
                a.write(off, &u32::MAX.to_le_bytes());
                assert_eq!(at(0xe030_0000), ONES, "probe of {off:#x}");
                assert_eq!(at(0xe010_0000), 2 << 32 | 0x10);
            }
            assert_eq!(
                (a.reg(6), a.reg(7)),
                (0xffff_0004, 0xffff_ffff),
                "64 KiB, 64-bit"
            );
            let [first, second] = order;
            for (off, value) in [(first, restore(first)), (second, restore(second))] {
                assert_eq!(at(0xe030_0000), ONES, "before restoring {off:#x}");
                a.write(off, &value.to_le_bytes());
            }
            assert_eq!(at(0xe030_0000), a_bar2);
        };
        fn restore(off: usize) -> u32 {
            if off == 0x18 { 0xe030_0000 } else { 0 }
        }
        probe([0x18, 0x1c]);
        probe([0x1c, 0x18]);
    }

    #[test]
    fn sizing_probe_decodes_nothing() {
        // a's BAR0 (32 KiB) sits just below b's, so a base not masked to its size would reach into b's BAR.
        let a = Live::new(1, &[(0, BarKind::Mem32, 0x8000, bar(1) + 0x8000)]);
        let b = Live::new(2, &[(0, BarKind::Mem32, 0x8000, bar(2))]);
        let fs: [(u8, u8, Arc<dyn Function>); 2] = [(1, 0, a.clone()), (2, 0, b.clone())];
        let w = win_at(&fs);
        for f in [&a, &b] {
            f.write(4, &[COMMAND_MEMORY as u8]);
        }
        let (old, b_at) = (bar(1) + 0x8000, 2 << 32 | 0x10);
        assert_eq!(read(&w, old + 0x10, 4), 1 << 32 | 0x10);
        // A dword probe: the register reads the size mask, a's old base decodes nothing, b is untouched.
        a.write(0x10, &u32::MAX.to_le_bytes());
        assert_eq!(a.reg(4), 0xffff_8000, "32 KiB, 32-bit memory");
        assert_eq!(read(&w, old + 0x10, 4), ONES);
        assert_eq!(read(&w, bar(2) + 0x10, 4), b_at);
        a.write(0x10, &(old as u32).to_le_bytes());
        assert_eq!(read(&w, old + 0x10, 4), 1 << 32 | 0x10);
        // A probe a byte at a time (the register keeps bits below the size until it is read back): a goes to its
        // old base or nowhere, never into b's BAR.
        for byte in 0..4 {
            a.write(0x10 + byte, &[0xff]);
            assert_eq!(read(&w, bar(2) + 0x10, 4), b_at, "after byte {byte}");
            assert!(
                [ONES, 1 << 32 | 0x10].contains(&read(&w, old + 0x10, 4)),
                "after byte {byte}"
            );
        }
        a.write(0x10, &(old as u32).to_le_bytes());
        assert_eq!(read(&w, old + 0x10, 4), 1 << 32 | 0x10);
    }

    #[test]
    fn overlapping_bars_pick_lowest() {
        let x = BASE + 0x4_0000;
        // 03.0: BAR1 elsewhere, BAR4 at x; 03.1: BAR0 at x; 05.0: BAR0 at x.
        let a = Stub::with(
            1,
            &[
                (1, BarKind::Mem32, 0x1000, BASE + 0x8_0000),
                (4, BarKind::Mem32, 0x1000, x),
            ],
        );
        let (b, c) = (Stub::new(2, x), Stub::new(3, x));
        let fs: [(u8, u8, Arc<dyn Function>); 3] =
            [(5, 0, c.clone()), (3, 0, a.clone()), (3, 1, b.clone())];
        let w = win_at(&fs);
        // the lowest slot, and in it function 0 before function 1 whatever their BAR numbers
        assert_eq!(read(&w, x + 8, 4), 1 << 32 | 4 << 24 | 8);
        // in one function, the lowest BAR
        a.base[1].store(x, SeqCst);
        assert_eq!(read(&w, x + 8, 4), 1 << 32 | 1 << 24 | 8);
        a.on.store(false, SeqCst);
        assert_eq!(read(&w, x + 8, 4), 2 << 32 | 8);
        b.on.store(false, SeqCst);
        assert_eq!(read(&w, x + 8, 4), 3 << 32 | 8);
    }

    #[test]
    fn function_bits_select_function() {
        let (a, b) = (Stub::new(1, bar(2)), Stub::new(2, BASE));
        let d = ports_with(&[(2, 0, a.clone()), (2, 3, b.clone())]);
        for (function, want) in [(0, 1 << 24 | 2), (3, 2 << 24 | 2), (5, 0xffff_ffff)] {
            d.port(0, 0xcf8, 4, Some(address(2, function, 2))).unwrap();
            assert_eq!(d.port(0, 0xcfc, 4, None), Ok(want), "function {function}");
        }
        // a write through function 3 reaches it alone
        d.port(0, 0xcf8, 4, Some(address(2, 3, 0x11))).unwrap();
        d.port(0, 0xcfd, 1, Some(0x5a)).unwrap();
        assert_eq!(b.last_config.load(SeqCst), 0x11 << 16 | 1 << 8 | 0x5a);
        assert_eq!(a.last_config.load(SeqCst), OFF);
        // functions 1-7 of slot 0 (the host bridge's) are absent
        d.port(0, 0xcf8, 4, Some(address(0, 3, 0))).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0xffff_ffff));
    }

    #[test]
    fn multifunction_bit_on_function_0_only_with_siblings() {
        let header = |d: &Devices, slot, function| {
            d.port(0, 0xcf8, 4, Some(address(slot, function, 3))).unwrap();
            d.port(0, 0xcfe, 1, None).unwrap()
        };
        // alone in its slot: header type 0, as the function reads it
        let d = ports_with(&[(2, 0, Stub::new(1, BASE))]);
        assert_eq!(header(&d, 2, 0), 0);
        // with a sibling: function 0's header type has bit 7; the sibling's, function 0's other registers, other
        // slots and the host bridge do not
        let d = ports_with(&[
            (2, 0, Stub::new(1, BASE)),
            (2, 1, Stub::new(2, BASE)),
            (4, 0, Stub::new(3, BASE)),
        ]);
        assert_eq!(header(&d, 2, 0), 0x80);
        d.port(0, 0xcf8, 4, Some(address(2, 0, 3))).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0x0180_0003));
        assert_eq!(header(&d, 2, 1), 0);
        assert_eq!(header(&d, 4, 0), 0);
        assert_eq!(header(&d, 0, 0), 0);
        d.port(0, 0xcf8, 4, Some(address(2, 0, 2))).unwrap();
        assert_eq!(d.port(0, 0xcfc, 4, None), Ok(0x0100_0002));
    }

    #[test]
    fn function_without_function_0_is_refused() {
        let mut b = Bus::new();
        let f = |id| -> Arc<dyn Function> { Stub::new(id, BASE) };
        assert!(b.add(2, 1, f(1)).is_err(), "no function 0 yet");
        assert!(b.add(2, 7, f(1)).is_err());
        assert!(b.add(2, 0, f(1)).is_ok());
        assert!(b.add(2, 7, f(2)).is_ok());
        assert!(b.add(2, 1, f(3)).is_ok());
        assert!(b.add(2, 1, f(4)).is_err(), "in use");
        assert!(b.add(2, 8, f(5)).is_err(), "functions 0-7");
        assert!(b.add(0, 1, f(6)).is_err(), "the host bridge's slot");
    }

    #[test]
    fn token_carries_slot_function_bar() {
        let x = BASE + 0x10_0000;
        let a = Stub::new(1, x + 0x1_0000);
        let b = Stub::with(
            2,
            &[
                (0, BarKind::Mem32, 0x1000, BASE + 0x20_0000),
                (4, BarKind::Mem32, 0x1000, x),
            ],
        );
        let fs: [(u8, u8, Arc<dyn Function>); 2] = [(3, 0, a.clone()), (3, 2, b.clone())];
        let w = win_at(&fs);
        let prefix = 3 << 58 | 2 << 55 | 4 << 52;
        assert_eq!(
            w.access(0, x + DEFER - BASE, 4, None),
            Access::Deferred(prefix | 5)
        );
        assert_eq!(w.poll(0, prefix | 5), Access::Deferred(prefix | 6));
        assert_eq!(b.polled.load(SeqCst), 4 << 52 | 5, "BAR 4, the function's token");
        assert_eq!(a.polled.load(SeqCst), OFF);
        // an absent function, and a BAR number past BAR5
        assert_eq!(w.poll(0, 3 << 58 | 1 << 55 | 5), Access::Refused);
        assert_eq!(w.poll(0, 3 << 58 | 2 << 55 | 6 << 52 | 5), Access::Refused);
    }

    #[test]
    fn bus_add_refuses_slot_zero_occupied_and_out_of_range() {
        let mut b = Bus::new();
        let a: Arc<dyn Function> = Stub::new(1, BASE);
        assert!(b.add(0, 0, a.clone()).is_err());
        assert!(b.add(32, 0, a.clone()).is_err());
        assert!(b.add(31, 0, a.clone()).is_ok());
        assert!(b.add(31, 0, a).is_err());
    }
    #[test]
    fn quiesce_reaches_every_function_and_reports_done_only_when_all_are() {
        let (a, mut b) = (Stub::new(1, BASE), Stub::new(2, BASE));
        Arc::get_mut(&mut b).unwrap().done = false;
        let c = Stub::new(3, BASE);
        let fs: [(u8, u8, Arc<dyn Function>); 3] =
            [(1, 0, a.clone()), (1, 1, b.clone()), (3, 0, c.clone())];
        let mut w = win_at(&fs);
        assert_eq!(Device::quiesce(&mut w), Ok(false));
        assert!([&a, &b, &c].iter().all(|f| f.quiesced.load(SeqCst)));
        let d = Stub::new(4, BASE);
        assert_eq!(Device::quiesce(&mut win(&[(1, &d)])), Ok(true));
    }
    #[test]
    fn install_registers_the_whole_window_with_the_registry() {
        let d = ports();
        assert!(d.find(BASE).is_some() && d.find(BASE + 0xfff_f000).is_some());
        assert!(d.find(BASE - 0x1000).is_none() && d.find(platform::Window::KERNEL.end().into()).is_none());
    }

    /// The ports the registry gives to some device: every port that strict mode does not refuse.
    fn owned_ports(d: &mut Devices) -> Vec<std::ops::Range<u32>> {
        d.strict = true;
        let mut ranges: Vec<std::ops::Range<u32>> = Vec::new();
        for p in 0..=0xffffu32 {
            if d.port(0, p as u16, 1, None).is_ok() {
                match ranges.last_mut() {
                    Some(r) if r.end == p => r.end = p + 1,
                    _ => ranges.push(p..p + 1),
                }
            }
        }
        d.strict = false;
        ranges
    }
    /// A 4-byte port read.
    fn inl(d: &Devices, port: u16) -> u64 {
        d.port(0, port, 4, None).unwrap()
    }

    #[test]
    fn install_places_and_programs_the_bars() {
        // 01.0: a virtio function's BAR0, created at its stride address; 03.0 and 03.1: BARs anywhere, placed at install
        let v = Live::new(1, &[(0, BarKind::Mem32, 0x8000, bar(1))]);
        let a = Live::new(
            2,
            &[
                (0, BarKind::Mem32, 0x1000, 0),
                (2, BarKind::Mem64, 0x1_0000, 0),
                (4, BarKind::Io, 0x40, 0),
            ],
        );
        let b = Live::new(3, &[(1, BarKind::Io, 0x100, 0)]);
        let before: Vec<u32> = (0..64).map(|r| v.reg(r)).collect();
        ports_with(&[(1, 0, v.clone()), (3, 0, a.clone()), (3, 1, b.clone())]);
        assert_eq!((0..64).map(|r| v.reg(r)).collect::<Vec<_>>(), before, "virtio BAR0 unchanged");
        // 03.0 BAR0 keeps its stride; BAR2-3 (64-bit) at the 64-bit window's start, 32 GiB; the I/O BARs largest first
        assert_eq!(a.reg(4), bar(3) as u32);
        assert_eq!((a.reg(6), a.reg(7)), (4, 8));
        assert_eq!(a.reg(8), 0xc100 | 1);
        assert_eq!(b.reg(5), 0xc000 | 1);
        // decoding stays off until the guest enables it
        assert!(a.bars().iter().chain(b.bars().iter()).all(Option::is_none));
        // a BAR that does not fit fails the launch, naming it
        let c = Live::new(4, &[(1, BarKind::Io, 0x4000, 0)]);
        let e = Live::new(5, &[(3, BarKind::Io, 0x4, 0)]);
        let mut bus = Bus::new();
        bus.add(6, 0, c).unwrap();
        bus.add(6, 1, e).unwrap();
        let err = bus.install(&mut Devices::new(1 << 30)).err().unwrap();
        assert!(err.contains("PCI 06.1 BAR3"), "{err}");
    }

    #[test]
    fn io_bar_routes_when_io_decoding_on() {
        let a = Live::new(1, &[(0, BarKind::Mem32, 0x1000, 0), (1, BarKind::Io, 0x40, 0)]);
        let b = Live::new(2, &[(2, BarKind::Io, 0x100, 0)]);
        let d = ports_with(&[(3, 0, a.clone()), (5, 0, b.clone())]);
        // b (256 bytes) at C000H, a (64) at C100H
        for f in [&a, &b] {
            f.write(4, &[COMMAND_IO as u8]);
        }
        assert_eq!(inl(&d, 0xc104), 1 << 24 | 4);
        assert_eq!(inl(&d, 0xc0fc), 2 << 24 | 0xfc);
        assert_eq!(d.port(0, 0xc13e, 2, None), Ok(0x3e), "the BAR's last two bytes");
        assert_eq!(d.port(0, 0xc011, 1, None), Ok(0x11));
        d.port(0, 0xc108, 2, Some(0xbeef)).unwrap();
        assert_eq!(a.last_write.load(SeqCst), 1 << 48 | 8 << 8 | 0xbeef);
        assert_eq!(b.last_write.load(SeqCst), OFF);
        // the memory enable alone does not open an I/O BAR; I/O enable does not open a memory BAR
        a.write(4, &[COMMAND_MEMORY as u8]);
        assert_eq!(inl(&d, 0xc104), ONES);
        assert_eq!(inl(&d, 0xc000), 2 << 24, "b still decodes");
        a.write(4, &[COMMAND_IO as u8]);
        assert_eq!(d.find(bar(3)).map(|(_, off)| off), Some(0x3_0000));
        assert_eq!(a.bars()[0], None);
        // a moved I/O BAR decodes at its new ports only
        a.write(0x14, &0xd000u32.to_le_bytes());
        assert_eq!(inl(&d, 0xc104), ONES);
        assert_eq!(inl(&d, 0xd004), 1 << 24 | 4);
        // overlapping I/O BARs: the lowest (slot, function, BAR)
        b.write(0x18, &0xd000u32.to_le_bytes());
        assert_eq!(inl(&d, 0xd010), 1 << 24 | 0x10);
    }

    #[test]
    fn io_bar_silent_when_io_decoding_off() {
        let a = Live::new(1, &[(0, BarKind::Io, 0x20, 0)]);
        let d = ports_with(&[(2, 0, a.clone())]);
        let silent = |why: &str| {
            assert_eq!(inl(&d, 0xc000), ONES, "{why}");
            assert_eq!(d.port(0, 0xc01f, 1, None), Ok(0xff), "{why}");
            d.port(0, 0xc004, 4, Some(5)).unwrap();
            assert_eq!(a.last_write.load(SeqCst), OFF, "{why}");
        };
        silent("as launched");
        a.write(4, &[(COMMAND_MEMORY | 1 << 2) as u8]);
        silent("memory and bus master enables only");
        a.write(4, &[COMMAND_IO as u8]);
        assert_eq!(inl(&d, 0xc01c), 0x1c);
        a.write(4, &[0]);
        silent("I/O enable cleared again");
    }

    #[test]
    fn io_access_straddling_bar_end() {
        // a: 16 ports at C000H, b: 16 ports at C010H, nothing at C020H
        let a = Stub::with(1, &[(0, BarKind::Io, 0x10, 0)]);
        let b = Stub::with(2, &[(3, BarKind::Io, 0x10, 0)]);
        let d = ports_with(&[(2, 0, a.clone()), (3, 0, b.clone())]);
        // bytes inside b, then unclaimed bytes past the last BAR
        assert_eq!(inl(&d, 0xc01e), 0xffff_0f0e, "b's last two bytes, then FFH");
        assert_eq!(d.port(0, 0xc01f, 2, None), Ok(0xff0f));
        // across the boundary of two BARs: each byte from its own function
        assert_eq!(d.port(0, 0xc00f, 2, None), Ok(0x000f));
        assert_eq!(inl(&d, 0xc00e), 0x0100_0f0e, "a's 0EH and 0FH, b's 00H and 01H");
        // a write: bytes inside are made one by one, the rest dropped
        d.port(0, 0xc01e, 4, Some(0x4433_2211)).unwrap();
        assert_eq!(b.last_write.load(SeqCst), 3 << 48 | 0xf << 8 | 0x22);
        d.port(0, 0xc00f, 2, Some(0x6655)).unwrap();
        assert_eq!(a.last_write.load(SeqCst), 0xf << 8 | 0x55);
        assert_eq!(b.last_write.load(SeqCst), 3 << 48 | 0x66);
    }

    #[test]
    fn io_bar_past_64k_does_not_decode() {
        // a: a 128 KiB I/O BAR at 0, so ports 0-1FFFFH, past 10000H; b: 64 ports whose upper 16 bits are set (the
        // register keeps them writable), its low 16 bits inside the window
        let a = Stub::with(1, &[(0, BarKind::Io, 0x2_0000, 0)]);
        let b = Stub::with(2, &[(0, BarKind::Io, 0x40, 0x1_c040)]);
        let fs: [(u8, u8, Arc<dyn Function>); 2] = [(2, 0, a.clone()), (3, 0, b.clone())];
        let mut w = io_at(&fs);
        for (offset, size) in [(0, 4), (0x40, 4), (0x3fff, 1)] {
            assert_eq!(w.read(0, offset, size), Some(mask(size)), "{offset:#x}");
        }
        assert!(w.write(0, 0x44, 4, 7));
        assert_eq!(a.last_write.load(SeqCst), OFF);
        assert_eq!(b.last_write.load(SeqCst), OFF);
        // ending at 10000H decodes
        b.base[0].store(0xffc0, SeqCst);
        assert_eq!(w.read(0, 0x3ffc, 4), Some(0x3c));
    }

    #[test]
    fn io_bar_deferral_is_refused() {
        let a = Stub::with(1, &[(0, BarKind::Io, 0x100, 0)]);
        let d = ports_with(&[(2, 0, a.clone())]);
        let refused = Err(natemu_abi::execution::mmio::DEVICE);
        assert_eq!(d.port(0, 0xc000 + DEFER as u16, 4, None), refused);
    }

    #[test]
    fn no_io_window_without_io_bars() {
        // a launch's bus: virtio functions with BAR0 only, one slot with two functions
        let mut bus = Bus::new();
        for (s, n) in [(1, 0), (2, 0), (3, 0), (3, 1)] {
            let f = Live::new(s.into(), &[(0, BarKind::Mem32, 0x8000, bar(s))]);
            bus.add(s, n, f).unwrap();
        }
        assert!(!bus.io_window());
        let mut d = Devices::new(1 << 30);
        bus.install(&mut d).unwrap();
        assert_eq!(owned_ports(&mut d), [0xcf8..0xd00], "the configuration ports alone");
        // one I/O BAR: the whole window, C000H-FFFFH
        let mut bus = Bus::new();
        bus.add(1, 0, Stub::new(1, 0)).unwrap();
        bus.add(4, 0, Stub::with(2, &[(5, BarKind::Io, 4, 0)])).unwrap();
        assert!(bus.io_window());
        let mut d = Devices::new(1 << 30);
        bus.install(&mut d).unwrap();
        assert_eq!(owned_ports(&mut d), [0xcf8..0xd00, 0xc000..0x1_0000]);
    }

    #[test]
    fn bars_refuse_malformed_requests_and_bases() {
        let refused = |requests: &[(u8, BarKind, u64)]| {
            std::panic::catch_unwind(|| Bars::new(requests)).is_err()
        };
        use BarKind::{Io, Mem32, Mem64};
        assert!(!refused(&[(0, Mem64, 16), (2, Io, 4), (5, Mem32, 1 << 31)]));
        for (bad, what) in [
            (&[(0, Mem64, 0x1000), (1, Mem32, 0x1000)][..], "BAR1 is BAR0-1's upper half"),
            (&[(2, Mem64, 0x1000), (3, Io, 4)][..], "BAR3 is BAR2-3's upper half"),
            (&[(1, Mem32, 0x1000), (0, Mem64, 0x1000)][..], "BAR0-1 over BAR1"),
            (&[(1, Io, 4), (1, Io, 4)][..], "BAR1 twice"),
            (&[(5, Mem64, 0x1000)][..], "BAR5-6"),
            (&[(0, Mem32, 8)][..], "memory below 16"),
            (&[(0, Io, 2)][..], "I/O below 4"),
            (&[(0, Mem32, 0x3000)][..], "not a power of two"),
        ] {
            assert!(refused(bad), "{what}");
        }
        let assign = |index: u8, base: u64| {
            let f = Live::new(1, &[(0, Mem32, 0x1000, 0), (2, Mem64, 0x1000, 0), (4, Io, 0x10, 0)]);
            let call = std::panic::AssertUnwindSafe(|| f.assign(index, base));
            std::panic::catch_unwind(call).is_err()
        };
        assert!(!assign(2, 1 << 32), "a 64-bit BAR above 4 GiB");
        assert!(assign(0, 1 << 32), "a 32-bit BAR above 4 GiB");
        assert!(assign(4, 0x1_0000_c000), "an I/O BAR above 4 GiB");
        assert!(assign(0, 0xe000_0800), "unaligned");
    }

    /// A [`Stub`] that counts its `bars()` calls: the decode's cost is one call per present function.
    struct Counting {
        inner: Arc<Stub>,
        calls: AtomicUsize,
    }
    impl Function for Counting {
        fn config_read(&self, reg_idx: usize) -> u32 {
            self.inner.config_read(reg_idx)
        }
        fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
            self.inner.config_write(reg_idx, offset, data)
        }
        fn bars(&self) -> [Option<Bar>; BARS] {
            self.calls.fetch_add(1, SeqCst);
            self.inner.bars()
        }
        fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
            self.inner.bar_requests()
        }
        fn assign(&self, index: u8, base: u64) {
            self.inner.assign(index, base)
        }
        fn bar_access(&self, vcpu: usize, bar: u8, offset: u64, size: u64, value: Option<u64>) -> Access {
            self.inner.bar_access(vcpu, bar, offset, size, value)
        }
        fn bar_poll(&self, vcpu: usize, bar: u8, token: u64) -> Access {
            self.inner.bar_poll(vcpu, bar, token)
        }
        fn quiesce(&self) -> crate::Result<bool> {
            self.inner.quiesce()
        }
    }

    /// An access walks the present functions once each, calling `bars()` once per function it reaches, not once per
    /// slot, function or BAR entry of the bus (the walk is over `Bus::into_parts`' flattened list).
    #[test]
    fn decode_calls_bars_once_per_present_function() {
        // functions on non-adjacent slots, slot 3 multi-function (functions 0 and 1)
        let at = [(3u8, 0u8, bar(3)), (3, 1, bar(5)), (9, 0, bar(9)), (20, 0, bar(20)), (31, 0, bar(31))];
        let fs: Vec<Arc<Counting>> = at
            .iter()
            .enumerate()
            .map(|(i, &(_, _, base))| {
                Arc::new(Counting { inner: Stub::new(i as u64 + 1, base), calls: AtomicUsize::new(0) })
            })
            .collect();
        let placed: Vec<(u8, u8, Arc<dyn Function>)> =
            at.iter().zip(&fs).map(|(&(s, n, _), f)| (s, n, f.clone() as Arc<dyn Function>)).collect();
        let calls = || fs.iter().map(|f| f.calls.swap(0, SeqCst)).collect::<Vec<_>>();
        let w = win_at(&placed);
        let io = io_at(&placed);
        // the last present function decodes: every function's bars() once
        assert_eq!(read(&w, bar(31) + 0x10, 4), 5 << 32 | 0x10);
        assert_eq!(calls(), [1; 5]);
        // nothing decodes: every function once again
        assert_eq!(read(&w, BASE + 0x3f_0000, 4), ONES);
        assert_eq!(calls(), [1; 5]);
        // the first decodes: the walk stops there
        assert_eq!(read(&w, bar(3) + 8, 4), 1 << 32 | 8);
        assert_eq!(calls(), [1, 0, 0, 0, 0]);
        // the I/O window walks the same list, once per function
        assert!(io.decode(0x1000, 4).is_none());
        assert_eq!(calls(), [1; 5]);
    }

    /// OVMF plan P5: the window per boot: the bus registers, decodes and places in whichever window it is given (a
    /// firmware boot's on i440FX: `chipset::window`).
    mod window {
        use super::*;
        use platform::Window;
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        /// OVMF's window on i440FX at 3 GiB of low RAM (natemu's most) and at 2 GiB (every smaller RAM).
        fn at3() -> Window {
            chipset::window(3 * GIB).unwrap()
        }
        fn at2() -> Window {
            chipset::window(2 * GIB).unwrap()
        }

        /// The kernel boot's window is a window, and malformed ones are refused, named. (A firmware boot's rule:
        /// `chipset::tests`.)
        #[test]
        fn windows_are_checked() {
            assert_eq!(at3().len(), 960 * MIB);
            assert_eq!(at2().len(), 1984 * MIB);
            assert_eq!(Window::new(0xe000_0000, 0xf000_0000), Ok(Window::KERNEL));
            for (start, end) in [(0xe010_0000, 0xf000_0000), (0xe000_0000, 0xf000_0800), (0xe000_0000, 0xe020_0000), (0xf000_0000, 0xe000_0000)] {
                let e = Window::new(start, end).unwrap_err();
                assert!(e.contains(&format!("{start:X}H-{end:X}H")), "{e}");
            }
        }

        #[test]
        fn holds_only_whole_ranges() {
            let w = at3();
            assert!(w.holds(0xc000_0000, 0x1000) && w.holds(0xfbff_f000, 0x1000) && w.holds(0xc000_0000, 960 * MIB));
            assert!(!w.holds(0xbfff_f000, 0x1000) && !w.holds(0xfbff_f000, 0x2000) && !w.holds(0xfc00_0000, 16));
            assert!(!w.holds(u64::MAX - 7, 16), "no overflow");
        }

        #[test]
        fn bus_registers_and_decodes_its_own_window() {
            for w in [Window::KERNEL, at3(), at2()] {
                // the registry: the whole window, nothing either side
                let mut b = Bus::with_window(w);
                b.add(1, 0, Stub::new(1, 0)).unwrap();
                assert_eq!(b.window(), w);
                let mut d = Devices::new(GIB);
                b.install(&mut d).unwrap();
                let (start, end) = (u64::from(w.start()), u64::from(w.end()));
                assert!(d.find(start).is_some() && d.find(end - 0x1000).is_some(), "{w:x?}");
                assert!(d.find(start - 0x1000).is_none() && d.find(end).is_none(), "{w:x?}");
                // decoding: a BAR at the window's first and last 32 KiB, and none straddling its end or below it
                let a = Stub::new(1, start);
                let fs: [(u8, u8, Arc<dyn Function>); 1] = [(1, 0, a.clone())];
                let win = win_in(w, &fs);
                assert_eq!(read(&win, start + 8, 4), 1 << 32 | 8, "{w:x?}");
                a.base[0].store(end - 0x8000, SeqCst);
                assert_eq!(read(&win, end - 0x8, 4), 1 << 32 | 0x7ff8, "{w:x?}");
                a.base[0].store(end - 0x4000, SeqCst);
                assert_eq!(read(&win, end - 0x4000, 4), ONES, "straddles the end: {w:x?}");
                // the registry's offsets are from the window's start
                assert_eq!(d.find(start + 0x10).unwrap().1, 0x10);
            }
            // where a BAR decodes depends on the window: 80000000H only in the 2 GiB shape, C0000000H in both firmware
            // shapes, E0000000H (the kernel window's start) in all three
            for (base, decodes_in) in [(0x8000_0000u64, [false, false, true]), (0xc000_0000, [false, true, true]), (0xe000_0000, [true, true, true])] {
                for (w, want) in [Window::KERNEL, at3(), at2()].into_iter().zip(decodes_in) {
                    let a = Stub::new(1, base);
                    let fs: [(u8, u8, Arc<dyn Function>); 1] = [(1, 0, a)];
                    let win = win_in(w, &fs);
                    let got = win.decode(base, 4).is_some();
                    assert_eq!(got, want, "BAR at {base:#x} in {w:x?}");
                }
            }
        }

        /// A memory BAR decoding outside both windows is reported once per base, naming it and the windows; inside
        /// either window, I/O BARs and BARs not decoding are not; one that comes back after leaving is reported again.
        #[test]
        fn a_bar_outside_both_windows_is_reported_once() {
            let windows = platform::Windows::kernel(0);
            let mut o = Outside { windows, reported: Default::default() };
            let bars = |list: &[(usize, BarKind, u64, u64)]| {
                let mut b = [None; BARS];
                for &(i, kind, base, len) in list {
                    b[i] = Some(Bar { kind, base, len });
                }
                b
            };
            let inside = bars(&[(0, BarKind::Mem64, 32 * GIB, 128 * MIB), (2, BarKind::Mem32, 0xe020_0000, 4096)]);
            assert!(o.note((2, 0), &inside).is_empty());
            assert!(o.note((2, 0), &bars(&[(1, BarKind::Io, 0x1_0000_0000, 256)])).is_empty(), "I/O");
            let out = bars(&[(0, BarKind::Mem64, 0x10_0000_0000, 128 * MIB)]);
            assert_eq!(
                o.note((2, 0), &out),
                ["natemu: PCI 02.0 BAR0 at 0x1000000000: outside the windows natemu forwards (E0000000H-EFFFFFFFH, \
                  800000000H-FFFFFFFFFH); it does not decode"]
            );
            assert!(o.note((2, 0), &out).is_empty(), "once");
            assert!(o.note((3, 0), &out).len() == 1, "per function");
            // straddling the 64-bit window's end, below it, and a 32-bit BAR below the 32-bit window
            let edge = bars(&[(0, BarKind::Mem64, 64 * GIB - 64 * MIB, 128 * MIB), (2, BarKind::Mem32, 0xd000_0000, 4096)]);
            assert_eq!(o.note((2, 0), &edge).len(), 2);
            assert!(o.note((2, 0), &inside).is_empty());
            assert_eq!(o.note((2, 0), &out).len(), 1, "again after decoding inside");
            assert!(o.note((2, 0), &[None; BARS]).is_empty());
            assert_eq!(o.note((2, 0), &out).len(), 1, "again after decoding off");
            // a size probe with decoding on: the low half's (upper half 32 GiB's), the upper half's, a 32-bit BAR's
            let probes = bars(&[
                (0, BarKind::Mem64, 8 << 32 | 0xf800_0000, 128 * MIB),
                (2, BarKind::Mem64, 0xffff_ffff << 32 | 0x1000_0000, 2 * MIB),
                (4, BarKind::Mem32, 0xffff_f000, 4096),
            ]);
            assert!(o.note((4, 0), &probes).is_empty(), "size probes are not placements");
        }

        /// The bus registers both windows and decodes a BAR in either; the 64-bit window's range follows RAM.
        #[test]
        fn bus_registers_and_decodes_the_64_bit_window() {
            for (ram_end, start) in [(3 * GIB, 32 * GIB), (35 * GIB, 64 * GIB)] {
                let windows = platform::Windows::kernel(ram_end);
                assert_eq!(windows.high.start(), start);
                let s = Stub::with(3, &[(0, BarKind::Mem64, 0x2_0000, 0)]);
                let mut b = Bus::with_windows(windows);
                b.add(3, 0, s.clone()).unwrap();
                assert_eq!(b.windows(), windows);
                let mut d = Devices::new(GIB);
                b.install(&mut d).unwrap();
                assert!(d.find(start).is_some() && d.find(start + 32 * GIB - 4096).is_some());
                assert!(d.find(start - 4096).is_none() && d.find(start + 32 * GIB).is_none());
                // the 64-bit BAR placed at the window's start; the range routes to it, offsets from the window's start
                assert_eq!(s.bars()[0].map(|b| b.base), Some(start));
                let (dev, off) = d.find(start + 0x1000).unwrap();
                assert_eq!(off, 0x1000);
                let w = dev.lock().unwrap().direct().unwrap();
                assert!(matches!(w.access(0, off, 4, None), Access::Completed(v) if v == 3 << 32 | 0x1000));
                // past the BAR: nothing decodes, all-ones
                let (dev, off) = d.find(start + 0x2_0000).unwrap();
                let w = dev.lock().unwrap().direct().unwrap();
                assert!(matches!(w.access(0, off, 4, None), Access::Completed(0xffff_ffff)));
            }
        }

        #[test]
        fn a_window_over_ram_is_refused_naming_it() {
            let mut b = Bus::with_window(at2());
            b.add(1, 0, Stub::new(1, 0)).unwrap();
            let e = b.install(&mut Devices::new(2 * GIB + 2 * MIB)).err().unwrap();
            assert!(e.starts_with("PCI memory window 80000000H-FBFFFFFFH: "), "{e}");
        }

        #[test]
        fn install_places_from_the_windows_start() {
            for w in [at3(), at2()] {
                let v = Live::new(1, &[(0, BarKind::Mem32, 0x8000, Window::KERNEL.bar(1).into())]);
                let a = Live::new(2, &[(0, BarKind::Mem32, 0x1000, 0), (2, BarKind::Mem64, 0x1_0000, 0)]);
                let mut b = Bus::with_window(w);
                b.add(1, 0, v.clone()).unwrap();
                b.add(3, 0, a.clone()).unwrap();
                b.install(&mut Devices::new(GIB)).unwrap();
                // BAR0s at the window's own stride (a virtio function's kernel-window address reprogrammed), the 64-bit
                // BAR at the 64-bit window's start
                assert_eq!(v.reg(4), w.bar(1));
                assert_eq!(a.reg(4), w.bar(3));
                assert_eq!((a.reg(6), a.reg(7)), (4, 8));
            }
        }
    }

    /// Mapped BARs (docs/restructure/mapped-device-memory-plan.md): the bus publishes into the region table on each
    /// effective decode change, and only then.
    mod mapped {
        use super::*;
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        use crate::pci::mapped_testdev::{MappedTestDev, REGION};
        use natemu_abi::execution::MAPPED_VA;

        struct TestTable(Box<MappedRegions>);
        impl std::ops::Deref for TestTable {
            type Target = MappedRegions;
            fn deref(&self) -> &MappedRegions {
                &self.0
            }
        }
        /// Two mapped test functions at slots 5 and 3 (added in that order), installed with a table of their own whose
        /// entries are published disabled, as `Backing::machine` does; the table, the bus's report and the devices.
        fn installed() -> (Arc<TestTable>, Mapped, Devices) {
            installed_in(platform::Window::KERNEL)
        }
        /// [`installed`] on a bus forwarding `window`.
        fn installed_in(window: platform::Window) -> (Arc<TestTable>, Mapped, Devices) {
            // SAFETY: a table of plain atomics, all zero (no region, seq 0).
            let table = Arc::new(TestTable(Box::new(unsafe { std::mem::zeroed() })));
            let mut b = Bus::with_window(window);
            for slot in [5, 3] {
                b.add(slot, 0, MappedTestDev::new().unwrap()).unwrap();
            }
            b.publish_to(table.clone());
            let mut d = Devices::new(1 << 30);
            let mapped = b.install(&mut d).unwrap();
            for i in 0..2 {
                table.publish(i, MappedRegion { base: 0, len: REGION, alias: MAPPED_VA + i as u64 * REGION, enabled: 0 });
            }
            (table, mapped, d)
        }
        fn cfg_write(d: &Devices, slot: u32, reg: u32, offset: u64, size: u64, value: u64) {
            d.port(0, 0xcf8, 4, Some(address(slot, 0, reg))).unwrap();
            d.port(0, 0xcfc + offset as u16, size, Some(value)).unwrap();
        }
        fn cfg_read(d: &Devices, slot: u32, reg: u32) -> u32 {
            d.port(0, 0xcf8, 4, Some(address(slot, 0, reg))).unwrap();
            d.port(0, 0xcfc, 4, None).unwrap() as u32
        }
        fn entry(t: &TestTable, i: usize) -> (u64, u64, u64, u32) {
            let r = t.read().1[i];
            (r.base, r.len, r.alias, r.enabled)
        }
        /// BAR0's placed base on slot `slot`.
        fn bar0(d: &Devices, slot: u32) -> u64 {
            u64::from(cfg_read(d, slot, 4) & !0xf) | u64::from(cfg_read(d, slot, 5)) << 32
        }

        #[test]
        fn mapped_bar_publishes_on_base_write() {
            let (t, m, d) = installed();
            // regions in (slot, function, BAR) order: slot 3's first
            assert_eq!(m.regions.len(), 2);
            let (b3, b5) = (bar0(&d, 3), bar0(&d, 5));
            assert!(b3 % REGION == 0 && b5 % REGION == 0 && b3 != b5, "{b3:#x} {b5:#x}");
            let seq = t.read().0;
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1), "slot 3 is entry 0");
            assert_eq!(entry(&t, 1), (0, REGION, MAPPED_VA + REGION, 0), "slot 5 still off");
            assert_eq!(m.publishes.load(SeqCst), 1);
            // placed in the 64-bit window, at its start: slot 3's first (equal lengths go lowest slot first)
            assert_eq!((b3, b5), (32 * GIB, 32 * GIB + REGION));
            // a new base, decoding on: published at once; the low dword first (the upper one still 8: 8E8000000H,
            // inside the 64-bit window), then the upper one (E8000000H, in the 32-bit window)
            let new = 0xe800_0000u64;
            cfg_write(&d, 3, 4, 0, 4, new | 0xc);
            assert_eq!(entry(&t, 0), (32 * GIB + new, REGION, MAPPED_VA, 1));
            assert_eq!((m.publishes.load(SeqCst), t.read().0), (2, seq + 4));
            cfg_write(&d, 3, 5, 0, 4, 0);
            assert_eq!(entry(&t, 0), (new, REGION, MAPPED_VA, 1));
            assert_eq!((m.publishes.load(SeqCst), t.read().0), (3, seq + 6));
            // a base write of 2 bytes moves it too (bits 31:16)
            cfg_write(&d, 3, 4, 2, 2, 0xea00);
            assert_eq!(entry(&t, 0).0, 0xea00_0000);
            // the other function's BAR0 publishes its own entry
            cfg_write(&d, 5, 1, 0, 2, 0b10);
            assert_eq!(entry(&t, 1), (b5, REGION, MAPPED_VA + REGION, 1));
            assert_eq!(m.publishes.load(SeqCst), 5);
            // the window no longer routes the mapped range: an access that reaches the bus reads all-ones
            let (dev, off) = d.find(0xea00_0000).unwrap();
            let w = dev.lock().unwrap().direct().unwrap();
            assert!(matches!(w.access(0, off, 4, None), Access::Completed(0xffff_ffff)));
        }

        /// OVMF plan P5: a mapped BAR publishes wherever it decodes in the bus's window, a firmware boot's included
        /// (OVMF's at 3 and at 2 GiB of low RAM, from C0000000H and 80000000H), with the alias it had: the resident
        /// reaches the region through its alias whatever the guest-physical base. At the window's end it is disabled, as
        /// in the kernel window.
        #[test]
        fn mapped_bar_publishes_anywhere_in_the_boots_window() {
            let gib = 1u64 << 30;
            for low_end in [3 * gib, 2 * gib] {
                let w = chipset::window(low_end).unwrap();
                let (start, end) = (u64::from(w.start()), u64::from(w.end()));
                let (t, m, d) = installed_in(w);
                let b3 = bar0(&d, 3);
                assert_eq!(b3, 32 * GIB, "placed at the 64-bit window's start");
                cfg_write(&d, 3, 1, 0, 2, 0b10);
                assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1));
                // the upper half 0: at address 0, outside both windows, so disabled
                cfg_write(&d, 3, 5, 0, 4, 0);
                assert_eq!(entry(&t, 0).3, 0);
                // the window's first and last 2 MiB, and the kernel window's start (inside both shapes)
                for base in [start, end - REGION, 0xe000_0000] {
                    cfg_write(&d, 3, 4, 0, 4, base | 0xc);
                    assert_eq!(entry(&t, 0), (base, REGION, MAPPED_VA, 1), "{w:x?} at {base:#x}");
                }
                // at the window's end: disabled (a naturally aligned 2 MiB BAR cannot straddle its 2 MiB-aligned end)
                cfg_write(&d, 3, 4, 0, 4, end | 0xc);
                assert_eq!(entry(&t, 0).3, 0, "{w:x?} at its end");
                assert_eq!(m.publishes.load(SeqCst), 6);
            }
            // the kernel window does not decode where a firmware window starts
            let (t, _, d) = installed();
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            cfg_write(&d, 3, 5, 0, 4, 0);
            for base in [0x8000_0000u64, 0xc000_0000] {
                cfg_write(&d, 3, 4, 0, 4, base | 0xc);
                assert_eq!(entry(&t, 0).3, 0, "kernel window at {base:#x}");
            }
        }

        /// The 64-bit window above RAM: a mapped BAR publishes anywhere in it (its first and last 2 MiB, the last past the
        /// 35 GiB the resident's per-page arrays span) and is disabled past its end and below its start (outside the
        /// 32-bit window too); with 32 GiB of RAM or more the window is 64-96 GiB.
        #[test]
        fn mapped_bar_publishes_anywhere_in_the_64_bit_window() {
            for ram_end in [4 * GIB, 35 * GIB] {
                let high = platform::Window64::above_ram(ram_end);
                let windows = platform::Windows { low: platform::Window::KERNEL, high };
                // SAFETY: a table of plain atomics, all zero (no region, seq 0).
                let table = Arc::new(TestTable(Box::new(unsafe { std::mem::zeroed() })));
                let mut b = Bus::with_windows(windows);
                b.add(3, 0, MappedTestDev::new().unwrap()).unwrap();
                b.publish_to(table.clone());
                let mut d = Devices::new(GIB);
                let m = b.install(&mut d).unwrap();
                assert_eq!(bar0(&d, 3), high.start());
                cfg_write(&d, 3, 1, 0, 2, 0b10);
                assert_eq!(entry(&table, 0), (high.start(), REGION, MAPPED_VA, 1));
                let set = |base: u64| {
                    cfg_write(&d, 3, 4, 0, 4, base & 0xffff_ffff | 0xc);
                    cfg_write(&d, 3, 5, 0, 4, base >> 32);
                };
                set(high.end() - REGION);
                assert_eq!(entry(&table, 0), (high.end() - REGION, REGION, MAPPED_VA, 1));
                for outside in [high.end(), high.start() - REGION] {
                    set(outside);
                    assert_eq!(entry(&table, 0).3, 0, "{outside:#x}");
                }
                set(high.start() + 64 * MIB);
                assert_eq!(entry(&table, 0), (high.start() + 64 * MIB, REGION, MAPPED_VA, 1));
                assert!(m.publishes.load(SeqCst) >= 4);
                // the window registered: its first and last pages, nothing either side
                assert!(d.find(high.start()).is_some() && d.find(high.end() - 4096).is_some());
                assert!(d.find(high.start() - 4096).is_none() && d.find(high.end()).is_none());
            }
        }

        #[test]
        fn memory_enable_off_disables_region() {
            let (t, m, d) = installed();
            let b3 = bar0(&d, 3);
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1));
            cfg_write(&d, 3, 1, 0, 2, 0);
            assert_eq!(entry(&t, 0), (0, REGION, MAPPED_VA, 0));
            // a byte write of the Command register turns it on again
            cfg_write(&d, 3, 1, 0, 1, 0b10);
            assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1));
            assert_eq!(m.publishes.load(SeqCst), 3);
        }

        #[test]
        fn size_probe_disables_then_restore_enables() {
            let (t, m, d) = installed();
            let b3 = bar0(&d, 3);
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            // the probe, decoding on (Linux and OVMF turn decoding off first; a guest need not): with the upper half 8,
            // the low half's size mask gives 8FFE00000H, inside the 64-bit window, so the BAR decodes there, as
            // hardware's would; the upper half's probe puts it outside both windows, and the region is off until the
            // BAR is written back
            cfg_write(&d, 3, 4, 0, 4, 0xffff_ffff);
            assert_eq!(cfg_read(&d, 3, 4), 0xffe0_000c, "2 MiB, 64-bit prefetchable");
            assert_eq!(entry(&t, 0), (b3 + 0xffe0_0000, REGION, MAPPED_VA, 1));
            cfg_write(&d, 3, 5, 0, 4, 0xffff_ffff);
            assert_eq!(entry(&t, 0).3, 0, "the whole probe: outside");
            assert_eq!(m.publishes.load(SeqCst), 3);
            cfg_write(&d, 3, 5, 0, 4, b3 >> 32);
            cfg_write(&d, 3, 4, 0, 4, b3 & 0xffff_ffff);
            assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1));
            assert_eq!(m.publishes.load(SeqCst), 5);
        }

        #[test]
        fn no_publish_without_decode_change() {
            let (t, m, d) = installed();
            let (seq, b3) = (t.read().0, bar0(&d, 3));
            // decoding off: base writes, probes and other registers publish nothing
            cfg_write(&d, 3, 4, 0, 4, 0xe800_0000);
            cfg_write(&d, 3, 4, 0, 4, 0xffff_ffff);
            cfg_write(&d, 3, 4, 0, 4, b3 & 0xffff_ffff);
            cfg_write(&d, 3, 15, 0, 1, 9);
            cfg_write(&d, 3, 1, 0, 2, 0b01);
            assert_eq!((m.publishes.load(SeqCst), t.read().0), (0, seq));
            cfg_write(&d, 3, 1, 0, 2, 0b11);
            assert_eq!((m.publishes.load(SeqCst), t.read().0), (1, seq + 2));
            // decoding on: the same Command again, the same base again, the upper half again, BAR2 moved, the latency
            // timer, and the other function's registers with its decoding off
            cfg_write(&d, 3, 1, 0, 2, 0b11);
            cfg_write(&d, 3, 1, 0, 1, 0b11);
            cfg_write(&d, 3, 4, 0, 4, b3 & 0xffff_ffff | 0xc);
            cfg_write(&d, 3, 5, 0, 4, b3 >> 32);
            cfg_write(&d, 3, 6, 0, 4, 0xe900_0000);
            cfg_write(&d, 3, 3, 1, 1, 0x40);
            cfg_write(&d, 5, 4, 0, 4, 0xe800_0000);
            assert_eq!((m.publishes.load(SeqCst), t.read().0), (1, seq + 2));
            assert_eq!(entry(&t, 0), (b3, REGION, MAPPED_VA, 1));
        }

        #[test]
        fn install_refuses_mapped_bars_without_a_table() {
            let mut b = Bus::new();
            b.add(3, 0, MappedTestDev::new().unwrap()).unwrap();
            let err = b.install(&mut Devices::new(1 << 30)).err().unwrap();
            assert!(err.contains("without a region table"), "{err}");
            // and a bus without mapped BARs needs none
            let mut b = Bus::new();
            b.add(3, 0, Stub::new(1, bar(3))).unwrap();
            assert!(b.install(&mut Devices::new(1 << 30)).unwrap().regions.is_empty());
        }

        #[test]
        fn pci_window_page_status_tracks_live_bar_decoding() {
            use natemu_abi::execution::mmio;
            let (t, _, d) = installed();
            let b3 = bar0(&d, 3);
            let d = d.freeze();
            // Decoding off: write drops as unclaimed master-abort (DONE), read stays CLAIMED (no stale all-ones shadow).
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::DONE);
            assert_eq!(crate::devices::page_status(Some(&d), b3 + 0x4000, 1), mmio::DONE);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 0), mmio::CLAIMED);
            // Enable MEM_EN: BAR0 pages are now claimed for writes (via published MappedRegions).
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::CLAIMED);
            assert_eq!(crate::devices::page_status(Some(&d), b3 + 0x4000, 1), mmio::CLAIMED);
            // Size probe on a 64-bit BAR in the 64-bit window: low-half probe relocates inside the window,
            // upper-half probe moves it outside both windows so writes drop, then restore re-enables b3.
            cfg_write(&d, 3, 4, 0, 4, 0xffff_ffff);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::DONE);
            assert_eq!(crate::devices::page_status(Some(&d), b3 + 0xffe0_0000, 1), mmio::CLAIMED);
            cfg_write(&d, 3, 5, 0, 4, 0xffff_ffff);
            assert_eq!(crate::devices::page_status(Some(&d), b3 + 0xffe0_0000, 1), mmio::DONE);
            cfg_write(&d, 3, 5, 0, 4, b3 >> 32);
            cfg_write(&d, 3, 4, 0, 4, b3 & 0xffff_ffff);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::CLAIMED);
            // Unclaimed gap inside the PCI window outside any enabled BAR drops writes.
            assert_eq!(crate::devices::page_status(Some(&d), b3 + REGION, 1), mmio::DONE);
            // Disable MEM_EN again (e.g. Windows pci.sys BAR rebalance): writes drop cleanly once more.
            cfg_write(&d, 3, 1, 0, 2, 0b00);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::DONE);
            assert_eq!(crate::devices::page_status(Some(&d), b3, 0), mmio::CLAIMED);
            // Gap-1 race check: if MappedRegions is still disabled (before `table.publish`), a mapped BAR
            // must NOT report CLAIMED even if `Function::bars()` already reflects the enable.
            cfg_write(&d, 3, 1, 0, 2, 0b10);
            t.publish(0, natemu_abi::execution::cache::MappedRegion {
                base: 0,
                len: REGION,
                alias: MAPPED_VA,
                enabled: 0,
            });
            assert_eq!(crate::devices::page_status(Some(&d), b3, 1), mmio::DONE);
            // Sub-4 KiB unmapped BAR (256 B) claims its whole 4 KiB page while MEM_EN is set, and drops when off.
            let mut sub_bus = Bus::new();
            sub_bus.add(3, 0, Live::new(1, &[(0, BarKind::Mem32, 256, 0)])).unwrap();
            let mut sub_dev = Devices::new(1 << 30);
            sub_bus.install(&mut sub_dev).unwrap();
            let sb = bar0(&sub_dev, 3);
            let sub_dev = sub_dev.freeze();
            assert_eq!(crate::devices::page_status(Some(&sub_dev), sb & !4095, 1), mmio::DONE);
            cfg_write(&sub_dev, 3, 1, 0, 2, 0b10);
            assert_eq!(crate::devices::page_status(Some(&sub_dev), sb & !4095, 1), mmio::CLAIMED);
            cfg_write(&sub_dev, 3, 1, 0, 2, 0b00);
            assert_eq!(crate::devices::page_status(Some(&sub_dev), sb & !4095, 1), mmio::DONE);
            // Undecoded PCI window writes never pollute outside-device unassigned_pages counts.
            assert!(d.report().unassigned_pages.is_empty());
        }
    }
}
