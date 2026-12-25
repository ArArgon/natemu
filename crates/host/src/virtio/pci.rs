//! The virtio-PCI transport (virtio 1.2 4.1): one PCI function per device, its configuration space (PCI 3.0 6.1) with
//! an MSI-X capability (PCI 3.0 6.8.2) and the four virtio vendor capabilities (virtio 1.2 4.1.4), and BAR0 holding
//! the common configuration, ISR, device configuration, notification area, MSI-X table and PBA. A composite function
//! ([`Virtio::pci_composite`], the virtio-gpu display) puts those structures in another BAR beside BARs its owner
//! serves; every capability then names that BAR.
//!
//! Common-configuration fields with an MMIO equivalent go to that MMIO register through [`Virtio::locked_access`], so
//! resets, deferral and ordering are the MMIO front end's; the rest are private registers (`reg::PCI`-tagged
//! offsets, [`Virtio::pci_register`]) on the same path.
//!
//! Interrupts. The ISR is `State::interrupt` (bit 0 used buffer, bit 1 configuration change), published in
//! [`Transport::isr`]'s atomic under the state lock. With MSI-X enabled a used-buffer interrupt sends the queue's
//! vector and a configuration change the configuration vector ([`Transport::trigger`]); with MSI-X disabled the
//! device's GSI is an INTx line asserted while the ISR is nonzero and the command register's Interrupt Disable is
//! clear (virtio 1.2 4.1.4.5; PCI 3.0 6.2.2, 6.8.3.3). Functions may share the line: it is a wired-OR in the chipset
//! (`Irqs::wired`, one bit per slot), so this function's level is its own part of the line.
//!
//! Lock order: virtio state or this configuration space (never one under the other), then MSI-X, then the chipset. The
//! line's level is decided and driven only under the MSI-X lock, from the ISR atomic, the Interrupt Disable atomic
//! (stored by a configuration write before it drives), the stale bits and MSI-X Enable (both kept under that lock): a
//! state-path change stores the ISR, then takes the MSI-X lock and drives; a configuration write stores Interrupt
//! Disable, changes MSI-X Enable (in the table, under the same lock), then takes the lock and drives. Whichever drives
//! last does so after the latest store of each input, so the line ends at the level of the latest state. Each new
//! interrupt ([`Transport::trigger`]) decides under that one lock between an MSI-X message and INTx, so an MSI-X
//! disable cannot fall between the decision and the delivery. MSI-X delivery takes only the MSI-X lock (then the
//! chipset's): bus mastering reaches it as an atomic gate the configuration write stores.
//!
//! Notes. Under MSI-X a driver never reads the ISR, so its bit 0 stays set. Disabling MSI-X without a device reset
//! leaves those bits stale: they do not assert INTx (nor the status register's Interrupt Status) until the device's
//! next interrupt, as in QEMU, which asserts at the next notification. The specification's literal reading (the line is
//! the ISR's OR) would assert at once; on a shared line that stale bit, which no driver reads, would hold the line for
//! every function on it and Linux would disable the line ("nobody cared"; the I/O coverage case `sharedintx`, launch
//! `stale`). An ISR read or reset clears stale bits as it clears the ISR. MSI-X messages still held pending (masked
//! vector, Function Mask or Bus Master clear) at the disable become stale bits too and never reach INTx, as in QEMU;
//! Linux resets the device after disabling MSI-X. `profile::raised` counts are skewed under PCI. Reads of the MSI-X
//! table or PBA region past their entries return all-ones (`MsixConfig`'s behaviour), an exception to the rule that an
//! unimplemented BAR0 offset reads zero.
use super::{Access, MAX_QUEUES, Profile, State, Virtio, feature_word, reg};
use crate::{
    irq::Irqs,
    pci::{
        self as bus,
        configuration::{
            PciBarConfiguration, PciBarPrefetchable, PciBarRegionType, PciCapability,
            PciCapabilityId, PciClassCode, PciConfiguration, PciHeaderType, PciSubclass,
        },
        msix::{Deliver, MsixCap, MsixConfig},
    },
};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{
        AtomicBool, AtomicU32,
        Ordering::{Relaxed, SeqCst},
    },
};

/// Red Hat's virtio vendor ID (virtio 1.2 4.1.2).
const VENDOR: u16 = 0x1af4;
/// Modern device IDs are 0x1040 + the virtio device ID (virtio 1.2 4.1.2.1).
const DEVICE_BASE: u16 = 0x1040;
/// Revision 1: a modern (non-transitional) device (virtio 1.2 4.1.2.1).
const REVISION: u8 = 1;
/// A firmware boot's Subsystem Device IDs start here ([`Virtio::pci_firmware`]; virtio 1.2 4.1.2.1: 40H or higher).
const SUBSYSTEM_BASE: u16 = 0x40;
/// BAR0's size and layout, each structure at natemu's choice of a 4 KiB-aligned offset (virtio 1.2 4.1.4; PCI 3.0
/// 6.8.2 for the table and PBA).
const BAR_LEN: u64 = 0x8000;
const COMMON: u64 = 0x0000;
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const TABLE: u64 = 0x4000;
const PBA: u64 = 0x5000;
/// Each structure's `length` in its capability.
const STRUCTURE: u64 = 0x1000;
/// Queue q's notification address is NOTIFY + q * this (`notify_off_multiplier`, `queue_notify_off` = q; virtio 1.2
/// 4.1.4.4).
const MULTIPLIER: u64 = 4;
/// virtio_pci_cap `cfg_type`s (virtio 1.2 4.1.4).
const COMMON_CFG: u8 = 1;
const NOTIFY_CFG: u8 = 2;
const ISR_CFG: u8 = 3;
const DEVICE_CFG: u8 = 4;
const SHARED_MEMORY_CFG: u8 = 8;
/// VIRTIO_MSI_NO_VECTOR (virtio 1.2 4.1.5.1.2).
pub(super) const NO_VECTOR: u16 = 0xffff;
/// Command register bits (PCI 3.0 6.2.2): Memory Space (the tests' driver sets it; `Bars::publish` reads it), Bus
/// Master, Interrupt Disable.
#[cfg(test)]
const MEMORY: u16 = 1 << 1;
const BUS_MASTER: u16 = 1 << 2;
const INTX_DISABLE: u16 = 1 << 10;
/// Status register bit 3, Interrupt Status (PCI 3.0 6.2.3), in configuration register 1.
const INTERRUPT_STATUS: u32 = 1 << 19;
/// Interrupt Pin 1 = INTA# (PCI 3.0 6.2.4), in bits 15:8 of configuration register 15.
const INTA: u32 = 1 << 8;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The MSI-X vector of each queue and, last, of configuration changes; a device reset returns them to
/// [`NO_VECTOR`] (virtio 1.2 4.1.5.1.2).
#[derive(Clone, Copy)]
pub(super) struct Vectors(pub(super) [u16; MAX_QUEUES + 1]);
impl Default for Vectors {
    fn default() -> Self {
        Self([NO_VECTOR; MAX_QUEUES + 1])
    }
}
const CONFIG_VECTOR: usize = MAX_QUEUES;

/// A class subcode (`PciSubclass` needs a type; the values are QEMU's, as the spec's device table says).
struct Subclass(u8);
impl PciSubclass for Subclass {
    fn get_register_value(&self) -> u8 {
        self.0
    }
}

/// A virtio vendor capability, `struct virtio_pci_cap` (virtio 1.2 4.1.4), with `notify_off_multiplier` appended for
/// the notification capability (4.1.4.4); the two header bytes (ID, next) are `add_capability`'s.
struct VendorCap(Vec<u8>);
impl VendorCap {
    fn new(cfg_type: u8, bar: u8, offset: u64, extra: &[u8]) -> Self {
        // cap_len counts the whole capability, its two header bytes included.
        let mut b = vec![(16 + extra.len()) as u8, cfg_type, bar, 0, 0, 0];
        b.extend((offset as u32).to_le_bytes());
        b.extend((STRUCTURE as u32).to_le_bytes());
        b.extend(extra);
        Self(b)
    }
    /// Shared memory region `id` (virtio 1.2 4.1.4.7): all `len` bytes of BAR `bar`, in a `struct virtio_pci_cap64`, whose
    /// high halves of the offset and the length follow the 32-bit capability.
    fn shared_memory(bar: u8, id: u8, len: u64) -> Self {
        let mut b = vec![24, SHARED_MEMORY_CFG, bar, id, 0, 0];
        for word in [0, len as u32, 0, (len >> 32) as u32] {
            b.extend(word.to_le_bytes());
        }
        Self(b)
    }
}
impl PciCapability for VendorCap {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn id(&self) -> PciCapabilityId {
        PciCapabilityId::VendorSpecific
    }
}

