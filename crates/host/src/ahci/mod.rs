//! Intel ICH9-style AHCI 1.3.1 PCI controller supporting SATA ATA disks and ATAPI CD-ROMs.
//!
//! All guest memory transfers go through `Backing::copy_guest_windowless` (gated on PCI Bus Master
//! Enable and a cancelable `CopyPermit`), and blocking `DiskBackend` calls run on a shared 4-thread
//! worker pool with a 120 s call-limit watchdog and per-port sticky sync errors.

mod ata;
mod atapi;

use crate::{
    Result,
    devices::{Access, mask},
    disk::{DiskBackend, Image, read_exact_at, write_exact_at},
    execution::{
        Backing, Stops,
        io::{CopyPermit, MAX_BYTES, MAX_SPANS, Transfer},
    },
    irq::{Busy, Irqs},
    pci::{
        self as bus,
        configuration::{
            PciBarConfiguration, PciBarPrefetchable, PciBarRegionType, PciCapability,
            PciCapabilityId, PciClassCode, PciConfiguration, PciHeaderType, PciMassStorageSubclass,
            PciProgrammingInterface,
        },
    },
    vm::Machine,
};
use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const VENDOR_INTEL: u16 = 0x8086;
const DEVICE_ICH9_AHCI: u16 = 0x2922;
const REVISION: u8 = 0x02;
const PROG_IF_AHCI: u8 = 0x01;
const SUBSYSTEM_VENDOR: u16 = 0x1AF4;
const SUBSYSTEM_ID: u16 = 0x1100;

const BAR_IDX: u8 = 5;
const BAR_LEN: u64 = 0x2000;
const REQUESTS: [(u8, bus::BarKind, u64); 1] = [(BAR_IDX, bus::BarKind::Mem32, BAR_LEN)];

const PCI_BUS_MASTER: u16 = 1 << 2;
const PCI_INTX_DISABLE: u16 = 1 << 10;
const PCI_INTERRUPT_STATUS: u32 = 1 << 19;
const PCI_INTA: u32 = 1 << 8;

/// Generic HBA register offsets (`0x00..0x2C`).
const HBA_CAP: u64 = 0x00;
const HBA_GHC: u64 = 0x04;
const HBA_IS: u64 = 0x08;
const HBA_PI: u64 = 0x0C;
const HBA_VS: u64 = 0x10;
const HBA_CAP2: u64 = 0x24;

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

const CAP_S64A: u32 = 1 << 31;
const CAP_SCLO: u32 = 1 << 24;
const CAP_ISS_GEN3: u32 = 3 << 20;
const CAP_SAM: u32 = 1 << 18;
const CAP_NCS_32: u32 = 31 << 8;

/// Per-port register offsets (`0x100 + port * 0x80`).
const PORT_BASE: u64 = 0x100;
const PORT_STRIDE: u64 = 0x80;
const PORT_CLB: u64 = 0x00;
const PORT_CLBU: u64 = 0x04;
const PORT_FB: u64 = 0x08;
const PORT_FBU: u64 = 0x0C;
const PORT_IS: u64 = 0x10;
const PORT_IE: u64 = 0x14;
const PORT_CMD: u64 = 0x18;
const PORT_TFD: u64 = 0x20;
const PORT_SIG: u64 = 0x24;
const PORT_SSTS: u64 = 0x28;
const PORT_SCTL: u64 = 0x2C;
const PORT_SERR: u64 = 0x30;
const PORT_SACT: u64 = 0x34;
const PORT_CI: u64 = 0x38;

const PXIS_DHRS: u32 = 1 << 0;
const PXIS_PSS: u32 = 1 << 1;
const PXIS_PCS: u32 = 1 << 6;
const PXIS_HBFS: u32 = 1 << 29;
const PXIS_TFES: u32 = 1 << 30;

const PXCMD_ST: u32 = 1 << 0;
const PXCMD_SUD: u32 = 1 << 1;
const PXCMD_POD: u32 = 1 << 2;
const PXCMD_CLO: u32 = 1 << 3;
const PXCMD_FRE: u32 = 1 << 4;
const PXCMD_CCS_SHIFT: u32 = 8;
const PXCMD_FR: u32 = 1 << 14;
const PXCMD_CR: u32 = 1 << 15;
const PXCMD_ATAPI: u32 = 1 << 24;

const SSTS_LINK_UP: u32 = 0x0000_0133; // DET=3 (present+phy), SPD=3 (Gen3), IPM=1 (active)
const SERR_DIAG_N: u32 = 1 << 16;
const SERR_DIAG_X: u32 = 1 << 26;

const SIG_ATA: u32 = 0x0000_0101;
const SIG_ATAPI: u32 = 0xEB14_0101;

pub(super) const SECTOR_SIZE: u64 = 512;
pub(super) const STS_ERR: u8 = 0x01;
const STS_DRQ: u8 = 0x08;
pub(super) const STS_DSC: u8 = 0x10;
const STS_DF: u8 = 0x20;
pub(super) const STS_DRDY: u8 = 0x40;
const STS_BSY: u8 = 0x80;

/// Leave room in every `copy_guest_windowless` batch for FIS + PRDBC or 1-byte publication.
const CHUNK_BYTES: usize = MAX_BYTES - 512;
const CHUNK_SPANS: usize = MAX_SPANS - 8;
const COPY_TIMEOUT: Duration = Duration::from_secs(2);

const WORKERS: usize = 4;
const CALL_LIMIT: Duration = Duration::from_secs(120);
const SLOW_CALL: Duration = Duration::from_secs(2);
const STICKY_MSG: &str = "an earlier host sync of this disk failed";

/// Configuration for one AHCI port.
pub struct PortSpec {
    pub(crate) image: Image,
    pub cdrom: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct D2hFis {
    pub status: u8,
    pub error: u8,
    pub lba_low: u8,
    pub lba_mid: u8,
    pub lba_high: u8,
    pub device: u8,
    pub lba_31_24: u8,
    pub lba_39_32: u8,
    pub lba_47_40: u8,
    pub count_low: u8,
    pub count_high: u8,
}

impl D2hFis {
    pub(super) fn ok() -> Self {
        Self {
            status: STS_DRDY | STS_DSC,
            ..Default::default()
        }
    }

    pub(super) fn error(error: u8) -> Self {
        Self {
            status: STS_DRDY | STS_DSC | STS_ERR,
            error,
            ..Default::default()
        }
    }

    fn initial(cdrom: bool) -> Self {
        Self {
            status: STS_DRDY | STS_DSC,
            error: 0x01,
            lba_low: 0x01,
            lba_mid: if cdrom { 0x14 } else { 0x00 },
            lba_high: if cdrom { 0xEB } else { 0x00 },
            count_low: 0x01,
            ..Default::default()
        }
    }

    fn encode_d2h(&self) -> [u8; 20] {
        let mut fis = [0u8; 20];
        fis[0] = 0x34; // Register - Device to Host
        fis[1] = 0x40; // Interrupt bit
        fis[2] = self.status;
        fis[3] = self.error;
        fis[4] = self.lba_low;
        fis[5] = self.lba_mid;
        fis[6] = self.lba_high;
        fis[7] = self.device;
        fis[8] = self.lba_31_24;
        fis[9] = self.lba_39_32;
        fis[10] = self.lba_47_40;
        fis[12] = self.count_low;
        fis[13] = self.count_high;
        fis
    }

    fn encode_pio_setup(&self, dir_in: bool, xfer_bytes: usize) -> [u8; 20] {
        let mut fis = [0u8; 20];
        fis[0] = 0x5F; // PIO Setup FIS
        fis[1] = if dir_in { 0x60 } else { 0x40 }; // D bit (5) + I bit (6)
        fis[2] = self.status;
        fis[3] = self.error;
        fis[4] = self.lba_low;
        fis[5] = self.lba_mid;
        fis[6] = self.lba_high;
        fis[7] = self.device;
        fis[8] = self.lba_31_24;
        fis[9] = self.lba_39_32;
        fis[10] = self.lba_47_40;
        fis[12] = self.count_low;
        fis[13] = self.count_high;
        fis[15] = self.status; // E_Status
        let tc = xfer_bytes.min(0xFFFF) as u16;
        fis[16..18].copy_from_slice(&tc.to_le_bytes());
        fis
    }
}

pub(super) enum CommandPlan {
    Complete {
        data: Vec<u8>,
        pio: bool,
        fis: D2hFis,
    },
    Read {
        offset: u64,
        xfer_len: usize,
        read_cap: u64,
        pio: bool,
        fis: D2hFis,
    },
    Write {
        offset: u64,
        xfer_len: usize,
        pio: bool,
        fis: D2hFis,
    },
    Flush {
        fis: D2hFis,
    },
    Trim {
        xfer_len: usize,
        total_sectors: u64,
        fis: D2hFis,
    },
    SoftReset {
        asserted: bool,
    },
}

struct AhciProgIf;
impl PciProgrammingInterface for AhciProgIf {
    fn get_register_value(&self) -> u8 {
        PROG_IF_AHCI
    }
}

/// 8-byte PCI Power Management capability (header written by `add_capability`, 6 body bytes here).
struct PmCap([u8; 6]);
impl PmCap {
    fn new() -> Self {
        // PMC = 0x0003 (version 3, D0/D3 only), PMCSR = 0x0000, PMCSR_BSE/Data = 0x0000.
        Self([0x03, 0x00, 0x00, 0x00, 0x00, 0x00])
    }
}
impl PciCapability for PmCap {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn id(&self) -> PciCapabilityId {
        PciCapabilityId::PowerManagement
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Dekker-style wake bell matching `virtio::Bell`.
#[derive(Default)]
struct Bell {
    rung: AtomicBool,
    sleeping: AtomicBool,
    lock: Mutex<()>,
    signal: Condvar,
}
impl Bell {
    fn ring(&self) {
        self.rung.store(true, SeqCst);
        if self.sleeping.load(SeqCst) {
            drop(lock(&self.lock));
            self.signal.notify_one();
        }
    }
    fn wait(&self, timeout: Duration) -> bool {
        if self.rung.swap(false, SeqCst) {
            return true;
        }
        let guard = lock(&self.lock);
        self.sleeping.store(true, SeqCst);
        let (guard, _) = self
            .signal
            .wait_timeout_while(guard, timeout, |_| !self.rung.load(SeqCst))
            .unwrap_or_else(|e| e.into_inner());
        self.sleeping.store(false, SeqCst);
        drop(guard);
        self.rung.swap(false, SeqCst)
    }
}

/// Per-port sticky sync error tracking matching `virtio::block::Sticky`.
struct StickyBackend {
    backend: Box<dyn DiskBackend>,
    sync_failed: Mutex<(bool, bool)>,
}

impl StickyBackend {
    fn new(backend: Box<dyn DiskBackend>) -> Self {
        Self {
            backend,
            sync_failed: Mutex::new((false, false)),
        }
    }

    fn read_clamped(&self, offset: u64, len: usize, read_cap: u64) -> std::io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let valid = read_cap.saturating_sub(offset).min(len as u64) as usize;
        if valid > 0 {
            read_exact_at(&*self.backend, &mut buf[..valid], offset)?;
        }
        Ok(buf)
    }

    fn write_all(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        write_exact_at(&*self.backend, data, offset)
    }

    fn sync(&self, full: bool) -> std::io::Result<()> {
        let mut failed = lock(&self.sync_failed);
        if failed.0 {
            if !std::mem::replace(&mut failed.1, true) {
                eprintln!("ahci: {STICKY_MSG}: every later sync of this launch fails");
            }
            return Err(std::io::Error::other(STICKY_MSG));
        }
        let result = self.backend.sync(full);
        failed.0 = result.is_err();
        result
    }

    fn discard(&self, ranges: &[(u64, u64)]) -> std::io::Result<()> {
        for &(offset, len) in ranges {
            self.backend.discard(offset, len)?;
        }
        Ok(())
    }
}

enum WorkerJob {
    Read {
        offset: u64,
        len: usize,
        read_cap: u64,
    },
    Write {
        offset: u64,
        data: Vec<u8>,
    },
    Flush(bool),
    Discard(Vec<(u64, u64)>),
}

struct WorkerTicket {
    port: usize,
    id: u64,
    backend: Arc<StickyBackend>,
    job: WorkerJob,
}

struct WorkerDone {
    port: usize,
    id: u64,
    result: std::result::Result<Vec<u8>, String>,
}

struct Board {
    running: Vec<(usize, Instant, &'static str, u64)>,
    finished: Vec<WorkerDone>,
    in_flight: usize,
    abandoned: bool,
    overran: bool,
    limit: Duration,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            running: Vec::new(),
            finished: Vec::new(),
            in_flight: 0,
            abandoned: false,
            overran: false,
            limit: CALL_LIMIT,
        }
    }
}

struct Pool {
    jobs: Option<SyncSender<WorkerTicket>>,
    board: Arc<Mutex<Board>>,
    workers: Vec<JoinHandle<()>>,
}

impl Pool {
    fn spawn(ports: usize, bell: Arc<Bell>, limit: Option<Duration>) -> Result<Self> {
        let (jobs, queue) = mpsc::sync_channel::<WorkerTicket>((ports * 2).max(16));
        let queue = Arc::new(Mutex::new(queue));
        let board = Arc::new(Mutex::new(Board {
            limit: limit.unwrap_or(CALL_LIMIT),
            ..Default::default()
        }));
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let (queue, board, bell) = (queue.clone(), board.clone(), bell.clone());
            let worker = std::thread::Builder::new()
                .name("natemu-ahci-disk".into())
                .spawn(move || work(&queue, &board, &bell))
                .map_err(|e| format!("ahci worker: {e}"))?;
            workers.push(worker);
        }
        Ok(Self {
            jobs: Some(jobs),
            board,
            workers,
        })
    }

    fn submit(&self, ticket: WorkerTicket) -> Result<()> {
        lock(&self.board).in_flight += 1;
        let res = self
            .jobs
            .as_ref()
            .ok_or_else(|| "closed ahci workers".to_string())
            .and_then(|tx| tx.try_send(ticket).map_err(|e| format!("ahci submission: {e}")));
        if res.is_err() {
            lock(&self.board).in_flight -= 1;
        }
        res
    }

    fn take(&self) -> Vec<WorkerDone> {
        std::mem::take(&mut lock(&self.board).finished)
    }

    fn stalled_call(&self) -> Option<String> {
        let b = lock(&self.board);
        let limit = b.limit;
        match b.running.iter().find(|c| c.1.elapsed() > limit) {
            Some((_, start, kind, offset)) => Some(format!(
                "{kind} at file offset {offset:#x}, running for {:.1?}",
                start.elapsed()
            )),
            None => b
                .overran
                .then(|| format!("a call that finished past the {limit:?} limit")),
        }
    }

    fn has_in_flight(&self) -> bool {
        lock(&self.board).in_flight > 0
    }

    fn abandon(&mut self) -> String {
        let stalled = self
            .stalled_call()
            .map_or(String::new(), |c| format!(" ({c})"));
        lock(&self.board).abandoned = true;
        self.jobs.take();
        self.workers.clear();
        format!(
            "ahci disk operation abandoned{stalled}: VM worker must terminate; file may have partial effects"
        )
    }

    fn finish(mut self) -> Result<()> {
        self.jobs.take();
        for worker in self.workers.drain(..) {
            worker.join().map_err(|_| "ahci worker panicked")?;
        }
        Ok(())
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.abandon();
        }
    }
}

fn execute_worker_job(
    backend: &StickyBackend,
    job: WorkerJob,
) -> std::result::Result<Vec<u8>, String> {
    match job {
        WorkerJob::Read {
            offset,
            len,
            read_cap,
        } => backend
            .read_clamped(offset, len, read_cap)
            .map_err(|e| e.to_string()),
        WorkerJob::Write { offset, data } => backend
            .write_all(offset, &data)
            .map(|()| Vec::new())
            .map_err(|e| e.to_string()),
        WorkerJob::Flush(full) => backend
            .sync(full)
            .map(|()| Vec::new())
            .map_err(|e| e.to_string()),
        WorkerJob::Discard(ranges) => backend
            .discard(&ranges)
            .map(|()| Vec::new())
            .map_err(|e| e.to_string()),
    }
}

fn work(queue: &Mutex<Receiver<WorkerTicket>>, shared: &Mutex<Board>, bell: &Bell) {
    loop {
        let ticket = {
            let rx = lock(queue);
            rx.recv()
        };
        let Ok(ticket) = ticket else { return };
        let start = {
            let mut b = lock(shared);
            if b.abandoned {
                b.in_flight -= 1;
                return;
            }
            let start = Instant::now();
            let (kind, offset) = match &ticket.job {
                WorkerJob::Read { offset, .. } => ("read", *offset),
                WorkerJob::Write { offset, .. } => ("write", *offset),
                WorkerJob::Flush(true) => ("full sync", 0),
                WorkerJob::Flush(false) => ("sync", 0),
                WorkerJob::Discard(r) => ("discard", r.first().map_or(0, |x| x.0)),
            };
            b.running.push((ticket.port, start, kind, offset));
            start
        };
        let result = execute_worker_job(&ticket.backend, ticket.job);
        let took = start.elapsed();
        {
            let mut b = lock(shared);
            b.overran |= took > b.limit;
            if took > SLOW_CALL
                && let Some((_, _, kind, offset)) = b.running.iter().find(|c| c.0 == ticket.port)
            {
                eprintln!(
                    "ahci: slow host disk: {kind} at file offset {offset:#x} took {took:.1?}"
                );
            }
            b.running.retain(|c| c.0 != ticket.port);
            b.finished.push(WorkerDone {
                port: ticket.port,
                id: ticket.id,
                result,
            });
            b.in_flight -= 1;
        }
        bell.ring();
    }
}

struct PortState {
    backend: Arc<StickyBackend>,
    capacity: u64,
    read_only: bool,
    discard: bool,
    id: [u8; 20],
    cdrom: bool,
    sense: atapi::Sense,

    px_clb: u32,
    px_clbu: u32,
    px_fb: u32,
    px_fbu: u32,
    px_is: u32,
    px_ie: u32,
    st: bool,
    pod: bool,
    fre: bool,
    atapi_cmd: bool,
    ccs: u8,
    px_tfd: u32,
    px_sig: u32,
    px_ssts: u32,
    px_sctl: u32,
    px_serr: u32,
    px_sact: u32,
    px_ci: u32,

    initial_fis_pending: bool,
    error_halted: bool,
    st_draining: bool,
    worker_in_flight: bool,
    copy_in_flight: bool,
    permit: Option<Arc<CopyPermit>>,
    epoch: u64,
}

impl PortState {
    fn new(spec: PortSpec) -> Self {
        let sig = if spec.cdrom { SIG_ATAPI } else { SIG_ATA };
        let read_only = spec.image.read_only || spec.cdrom;
        Self {
            backend: Arc::new(StickyBackend::new(spec.image.backend)),
            capacity: spec.image.capacity,
            read_only,
            discard: spec.image.discard && !read_only,
            id: spec.image.id,
            cdrom: spec.cdrom,
            sense: atapi::Sense::default(),
            px_clb: 0,
            px_clbu: 0,
            px_fb: 0,
            px_fbu: 0,
            px_is: 0,
            px_ie: 0,
            st: false,
            pod: true,
            fre: false,
            atapi_cmd: spec.cdrom,
            ccs: 0,
            px_tfd: u32::from(STS_DRDY | STS_DSC),
            px_sig: sig,
            px_ssts: SSTS_LINK_UP,
            px_sctl: 0,
            px_serr: 0,
            px_sact: 0,
            px_ci: 0,
            initial_fis_pending: true,
            error_halted: false,
            st_draining: false,
            worker_in_flight: false,
            copy_in_flight: false,
            permit: None,
            epoch: 0,
        }
    }

    fn signature(&self) -> u32 {
        if self.cdrom { SIG_ATAPI } else { SIG_ATA }
    }

    fn clb(&self) -> u64 {
        (u64::from(self.px_clbu) << 32) | u64::from(self.px_clb)
    }

    fn fb(&self) -> u64 {
        (u64::from(self.px_fbu) << 32) | u64::from(self.px_fb)
    }

    fn px_cmd(&self) -> u32 {
        let mut v = PXCMD_SUD;
        if self.st {
            v |= PXCMD_ST;
        }
        if self.pod {
            v |= PXCMD_POD;
        }
        if self.fre {
            v |= PXCMD_FRE;
        }
        if self.fre || self.active_io() {
            v |= PXCMD_FR;
        }
        if self.st || self.st_draining {
            v |= PXCMD_CR;
        }
        if self.atapi_cmd {
            v |= PXCMD_ATAPI;
        }
        v | (u32::from(self.ccs) << PXCMD_CCS_SHIFT)
    }

    fn reset_hba(&mut self) {
        self.sense = atapi::Sense::default();
        self.px_clb = 0;
        self.px_clbu = 0;
        self.px_fb = 0;
        self.px_fbu = 0;
        self.px_is = 0;
        self.px_ie = 0;
        self.st = false;
        self.pod = true;
        self.fre = false;
        self.atapi_cmd = self.cdrom;
        self.ccs = 0;
        self.px_tfd = u32::from(STS_DRDY | STS_DSC);
        self.px_sig = self.signature();
        self.px_ssts = SSTS_LINK_UP;
        self.px_sctl = 0;
        self.px_serr = 0;
        self.px_sact = 0;
        self.px_ci = 0;
        self.initial_fis_pending = true;
        self.error_halted = false;
        self.st_draining = false;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn active_io(&self) -> bool {
        self.worker_in_flight || self.copy_in_flight
    }
}

struct State {
    ghc: u32,
    ports: Vec<PortState>,
    quiescing: bool,
    quiesce_submitted: bool,
    drained: bool,
    drain_error: Option<String>,
    stopped: bool,
    busy: Option<Busy>,
}

impl State {
    fn hba_is(&self) -> u32 {
        let mut mask = 0u32;
        for (i, p) in self.ports.iter().enumerate() {
            if (p.px_is & p.px_ie) != 0 {
                mask |= 1 << i;
            }
        }
        mask
    }

    fn any_active_io(&self) -> bool {
        self.ports.iter().any(PortState::active_io)
    }

    fn retire_resets(&mut self) {
        for p in &mut self.ports {
            if p.st_draining && !p.active_io() {
                p.st_draining = false;
            }
        }
        if (self.ghc & GHC_HR != 0) && !self.any_active_io() {
            self.ghc = 0;
            for p in &mut self.ports {
                p.reset_hba();
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Copier<'a> {
    Vm {
        machine: &'a Machine,
        stops: &'a Stops,
    },
    #[cfg(test)]
    Test(&'a TestCopy<'a>),
}

#[cfg(test)]
type TestCopy<'a> = dyn Fn(&mut [Transfer<'_>], usize, &CopyPermit) -> Result<()> + Sync + 'a;

#[derive(Clone, Copy)]
struct Guest<'a> {
    backing: &'a Backing,
    copier: Copier<'a>,
}

impl Guest<'_> {
    fn copy_windowless(
        &self,
        transfers: &mut [Transfer<'_>],
        publish: usize,
        permit: &CopyPermit,
    ) -> Result<()> {
        match self.copier {
            Copier::Vm { machine, stops } => self.backing.copy_guest_windowless(
                machine,
                stops,
                COPY_TIMEOUT,
                transfers,
                publish,
                permit,
            ),
            #[cfg(test)]
            Copier::Test(f) => f(transfers, publish, permit),
        }
    }
}

enum PortExec {
    Idle,
    Reading {
        slot: u8,
        epoch: u64,
        prdt: Vec<(u64, usize)>,
        prdt_idx: usize,
        prdt_off: usize,
        file_offset: u64,
        remaining: usize,
        read_cap: u64,
        total_written: usize,
        chunk_spans: Vec<(u64, usize)>,
        pio: bool,
        fis: D2hFis,
    },
    Writing {
        slot: u8,
        epoch: u64,
        prdt: Vec<(u64, usize)>,
        prdt_idx: usize,
        prdt_off: usize,
        file_offset: u64,
        remaining: usize,
        total_written: usize,
        pio: bool,
        fis: D2hFis,
    },
    Finishing {
        slot: u8,
        epoch: u64,
        prdbc: u32,
        fis: D2hFis,
    },
}

/// Intel ICH9-style AHCI 1.3.1 PCI controller.
pub struct Ahci {
    config: Mutex<PciConfiguration>,
    bars: bus::Bars,
    irqs: Arc<Irqs>,
    gsi: usize,
    wire: u32,
    bus_master: AtomicBool,
    intx_disable: AtomicBool,
    irq_pending: AtomicBool,
    running: AtomicBool,
    wake: Arc<Bell>,
    state: Mutex<State>,
    #[cfg(test)]
    call_limit: Mutex<Option<Duration>>,
}

impl Ahci {
    /// Creates an AHCI controller exposing `ports` (`1..=32`) on PCI `slot` wired to `gsi`.
    pub fn new(ports: Vec<PortSpec>, irqs: Arc<Irqs>, gsi: usize, slot: u8) -> Result<Arc<Self>> {
        if !(1..=32).contains(&ports.len()) {
            return Err(format!(
                "ahci: port count {} must be in 1..=32",
                ports.len()
            ));
        }
        let mut config = PciConfiguration::new(
            VENDOR_INTEL,
            DEVICE_ICH9_AHCI,
            REVISION,
            PciClassCode::MassStorage,
            &PciMassStorageSubclass::SataController,
            Some(&AhciProgIf),
            PciHeaderType::Device,
            SUBSYSTEM_VENDOR,
            SUBSYSTEM_ID,
            None,
        );
        config
            .add_pci_bar(&PciBarConfiguration::new(
                usize::from(BAR_IDX),
                BAR_LEN,
                PciBarRegionType::Memory32BitRegion,
                PciBarPrefetchable::NotPrefetchable,
            ))
            .map_err(|e| format!("ahci BAR5: {e}"))?;
        config
            .add_capability(&PmCap::new())
            .map_err(|e| format!("ahci PM capability: {e}"))?;

        let state = State {
            ghc: 0,
            ports: ports.into_iter().map(PortState::new).collect(),
            quiescing: false,
            quiesce_submitted: false,
            drained: false,
            drain_error: None,
            stopped: false,
            busy: None,
        };
        Ok(Arc::new(Self {
            config: Mutex::new(config),
            bars: bus::Bars::new(&REQUESTS),
            irqs,
            gsi,
            wire: 1u32 << slot,
            bus_master: AtomicBool::new(false),
            intx_disable: AtomicBool::new(false),
            irq_pending: AtomicBool::new(false),
            running: AtomicBool::new(false),
            wake: Arc::new(Bell::default()),
            state: Mutex::new(state),
            #[cfg(test)]
            call_limit: Mutex::new(None),
        }))
    }

    /// Runs the AHCI owner thread until stopped, canceled, or quiesced.
    pub fn run(
        &self,
        backing: &Backing,
        machine: &Machine,
        stops: &Stops,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if self.running.swap(true, SeqCst) {
            return Err("ahci owner already started".into());
        }
        let guest = Guest {
            backing,
            copier: Copier::Vm { machine, stops },
        };
        let result = self.owner(guest, cancel);
        if result.is_err() {
            crate::owners::cancel_owners(cancel);
        }
        let mut s = lock(&self.state);
        s.stopped = !s.drained;
        for p in &mut s.ports {
            p.worker_in_flight = false;
            p.copy_in_flight = false;
            p.permit = None;
            p.st_draining = false;
        }
        self.update_busy(&mut s);
        self.drive_irq_locked(&s);
        result
    }

    /// Stops admission and cancels ungranted copy permits; caller must join `run()`.
    pub fn stop(&self) {
        let mut s = lock(&self.state);
        s.stopped = true;
        for p in &mut s.ports {
            p.epoch = p.epoch.wrapping_add(1);
            if let Some(permit) = &p.permit {
                permit.cancel();
            }
        }
        self.update_busy(&mut s);
        self.wake.ring();
    }

    fn update_busy(&self, s: &mut State) {
        let bme = self.bus_master.load(SeqCst);
        let active = !s.stopped
            && !s.drained
            && ((s.ghc & GHC_HR != 0)
                || s.quiescing
                || s.ports.iter().any(|p| {
                    (p.px_ci != 0 && p.st && !p.error_halted)
                        || p.worker_in_flight
                        || p.copy_in_flight
                        || p.st_draining
                        || (p.initial_fis_pending && p.fre && bme && !p.error_halted)
                }));
        match (active, s.busy.is_some()) {
            (true, false) => s.busy = Some(self.irqs.busy()),
            (false, true) => s.busy = None,
            _ => {}
        }
    }