/// The PCI side of a device, set once by [`Virtio::pci`].
pub(super) struct Transport {
    config: Mutex<PciConfiguration>,
    msix: Arc<Mutex<MsixConfig>>,
    /// The ISR (`State::interrupt`), stored under the state lock: read by configuration accesses, which never take it.
    isr: AtomicU32,
    /// The BARs as they decode, published under the configuration lock: the virtio structures' and, for a composite
    /// function, its owner's.
    bars: bus::Bars,
    /// The launch-time BAR requests ([`bus::Function::bar_requests`]).
    requests: Vec<(u8, bus::BarKind, u64)>,
    /// The command register's Bus Master bit, stored under the configuration lock; MSI-X's gate (`set_gate`): a
    /// message is sent or released only while it is set, else held pending, without the configuration lock on the
    /// delivery path. The device itself keeps processing requests (QEMU blocks DMA instead).
    bus_master: Arc<AtomicBool>,
    irqs: Irqs,
    gsi: usize,
    /// This function's bit on its shared INTx line (1 << slot): PCI functions may share a line (`Irqs::wired`).
    wire: u32,
    /// The command register's Interrupt Disable, stored under the configuration lock before that write drives.
    intx_off: AtomicBool,
    /// ISR bits left when MSI-X was disabled; they assert nothing until the next interrupt. Under the MSI-X lock.
    stale: AtomicU32,
    /// MSI-X Enable as last followed ([`Self::follow`]). Under the MSI-X lock.
    msix_on: AtomicBool,
}
impl Transport {
    /// Under the state lock: the ISR is now `isr` (a new interrupt, an ISR read or a reset); drive the INTx line if it
    /// changed. Bits read or reset away are no longer stale.
    pub(super) fn isr(&self, isr: u32) {
        // Unchanged, the line is already at its level: the last drive followed the last change of every input.
        if self.isr.swap(isr, SeqCst) != isr {
            let msix = lock(&self.msix);
            self.stale.fetch_and(isr, Relaxed);
            self.drive(&msix);
        }
    }
    /// Under the MSI-X lock: a 1 -> 0 change of MSI-X Enable since the last call makes the ISR's bits stale.
    fn follow(&self, msix: &MsixConfig) {
        let on = msix.enabled();
        if self.msix_on.swap(on, Relaxed) && !on {
            self.stale.store(self.isr.load(SeqCst), Relaxed);
        }
    }
    /// The bits INTx shows: the ISR less the stale ones (under the MSI-X lock).
    fn pending(&self) -> u32 {
        self.isr.load(SeqCst) & !self.stale.load(Relaxed)
    }
    /// Under the MSI-X lock: INTx asserted while MSI-X is disabled, Interrupt Disable is clear and the ISR has a bit
    /// that is not stale (virtio 1.2 4.1.4.5; PCI 3.0 6.2.2, 6.8.3.3). The chipset passes only changes on.
    fn drive(&self, msix: &MsixConfig) {
        let level = self.pending() != 0 && !self.intx_off.load(SeqCst) && !msix.enabled();
        self.irqs.wired(self.gsi, self.wire, level);
    }
    /// Under the state lock: interrupts for the queues in `queues` (bit n: queue n) and, with `config`, a
    /// configuration change. MSI-X sends each distinct vector once, or marks it pending while masked or without bus
    /// mastering (PCI 3.0 6.2.2: a function then issues no memory write, and an MSI is one; sent once Bus Master is
    /// set); nothing for [`NO_VECTOR`] or with MSI-X disabled (`MsixConfig::trigger`). Takes only the MSI-X lock.
    pub(super) fn trigger(&self, vectors: &Vectors, queues: u8, config: bool) {
        let mut msix = lock(&self.msix);
        if !msix.enabled() {
            // On INTx (the ISR was set before this call): a new interrupt, so nothing is stale any more (QEMU asserts at
            // the next notification). An MSI-X disable not yet followed is followed here, with nothing stale.
            if self.msix_on.swap(false, Relaxed) | (self.stale.swap(0, Relaxed) != 0) {
                self.drive(&msix);
            }
            return;
        }
        let mut sent = [NO_VECTOR; MAX_QUEUES + 1];
        let wanted = (0..MAX_QUEUES)
            .filter(|q| queues >> q & 1 != 0)
            .chain(config.then_some(CONFIG_VECTOR));
        for (i, v) in wanted.map(|i| vectors.0[i]).enumerate() {
            if !sent.contains(&v) {
                msix.trigger(v);
            }
            sent[i] = v;
        }
    }
    /// The one vCPU `queue`'s interrupt goes to, if its message names one now: MSI-X enabled, the vector assigned, and
    /// its address a physical destination or a flat logical one with a single member (SDM Vol.3 11.11.1). None
    /// otherwise (the caller then assumes nothing about who takes it).
    pub(super) fn destination(&self, vectors: &Vectors, queue: usize) -> Option<usize> {
        let msix = lock(&self.msix);
        let entry = msix.table_entries.get(usize::from(vectors.0[queue]))?;
        if !msix.enabled() || entry.msg_addr_hi != 0 || entry.msg_addr_lo >> 20 != 0xfee {
            return None;
        }
        let dest = entry.msg_addr_lo >> 12 & 0xff;
        match entry.msg_addr_lo & 4 != 0 {
            false => (dest != 0xff).then_some(dest as usize),
            true => (dest.count_ones() == 1).then(|| dest.trailing_zeros() as usize),
        }
    }
    /// Under the state lock, at a device reset: pending vectors belong to the closed incarnation (QEMU:
    /// `msix_unuse_all_vectors`); the table and MSI-X Enable are PCI state and stay.
    pub(super) fn clear_pending(&self) {
        lock(&self.msix).clear_pending();
    }
}

/// The function the bus sees.
pub(super) struct PciFunction(Arc<Virtio>);
impl PciFunction {
    fn transport(&self) -> &Transport {
        self.0.pci.get().expect("set by Virtio::pci")
    }
}

/// A private register: `offset` in BAR0, accessed `size` bytes wide.
fn private(offset: u64, size: u64) -> u64 {
    reg::PCI | size << 16 | offset
}

/// Where a common-configuration access at `offset`, `size` bytes wide, goes (virtio 1.2 4.1.4.3): the MMIO register
/// with the same effect, a private register ([`Virtio::pci_register`]), or None when no field is there at that width.
/// The 64-bit queue addresses take eight bytes or either four-byte half (4.1.3.1).
fn common(offset: u64, size: u64, value: Option<u64>) -> Option<u64> {
    use reg::*;
    let write = value.is_some();
    Some(match (offset, size) {
        (0x00, 4) if write => DEVICE_FEATURES_SEL,
        (0x04, 4) if !write => DEVICE_FEATURES,
        (0x08, 4) if write => DRIVER_FEATURES_SEL,
        (0x0c, 4) if write => DRIVER_FEATURES,
        // device_status, one byte; 0 is the device reset.
        (0x14, 1) => STATUS,
        (0x16, 2) if write => QUEUE_SEL,
        (0x18, 2) if write => QUEUE_NUM,
        // queue_enable reads as QueueReady; a write of 0, which a driver must not make, is the MMIO queue reset.
        (0x1c, 2) if !write || value == Some(0) => QUEUE_READY,
        (0x20, 4) if write => QUEUE_DESC_LOW,
        (0x24, 4) if write => QUEUE_DESC_HIGH,
        (0x28, 4) if write => QUEUE_DRIVER_LOW,
        (0x2c, 4) if write => QUEUE_DRIVER_HIGH,
        (0x30, 4) if write => QUEUE_DEVICE_LOW,
        (0x34, 4) if write => QUEUE_DEVICE_HIGH,
        (0x00 | 0x08 | 0x0c | 0x20 | 0x24 | 0x28 | 0x2c | 0x30 | 0x34, 4)
        | (0x10 | 0x12 | 0x16 | 0x18 | 0x1a | 0x1c | 0x1e, 2)
        | (0x15, 1)
        | (0x20 | 0x28 | 0x30, 8) => private(offset, size),
        _ => return None,
    })
}