    fn drive_irq_locked(&self, s: &State) {
        let pending = !s.stopped && !s.drained && (s.ghc & GHC_IE != 0) && s.hba_is() != 0;
        self.irq_pending.store(pending, SeqCst);
        let asserted = pending && !self.intx_disable.load(SeqCst);
        self.irqs.wired(self.gsi, self.wire, asserted);
    }

    fn read_reg32(&self, s: &State, offset: u64) -> u32 {
        if offset < PORT_BASE {
            return match offset {
                HBA_CAP => {
                    ((s.ports.len() as u32 - 1) & 0x1F)
                        | CAP_NCS_32
                        | CAP_SAM
                        | CAP_ISS_GEN3
                        | CAP_SCLO
                        | CAP_S64A
                }
                HBA_GHC => GHC_AE | (s.ghc & (GHC_IE | GHC_HR)),
                HBA_IS => s.hba_is(),
                HBA_PI => u32::MAX >> (32 - s.ports.len()),
                HBA_VS => 0x0001_0301,
                HBA_CAP2 => 0,
                _ => 0,
            };
        }
        let rel = offset - PORT_BASE;
        let port_idx = (rel / PORT_STRIDE) as usize;
        let Some(p) = s.ports.get(port_idx) else {
            return 0;
        };
        match rel % PORT_STRIDE {
            PORT_CLB => p.px_clb,
            PORT_CLBU => p.px_clbu,
            PORT_FB => p.px_fb,
            PORT_FBU => p.px_fbu,
            PORT_IS => p.px_is,
            PORT_IE => p.px_ie,
            PORT_CMD => p.px_cmd(),
            PORT_TFD => p.px_tfd,
            PORT_SIG => p.px_sig,
            PORT_SSTS => p.px_ssts,
            PORT_SCTL => p.px_sctl,
            PORT_SERR => p.px_serr,
            PORT_SACT => p.px_sact,
            PORT_CI => p.px_ci,
            _ => 0,
        }
    }

    fn write_reg32(&self, s: &mut State, offset: u64, val: u32) {
        if offset < PORT_BASE {
            match offset {
                HBA_GHC => {
                    if s.quiescing || s.stopped {
                        return;
                    }
                    if val & GHC_HR != 0 {
                        if s.ghc & GHC_HR == 0 {
                            s.ghc = GHC_HR;
                            for p in &mut s.ports {
                                p.st = false;
                                p.fre = false;
                                p.px_ci = 0;
                                p.px_sact = 0;
                                p.ccs = 0;
                                p.error_halted = false;
                                p.initial_fis_pending = false;
                                p.epoch = p.epoch.wrapping_add(1);
                                if let Some(permit) = &p.permit {
                                    permit.cancel();
                                }
                            }
                            s.retire_resets();
                        }
                    } else if s.ghc & GHC_HR == 0 {
                        s.ghc = (s.ghc & !GHC_IE) | (val & GHC_IE);
                    }
                }
                HBA_IS => {
                    // AHCI 1.3.1 §3.1.3: IS reflects (PxIS & PxIE) != 0, so RW1C cannot clear
                    // an interrupt while the underlying port condition remains asserted.
                    let _ = val;
                }
                _ => {}
            }
            return;
        }

        let rel = offset - PORT_BASE;
        let port_idx = (rel / PORT_STRIDE) as usize;
        let Some(p) = s.ports.get_mut(port_idx) else {
            return;
        };
        if s.ghc & GHC_HR != 0 {
            return;
        }
        match rel % PORT_STRIDE {
            PORT_CLB => p.px_clb = val & 0xFFFF_FC00,
            PORT_CLBU => p.px_clbu = val,
            PORT_FB => p.px_fb = val & 0xFFFF_FF00,
            PORT_FBU => p.px_fbu = val,
            PORT_IS => p.px_is &= !val,
            PORT_IE => p.px_ie = val,
            PORT_CMD => {
                p.pod = val & PXCMD_POD != 0;
                p.atapi_cmd = val & PXCMD_ATAPI != 0;
                if val & PXCMD_CLO != 0 {
                    p.px_tfd &= !u32::from(STS_BSY | STS_DRQ);
                }
                let want_fre = val & PXCMD_FRE != 0;
                if want_fre {
                    p.fre = true;
                } else if !p.st && !p.st_draining && p.fre {
                    p.fre = false;
                    p.epoch = p.epoch.wrapping_add(1);
                    if let Some(permit) = &p.permit {
                        permit.cancel();
                    }
                }
                let want_st = val & PXCMD_ST != 0;
                if want_st && !p.st {
                    if p.fre && !p.st_draining {
                        p.st = true;
                    }
                } else if !want_st && p.st {
                    p.st = false;
                    p.px_ci = 0;
                    p.px_sact = 0;
                    p.ccs = 0;
                    p.error_halted = false;
                    p.epoch = p.epoch.wrapping_add(1);
                    if let Some(permit) = &p.permit {
                        permit.cancel();
                    }
                    if p.active_io() {
                        p.st_draining = true;
                    }
                }
            }
            PORT_SCTL => {
                let prev_det = p.px_sctl & 0x0F;
                let next_det = val & 0x0F;
                p.px_sctl = val & 0x0FFF;
                match next_det {
                    1 => {
                        p.px_ssts = 0;
                        p.px_tfd = 0x7F;
                        p.px_sig = 0xFFFF_FFFF;
                        p.initial_fis_pending = false;
                        p.error_halted = false;
                        p.px_ci = 0;
                        p.px_sact = 0;
                        p.epoch = p.epoch.wrapping_add(1);
                        if let Some(permit) = &p.permit {
                            permit.cancel();
                        }
                    }
                    0 if matches!(prev_det, 1 | 4) => {
                        p.px_ssts = SSTS_LINK_UP;
                        p.px_serr |= SERR_DIAG_X | SERR_DIAG_N;
                        p.px_is |= PXIS_PCS;
                        p.px_tfd = u32::from(STS_DRDY | STS_DSC);
                        p.px_sig = p.signature();
                        p.sense = atapi::Sense::default();
                        p.initial_fis_pending = true;
                    }
                    4 => {
                        p.px_ssts = 0;
                        p.px_sig = 0xFFFF_FFFF;
                        p.initial_fis_pending = false;
                    }
                    _ => {}
                }
            }
            PORT_SERR => p.px_serr &= !val,
            PORT_SACT => {
                if p.st && !p.st_draining && !p.error_halted && !s.quiescing && !s.stopped {
                    p.px_sact |= val;
                }
            }
            PORT_CI => {
                if p.st && !p.st_draining && !p.error_halted && !s.quiescing && !s.stopped {
                    p.px_ci |= val;
                }
            }
            _ => {}
        }
    }

    fn copy_step(
        &self,
        guest: Guest<'_>,
        port_idx: usize,
        epoch: u64,
        transfers: &mut [Transfer<'_>],
        publish: usize,
    ) -> Result<bool> {
        let valid_ram = transfers.iter().all(|t| {
            let (gpa, len) = match t {
                Transfer::Read { gpa, bytes } => (*gpa, bytes.len()),
                Transfer::Write { gpa, bytes } => (*gpa, bytes.len()),
            };
            len == 0 || guest.backing.ram.range(gpa, len as u64).is_some()
        });
        let permit = Arc::new(CopyPermit::new());
        {
            let mut s = lock(&self.state);
            if s.stopped || (s.ghc & GHC_HR != 0) {
                return Ok(false);
            }
            let p = &mut s.ports[port_idx];
            if p.st_draining || p.epoch != epoch {
                return Ok(false);
            }
            if !valid_ram {
                p.px_is |= PXIS_HBFS | PXIS_TFES;
                p.error_halted = true;
                p.initial_fis_pending = false;
                p.px_ci = 0;
                self.update_busy(&mut s);
                self.drive_irq_locked(&s);
                return Ok(false);
            }
            p.copy_in_flight = true;
            p.permit = Some(permit.clone());
            self.update_busy(&mut s);
        }
        let res = guest.copy_windowless(transfers, publish, &permit);
        let mut s = lock(&self.state);
        let reset_overtook = {
            let p = &mut s.ports[port_idx];
            p.copy_in_flight = false;
            p.permit = None;
            p.st_draining || p.epoch != epoch
        } || s.stopped
            || (s.ghc & GHC_HR != 0);
        s.retire_resets();
        self.update_busy(&mut s);
        self.drive_irq_locked(&s);
        let granted = !permit.cancel();
        match res {
            Ok(()) => Ok(!reset_overtook),
            Err(e) => {
                if !granted && reset_overtook {
                    return Ok(false);
                }
                Err(e)
            }
        }
    }

    fn start_worker(&self, port_idx: usize, epoch: u64) -> Option<Arc<StickyBackend>> {
        let mut s = lock(&self.state);
        if s.stopped {
            return None;
        }
        let backend = {
            let p = &mut s.ports[port_idx];
            if p.epoch != epoch || p.st_draining {
                return None;
            }
            p.worker_in_flight = true;
            p.backend.clone()
        };
        self.update_busy(&mut s);
        Some(backend)
    }

    fn post_initial_fis(&self, guest: Guest<'_>, port_idx: usize) -> Result<()> {
        let (fb, cdrom, epoch) = {
            let s = lock(&self.state);
            let p = &s.ports[port_idx];
            (p.fb(), p.cdrom, p.epoch)
        };
        let fis = D2hFis::initial(cdrom).encode_d2h();
        let mut xfers = [Transfer::Write {
            gpa: fb + 0x40,
            bytes: &fis,
        }];
        if !self.copy_step(guest, port_idx, epoch, &mut xfers, 0)? {
            return Ok(());
        }
        let mut s = lock(&self.state);
        if !s.stopped && (s.ghc & GHC_HR == 0) {
            let updated = {
                let p = &mut s.ports[port_idx];
                if p.fre && !p.st_draining && p.epoch == epoch {
                    p.initial_fis_pending = false;
                    p.px_is |= PXIS_DHRS;
                    true
                } else {
                    false
                }
            };
            if updated {
                self.update_busy(&mut s);
                self.drive_irq_locked(&s);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_slot(
        &self,
        guest: Guest<'_>,
        port_idx: usize,
        slot: u8,
        epoch: u64,
        clb: u64,
        fb: u64,
        body_writes: &[(u64, &[u8])],
        prdbc: u32,
        pio: bool,
        dir_in: bool,
        fis: D2hFis,
    ) -> Result<()> {
        let pio_fis = fis.encode_pio_setup(dir_in, prdbc as usize);
        let d2h_fis = fis.encode_d2h();
        let prdbc_bytes = prdbc.to_le_bytes();

        let mut xfers = Vec::with_capacity(body_writes.len() + 3);
        for &(gpa, bytes) in body_writes {
            xfers.push(Transfer::Write { gpa, bytes });
        }
        let publish = xfers.len();
        if pio && prdbc > 0 {
            xfers.push(Transfer::Write {
                gpa: fb + 0x20,
                bytes: &pio_fis,
            });
        }
        xfers.push(Transfer::Write {
            gpa: fb + 0x40,
            bytes: &d2h_fis,
        });
        xfers.push(Transfer::Write {
            gpa: clb + u64::from(slot) * 32 + 4,
            bytes: &prdbc_bytes,
        });

        if !self.copy_step(guest, port_idx, epoch, &mut xfers, publish)? {
            return Ok(());
        }

        let mut s = lock(&self.state);
        if s.stopped || (s.ghc & GHC_HR != 0) {
            return Ok(());
        }
        let updated = {
            let p = &mut s.ports[port_idx];
            if p.st_draining || p.epoch != epoch {
                false
            } else {
                p.px_ci &= !(1u32 << slot);
                p.px_tfd = (u32::from(fis.error) << 8) | u32::from(fis.status);
                p.px_is |= PXIS_DHRS;
                if pio && prdbc > 0 {
                    p.px_is |= PXIS_PSS;
                }
                if fis.status & (STS_ERR | STS_DF) != 0 {
                    p.px_is |= PXIS_TFES;
                    p.error_halted = true;
                }
                true
            }
        };
        if updated {
            self.update_busy(&mut s);
            self.drive_irq_locked(&s);
        }
        Ok(())
    }

    fn read_prdt(
        &self,
        guest: Guest<'_>,
        port_idx: usize,
        epoch: u64,
        ctba: u64,
        prdtl: u16,
    ) -> Result<Option<([u8; 64], [u8; 16], Vec<(u64, usize)>)>> {
        let mut hdr = [0u8; 128];
        let prdt_bytes = usize::from(prdtl) * 16;
        let mut prdt_raw = vec![0u8; prdt_bytes];
        if 128 + prdt_bytes <= MAX_BYTES {
            let mut xfers = if prdt_bytes > 0 {
                vec![
                    Transfer::Read {
                        gpa: ctba,
                        bytes: &mut hdr,
                    },
                    Transfer::Read {
                        gpa: ctba + 128,
                        bytes: &mut prdt_raw,
                    },
                ]
            } else {
                vec![Transfer::Read {
                    gpa: ctba,
                    bytes: &mut hdr,
                }]
            };
            let publish = xfers.len();
            if !self.copy_step(guest, port_idx, epoch, &mut xfers, publish)? {
                return Ok(None);
            }
        } else {
            let mut xfers = [Transfer::Read {
                gpa: ctba,
                bytes: &mut hdr,
            }];
            if !self.copy_step(guest, port_idx, epoch, &mut xfers, 1)? {
                return Ok(None);
            }
            let mut off = 0;
            while off < prdt_bytes {
                let take = (prdt_bytes - off).min(MAX_BYTES);
                let mut xfers = [Transfer::Read {
                    gpa: ctba + 128 + off as u64,
                    bytes: &mut prdt_raw[off..off + take],
                }];
                if !self.copy_step(guest, port_idx, epoch, &mut xfers, 1)? {
                    return Ok(None);
                }
                off += take;
            }
        }

        let cfis: [u8; 64] = hdr[0..64].try_into().unwrap();
        let acmd: [u8; 16] = hdr[64..80].try_into().unwrap();
        let mut prdt = Vec::with_capacity(usize::from(prdtl));
        for entry in prdt_raw.chunks_exact(16) {
            let dba = u64::from_le_bytes(entry[0..8].try_into().unwrap()) & !1;
            let dbc = u32::from_le_bytes(entry[12..16].try_into().unwrap());
            let len = ((dbc & 0x003F_FFFF) + 1) as usize;
            prdt.push((dba, len));
        }
        Ok(Some((cfis, acmd, prdt)))
    }

    fn write_intermediate_chunk(
        &self,
        guest: Guest<'_>,
        port_idx: usize,
        epoch: u64,
        spans: &[(u64, usize)],
        data: &[u8],
    ) -> Result<bool> {
        let mut off = 0usize;
        let mut xfers = Vec::with_capacity(spans.len() + 1);
        for &(gpa, len) in spans {
            xfers.push(Transfer::Write {
                gpa,
                bytes: &data[off..off + len],
            });
            off += len;
        }
        let publish = xfers.len();
        // 1-byte read publication guarantees 50 ms drain deadline triggers a full window before next chunk.
        let mut settled = [0u8; 1];
        if let Some(&(first_gpa, _)) = spans.first() {
            xfers.push(Transfer::Read {
                gpa: first_gpa,
                bytes: &mut settled,
            });
        }
        self.copy_step(guest, port_idx, epoch, &mut xfers, publish)
    }

    fn read_guest_spans(
        &self,
        guest: Guest<'_>,
        port_idx: usize,
        epoch: u64,
        spans: &[(u64, usize)],
    ) -> Result<Option<Vec<u8>>> {
        let total: usize = spans.iter().map(|s| s.1).sum();
        let mut buf = vec![0u8; total];
        let mut rest = &mut buf[..];
        let mut xfers = Vec::with_capacity(spans.len());
        for &(_, len) in spans {
            let (now, later) = rest.split_at_mut(len);
            rest = later;
            xfers.push((now, len));
        }
        let mut transfers: Vec<Transfer<'_>> = spans
            .iter()
            .zip(xfers)
            .map(|(&(gpa, _), (slice, _))| Transfer::Read { gpa, bytes: slice })
            .collect();
        let publish = transfers.len();
        if !self.copy_step(guest, port_idx, epoch, &mut transfers, publish)? {
            return Ok(None);
        }
        Ok(Some(buf))
    }

    fn start_port_slot(
        &self,
        guest: Guest<'_>,
        pool: &Pool,
        port_idx: usize,
        exec: &mut PortExec,
    ) -> Result<()> {
        let (slot, epoch, clb, fb, cdrom, capacity, read_only, discard, id) = {
            let mut s = lock(&self.state);
            if s.quiescing || s.stopped {
                return Ok(());
            }
            let p = &mut s.ports[port_idx];
            if !p.st || p.st_draining || p.error_halted || p.px_ci == 0 {
                return Ok(());
            }
            let start = usize::from(p.ccs);
            let Some(slot) = (0..32)
                .map(|i| (start + i) % 32)
                .find(|&slot| (p.px_ci >> slot) & 1 != 0)
            else {
                return Ok(());
            };
            p.ccs = slot as u8;
            (
                slot as u8,
                p.epoch,
                p.clb(),
                p.fb(),
                p.cdrom,
                p.capacity,
                p.read_only,
                p.discard,
                p.id,
            )
        };

        let mut cmd_hdr = [0u8; 32];
        let mut xfers = [Transfer::Read {
            gpa: clb + u64::from(slot) * 32,
            bytes: &mut cmd_hdr,
        }];
        if !self.copy_step(guest, port_idx, epoch, &mut xfers, 1)? {
            return Ok(());
        }

        let flags = u16::from_le_bytes([cmd_hdr[0], cmd_hdr[1]]);
        let prdtl = u16::from_le_bytes([cmd_hdr[2], cmd_hdr[3]]);
        let ctba = u64::from_le_bytes(cmd_hdr[8..16].try_into().unwrap()) & !0x7F;
        let _is_atapi = flags & (1 << 5) != 0;

        let Some((cfis, acmd, prdt)) = self.read_prdt(guest, port_idx, epoch, ctba, prdtl)? else {
            return Ok(());
        };
        let prdt_bytes: usize = prdt.iter().map(|s| s.1).sum();

        let plan = if cfis[0] != 0x27 {
            CommandPlan::Complete {
                data: Vec::new(),
                pio: false,
                fis: D2hFis::error(0x04),
            }
        } else if cfis[1] & 0x80 == 0 {
            CommandPlan::SoftReset {
                asserted: cfis[15] & 0x04 != 0,
            }
        } else if cdrom {
            let mut s = lock(&self.state);
            let p = &mut s.ports[port_idx];
            if p.epoch != epoch {
                return Ok(());
            }
            atapi::decode(&cfis, &acmd, prdt_bytes, capacity, &id, &mut p.sense)
        } else {
            ata::decode(&cfis, prdt_bytes, capacity, read_only, discard, &id)
        };

        match plan {
            CommandPlan::SoftReset { asserted } => {
                if asserted {
                    let mut s = lock(&self.state);
                    if !s.stopped {
                        let updated = {
                            let p = &mut s.ports[port_idx];
                            if p.epoch == epoch && !p.st_draining {
                                p.px_tfd = u32::from(STS_BSY);
                                p.px_ci &= !(1u32 << slot);
                                true
                            } else {
                                false
                            }
                        };
                        if updated {
                            self.update_busy(&mut s);
                        }
                    }
                    return Ok(());
                }
                let mut s = lock(&self.state);
                if s.stopped {
                    return Ok(());
                }
                let p = &mut s.ports[port_idx];
                if p.epoch != epoch || p.st_draining {
                    return Ok(());
                }
                p.error_halted = false;
                p.sense = atapi::Sense::default();
                p.px_sig = p.signature();
                drop(s);
                self.finish_slot(
                    guest,
                    port_idx,
                    slot,
                    epoch,
                    clb,
                    fb,
                    &[],
                    0,
                    false,
                    true,
                    D2hFis::initial(cdrom),
                )?;
            }
            CommandPlan::Complete { data, pio, fis } => {
                let total = data.len().min(prdt_bytes);
                if total == 0 {
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        0,
                        false,
                        true,
                        fis,
                    )?;
                    return Ok(());
                }
                let mut idx = 0usize;
                let mut off = 0usize;
                let mut sent = 0usize;
                while sent < total {
                    let take = (total - sent).min(CHUNK_BYTES);
                    let spans = next_prdt_chunk(&prdt, &mut idx, &mut off, take, CHUNK_SPANS);
                    let chunk_len: usize = spans.iter().map(|s| s.1).sum();
                    if chunk_len == 0 {
                        break;
                    }
                    let slice = &data[sent..sent + chunk_len];
                    if sent + chunk_len >= total {
                        let mut pos = 0usize;
                        let body: Vec<(u64, &[u8])> = spans
                            .iter()
                            .map(|&(gpa, len)| {
                                let part = &slice[pos..pos + len];
                                pos += len;
                                (gpa, part)
                            })
                            .collect();
                        self.finish_slot(
                            guest,
                            port_idx,
                            slot,
                            epoch,
                            clb,
                            fb,
                            &body,
                            total as u32,
                            pio,
                            true,
                            fis,
                        )?;
                        break;
                    } else if !self
                        .write_intermediate_chunk(guest, port_idx, epoch, &spans, slice)?
                    {
                        break;
                    }
                    sent += chunk_len;
                }
            }
            CommandPlan::Read {
                offset,
                xfer_len,
                read_cap,
                pio,
                fis,
            } => {
                let mut prdt_idx = 0usize;
                let mut prdt_off = 0usize;
                let take = xfer_len.min(CHUNK_BYTES);
                let chunk_spans =
                    next_prdt_chunk(&prdt, &mut prdt_idx, &mut prdt_off, take, CHUNK_SPANS);
                let chunk_len: usize = chunk_spans.iter().map(|s| s.1).sum();
                let Some(backend) = self.start_worker(port_idx, epoch) else {
                    return Ok(());
                };
                pool.submit(WorkerTicket {
                    port: port_idx,
                    id: epoch,
                    backend,
                    job: WorkerJob::Read {
                        offset,
                        len: chunk_len,
                        read_cap,
                    },
                })?;
                *exec = PortExec::Reading {
                    slot,
                    epoch,
                    prdt,
                    prdt_idx,
                    prdt_off,
                    file_offset: offset + chunk_len as u64,
                    remaining: xfer_len - chunk_len,
                    read_cap,
                    total_written: chunk_len,
                    chunk_spans,
                    pio,
                    fis,
                };
            }
            CommandPlan::Write {
                offset,
                xfer_len,
                pio,
                fis,
            } => {
                let mut prdt_idx = 0usize;
                let mut prdt_off = 0usize;
                let take = xfer_len.min(CHUNK_BYTES);
                let chunk_spans =
                    next_prdt_chunk(&prdt, &mut prdt_idx, &mut prdt_off, take, CHUNK_SPANS);
                let Some(data) = self.read_guest_spans(guest, port_idx, epoch, &chunk_spans)?
                else {
                    return Ok(());
                };
                let chunk_len = data.len();
                let Some(backend) = self.start_worker(port_idx, epoch) else {
                    return Ok(());
                };
                pool.submit(WorkerTicket {
                    port: port_idx,
                    id: epoch,
                    backend,
                    job: WorkerJob::Write { offset, data },
                })?;
                *exec = PortExec::Writing {
                    slot,
                    epoch,
                    prdt,
                    prdt_idx,
                    prdt_off,
                    file_offset: offset + chunk_len as u64,
                    remaining: xfer_len - chunk_len,
                    total_written: chunk_len,
                    pio,
                    fis,
                };
            }
            CommandPlan::Flush { fis } => {
                let Some(backend) = self.start_worker(port_idx, epoch) else {
                    return Ok(());
                };
                pool.submit(WorkerTicket {
                    port: port_idx,
                    id: epoch,
                    backend,
                    job: WorkerJob::Flush(false),
                })?;
                *exec = PortExec::Finishing {
                    slot,
                    epoch,
                    prdbc: 0,
                    fis,
                };
            }
            CommandPlan::Trim {
                xfer_len,
                total_sectors,
                fis,
            } => {
                if xfer_len == 0 {
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        0,
                        false,
                        false,
                        fis,
                    )?;
                    return Ok(());
                }
                let mut idx = 0;
                let mut off = 0;
                let mut payload = Vec::with_capacity(xfer_len);
                while payload.len() < xfer_len {
                    let take = (xfer_len - payload.len()).min(CHUNK_BYTES);
                    let spans = next_prdt_chunk(&prdt, &mut idx, &mut off, take, CHUNK_SPANS);
                    if spans.is_empty() {
                        break;
                    }
                    let Some(part) = self.read_guest_spans(guest, port_idx, epoch, &spans)? else {
                        return Ok(());
                    };
                    payload.extend_from_slice(&part);
                }
                let Ok(ranges) = ata::parse_trim_ranges(&payload, total_sectors) else {
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        0,
                        false,
                        false,
                        D2hFis::error(0x04),
                    )?;
                    return Ok(());
                };
                if ranges.is_empty() {
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        xfer_len as u32,
                        false,
                        false,
                        fis,
                    )?;
                    return Ok(());
                }
                let Some(backend) = self.start_worker(port_idx, epoch) else {
                    return Ok(());
                };
                pool.submit(WorkerTicket {
                    port: port_idx,
                    id: epoch,
                    backend,
                    job: WorkerJob::Discard(ranges),
                })?;
                *exec = PortExec::Finishing {
                    slot,
                    epoch,
                    prdbc: xfer_len as u32,
                    fis,
                };
            }
        }
        Ok(())
    }

    fn handle_worker_done(
        &self,
        guest: Guest<'_>,
        pool: &Pool,
        done: WorkerDone,
        execs: &mut [PortExec],
    ) -> Result<()> {
        let port_idx = done.port;
        let (stale, clb, fb, quiesce_sync) = {
            let mut s = lock(&self.state);
            let is_quiesce = s.quiesce_submitted && done.id == u64::MAX;
            let (port_stale, clb, fb) = {
                let p = &mut s.ports[port_idx];
                p.worker_in_flight = false;
                (p.st_draining || p.epoch != done.id, p.clb(), p.fb())
            };
            s.retire_resets();
            self.update_busy(&mut s);
            self.drive_irq_locked(&s);
            let stale = !is_quiesce && (s.stopped || (s.ghc & GHC_HR != 0) || port_stale);
            (stale, clb, fb, is_quiesce)
        };
        if quiesce_sync {
            if let Err(err) = done.result {
                let mut s = lock(&self.state);
                s.drain_error.get_or_insert(err);
            }
            return Ok(());
        }
        if stale {
            execs[port_idx] = PortExec::Idle;
            return Ok(());
        }

        let current = std::mem::replace(&mut execs[port_idx], PortExec::Idle);
        match current {
            PortExec::Idle => {}
            PortExec::Reading {
                slot,
                epoch,
                prdt,
                mut prdt_idx,
                mut prdt_off,
                file_offset,
                remaining,
                read_cap,
                total_written,
                chunk_spans,
                pio,
                fis,
            } => match done.result {
                Err(_) => {
                    let prev_written =
                        total_written - chunk_spans.iter().map(|s| s.1).sum::<usize>();
                    let fis = {
                        let mut s = lock(&self.state);
                        if s.stopped || (s.ghc & GHC_HR != 0) {
                            execs[port_idx] = PortExec::Idle;
                            return Ok(());
                        }
                        let p = &mut s.ports[port_idx];
                        if p.st_draining || p.epoch != epoch {
                            execs[port_idx] = PortExec::Idle;
                            return Ok(());
                        }
                        if p.cdrom {
                            atapi::medium_error(&mut p.sense)
                        } else {
                            D2hFis::error(0x04)
                        }
                    };
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        prev_written as u32,
                        false,
                        true,
                        fis,
                    )?;
                }
                Ok(data) => {
                    if remaining == 0 {
                        let mut pos = 0usize;
                        let body: Vec<(u64, &[u8])> = chunk_spans
                            .iter()
                            .map(|&(gpa, len)| {
                                let part = &data[pos..pos + len];
                                pos += len;
                                (gpa, part)
                            })
                            .collect();
                        self.finish_slot(
                            guest,
                            port_idx,
                            slot,
                            epoch,
                            clb,
                            fb,
                            &body,
                            total_written as u32,
                            pio,
                            true,
                            fis,
                        )?;
                    } else if self.write_intermediate_chunk(
                        guest,
                        port_idx,
                        epoch,
                        &chunk_spans,
                        &data,
                    )? {
                        let take = remaining.min(CHUNK_BYTES);
                        let next_spans =
                            next_prdt_chunk(&prdt, &mut prdt_idx, &mut prdt_off, take, CHUNK_SPANS);
                        let next_len: usize = next_spans.iter().map(|s| s.1).sum();
                        let Some(backend) = self.start_worker(port_idx, epoch) else {
                            return Ok(());
                        };
                        pool.submit(WorkerTicket {
                            port: port_idx,
                            id: epoch,
                            backend,
                            job: WorkerJob::Read {
                                offset: file_offset,
                                len: next_len,
                                read_cap,
                            },
                        })?;
                        execs[port_idx] = PortExec::Reading {
                            slot,
                            epoch,
                            prdt,
                            prdt_idx,
                            prdt_off,
                            file_offset: file_offset + next_len as u64,
                            remaining: remaining - next_len,
                            read_cap,
                            total_written: total_written + next_len,
                            chunk_spans: next_spans,
                            pio,
                            fis,
                        };
                    }
                }
            },
            PortExec::Writing {
                slot,
                epoch,
                prdt,
                mut prdt_idx,
                mut prdt_off,
                file_offset,
                remaining,
                total_written,
                pio,
                fis,
            } => match done.result {
                Err(_) => {
                    self.finish_slot(
                        guest,
                        port_idx,
                        slot,
                        epoch,
                        clb,
                        fb,
                        &[],
                        0,
                        false,
                        false,
                        D2hFis::error(0x04),
                    )?;
                }
                Ok(_) => {
                    if remaining == 0 {
                        self.finish_slot(
                            guest,
                            port_idx,
                            slot,
                            epoch,
                            clb,
                            fb,
                            &[],
                            total_written as u32,
                            pio,
                            false,
                            fis,
                        )?;
                    } else {
                        let take = remaining.min(CHUNK_BYTES);
                        let next_spans =
                            next_prdt_chunk(&prdt, &mut prdt_idx, &mut prdt_off, take, CHUNK_SPANS);
                        if let Some(data) =
                            self.read_guest_spans(guest, port_idx, epoch, &next_spans)?
                        {
                            let next_len = data.len();
                            let Some(backend) = self.start_worker(port_idx, epoch) else {
                                return Ok(());
                            };
                            pool.submit(WorkerTicket {
                                port: port_idx,
                                id: epoch,
                                backend,
                                job: WorkerJob::Write {
                                    offset: file_offset,
                                    data,
                                },
                            })?;
                            execs[port_idx] = PortExec::Writing {
                                slot,
                                epoch,
                                prdt,
                                prdt_idx,
                                prdt_off,
                                file_offset: file_offset + next_len as u64,
                                remaining: remaining - next_len,
                                total_written: total_written + next_len,
                                pio,
                                fis,
                            };
                        }
                    }
                }
            },
            PortExec::Finishing {
                slot,
                epoch,
                prdbc,
                fis,
            } => {
                let final_fis = match done.result {
                    Ok(_) => fis,
                    Err(_) => D2hFis::error(0x04),
                };
                self.finish_slot(
                    guest,
                    port_idx,
                    slot,
                    epoch,
                    clb,
                    fb,
                    &[],
                    prdbc,
                    false,
                    false,
                    final_fis,
                )?;
            }
        }
        Ok(())
    }