impl Virtio {
    /// Make this device a virtio-PCI function for `slot` (for `pci::Bus::add`): BAR0 at the kernel window's stride address
    /// for `slot` (`pci::platform::Window::bar`; `pci::Bus::install` programs it from the bus's own window)
    /// with memory decoding and bus mastering off, its interrupts on MSI-X or, until the driver enables MSI-X, on its
    /// GSI as INTx. Once per device; the MMIO front end must not be registered for it.
    pub fn pci(self: &Arc<Self>, slot: u8) -> Arc<dyn bus::Function> {
        let irqs = self.irqs.clone();
        self.pci_with(
            slot,
            Arc::new(move |address, data| {
                irqs.msi(address, data);
            }),
        )
    }
    /// [`Self::pci`] for a firmware boot (UEFI plan P-B): the same function with the PCI Subsystem Device ID
    /// [`SUBSYSTEM_BASE`] + the virtio device ID instead of the bare device ID. virtio 1.2 4.1.2.1 says a
    /// non-transitional device SHOULD have a Subsystem Device ID of 40H or higher, and OVMF's Virtio10 driver binds
    /// only such functions (`Virtio10BindingSupported`); Linux does not read the field. Kernel boots keep the old value
    /// (a recorded deviation from that SHOULD), so what their guests see is unchanged.
    pub fn pci_firmware(self: &Arc<Self>, slot: u8) -> Arc<dyn bus::Function> {
        let irqs = self.irqs.clone();
        let id = self.profile.device_id() as u16;
        self.pci_as(
            slot,
            Arc::new(move |address, data| {
                irqs.msi(address, data);
            }),
            SUBSYSTEM_BASE + id,
        )
    }
    /// [`Self::pci`], sending MSI-X messages through `deliver`.
    pub(super) fn pci_with(self: &Arc<Self>, slot: u8, deliver: Deliver) -> Arc<PciFunction> {
        self.pci_as(slot, deliver, self.profile.device_id() as u16)
    }
    /// A composite function for `slot` (the virtio-gpu display, `crate::display`): the virtio structures and MSI-X in
    /// BAR `bar` instead of BAR0, beside `extra` BARs (index, kind, length, prefetchable) that the caller serves itself:
    /// the returned function answers configuration space and BAR `bar`; the caller routes the other BARs' accesses
    /// and mapped memory. `shared`: a shared memory region, its ID and the `extra` BAR it fills. `firmware` gives the
    /// Subsystem Device ID as [`Self::pci_firmware`] does.
    pub fn pci_composite(
        self: &Arc<Self>,
        slot: u8,
        firmware: bool,
        bar: u8,
        extra: &[(u8, bus::BarKind, u64, bool)],
        shared: Option<(u8, u8)>,
    ) -> Arc<dyn bus::Function> {
        let irqs = self.irqs.clone();
        let id = self.profile.device_id() as u16;
        let subsystem = if firmware { SUBSYSTEM_BASE + id } else { id };
        self.pci_shaped(slot, Arc::new(move |address, data| { irqs.msi(address, data); }), subsystem, bar, extra, shared)
    }
    /// [`Self::pci_with`] with the PCI Subsystem Device ID `subsystem`.
    fn pci_as(self: &Arc<Self>, slot: u8, deliver: Deliver, subsystem: u16) -> Arc<PciFunction> {
        self.pci_shaped(slot, deliver, subsystem, 0, &[], None)
    }
    /// [`Self::pci_as`] with the virtio structures in BAR `bar` and the `extra` BARs ([`Self::pci_composite`]).
    fn pci_shaped(
        self: &Arc<Self>,
        slot: u8,
        deliver: Deliver,
        subsystem: u16,
        virtio_bar: u8,
        extra: &[(u8, bus::BarKind, u64, bool)],
        shared: Option<(u8, u8)>,
    ) -> Arc<PciFunction> {
        let id = self.profile.device_id() as u16;
        // One vector per queue and one for configuration changes.
        let vectors = self.profile.queue_count() as u16 + 1;
        let bus_master = Arc::new(AtomicBool::new(false));
        let mut table = MsixConfig::new(vectors, deliver, 0).expect("MSI-X table");
        table.set_gate(bus_master.clone());
        let msix = Arc::new(Mutex::new(table));
        // QEMU's class codes (the spec's device table): mass storage / SCSI, network / Ethernet, and for entropy
        // class 0x00 subclass 0xff; a model names its own.
        let (class, subclass) = match &self.profile {
            Profile::Block(_) => (PciClassCode::MassStorage, 0),
            Profile::Network(_) => (PciClassCode::NetworkController, 0),
            Profile::Entropy => (PciClassCode::TooOld, 0xff),
            Profile::Model(hosted) => hosted.model.pci_class(),
        };
        let mut config = PciConfiguration::new(
            VENDOR,
            DEVICE_BASE + id,
            REVISION,
            class,
            &Subclass(subclass),
            None,
            PciHeaderType::Device,
            VENDOR,
            subsystem, // kernel boots: the virtio device ID; firmware boots: 40H + it (`pci_firmware`)
            Some(msix.clone()),
        );
        // A composite's own BARs first (in index order, as a firmware sizes them), then the virtio BAR.
        let mut requests = Vec::new();
        for &(index, kind, len, prefetch) in extra {
            let prefetch = if prefetch {
                PciBarPrefetchable::Prefetchable
            } else {
                PciBarPrefetchable::NotPrefetchable
            };
            let bar = PciBarConfiguration::new(index.into(), len, kind.into(), prefetch);
            config.add_pci_bar(&bar).expect("composite BAR");
            requests.push((index, kind, len));
        }
        // The virtio BAR (BAR0 alone): 32-bit, non-prefetchable memory (PCI 3.0 6.2.5.1), where a firmware would put it.
        let bar = PciBarConfiguration::new(
            virtio_bar.into(),
            BAR_LEN,
            PciBarRegionType::Memory32BitRegion,
            PciBarPrefetchable::NotPrefetchable,
        );
        let bar = if extra.is_empty() {
            bar.set_address(bus::platform::Window::KERNEL.bar(slot).into())
        } else {
            bar
        };
        config.add_pci_bar(&bar).expect("virtio BAR");
        requests.push((virtio_bar, bus::BarKind::Mem32, BAR_LEN));
        // Capabilities (PCI 3.0 6.7; add_capability sets the status register's Capabilities List bit): MSI-X with
        // table and PBA in the virtio BAR (PCI 3.0 6.8.2), then the virtio structures (virtio 1.2 4.1.4).
        let cap = MsixCap::new(virtio_bar, vectors, TABLE as u32, virtio_bar, PBA as u32);
        config.add_capability(&cap).expect("MSI-X capability");
        let multiplier = (MULTIPLIER as u32).to_le_bytes();
        for (cfg_type, offset, extra) in [
            (COMMON_CFG, COMMON, &[][..]),
            (NOTIFY_CFG, NOTIFY, &multiplier[..]),
            (ISR_CFG, ISR, &[][..]),
            (DEVICE_CFG, DEVICE, &[][..]),
        ] {
            let cap = VendorCap::new(cfg_type, virtio_bar, offset, extra);
            config.add_capability(&cap).expect("virtio capability");
        }
        if let Some((id, bar)) = shared {
            let len = extra.iter().find(|b| b.0 == bar).expect("the shared memory region's BAR").2;
            config.add_capability(&VendorCap::shared_memory(bar, id, len)).expect("shared memory capability");
        }
        // Interrupt Line: the GSI, as a firmware routes INTA# (PCI 3.0 6.2.4; the pin is added in `config_read`).
        config.write_config_register(15, 0, &[self.gsi as u8]);
        let transport = Transport {
            config: Mutex::new(config),
            msix,
            isr: AtomicU32::new(0),
            bars: bus::Bars::new(&requests),
            requests,
            bus_master,
            irqs: self.irqs.clone(),
            gsi: self.gsi,
            wire: 1 << slot,
            intx_off: AtomicBool::new(false),
            stale: AtomicU32::new(0),
            msix_on: AtomicBool::new(false),
        };
        assert!(
            self.pci.set(transport).is_ok(),
            "a device is one PCI function"
        );
        // From here the ISR drives INTx: start from the state's.
        self.irq(&self.lock());
        Arc::new(PciFunction(self.clone()))
    }
    /// An MSI-X table entry number, or NO_VECTOR for one the table lacks (virtio 1.2 4.1.5.1.2: the read-back is
    /// NO_VECTOR when the device cannot map it).
    fn vector(&self, value: u64) -> u16 {
        if value <= self.profile.queue_count() as u64 {
            value as u16
        } else {
            NO_VECTOR
        }
    }
    /// A private PCI register (`reg::PCI | size << 16 | offset`, offset in BAR0), under the state lock.
    pub(super) fn pci_register(&self, s: &mut State, register: u64, value: Option<u64>) -> Access {
        let (offset, size) = (register & 0xffff, register >> 16 & 0xff);
        let q = s.queue_sel as usize;
        let valid = q < self.profile.queue_count();
        let Some(value) = value else {
            let read = match offset {
                // ISR status: reading clears it and lowers INTx (virtio 1.2 4.1.4.5).
                ISR => {
                    let isr = std::mem::take(&mut s.interrupt);
                    self.irq(s);
                    isr.into()
                }
                // Read-write fields read back what was written (virtio 1.2 4.1.4.3); the MMIO registers they map
                // to are write-only, so these come from state.
                0x00 => s.device_sel.into(),
                0x08 => s.driver_sel.into(),
                0x0c => feature_word(s.features, s.driver_sel).into(),
                0x10 => s.vectors.0[CONFIG_VECTOR].into(),
                0x12 => self.profile.queue_count() as u64,
                0x16 => s.queue_sel.into(),
                // The queue's size; before one is written, the maximum (4.1.4.3.2: the driver reads it there).
                0x18 if valid => match s.queues[q].size {
                    0 => self.profile.size_max(q).into(),
                    size => size.into(),
                },
                0x1a if valid => s.vectors.0[q].into(),
                0x1a => NO_VECTOR.into(),
                0x1e if valid => q as u64,
                0x20..0x38 if valid => {
                    let queue = &s.queues[q];
                    let field = match offset & !7 {
                        0x20 => queue.desc,
                        0x28 => queue.avail,
                        _ => queue.used,
                    };
                    match size {
                        8 => field,
                        _ => field >> ((offset & 4) * 8) & 0xffff_ffff,
                    }
                }
                // Including config_generation: configuration never changes.
                _ => 0,
            };
            return Access::Completed(read);
        };
        // Power-off owns lifecycle ordering, as for MMIO writes.
        if s.quiescing {
            return Access::Completed(0);
        }
        match offset {
            0x10 => s.vectors.0[CONFIG_VECTOR] = self.vector(value),
            0x1a if valid => s.vectors.0[q] = self.vector(value),
            // queue_enable = 1 (0 went to the MMIO queue reset): with no size written, the maximum (4.1.4.3.2).
            0x1c if valid => {
                if s.queues[q].size == 0 && !s.queues[q].ready && !s.queue_active(q) {
                    s.queues[q].size = self.profile.size_max(q);
                }
                return self.write_queue_ready(s, q, value as u32);
            }
            // An eight-byte queue address write, as its two halves (4.1.3.1).
            0x20 | 0x28 | 0x30 if valid && size == 8 => {
                let low = match offset {
                    0x20 => reg::QUEUE_DESC_LOW,
                    0x28 => reg::QUEUE_DRIVER_LOW,
                    _ => reg::QUEUE_DEVICE_LOW,
                };
                self.write_queue_layout(s, q, low, value as u32);
                return self.write_queue_layout(s, q, low + 4, (value >> 32) as u32);
            }
            // Read-only fields.
            _ => {}
        }
        Access::Completed(0)
    }
}