    fn owner(&self, guest: Guest<'_>, cancel: &AtomicBool) -> Result<()> {
        let port_count = lock(&self.state).ports.len();
        #[cfg(test)]
        let limit = *lock(&self.call_limit);
        #[cfg(not(test))]
        let limit = None;
        let mut pool = Pool::spawn(port_count, self.wake.clone(), limit)?;
        let mut execs: Vec<PortExec> = (0..port_count).map(|_| PortExec::Idle).collect();
        let watch_tick = limit.unwrap_or(CALL_LIMIT) / 10;

        loop {
            if pool.stalled_call().is_some() {
                return Err(pool.abandon());
            }

            let (stopped, quiescing, quiesce_submitted, drain_err) = {
                let s = lock(&self.state);
                (
                    s.stopped || cancel.load(SeqCst),
                    s.quiescing,
                    s.quiesce_submitted,
                    s.drain_error.clone(),
                )
            };
            if stopped {
                return if pool.has_in_flight() {
                    Err(pool.abandon())
                } else {
                    pool.finish()
                };
            }

            // 1. Drain completed worker jobs first.
            for done in pool.take() {
                if let Err(e) = self.handle_worker_done(guest, &pool, done, &mut execs) {
                    pool.abandon();
                    return Err(e);
                }
            }

            // 2. Check quiesce drain state.
            if quiescing {
                if let Some(err) = drain_err {
                    pool.abandon();
                    return Err(err);
                }
                let any_active = lock(&self.state).any_active_io();
                if !any_active {
                    if !quiesce_submitted {
                        let tickets: Vec<WorkerTicket> = {
                            let mut s = lock(&self.state);
                            s.quiesce_submitted = true;
                            s.ports
                                .iter_mut()
                                .enumerate()
                                .filter(|(_, p)| !p.read_only)
                                .map(|(i, p)| {
                                    p.worker_in_flight = true;
                                    WorkerTicket {
                                        port: i,
                                        id: u64::MAX,
                                        backend: p.backend.clone(),
                                        job: WorkerJob::Flush(true),
                                    }
                                })
                                .collect()
                        };
                        if tickets.is_empty() {
                            let mut s = lock(&self.state);
                            s.drained = true;
                            self.update_busy(&mut s);
                            self.drive_irq_locked(&s);
                            return pool.finish();
                        }
                        for t in tickets {
                            pool.submit(t)?;
                        }
                        continue;
                    } else {
                        let mut s = lock(&self.state);
                        if let Some(err) = s.drain_error.clone() {
                            drop(s);
                            let _ = pool.finish();
                            return Err(err);
                        }
                        s.drained = true;
                        self.update_busy(&mut s);
                        self.drive_irq_locked(&s);
                        return pool.finish();
                    }
                }
                self.wake.wait(watch_tick);
                continue;
            }

            // 3. Deliver Initial D2H FIS and start idle ports if Bus Master is enabled.
            let mut did_work = false;
            if self.bus_master.load(SeqCst) {
                for p_idx in 0..port_count {
                    let (need_init, need_slot) = {
                        let s = lock(&self.state);
                        let p = &s.ports[p_idx];
                        let init = p.initial_fis_pending
                            && p.fre
                            && !p.st_draining
                            && !p.error_halted
                            && (s.ghc & GHC_HR == 0);
                        let slot = matches!(execs[p_idx], PortExec::Idle)
                            && !init
                            && p.st
                            && !p.st_draining
                            && !p.error_halted
                            && p.px_ci != 0
                            && (s.ghc & GHC_HR == 0);
                        (init, slot)
                    };
                    if need_init {
                        did_work = true;
                        if let Err(e) = self.post_initial_fis(guest, p_idx) {
                            pool.abandon();
                            return Err(e);
                        }
                    } else if need_slot {
                        did_work = true;
                        if let Err(e) = self.start_port_slot(guest, &pool, p_idx, &mut execs[p_idx])
                        {
                            pool.abandon();
                            return Err(e);
                        }
                    }
                }
            }

            if !did_work {
                self.wake.wait(watch_tick);
            }
        }
    }
}

impl bus::Function for Ahci {
    fn config_read(&self, reg_idx: usize) -> u32 {
        let value = lock(&self.config).read_reg(reg_idx);
        match reg_idx {
            // PCI 3.0 §6.2.3: Status.Interrupt Status mirrors raw pending interrupt regardless of INTX_DISABLE.
            1 if self.irq_pending.load(SeqCst) => value | PCI_INTERRUPT_STATUS,
            15 => value | PCI_INTA,
            _ => value,
        }
    }

    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let became_master = {
            let mut config = lock(&self.config);
            let _ = config.write_config_register(reg_idx, offset, data);
            self.bars.publish(&config);
            let cmd = config.command();
            let master = cmd & PCI_BUS_MASTER != 0;
            self.intx_disable.store(cmd & PCI_INTX_DISABLE != 0, SeqCst);
            !self.bus_master.swap(master, SeqCst) && master
        };
        let mut s = lock(&self.state);
        if became_master {
            self.update_busy(&mut s);
            self.wake.ring();
        }
        self.drive_irq_locked(&s);
    }

    fn bars(&self) -> [Option<bus::Bar>; bus::BARS] {
        self.bars.get()
    }

    fn bar_requests(&self) -> Vec<(u8, bus::BarKind, u64)> {
        REQUESTS.to_vec()
    }

    fn assign(&self, index: u8, base: u64) {
        self.bars.assign(&mut lock(&self.config), index, base);
    }

    fn bar_access(
        &self,
        _vcpu: usize,
        bar: u8,
        offset: u64,
        size: u64,
        value: Option<u64>,
    ) -> Access {
        if bar != BAR_IDX || offset >= BAR_LEN {
            return Access::Completed(0);
        }
        match value {
            None => {
                if !matches!(size, 1 | 2 | 4 | 8) || offset % size != 0 {
                    return Access::Completed(0);
                }
                let s = lock(&self.state);
                let out = if size == 8 {
                    let lo = self.read_reg32(&s, offset);
                    let hi = self.read_reg32(&s, offset + 4);
                    (u64::from(hi) << 32) | u64::from(lo)
                } else {
                    let word = self.read_reg32(&s, offset & !3);
                    (u64::from(word) >> ((offset & 3) * 8)) & mask(size)
                };
                Access::Completed(out)
            }
            Some(val) => {
                if !matches!(size, 4 | 8) || offset % size != 0 {
                    return Access::Completed(0);
                }
                let mut s = lock(&self.state);
                if size == 8 {
                    self.write_reg32(&mut s, offset, val as u32);
                    self.write_reg32(&mut s, offset + 4, (val >> 32) as u32);
                } else {
                    self.write_reg32(&mut s, offset, val as u32);
                }
                s.retire_resets();
                self.update_busy(&mut s);
                self.drive_irq_locked(&s);
                self.wake.ring();
                Access::Completed(0)
            }
        }
    }

    fn bar_poll(&self, _vcpu: usize, _bar: u8, _token: u64) -> Access {
        Access::Refused
    }

    fn quiesce(&self) -> Result<bool> {
        let mut s = lock(&self.state);
        if let Some(err) = &s.drain_error {
            return Err(err.clone());
        }
        s.quiescing = true;
        self.update_busy(&mut s);
        self.wake.ring();
        Ok(s.drained)
    }
}