impl bus::Function for PciFunction {
    fn config_read(&self, reg_idx: usize) -> u32 {
        let t = self.transport();
        let config = lock(&t.config);
        let value = config.read_reg(reg_idx);
        match reg_idx {
            // Interrupt Status mirrors the ISR while INTx is the function's interrupt (virtio 1.2 4.1.4.5; PCI 3.0
            // 6.2.3: whatever Interrupt Disable says).
            1 if {
                let msix = lock(&t.msix);
                t.pending() != 0 && !msix.enabled()
            } =>
            {
                value | INTERRUPT_STATUS
            }
            15 => value | INTA,
            _ => value,
        }
    }
    /// Republish BAR0 and drive INTx from the new command register and MSI-X Enable, under the configuration lock.
    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let t = self.transport();
        let mut config = lock(&t.config);
        // A moved BAR is read back from the configuration below, so the reprogramming list is not needed.
        let _ = config.write_config_register(reg_idx, offset, data);
        // From the live register, masked to the size; a size probe then decodes nothing (`Bars::publish`).
        t.bars.publish(&config);
        let master = config.command() & BUS_MASTER != 0;
        t.intx_off
            .store(config.command() & INTX_DISABLE != 0, SeqCst);
        let mut msix = lock(&t.msix);
        if !t.bus_master.swap(master, SeqCst) && master {
            // Vectors held pending while bus mastering was off go out now, if MSI-X lets them.
            msix.release_pending();
        }
        t.follow(&msix);
        t.drive(&msix);
    }
    fn bars(&self) -> [Option<bus::Bar>; bus::BARS] {
        self.transport().bars.get()
    }
    fn bar_requests(&self) -> Vec<(u8, bus::BarKind, u64)> {
        self.transport().requests.clone()
    }
    fn assign(&self, index: u8, base: u64) {
        let t = self.transport();
        t.bars.assign(&mut lock(&t.config), index, base);
    }
    /// One access to the virtio BAR (BAR0, or a composite's virtio BAR: its owner routes only that BAR here). An offset or width no structure defines reads zero and ignores a write (the stated leniency:
    /// it does not stop the vCPU).
    fn bar_access(&self, vcpu: usize, _bar: u8, offset: u64, size: u64, value: Option<u64>) -> Access {
        let d = &self.0;
        let done = Access::Completed(0);
        match offset {
            COMMON..ISR => match common(offset, size, value) {
                Some(register) => d.locked_access(vcpu, register, value),
                None => done,
            },
            ISR if size == 1 && value.is_none() => d.locked_access(vcpu, private(ISR, 1), None),
            // Device-specific configuration: a model may take writes ([`super::Model::config_write`]); block and
            // network ignore them (the spec's choice).
            DEVICE..NOTIFY if value.is_none() => {
                match d.config_access(reg::CONFIG + offset - DEVICE, size, None) {
                    Some(Access::Completed(v)) => Access::Completed(v),
                    _ => done,
                }
            }
            DEVICE..NOTIFY => {
                if let (Profile::Model(hosted), Some(v)) = (&d.profile, value) {
                    let at = offset - DEVICE;
                    if matches!(size, 1 | 2 | 4) && at + size <= hosted.model.config().len() as u64 {
                        hosted.model.config_write(at, &v.to_le_bytes()[..size as usize]);
                    }
                }
                done
            }
            // Queue q's notification, a write of any width (virtio 1.2 4.1.4.4): the lock-free kick while its gate is
            // open, else the locked QueueNotify.
            NOTIFY..TABLE if value.is_some() && (offset - NOTIFY) % MULTIPLIER == 0 => {
                let q = (offset - NOTIFY) / MULTIPLIER;
                if q >= d.profile.queue_count() as u64 || d.kick(q) {
                    done
                } else {
                    d.locked_access(vcpu, reg::QUEUE_NOTIFY, Some(q))
                }
            }
            // MSI-X table and PBA: dword or qword accesses (PCI 3.0 6.8.2); the PBA is read-only.
            TABLE..0x6000 if matches!(size, 4 | 8) => {
                let mut msix = lock(&self.transport().msix);
                let mut word = [0; 8];
                let bytes = &mut word[..size as usize];
                match (offset < PBA, value) {
                    (true, None) => msix.read_table(offset - TABLE, bytes),
                    (true, Some(v)) => {
                        msix.write_table(offset - TABLE, &v.to_le_bytes()[..bytes.len()])
                    }
                    (false, None) => msix.read_pba(offset - PBA, bytes),
                    (false, Some(_)) => {}
                }
                match value {
                    None => Access::Completed(u64::from_le_bytes(word)),
                    Some(_) => done,
                }
            }
            _ => done,
        }
    }
    fn bar_poll(&self, vcpu: usize, _bar: u8, token: u64) -> Access {
        self.0.poll(vcpu, token)
    }
    fn quiesce(&self) -> crate::Result<bool> {
        self.0.quiesce()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Identity, Used,
        block::owner_tests::{Rig, until},
        status,
        tests::{device, net},
    };
    use super::*;
    use crate::pci::Function;
    use std::time::{Duration, Instant};

    type Sent = Arc<Mutex<Vec<(u64, u32)>>>;
    /// A driver's view of one function: configuration space and BAR0 through the `Function` trait, and the MSI-X
    /// messages it sent.
    struct Driver {
        d: Arc<Virtio>,
        f: Arc<PciFunction>,
        sent: Sent,
    }
    fn attach(d: Arc<Virtio>) -> Driver {
        attach_at(d, 1)
    }
    fn attach_at(d: Arc<Virtio>, slot: u8) -> Driver {
        let sent = Sent::default();
        let log = sent.clone();
        let f = d.pci_with(slot, Arc::new(move |a, v| log.lock().unwrap().push((a, v))));
        Driver { d, f, sent }
    }
    /// BAR0's decoding base.
    fn bar0(f: &PciFunction) -> Option<u64> {
        f.bars()[0].map(|b| b.base)
    }
    /// Entry i's message: physical destination i, vector 0x40 + i.
    fn message(i: u64) -> (u64, u32) {
        (0xfee0_0000 | i << 12, 0x40 + i as u32)
    }
    impl Driver {
        fn cfg(&self, offset: usize) -> u32 {
            self.f.config_read(offset / 4) >> (offset % 4 * 8)
        }
        fn cfg_write(&self, offset: usize, bytes: &[u8]) {
            self.f.config_write(offset / 4, (offset % 4) as u64, bytes);
        }
        fn command(&self, bits: u16) {
            self.cfg_write(4, &bits.to_le_bytes());
        }
        fn read(&self, offset: u64, size: u64) -> u64 {
            match self.f.bar_access(0, 0, offset, size, None) {
                Access::Completed(v) => v,
                other => panic!("read {offset:#x}/{size}: {other:?}"),
            }
        }
        fn write(&self, offset: u64, size: u64, value: u64) {
            assert_eq!(
                self.f.bar_access(0, 0, offset, size, Some(value)),
                Access::Completed(0),
                "write {offset:#x}/{size}"
            );
        }
        fn sent(&self) -> Vec<(u64, u32)> {
            self.sent.lock().unwrap().clone()
        }
        /// The capability list as Linux walks it: (offset, ID).
        fn caps(&self) -> Vec<(usize, u8)> {
            assert_ne!(self.cfg(6) as u16 & 0x10, 0, "Capabilities List bit");
            let mut at = self.cfg(0x34) as u8 as usize;
            let mut caps = vec![];
            while at != 0 {
                caps.push((at, self.cfg(at) as u8));
                at = self.cfg(at + 1) as u8 as usize;
            }
            caps
        }
        fn msix_cap(&self) -> usize {
            self.caps().iter().find(|c| c.1 == 0x11).unwrap().0
        }
        /// Message Control's Enable (bit 15) and Function Mask (bit 14), as a byte write to its high byte.
        fn msix(&self, enable: bool, mask: bool) {
            let high = u8::from(enable) << 7 | u8::from(mask) << 6;
            self.cfg_write(self.msix_cap() + 3, &[high]);
        }
        fn entry(&self, i: u64, masked: bool) {
            let (address, data) = message(i);
            self.write(TABLE + 16 * i, 8, address);
            self.write(
                TABLE + 16 * i + 8,
                8,
                u64::from(masked) << 32 | u64::from(data),
            );
        }
        fn level(&self) -> bool {
            self.d.irqs.level(self.d.gsi)
        }
        fn queues(&self) -> u64 {
            self.d.profile.queue_count() as u64
        }
    }
    /// Linux's `vp_modern_probe` and the feature negotiation of `virtio_dev_probe`, checking each field's width:
    /// memory decoding and bus mastering on, reset, ACKNOWLEDGE | DRIVER, VERSION_1 only, FEATURES_OK read back.
    fn negotiated_over_pci(rig: &Driver) {
        rig.command(MEMORY | BUS_MASTER);
        rig.write(0x14, 1, 0);
        assert_eq!(rig.read(0x14, 1), 0);
        rig.write(0x14, 1, 1);
        rig.write(0x14, 1, 3);
        rig.write(0x00, 4, 1);
        assert_ne!(rig.read(0x04, 4) & 1, 0, "VERSION_1");
        rig.write(0x08, 4, 0);
        rig.write(0x0c, 4, 0);
        rig.write(0x08, 4, 1);
        rig.write(0x0c, 4, 1);
        rig.write(0x14, 1, 11);
        assert_eq!(rig.read(0x14, 1), 11);
    }
    /// Then `vp_find_vqs`: with `msix`, entries 0..=queues, MSI-X on, configuration vector 0 and queue q's vector
    /// q + 1; every queue eight entries at 0x1000 * (q + 1); DRIVER_OK.
    fn live_over_pci(rig: &Driver, msix: bool) {
        negotiated_over_pci(rig);
        if msix {
            for i in 0..=rig.queues() {
                rig.entry(i, false);
            }
            rig.msix(true, false);
            rig.write(0x10, 2, 0);
            assert_eq!(rig.read(0x10, 2), 0);
        }
        for q in 0..rig.queues() {
            rig.write(0x16, 2, q);
            let base = 0x1000 * (q + 1);
            rig.write(0x18, 2, 8);
            rig.write(0x20, 8, base);
            rig.write(0x28, 8, base + 0x800);
            rig.write(0x30, 8, base + 0xc00);
            if msix {
                rig.write(0x1a, 2, q + 1);
                assert_eq!(rig.read(0x1a, 2), q + 1);
            }
            rig.write(0x1c, 2, 1);
            assert_eq!(rig.read(0x1c, 2), 1);
        }
        rig.write(0x14, 1, 15);
        assert_eq!(rig.read(0x14, 1), 15);
    }
    fn rng(msix: bool) -> Driver {
        let rig = attach(device());
        live_over_pci(&rig, msix);
        rig
    }
    /// A completion on `q` of its current incarnation that wants an interrupt (as the owner's `complete` ends).
    fn complete(d: &Virtio, q: usize) {
        let mut s = d.lock();
        let id = s.identity(q);
        complete_as(d, &mut s, id);
    }
    fn complete_as(d: &Virtio, s: &mut State, id: Identity) {
        let used = Used::new(s.queues[id.queue], [(0, 0)]);
        d.interrupt(s, id, &used, false);
    }
    fn pba(rig: &Driver) -> u64 {
        rig.read(PBA, 8)
    }

    #[test]
    fn capabilities_are_the_four_virtio_structures_and_msix_within_bar0() {
        for (d, id, class) in [(device(), 4, 0x00ff_0001), (net(), 1, 0x0200_0001)] {
            let rig = attach(d);
            assert_eq!(rig.cfg(0), 0x1040_1af4 + (id << 16));
            assert_eq!(rig.cfg(8), class, "class and revision 1");
            assert_eq!(rig.cfg(0x2c), id << 16 | 0x1af4, "subsystem");
            assert_eq!(
                rig.cfg(0x3c) & 0xffff,
                0x100 | rig.d.gsi as u32,
                "INTA#, GSI"
            );
            assert_eq!(rig.cfg(0x10), 0xe001_0000, "BAR0: slot 1, 32-bit memory");
            assert_eq!(rig.cfg(4) & 0xffff, 0, "decoding and bus mastering off");
            assert_eq!(bar0(&rig.f), None);
            let caps = rig.caps();
            let ids: Vec<u8> = caps.iter().map(|c| c.1).collect();
            assert_eq!(ids, [0x11, 9, 9, 9, 9]);
            let m = caps[0].0;
            assert_eq!(
                rig.cfg(m + 2) & 0xffff,
                rig.queues() as u32,
                "table size N - 1"
            );
            assert_eq!(rig.cfg(m + 4), 0x4000, "table, BIR 0");
            assert_eq!(rig.cfg(m + 8), 0x5000, "PBA, BIR 0");
            let mut seen = vec![];
            for &(at, _) in &caps[1..] {
                let (len, cfg_type, bar) = (
                    rig.cfg(at + 2) as u8,
                    rig.cfg(at + 3) as u8,
                    rig.cfg(at + 4) as u8,
                );
                let (offset, length) = (rig.cfg(at + 8), rig.cfg(at + 12));
                assert_eq!(bar, 0);
                assert_eq!(length, 0x1000);
                assert!(u64::from(offset + length) <= rig.f.bar_requests()[0].2);
                if cfg_type == 2 {
                    assert_eq!((len, rig.cfg(at + 16)), (20, 4), "notify_off_multiplier");
                } else {
                    assert_eq!(len, 16);
                }
                seen.push((cfg_type, offset));
            }
            assert_eq!(seen, [(1, 0), (2, 0x3000), (3, 0x1000), (4, 0x2000)]);
        }
    }
    #[test]
    fn a_disk_with_four_queues_offers_mq_and_a_vector_for_each() {
        let path = std::env::temp_dir().join(format!("natemu-pci-mq-{}.raw", std::process::id()));
        std::fs::File::create(&path)
            .unwrap()
            .set_len(1 << 20)
            .unwrap();
        let disk = |queues| {
            let d = Virtio::block(
                device().irqs.clone(),
                crate::virtio::BLOCK_RESOURCE.gsi as usize,
                &path,
            )
            .unwrap();
            assert!(d.block_queues(0).is_err() && d.block_queues(MAX_QUEUES + 1).is_err());
            d.block_queues(queues).unwrap();
            let rig = attach(d);
            assert!(
                rig.d.block_queues(1).is_err(),
                "fixed once it is a PCI function"
            );
            rig.command(MEMORY | BUS_MASTER);
            rig.write(0x00, 4, 0);
            rig
        };
        let rig = disk(4);
        assert_eq!(rig.read(0x12, 2), 4, "num_queues");
        assert_ne!(rig.read(0x04, 4) & 1 << 12, 0, "VIRTIO_BLK_F_MQ offered");
        assert_eq!(
            rig.read(0x2000 + 34, 2),
            4,
            "the device configuration's num_queues"
        );
        assert_eq!(rig.read(0x2000 + 20, 4), 512, "blk_size where it was");
        assert_eq!(
            rig.cfg(rig.caps()[0].0 + 2) & 0x7ff,
            4,
            "MSI-X table size - 1: a vector per queue and one more"
        );
        for q in 0..4 {
            rig.write(0x16, 2, q);
            assert_eq!(rig.read(0x18, 2), 256, "queue {q} exists");
            rig.write(0x1a, 2, q + 1);
            assert_eq!(rig.read(0x1a, 2), q + 1);
        }
        // The one vCPU a queue's interrupt goes to (`Transport::destination`): told from its vector's message once
        // MSI-X is on, when the address is a physical destination or a logical one with a single member.
        let destination = |q| {
            let vectors = rig.d.lock().vectors;
            rig.d.pci.get().unwrap().destination(&vectors, q)
        };
        for (i, address) in [0xfee0_1000u64, 0xfee0_2004, 0xfee0_3004, 0xfeef_f000]
            .into_iter()
            .enumerate()
        {
            let i = i as u64;
            rig.write(TABLE + 16 * (i + 1), 8, address);
            rig.write(TABLE + 16 * (i + 1) + 8, 8, 0x40 + i);
        }
        assert_eq!(destination(0), None, "MSI-X off");
        rig.msix(true, false);
        assert_eq!(
            [0, 1, 2, 3].map(destination),
            [Some(1), Some(1), None, None],
            "physical 1; logical bit 1; two members; broadcast"
        );
        rig.write(0x16, 2, 4);
        assert_eq!(rig.read(0x18, 2), 0, "no fifth queue");
        // One queue: no VIRTIO_BLK_F_MQ, and the configuration's num_queues reads 0.
        drop(rig);
        let rig = disk(1);
        assert_eq!(rig.read(0x12, 2), 1);
        assert_eq!(rig.read(0x04, 4) & 1 << 12, 0);
        assert_eq!(rig.read(0x2000 + 34, 2), 0);
        assert_eq!(rig.cfg(rig.caps()[0].0 + 2) & 0x7ff, 1);
        drop(rig);
        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn negotiation_reaches_driver_ok_with_exact_field_widths() {
        let rig = rng(true);
        assert_eq!(bar0(&rig.f), Some(0xe001_0000));
        assert_eq!(rig.read(0x12, 2), 1, "num_queues");
        let s = rig.d.lock();
        assert_eq!(s.status, 15);
        assert_eq!(s.features, 1 << 32);
        assert!(s.queues[0].ready);
        assert_eq!(
            (s.queues[0].desc, s.queues[0].avail, s.queues[0].used),
            (0x1000, 0x1800, 0x1c00)
        );
        assert_eq!(
            (s.vectors.0[0], s.vectors.0[1], s.vectors.0[CONFIG_VECTOR]),
            (1, NO_VECTOR, 0)
        );
    }
    #[test]
    fn queue_size_reads_the_maximum_until_written() {
        let rig = attach(device());
        negotiated_over_pci(&rig);
        assert_eq!(rig.read(0x18, 2), 8);
        rig.write(0x18, 2, 4);
        assert_eq!(rig.read(0x18, 2), 4);
        rig.write(0x16, 2, 1);
        assert_eq!(rig.read(0x18, 2), 0, "no queue 1");
    }
    #[test]
    fn queue_enable_without_a_size_uses_the_maximum() {
        let rig = attach(device());
        negotiated_over_pci(&rig);
        rig.write(0x20, 8, 0x1000);
        rig.write(0x28, 8, 0x1800);
        rig.write(0x30, 8, 0x1c00);
        rig.write(0x1c, 2, 1);
        let s = rig.d.lock();
        assert!(s.queues[0].ready);
        assert_eq!(s.queues[0].size, 8);
        assert_eq!(s.status & status::NEEDS_RESET, 0);
    }
    #[test]
    fn vector_fields_read_back_and_refuse_out_of_range_with_no_vector() {
        let rig = attach(device()); // table of 2
        for (value, back) in [
            (1, 1),
            (2, NO_VECTOR),
            (0, 0),
            (0x7ff, NO_VECTOR),
            (0xffff, NO_VECTOR),
        ] {
            rig.write(0x10, 2, value);
            assert_eq!(rig.read(0x10, 2), u64::from(back));
            rig.write(0x1a, 2, value);
            assert_eq!(rig.read(0x1a, 2), u64::from(back));
        }
        rig.write(0x16, 2, 1);
        rig.write(0x1a, 2, 0);
        assert_eq!(rig.read(0x1a, 2), u64::from(NO_VECTOR), "no queue 1");
    }
    #[test]
    fn completion_delivers_the_queues_vector_once() {
        let block = Rig::new("pci-msix");
        let rig = attach(block.r.clone());
        rig.command(MEMORY | BUS_MASTER);
        rig.entry(0, false);
        rig.entry(1, false);
        rig.msix(true, false);
        rig.write(0x16, 2, 0);
        rig.write(0x1a, 2, 1);
        block.run(|block| {
            block.publish(block.read_request(0));
            assert!(block.kick());
            until("completed", || block.used_index() == 1);
        });
        assert_eq!(rig.sent(), [message(1)]);
        assert!(!rig.level(), "no INTx while MSI-X is enabled");
    }
    #[test]
    fn no_vector_or_msix_disabled_or_bus_master_off_delivers_nothing() {
        for case in 0..3 {
            let rig = rng(true);
            match case {
                0 => rig.write(0x1a, 2, u64::from(NO_VECTOR)),
                1 => rig.msix(false, false),
                _ => rig.command(MEMORY),
            }
            complete(&rig.d, 0);
            assert!(rig.sent().is_empty(), "case {case}");
            // Without bus mastering the vector waits pending (sent once Bus Master is set); the others leave none.
            let pending = if case == 2 { 2 } else { 0 };
            assert_eq!(pba(&rig), pending, "case {case}");
        }
    }
    #[test]
    fn completion_while_masked_is_delivered_at_unmask() {
        // The function mask, then the entry's own mask.
        let rig = rng(true);
        rig.msix(true, true);
        complete(&rig.d, 0);
        assert!(rig.sent().is_empty());
        assert_eq!(pba(&rig), 2);
        rig.msix(true, false);
        assert_eq!(rig.sent(), [message(1)]);
        rig.entry(1, true);
        complete(&rig.d, 0);
        assert_eq!(rig.sent().len(), 1);
        rig.entry(1, false);
        assert_eq!(rig.sent(), [message(1), message(1)]);
        assert_eq!(pba(&rig), 0);
    }
    #[test]
    fn device_reset_returns_vectors_to_no_vector_and_drops_stale_raises() {
        let rig = rng(true);
        let old = rig.d.lock().identity(0);
        // A request in flight: the reset waits for it, and its completion meanwhile raises nothing.
        rig.d.lock().in_flight.push(old);
        let Access::Deferred(token) = rig.f.bar_access(1, 0, 0x14, 1, Some(0)) else {
            panic!("reset did not wait for the request in flight");
        };
        complete_as(&rig.d, &mut rig.d.lock(), old);
        {
            let mut s = rig.d.lock();
            s.retire(old);
            rig.d.retire_reset(&mut s);
        }
        assert_eq!(rig.f.bar_poll(1, 0, token), Access::Completed(0));
        complete_as(&rig.d, &mut rig.d.lock(), old);
        assert!(rig.sent().is_empty());
        assert_eq!(rig.read(ISR, 1), 0);
        assert_eq!(rig.read(0x10, 2), u64::from(NO_VECTOR));
        assert_eq!(rig.read(0x1a, 2), u64::from(NO_VECTOR));
        assert_eq!(rig.d.lock().vectors.0, [NO_VECTOR; MAX_QUEUES + 1]);
        // MSI-X itself is PCI state: still enabled, the table kept.
        assert_eq!(rig.read(TABLE + 16, 8), message(1).0);
        assert!(lock(&rig.d.pci.get().unwrap().msix).enabled());
        // A vector pending under a mask, or without bus mastering, is the closed incarnation's: a reset drops it.
        for gated in [false, true] {
            let rig = rng(true);
            if gated {
                rig.command(MEMORY);
            } else {
                rig.msix(true, true);
            }
            complete(&rig.d, 0);
            assert_eq!(pba(&rig), 2);
            rig.write(0x14, 1, 0);
            assert_eq!(pba(&rig), 0, "gated {gated}");
            rig.msix(true, false);
            rig.command(MEMORY | BUS_MASTER);
            assert!(rig.sent().is_empty(), "gated {gated}");
        }
    }
    #[test]
    fn network_hold_back_delivers_each_owing_queue_once() {
        for shared in [false, true] {
            let rig = attach(net());
            live_over_pci(&rig, true);
            if shared {
                rig.write(0x16, 2, 1);
                rig.write(0x1a, 2, 1);
            }
            {
                let mut s = rig.d.lock();
                // Hold back for good: the release below is the owner's.
                s.owed_at = Some(Instant::now() + Duration::from_secs(60));
                for q in [0, 1, 0, 1, 0] {
                    let id = s.identity(q);
                    complete_as(&rig.d, &mut s, id);
                }
                assert_eq!(s.owed, 5);
            }
            assert!(rig.sent().is_empty(), "held back");
            rig.d.raise(&mut rig.d.lock());
            let mut sent = rig.sent();
            sent.sort();
            let want = if shared {
                vec![message(1)]
            } else {
                vec![message(1), message(2)]
            };
            assert_eq!(sent, want, "shared {shared}");
            rig.d.raise(&mut rig.d.lock());
            assert_eq!(rig.sent().len(), want.len(), "nothing owed any more");
        }
    }
    #[test]
    fn notify_at_multiplier_offset_kicks_that_queue_without_the_state_lock() {
        let rig = attach(net());
        live_over_pci(&rig, true);
        {
            let _held = rig.d.state.lock().unwrap();
            // TX (queue 1) at 0x3004, as a 16-bit write of its index.
            assert_eq!(
                rig.f.bar_access(0, 0, NOTIFY + 4, 2, Some(1)),
                Access::Completed(0)
            );
        }
        assert_ne!(rig.d.kicks[1].load(SeqCst), 0);
        assert_eq!(rig.d.kicks[0].load(SeqCst), 0);
        // Beyond the queues: ignored.
        rig.write(NOTIFY + 4 * 2, 2, 2);
        rig.write(NOTIFY + 4 * 7, 4, 7);
        assert!(!rig.d.lock().notified.iter().any(|n| *n));
        // RX's gate never opens: the locked notify, which sees no received frame.
        rig.write(NOTIFY, 2, 0);
        assert!(rig.d.lock().rx_kicked[0]);
    }
    #[test]
    fn isr_read_clears() {
        let rig = rng(false);
        complete(&rig.d, 0);
        assert_eq!(rig.read(ISR, 1), 1);
        assert_eq!(rig.read(ISR, 1), 0);
        rig.d.fail(&mut rig.d.lock());
        assert_eq!(rig.read(ISR, 1), 2);
        assert_eq!(rig.read(ISR, 1), 0);
    }
    #[test]
    fn unimplemented_offsets_and_widths_read_zero_and_never_refuse() {
        let rig = attach(net());
        live_over_pci(&rig, true);
        rig.d.raise(&mut rig.d.lock());
        for (offset, size) in [
            (0x00, 2),
            (0x04, 8),
            (0x14, 4),
            (0x10, 4),
            (0x22, 4),
            (0x24, 8),
            (0x38, 4),
            (0xffc, 4),
            (ISR, 4),
            (ISR + 1, 1),
            (DEVICE, 8),
            (DEVICE + 1, 2),
            (DEVICE + 0x800, 4),
            (NOTIFY, 4),
            (NOTIFY + 2, 2),
            (TABLE, 2),
            (TABLE + 1, 1),
            (PBA, 1),
            (0x6000, 4),
            (0x7ff8, 8),
        ] {
            assert_eq!(rig.read(offset, size), 0, "{offset:#x}/{size}");
        }
        assert_eq!(rig.read(ISR, 1), 1, "the wide ISR read did not clear it");
        let before = rig.d.lock().status;
        for (offset, size) in [
            (0x04, 4),
            (0x12, 2),
            (0x14, 4),
            (0x15, 1),
            (0x1e, 2),
            (0x22, 4),
            (0x38, 4),
            (ISR, 1),
            (DEVICE, 4),
            (PBA, 8),
            (0x6000, 4),
            (0x20, 4), // the queue is enabled: the MMIO front end refuses this
        ] {
            rig.write(offset, size, 0x5a);
        }
        assert_eq!(rig.d.lock().status, before);
        assert_eq!(rig.d.lock().queues[0].desc, 0x1000);
    }
    #[test]
    fn a_deferred_reset_over_pci_polls_to_completion() {
        let block = Rig::new("pci-reset");
        let rig = attach(block.r.clone());
        block.disk.hold(true);
        block.run(|block| {
            block.publish(block.read_request(0));
            assert!(block.kick());
            until("inline call", || block.disk.calls() == 1);
            let Access::Deferred(reset) = rig.f.bar_access(1, 0, 0x14, 1, Some(0)) else {
                panic!("the reset did not wait for the call");
            };
            let Access::Deferred(read) = rig.f.bar_access(2, 0, 0x14, 1, None) else {
                panic!("a read behind the reset did not wait");
            };
            assert!(matches!(rig.f.bar_poll(1, 0, reset), Access::Deferred(_)));
            block.disk.hold(false);
            until("reset retired", || {
                rig.f.bar_poll(1, 0, reset) == Access::Completed(0)
            });
            assert_eq!(rig.f.bar_poll(2, 0, read), Access::Completed(0));
        });
        assert_eq!(block.r.lock().generation, 1);
        assert_eq!(block.used_index(), 0);
    }
    #[test]
    fn mmio_front_end_cannot_reach_the_private_registers() {
        let rig = rng(true);
        let plain = device();
        super::super::tests::live(&plain, &[0]);
        plain.access(0, reg::DEVICE_FEATURES_SEL, 4, Some(1));
        // Every MMIO register reads as on an MMIO device in the same state (the vectors are not visible).
        for offset in (0..0x100).step_by(4) {
            let read = |d: &Virtio| d.access(0, offset, 4, None);
            assert_eq!(read(&rig.d), read(&plain), "{offset:#x}");
        }
        // A tagged offset is not a register the MMIO front end serves.
        for register in [reg::PCI | 2 << 16 | 0x10, reg::PCI | 1 << 16 | ISR] {
            assert_eq!(rig.d.access(0, register, 4, Some(1)), Access::Completed(0));
            assert_eq!(rig.d.access(0, register, 4, None), Access::Completed(0));
        }
        complete(&rig.d, 0);
        assert_eq!(
            rig.d.access(0, reg::PCI | 1 << 16 | ISR, 4, None),
            Access::Completed(0)
        );
        let v = rig.d.lock().vectors.0;
        assert_eq!((v[0], v[1], v[CONFIG_VECTOR]), (1, NO_VECTOR, 0));
        assert_eq!(rig.d.lock().interrupt, 1, "the ISR was not read");
        // And on an MMIO device the private path itself serves nothing.
        let mut s = plain.lock();
        assert_eq!(
            plain.register(&mut s, reg::PCI | 2 << 16 | 0x10, None),
            Access::Completed(0)
        );
    }
    #[test]
    fn every_read_write_field_reads_back_what_was_written() {
        let rig = attach(net());
        rig.command(MEMORY);
        rig.write(0x14, 1, 1);
        rig.write(0x14, 1, 3);
        for (offset, size, value) in [
            (0x00, 4, 1),
            (0x08, 4, 0),
            (0x0c, 4, 0x0001_0020),
            (0x08, 4, 1),
            (0x0c, 4, 1),
            (0x10, 2, 2),
            (0x16, 2, 1),
            (0x18, 2, 64),
            (0x1a, 2, 0),
            (0x20, 4, 0x2000),
            (0x24, 4, 0x1),
            (0x28, 4, 0x3000),
            (0x2c, 4, 0x2),
            (0x30, 4, 0x4000),
            (0x34, 4, 0x3),
        ] {
            rig.write(offset, size, value);
            assert_eq!(rig.read(offset, size), value, "{offset:#x}");
        }
        rig.write(0x08, 4, 0);
        assert_eq!(rig.read(0x0c, 4), 0x0001_0020, "the selected half");
        rig.write(0x0c, 4, 0);
        rig.write(0x14, 1, 11);
        assert_eq!(rig.read(0x14, 1), 11);
        rig.write(0x1c, 2, 1);
        assert_eq!(rig.read(0x1c, 2), 1);
        rig.write(0x16, 2, 0);
        assert_eq!(
            (rig.read(0x16, 2), rig.read(0x18, 2), rig.read(0x1e, 2)),
            (0, 256, 0)
        );
        rig.write(0x16, 2, 1);
        assert_eq!(rig.read(0x1e, 2), 1, "queue_notify_off");
    }
    #[test]
    fn eight_byte_accesses_to_queue_addresses_and_the_msix_table_take_effect() {
        let rig = attach(device());
        negotiated_over_pci(&rig);
        rig.write(0x20, 8, 0x1_0000_1000);
        assert_eq!(rig.read(0x20, 8), 0x1_0000_1000);
        assert_eq!((rig.read(0x20, 4), rig.read(0x24, 4)), (0x1000, 1));
        rig.write(0x28, 4, 0x1800);
        rig.write(0x2c, 4, 2);
        assert_eq!(rig.read(0x28, 8), 0x2_0000_1800);
        rig.write(0x30, 8, 0x1c00);
        {
            let s = rig.d.lock();
            assert_eq!(
                (s.queues[0].desc, s.queues[0].avail, s.queues[0].used),
                (0x1_0000_1000, 0x2_0000_1800, 0x1c00)
            );
        }
        rig.write(TABLE + 16, 8, 0xfee0_3000);
        rig.write(TABLE + 24, 8, 0x61);
        assert_eq!(rig.read(TABLE + 16, 8), 0xfee0_3000);
        assert_eq!(rig.read(TABLE + 24, 8), 0x61);
        assert_eq!(rig.read(TABLE + 24, 4), 0x61);
        rig.msix(true, false);
        rig.write(0x1a, 2, 1);
        rig.write(0x1c, 2, 1);
        rig.write(0x14, 1, 15);
        assert!(rig.d.lock().queues[0].ready);
        complete(&rig.d, 0);
        assert_eq!(rig.sent(), [(0xfee0_3000, 0x61)]);
    }
    #[test]
    fn device_config_writes_are_ignored() {
        let rig = attach(net());
        let mac = rig.read(DEVICE, 4);
        assert_eq!(mac, 2, "MAC 02:00:00:00 in the first word");
        assert_eq!(rig.read(DEVICE + 4, 2), 0x0100);
        rig.write(DEVICE, 4, 0xffff_ffff);
        rig.write(DEVICE + 4, 1, 0xff);
        assert_eq!(rig.read(DEVICE, 4), mac);
        assert_eq!(rig.read(DEVICE + 4, 2), 0x0100);
    }
    /// A model's device configuration takes writes over PCI: the tablet answers the (select, subsel) the driver wrote,
    /// one byte each as Linux and vioinput write them; a write beyond the configuration or of another width is
    /// dropped, and a reset sets both back to 0.
    #[test]
    fn a_model_takes_device_config_writes() {
        let (tablet, _) = crate::virtio::Tablet::new();
        let rig = attach(Virtio::model(device().irqs.clone(), 16, tablet));
        let union = |rig: &Driver, len: usize| -> Vec<u8> {
            (0..len as u64).map(|i| rig.read(DEVICE + 8 + i, 1) as u8).collect()
        };
        assert_eq!((rig.read(DEVICE, 1), rig.read(DEVICE + 2, 1)), (0, 0), "size 0 for select 0");
        rig.write(DEVICE, 1, 0x01);
        rig.write(DEVICE + 1, 1, 0);
        assert_eq!(rig.read(DEVICE + 2, 1), 20);
        assert_eq!(union(&rig, 20), b"natemu Virtio Tablet");
        rig.write(DEVICE, 1, 0x11);
        rig.write(DEVICE + 1, 1, 0x03);
        assert_eq!((rig.read(DEVICE, 1), rig.read(DEVICE + 1, 1)), (0x11, 0x03), "select and subsel read back");
        assert_eq!(rig.read(DEVICE + 2, 1), 1);
        assert_eq!(union(&rig, 1), [0b11], "ABS_X and ABS_Y");
        // A two-byte write sets both.
        rig.write(DEVICE, 2, 0x0112);
        assert_eq!(rig.read(DEVICE + 2, 1), 20);
        assert_eq!(rig.read(DEVICE + 8 + 4, 4), 32767, "ABS_INFO max");
        // Beyond the configuration (136 bytes) or an odd width: dropped.
        rig.write(DEVICE + 136, 1, 0x01);
        rig.write(DEVICE, 8, 0x01);
        assert_eq!(rig.read(DEVICE, 1), 0x12);
        // Device reset: select and subsel 0.
        rig.write(0x14, 1, 0);
        assert_eq!((rig.read(DEVICE, 1), rig.read(DEVICE + 1, 1), rig.read(DEVICE + 2, 1)), (0, 0, 0));
    }
    #[test]
    fn a_failed_device_delivers_the_config_vector() {
        let rig = rng(true);
        // Clearing a status bit breaks the initialization order: NEEDS_RESET.
        rig.write(0x14, 1, 1);
        assert_eq!(rig.read(0x14, 1), 15 | 64);
        assert_eq!(rig.sent(), [message(0)]);
        assert_eq!(rig.d.lock().interrupt, 2);
    }
    #[test]
    fn isr_is_mirrored_in_pci_status_while_msix_is_disabled() {
        let rig = rng(false);
        assert_eq!(rig.cfg(4) & INTERRUPT_STATUS, 0);
        complete(&rig.d, 0);
        assert_ne!(rig.cfg(4) & INTERRUPT_STATUS, 0);
        rig.read(ISR, 1);
        assert_eq!(rig.cfg(4) & INTERRUPT_STATUS, 0);
        complete(&rig.d, 0);
        rig.msix(true, false);
        assert_eq!(
            rig.cfg(4) & INTERRUPT_STATUS,
            0,
            "not INTx while MSI-X is enabled"
        );
        assert_eq!(rig.d.lock().interrupt, 1);
    }
    #[test]
    fn intx_line_follows_the_isr_while_msix_is_disabled() {
        let rig = rng(false);
        assert!(!rig.level());
        complete(&rig.d, 0);
        assert!(rig.level());
        complete(&rig.d, 0);
        assert!(rig.level());
        rig.read(ISR, 1);
        assert!(!rig.level());
        rig.d.fail(&mut rig.d.lock());
        assert!(rig.level(), "a configuration change too");
        assert!(rig.sent().is_empty());
    }
    #[test]
    fn interrupt_disable_bit_holds_the_line_low() {
        let rig = rng(false);
        rig.command(MEMORY | BUS_MASTER | INTX_DISABLE);
        complete(&rig.d, 0);
        assert!(!rig.level());
        assert_ne!(rig.cfg(4) & INTERRUPT_STATUS, 0, "still pending");
        rig.command(MEMORY | BUS_MASTER);
        assert!(rig.level(), "re-evaluated from the ISR");
        rig.command(MEMORY | BUS_MASTER | INTX_DISABLE);
        assert!(!rig.level());
    }
    #[test]
    fn enabling_msix_lowers_the_line_and_completions_no_longer_raise_it() {
        let rig = rng(false);
        complete(&rig.d, 0);
        assert!(rig.level());
        rig.msix(true, false);
        assert!(!rig.level());
        rig.read(ISR, 1);
        complete(&rig.d, 0);
        assert!(!rig.level());
        rig.msix(false, false);
        assert!(!rig.level(), "the bit set under MSI-X is stale: no INTx");
        assert_eq!(rig.cfg(4) & INTERRUPT_STATUS, 0, "nor Interrupt Status");
        complete(&rig.d, 0);
        assert!(rig.level(), "the next interrupt asserts it");
        assert_eq!(rig.read(ISR, 1), 1);
        assert!(!rig.level());
    }
    /// Two functions on one INTx line (slots 3 and 4, as a placement shares them): the line is the OR of the two; one
    /// lowering (ISR read, device reset) while the other is high keeps it asserted; a reset drops the function's part.
    #[test]
    fn two_functions_share_one_intx_line() {
        let a = rig_on_line(3);
        let b = attach_at(Virtio::rng(a.d.irqs.clone(), a.d.gsi), 4);
        live_over_pci(&b, false);
        complete(&a.d, 0);
        complete(&b.d, 0);
        assert!(a.level());
        assert_eq!(a.read(ISR, 1), 1);
        assert!(a.level(), "b still holds the line");
        complete(&a.d, 0);
        assert_eq!(b.read(ISR, 1), 1);
        assert!(a.level(), "a holds it again");
        a.write(0x14, 1, 0);
        assert!(!a.level(), "a's reset drops its part; b's was read");
        complete(&b.d, 0);
        b.write(0x14, 1, 0);
        assert!(!a.level(), "b's reset drops its part");
    }
    /// The hazard of a shared line: b on MSI-X leaves its ISR set; MSI-X goes off without a reset (and Interrupt
    /// Disable is clear). b's stale bit must not hold the line: when a, the other function on it, is read, the line
    /// drops. b's next interrupt asserts it again.
    #[test]
    fn a_stale_isr_does_not_hold_a_shared_line() {
        let a = rig_on_line(3);
        let b = attach_at(Virtio::rng(a.d.irqs.clone(), a.d.gsi), 4);
        live_over_pci(&b, true);
        complete(&b.d, 0);
        complete(&a.d, 0);
        assert!(a.level());
        b.msix(false, false);
        assert_eq!(b.d.lock().interrupt, 1, "b's ISR is still set");
        assert_eq!(a.read(ISR, 1), 1);
        assert!(!a.level(), "b's stale bit holds nothing");
        complete(&b.d, 0);
        assert!(a.level(), "b's next interrupt asserts the line");
        assert_eq!(b.read(ISR, 1), 1);
        assert!(!a.level());
    }
    /// The window of a configuration write that disables MSI-X: the table's Enable is clear, the write has not yet
    /// followed it, and a completion comes in between. The completion decides on INTx under the MSI-X lock and follows
    /// the disable itself, so the write that follows next finds nothing to make stale: the interrupt is not lost.
    #[test]
    fn a_completion_inside_an_msix_disable_is_not_lost() {
        let rig = rng(true);
        assert_eq!(rig.read(ISR, 1), 0);
        let t = rig.d.pci.get().unwrap();
        lock(&t.msix).set_msg_ctl(0);
        complete(&rig.d, 0);
        rig.command(MEMORY | BUS_MASTER);
        assert!(rig.level(), "the completion after the disable is on INTx");
        assert_eq!(rig.read(ISR, 1), 1);
        assert!(!rig.level());
    }
    fn rig_on_line(slot: u8) -> Driver {
        let rig = attach_at(device(), slot);
        live_over_pci(&rig, false);
        rig
    }
    #[test]
    fn isr_read_lowers_the_line() {
        let rig = rng(false);
        complete(&rig.d, 0);
        assert!(rig.level());
        assert_eq!(rig.read(ISR, 1), 1);
        assert!(!rig.level());
        assert_eq!(rig.d.lock().interrupt, 0);
    }
    #[test]
    fn power_off_drains_a_held_block_request_through_the_bus() {
        let block = Rig::new("pci-power");
        let rig = attach(block.r.clone());
        let mut devices = crate::devices::Devices::new(1 << 30);
        let mut b = bus::Bus::new();
        b.add(1, 0, rig.f.clone()).unwrap();
        b.install(&mut devices).unwrap();
        block.disk.hold(true);
        block.run(|block| {
            block.publish(block.read_request(0));
            assert!(block.kick());
            until("disk call", || block.disk.calls() == 1);
            assert!(!devices.quiesce().unwrap());
            // Writes are ignored while draining.
            rig.write(0x14, 1, 0);
            block.disk.hold(false);
            until("drained", || devices.quiesce().unwrap());
        });
        assert_eq!(block.used_index(), 1);
        assert_eq!(block.r.lock().status, 15);
    }
    #[test]
    fn a_pending_vector_waits_for_bus_mastering_on_every_release_path() {
        let rig = rng(true);
        // Pending under the function mask, then bus mastering off: unmasking the function sends nothing.
        rig.msix(true, true);
        complete(&rig.d, 0);
        assert_eq!(pba(&rig), 2);
        rig.command(MEMORY);
        rig.msix(true, false);
        assert!(rig.sent().is_empty());
        assert_eq!(pba(&rig), 2, "still pending");
        // The entry's own mask and unmask while off: nothing either.
        rig.entry(1, true);
        rig.entry(1, false);
        assert!(rig.sent().is_empty());
        assert_eq!(pba(&rig), 2);
        // Bus mastering on: sent once.
        rig.command(MEMORY | BUS_MASTER);
        assert_eq!(rig.sent(), [message(1)]);
        assert_eq!(pba(&rig), 0);
        rig.command(MEMORY);
        rig.command(MEMORY | BUS_MASTER);
        assert_eq!(rig.sent().len(), 1);
        // A completion while bus mastering is off is not lost: it waits pending and goes out when it is set.
        rig.command(MEMORY);
        complete(&rig.d, 0);
        assert_eq!((rig.sent().len(), pba(&rig)), (1, 2));
        rig.command(MEMORY | BUS_MASTER);
        assert_eq!(rig.sent(), [message(1), message(1)]);
        assert_eq!(pba(&rig), 0);
    }
    /// BAR0 on a real bus window: (offset in the window, size) reads through the registry's handle.
    fn window(rig: &Driver) -> (crate::devices::Devices, impl Fn(u64, u64) -> u64) {
        let mut devices = crate::devices::Devices::new(1 << 30);
        let mut b = bus::Bus::new();
        b.add(1, 0, rig.f.clone()).unwrap();
        b.install(&mut devices).unwrap();
        let base = u64::from(bus::platform::Window::KERNEL.start());
        let direct = devices
            .find(base)
            .unwrap()
            .0
            .lock()
            .unwrap()
            .direct()
            .unwrap();
        let read = move |addr: u64, size: u64| match direct.access(0, addr - base, size, None) {
            Access::Completed(v) => v,
            other => panic!("window read {addr:#x}: {other:?}"),
        };
        (devices, read)
    }
    #[test]
    fn bar0_moves_with_any_write_width_and_decodes_only_where_it_is() {
        let rig = attach(device());
        let (_devices, read) = window(&rig);
        let num_queues = 0x12;
        // Decoding off: the launch address reads as unclaimed.
        assert_eq!(read(0xe001_0000 + num_queues, 2), 0xffff);
        rig.command(MEMORY);
        assert_eq!(read(0xe001_0000 + num_queues, 2), 1);
        let moves: [(u64, &[(usize, &[u8])]); 3] = [
            (0xe002_0000, &[(0x10, &0xe002_0000u32.to_le_bytes())]),
            (0xe003_0000, &[(0x10, &[0, 0]), (0x12, &[0x03, 0xe0])]),
            (
                0xe004_8000,
                &[
                    (0x10, &[0]),
                    (0x11, &[0x80]),
                    (0x12, &[0x04]),
                    (0x13, &[0xe0]),
                ],
            ),
        ];
        let mut old = 0xe001_0000;
        for (base, writes) in moves {
            for &(offset, bytes) in writes {
                rig.cfg_write(offset, bytes);
            }
            assert_eq!(bar0(&rig.f), Some(base));
            assert_eq!(rig.cfg(0x10), base as u32);
            assert_eq!(read(base + num_queues, 2), 1, "{base:#x}");
            assert_eq!(read(old + num_queues, 2), 0xffff, "{old:#x} after the move");
            old = base;
        }
        rig.command(0);
        assert_eq!(bar0(&rig.f), None);
        assert_eq!(read(old + num_queues, 2), 0xffff);
    }
    #[test]
    fn bar0_size_probe_reads_the_mask_and_decodes_nothing_meanwhile() {
        for decoding in [false, true] {
            let rig = attach(device());
            let (_devices, read) = window(&rig);
            rig.command(if decoding { MEMORY } else { 0 });
            rig.cfg_write(0x10, &u32::MAX.to_le_bytes());
            assert_eq!(rig.cfg(0x10), 0xffff_8000, "32 KiB, 32-bit memory");
            assert_eq!(read(0xe001_0000 + 0x12, 2), 0xffff, "decoding {decoding}");
            rig.cfg_write(0x10, &0xe001_0000u32.to_le_bytes());
            assert_eq!(rig.cfg(0x10), 0xe001_0000);
            rig.command(MEMORY);
            assert_eq!(read(0xe001_0000 + 0x12, 2), 1, "decoding {decoding}");
        }
    }
    /// The line-ordering argument under contention: completions and ISR reads on one thread, MSI-X Enable and
    /// Interrupt Disable toggles through configuration writes on another; afterwards the line is at the level of the
    /// final state.
    #[test]
    fn the_line_matches_the_final_state_after_racing_completions_and_config_writes() {
        use std::sync::atomic::AtomicU64;
        // An oracle from the operations' order alone (a shared ticket taken before and after each one), not from the
        // transport's state: a completion that started after the last MSI-X disable ended was on INTx, so with MSI-X
        // still off the line must show the ISR; a disable that started after the last completion ended leaves every
        // bit stale, so the line must be low. Rounds alternate which thread runs longer (the long writer ends on a disable), so both cases occur.
        let (mut on_intx, mut stale_only) = (0, 0);
        for round in 0..40u32 {
            let rig = rng(false);
            let ticket = AtomicU64::new(0);
            let (completions, writes) = if round % 2 == 0 { (500, 60) } else { (60, 501) };
            let ((cs, ce), (ds, de)) = std::thread::scope(|scope| {
                let c = scope.spawn(|| {
                    let mut last = (0, 0);
                    for i in 0..completions {
                        let start = ticket.fetch_add(1, SeqCst);
                        complete(&rig.d, 0);
                        last = (start, ticket.fetch_add(1, SeqCst));
                        if (i + round) % 3 == 0 {
                            rig.read(ISR, 1);
                        }
                    }
                    last
                });
                let w = scope.spawn(|| {
                    let mut last = (0, 0);
                    for i in 0..writes {
                        let on = i % 2 == round % 2;
                        let start = ticket.fetch_add(1, SeqCst);
                        rig.msix(on, false);
                        if !on {
                            last = (start, ticket.fetch_add(1, SeqCst));
                        }
                        let disable = if (i + round) % 5 == 0 {
                            INTX_DISABLE
                        } else {
                            0
                        };
                        rig.command(MEMORY | BUS_MASTER | disable);
                    }
                    last
                });
                (c.join().unwrap(), w.join().unwrap())
            });
            let msix = rig.cfg(rig.msix_cap() + 2) & 0x8000 != 0;
            let disabled = rig.cfg(4) & u32::from(INTX_DISABLE) != 0;
            let isr = rig.d.lock().interrupt;
            let what = format!("round {round}: isr {isr}, MSI-X {msix}, disable {disabled}");
            if msix || disabled {
                assert!(!rig.level(), "{what}");
            } else if cs > de {
                on_intx += 1;
                assert_eq!(
                    rig.level(),
                    isr != 0,
                    "{what}: a completion after the last disable"
                );
            } else if ds > ce {
                stale_only += 1;
                assert!(
                    !rig.level(),
                    "{what}: the last disable after the last completion"
                );
            }
            // And no interrupt was lost: one more completion leaves the line at the ISR's literal level.
            complete(&rig.d, 0);
            assert_eq!(
                rig.level(),
                !disabled && !msix,
                "{what}: a completion after the race"
            );
        }
        assert!(
            on_intx > 0 && stale_only > 0,
            "cases seen: {on_intx} on INTx, {stale_only} stale"
        );
    }
}