fn next_prdt_chunk(
    prdt: &[(u64, usize)],
    idx: &mut usize,
    off: &mut usize,
    max_bytes: usize,
    max_spans: usize,
) -> Vec<(u64, usize)> {
    let mut out = Vec::new();
    let mut bytes = 0usize;
    while *idx < prdt.len() && bytes < max_bytes && out.len() < max_spans {
        let (gpa, len) = prdt[*idx];
        let avail = len - *off;
        if avail == 0 {
            *idx += 1;
            *off = 0;
            continue;
        }
        let take = avail.min(max_bytes - bytes);
        out.push((gpa + *off as u64, take));
        *off += take;
        bytes += take;
        if *off == len {
            *idx += 1;
            *off = 0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Devices;
    use crate::execution::io::tests as io;
    use crate::memory::Memory;
    use crate::pci::Function;
    use crate::uart::Uart;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct MemBackend {
        data: Mutex<Vec<u8>>,
        syncs: AtomicUsize,
        full_syncs: AtomicUsize,
        read_calls: AtomicUsize,
        discards: Mutex<Vec<(u64, u64)>>,
        hold_sync: Mutex<bool>,
        sync_cv: Condvar,
        hold_read: Mutex<bool>,
        read_cv: Condvar,
        fail_read: AtomicBool,
        fail_sync: AtomicBool,
    }

    impl MemBackend {
        fn new(bytes: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                data: Mutex::new(bytes),
                ..Default::default()
            })
        }
        fn hold_sync(&self, on: bool) {
            *lock(&self.hold_sync) = on;
            self.sync_cv.notify_all();
        }
        fn hold_read(&self, on: bool) {
            *lock(&self.hold_read) = on;
            self.read_cv.notify_all();
        }
    }

    struct BackendHandle(Arc<MemBackend>);
    impl DiskBackend for BackendHandle {
        fn read(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.0.read_calls.fetch_add(1, SeqCst);
            let held = lock(&self.0.hold_read);
            drop(self.0.read_cv.wait_while(held, |h| *h).unwrap());
            if self.0.fail_read.load(SeqCst) {
                return Err(std::io::Error::other("injected read error"));
            }
            let data = lock(&self.0.data);
            let off = offset as usize;
            if off >= data.len() {
                return Ok(0);
            }
            let n = buf.len().min(data.len() - off);
            buf[..n].copy_from_slice(&data[off..off + n]);
            Ok(n)
        }
        fn write(&self, buf: &[u8], offset: u64) -> std::io::Result<usize> {
            let mut data = lock(&self.0.data);
            let off = offset as usize;
            let n = buf.len().min(data.len().saturating_sub(off));
            data[off..off + n].copy_from_slice(&buf[..n]);
            Ok(n)
        }
        fn sync(&self, full: bool) -> std::io::Result<()> {
            if full {
                self.0.full_syncs.fetch_add(1, SeqCst);
            } else {
                self.0.syncs.fetch_add(1, SeqCst);
            }
            let held = lock(&self.0.hold_sync);
            drop(self.0.sync_cv.wait_while(held, |h| *h).unwrap());
            if self.0.fail_sync.load(SeqCst) {
                return Err(std::io::Error::other("injected sync error"));
            }
            Ok(())
        }
        fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
            lock(&self.0.discards).push((offset, len));
            let mut data = lock(&self.0.data);
            let end = (offset + len) as usize;
            if end <= data.len() {
                data[offset as usize..end].fill(0);
            }
            Ok(())
        }
        fn write_zeroes(&self, offset: u64, len: u64) -> std::io::Result<()> {
            self.discard(offset, len)
        }
    }

    fn make_irqs() -> Arc<Irqs> {
        let memory = Arc::new(Memory::with_size(4096).unwrap());
        let mut devices = Devices::new(64 << 20);
        let uart = Arc::new(Mutex::new(Uart::new()));
        Arc::new(crate::irq::install(&mut devices, &memory, 0, &uart).unwrap())
    }

    fn make_image(
        backend: Arc<MemBackend>,
        capacity: u64,
        read_only: bool,
        discard: bool,
    ) -> Image {
        let mut id = [b' '; 20];
        id[..8].copy_from_slice(b"NATEMU01");
        Image {
            backend: Box::new(BackendHandle(backend)),
            capacity,
            read_only,
            discard,
            write_zeroes: false,
            id,
        }
    }

    fn read32(ahci: &Ahci, offset: u64) -> u32 {
        match ahci.bar_access(0, BAR_IDX, offset, 4, None) {
            Access::Completed(v) => v as u32,
            other => panic!("unexpected bar_access read: {other:?}"),
        }
    }

    fn write32(ahci: &Ahci, offset: u64, val: u32) {
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, offset, 4, Some(u64::from(val))),
            Access::Completed(0)
        );
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    struct Rig {
        b: Backing,
        ahci: Arc<Ahci>,
        cancel: AtomicBool,
        copies: Mutex<Vec<(usize, bool)>>,
    }

    impl Rig {
        fn new(ports: Vec<PortSpec>, ram_bytes: usize) -> Self {
            let irqs = make_irqs();
            let ahci = Ahci::new(ports, irqs, 16, 4).unwrap();
            ahci.assign(BAR_IDX, 0xE004_0000);
            Self {
                b: io::backing_with(1, ram_bytes),
                ahci,
                cancel: AtomicBool::new(false),
                copies: Mutex::new(Vec::new()),
            }
        }

        fn put(&self, gpa: u64, bytes: &[u8]) {
            let ptr = self.b.ram.range(gpa, bytes.len() as u64).unwrap();
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        }

        fn get(&self, gpa: u64, len: usize) -> Vec<u8> {
            let ptr = self.b.ram.range(gpa, len as u64).unwrap();
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        }

        fn run(&self, body: impl FnOnce(&Self)) {
            let copy = |spans: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
                let body_write_bytes: usize = spans[..publish]
                    .iter()
                    .map(|t| match t {
                        Transfer::Write { bytes, .. } => bytes.len(),
                        Transfer::Read { .. } => 0,
                    })
                    .sum();
                let has_pub = publish < spans.len();
                lock(&self.copies).push((body_write_bytes, has_pub));
                io::windowless_permit(&self.b, spans, publish, permit)
            };
            let guest = Guest {
                backing: &self.b,
                copier: Copier::Test(&copy),
            };
            struct StopOnDrop<'a>(&'a Ahci);
            impl Drop for StopOnDrop<'_> {
                fn drop(&mut self) {
                    self.0.stop();
                }
            }
            std::thread::scope(|scope| {
                let owner = scope.spawn(|| self.ahci.owner(guest, &self.cancel));
                let _stop = StopOnDrop(&self.ahci);
                body(self);
                self.ahci.stop();
                owner.join().unwrap().unwrap();
            });
        }

        fn issue_cmd(
            &self,
            port: usize,
            slot: u8,
            clb: u64,
            fb: u64,
            ctba: u64,
            cfis: &[u8; 64],
            acmd: Option<&[u8; 16]>,
            prdt: &[(u64, usize)],
            write_dir: bool,
        ) {
            let mut hdr = [0u8; 32];
            let mut flags = 5u16; // CFL = 5 dwords
            if acmd.is_some() {
                flags |= 1 << 5; // ATAPI
            }
            if write_dir {
                flags |= 1 << 6; // W
            }
            hdr[0..2].copy_from_slice(&flags.to_le_bytes());
            hdr[2..4].copy_from_slice(&(prdt.len() as u16).to_le_bytes());
            hdr[8..16].copy_from_slice(&ctba.to_le_bytes());
            self.put(clb + u64::from(slot) * 32, &hdr);

            let mut tbl = vec![0u8; 128 + prdt.len() * 16];
            tbl[0..64].copy_from_slice(cfis);
            if let Some(a) = acmd {
                tbl[64..80].copy_from_slice(a);
            }
            for (i, &(dba, len)) in prdt.iter().enumerate() {
                let e = &mut tbl[128 + i * 16..128 + (i + 1) * 16];
                e[0..8].copy_from_slice(&dba.to_le_bytes());
                let dbc = (len as u32) - 1;
                e[12..16].copy_from_slice(&dbc.to_le_bytes());
            }
            self.put(ctba, &tbl);

            let _ = fb;
            let base = PORT_BASE + (port as u64) * PORT_STRIDE;
            write32(&self.ahci, base + PORT_CI, 1 << slot);
            until("PxCI cleared", || {
                read32(&self.ahci, base + PORT_CI) & (1 << slot) == 0
            });
        }

        fn prdbc(&self, clb: u64, slot: u8) -> u32 {
            let bytes = self.get(clb + u64::from(slot) * 32 + 4, 4);
            u32::from_le_bytes(bytes.try_into().unwrap())
        }
    }

    fn enable_port_and_bus(ahci: &Ahci, port: usize, clb: u64, fb: u64) {
        // Memory space + Bus Master
        ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
        write32(ahci, HBA_GHC, GHC_IE);
        let base = PORT_BASE + (port as u64) * PORT_STRIDE;
        write32(ahci, base + PORT_CLB, clb as u32);
        write32(ahci, base + PORT_CLBU, (clb >> 32) as u32);
        write32(ahci, base + PORT_FB, fb as u32);
        write32(ahci, base + PORT_FBU, (fb >> 32) as u32);
        write32(ahci, base + PORT_IE, 0xFFFF_FFFF);
        write32(ahci, base + PORT_CMD, PXCMD_FRE | PXCMD_POD);
        until("initial D2H FIS", || {
            read32(ahci, base + PORT_IS) & PXIS_DHRS != 0
        });
        write32(ahci, base + PORT_IS, PXIS_DHRS);
        write32(ahci, base + PORT_CMD, PXCMD_FRE | PXCMD_POD | PXCMD_ST);
    }

    #[test]
    fn registers_capabilities_32_ports_and_pci_identity() {
        let specs: Vec<PortSpec> = (0..32)
            .map(|_| PortSpec {
                image: make_image(MemBackend::new(vec![0; 4096]), 4096, false, false),
                cdrom: false,
            })
            .collect();
        let ahci = Ahci::new(specs, make_irqs(), 16, 4).unwrap();

        // PCI identity & Power Management capability at 0x40
        assert_eq!(ahci.config_read(0), (0x2922 << 16) | 0x8086);
        assert_eq!(ahci.config_read(2) >> 8, 0x010601); // MassStorage / SATA / AHCI 1.0
        assert_eq!(ahci.config_read(11), (0x1100 << 16) | 0x1AF4);
        assert_eq!((ahci.config_read(15) >> 8) & 0xFF, 1); // INTA#
        assert_ne!(ahci.config_read(1) & (1 << 20), 0); // Cap list
        assert_eq!(ahci.config_read(13) & 0xFF, 0x40);
        assert_eq!(ahci.config_read(0x40 / 4), 0x0003_0001); // PM cap v3

        // 32 ports: CAP.NP = 31, PI = u32::MAX, CAP.SCLO = 1, GHC.AE = 1
        assert_eq!(read32(&ahci, HBA_PI), u32::MAX);
        let cap = read32(&ahci, HBA_CAP);
        assert_eq!(cap & 0x1F, 31);
        assert_ne!(cap & CAP_SCLO, 0);
        assert_ne!(cap & CAP_S64A, 0);
        assert_ne!(cap & CAP_SAM, 0);
        assert_eq!(read32(&ahci, HBA_VS), 0x0001_0301);
        assert_eq!(read32(&ahci, HBA_GHC) & GHC_AE, GHC_AE);
        assert_eq!(read32(&ahci, PORT_BASE + PORT_CMD) & PXCMD_SUD, PXCMD_SUD);

        // Sub-dword byte reads work cleanly; unaligned/odd-width or 1-byte writes never return Access::Refused
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, 3, 1, None),
            Access::Completed(u64::from((cap >> 24) & 0xFF))
        );
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, 3, 2, None),
            Access::Completed(0)
        );
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, 0, 3, None),
            Access::Completed(0)
        );
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, HBA_GHC, 1, Some(0)),
            Access::Completed(0)
        );

        // 64-bit aligned read/write on PxCLB/PxCLBU
        assert_eq!(
            ahci.bar_access(
                0,
                BAR_IDX,
                PORT_BASE + PORT_CLB,
                8,
                Some(0x1234_5678_ABCD_E400)
            ),
            Access::Completed(0)
        );
        assert_eq!(
            ahci.bar_access(0, BAR_IDX, PORT_BASE + PORT_CLB, 8, None),
            Access::Completed(0x1234_5678_ABCD_E400)
        );

        // PxCMD.ST requires FRE; FRE cannot be cleared while ST == 1
        write32(&ahci, PORT_BASE + PORT_CMD, PXCMD_ST);
        assert_eq!(
            read32(&ahci, PORT_BASE + PORT_CMD) & (PXCMD_ST | PXCMD_CR),
            0
        );
        write32(&ahci, PORT_BASE + PORT_CMD, PXCMD_FRE);
        assert_ne!(read32(&ahci, PORT_BASE + PORT_CMD) & PXCMD_FR, 0);
        write32(&ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_ST);
        assert_ne!(
            read32(&ahci, PORT_BASE + PORT_CMD) & (PXCMD_ST | PXCMD_CR),
            0
        );
        write32(&ahci, PORT_BASE + PORT_CMD, PXCMD_ST); // Attempt to clear FRE while ST==1
        assert_ne!(read32(&ahci, PORT_BASE + PORT_CMD) & PXCMD_FR, 0);

        // Interrupt Status independent of INTX_DISABLE, IS mirrors (PxIS & PxIE)
        write32(&ahci, HBA_GHC, GHC_IE);
        write32(&ahci, PORT_BASE + PORT_IE, PXIS_PCS);
        write32(&ahci, PORT_BASE + PORT_SCTL, 1);
        assert_eq!(read32(&ahci, PORT_BASE + PORT_SSTS), 0);
        assert_eq!(read32(&ahci, PORT_BASE + PORT_SIG), 0xFFFF_FFFF);
        write32(&ahci, PORT_BASE + PORT_SCTL, 0); // DET 1->0
        assert_eq!(read32(&ahci, PORT_BASE + PORT_SSTS), SSTS_LINK_UP);
        assert_eq!(
            read32(&ahci, PORT_BASE + PORT_SERR) & (SERR_DIAG_X | SERR_DIAG_N),
            SERR_DIAG_X | SERR_DIAG_N
        );
        assert_ne!(read32(&ahci, PORT_BASE + PORT_IS) & PXIS_PCS, 0);
        assert_eq!(read32(&ahci, HBA_IS), 1);

        // RW1C on HBA IS must not clear pending interrupt while PxIS & PxIE != 0
        write32(&ahci, HBA_IS, 1);
        assert_eq!(read32(&ahci, HBA_IS), 1);

        // INTX_DISABLE clears wired INTx but leaves PCI Status.Interrupt Status set
        ahci.config_write(1, 0, &PCI_INTX_DISABLE.to_le_bytes());
        assert_ne!(ahci.config_read(1) & PCI_INTERRUPT_STATUS, 0);
        assert!(!ahci.irqs.level(16));

        // Clearing PxIS clears HBA IS and PCI Status.Interrupt Status
        write32(&ahci, PORT_BASE + PORT_IS, PXIS_PCS);
        assert_eq!(read32(&ahci, HBA_IS), 0);
        assert_eq!(ahci.config_read(1) & PCI_INTERRUPT_STATUS, 0);
    }

    #[test]
    fn bme_gating_ovmf_initial_fis_and_busy_guard() {
        let backend = MemBackend::new(vec![0; 4096]);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 4096, false, false),
                cdrom: false,
            }],
            64 * 1024,
        );
        rig.run(|r| {
            // Enable FRE with BME = 0: Initial D2H FIS must NOT be written yet
            write32(&r.ahci, HBA_GHC, GHC_IE);
            write32(&r.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_IE, 0xFFFF_FFFF);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE);
            std::thread::sleep(Duration::from_millis(20));
            assert_eq!(r.get(0x2040, 1), vec![0]);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS, 0);
            assert_eq!(r.ahci.irqs.live(), 0);

            // Setting BME = 1 triggers Initial D2H FIS + DHRS + wired INTx
            r.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            until("initial FIS written", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            let fis = r.get(0x2040, 20);
            assert_eq!(fis[0], 0x34);
            assert_eq!(fis[2], 0x50);
            assert_eq!(fis[3], 0x01);
            assert_eq!(fis[4], 0x01);
            assert!(r.ahci.irqs.level(16));
        });
        assert_eq!(rig.ahci.irqs.live(), 0);
    }

    #[test]
    fn ata_identify_dma_pio_trim_flush_and_error_halt() {
        let mut disk_bytes = vec![0u8; 64 * 1024];
        disk_bytes[512..1024].fill(0xA5);
        let backend = MemBackend::new(disk_bytes);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend.clone(), 64 * 1024, false, true),
                cdrom: false,
            }],
            256 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);

            // IDENTIFY DEVICE (0xEC)
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xEC;
            r.issue_cmd(
                0,
                0,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x4000, 512)],
                false,
            );
            assert_eq!(r.prdbc(0x1000, 0), 512);
            let ident = r.get(0x4000, 512);
            let w169 = u16::from_le_bytes([ident[169 * 2], ident[169 * 2 + 1]]);
            let w105 = u16::from_le_bytes([ident[105 * 2], ident[105 * 2 + 1]]);
            let w69 = u16::from_le_bytes([ident[69 * 2], ident[69 * 2 + 1]]);
            assert_eq!(w169 & 1, 1);
            assert_eq!(w105, 1);
            assert_eq!(w69 & (1 << 5), 0); // RZAT must not be set
            assert_eq!(r.get(0x2020, 1)[0], 0x5F); // PIO Setup FIS emitted

            // WRITE DMA EXT (0x35) to LBA 4, 2 sectors
            let write_buf: Vec<u8> = (0..1024).map(|i| (i & 0xFF) as u8).collect();
            r.put(0x5000, &write_buf);
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x35;
            cfis[4] = 4;
            cfis[12] = 2;
            r.issue_cmd(
                0,
                1,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x5000, 1024)],
                true,
            );
            assert_eq!(r.prdbc(0x1000, 1), 1024);

            // READ SECTORS (0x20, PIO) at LBA 4, 2 sectors
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x20;
            cfis[4] = 4;
            cfis[12] = 2;
            r.issue_cmd(
                0,
                2,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x6000, 1024)],
                false,
            );
            assert_eq!(r.get(0x6000, 1024), write_buf);

            // FLUSH CACHE EXT (0xEA)
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xEA;
            r.issue_cmd(0, 3, 0x1000, 0x2000, 0x3000, &cfis, None, &[], false);
            assert_eq!(backend.syncs.load(SeqCst), 1);

            // DSM TRIM (0x06, Features=1): LBA 8, 16 sectors (8 KiB at offset 4096)
            let mut dsm = [0u8; 512];
            let entry: u64 = 8 | (16u64 << 48);
            dsm[0..8].copy_from_slice(&entry.to_le_bytes());
            r.put(0x7000, &dsm);
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x06;
            cfis[3] = 0x01;
            cfis[12] = 1;
            r.issue_cmd(
                0,
                4,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x7000, 512)],
                true,
            );
            assert_eq!(*lock(&backend.discards), vec![(4096, 8192)]);

            // Unsupported command -> ABRT + TFES + error halt until ST cycles 1->0
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x99;
            r.issue_cmd(0, 5, 0x1000, 0x2000, 0x3000, &cfis, None, &[], false);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFFFF, 0x0451);
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_TFES, 0);

            // Subsequent PxCI write while error-halted is ignored until ST cycles 1->0
            write32(&r.ahci, PORT_BASE + PORT_CI, 1 << 6);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_CI) & (1 << 6), 0);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );

            // Port recovers cleanly
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xC8;
            cfis[4] = 1;
            cfis[12] = 1;
            r.issue_cmd(
                0,
                6,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x8000, 512)],
                false,
            );
            assert_eq!(r.get(0x8000, 512), vec![0xA5; 512]);
        });
    }

    #[test]
    fn multi_chunk_dma_read_and_async_quiesce() {
        // 2 MiB image: requires multiple MAX_BYTES chunks (> 1 MiB)
        let mut disk_bytes = vec![0u8; 2 * 1024 * 1024];
        disk_bytes[0] = 0x11;
        disk_bytes[1_500_000] = 0x77;
        let backend = MemBackend::new(disk_bytes);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend.clone(), 2 * 1024 * 1024, false, false),
                cdrom: false,
            }],
            4 * 1024 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);
            // READ DMA EXT 4096 sectors (2 MiB)
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x25;
            cfis[12..14].copy_from_slice(&4096u16.to_le_bytes());
            r.issue_cmd(
                0,
                0,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x10_0000, 2 * 1024 * 1024)],
                false,
            );
            assert_eq!(r.prdbc(0x1000, 0), 2 * 1024 * 1024);
            assert_eq!(r.get(0x10_0000, 1)[0], 0x11);
            assert_eq!(r.get(0x10_0000 + 1_500_000, 1)[0], 0x77);
            // Every intermediate chunk must carry a 1-byte publication read (has_pub == true).
            let payload_copies: Vec<_> = lock(&r.copies)
                .iter()
                .copied()
                .filter(|&(bytes, _)| bytes > 1024)
                .collect();
            assert!(payload_copies.len() >= 2);
            assert!(payload_copies.iter().all(|&(_, has_pub)| has_pub));

            // Async quiesce: hold F_FULLFSYNC so first quiesce() returns Ok(false), then release -> Ok(true).
            backend.hold_sync(true);
            assert_eq!(r.ahci.quiesce(), Ok(false));
            until("full sync started", || backend.full_syncs.load(SeqCst) == 1);
            assert_eq!(r.ahci.quiesce(), Ok(false));
            backend.hold_sync(false);
            until("quiesce drained", || r.ahci.quiesce() == Ok(true));
        });
    }

    #[test]
    fn atapi_cdrom_cdbs_partial_tail_zero_pad_and_sense() {
        // 2048 + 500 = 2548 bytes (non-2048-aligned ISO): 2 logical blocks, block 1 zero-padded.
        let mut iso = vec![0xCDu8; 2548];
        iso[2048..2548].fill(0x55);
        let backend = MemBackend::new(iso);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 2548, true, false),
                cdrom: true,
            }],
            256 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SIG), SIG_ATAPI);

            let packet = |slot: u8, dma: bool, acmd: [u8; 16], dst_len: usize| {
                let mut cfis = [0u8; 64];
                cfis[0] = 0x27;
                cfis[1] = 0x80;
                cfis[2] = 0xA0;
                cfis[3] = u8::from(dma);
                let prdt = if dst_len > 0 {
                    vec![(0x4000, dst_len)]
                } else {
                    vec![]
                };
                r.issue_cmd(
                    0,
                    slot,
                    0x1000,
                    0x2000,
                    0x3000,
                    &cfis,
                    Some(&acmd),
                    &prdt,
                    false,
                );
            };

            // INQUIRY short alloc_len = 16 -> PRDBC = 16
            let mut acmd = [0u8; 16];
            acmd[0] = 0x12;
            acmd[4] = 16;
            packet(0, false, acmd, 64);
            assert_eq!(r.prdbc(0x1000, 0), 16);
            assert_eq!(r.get(0x4000, 2), [0x05, 0x80]);

            // MODE SENSE (10) page 0x2A -> WP = 1 (byte 3 = 0x80)
            let mut acmd = [0u8; 16];
            acmd[0] = 0x5A;
            acmd[2] = 0x2A;
            acmd[8] = 64;
            packet(1, true, acmd, 64);
            assert_eq!(r.get(0x4000, 4)[3], 0x80);

            // READ CAPACITY (10) -> last LBA = 1, block size = 2048
            let mut acmd = [0u8; 16];
            acmd[0] = 0x25;
            packet(2, true, acmd, 8);
            assert_eq!(r.get(0x4000, 8), [0, 0, 0, 1, 0, 0, 8, 0]);

            // READ (10) LBA 1, 1 block -> first 500 bytes 0x55, remaining 1548 zero-padded
            let mut acmd = [0u8; 16];
            acmd[0] = 0x28;
            acmd[5] = 1;
            acmd[8] = 1;
            packet(3, true, acmd, 2048);
            let blk1 = r.get(0x4000, 2048);
            assert!(blk1[..500].iter().all(|&b| b == 0x55));
            assert!(blk1[500..].iter().all(|&b| b == 0));

            // READ TOC Format 0 with MSF=1
            let mut acmd = [0u8; 16];
            acmd[0] = 0x43;
            acmd[1] = 0x02; // MSF
            acmd[8] = 32;
            packet(4, true, acmd, 32);
            let toc = r.get(0x4000, 20);
            assert_eq!(toc[8..12], [0, 0, 2, 0]); // Track 1 MSF 00:02:00

            // READ DISC INFORMATION -> Complete disc & session (0x0E)
            let mut acmd = [0u8; 16];
            acmd[0] = 0x51;
            acmd[8] = 34;
            packet(5, true, acmd, 34);
            assert_eq!(r.get(0x4000, 3)[2], 0x0E);

            // GET EVENT STATUS NOTIFICATION (polled, media class 0x10)
            let mut acmd = [0u8; 16];
            acmd[0] = 0x4A;
            acmd[1] = 0x01;
            acmd[4] = 0x10;
            acmd[8] = 8;
            packet(6, true, acmd, 8);
            assert_eq!(r.get(0x4000, 8)[5], 0x02); // Media Present

            // Illegal CDB -> CHECK CONDITION + TFES, then REQUEST SENSE returns 0x05/0x20/0x00 and clears
            let mut acmd = [0u8; 16];
            acmd[0] = 0xEE;
            packet(7, true, acmd, 0);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFFFF, 0x5051);
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_TFES, 0);

            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );

            let mut acmd = [0u8; 16];
            acmd[0] = 0x03;
            acmd[4] = 18;
            packet(8, false, acmd, 18);
            let sense = r.get(0x4000, 18);
            assert_eq!(
                (sense[0], sense[2], sense[12], sense[13]),
                (0x70, 0x05, 0x20, 0x00)
            );
        });
    }

    /// A CD drive without a disc answers as one: the drive is there, and what needs a disc says MEDIUM NOT PRESENT.
    #[test]
    fn atapi_empty_drive_has_no_medium() {
        let id = [b'0'; 20];
        let mut sense = atapi::Sense::default();
        let mut packet = |cdb: &[u8]| {
            let mut cfis = [0u8; 64];
            (cfis[2], cfis[3]) = (0xA0, 1);
            let mut acmd = [0u8; 16];
            acmd[..cdb.len()].copy_from_slice(cdb);
            match atapi::decode(&cfis, &acmd, 64, 0, &id, &mut sense) {
                CommandPlan::Complete { data, fis, .. } => (data, fis.status & 1 != 0, (sense.key, sense.asc)),
                _ => panic!("a read was planned"),
            }
        };
        for cdb in [
            &[0x00][..],                                  // TEST UNIT READY
            &[0x25],                                      // READ CAPACITY (10)
            &[0x28, 0, 0, 0, 0, 0, 0, 0, 1],              // READ (10)
            &[0x43, 0, 0, 0, 0, 0, 0, 0, 32],             // READ TOC
            &[0x51, 0, 0, 0, 0, 0, 0, 0, 34],             // READ DISC INFORMATION
        ] {
            assert_eq!(packet(cdb), (vec![], true, (0x02, 0x3A)), "{cdb:x?}");
        }
        assert_eq!(packet(&[0x12, 0, 0, 0, 36]).0[..2], [0x05, 0x80], "INQUIRY: a removable CD drive");
        assert_eq!(packet(&[0x46, 0, 0, 0, 0, 0, 0, 0, 64]).0[6..8], [0, 0], "GET CONFIGURATION: no current profile");
        assert_eq!(packet(&[0x4A, 1, 0, 0, 0x10, 0, 0, 0, 8]).0[5], 0, "GET EVENT STATUS: no disc");
    }

    #[test]
    fn st_clear_and_ghc_hr_drain_async_and_rearm_initial_fis() {
        let backend = MemBackend::new(vec![0x33u8; 4096]);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend.clone(), 4096, false, false),
                cdrom: false,
            }],
            64 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);

            // Hold disk read so worker_in_flight stays true, then clear PxCMD.ST.
            backend.hold_read(true);
            let mut hdr = [0u8; 32];
            hdr[0..2].copy_from_slice(&5u16.to_le_bytes());
            hdr[2..4].copy_from_slice(&1u16.to_le_bytes());
            hdr[8..16].copy_from_slice(&0x3000u64.to_le_bytes());
            r.put(0x1000, &hdr);
            let mut tbl = [0u8; 144];
            tbl[0] = 0x27;
            tbl[1] = 0x80;
            tbl[2] = 0xC8;
            tbl[12] = 1;
            tbl[128..136].copy_from_slice(&0x4000u64.to_le_bytes());
            tbl[140..144].copy_from_slice(&511u32.to_le_bytes());
            r.put(0x3000, &tbl);
            write32(&r.ahci, PORT_BASE + PORT_CI, 1);
            until("worker read started", || {
                backend.read_calls.load(SeqCst) == 1
            });

            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            // CR must remain 1 while worker drains; PxCI is cleared.
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_CR, 0);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_CI), 0);
            backend.hold_read(false);
            until("CR cleared after drain", || {
                read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_CR == 0
            });
            // Stale read completion must not touch guest buffer or PxIS.
            assert_eq!(r.get(0x4000, 1)[0], 0);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS, 0);

            // Now test GHC.HR async drain and Initial D2H re-arm.
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );
            backend.hold_read(true);
            write32(&r.ahci, PORT_BASE + PORT_CI, 1);
            until("second read started", || {
                backend.read_calls.load(SeqCst) == 2
            });
            write32(&r.ahci, HBA_GHC, GHC_HR);
            assert_ne!(read32(&r.ahci, HBA_GHC) & GHC_HR, 0);
            backend.hold_read(false);
            until("GHC.HR cleared", || read32(&r.ahci, HBA_GHC) & GHC_HR == 0);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SSTS), SSTS_LINK_UP);

            // Re-arming PxFB + PxCMD.FRE posts Initial D2H FIS again.
            r.put(0x2040, &[0u8; 20]);
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE);
            until("re-armed initial D2H", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            assert_eq!(r.get(0x2040, 1)[0], 0x34);
        });
    }

    #[test]
    fn ata_readonly_lba_bounds_and_clo() {
        let backend = MemBackend::new(vec![0u8; 4096]);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 4096, true, true),
                cdrom: false,
            }],
            64 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);

            // IDENTIFY on readonly disk must NOT advertise DSM TRIM
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xEC;
            r.issue_cmd(
                0,
                0,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x4000, 512)],
                false,
            );
            let ident = r.get(0x4000, 512);
            assert_eq!(u16::from_le_bytes([ident[169 * 2], ident[169 * 2 + 1]]), 0);

            // Write on readonly disk -> ABRT + TFES
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xCA;
            cfis[12] = 1;
            r.issue_cmd(
                0,
                1,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x4000, 512)],
                true,
            );
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFFFF, 0x0451);
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_TFES, 0);

            // SRST=1 sets BSY, then PxCMD.CLO clears BSY|DRQ and self-clears
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[15] = 0x04; // SRST=1 (C=0)
            r.issue_cmd(0, 2, 0x1000, 0x2000, 0x3000, &cfis, None, &[], false);
            assert_ne!(
                read32(&r.ahci, PORT_BASE + PORT_TFD) & u32::from(STS_BSY),
                0
            );
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_CLO,
            );
            assert_eq!(
                read32(&r.ahci, PORT_BASE + PORT_TFD) & u32::from(STS_BSY | STS_DRQ),
                0
            );
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_CLO, 0);
        });
    }

    #[test]
    fn atapi_remaining_cdbs_coverage() {
        let iso = vec![0x7Au8; 4096];
        let backend = MemBackend::new(iso);
        let rig = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 4096, true, false),
                cdrom: true,
            }],
            64 * 1024,
        );
        rig.run(|r| {
            enable_port_and_bus(&r.ahci, 0, 0x1000, 0x2000);
            let packet = |slot: u8, acmd: [u8; 16], len: usize| {
                let mut cfis = [0u8; 64];
                cfis[0] = 0x27;
                cfis[1] = 0x80;
                cfis[2] = 0xA0;
                cfis[3] = 0x01;
                let prdt = if len > 0 { vec![(0x4000, len)] } else { vec![] };
                r.issue_cmd(
                    0,
                    slot,
                    0x1000,
                    0x2000,
                    0x3000,
                    &cfis,
                    Some(&acmd),
                    &prdt,
                    false,
                );
            };

            // TEST UNIT READY, START STOP UNIT, PREVENT ALLOW
            for (slot, op) in [(0, 0x00), (1, 0x1B), (2, 0x1E)] {
                let mut acmd = [0u8; 16];
                acmd[0] = op;
                packet(slot, acmd, 0);
                assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFF, 0x50);
            }

            // INQUIRY VPD 0x80 (unit serial)
            let mut acmd = [0u8; 16];
            acmd[0] = 0x12;
            acmd[1] = 0x01;
            acmd[2] = 0x80;
            acmd[4] = 24;
            packet(3, acmd, 24);
            assert_eq!(&r.get(0x4000, 12)[4..12], b"NATEMU01");

            // MODE SENSE (6) page 0x3F
            let mut acmd = [0u8; 16];
            acmd[0] = 0x1A;
            acmd[2] = 0x3F;
            acmd[4] = 64;
            packet(4, acmd, 64);
            assert_eq!(r.get(0x4000, 4)[2], 0x80); // WP=1

            // READ CAPACITY (16)
            let mut acmd = [0u8; 16];
            acmd[0] = 0x9E;
            acmd[1] = 0x10;
            acmd[13] = 32;
            packet(5, acmd, 32);
            assert_eq!(u64::from_be_bytes(r.get(0x4000, 8).try_into().unwrap()), 1);

            // READ (12), READ SUB-CHANNEL, READ TOC fmt 2, GET CONFIG, READ TRACK INFO, MECHANISM STATUS
            let mut acmd = [0u8; 16];
            acmd[0] = 0xA8;
            acmd[9] = 1;
            packet(6, acmd, 2048);
            assert_eq!(r.get(0x4000, 4), [0x7A; 4]);

            let mut acmd = [0u8; 16];
            acmd[0] = 0x42;
            acmd[2] = 0x40;
            acmd[3] = 0x01;
            acmd[8] = 16;
            packet(7, acmd, 16);
            assert_eq!(r.get(0x4000, 4)[1], 0x15);

            let mut acmd = [0u8; 16];
            acmd[0] = 0x43;
            acmd[2] = 0x02;
            acmd[8] = 48;
            packet(8, acmd, 48);
            assert_eq!(r.prdbc(0x1000, 8), 48);

            let mut acmd = [0u8; 16];
            acmd[0] = 0x46;
            acmd[8] = 64;
            packet(9, acmd, 64);
            assert_eq!(
                u16::from_be_bytes(r.get(0x4000, 8)[6..8].try_into().unwrap()),
                0x0008
            );

            let mut acmd = [0u8; 16];
            acmd[0] = 0x52;
            acmd[1] = 0x01;
            acmd[5] = 1;
            acmd[8] = 36;
            packet(10, acmd, 36);
            assert_eq!(
                u32::from_be_bytes(r.get(0x4000, 28)[24..28].try_into().unwrap()),
                2
            );

            let mut acmd = [0u8; 16];
            acmd[0] = 0xBD;
            acmd[9] = 8;
            packet(11, acmd, 8);
            assert_eq!(r.prdbc(0x1000, 11), 8);
        });
    }

    #[test]
    fn out_of_ram_fb_and_prdt_latch_hbfs_without_spinning_busy() {
        let backend = MemBackend::new(vec![0u8; 64 << 10]);
        let r = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 64 << 10, false, true),
                cdrom: false,
            }],
            64 << 10,
        );
        r.run(|r| {
            r.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            write32(&r.ahci, PORT_BASE + PORT_FB, 0xFFFF_F000);
            write32(&r.ahci, PORT_BASE + PORT_FBU, 0);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("HBFS+TFES on out-of-RAM PxFB", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & (PXIS_HBFS | PXIS_TFES)
                    == (PXIS_HBFS | PXIS_TFES)
            });
            assert!(lock(&r.ahci.state).busy.is_none());

            // Clear FRE before COMRESET + reprogramming FB so owner cannot re-post to 0xFFFF_F000
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_POD);
            write32(&r.ahci, PORT_BASE + PORT_SCTL, 1);
            write32(&r.ahci, PORT_BASE + PORT_SCTL, 0);
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(&r.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("valid initial FIS", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xEC; // IDENTIFY DEVICE into unmapped GPA
            r.issue_cmd(0, 0, 0x1000, 0x2000, 0x3000, &cfis, None, &[(0xFFFF_0000, 512)], false);
            assert_eq!(
                read32(&r.ahci, PORT_BASE + PORT_IS) & (PXIS_HBFS | PXIS_TFES),
                PXIS_HBFS | PXIS_TFES
            );
            assert!(lock(&r.ahci.state).busy.is_none());
        });
    }

    #[test]
    fn trim_multi_span_bad_blocks_and_multi_chunk_write() {
        let size = (2usize << 20) + 4096;
        let backend = MemBackend::new(vec![0u8; size]);
        let r = Rig::new(
            vec![PortSpec {
                image: make_image(backend.clone(), size as u64, false, true),
                cdrom: false,
            }],
            4usize << 20,
        );
        r.run(|r| {
            r.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            write32(&r.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("init", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );

            // Multi-chunk WRITE DMA EXT (> 1 MiB)
            let write_len = (1usize << 20) + 4096;
            let pattern: Vec<u8> = (0..write_len).map(|i| (i.wrapping_mul(17) & 0xFF) as u8).collect();
            r.put(0x10_0000, &pattern);
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x35; // WRITE DMA EXT
            cfis[4] = 8; // LBA 8
            let sectors = (write_len / 512) as u16;
            cfis[12..14].copy_from_slice(&sectors.to_le_bytes());
            r.issue_cmd(
                0,
                0,
                0x1000,
                0x2000,
                0x3000,
                &cfis,
                None,
                &[(0x10_0000, write_len)],
                true,
            );
            assert_eq!(r.prdbc(0x1000, 0), write_len as u32);
            assert_eq!(&lock(&backend.data)[4096..4096 + write_len], &pattern);

            // TRIM split across 128 x 4-byte spans (multi-span PRDT boundary)
            let mut dsm = [0u8; 512];
            let entry: u64 = 8 | (16u64 << 48);
            dsm[0..8].copy_from_slice(&entry.to_le_bytes());
            r.put(0x10000, &dsm);
            let spans: Vec<(u64, usize)> = (0..128).map(|i| (0x10000 + i * 4, 4)).collect();
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0x06;
            cfis[3] = 0x01;
            cfis[12] = 1;
            r.issue_cmd(0, 1, 0x1000, 0x2000, 0x3000, &cfis, None, &spans, true);
            assert_eq!(*lock(&backend.discards), vec![(4096, 8192)]);

            // TRIM with blocks != 1 (0 and 2) must abort cleanly
            for blocks in [0u8, 2u8] {
                let mut cfis = [0u8; 64];
                cfis[0] = 0x27;
                cfis[1] = 0x80;
                cfis[2] = 0x06;
                cfis[3] = 0x01;
                cfis[12] = blocks;
                r.issue_cmd(0, 2, 0x1000, 0x2000, 0x3000, &cfis, None, &[(0x10000, 512)], true);
                assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFFFF, 0x0451);
                write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
                write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
                write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD | PXCMD_ST);
            }
        });
    }

    #[test]
    fn fre_clear_keeps_fr_while_initial_fis_drains_and_det4_recovers() {
        let backend = MemBackend::new(vec![0u8; 4096]);
        let r = Rig::new(
            vec![PortSpec {
                image: make_image(backend, 4096, false, false),
                cdrom: false,
            }],
            64 << 10,
        );
        // 1. Test DET=4 -> DET=0 recovery via BAR writes directly (owner not even needed)
        r.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
        write32(&r.ahci, PORT_BASE + PORT_SCTL, 4);
        assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SSTS), 0);
        assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SIG), 0xFFFF_FFFF);
        write32(&r.ahci, PORT_BASE + PORT_SCTL, 0);
        assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SSTS), SSTS_LINK_UP);
        assert_eq!(read32(&r.ahci, PORT_BASE + PORT_SIG), SIG_ATA);
        assert_ne!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_PCS, 0);

        // 2. Clear FRE while post_initial_fis copy is blocked inside Copier::Test
        let in_copy = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let copy = |_: &mut [Transfer<'_>], _: usize, _: &CopyPermit| {
            in_copy.store(true, SeqCst);
            until("FRE test released", || release.load(SeqCst));
            Err("canceled".into())
        };
        let guest = Guest {
            backing: &r.b,
            copier: Copier::Test(&copy),
        };
        std::thread::scope(|scope| {
            let owner = scope.spawn(|| r.ahci.owner(guest, &r.cancel));
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("post_initial_fis started copy", || in_copy.load(SeqCst));
            // Clear FRE while active_io() is still true: FR remains set until copy returns
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_POD);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_FRE, 0);
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_FR, 0);
            release.store(true, SeqCst);
            until("FR drains to 0", || {
                read32(&r.ahci, PORT_BASE + PORT_CMD) & PXCMD_FR == 0
            });
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS, 0);
            r.ahci.stop();
            owner.join().unwrap().unwrap();
        });
    }

    #[test]
    fn atapi_read_error_sets_medium_error_and_cancel_abandons_blocked_worker() {
        let backend = MemBackend::new(vec![0u8; 4096]);
        let r = Rig::new(
            vec![PortSpec {
                image: make_image(backend.clone(), 4096, true, false),
                cdrom: true,
            }],
            64 << 10,
        );
        r.run(|r| {
            r.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            write32(&r.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("init", || {
                read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );

            backend.fail_read.store(true, SeqCst);
            let mut cfis = [0u8; 64];
            cfis[0] = 0x27;
            cfis[1] = 0x80;
            cfis[2] = 0xA0;
            let mut acmd = [0u8; 16];
            acmd[0] = 0x28;
            acmd[8] = 1;
            r.issue_cmd(0, 0, 0x1000, 0x2000, 0x3000, &cfis, Some(&acmd), &[(0x4000, 2048)], false);
            assert_eq!(read32(&r.ahci, PORT_BASE + PORT_TFD) & 0xFFFF, 0x3051);
            assert_ne!(read32(&r.ahci, PORT_BASE + PORT_IS) & PXIS_TFES, 0);

            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            write32(&r.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(&r.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD | PXCMD_ST);
            let mut sense_cdb = [0u8; 16];
            sense_cdb[0] = 0x03;
            sense_cdb[4] = 18;
            r.issue_cmd(0, 1, 0x1000, 0x2000, 0x3000, &cfis, Some(&sense_cdb), &[(0x4000, 18)], false);
            let sense = r.get(0x4000, 18);
            assert_eq!((sense[2] & 0x0F, sense[12], sense[13]), (0x03, 0x11, 0x00));
        });

        // Verify cancel while a worker is actively running returns Err("...abandoned...") cleanly
        let backend2 = MemBackend::new(vec![0u8; 4096]);
        let r2 = Rig::new(
            vec![PortSpec {
                image: make_image(backend2.clone(), 4096, true, false),
                cdrom: true,
            }],
            64 << 10,
        );
        backend2.hold_read(true);
        let copy = |spans: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
            io::windowless_permit(&r2.b, spans, publish, permit)
        };
        let guest = Guest {
            backing: &r2.b,
            copier: Copier::Test(&copy),
        };
        std::thread::scope(|scope| {
            let owner = scope.spawn(|| r2.ahci.owner(guest, &r2.cancel));
            r2.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            write32(&r2.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r2.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r2.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("init", || {
                read32(&r2.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            write32(&r2.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r2.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );
            let mut hdr = [0u8; 32];
            hdr[0..2].copy_from_slice(&(5u16 | (1 << 5)).to_le_bytes());
            hdr[2..4].copy_from_slice(&1u16.to_le_bytes());
            hdr[8..16].copy_from_slice(&0x3000u64.to_le_bytes());
            r2.put(0x1000, &hdr);
            let mut table = [0u8; 144];
            table[0] = 0x27;
            table[1] = 0x80;
            table[2] = 0xA0;
            table[64] = 0x28;
            table[72] = 1;
            table[128..136].copy_from_slice(&0x4000u64.to_le_bytes());
            table[140..144].copy_from_slice(&2047u32.to_le_bytes());
            r2.put(0x3000, &table);
            write32(&r2.ahci, PORT_BASE + PORT_CI, 1);
            until("worker started read", || {
                backend2.read_calls.load(SeqCst) > 0
            });
            r2.cancel.store(true, SeqCst);
            r2.ahci.wake.ring();
            let err = owner.join().unwrap().unwrap_err();
            assert!(err.contains("abandoned"), "unexpected: {err}");
            backend2.hold_read(false);
        });

        // Verify immediate cancel right after CI submission (without waiting for read_calls > 0) also abandons cleanly
        let backend3 = MemBackend::new(vec![0u8; 4096]);
        let r3 = Rig::new(
            vec![PortSpec {
                image: make_image(backend3.clone(), 4096, true, false),
                cdrom: true,
            }],
            64 << 10,
        );
        backend3.hold_read(true);
        let copy3 = |spans: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
            io::windowless_permit(&r3.b, spans, publish, permit)
        };
        let guest3 = Guest {
            backing: &r3.b,
            copier: Copier::Test(&copy3),
        };
        std::thread::scope(|scope| {
            let owner = scope.spawn(|| r3.ahci.owner(guest3, &r3.cancel));
            r3.ahci.config_write(1, 0, &0x0006u16.to_le_bytes());
            write32(&r3.ahci, PORT_BASE + PORT_CLB, 0x1000);
            write32(&r3.ahci, PORT_BASE + PORT_FB, 0x2000);
            write32(&r3.ahci, PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_POD);
            until("init", || {
                read32(&r3.ahci, PORT_BASE + PORT_IS) & PXIS_DHRS != 0
            });
            write32(&r3.ahci, PORT_BASE + PORT_IS, 0xFFFF_FFFF);
            write32(
                &r3.ahci,
                PORT_BASE + PORT_CMD,
                PXCMD_FRE | PXCMD_POD | PXCMD_ST,
            );
            let mut hdr = [0u8; 32];
            hdr[0..2].copy_from_slice(&(5u16 | (1 << 5)).to_le_bytes());
            hdr[2..4].copy_from_slice(&1u16.to_le_bytes());
            hdr[8..16].copy_from_slice(&0x3000u64.to_le_bytes());
            r3.put(0x1000, &hdr);
            let mut table = [0u8; 144];
            table[0] = 0x27;
            table[1] = 0x80;
            table[2] = 0xA0;
            table[64] = 0x28;
            table[72] = 1;
            table[128..136].copy_from_slice(&0x4000u64.to_le_bytes());
            table[140..144].copy_from_slice(&2047u32.to_le_bytes());
            r3.put(0x3000, &table);
            write32(&r3.ahci, PORT_BASE + PORT_CI, 1);
            until("worker job accepted by owner", || {
                lock(&r3.ahci.state).ports[0].worker_in_flight
            });
            r3.cancel.store(true, SeqCst);
            r3.ahci.wake.ring();
            let err = owner.join().unwrap().unwrap_err();
            assert!(err.contains("abandoned"), "unexpected: {err}");
            backend3.hold_read(false);
        });
    }
}
