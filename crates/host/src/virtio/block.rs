//! virtio-blk over one owned regular file: modern request parsing, a fixed pool of native disk
//! workers that make the file calls outside every lock and copy window, and the block owner,
//! which keeps several requests in flight and batches their copy windows.
//!
//! Durability, as QEMU: a guest FLUSH (or a write-through OUT) is fsync(2), which survives a natemu crash but not
//! a host power loss or macOS crash; the power-off drain ends with F_FULLFSYNC, so a clean shutdown is fully durable.
use super::profile;
use super::*;
pub(super) use crate::disk::DiskBackend as Calls;
use crate::disk::Image;
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    thread::JoinHandle,
    time::Instant,
};

/// Feature bits offered (virtio 1.3 §5.2.3).
const F_SIZE_MAX: u64 = 1 << 1;
const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
pub(super) const F_FLUSH: u64 = 1 << 9;
const F_DISCARD: u64 = 1 << 13;
const F_WRITE_ZEROES: u64 = 1 << 14;
/// VIRTIO_BLK_F_MQ (virtio 1.2 5.2.3): the device has `num_queues` request queues (5.2.4); offered with more than one.
const F_MQ: u64 = 1 << 12;
/// INDIRECT_DESC: without it a 64 KiB request takes 18 of the ring's 256 slots, so 14 fit while Linux queues 128 (half
/// the ring); its retries of a full ring under the `none` scheduler, the default with several queues, left some
/// requests waiting seconds (M4, PCI, 4 queues, fio 64 KiB at depth 4x256: worst 0.56 s reads, 1.3 s writes, against
/// 0.018 s and 0.024 s with Linux kept within the ring).
pub(super) const FEATURES: u64 = VERSION_1
    | INDIRECT_DESC
    | F_SIZE_MAX
    | F_SEG_MAX
    | F_BLK_SIZE
    | F_FLUSH
    | F_DISCARD
    | F_WRITE_ZEROES;
// One copy holds every indirect table of an admission pass: at most MAX_REQUESTS tables of at most BLOCK_QUEUE entries.
const _: () = assert!(
    MAX_REQUESTS <= crate::execution::io::MAX_SPANS
        && MAX_REQUESTS * BLOCK_QUEUE as usize * 16 <= crate::execution::io::MAX_BYTES
);
/// What the driver must accept. SIZE_MAX and SEG_MAX are optional features (virtio 1.2 5.2.3): a driver that accepts
/// both keeps its requests within the limits below, and every request of it takes the paths written for them; one
/// that does not (OVMF's VirtioBlkDxe sends each transfer as one descriptor of up to 1 GiB) is served by
/// [`Virtio::start_unlimited`], which streams a request over [`MAX_DATA`] through one buffer of that size.
pub(super) const REQUIRED: u64 = VERSION_1;
/// The two limit features: with both accepted a request's data is within [`MAX_SEGMENT`], [`MAX_SEGMENTS`] and so
/// [`MAX_DATA`].
const LIMITS: u64 = F_SIZE_MAX | F_SEG_MAX;

/// Request types (§5.2.6).
const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const T_DISCARD: u32 = 11;
const T_WRITE_ZEROES: u32 = 13;
/// Request status values.
const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const SECTOR: u64 = 512;
/// type, reserved, sector.
const HEADER: usize = 16;
const ID_BYTES: usize = 20;
/// Advertised size_max and seg_max, and their product's bound on one request's data. seg_max is 128 ring entries
/// less a request's header and status descriptors (the queue's size when this was set; it is 256 now,
/// `BLOCK_QUEUE`, so without indirect descriptors two requests of the most data fit the ring; with them a request
/// takes one slot): 504 KiB. It was 32 segments and 128 KiB until November 14, 2026; measured then on an
/// M2 Max (2 vCPUs, PCI): 1 MiB direct writes 3.0-3.1 -> 3.5 GB/s, reads 3.2-3.6 -> 4.0, cold buffered reads
/// 1.5-1.6 -> 1.8-1.9, buffered writes and 4 KiB I/O unchanged. A guest that makes the queue smaller than 128 and
/// declines indirect descriptors must keep its requests within the ring itself; the device walks no more than the
/// ring's size of direct descriptors, or `BLOCK_QUEUE` through a table.
const MAX_SEGMENT: usize = 4096;
const MAX_SEGMENTS: usize = 126;
pub(super) const MAX_DATA: usize = MAX_SEGMENTS * MAX_SEGMENT;
// One request fits one copy window, with its header or status, its used element and the window's bookkeeping
// (`gather_streams`, `complete_batch`): otherwise its copy would fail after the grant.
const _: () = assert!(
    MAX_DATA + HEADER + 64 <= crate::execution::io::MAX_BYTES
        && MAX_SEGMENTS + 16 <= crate::execution::io::MAX_SPANS
);
/// DISCARD and WRITE_ZEROES (§5.2.6.2): at most this many 16-byte segments a request (sector, sectors, flags), each at
/// most this many sectors, aligned by the driver to the host file's 4 KiB block (`discard_sector_alignment`), so a
/// discard frees whole blocks of the image (`F_PUNCHHOLE`: APFS keeps the file sparse; without it a guest's deletes
/// never give host space back).
const MAX_RANGES: usize = 32;
const MAX_RANGE_SECTORS: u32 = 1 << 22;
const HOLE: u64 = 4096;
/// WRITE_ZEROES may unmap (the write_zeroes_may_unmap field): a hole reads as zeros.
const F_UNMAP: u32 = 1;

/// Disk worker threads, sharing the one file descriptor.
const WORKERS: usize = 4;
/// At most this many requests in flight (and never more than the queue size), holding at most
/// `MAX_BUFFERED` bytes of owned buffers. Admission pauses at either bound.
const MAX_REQUESTS: usize = 32;
const MAX_BUFFERED: usize = 4 << 20;
/// A native call running longer abandons the workers, and the VM fails. The owner checks its workers' calls; a watchdog
/// thread checks the owner's own (inline) call every tenth of the limit. Two minutes, Linux's hung-task warning: a busy
/// healthy Mac is slower than 10 s (an M4 with no VM: fsync of a file under 4 writers took 18.8 s), so the limit only
/// catches a disk that has gone away. A guest waits for its request as on a slow real disk.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(120);
/// A native call longer than this is logged (IO5 on a qcow2 overlay: every call under 1 s on a healthy host).
const SLOW_CALL: Duration = Duration::from_secs(2);
/// Bounded spins before blocking, after recent activity: the owner's on its bell after it admitted or completed work,
/// a worker's on the job queue after it finished a job. They trade host CPU for a condition-variable wake. Measured
/// (io-benchmarks.md, "Shorter depth-1 path"): fixed owner spins of 5–10 µs gained nothing measurable at depth 1,
/// depth 16 or four readers; 25 µs caught the next depth-1 kick but cost about 45% more host CPU per I/O, past the
/// 20% bound. So both are off by default. The owner's can be made adaptive: its window then follows what its waits
/// show, by the rule of the vCPU's halt polling (`natemu_abi::execution::halt_poll::next`), from [`OWNER_SPIN_MIN`] up
/// to `NATEMU_IO_SPIN_MAX_US` (at most 1 ms; default [`OWNER_SPIN_MAX`], none): it opens while kicks keep arriving
/// just after the owner went to sleep and closes when the device goes idle. Measured with the vCPU's halt polling
/// (`natemu_abi::execution::HALT_POLL_MAX_US`, which has the figures): both at 50 us or more nearly double depth-1
/// reads for 35-45% more host CPU per I/O, past the bound; the adaptive spin alone gains about 10% for 60% more.
/// `NATEMU_IO_SPIN_US=OWNER,WORKER` fixes both spins instead (calibration on other hosts).
const WORKER_SPIN_US: u64 = 0;
const OWNER_SPIN_MIN: Duration = Duration::from_micros(10);
const OWNER_SPIN_MAX: Duration = Duration::ZERO;
fn owner_spin_max() -> Duration {
    static MAX: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        let us = std::env::var("NATEMU_IO_SPIN_MAX_US")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        us.map_or(OWNER_SPIN_MAX, |us| Duration::from_micros(us.min(1000)))
    })
}
/// Holding a completion's interrupt back while the vCPU it goes to is running (PCI with MSI-X; `Virtio::target_running`).
/// A guest that submits faster than it sleeps (one thread at depth 16) otherwise pays, per request, an exit for its kick
/// and an interrupt that stops a running block: about 13 of 28 us on the M2 Max. While an interrupt is held the queue's
/// kicks stay suppressed and the owner reads the ring itself, so further requests cost neither; the interrupt is raised
/// once the vCPU halts (it then wakes for it as it would have), or `count` completions of a queue are held, or no request has come
/// for `idle`, or `max` after the first held completion. A vCPU that is halted when its request completes is
/// interrupted at once, as before. The count keeps a thread at a depth above it from ever running out of completions:
/// holding until the vCPU halts made each of two threads on a vCPU block every 16 requests, and each switch between
/// them (a CR3 load) resets the vCPU's shadow tables (four jobs at depth 16 on two vCPUs: 117k to 69k IOPS).
/// The bounds are checked on every pass of the owner: a request it runs itself (a lone one, `Pool::inline`) delays
/// a held interrupt by that disk call. Holds that gather too little are backed off ([`Holds`]). `NATEMU_BLK_HOLD=IDLE_US,MAX_US,COUNT` sets the bounds
/// (a 0: never hold). M2 Max, 2 vCPUs, fio at 4 KiB: one job at depth 16 about 40k to 100k IOPS (host CPU per request
/// 32 to 16 us), mixed 39k to 80k, four jobs 117k to about 135k; depth 1 and 128 KiB requests unchanged.
#[derive(Clone, Copy)]
struct Hold {
    idle: Duration,
    max: Duration,
    count: usize,
}
#[cfg(not(test))]
const HOLD: Hold = Hold {
    idle: Duration::from_micros(30),
    max: Duration::from_micros(200),
    count: 8,
};
fn hold() -> Option<Hold> {
    // Unit tests end holds themselves (the count, or the target's halt): the clocks never do.
    #[cfg(test)]
    return Some(Hold {
        idle: Duration::from_secs(60),
        max: Duration::from_secs(120),
        count: 3,
    });
    #[cfg(not(test))]
    {
        static HELD: std::sync::OnceLock<Option<Hold>> = std::sync::OnceLock::new();
        *HELD.get_or_init(|| {
            let set = std::env::var("NATEMU_BLK_HOLD").ok().and_then(|v| {
                let mut parts = v.split(',').map(|p| p.trim().parse::<u64>().ok());
                Some((parts.next()??, parts.next()??, parts.next()??))
            });
            let hold = set.map_or(HOLD, |(idle, max, count)| Hold {
                idle: Duration::from_micros(idle.min(1000)),
                max: Duration::from_micros(max.min(10_000)),
                count: count.min(1024) as usize,
            });
            (!hold.idle.is_zero() && !hold.max.is_zero() && hold.count != 0).then_some(hold)
        })
    }
}
/// The owner's account of held interrupts ([`Hold`]): when the first held completion was published, how many each
/// queue holds, and each queue's back-off.
/// A hold that ends covering fewer of a queue's completions than half of [`Hold::count`] gained too little for its
/// delay (a thread at depth 1, whose vCPU was on its way to HLT; 128 KiB requests, which the guest submits more slowly
/// than `idle`: most holds then ended idle after two or three), so that queue's next completions are not held: 1,
/// then 2, up to [`HOLD_SKIP`] of them, until a hold covers enough again.
struct Holds {
    first: Option<Instant>,
    count: Vec<usize>,
    skip: Vec<u32>,
    backoff: Vec<u32>,
}
const HOLD_SKIP: u32 = 64;
impl Holds {
    fn new(queues: usize) -> Self {
        Self {
            first: None,
            count: vec![0; queues],
            skip: vec![0; queues],
            backoff: vec![0; queues],
        }
    }
    /// Whether `queue`'s next completion may be held (one skipped otherwise).
    fn wants(&mut self, queue: usize) -> bool {
        let skipped = self.skip[queue] != 0;
        self.skip[queue] = self.skip[queue].saturating_sub(1);
        !skipped
    }
    fn held(&mut self, queue: usize, completions: usize) {
        self.first.get_or_insert_with(Instant::now);
        self.count[queue] += completions;
    }
    fn total(&self) -> usize {
        self.count.iter().sum()
    }
    /// The queues holding at least `count` completions.
    fn full(&self, count: usize) -> u8 {
        (0..self.count.len())
            .filter(|&q| self.count[q] >= count)
            .fold(0, |mask, q| mask | 1 << q)
    }
    /// The held interrupts of `queues` were raised: score each one's hold (`enough` completions keep it holding).
    fn settle(&mut self, queues: u8, enough: usize) {
        for q in (0..self.count.len()).filter(|q| queues >> q & 1 != 0) {
            match std::mem::take(&mut self.count[q]) {
                0 => {}
                n if n < enough => {
                    self.backoff[q] = (self.backoff[q] * 2).clamp(1, HOLD_SKIP);
                    self.skip[q] = self.backoff[q];
                }
                _ => self.backoff[q] = 0,
            }
        }
        if self.total() == 0 {
            self.first = None;
        }
    }
    /// Nothing is owed any more (the driver wanted no interrupt, or a reset or another raise took it): no score.
    fn clear(&mut self) {
        self.count.fill(0);
        self.first = None;
    }
}
/// The owner's fixed spin (`None`: adaptive) and the worker's.
fn spins() -> (Option<Duration>, Duration) {
    static SPINS: std::sync::OnceLock<(Option<Duration>, Duration)> = std::sync::OnceLock::new();
    *SPINS.get_or_init(|| {
        let us: Option<(u64, u64)> = std::env::var("NATEMU_IO_SPIN_US").ok().and_then(|v| {
            let (o, w) = v.split_once(',')?;
            Some((o.trim().parse().ok()?, w.trim().parse().ok()?))
        });
        match us {
            Some((o, w)) => (Some(Duration::from_micros(o)), Duration::from_micros(w)),
            None => (None, Duration::from_micros(WORKER_SPIN_US)),
        }
    })
}
/// The owner's next adaptive spin after a wait that began with `spin`, took `took` and found the bell rung or not.
fn owner_spin(
    window: Duration,
    spin: Duration,
    took: Duration,
    rung: bool,
    max: Duration,
) -> Duration {
    // A bell already rung when the wait began (no sleep at all) shows nothing either way.
    let caught = rung && took <= spin.max(Duration::from_micros(1));
    let waited = if caught {
        0
    } else {
        (took.as_nanos() as u64).max(1)
    };
    Duration::from_nanos(natemu_abi::execution::halt_poll::next(
        window.as_nanos() as u64,
        waited,
        OWNER_SPIN_MIN.as_nanos() as u64,
        max.as_nanos() as u64,
    ))
}
/// The power-off drain's final full sync, outside every in-flight slot.
const FINAL_SYNC: usize = usize::MAX;
/// How long the owner sleeps with kicks suppressed while requests are on disk before it clears the flag: heads the
/// driver publishes meanwhile wait at most this long (or for the next completion, which reads the ring).
const SUPPRESSED_WAIT: Duration = Duration::from_micros(50);
/// The used ring's flags with and without VIRTQ_USED_F_NO_NOTIFY.
const NO_NOTIFY: [u8; 2] = USED_NO_NOTIFY.to_le_bytes();
const NOTIFY: [u8; 2] = [0; 2];

pub(super) struct Disk {
    #[cfg(feature = "testing")]
    pub control: Mutex<Option<Arc<super::testing::Control>>>,
    /// Unit tests: native calls replaced by a script.
    #[cfg(test)]
    pub script: Mutex<Option<Arc<dyn Calls>>>,
    /// Unit tests: a shorter call limit.
    #[cfg(test)]
    pub call_limit: Mutex<Option<Duration>>,
    /// Taken by the workers when the owner starts.
    backend: Mutex<Option<Box<dyn Calls>>>,
    /// What the image offers: read-only (no FLUSH, DISCARD or WRITE_ZEROES), DISCARD, WRITE_ZEROES.
    read_only: bool,
    discard: bool,
    write_zeroes: bool,
    /// The request queues ([`Virtio::block_queues`]; 1 unless set before the device is set up).
    queues: std::sync::atomic::AtomicUsize,
    pub capacity: u64,
    /// GET_ID's answer: the file's device and inode, in hex.
    pub id: [u8; ID_BYTES],
}
impl Disk {
    /// A read-write image at `path`, raw or qcow2 (tests).
    #[cfg(test)]
    pub fn open(path: &std::path::Path) -> Result<Self> {
        Ok(Self::new(crate::disk::open(path, false, None)?))
    }
    pub fn new(image: Image) -> Self {
        Self {
            #[cfg(feature = "testing")]
            control: Mutex::new(None),
            #[cfg(test)]
            script: Mutex::new(None),
            #[cfg(test)]
            call_limit: Mutex::new(None),
            backend: Mutex::new(Some(image.backend)),
            read_only: image.read_only,
            discard: image.discard,
            write_zeroes: image.write_zeroes,
            queues: std::sync::atomic::AtomicUsize::new(1),
            capacity: image.capacity,
            id: image.id,
        }
    }
    pub fn queues(&self) -> usize {
        self.queues.load(SeqCst)
    }
    pub fn set_queues(&self, count: usize) {
        self.queues.store(count, SeqCst);
    }
    /// The features offered: [`FEATURES`] as the image allows (a read-only one offers F_RO and no FLUSH, DISCARD or
    /// WRITE_ZEROES), and VIRTIO_BLK_F_MQ with more than one request queue.
    pub fn features(&self) -> u64 {
        let mut f = FEATURES;
        if self.read_only {
            f = f & !F_FLUSH | F_RO;
        }
        if !self.discard {
            f &= !F_DISCARD;
        }
        if !self.write_zeroes {
            f &= !F_WRITE_ZEROES;
        }
        f | if self.queues() > 1 { F_MQ } else { 0 }
    }
    /// Configuration space: capacity (sectors), size_max, seg_max, geometry (unused), blk_size, topology, writeback
    /// (unused: not offered), num_queues at offset 34 (with more than one request queue; 0 otherwise, VIRTIO_BLK_F_MQ
    /// then not offered), then the discard and write-zeroes limits (virtio 1.3 §5.2.4).
    pub fn config(&self) -> [u8; 60] {
        let mut c = [0; 60];
        c[..8].copy_from_slice(&(self.capacity / SECTOR).to_le_bytes());
        c[8..12].copy_from_slice(&(MAX_SEGMENT as u32).to_le_bytes());
        c[12..16].copy_from_slice(&(MAX_SEGMENTS as u32).to_le_bytes());
        c[20..24].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        if self.queues() > 1 {
            c[34..36].copy_from_slice(&(self.queues() as u16).to_le_bytes());
        }
        let ranges = (MAX_RANGES as u32).to_le_bytes();
        c[36..40].copy_from_slice(&MAX_RANGE_SECTORS.to_le_bytes());
        c[40..44].copy_from_slice(&ranges);
        c[44..48].copy_from_slice(&((HOLE / SECTOR) as u32).to_le_bytes());
        c[48..52].copy_from_slice(&MAX_RANGE_SECTORS.to_le_bytes());
        c[52..56].copy_from_slice(&ranges);
        c[56] = 1;
        c
    }
    /// Start the workers on the file; each finished job rings `bell`.
    pub fn start(&self, bell: Arc<Bell>) -> Result<Pool> {
        let pool = self.spawn(bell)?;
        #[cfg(test)]
        if let Some(limit) = *self.call_limit.lock().unwrap() {
            board(&pool.board).limit = limit;
        }
        Ok(pool)
    }
    fn spawn(&self, bell: Arc<Bell>) -> Result<Pool> {
        let backend = self
            .backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or("disk workers already started")?;
        #[cfg(feature = "testing")]
        if let Some(control) = self.control() {
            return Pool::spawn(super::testing::Controlled::new(backend, control), bell);
        }
        #[cfg(test)]
        if let Some(script) = self.script.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Pool::spawn(Scripted(script), bell);
        }
        Pool::spawn(backend, bell)
    }
    #[cfg(feature = "testing")]
    fn control(&self) -> Option<Arc<super::testing::Control>> {
        self.control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// One native operation for a worker.
pub(super) enum Job {
    /// Read this many bytes at this file offset.
    Read(u64, usize),
    /// Write these bytes at this offset; `true` also syncs (no FLUSH negotiated: write-through).
    Write(u64, Vec<u8>, bool),
    /// Sync the file; `true`: a full sync (the power-off drain's), else a plain one (a guest FLUSH's).
    Flush(bool),
    /// DISCARD (`false`) or WRITE_ZEROES (`true`) these (offset, length) byte ranges (`DiskBackend::discard`, `write_zeroes`).
    Punch(Vec<(u64, u64)>, bool),
}
/// A job's result: the bytes read (empty for a write or on error) and the first error.
pub(super) struct Done {
    pub data: Vec<u8>,
    pub error: Option<String>,
}
/// A job tagged with its in-flight slot.
type Ticket = (usize, Job);

/// What the workers share with the owner: the calls in progress (for the call limit) and the
/// finished results, in finishing order.
#[derive(Default)]
struct Board {
    /// Slot, start, call kind and file offset.
    running: Vec<(usize, Instant, &'static str, u64)>,
    finished: Vec<(usize, Done)>,
    /// The owner gave up on the pool: queued jobs are dropped, never run.
    abandoned: bool,
    /// A call finished past the call limit (between two looks at `running`).
    overran: bool,
    /// The call limit; zero: [`CALL_LIMIT`].
    limit: Duration,
}
impl Board {
    fn limit(&self) -> Duration {
        if self.limit.is_zero() {
            CALL_LIMIT
        } else {
            self.limit
        }
    }
}
fn board(board: &Mutex<Board>) -> MutexGuard<'_, Board> {
    board.lock().unwrap_or_else(|e| e.into_inner())
}

/// A fixed pool of disk workers taking owned jobs in submission order and finishing them in any
/// order. A worker owns only the shared file, its jobs' buffers, the board and the bell: no VM
/// state. Abandonment detaches the workers until their syscalls retire or the per-VM CLI process
/// exits; embedders must treat that error as worker-process fatal.
pub(super) struct Pool {
    jobs: Option<SyncSender<Ticket>>,
    board: Arc<Mutex<Board>>,
    workers: Vec<JoinHandle<()>>,
    /// The owner's inline calls.
    calls: Arc<dyn Calls>,
}
impl Pool {
    fn spawn(calls: impl Calls + 'static, bell: Arc<Bell>) -> Result<Self> {
        let calls: Arc<dyn Calls> = Arc::new(Sticky::new(calls));
        // Every in-flight request and the final sync can be queued at once.
        let (jobs, queue) = mpsc::sync_channel::<Ticket>(MAX_REQUESTS + 1);
        let queue = Arc::new(Mutex::new(queue));
        let shared = Arc::new(Mutex::new(Board::default()));
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let (calls, queue, shared, bell) =
                (calls.clone(), queue.clone(), shared.clone(), bell.clone());
            let worker = std::thread::Builder::new()
                .name("natemu-disk".into())
                .spawn(move || work(&*calls, &queue, &shared, &bell))
                .map_err(|e| format!("disk worker: {e}"))?;
            workers.push(worker);
        }
        Ok(Self {
            jobs: Some(jobs),
            board: shared,
            workers,
            calls,
        })
    }
    pub fn submit(&self, slot: usize, job: Job) -> Result<()> {
        self.jobs
            .as_ref()
            .ok_or("closed disk workers")?
            .try_send((slot, job))
            .map_err(|e| format!("disk submission: {e}"))
    }
    /// The results finished since the last call, in finishing order.
    pub fn take(&self) -> Vec<(usize, Done)> {
        std::mem::take(&mut board(&self.board).finished)
    }
    /// Run one job on the calling thread (the owner's lone request), as a worker would, without ringing the bell.
    pub fn inline(&self, slot: usize, job: Job) {
        run(&*self.calls, &self.board, slot, job);
    }
    /// One job on the calling thread, its result returned to the caller instead of posted (the owner's streamed
    /// pieces, [`Virtio::start_unlimited`]). On the board while it runs, as any call: the watchdog cancels the VM when
    /// it passes the call limit, and one that finished past it is an error here (the caller ends, which abandons
    /// the pool). An abandoned pool makes no call.
    pub fn call(&self, job: Job) -> Result<Done> {
        let done = watched(&*self.calls, &self.board, STREAMED, job, |_, done| done).ok_or("disk workers abandoned")?;
        match stalled_call(&self.board) {
            Some(call) => Err(format!(
                "disk operation abandoned ({call}): VM worker must terminate; file may have partial effects"
            )),
            None => Ok(done),
        }
    }
    /// Some native call has run longer than the call limit.
    pub fn stalled(&self) -> bool {
        stalled(&self.board)
    }
    /// Give up on every outstanding call for good: queued jobs never run, running calls keep
    /// only owned storage until they retire. Returns the VM-fatal error.
    pub fn abandon(&mut self) -> String {
        // Name the call past the limit, if one is: the owner can see it before the watchdog's next look.
        let stalled = stalled_call(&self.board).map_or(String::new(), |c| format!(" ({c})"));
        board(&self.board).abandoned = true;
        self.jobs.take();
        self.workers.clear();
        format!("disk operation abandoned{stalled}: VM worker must terminate; file may have partial effects")
    }
    /// Close and join the workers. Called only with no outstanding job.
    pub fn finish(mut self) -> Result<()> {
        self.jobs.take();
        for worker in self.workers.drain(..) {
            worker.join().map_err(|_| "disk worker panicked")?;
        }
        Ok(())
    }
}
/// Any exit other than `finish` (an owner error included) abandons the pool: no queued job runs
/// after its owner is gone.
impl Drop for Pool {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.abandon();
        }
    }
}
fn stalled(board: &Mutex<Board>) -> bool {
    stalled_call(board).is_some()
}
/// The first call past the call limit, described for the VM-fatal message.
fn stalled_call(board: &Mutex<Board>) -> Option<String> {
    let board = self::board(board);
    let limit = board.limit();
    match board.running.iter().find(|c| c.1.elapsed() > limit) {
        Some((_, start, kind, offset)) => Some(format!(
            "{kind} at file offset {offset:#x}, running for {:.1?}",
            start.elapsed()
        )),
        None => board
            .overran
            .then(|| format!("a call that finished past the {limit:?} limit")),
    }
}
/// One worker: run jobs until the pool closes or is abandoned. After a job it spins briefly for the next.
fn work(calls: &dyn Calls, queue: &Mutex<Receiver<Ticket>>, shared: &Mutex<Board>, bell: &Bell) {
    let mut spin = Duration::ZERO;
    loop {
        let ticket = receive(&queue.lock().unwrap_or_else(|e| e.into_inner()), spin);
        let Ok((slot, job)) = ticket else {
            profile::add(profile::WORKER_CPU_NS, crate::perf::thread_cpu());
            return;
        };
        if !run(calls, shared, slot, job) {
            return;
        }
        bell.ring();
        spin = spins().1;
    }
}
/// The next job, spinning up to `spin` before blocking.
fn receive(
    queue: &Receiver<Ticket>,
    spin: Duration,
) -> std::result::Result<Ticket, mpsc::RecvError> {
    if !spin.is_zero() {
        let until = Instant::now() + spin;
        loop {
            match queue.try_recv() {
                Ok(ticket) => return Ok(ticket),
                Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvError),
                Err(mpsc::TryRecvError::Empty) if Instant::now() >= until => break,
                Err(mpsc::TryRecvError::Empty) => std::hint::spin_loop(),
            }
        }
    }
    queue.recv()
}
/// Run one job and post its result, unless the pool was abandoned (false: nothing ran).
fn run(calls: &dyn Calls, shared: &Mutex<Board>, slot: usize, job: Job) -> bool {
    watched(calls, shared, slot, job, |board, done| board.finished.push((slot, done))).is_some()
}
/// The board slot of the owner's streamed calls ([`Pool::call`]): no request's (`FINAL_SYNC` is the other reserved one).
const STREAMED: usize = usize::MAX - 1;
/// Run one job on the board (its start, kind and offset there while it runs, for the call limit), then give its
/// result to `post` under the board's lock, in the step that takes the call off the board; `None` when the pool was
/// abandoned (nothing ran).
fn watched<T>(
    calls: &dyn Calls,
    shared: &Mutex<Board>,
    slot: usize,
    job: Job,
    post: impl FnOnce(&mut Board, Done) -> T,
) -> Option<T> {
    let start = {
        let mut board = board(shared);
        if board.abandoned {
            return None;
        }
        let start = Instant::now();
        let (kind, offset) = match &job {
            Job::Read(offset, _) => ("read", *offset),
            Job::Write(offset, ..) => ("write", *offset),
            Job::Flush(true) => ("full sync", 0),
            Job::Flush(false) => ("sync", 0),
            Job::Punch(ranges, false) => ("discard", ranges[0].0),
            Job::Punch(ranges, true) => ("write zeroes", ranges[0].0),
        };
        board.running.push((slot, start, kind, offset));
        start
    };
    let began = profile::taken_by_worker(slot);
    let done = execute(calls, job);
    profile::called(slot, began);
    let took = start.elapsed();
    let mut board = board(shared);
    board.overran |= took > board.limit();
    // A slow host disk shows before it reaches the limit: one comparison per call.
    if took > SLOW_CALL
        && let Some((.., kind, offset)) = board.running.iter().find(|c| c.0 == slot)
    {
        eprintln!("virtio-block: slow host disk: {kind} at file offset {offset:#x} took {took:.1?}");
    }
    board.running.retain(|c| c.0 != slot);
    Some(post(&mut board, done))
}

/// Host sync failures are sticky for the launch: after any failed sync (a guest FLUSH, a write-through OUT's
/// sync or the power-off full sync), every later sync fails without a call. The host may have dropped dirty
/// pages of writes already reported complete, so a later success would claim durability it cannot give. As
/// QEMU's block/file-posix.c `handle_aiocb_flush` (pinned c1c18d1e): a failed fdatasync sets
/// `page_cache_inconsistent` and "make[s] bdrv_flush() fail permanently". The pool, and so this flag, lives
/// for the whole launch: a device reset does not clear it (the host data loss persists); a new launch does.
/// A failed read or write does not set it (that request already reported IOERR; nothing completed is unsynced).
/// Syncs are serialised (check, call and record under one lock), as QEMU serialises a device's flushes
/// (`bdrv_co_flush`'s `active_flush_req`/`flush_queue`): otherwise a sync racing a failing one could pass the
/// check, and the host, which reports a writeback error to one caller, could return success to it.
struct Sticky<C> {
    calls: C,
    /// Whether a sync failed, and whether a refusal was logged (once per launch).
    failed: Mutex<(bool, bool)>,
}
impl<C> Sticky<C> {
    fn new(calls: C) -> Self {
        Self {
            calls,
            failed: Mutex::new((false, false)),
        }
    }
}
/// A sync refused after an earlier failure (logged once, not per request).
const STICKY: &str = "an earlier host sync of this disk failed";
impl<C: Calls> Calls for Sticky<C> {
    fn read(&self, bytes: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.calls.read(bytes, offset)
    }
    fn write(&self, bytes: &[u8], offset: u64) -> std::io::Result<usize> {
        self.calls.write(bytes, offset)
    }
    fn sync(&self, full: bool) -> std::io::Result<()> {
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        if failed.0 {
            if !std::mem::replace(&mut failed.1, true) {
                eprintln!("virtio-block: {STICKY}: every later sync of this launch fails");
            }
            return Err(std::io::Error::other(STICKY));
        }
        let result = self.calls.sync(full);
        failed.0 = result.is_err();
        result
    }
    fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
        self.calls.discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64) -> std::io::Result<()> {
        self.calls.write_zeroes(offset, len)
    }
}
/// Unit tests' scripted native calls.
#[cfg(test)]
struct Scripted(Arc<dyn Calls>);
#[cfg(test)]
impl Calls for Scripted {
    fn read(&self, bytes: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.read(bytes, offset)
    }
    fn write(&self, bytes: &[u8], offset: u64) -> std::io::Result<usize> {
        self.0.write(bytes, offset)
    }
    fn sync(&self, full: bool) -> std::io::Result<()> {
        self.0.sync(full)
    }
    fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
        self.0.discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64) -> std::io::Result<()> {
        self.0.write_zeroes(offset, len)
    }
}

/// Run one job to completion or its first error. A short transfer continues with only the
/// unconfirmed suffix; an error (EINTR included) or zero progress is never retried, since its
/// effect is uncertain. A stable write syncs after the last byte.
fn execute(native: &(impl Calls + ?Sized), job: Job) -> Done {
    let (offset, mut data, write, stable) = match job {
        Job::Read(offset, len) => (offset, vec![0; len], false, false),
        Job::Write(offset, bytes, stable) => (offset, bytes, true, stable),
        Job::Flush(full) => {
            return Done {
                data: Vec::new(),
                error: native.sync(full).err().map(|e| e.to_string()),
            };
        }
        Job::Punch(ranges, zero) => {
            let error = ranges
                .into_iter()
                .find_map(|(offset, len)| {
                    if zero { native.write_zeroes(offset, len) } else { native.discard(offset, len) }.err()
                })
                .map(|e| e.to_string());
            return Done {
                data: Vec::new(),
                error,
            };
        }
    };
    let mut done = 0;
    let mut error = None;
    while done < data.len() {
        let at = offset + done as u64;
        let result = if write {
            native.write(&data[done..], at)
        } else {
            native.read(&mut data[done..], at)
        };
        match result {
            Ok(n) if n > 0 && n <= data.len() - done => done += n,
            Ok(_) => {
                error = Some("native disk call made zero or invalid progress".into());
                break;
            }
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        }
    }
    if error.is_none() && write && stable {
        error = native.sync(false).err().map(|e| e.to_string());
    }
    if write || error.is_some() {
        data.clear();
    }
    Done { data, error }
}

/// A guest-physical byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Extent {
    pub gpa: u64,
    pub len: usize,
}
/// The `len` bytes at `offset` of the byte stream `extents` describe. Descriptor boundaries do
/// not define header/status boundaries, so requests are sliced from the logical streams.
fn slice(extents: &[Extent], mut offset: usize, mut len: usize) -> Vec<Extent> {
    let mut result = Vec::new();
    for e in extents {
        let skip = offset.min(e.len);
        offset -= skip;
        let take = (e.len - skip).min(len);
        if take != 0 {
            result.push(Extent {
                gpa: e.gpa + skip as u64,
                len: take,
            });
            len -= take;
        }
    }
    assert_eq!(len, 0);
    result
}
fn length(e: &[Extent]) -> usize {
    e.iter().map(|e| e.len).sum()
}
/// Within the per-buffer bounds the driver accepted with `features`: seg_max (with SEG_MAX) and size_max (with
/// SIZE_MAX). Each feature binds by itself: a driver that accepted one keeps to that one.
fn shape_valid(e: &[Extent], features: u64) -> bool {
    (features & F_SEG_MAX == 0 || e.len() <= MAX_SEGMENTS)
        && (features & F_SIZE_MAX == 0 || e.iter().all(|e| e.len <= MAX_SEGMENT))
}
/// [`shape_valid`], and [`MAX_DATA`] in all (with both limits it follows from them; without, a request over it never
/// comes here: it is streamed, [`Virtio::start_unlimited`]).
fn data_valid(e: &[Extent], features: u64) -> bool {
    shape_valid(e, features) && length(e) <= MAX_DATA
}

/// `extents` cut into consecutive pieces of (address, length) runs, each piece within one copy window: at most
/// [`MAX_DATA`] bytes and [`MAX_SEGMENTS`] runs (the bounds one request of a driver with the limits has), whatever the
/// extents' lengths and number. An iterator: a piece is made when it is asked for, so nothing is held in proportion
/// to the request. For the requests of a driver without the limits ([`Virtio::start_unlimited`]).
fn pieces(extents: &[Extent]) -> Pieces<'_> {
    Pieces { extents, done: 0 }
}
struct Pieces<'a> {
    /// The extents not yet wholly given.
    extents: &'a [Extent],
    /// The bytes of the first one already given.
    done: usize,
}
impl Iterator for Pieces<'_> {
    type Item = Vec<(u64, usize)>;
    fn next(&mut self) -> Option<Self::Item> {
        let (mut piece, mut bytes) = (Vec::new(), 0);
        while bytes < MAX_DATA && piece.len() < MAX_SEGMENTS {
            let Some(e) = self.extents.first() else { break };
            let n = (e.len - self.done).min(MAX_DATA - bytes);
            if n != 0 {
                piece.push((e.gpa + self.done as u64, n));
            }
            (self.done, bytes) = (self.done + n, bytes + n);
            if self.done == e.len {
                (self.extents, self.done) = (&self.extents[1..], 0);
            }
        }
        (!piece.is_empty()).then_some(piece)
    }
}

/// A chain split into its device-readable stream (header, then OUT data) and device-writable
/// stream (IN data, then the status byte at its very end).
pub(super) struct Streams {
    pub readable: Vec<Extent>,
    pub writable: Vec<Extent>,
    /// The status byte's address: the writable stream's last byte.
    pub status: u64,
}
impl Streams {
    pub fn new(chain: &[Descriptor]) -> Result<Self> {
        let (mut readable, mut writable) = (Vec::new(), Vec::new());
        let mut write = false;
        for d in chain {
            if !d.is_write_only() && write {
                return Err("block readable descriptor follows writable descriptor".into());
            }
            write |= d.is_write_only();
            if d.len() == 0 {
                continue;
            }
            let e = Extent {
                gpa: d.addr(),
                len: d.len() as usize,
            };
            if write {
                writable.push(e);
            } else {
                readable.push(e);
            }
        }
        let last = writable
            .last()
            .ok_or("block chain has no status destination")?;
        let status = last.gpa + last.len as u64 - 1;
        Ok(Self {
            readable,
            writable,
            status,
        })
    }
    pub fn readable_len(&self) -> usize {
        length(&self.readable)
    }
    /// The readable stream's length when it is gathered; zero when it is longer than any valid
    /// request (which is then answered IOERR unread).
    pub fn gathered_len(&self) -> usize {
        let n = self.readable_len();
        if n <= MAX_DATA + HEADER { n } else { 0 }
    }
    /// The owned bytes this request may hold: its gathered stream and its IN data.
    pub fn reservation(&self) -> usize {
        self.gathered_len() + self.writable_data_len().min(MAX_DATA)
    }
    /// [`Self::reservation`] for a driver without the limits ([`Virtio::start_unlimited`]): a readable stream over
    /// [`MAX_DATA`] is not refused but streamed through one buffer of that size, which is charged; so is an IN's.
    pub fn reservation_unlimited(&self) -> usize {
        self.readable_len().min(MAX_DATA + HEADER) + self.writable_data_len().min(MAX_DATA)
    }
    /// The writable stream's bytes before the status byte.
    fn writable_data_len(&self) -> usize {
        length(&self.writable) - 1
    }
    /// Decode the readable stream's bytes (header, then OUT data) against the disk's capacity
    /// and the negotiated features. A malformed or out-of-range request is an IOERR status.
    pub fn decode(&self, mut bytes: Vec<u8>, capacity: u64, features: u64) -> Command {
        let bad = || Command::Status(S_IOERR);
        if bytes.len() < HEADER {
            return bad();
        }
        let kind = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let header_only = bytes.len() == HEADER;
        match kind {
            T_IN | T_OUT => {
                let data = if kind == T_IN {
                    slice(&self.writable, 0, self.writable_data_len())
                } else {
                    slice(&self.readable, HEADER, bytes.len() - HEADER)
                };
                let n = length(&data);
                let Some(offset) = sector.checked_mul(SECTOR) else {
                    return bad();
                };
                let past_end = offset
                    .checked_add(n as u64)
                    .is_none_or(|end| end > capacity);
                if !data_valid(&data, features)
                    || n as u64 % SECTOR != 0
                    || past_end
                    || kind == T_IN && !header_only
                {
                    return bad();
                }
                if kind == T_IN {
                    Command::Read(offset, n)
                } else {
                    // Without FLUSH negotiated the driver expects write-through.
                    let stable = features & F_FLUSH == 0;
                    bytes.drain(..HEADER);
                    Command::Write(offset, bytes, stable)
                }
            }
            T_FLUSH if features & F_FLUSH != 0 => {
                if header_only {
                    Command::Flush
                } else {
                    bad()
                }
            }
            T_DISCARD | T_WRITE_ZEROES
                if features & if kind == T_DISCARD { F_DISCARD } else { F_WRITE_ZEROES } != 0 =>
            {
                let body = &bytes[HEADER..];
                if body.is_empty()
                    || body.len() % 16 != 0
                    || body.len() / 16 > MAX_RANGES
                    || self.writable_data_len() != 0
                {
                    return bad();
                }
                let allowed = if kind == T_WRITE_ZEROES { F_UNMAP } else { 0 };
                let mut ranges = Vec::with_capacity(body.len() / 16);
                for s in body.chunks(16) {
                    let sector = u64::from_le_bytes(s[..8].try_into().unwrap());
                    let sectors = u32::from_le_bytes(s[8..12].try_into().unwrap());
                    let flags = u32::from_le_bytes(s[12..16].try_into().unwrap());
                    if flags & !allowed != 0 {
                        return Command::Status(S_UNSUPP);
                    }
                    let offset = sector.checked_mul(SECTOR);
                    let len = u64::from(sectors) * SECTOR;
                    match offset.and_then(|o| o.checked_add(len)) {
                        Some(end) if sectors != 0 && sectors <= MAX_RANGE_SECTORS && end <= capacity => {
                            ranges.push((end - len, len))
                        }
                        _ => return bad(),
                    }
                }
                Command::Punch(ranges, kind == T_WRITE_ZEROES)
            }
            T_GET_ID => {
                if header_only && self.writable_data_len() >= ID_BYTES {
                    Command::Id
                } else {
                    bad()
                }
            }
            _ => Command::Status(S_UNSUPP),
        }
    }
    /// Writes are ordered: payload, tail status, then transport completion. Only the contiguous
    /// initialized prefix counts, even when a valid GET_ID buffer has a gap before status.
    /// Returns the used length.
    pub fn completion<'a>(
        &self,
        data: &'a [u8],
        status: &'a [u8; 1],
        writes: &mut Vec<Transfer<'a>>,
    ) -> u32 {
        let mut offset = 0;
        for e in slice(&self.writable, 0, data.len()) {
            writes.push(Transfer::Write {
                gpa: e.gpa,
                bytes: &data[offset..offset + e.len],
            });
            offset += e.len;
        }
        writes.push(Transfer::Write {
            gpa: self.status,
            bytes: status,
        });
        let status_follows_data = data.len() == self.writable_data_len();
        (data.len() + usize::from(status_follows_data)) as u32
    }
}
/// A decoded request.
pub(super) enum Command {
    Read(u64, usize),
    Write(u64, Vec<u8>, bool),
    Flush,
    /// DISCARD or WRITE_ZEROES (`true`) of these byte ranges.
    Punch(Vec<(u64, u64)>, bool),
    Id,
    /// Answer with this status and no data.
    Status(u8),
}

/// The most requests in flight on a queue of `size` entries.
fn request_limit(size: u16) -> usize {
    MAX_REQUESTS.min(size.into())
}
/// Another request reserving `more` bytes fits the bounds while `count` requests holding
/// `reserved` bytes are in flight. One request always fits the byte bound.
fn within_bounds(count: usize, reserved: usize, more: usize, size: u16) -> bool {
    count < request_limit(size) && (count == 0 || reserved + more <= MAX_BUFFERED)
}

/// The checked streams of a chain whose every buffer lies in guest RAM.
fn chain_streams(ram: &GuestRam, descriptors: &[Descriptor]) -> Result<Streams> {
    if !descriptors_in(ram, descriptors) {
        return Err("descriptor outside RAM".into());
    }
    Streams::new(descriptors)
}

/// One admitted request: its incarnation, head and streams, the owned bytes it holds, and its
/// reply once answered.
struct Admitted {
    id: Identity,
    head: u16,
    streams: Streams,
    reserved: usize,
    /// An IN request: a failed one reports no bytes.
    inbound: bool,
    reply: Option<Reply>,
    /// A streamed request ([`Virtio::start_unlimited`]: its data went between the disk and the guest's buffers piece
    /// by piece before it was answered): the used length to report. Its completion writes the status byte alone.
    streamed: Option<u32>,
}
/// A request's IN data (or GET_ID answer) and status.
struct Reply {
    data: Vec<u8>,
    status: [u8; 1],
}
impl Reply {
    fn without_data(status: u8) -> Self {
        Self {
            data: Vec::new(),
            status: [status],
        }
    }
}
impl Admitted {
    /// The reply's payload and status writes, and the used length.
    fn completion(&self) -> (Vec<Transfer<'_>>, u32) {
        let reply = self.reply.as_ref().expect("completing an answered request");
        if let Some(len) = self.streamed {
            let status = Transfer::Write {
                gpa: self.streams.status,
                bytes: &reply.status,
            };
            return (vec![status], len);
        }
        let mut writes = Vec::with_capacity(self.streams.writable.len() + 1);
        let len = self
            .streams
            .completion(&reply.data, &reply.status, &mut writes);
        let failed_read = self.inbound && reply.status[0] != S_OK;
        (writes, if failed_read { 0 } else { len })
    }
}

/// The block owner's in-flight requests by slot (a disk job's ticket), and the order in which
/// they were answered.
#[derive(Default)]
struct Flight {
    slots: Vec<Option<Admitted>>,
    answered: VecDeque<usize>,
    reserved: usize,
}
impl Flight {
    fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Some request of `queue` is in flight.
    fn holds(&self, queue: usize) -> bool {
        self.slots.iter().flatten().any(|r| r.id.queue == queue)
    }
    /// Some request still waits for its disk call.
    fn on_disk(&self) -> bool {
        self.slots.iter().flatten().any(|r| r.reply.is_none())
    }
    /// Hold `request` in a free slot; an already answered one joins the answered order.
    fn insert(&mut self, request: Admitted) -> usize {
        self.reserved += request.reserved;
        let answered = request.reply.is_some();
        let slot = match self.slots.iter().position(Option::is_none) {
            Some(free) => free,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        self.slots[slot] = Some(request);
        if answered {
            self.answered.push_back(slot);
        }
        slot
    }
    /// Record a disk call's result as the reply of the request in `slot`.
    fn answer(&mut self, slot: usize, done: Done) {
        let request = self.slots[slot]
            .as_mut()
            .expect("a finished job's request is in flight");
        let status = match done.error {
            Some(e) => {
                if e != STICKY {
                    eprintln!("virtio-block: {e}");
                }
                S_IOERR
            }
            None => S_OK,
        };
        request.reply = Some(Reply {
            data: done.data,
            status: [status],
        });
        self.answered.push_back(slot);
    }
    /// Take every answered request, in answering order.
    fn take_answered(&mut self) -> Vec<Admitted> {
        let slots: Vec<usize> = self.answered.drain(..).collect();
        slots
            .into_iter()
            .map(|slot| {
                let request = self.slots[slot].take().expect("answered request");
                self.reserved -= request.reserved;
                request
            })
            .collect()
    }
}

/// A gathered request's disk call, or its immediate reply.
enum Start {
    Call(Job),
    Answer(Reply),
    /// Already served piece by piece ([`Virtio::start_unlimited`]): its status and used length.
    Streamed(u8, u32),
}

/// Decode a gathered request into its disk call or immediate answer. `bytes` is its gathered
/// readable stream; a stream too long to gather (empty `bytes`) is answered IOERR.
fn start(streams: &Streams, bytes: Vec<u8>, disk: &Disk, features: u64) -> Start {
    let command = if streams.gathered_len() == streams.readable_len() {
        streams.decode(bytes, disk.capacity, features)
    } else {
        Command::Status(S_IOERR)
    };
    match command {
        Command::Read(offset, len) => Start::Call(Job::Read(offset, len)),
        // Not offered on a read-only image: a driver that writes anyway gets an I/O error.
        Command::Write(..) | Command::Punch(..) if disk.read_only => Start::Answer(Reply::without_data(S_IOERR)),
        Command::Write(offset, bytes, stable) => Start::Call(Job::Write(offset, bytes, stable)),
        Command::Flush => Start::Call(Job::Flush(false)),
        Command::Punch(ranges, zero) => Start::Call(Job::Punch(ranges, zero)),
        Command::Id => Start::Answer(Reply {
            data: disk.id.to_vec(),
            status: [S_OK],
        }),
        Command::Status(status) => Start::Answer(Reply::without_data(status)),
    }
}

/// Clear `q`'s NO_NOTIFY, then (after the full barrier a copy puts between a write and a later read) read the
/// available ring's flags and index into `avail`.
fn clear_spans(q: Queue, avail: &mut [u8; 4]) -> [Transfer<'_>; 2] {
    [
        Transfer::Write {
            gpa: q.used,
            bytes: &NOTIFY,
        },
        Transfer::Read {
            gpa: q.avail,
            bytes: avail,
        },
    ]
}

impl Virtio {
    /// The block owner: admit every published request the bounds allow, gather their headers and
    /// OUT payloads, hand their disk calls to the workers, and complete answered requests in
    /// batches. Finished jobs ring its bell. It blocks on one job only when it makes a lone
    /// request's call itself (`start_requests`); a watchdog fails the VM if that call passes the
    /// call limit, as the owner does for a worker's.
    pub(super) fn block_owner(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let pool = disk.start(self.wake.clone())?;
        let board = pool.board.clone();
        let watch = self::board(&board).limit() / 10;
        let (done, signal) = (Mutex::new(false), Condvar::new());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut done = done.lock().unwrap_or_else(|e| e.into_inner());
                while !*done {
                    if let Some(call) = stalled_call(&board) {
                        // The owner abandons the pool once its call returns (or at once, for a worker's). Say why now:
                        // an owner's own call cannot be detached, so the run ends only when that syscall returns.
                        eprintln!(
                            "virtio-block: VM fatal: native disk call past the call limit ({call}); the VM is canceled, \
                             and an owner's inline call keeps the process until the syscall returns"
                        );
                        crate::owners::cancel_owners(cancel);
                        self.wake.ring();
                        return;
                    }
                    done = signal
                        .wait_timeout(done, watch)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            });
            // Even a panicking owner ends the watchdog (the scope joins it before the panic goes on).
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.serve_block(guest, disk, cancel, pool)
            }));
            *done.lock().unwrap_or_else(|e| e.into_inner()) = true;
            signal.notify_one();
            result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
    fn serve_block(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        cancel: &AtomicBool,
        mut pool: Pool,
    ) -> Result<()> {
        // One metadata snapshot per request queue, and the queue the next admission pass starts at (`admit_block`).
        let mut snapshots: Vec<Snapshot> = (0..self.profile.queue_count())
            .map(|_| Snapshot::new(self.profile.queue_max()))
            .collect();
        let mut first = 0;
        let mut flight = Flight::default();
        // The last pass did work: the next wait spins first.
        let mut active = false;
        // The adaptive spin's window ([`owner_spin`]).
        let (fixed, mut window) = (spins().0, Duration::ZERO);
        // Held interrupts ([`Hold`]), and the last pass that did work.
        let (mut holds, mut worked) = (Holds::new(snapshots.len()), Instant::now());
        // The queues whose interrupt was raised at the hold's count: their rings are still read here, as while held,
        // until the hold would have ended otherwise (the thread that filled it is likely to go on).
        let mut linger = 0u8;
        // Kick suppression (`State::suppressed`, per queue): an admission's gather sets VIRTQ_USED_F_NO_NOTIFY; the owner
        // clears it before it idles (in the completion that leaves none of its queue's requests in flight, or here), before a power-off drain,
        // and before a reset of its incarnation retires. Each clear is followed by a full barrier and a read of the
        // available index (Dekker with the driver's index store, barrier and flags read), and new heads are admitted
        // instead of sleeping, so no kick is lost.
        loop {
            let (stopped, quiescing, retiring) = {
                let s = self.lock();
                let retiring = s
                    .suppressed
                    .iter()
                    .flatten()
                    .copied()
                    .find(|&id| !s.current(id));
                (s.stopped || cancel.load(SeqCst), s.quiescing, retiring)
            };
            if stopped {
                return if flight.on_disk() {
                    Err(pool.abandon())
                } else {
                    pool.finish()
                };
            }
            // A reset closing the suppressed incarnation waits for this clear.
            if let Some(id) = retiring {
                self.unsuppress(guest, id)?;
                continue;
            }
            for (slot, done) in pool.take() {
                profile::result_taken(slot);
                flight.answer(slot, done);
            }
            if pool.stalled() {
                return Err(pool.abandon());
            }
            let completed =
                self.complete_answered(guest, disk, &mut flight, &mut snapshots, &mut holds)?;
            if completed != 0 {
                active = true;
                worked = Instant::now();
                let owing = self.lock().owing;
                if owing == 0 {
                    holds.clear();
                } else if let Some(hold) = hold() {
                    // Each queue's interrupt at its own count: the others' stay held.
                    let full = holds.full(hold.count) & owing;
                    if full != 0 {
                        linger |= full;
                        self.release(full);
                        holds.settle(full, hold.count.div_ceil(2));
                    }
                    // The other bounds, here as well: under steady work no pass reaches the hold's own section.
                    let rest = owing & !full;
                    let late = holds.first.is_some_and(|first| first.elapsed() >= hold.max);
                    let over = if late {
                        rest
                    } else {
                        self.halted_targets(guest, rest)
                    };
                    if over != 0 {
                        self.release(over);
                        holds.settle(over, hold.count.div_ceil(2));
                    }
                }
                continue;
            }
            let suppressed: Vec<Identity> =
                self.lock().suppressed.iter().flatten().copied().collect();
            if quiescing && flight.is_empty() {
                self.release(u8::MAX);
                for &id in &suppressed {
                    self.unsuppress(guest, id)?;
                }
                return self.drain_disk(pool, cancel);
            }
            if self.admit_block(guest, disk, &pool, &mut flight, &mut snapshots, &mut first)? {
                active = true;
                worked = Instant::now();
                continue;
            }
            // An interrupt held back: read the suppressed queues' rings again until the hold ends, then raise it and
            // go on to idle as usual (the clear of NO_NOTIFY below, with its read of the ring).
            let owing = self.lock().owing;
            match hold() {
                Some(hold) if owing | linger != 0 => {
                    let first = holds.first.unwrap_or(worked);
                    // Every queue's hold ends idle or late; a halted target ends its own queue's.
                    let over = if worked.elapsed() >= hold.idle
                        || owing != 0 && first.elapsed() >= hold.max
                    {
                        u8::MAX
                    } else {
                        self.halted_targets(guest, owing | linger)
                    };
                    if owing & over != 0 {
                        self.release(over);
                        holds.settle(over, hold.count.div_ceil(2));
                    }
                    linger &= !over;
                    if (owing | linger) & !over != 0 {
                        let mut s = self.lock();
                        for id in &suppressed {
                            if s.current(*id) && s.accepting(id.queue) {
                                s.notified[id.queue] = true;
                                self.busy(&mut s);
                            }
                        }
                        drop(s);
                        std::hint::spin_loop();
                        continue;
                    }
                }
                _ => {
                    holds.clear();
                    linger = 0;
                }
            }
            let spin = if std::mem::take(&mut active) {
                fixed.unwrap_or(window)
            } else {
                Duration::ZERO
            };
            if !suppressed.is_empty() {
                // A queue a hold left suppressed with none of its requests in flight has no completion coming to read
                // its ring: clear it now, whatever the other queues do.
                let (waiting, idle): (Vec<Identity>, Vec<Identity>) =
                    suppressed.iter().partition(|id| flight.holds(id.queue));
                let mut rearmed = false;
                for &id in &idle {
                    rearmed |= self.unsuppress(guest, id)?;
                }
                if rearmed {
                    continue;
                }
                // Requests on disk ring the bell as they finish; their completion reads their queue's ring.
                // (Only a fixed spin here: the adaptive window follows kicks, not the disk's latency.)
                if !waiting.is_empty()
                    && self
                        .wake
                        .wait_spinning(SUPPRESSED_WAIT, fixed.unwrap_or_default())
                {
                    continue;
                }
                for &id in &waiting {
                    rearmed |= self.unsuppress(guest, id)?;
                }
                if rearmed {
                    continue;
                }
            }
            let waited = profile::start();
            let began = Instant::now();
            let rung = self.wake.wait_spinning(Duration::from_millis(10), spin);
            window = owner_spin(window, spin, began.elapsed(), rung, owner_spin_max());
            profile::count(profile::WAITS);
            profile::since(profile::WAIT_NS, waited);
        }
    }
    /// Raise the interrupts a hold left owed by `queues`, if any; the busy guard goes with the last (`settle`).
    fn release(&self, queues: u8) {
        let mut s = self.lock();
        let rest = s.owing & !queues;
        s.owing &= queues;
        if s.owing != 0 {
            self.raise(&mut s);
        }
        s.owing = rest;
        self.settle(&mut s);
    }
    /// Power-off drain once nothing is in flight: a final full sync on a worker (it covers every
    /// completed write), the workers' join, then a quiet device. Backends rely on that contract (the
    /// qcow2 backend clears its dirty bit in this sync); it also refuses a change racing the sync itself.
    pub(super) fn drain_disk(&self, mut pool: Pool, cancel: &AtomicBool) -> Result<()> {
        pool.submit(FINAL_SYNC, Job::Flush(true))?;
        let done = loop {
            if let Some((_, done)) = pool.take().pop() {
                break done;
            }
            if cancel.load(SeqCst) || self.lock().stopped || pool.stalled() {
                return Err(pool.abandon());
            }
            self.wake.wait(Duration::from_millis(10));
        };
        if let Some(error) = done.error {
            return Err(format!("disk shutdown full-sync: {error}"));
        }
        pool.finish()?;
        #[cfg(feature = "testing")]
        self.observe("lane-joined");
        self.drain()
    }

    /// Clear the used ring's NO_NOTIFY, then read the available index: true if heads wait (the queue is notified).
    /// Also while a reset closes `id`: the ring stays the device's until that reset retires, which waits for this.
    fn unsuppress(&self, guest: Guest<'_>, id: Identity) -> Result<bool> {
        let q = self.lock().queues[id.queue];
        let mut avail = [0; 4];
        let mut spans = clear_spans(q, &mut avail);
        let unretired = |s: &State, id: Identity| !s.stopped && s.identity(id.queue) == id;
        if !self.copy_while(guest, id, &mut spans, None, unretired)? {
            return Ok(false);
        }
        Ok(self.unsuppressed(id, &avail))
    }
    /// After a clear of NO_NOTIFY and a read of the available ring's flags and index into `avail`: retire the
    /// suppression (and a reset waiting for it), and notify the queue if the driver published heads not yet
    /// admitted. True if it did.
    fn unsuppressed(&self, id: Identity, avail: &[u8; 4]) -> bool {
        let mut s = self.lock();
        s.suppressed[id.queue] = None;
        let more = u16::from_le_bytes([avail[2], avail[3]]) != s.queues[id.queue].next_avail;
        let rearm = more && s.current(id) && s.accepting(id.queue);
        if rearm {
            s.notified[id.queue] = true;
            self.busy(&mut s);
        }
        self.retire_reset(&mut s);
        self.settle(&mut s);
        rearm
    }
    /// [`Self::admit_queue`] for every request queue, starting at `first`. A pass that admitted moves `first` to the
    /// queue after the last one that did: a queue admits all the shared bounds allow, so the others must come before
    /// it when slots next free up, or a queue that always has heads waiting would take every one of them. True if any
    /// request was admitted.
    fn admit_block(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        pool: &Pool,
        flight: &mut Flight,
        snapshots: &mut [Snapshot],
        first: &mut usize,
    ) -> Result<bool> {
        let (count, mut last) = (snapshots.len(), None);
        for i in 0..count {
            let queue = (*first + i) % count;
            if self.admit_queue(guest, disk, pool, flight, queue, &mut snapshots[queue])? {
                last = Some(queue);
            }
        }
        if let Some(queue) = last {
            *first = (queue + 1) % count;
        }
        Ok(last.is_some())
    }
    /// Admit every published request of `queue` the bounds allow from one metadata snapshot (captured now
    /// unless the last completion window refreshed it), gather their headers and OUT payloads,
    /// and start their disk calls; the first gather window also suppresses the queue's kicks. True if any
    /// request was admitted.
    fn admit_queue(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        pool: &Pool,
        flight: &mut Flight,
        queue: usize,
        snapshot: &mut Snapshot,
    ) -> Result<bool> {
        let (q, id, notified, flag) = {
            let mut s = self.lock();
            self.take_kicks(&mut s);
            let (q, id, notified) = (s.queues[queue], s.identity(queue), s.notified[queue]);
            let flag = s.suppressed[queue].is_none().then_some(q.used);
            let work = notified || snapshot.reusable(q, id);
            let open = s.admission_open() && s.accepting(queue) && !s.stopped;
            if !work || !open || flight.len() >= request_limit(q.size) {
                return Ok(false);
            }
            s.notified[queue] = false;
            (q, id, notified, flag)
        };
        let began = profile::start();
        if notified {
            profile::consumed();
        }
        let ram = &guest.backing.ram;
        let mut invalid = self.check_rings(q, ram).err();
        // A notification may announce heads published after a reused snapshot. With requests in
        // flight, their next completion window refreshes the snapshot and re-arms the queue, so a
        // second capture would only cost a window; with none in flight, capture once more here.
        let mut recapture = notified && snapshot.reusable(q, id) && flight.len() == 0;
        if invalid.is_none()
            && !snapshot.reusable(q, id)
            && !self.capture(guest, snapshot, q, id)?
        {
            self.settle(&mut self.lock());
            return Ok(false);
        }
        // The chains the request bound may admit, in order. A malformed one ends the walk; it fails the device only
        // once every chain before it was admitted (as when each chain was admitted as soon as it was parsed).
        let (mut chains, mut walk, mut malformed) = (Vec::new(), q, None);
        let indirect = self.accepted(INDIRECT_DESC).then_some(BLOCK_QUEUE);
        let limits = self.accepted(F_SIZE_MAX) && self.accepted(F_SEG_MAX);
        while invalid.is_none() && flight.len() + chains.len() < request_limit(q.size) {
            match snapshot.chain_with(walk, indirect) {
                // A table outside RAM is a malformed chain where it stands.
                Ok(Some((_, c)))
                    if c.last().is_some_and(|d| {
                        d.is_indirect() && ram.range(d.addr(), d.len().into()).is_none()
                    }) =>
                {
                    malformed = Some("indirect table outside RAM".into());
                    break;
                }
                Ok(Some(chain)) => chains.push(chain),
                Ok(None) if recapture => {
                    recapture = false;
                    if !self.capture(guest, snapshot, walk, id)? {
                        break;
                    }
                    continue;
                }
                Ok(None) => break,
                Err(e) => {
                    malformed = Some(e);
                    break;
                }
            }
            walk.next_avail = walk.next_avail.wrapping_add(1);
        }
        // Every indirect table in one copy (owned, then parsed like the ring's table).
        let mut tables: Vec<Vec<u8>> = chains
            .iter()
            .map(|(_, c)| match c.last() {
                Some(d) if d.is_indirect() => vec![0; d.len() as usize],
                _ => Vec::new(),
            })
            .collect();
        let mut reads: Vec<Transfer<'_>> = chains
            .iter()
            .zip(tables.iter_mut())
            .filter(|(_, table)| !table.is_empty())
            .map(|((_, c), table)| Transfer::Read {
                gpa: c[c.len() - 1].addr(),
                bytes: table,
            })
            .collect();
        if !reads.is_empty() && !self.copy(guest, id, &mut reads, None)? {
            self.settle(&mut self.lock());
            return Ok(false);
        }
        drop(reads);
        let walked = chains.len();
        let mut admitted = Vec::new();
        let mut next = q;
        let (mut count, mut reserved) = (flight.len(), flight.reserved);
        for ((head, chain), table) in chains.into_iter().zip(tables) {
            let descriptors = if table.is_empty() {
                chain
            } else {
                match indirect_chain(&chain, &table) {
                    Ok(descriptors) => descriptors,
                    Err(e) => {
                        invalid = Some(e);
                        break;
                    }
                }
            };
            let streams = match chain_streams(ram, &descriptors) {
                Ok(streams) => streams,
                Err(e) => {
                    invalid = Some(e);
                    break;
                }
            };
            let bytes = if limits { streams.reservation() } else { streams.reservation_unlimited() };
            if !within_bounds(count, reserved, bytes, q.size) {
                break;
            }
            admitted.push(Admitted {
                id,
                head,
                streams,
                reserved: bytes,
                // Set from the decoded command when the request starts.
                inbound: false,
                reply: None,
                streamed: None,
            });
            next.next_avail = next.next_avail.wrapping_add(1);
            (count, reserved) = (count + 1, reserved + bytes);
        }
        if invalid.is_none() && admitted.len() == walked {
            invalid = malformed;
        }
        if !self.commit_admission(id, next, admitted.len(), invalid, snapshot) {
            return Ok(false);
        }
        profile::count(profile::ADMISSIONS);
        profile::add(profile::ADMITTED, admitted.len() as u64);
        self.start_requests(guest, disk, pool, flight, id, admitted, flag)?;
        profile::since(profile::ADMIT_NS, began);
        Ok(true)
    }
    /// Make admission visible under the lock: consume the admitted heads and count them in
    /// flight, unless a reset or power-off overtook them (then none is admitted). A malformed
    /// head after them fails the device; they still complete. True if any was admitted.
    fn commit_admission(
        &self,
        id: Identity,
        next: Queue,
        count: usize,
        invalid: Option<String>,
        snapshot: &mut Snapshot,
    ) -> bool {
        let mut s = self.lock();
        let admitted = count > 0 && s.current(id) && s.accepting(id.queue);
        if admitted {
            s.queues[id.queue].next_avail = next.next_avail;
            s.in_flight.extend(std::iter::repeat_n(id, count));
            self.busy(&mut s);
        }
        if let Some(reason) = invalid {
            snapshot.discard();
            eprintln!("virtio: {reason}");
            if s.current(id) {
                self.fail(&mut s);
            }
        }
        self.settle(&mut s);
        admitted
    }
    /// Gather the admitted requests' readable streams (header, then OUT data) in as few windows
    /// as the window bounds allow, decode them and start their disk calls; a request answered
    /// without one is answered at once. A request whose gather window a reset overtook (and
    /// every later one) retires unanswered. With `flag` (the used ring), the first window also
    /// sets NO_NOTIFY there (recorded before the requests can retire, so a reset waits for its clear).
    #[allow(clippy::too_many_arguments)]
    fn start_requests(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        pool: &Pool,
        flight: &mut Flight,
        id: Identity,
        admitted: Vec<Admitted>,
        flag: Option<u64>,
    ) -> Result<()> {
        let features = self.lock().features;
        let (starts, flagged) = if features & LIMITS == LIMITS {
            let mut readable: Vec<Vec<u8>> = admitted
                .iter()
                .map(|r| vec![0; r.streams.gathered_len()])
                .collect();
            let (gathered, flagged) = self.gather_streams(guest, id, &admitted, &mut readable, flag)?;
            // Each gathered buffer moves into its decoded command (an OUT job keeps its payload).
            let starts: Vec<Start> = admitted[..gathered]
                .iter()
                .zip(readable)
                .map(|(request, bytes)| start(&request.streams, bytes, disk, features))
                .collect();
            (starts, flagged)
        } else {
            self.start_unlimited(guest, disk, pool, id, &admitted, flag, features)?
        };
        let mut s = self.lock();
        if flagged {
            s.suppressed[id.queue] = Some(id);
        }
        // Submission and reset admission are ordered, but no native call holds this lock.
        let live = s.current(id);
        let mut jobs = Vec::new();
        let mut requests = admitted.into_iter();
        for (start, mut request) in starts.into_iter().zip(requests.by_ref()) {
            if !live {
                s.retire(id);
                continue;
            }
            let job = match start {
                Start::Call(job) => {
                    request.inbound = matches!(job, Job::Read(..));
                    Some(job)
                }
                Start::Answer(reply) => {
                    request.reply = Some(reply);
                    None
                }
                Start::Streamed(status, used) => {
                    request.reply = Some(Reply::without_data(status));
                    request.streamed = Some(used);
                    None
                }
            };
            let slot = flight.insert(request);
            if let Some(job) = job {
                profile::submitted(slot);
                jobs.push((slot, job));
            }
        }
        // A lone request in flight with a plain read or write (no sync) makes its call here, outside the lock: no
        // hand-off to a worker and back. Kicks stay suppressed meanwhile; the completion re-reads
        // the ring. Like a worker's call, it runs even if a reset arrives before it starts.
        // Not while another queue has been notified: its requests would wait behind this call instead of joining it
        // on the workers. Not while an interrupt is held: the hold's limits are checked only after the call returns.
        let others = (0..self.profile.queue_count())
            .any(|q| q != id.queue && (s.notified[q] || self.kicks[q].load(SeqCst) != 0));
        let lone = !others
            && s.owing == 0
            && flight.len() == 1
            && matches!(jobs[..], [(_, Job::Read(..) | Job::Write(_, _, false))]);
        if !lone {
            for (slot, job) in jobs.drain(..) {
                pool.submit(slot, job)?;
            }
        }
        for request in requests {
            s.retire(request.id);
        }
        self.retire_reset(&mut s);
        self.settle(&mut s);
        drop(s);
        if let Some((slot, job)) = jobs.pop() {
            profile::count(profile::INLINE);
            pool.inline(slot, job);
        }
        Ok(())
    }
    /// Read each request's gathered stream into `readable` in packed windows, the first one
    /// also writing NO_NOTIFY to `flag` (the used ring's flags). Returns how many leading
    /// requests were gathered (all, unless a reset overtook a window) and whether the flag was.
    fn gather_streams(
        &self,
        guest: Guest<'_>,
        id: Identity,
        admitted: &[Admitted],
        readable: &mut [Vec<u8>],
        mut flag: Option<u64>,
    ) -> Result<(usize, bool)> {
        let reads: Vec<Vec<Transfer<'_>>> = admitted
            .iter()
            .zip(readable.iter_mut())
            .map(|(request, bytes)| {
                let extents = slice(&request.streams.readable, 0, bytes.len());
                gather(extents.iter().map(|e| (e.gpa, e.len)), bytes)
            })
            .collect();
        let costs: Vec<Cost> = reads.iter().map(|r| Cost::of(r)).collect();
        let mut reads = reads.into_iter();
        let (mut gathered, mut flagged) = (0, false);
        // Every window leaves room for the flag write.
        let flag_cost = Cost { spans: 1, bytes: 2 };
        for window in pack(&costs, flag_cost) {
            let mut spans: Vec<Transfer<'_>> =
                reads.by_ref().take(window.len()).flatten().collect();
            let flagging = flag.take();
            if let Some(gpa) = flagging {
                spans.push(Transfer::Write {
                    gpa,
                    bytes: &NO_NOTIFY,
                });
            }
            if !spans.is_empty() && !self.copy(guest, id, &mut spans, None)? {
                break;
            }
            flagged |= flagging.is_some();
            gathered = window.end;
        }
        Ok((gathered, flagged))
    }
    /// [`Self::start_requests`]' gather and decode for a driver without the limits ([`LIMITS`]): a request's buffers
    /// may be of any number and length and its data of any size, so each request is taken by itself and nothing is
    /// allocated in proportion to it.
    /// - Its 16-byte header is read first (the first copy of all also writes NO_NOTIFY to `flag`), and the request is
    ///   judged from the header and the chain's lengths alone, before any of its data is read: a kind the device does
    ///   not have is UNSUPP; a write to a read-only disk, data that is not whole sectors or passes the disk's end, a
    ///   buffer over a limit the driver did accept (one of the two), and a request of the wrong shape for its kind
    ///   are IOERR.
    /// - Data of at most [`MAX_DATA`] goes the way of a request within the limits: an IN starts its disk call, an OUT
    ///   (or any other kind) has its readable stream read, in [`pieces`], and is decoded by [`start`]; its completion
    ///   fits one window.
    /// - More data is streamed here, on the owner: piece by piece (at most [`MAX_DATA`] bytes, one buffer) between
    ///   the disk and the guest's buffers, each piece's disk call made before its copy into the guest (IN) or after
    ///   its copy out of it (OUT). The first failed call ends it with IOERR and used length 0 for an IN: no later
    ///   piece is tried. The status byte is written once, by the request's completion, after all its data. While a
    ///   request is streamed the owner serves nothing else (other queues' completions wait for it).
    ///
    /// Returns the starts of the leading requests served (all, unless a reset overtook a copy) and whether the flag
    /// was written.
    #[allow(clippy::too_many_arguments)]
    fn start_unlimited(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        pool: &Pool,
        id: Identity,
        admitted: &[Admitted],
        mut flag: Option<u64>,
        features: u64,
    ) -> Result<(Vec<Start>, bool)> {
        let mut starts = Vec::with_capacity(admitted.len());
        let mut flagged = false;
        let ioerr = || Start::Answer(Reply::without_data(S_IOERR));
        let unsupp = || Start::Answer(Reply::without_data(S_UNSUPP));
        // A DISCARD's or WRITE_ZEROES' shape: `body` readable bytes after the header, `inbound` IN data bytes.
        let punch_shaped = |body: usize, inbound: usize| {
            body != 0 && body % 16 == 0 && body / 16 <= MAX_RANGES && inbound == 0
        };
        for request in admitted {
            let streams = &request.streams;
            let total = streams.readable_len();
            let head = slice(&streams.readable, 0, total.min(HEADER));
            let Some(header) = self.gather_one(guest, id, &head, &mut flag, &mut flagged)? else {
                break;
            };
            if header.len() < HEADER {
                starts.push(ioerr());
                continue;
            }
            let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
            let sector = u64::from_le_bytes(header[8..16].try_into().unwrap());
            // The file offset of `n` bytes of data at `sector`: whole sectors, inside the disk.
            let ranged = |n: usize| {
                sector.checked_mul(SECTOR).filter(|offset| {
                    n as u64 % SECTOR == 0 && offset.checked_add(n as u64).is_some_and(|end| end <= disk.capacity)
                })
            };
            let inbound = streams.writable_data_len();
            let outbound = total - HEADER;
            let offered = |feature: u64| features & feature != 0;
            let start = match kind {
                // An IN is its header alone; more readable bytes are refused unread.
                T_IN if total != HEADER => ioerr(),
                T_IN if inbound > MAX_DATA => {
                    let shape = shape_valid(&slice(&streams.writable, 0, inbound), features);
                    match ranged(inbound).filter(|_| shape) {
                        None => ioerr(),
                        Some(offset) => match self.stream_read(guest, id, pool, streams, offset, inbound)? {
                            None => break,
                            Some(S_OK) => Start::Streamed(S_OK, (inbound + 1) as u32),
                            Some(status) => Start::Streamed(status, 0),
                        },
                    }
                }
                // Refused before any of its data is read.
                T_OUT if disk.read_only || ranged(outbound).is_none() => ioerr(),
                T_OUT if outbound > MAX_DATA => {
                    if !shape_valid(&slice(&streams.readable, HEADER, outbound), features) {
                        ioerr()
                    } else {
                        let offset = ranged(outbound).expect("checked above");
                        let stable = !offered(F_FLUSH);
                        match self.stream_write(guest, id, pool, streams, offset, outbound, stable)? {
                            None => break,
                            Some(status) => Start::Streamed(status, u32::from(inbound == 0)),
                        }
                    }
                }
                // Judged from their shape, as `Streams::decode` judges them: a FLUSH and a GET_ID are a header alone,
                // a DISCARD or WRITE_ZEROES up to MAX_RANGES 16-byte ranges and no IN data.
                T_FLUSH if offered(F_FLUSH) && total != HEADER => ioerr(),
                T_GET_ID if total != HEADER => ioerr(),
                T_DISCARD if offered(F_DISCARD) && !punch_shaped(outbound, inbound) => ioerr(),
                T_WRITE_ZEROES if offered(F_WRITE_ZEROES) && !punch_shaped(outbound, inbound) => ioerr(),
                // A kind the device does not have (or did not offer) is unsupported whatever comes with it.
                T_FLUSH if !offered(F_FLUSH) => unsupp(),
                T_DISCARD if !offered(F_DISCARD) => unsupp(),
                T_WRITE_ZEROES if !offered(F_WRITE_ZEROES) => unsupp(),
                // What is left has a readable stream of at most MAX_DATA + HEADER: read the rest of it (nothing, for
                // a header alone) and decode as a request within the limits.
                T_IN | T_FLUSH | T_GET_ID => start(streams, header, disk, features),
                T_OUT | T_DISCARD | T_WRITE_ZEROES => {
                    let Some(bytes) = self.gather_one(guest, id, &streams.readable, &mut flag, &mut flagged)? else {
                        break;
                    };
                    start(streams, bytes, disk, features)
                }
                _ => unsupp(),
            };
            starts.push(start);
        }
        Ok((starts, flagged))
    }
    /// Read `extents` (at most [`MAX_DATA`] + [`HEADER`] bytes in all) into one buffer, in [`pieces`], one copy each;
    /// the first copy also writes NO_NOTIFY to `flag` when it holds an address (then cleared, `flagged` set), even
    /// with nothing to read. `None`: a reset overtook a copy.
    fn gather_one(
        &self,
        guest: Guest<'_>,
        id: Identity,
        extents: &[Extent],
        flag: &mut Option<u64>,
        flagged: &mut bool,
    ) -> Result<Option<Vec<u8>>> {
        let mut bytes = vec![0; length(extents)];
        let mut rest = &mut bytes[..];
        // With nothing to read, the flag's copy alone.
        let lone_flag = (length(extents) == 0 && flag.is_some()).then(Vec::new);
        for part in pieces(extents).chain(lone_flag) {
            let n = part.iter().map(|p| p.1).sum();
            let (now, later) = rest.split_at_mut(n);
            rest = later;
            let mut spans = gather(part.into_iter(), now);
            let flagging = flag.take();
            if let Some(gpa) = flagging {
                spans.push(Transfer::Write {
                    gpa,
                    bytes: &NO_NOTIFY,
                });
            }
            if !self.copy(guest, id, &mut spans, None)? {
                return Ok(None);
            }
            *flagged |= flagging.is_some();
        }
        Ok(Some(bytes))
    }
    /// Stream an IN of `len` bytes at file `offset` into the request's buffers: per piece, one disk read into a
    /// buffer of the piece's size, then one copy into the guest. Each copy ends with a one-byte read of the piece's
    /// first byte as its publication: a windowless copy lets its publication through only once every vCPU holding
    /// translated code of a written page has dropped it or is parked (`Backing::copy_guest_windowless`), so every
    /// piece has that guarantee before the next is written and before the completion publishes the used index, as
    /// the data of a request within the limits has in its completion's window. The status: OK, or IOERR at the
    /// first failed read (the pieces before it are in the guest's buffers; the driver is told no byte is valid).
    /// `None`: a reset overtook a copy.
    fn stream_read(
        &self,
        guest: Guest<'_>,
        id: Identity,
        pool: &Pool,
        streams: &Streams,
        mut offset: u64,
        len: usize,
    ) -> Result<Option<u8>> {
        for part in pieces(&slice(&streams.writable, 0, len)) {
            let n: usize = part.iter().map(|p| p.1).sum();
            let done = pool.call(Job::Read(offset, n))?;
            if let Some(e) = done.error {
                if e != STICKY {
                    eprintln!("virtio-block: {e}");
                }
                return Ok(Some(S_IOERR));
            }
            let first = part[0].0;
            let mut rest = &done.data[..];
            let mut spans: Vec<Transfer<'_>> = part
                .into_iter()
                .map(|(gpa, n)| {
                    let (now, later) = rest.split_at(n);
                    rest = later;
                    Transfer::Write { gpa, bytes: now }
                })
                .collect();
            let publish = spans.len();
            let mut settled = [0u8; 1];
            spans.push(Transfer::Read {
                gpa: first,
                bytes: &mut settled,
            });
            if !self.copy(guest, id, &mut spans, Some(publish))? {
                return Ok(None);
            }
            offset += n as u64;
        }
        Ok(Some(S_OK))
    }
    /// Stream an OUT of `len` bytes (the readable stream after the header) to file `offset`: per piece, one copy out
    /// of the guest into a buffer of the piece's size, then one disk write; `stable` (no FLUSH negotiated): one sync
    /// after the last. The status: OK, or IOERR at the first failed call (no later piece is read or written).
    /// `None`: a reset overtook a copy.
    #[allow(clippy::too_many_arguments)]
    fn stream_write(
        &self,
        guest: Guest<'_>,
        id: Identity,
        pool: &Pool,
        streams: &Streams,
        mut offset: u64,
        len: usize,
        stable: bool,
    ) -> Result<Option<u8>> {
        for part in pieces(&slice(&streams.readable, HEADER, len)) {
            let n: usize = part.iter().map(|p| p.1).sum();
            let mut bytes = vec![0; n];
            let mut spans = gather(part.into_iter(), &mut bytes);
            if !self.copy(guest, id, &mut spans, None)? {
                return Ok(None);
            }
            drop(spans);
            if let Some(e) = pool.call(Job::Write(offset, bytes, false))?.error {
                if e != STICKY {
                    eprintln!("virtio-block: {e}");
                }
                return Ok(Some(S_IOERR));
            }
            offset += n as u64;
        }
        // Write-through (no FLUSH negotiated): one sync after the last piece, as one write of the whole has.
        if stable && let Some(e) = pool.call(Job::Flush(false))?.error {
            if e != STICKY {
                eprintln!("virtio-block: {e}");
            }
            return Ok(Some(S_IOERR));
        }
        Ok(Some(S_OK))
    }
    /// Complete every answered request, in answering order, in as few windows as the window
    /// bounds allow. Each window publishes whole requests: their data and status, their used
    /// elements in the next used slots, one used index, then reads the available ring's flags
    /// and index; the last also reads the queue's metadata as the next admission's snapshot when
    /// it fits. The number of requests completed.
    fn complete_answered(
        &self,
        guest: Guest<'_>,
        disk: &Disk,
        flight: &mut Flight,
        snapshots: &mut [Snapshot],
        holds: &mut Holds,
    ) -> Result<usize> {
        if flight.answered.is_empty() {
            return Ok(0);
        }
        #[cfg(feature = "testing")]
        if disk
            .control()
            .is_some_and(|c| !c.completion_allowed(flight.answered.len()))
        {
            return Ok(0);
        }
        #[cfg(not(feature = "testing"))]
        let _ = disk;
        let began = profile::start();
        let answered = flight.take_answered();
        let count = answered.len();
        profile::count(profile::COMPLETIONS);
        profile::add(profile::COMPLETED, answered.len() as u64);
        // Each queue's requests complete on its own rings: one batch per incarnation (one per queue in flight),
        // in answering order within it.
        let mut batches: Vec<Vec<Admitted>> = Vec::new();
        for request in answered {
            match batches.iter_mut().find(|b| b[0].id == request.id) {
                Some(batch) => batch.push(request),
                None => batches.push(vec![request]),
            }
        }
        debug_assert!(
            (0..batches.len()).all(|i| batches[i + 1..]
                .iter()
                .all(|b| b[0].id.queue != batches[i][0].id.queue)),
            "one incarnation of a queue in flight"
        );
        for batch in batches {
            let queue = batch[0].id.queue;
            self.complete_batch(guest, flight, &mut snapshots[queue], batch, holds)?;
        }
        profile::since(profile::COMPLETE_NS, began);
        Ok(count)
    }
    /// [`Self::complete_answered`] for the answered requests of one incarnation.
    fn complete_batch(
        &self,
        guest: Guest<'_>,
        flight: &Flight,
        snapshot: &mut Snapshot,
        batch: Vec<Admitted>,
        holds: &mut Holds,
    ) -> Result<()> {
        let id = batch[0].id;
        // Decided once for the batch: its interrupt is held, and so its queue's kicks stay suppressed ([`Hold`]).
        let hold =
            hold().is_some() && self.target_running(guest, id.queue) && holds.wants(id.queue);
        if hold {
            holds.held(id.queue, batch.len());
        }
        let completions: Vec<_> = batch.iter().map(Admitted::completion).collect();
        let element = Cost { spans: 1, bytes: 8 };
        let costs: Vec<Cost> = completions
            .iter()
            .map(|(writes, _)| Cost::of(writes).plus(element))
            .collect();
        // The used index, the available ring's flags and index, and room for clearing NO_NOTIFY.
        let overhead = Cost { spans: 3, bytes: 8 };
        let windows = pack(&costs, overhead);
        let last = windows.len() - 1;
        let mut completions = completions.into_iter();
        for (i, window) in windows.into_iter().enumerate() {
            let q = self.lock().queues[id.queue];
            let heads = batch[window.clone()].iter().map(|r| r.head);
            let (writes, lens): (Vec<_>, Vec<_>) = completions.by_ref().take(window.len()).unzip();
            let mut used = Used::new(q, heads.zip(lens));
            let mut transfers: Vec<Transfer<'_>> = writes.into_iter().flatten().collect();
            // The completion leaving none of the queue's requests in flight clears NO_NOTIFY in its body: the publication's
            // read of the available index follows a full barrier, and `retire_window` rearms.
            let clear = i == last
                && !hold
                && !flight.holds(id.queue)
                && self.lock().suppressed[id.queue] == Some(id);
            if clear {
                transfers.push(Transfer::Write {
                    gpa: q.used,
                    bytes: &NOTIFY,
                });
            }
            let publish = used.publish(q, &mut transfers);
            let refresh = i == last
                && Cost::of(&transfers)
                    .plus(Cost::of(&snapshot.reads(q)))
                    .fits();
            if refresh {
                transfers.extend(snapshot.reads(q));
            }
            let granted = self.copy(guest, id, &mut transfers, Some(publish))?;
            drop(transfers);
            // Before the window's requests retire: a reset of `id` waits for whichever clear comes.
            if granted && clear {
                self.lock().suppressed[id.queue] = None;
            }
            match (granted, refresh) {
                (true, true) => snapshot.captured(id),
                (false, _) => snapshot.discard(),
                (true, false) => {}
            }
            self.retire_window(id, &used, granted, snapshot, hold);
        }
        Ok(())
    }
    /// Retire one completion window's requests. A granted window advances the used index, may
    /// interrupt, and rearms the queue if the driver published more than has been admitted (or
    /// the snapshot holds unadmitted heads); an ungranted one (a reset overtook it) only drops
    /// them.
    fn retire_window(
        &self,
        id: Identity,
        used: &Used,
        granted: bool,
        snapshot: &Snapshot,
        hold: bool,
    ) {
        #[cfg(feature = "testing")]
        if granted {
            for _ in 0..used.count() {
                self.observe("commit");
            }
        }
        let mut s = self.lock();
        if granted {
            let queue = &mut s.queues[id.queue];
            queue.next_used = queue.next_used.wrapping_add(used.count());
            let q = *queue;
            self.interrupt(&mut s, id, used, hold);
            if s.current(id) && s.accepting(id.queue) {
                // Keep both notifications arriving after admission and already-captured heads,
                // even if completion writes aliased the live available index.
                let more = used.avail_index() != q.next_avail || snapshot.reusable(q, id);
                s.notified[id.queue] |= more;
            }
        }
        for _ in 0..used.count() {
            s.retire(id);
        }
        self.retire_reset(&mut s);
        self.settle(&mut s);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn owner_spin_follows_the_waits() {
        let (us, max) = (Duration::from_micros, Duration::from_micros(100));
        // A kick just after the owner slept opens the window; a kick caught inside the spin keeps it; a timeout or a
        // long sleep halves it, and it closes below the minimum.
        assert_eq!(owner_spin(us(0), us(0), us(30), true, max), OWNER_SPIN_MIN);
        assert_eq!(owner_spin(us(40), us(40), us(100), true, max), us(80));
        assert_eq!(owner_spin(us(80), us(80), us(100), true, max), max);
        assert_eq!(owner_spin(us(40), us(40), us(15), true, max), us(40));
        assert_eq!(
            owner_spin(us(40), us(40), Duration::from_millis(10), false, max),
            us(20)
        );
        assert_eq!(owner_spin(us(40), us(40), us(401), true, max), us(20));
        assert_eq!(owner_spin(us(10), us(10), us(500), true, max), us(0));
        // Without a spin, a kick soon after the owner slept opens the window as well; a bell already rung when the
        // wait began changes nothing.
        assert_eq!(owner_spin(us(40), us(0), us(30), true, max), us(80));
        assert_eq!(owner_spin(us(40), us(0), us(0), true, max), us(40));
        // The default cap is none: the window never opens.
        assert_eq!(
            owner_spin(us(0), us(0), us(30), true, OWNER_SPIN_MAX),
            us(0)
        );
    }

    use super::*;
    use std::sync::atomic::AtomicUsize;
    struct Script {
        returns: Mutex<VecDeque<std::io::Result<usize>>>,
        calls: Mutex<Vec<(u64, usize)>>,
        /// Each sync's `full`.
        syncs: Mutex<Vec<bool>>,
        fail_sync: bool,
    }
    impl Script {
        fn calls(&self) -> Vec<(u64, usize)> {
            self.calls.lock().unwrap().clone()
        }
        fn syncs(&self) -> Vec<bool> {
            self.syncs.lock().unwrap().clone()
        }
    }
    impl Calls for Script {
        fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
            Ok(())
        }
        fn read(&self, b: &mut [u8], o: u64) -> std::io::Result<usize> {
            b.fill(0xa5);
            self.write(b, o)
        }
        fn write(&self, b: &[u8], o: u64) -> std::io::Result<usize> {
            self.calls.lock().unwrap().push((o, b.len()));
            self.returns.lock().unwrap().pop_front().unwrap()
        }
        fn sync(&self, full: bool) -> std::io::Result<()> {
            self.syncs.lock().unwrap().push(full);
            if self.fail_sync {
                Err(std::io::Error::other("sync failed"))
            } else {
                Ok(())
            }
        }
    }
    fn script(returns: Vec<std::io::Result<usize>>) -> Script {
        Script {
            returns: Mutex::new(returns.into()),
            calls: Mutex::default(),
            syncs: Mutex::default(),
            fail_sync: false,
        }
    }
    #[test]
    fn a_failed_host_sync_fails_every_later_sync_but_a_failed_write_does_not() {
        /// The first `n` syncs fail; a write at offset 0 fails.
        struct Fails(AtomicUsize, Mutex<Vec<bool>>);
        impl Calls for Fails {
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn write(&self, b: &[u8], o: u64) -> std::io::Result<usize> {
                if o == 0 {
                    return Err(std::io::Error::from_raw_os_error(28));
                }
                Ok(b.len())
            }
            fn sync(&self, full: bool) -> std::io::Result<()> {
                self.1.lock().unwrap().push(full);
                match self.0.fetch_sub(1, SeqCst) {
                    0 => {
                        self.0.store(0, SeqCst);
                        Ok(())
                    }
                    _ => Err(std::io::Error::from_raw_os_error(5)),
                }
            }
        }
        let sticky = |n| Sticky::new(Fails(AtomicUsize::new(n), Mutex::default()));
        // A failed write is reported once; the FLUSH after it covers no lost completed write: OK.
        let s = sticky(0);
        assert!(
            execute(&s, Job::Write(0, vec![1; 512], false))
                .error
                .is_some()
        );
        assert!(execute(&s, Job::Flush(false)).error.is_none());
        // One failed sync: every later FLUSH, write-through OUT and the power-off full sync fail, with no call.
        let s = sticky(1);
        assert!(
            execute(&s, Job::Write(512, vec![1; 512], false))
                .error
                .is_none()
        );
        assert!(execute(&s, Job::Flush(false)).error.is_some());
        assert!(execute(&s, Job::Flush(false)).error.is_some());
        assert!(
            execute(&s, Job::Write(512, vec![1; 512], true))
                .error
                .is_some()
        );
        assert!(execute(&s, Job::Flush(true)).error.is_some());
        assert_eq!(*s.calls.1.lock().unwrap(), [false]);
        // Reads and plain writes still work.
        assert!(execute(&s, Job::Read(512, 512)).error.is_none());
        assert!(
            execute(&s, Job::Write(512, vec![1; 512], false))
                .error
                .is_none()
        );
    }
    #[test]
    fn a_sync_racing_a_failing_one_also_fails() {
        /// The first sync waits (at most 300 ms) for a second to enter the host, then fails; a second would succeed.
        struct Racing(Mutex<usize>, Condvar);
        impl Calls for Racing {
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&self, _: &mut [u8], _: u64) -> std::io::Result<usize> {
                unreachable!()
            }
            fn write(&self, _: &[u8], _: u64) -> std::io::Result<usize> {
                unreachable!()
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                let mut entered = self.0.lock().unwrap();
                *entered += 1;
                if *entered > 1 {
                    self.1.notify_all();
                    return Ok(());
                }
                let _ = self
                    .1
                    .wait_timeout_while(entered, Duration::from_millis(300), |n| *n < 2)
                    .unwrap();
                Err(std::io::Error::from_raw_os_error(5))
            }
        }
        let s = Arc::new(Sticky::new(Racing(Mutex::new(0), Condvar::new())));
        let first = {
            let s = s.clone();
            std::thread::spawn(move || s.sync(false))
        };
        while *s.calls.0.lock().unwrap() == 0 {
            std::thread::yield_now();
        }
        // The first is inside its host call: the second must wait for it, then fail without a call.
        assert!(s.sync(false).is_err());
        assert!(first.join().unwrap().is_err());
        assert_eq!(*s.calls.0.lock().unwrap(), 1);
    }
    #[test]
    fn the_pool_applies_the_sticky_rule() {
        let mut native = script(vec![]);
        native.fail_sync = true;
        let native = Arc::new(native);
        let bell = Arc::new(Bell::default());
        let pool = Pool::spawn(Scripted(native.clone()), bell.clone()).unwrap();
        for slot in 0..3 {
            pool.submit(slot, Job::Flush(slot == 2)).unwrap();
            let done = results(&pool, &bell, 1);
            assert!(done[0].1.error.is_some(), "slot {slot}");
        }
        // Only the first reached the host.
        assert_eq!(native.syncs(), [false]);
        pool.finish().unwrap();
    }
    /// Wait (at most 2 s) until `pool` has finished `n` more jobs.
    fn results(pool: &Pool, bell: &Bell, n: usize) -> Vec<(usize, Done)> {
        let mut done = Vec::new();
        let start = Instant::now();
        while done.len() < n && start.elapsed() < Duration::from_secs(2) {
            done.extend(pool.take());
            bell.wait(Duration::from_millis(10));
        }
        assert_eq!(done.len(), n);
        done
    }
    #[test]
    fn abandoned_blocked_worker_retains_only_owned_resources_until_it_retires() {
        struct Blocked {
            started: Mutex<mpsc::Sender<()>>,
            release: Mutex<Receiver<()>>,
            retired: Mutex<mpsc::Sender<()>>,
        }
        impl Drop for Blocked {
            fn drop(&mut self) {
                let _ = self.retired.lock().unwrap().send(());
            }
        }
        impl Calls for Blocked {
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
                self.started.lock().unwrap().send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(b.len())
            }
            fn write(&self, _: &[u8], _: u64) -> std::io::Result<usize> {
                unreachable!()
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (started, wait) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (retired, ended) = mpsc::channel();
        let blocked = Blocked {
            started: Mutex::new(started),
            release: Mutex::new(blocked),
            retired: Mutex::new(retired),
        };
        let mut pool = Pool::spawn(blocked, Arc::default()).unwrap();
        pool.submit(0, Job::Read(0, 512)).unwrap();
        wait.recv_timeout(Duration::from_secs(1)).unwrap();
        pool.submit(1, Job::Read(512, 512)).unwrap(); // queued behind nothing, yet never run
        let _ = pool.abandon();
        drop(pool);
        assert!(ended.try_recv().is_err()); // abandonment did not free a native call's storage
        release.send(()).unwrap();
        ended.recv_timeout(Duration::from_secs(1)).unwrap(); // no blocked completion send
        assert!(wait.try_recv().is_err()); // the job queued at abandonment never started
    }
    #[test]
    fn a_pool_dropped_by_an_owner_error_runs_no_queued_job() {
        /// Every read blocks until the gate opens; every call is counted.
        #[derive(Default)]
        struct Gated {
            calls: AtomicUsize,
            open: Mutex<bool>,
            signal: Condvar,
        }
        impl Calls for Arc<Gated> {
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
                self.calls.fetch_add(1, SeqCst);
                let open = self.open.lock().unwrap();
                drop(self.signal.wait_while(open, |o| !*o).unwrap());
                Ok(b.len())
            }
            fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
                self.calls.fetch_add(1, SeqCst);
                Ok(b.len())
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                Ok(())
            }
        }
        let gated = Arc::new(Gated::default());
        let pool = Pool::spawn(gated.clone(), Arc::default()).unwrap();
        for slot in 0..WORKERS {
            pool.submit(slot, Job::Read(0, 512)).unwrap();
        }
        let start = Instant::now();
        while gated.calls.load(SeqCst) < WORKERS && start.elapsed() < Duration::from_secs(1) {
            std::thread::yield_now();
        }
        // Every worker is busy, so this write stays queued.
        pool.submit(WORKERS, Job::Write(0, vec![1; 512], false))
            .unwrap();
        drop(pool); // as an owner's `?` exit does, without abandon or finish
        *gated.open.lock().unwrap() = true;
        gated.signal.notify_all();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            gated.calls.load(SeqCst),
            WORKERS,
            "a queued write ran after the drop"
        );
    }
    #[test]
    fn discard_and_write_zeroes_decode_their_segments() {
        let path = std::env::temp_dir().join(format!("natemu-discard-decode-{}", std::process::id()));
        std::fs::write(&path, vec![0; 1 << 20]).unwrap();
        let disk = Disk::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let segment = |sector: u64, sectors: u32, flags: u32| {
            [sector.to_le_bytes().as_slice(), &sectors.to_le_bytes(), &flags.to_le_bytes()].concat()
        };
        let request = |kind: u32, segments: &[Vec<u8>]| {
            let mut bytes = header(kind, 0);
            segments.iter().for_each(|s| bytes.extend(s));
            let streams = Streams::new(&[desc(0, bytes.len() as u32, false), desc(900, 1, true)]).unwrap();
            (streams, bytes)
        };
        let (s, b) = request(T_DISCARD, &[segment(8, 8, 0), segment(2040, 8, 0)]);
        assert!(matches!(start(&s, b, &disk, FEATURES), Start::Call(Job::Punch(r, false)) if r == [(4096, 4096), (2040 * 512, 4096)]));
        let (s, b) = request(T_WRITE_ZEROES, &[segment(1, 3, F_UNMAP)]);
        assert!(matches!(start(&s, b, &disk, FEATURES), Start::Call(Job::Punch(r, true)) if r == [(512, 1536)]));
        let status = |s: &Streams, b: Vec<u8>, features| match start(s, b, &disk, features) {
            Start::Answer(reply) => reply.status[0],
            _ => panic!("started a call"),
        };
        // UNMAP is WRITE_ZEROES's only flag; a range past the end, an empty one or an IN buffer is malformed; not
        // negotiated, the type is unsupported.
        let (s, b) = request(T_DISCARD, &[segment(8, 8, F_UNMAP)]);
        assert_eq!(status(&s, b, FEATURES), S_UNSUPP);
        let (s, b) = request(T_DISCARD, &[segment(2040, 16, 0)]);
        assert_eq!(status(&s, b, FEATURES), S_IOERR);
        let (s, b) = request(T_WRITE_ZEROES, &[segment(8, 0, 0)]);
        assert_eq!(status(&s, b, FEATURES), S_IOERR);
        let (s, b) = request(T_DISCARD, &[]);
        assert_eq!(status(&s, b, FEATURES), S_IOERR);
        let (s, b) = request(T_DISCARD, &[segment(8, 8, 0)]);
        assert_eq!(status(&s, b, FEATURES & !F_DISCARD), S_UNSUPP);
        let mut b = header(T_DISCARD, 0);
        b.extend(segment(8, 8, 0));
        let s = Streams::new(&[desc(0, b.len() as u32, false), desc(500, 512, true), desc(900, 1, true)]).unwrap();
        assert_eq!(status(&s, b, FEATURES), S_IOERR);
    }
    #[test]
    fn a_discard_job_and_a_write_zeroes_job_reach_their_own_backend_calls() {
        #[derive(Default)]
        struct Rec(Mutex<Vec<(&'static str, u64, u64)>>);
        impl Calls for Rec {
            fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                Ok(())
            }
            fn discard(&self, o: u64, l: u64) -> std::io::Result<()> {
                self.0.lock().unwrap().push(("discard", o, l));
                Ok(())
            }
            fn write_zeroes(&self, o: u64, l: u64) -> std::io::Result<()> {
                self.0.lock().unwrap().push(("zeroes", o, l));
                Err(std::io::Error::other("zeroes failed"))
            }
        }
        let rec = Rec::default();
        assert!(execute(&rec, Job::Punch(vec![(4096, 8192), (0, 512)], false)).error.is_none());
        let done = execute(&rec, Job::Punch(vec![(512, 1024), (0, 512)], true));
        assert_eq!(done.error.as_deref(), Some("zeroes failed"), "stops at the first failing range");
        assert_eq!(
            *rec.0.lock().unwrap(),
            [("discard", 4096, 8192), ("discard", 0, 512), ("zeroes", 512, 1024)]
        );
    }
    #[test]
    fn a_read_only_image_offers_no_flush_discard_or_write_zeroes_and_refuses_writes() {
        let path = std::env::temp_dir().join(format!("natemu-ro-device-{}", std::process::id()));
        std::fs::write(&path, vec![0; 1 << 16]).unwrap();
        let rw = Disk::open(&path).unwrap();
        assert_eq!(rw.features() & (F_RO | F_FLUSH | F_DISCARD | F_WRITE_ZEROES), F_FLUSH | F_DISCARD | F_WRITE_ZEROES);
        drop(rw);
        let disk = Disk::new(crate::disk::open(&path, true, None).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(disk.features() & (F_RO | F_FLUSH | F_DISCARD | F_WRITE_ZEROES), F_RO);
        let on = disk.features();
        let (s, b) = (Streams::new(&[desc(0, 528, false), desc(900, 1, true)]).unwrap(), {
            let mut b = header(T_OUT, 0);
            b.extend([1; 512]);
            b
        });
        assert!(matches!(start(&s, b, &disk, on), Start::Answer(Reply { status: [S_IOERR], .. })));
        let s = Streams::new(&[desc(0, 16, false), desc(900, 1, true)]).unwrap();
        assert!(matches!(start(&s, header(T_FLUSH, 0), &disk, on), Start::Answer(Reply { status: [S_UNSUPP], .. })));
        let mut b = header(T_DISCARD, 0);
        b.extend([0; 16]);
        let s = Streams::new(&[desc(0, 32, false), desc(900, 1, true)]).unwrap();
        assert!(matches!(start(&s, b, &disk, on), Start::Answer(Reply { status: [S_UNSUPP], .. })));
        // Forced past the offer, a discard is still an I/O error.
        let mut b = header(T_DISCARD, 0);
        b.extend([0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0]);
        let s = Streams::new(&[desc(0, 32, false), desc(900, 1, true)]).unwrap();
        assert!(matches!(start(&s, b, &disk, FEATURES), Start::Answer(Reply { status: [S_IOERR], .. })));
    }
    #[test]
    fn decoded_out_payload_moves_into_its_job() {
        let path = std::env::temp_dir().join(format!("natemu-block-test-{}", std::process::id()));
        std::fs::write(&path, vec![0; 4096]).unwrap();
        let disk = Disk::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let out = Streams::new(&[
            desc(0, 16, false),
            desc(100, 512, false),
            desc(900, 1, true),
        ]);
        let mut bytes = header(1, 1);
        bytes.extend(vec![0xa5; 512]);
        let pointer = bytes.as_ptr();
        match start(&out.unwrap(), bytes, &disk, FEATURES) {
            Start::Call(Job::Write(512, data, false)) => {
                assert_eq!(data, vec![0xa5; 512]);
                assert_eq!(data.as_ptr(), pointer, "the gathered buffer was copied");
            }
            _ => panic!("OUT did not start a write"),
        }
        let read = Streams::new(&[desc(0, 16, false), desc(100, 513, true)]).unwrap();
        assert!(matches!(
            start(&read, header(0, 0), &disk, FEATURES),
            Start::Call(Job::Read(0, 512))
        ));
        // A guest FLUSH is a plain sync, not the power-off drain's full one.
        let flush = Streams::new(&[desc(0, 16, false), desc(900, 1, true)]).unwrap();
        assert!(matches!(
            start(&flush, header(4, 0), &disk, FEATURES),
            Start::Call(Job::Flush(false))
        ));
        // A readable stream too long to gather is answered IOERR without decoding.
        let long = Streams::new(&[
            desc(0, (MAX_DATA + HEADER + 1) as u32, false),
            desc(9, 1, true),
        ]);
        assert!(matches!(
            start(&long.unwrap(), Vec::new(), &disk, FEATURES),
            Start::Answer(Reply {
                status: [S_IOERR],
                ..
            })
        ));
    }
    #[test]
    fn quiesce_requires_successful_final_sync_and_worker_retirement() {
        for failed in [false, true] {
            let device = super::super::tests::device();
            let mut native = script(vec![]);
            native.fail_sync = failed;
            let native = Arc::new(native);
            let pool = Pool::spawn(Scripted(native.clone()), device.wake.clone()).unwrap();
            assert!(!device.quiesce().unwrap());
            let canceled = AtomicBool::new(false);
            assert_eq!(device.drain_disk(pool, &canceled).is_err(), failed);
            assert_eq!(device.lock().drained, !failed);
            // Power-off takes the one full sync.
            assert_eq!(native.syncs(), [true]);
        }
    }
    #[test]
    fn flush_failing_while_writes_are_in_flight_fails_only_itself() {
        /// Writes wait for the flush to have failed; the flush never waits.
        struct Ordered {
            flushed: Mutex<bool>,
            signal: Condvar,
        }
        impl Calls for Ordered {
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&self, _: &mut [u8], _: u64) -> std::io::Result<usize> {
                unreachable!()
            }
            fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
                let flushed = self.flushed.lock().unwrap();
                let (flushed, _) = self
                    .signal
                    .wait_timeout_while(flushed, Duration::from_secs(2), |f| !*f)
                    .unwrap();
                assert!(*flushed, "the flush waited for writes in flight");
                Ok(b.len())
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                *self.flushed.lock().unwrap() = true;
                self.signal.notify_all();
                Err(std::io::Error::from_raw_os_error(5))
            }
        }
        let bell = Arc::new(Bell::default());
        let native = Ordered {
            flushed: Mutex::new(false),
            signal: Condvar::new(),
        };
        let pool = Pool::spawn(native, bell.clone()).unwrap();
        pool.submit(0, Job::Write(0, vec![1; 512], false)).unwrap();
        pool.submit(1, Job::Write(512, vec![2; 512], false))
            .unwrap();
        pool.submit(2, Job::Flush(false)).unwrap();
        // The writes ran only once the flush had failed (their calls assert it).
        let done = results(&pool, &bell, 3);
        for (slot, done) in done {
            assert_eq!(done.error.is_some(), slot == 2, "slot {slot}");
        }
        pool.finish().unwrap();
    }
    #[test]
    fn shorts_advance_only_the_confirmed_suffix_then_sync() {
        let native = script(vec![Ok(2), Ok(3), Ok(3)]);
        let done = execute(&native, Job::Write(512, vec![7; 8], true));
        assert!(done.error.is_none());
        assert!(done.data.is_empty());
        assert_eq!(native.calls(), [(512, 8), (514, 6), (517, 3)]);
        // Write-through is a plain sync.
        assert_eq!(native.syncs(), [false]);
    }
    #[test]
    fn zero_eintr_eio_and_overcount_never_retry_or_publish_partial_reads() {
        for error in [
            Ok(0),
            Err(std::io::Error::from_raw_os_error(4)),
            Err(std::io::Error::from_raw_os_error(5)),
            Ok(99),
        ] {
            let native = script(vec![Ok(2), error]);
            let done = execute(&native, Job::Read(0, 8));
            assert!(done.error.is_some());
            assert!(done.data.is_empty());
            assert_eq!(native.calls(), [(0, 8), (2, 6)]);
        }
    }
    #[test]
    fn flush_and_stable_write_errors_are_reported_without_replay() {
        let mut native = script(vec![Ok(8)]);
        native.fail_sync = true;
        assert!(
            execute(&native, Job::Write(0, vec![0; 8], true))
                .error
                .is_some()
        );
        assert_eq!(native.calls().len(), 1);
        assert_eq!(native.syncs(), [false]);
        assert!(execute(&native, Job::Flush(false)).error.is_some());
        assert_eq!(native.syncs(), [false, false]);
        let native = script(vec![Ok(8)]);
        assert!(
            execute(&native, Job::Write(0, vec![0; 8], false))
                .error
                .is_none()
        );
        assert!(native.syncs().is_empty());
    }
    /// An IN request reading `sectors` sectors (one 512-byte descriptor each), with head `head`.
    fn read_request(id: Identity, head: u16, sectors: usize) -> Admitted {
        let mut chain = vec![desc(0x1000, 16, false)];
        chain.extend((0..sectors).map(|i| desc(0x2000 + i as u64 * 512, 512, true)));
        chain.push(desc(0x9000 + u64::from(head), 1, true));
        let streams = Streams::new(&chain).unwrap();
        Admitted {
            id,
            head,
            reserved: streams.reservation(),
            streams,
            inbound: true,
            reply: None,
            streamed: None,
        }
    }
    fn ok(data: Vec<u8>) -> Done {
        Done { data, error: None }
    }
    /// The driver's side of a notification (Linux `virtqueue_kick_prepare` without EVENT_IDX): publish the available
    /// index, full barrier, then read the used ring's flags. Races the device's `clear` against it many times: the
    /// driver kicks (it saw the flag clear) or the device's read sees the new index; never neither.
    fn race_clear(clear: impl Fn(&crate::execution::Backing, Queue, u16) -> u16 + Sync) {
        use std::sync::{
            Barrier,
            atomic::{AtomicU16, Ordering::Relaxed, fence},
        };
        let b = crate::execution::io::tests::backing(1);
        let q = Queue {
            size: 8,
            ready: true,
            avail: 0x1000,
            used: 0x2000,
            ..Queue::default()
        };
        // SAFETY: two aligned ring fields of the fixture's RAM, accessed atomically by both sides.
        let field =
            |gpa: u64| unsafe { AtomicU16::from_ptr(b.ram.range(gpa, 2).unwrap() as *mut u16) };
        let (flags, index) = (field(q.used), field(q.avail + 2));
        let barrier = Barrier::new(2);
        let rounds = 20_000u16;
        std::thread::scope(|scope| {
            let driver = scope.spawn(|| {
                let mut kicks = Vec::with_capacity(rounds.into());
                for i in 0..rounds {
                    barrier.wait();
                    // Vary where the publication lands inside the device's copy.
                    for _ in 0..(u32::from(i) * 7919) % 2048 {
                        std::hint::spin_loop();
                    }
                    index.store(i.wrapping_add(1), Relaxed);
                    fence(SeqCst);
                    kicks.push(flags.load(Relaxed) & USED_NO_NOTIFY == 0);
                    barrier.wait();
                }
                kicks
            });
            let mut seen = Vec::with_capacity(rounds.into());
            for i in 0..rounds {
                flags.store(USED_NO_NOTIFY, Relaxed);
                index.store(i, Relaxed);
                barrier.wait();
                seen.push(clear(&b, q, i) != i);
                barrier.wait();
            }
            let kicks = driver.join().unwrap();
            let lost = kicks
                .iter()
                .zip(&seen)
                .filter(|(k, s)| !**k && !**s)
                .count();
            assert_eq!(lost, 0, "a head neither kicked nor seen");
            assert!(kicks.iter().any(|k| !k), "the race never suppressed a kick");
        });
    }
    #[test]
    fn clearing_the_flag_before_idling_loses_no_kick() {
        race_clear(|b, q, _| {
            let mut avail = [0; 4];
            let mut spans = clear_spans(q, &mut avail);
            crate::execution::io::tests::windowless(b, &mut spans, 2).unwrap();
            u16::from_le_bytes([avail[2], avail[3]])
        });
    }
    #[test]
    fn the_completion_emptying_the_flight_clears_the_flag_before_reading_the_ring() {
        race_clear(|b, q, i| {
            let q = Queue { next_avail: i, ..q };
            let mut used = Used::new(q, [(0, 0)]);
            // As `complete_answered` builds the window that empties the flight.
            let mut transfers = vec![Transfer::Write {
                gpa: q.used,
                bytes: &NOTIFY,
            }];
            let publish = used.publish(q, &mut transfers);
            crate::execution::io::tests::windowless(b, &mut transfers, publish).unwrap();
            drop(transfers);
            used.avail_index()
        });
    }
    #[test]
    fn a_reset_with_the_flag_set_waits_for_its_clear_and_schedules_nothing() {
        let more = [0, 0, 1, 0];
        // While current, heads seen after a clear are admitted instead of sleeping.
        let (r, id) = in_flight(0);
        r.lock().suppressed[0] = Some(id);
        assert!(r.unsuppressed(id, &more));
        assert!(r.lock().suppressed[0].is_none());
        for reset in [reg::STATUS, reg::QUEUE_READY] {
            let (r, id) = in_flight(0);
            r.lock().suppressed[0] = Some(id);
            // Nothing is in flight, but the ring still holds the flag: the reset (or disable) defers.
            let Access::Deferred(token) = r.access(0, reset, 4, Some(0)) else {
                panic!("reset with the flag set did not wait");
            };
            assert!(r.current(id) == false && r.lock().identity(0) == id);
            assert!(matches!(r.poll(0, token), Access::Deferred(_)));
            // The owner's clear (its incarnation's last guest write) retires it; nothing new is scheduled.
            assert!(!r.unsuppressed(id, &more));
            assert!(r.lock().identity(0) != id && !r.lock().pending());
            assert!(matches!(r.poll(0, token), Access::Completed(0)));
        }
    }
    #[test]
    fn a_request_of_the_most_segments_is_valid_and_one_more_is_not() {
        let segments = |n: usize| -> Vec<Extent> {
            (0..n)
                .map(|i| Extent {
                    gpa: 0x10000 + i as u64 * 4096,
                    len: MAX_SEGMENT,
                })
                .collect()
        };
        let most = segments(MAX_SEGMENTS);
        assert!(data_valid(&most, FEATURES));
        assert_eq!(length(&most), MAX_DATA);
        assert!(!data_valid(&segments(MAX_SEGMENTS + 1), FEATURES));
        assert!(!data_valid(&[Extent {
            gpa: 0x10000,
            len: MAX_SEGMENT + 1
        }], FEATURES));
        // With its header and status it takes 128 descriptors: half of the largest ring (`BLOCK_QUEUE`).
        assert_eq!(MAX_SEGMENTS + 2, 128);
    }
    #[test]
    fn admission_stops_at_the_request_and_byte_bounds() {
        assert_eq!(request_limit(8), 8);
        assert_eq!(request_limit(128), MAX_REQUESTS);
        assert!(within_bounds(7, 0, 0, 8) && !within_bounds(8, 0, 0, 8));
        assert!(!within_bounds(MAX_REQUESTS, 0, 0, 128));
        // One request always fits the byte bound; later ones only within it.
        assert!(within_bounds(0, 0, MAX_BUFFERED + 1, 128));
        assert!(within_bounds(1, MAX_BUFFERED - 4096, 4096, 128));
        assert!(!within_bounds(1, MAX_BUFFERED - 4095, 4096, 128));
        // A request reading the most data a request may hold reserves its readable header and its full IN data.
        let id = super::super::tests::device().lock().identity(0);
        let large = read_request(id, 0, MAX_DATA / 512);
        assert_eq!(large.reserved, HEADER + MAX_DATA);
        let mut flight = Flight::default();
        let mut admitted = 0;
        while within_bounds(flight.len(), flight.reserved, large.reserved, 128) {
            flight.insert(read_request(id, admitted, MAX_DATA / 512));
            admitted += 1;
        }
        assert_eq!(admitted as usize, MAX_BUFFERED / (HEADER + MAX_DATA));
        assert_eq!(flight.reserved, admitted as usize * (HEADER + MAX_DATA));
    }
    #[test]
    fn out_of_order_replies_take_used_slots_in_answering_order_across_wrap() {
        let device = super::super::tests::device();
        let id = device.lock().identity(0);
        let mut flight = Flight::default();
        let slots: Vec<usize> = (0..3)
            .map(|h| flight.insert(read_request(id, h * 3, 1)))
            .collect();
        flight.answer(slots[2], ok(vec![3; 512]));
        flight.answer(slots[0], ok(vec![1; 512]));
        assert!(flight.on_disk());
        let first = flight.take_answered();
        assert_eq!(first.iter().map(|r| r.head).collect::<Vec<_>>(), [6, 0]);
        assert_eq!(flight.len(), 1);
        let q = Queue {
            size: 8,
            used: 0x3000,
            avail: 0x2000,
            next_used: u16::MAX,
            ..Default::default()
        };
        let mut used = Used::new(q, first.iter().map(|r| (r.head, r.completion().1)));
        let mut transfers = Vec::new();
        used.publish(q, &mut transfers);
        let writes: Vec<(u64, Vec<u8>)> = transfers
            .iter()
            .filter_map(|t| match t {
                Transfer::Write { gpa, bytes } => Some((*gpa, bytes.to_vec())),
                Transfer::Read { .. } => None,
            })
            .collect();
        // Slot 7 (index 65535), then slot 0 after the wrap, then one used index.
        let element = |head: u32, len: u32| [head.to_le_bytes(), len.to_le_bytes()].concat();
        assert_eq!(
            writes,
            [
                (0x3000 + 4 + 7 * 8, element(6, 513)),
                (0x3004, element(0, 513)),
                (0x3002, 1u16.to_le_bytes().to_vec()),
            ]
        );
        assert!(matches!(
            transfers.last(),
            Some(Transfer::Read { gpa: 0x2000, .. })
        ));
    }
    #[test]
    fn a_failed_call_in_a_batch_reports_only_its_own_error() {
        let id = super::super::tests::device().lock().identity(0);
        let mut flight = Flight::default();
        let good = flight.insert(read_request(id, 0, 1));
        let bad = flight.insert(read_request(id, 3, 1));
        flight.answer(
            bad,
            Done {
                data: Vec::new(),
                error: Some("injected".into()),
            },
        );
        flight.answer(good, ok(vec![7; 512]));
        let batch = flight.take_answered();
        let (bad_writes, bad_len) = batch[0].completion();
        let (good_writes, good_len) = batch[1].completion();
        // The failed read publishes only its status, with used length 0.
        assert_eq!((bad_len, bad_writes.len()), (0, 1));
        assert!(matches!(
            bad_writes[0],
            Transfer::Write {
                gpa: 0x9003,
                bytes: [S_IOERR]
            }
        ));
        assert_eq!((good_len, good_writes.len()), (513, 2));
        assert!(matches!(
            good_writes[1],
            Transfer::Write {
                gpa: 0x9000,
                bytes: [S_OK]
            }
        ));
        assert_eq!(flight.reserved, 0);
    }
    /// A ready, live device whose queue 0 has `n` requests in flight.
    fn in_flight(n: usize) -> (Arc<Virtio>, Identity) {
        let device = super::super::tests::device();
        let id = {
            let mut s = device.lock();
            s.status = status::DRIVER_OK | status::FEATURES_OK;
            s.queues[0] = Queue {
                size: 8,
                ready: true,
                next_avail: n as u16,
                ..Default::default()
            };
            let id = s.identity(0);
            s.in_flight.extend(std::iter::repeat_n(id, n));
            id
        };
        (device, id)
    }
    fn published(q: Queue, n: u16, avail_index: u16) -> Used {
        let mut used = Used::new(q, (0..n).map(|h| (h, 1)));
        used.avail[2..].copy_from_slice(&avail_index.to_le_bytes());
        used
    }
    #[test]
    fn granted_window_advances_used_index_once_and_rearms_for_unadmitted_heads() {
        for more in [false, true] {
            let (device, id) = in_flight(3);
            let q = device.lock().queues[0];
            let snapshot = Snapshot::new(8);
            device.retire_window(
                id,
                &published(q, 2, 3 + u16::from(more)),
                true,
                &snapshot,
                false,
            );
            let s = device.lock();
            assert_eq!((s.queues[0].next_used, s.queues[0].next_avail), (2, 3));
            assert_eq!(s.in_flight.len(), 1);
            assert_eq!(s.interrupt, USED_BUFFER);
            assert_eq!(s.notified[0], more);
        }
    }
    #[test]
    fn reset_disable_and_power_off_wait_for_every_request_in_flight() {
        for reset in [reg::STATUS, reg::QUEUE_READY] {
            let (device, id) = in_flight(MAX_REQUESTS.min(8));
            assert!(matches!(
                device.access(0, reset, 4, Some(0)),
                Access::Deferred(_)
            ));
            let q = device.lock().queues[0];
            let snapshot = Snapshot::new(8);
            // A granted window retires its requests even after the reset arrived; an ungranted
            // one (the reset overtook it) drops them unpublished. Neither raises an interrupt.
            device.retire_window(id, &published(q, 3, 8), true, &snapshot, false);
            device.retire_window(id, &published(q, 4, 8), false, &snapshot, false);
            {
                let s = device.lock();
                assert!(s.closing.is_some() && s.in_flight.len() == 1);
                assert_eq!((s.queues[0].next_used, s.interrupt), (3, 0));
            }
            device.retire_window(id, &published(q, 1, 8), false, &snapshot, false);
            let s = device.lock();
            assert!(s.closing.is_none() && s.in_flight.is_empty() && !s.queues[0].ready);
            assert_eq!(
                s.queues[0].next_used, 0,
                "the retired reset cleared the queue"
            );
        }
        let (device, id) = in_flight(4);
        assert!(!device.quiesce().unwrap());
        let q = device.lock().queues[0];
        let snapshot = Snapshot::new(8);
        device.retire_window(id, &published(q, 4, 4), true, &snapshot, false);
        let s = device.lock();
        // Power-off still publishes accepted work, then admits nothing more.
        assert_eq!((s.queues[0].next_used, s.interrupt), (4, USED_BUFFER));
        assert!(s.in_flight.is_empty() && !s.notified[0] && !s.accepting(0));
    }
    #[test]
    fn a_malformed_head_fails_the_device_after_admitting_the_heads_before_it() {
        let (device, id) = in_flight(0);
        let mut snapshot = Snapshot::new(8);
        snapshot.captured(id);
        let next = Queue {
            next_avail: 2,
            ..device.lock().queues[0]
        };
        assert!(device.commit_admission(id, next, 2, Some("bad chain".into()), &mut snapshot));
        let s = device.lock();
        assert_eq!((s.queues[0].next_avail, s.in_flight.len()), (2, 2));
        assert_ne!(s.status & status::NEEDS_RESET, 0);
        assert!(
            !s.accepting(0) && s.current(id),
            "admitted requests still complete"
        );
        assert!(!snapshot.reusable(s.queues[0], id));
        drop(s);
        // Admission overtaken by a reset admits nothing.
        let (device, id) = in_flight(0);
        device.lock().closing = Some(Reset::Device);
        assert!(!device.commit_admission(id, next, 2, None, &mut snapshot));
        assert!(device.lock().in_flight.is_empty());
    }
    fn desc(gpa: u64, len: u32, write: bool) -> Descriptor {
        Descriptor::new(gpa, len, if write { 2 } else { 0 }, 0)
    }
    fn header(kind: u32, sector: u64) -> Vec<u8> {
        let mut b = vec![0; 16];
        b[..4].copy_from_slice(&kind.to_le_bytes());
        b[8..].copy_from_slice(&sector.to_le_bytes());
        b
    }
    #[test]
    fn split_header_and_combined_payload_status_follow_byte_streams() {
        let s = Streams::new(&[
            desc(100, 7, false),
            desc(900, 9 + 512, false),
            desc(5000, 1, true),
        ])
        .unwrap();
        let mut bytes = header(1, 2);
        bytes.extend(vec![0xa5; 512]);
        match s.decode(bytes, 4096, FEATURES) {
            Command::Write(1024, b, false) => assert_eq!(b, vec![0xa5; 512]),
            _ => panic!("OUT layout refused"),
        }
        let s = Streams::new(&[desc(100, 16, false), desc(900, 513, true)]).unwrap();
        assert_eq!(s.status, 1412);
        assert!(matches!(
            s.decode(header(0, 0), 4096, FEATURES),
            Command::Read(0, 512)
        ));
        let bytes = vec![5; 512];
        let status = [0];
        let mut transfers = Vec::new();
        assert_eq!(s.completion(&bytes, &status, &mut transfers), 513);
        assert_eq!(transfers.len(), 2);
    }
    #[test]
    fn status_tail_gaps_never_inflate_used_prefix_and_errors_write_no_data() {
        let s = Streams::new(&[desc(0, 16, false), desc(100, 32, true)]).unwrap();
        assert!(matches!(
            s.decode(header(8, 0), 4096, FEATURES),
            Command::Id
        ));
        let id = [1; 20];
        let status = [0];
        let mut writes = Vec::new();
        assert_eq!(s.completion(&id, &status, &mut writes), 20);
        let mut writes = Vec::new();
        let status = [S_IOERR];
        assert_eq!(s.completion(&[], &status, &mut writes), 0);
        assert_eq!(writes.len(), 1);
        assert!(Streams::new(&[desc(0, 1, true), desc(0, 16, false)]).is_err());
        assert!(Streams::new(&[desc(0, 16, false)]).is_err());
    }
    #[test]
    fn block_limits_features_and_offsets_are_checked_before_native_effects() {
        let s = Streams::new(&[desc(0, 16, false), desc(100, 8193, true)]).unwrap();
        assert!(matches!(
            s.decode(header(0, 0), 65536, FEATURES),
            Command::Status(S_IOERR)
        ));
        let s = Streams::new(&[desc(0, 16, false), desc(100, 513, true)]).unwrap();
        for sector in [8, u64::MAX] {
            assert!(matches!(
                s.decode(header(0, sector), 4096, FEATURES),
                Command::Status(S_IOERR)
            ));
        }
        assert!(matches!(
            s.decode(header(4, 0), 4096, FEATURES & !F_FLUSH),
            Command::Status(S_UNSUPP)
        ));
        assert!(matches!(
            s.decode(header(123, 0), 4096, FEATURES),
            Command::Status(S_UNSUPP)
        ));
    }
}

/// The block owner's kick-suppression states end to end: a real owner thread over a fixture's RAM, a scripted disk
/// that can hold its calls, and a scripted copy that can make a guest register access (a reset or disable from another
/// vCPU) inside a copy, before its grant.
#[cfg(test)]
pub(in crate::virtio) mod owner_tests {
    use super::*;
    use crate::execution::io::tests as io;
    use std::fs::File;
    use std::sync::{
        Condvar,
        atomic::{AtomicU16, AtomicUsize, fence},
    };

    const SIZE: u16 = 128;
    const DESC: u64 = 0;
    const AVAIL: u64 = 0x800;
    const USED: u64 = 0x1000;
    const HEADERS: u64 = 0x2000;
    const STATUS: u64 = 0x2800;
    const DATA: u64 = 0x3000;
    /// One readable buffer of a header and `MAX_DATA`, shared by every large request.
    const BIG: u64 = 0x10000;
    const RAM: usize = 0x100000;
    /// The second request queue's rings (`Rig::with_queues`): `DESC`, `AVAIL` and `USED` from here.
    const Q1: u64 = 0xc0000;
    /// Indirect tables (`Rig::indirect_read_request`), 48 bytes each.
    const TABLES: u64 = 0x90000;

    /// Disk calls that wait while `held`; reads return 0x5a. Each call records whether a disk worker made it.
    #[derive(Default)]
    pub(in crate::virtio) struct Held {
        held: Mutex<bool>,
        released: Condvar,
        calls: AtomicUsize,
        by_worker: Mutex<Vec<bool>>,
        /// Every call panics.
        panics: AtomicBool,
    }
    impl Held {
        pub(in crate::virtio) fn hold(&self, on: bool) {
            *self.held.lock().unwrap() = on;
            self.released.notify_all();
        }
        fn call(&self) {
            let worker = std::thread::current().name() == Some("natemu-disk");
            self.by_worker.lock().unwrap().push(worker);
            self.calls.fetch_add(1, SeqCst);
            if self.panics.load(SeqCst) {
                std::panic::panic_any("injected disk panic");
            }
            let held = self.held.lock().unwrap();
            drop(self.released.wait_while(held, |h| *h).unwrap());
        }
        pub(in crate::virtio) fn calls(&self) -> usize {
            self.calls.load(SeqCst)
        }
    }
    impl Calls for Held {
        fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
            Ok(())
        }
        fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
            self.call();
            b.fill(0x5a);
            Ok(b.len())
        }
        fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
            self.call();
            Ok(b.len())
        }
        fn sync(&self, _: bool) -> std::io::Result<()> {
            Ok(())
        }
    }

    type Hook = Box<dyn FnMut(&Rig, &[Transfer<'_>]) + Send>;
    pub(in crate::virtio) struct Rig {
        b: crate::execution::Backing,
        pub(in crate::virtio) r: Arc<Virtio>,
        pub(in crate::virtio) disk: Arc<Held>,
        path: std::path::PathBuf,
        /// Called with every copy's spans before the copy (and its grant).
        hook: Mutex<Option<Hook>>,
        /// A deferred lifecycle access the hook made: (vCPU, token).
        deferred: Mutex<Option<(usize, u64)>>,
        published: Mutex<u16>,
        /// Every copy: the bytes its body writes into the guest, and whether it has a publication.
        settles: Mutex<Vec<(usize, bool)>>,
        cancel: AtomicBool,
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
    pub(in crate::virtio) fn until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    /// The spans clear NO_NOTIFY (`bytes` 0) or set it (1).
    fn flag(spans: &[Transfer<'_>], value: u8) -> bool {
        spans.iter().any(
            |t| matches!(t, Transfer::Write { gpa: USED, bytes } if bytes.len() == 2 && bytes[0] == value),
        )
    }
    impl Rig {
        pub(in crate::virtio) fn new(name: &str) -> Self {
            Self::with_queues(name, 1)
        }
        /// With two request queues the second's rings are at `Q1`, and the driver accepts VIRTIO_BLK_F_MQ.
        fn with_queues(name: &str, queues: usize) -> Self {
            Self::build(name, queues, INDIRECT_DESC | F_SIZE_MAX | F_SEG_MAX, RAM, None)
        }
        /// A rig whose driver accepts `features` (and VERSION_1), with `ram` bytes of guest RAM. `file`: instead of
        /// the scripted disk, the real calls on the rig's file, holding these bytes, opened read-only or not, and
        /// extended (sparse) to the given length when that is not 0.
        fn build(name: &str, queues: usize, features: u64, ram: usize, file: Option<(&[u8], bool, u64)>) -> Self {
            assert!((1..=2).contains(&queues));
            let path = std::env::temp_dir()
                .join(format!("natemu-owner-{}-{name}.raw", std::process::id()));
            File::create(&path).unwrap().set_len(1 << 20).unwrap();
            let irqs = super::super::tests::device().irqs.clone();
            let disk = Arc::new(Held::default());
            let r = match file {
                None => {
                    let r = Virtio::block(irqs, BLOCK_RESOURCE.gsi as usize, &path).unwrap();
                    let Profile::Block(d) = &r.profile else {
                        unreachable!()
                    };
                    *d.script.lock().unwrap() = Some(disk.clone());
                    r
                }
                Some((bytes, read_only, sparse)) => {
                    std::fs::write(&path, bytes).unwrap();
                    if sparse != 0 {
                        File::options().write(true).open(&path).unwrap().set_len(sparse).unwrap();
                    }
                    let image = crate::disk::open(&path, read_only, None).unwrap();
                    Virtio::block_image(irqs, BLOCK_RESOURCE.gsi as usize, image).unwrap()
                }
            };
            r.block_queues(queues).unwrap();
            let rig = Self {
                b: io::backing_with(1, ram),
                r,
                disk,
                path,
                hook: Mutex::new(None),
                deferred: Mutex::new(None),
                published: Mutex::new(0),
                settles: Mutex::new(Vec::new()),
                cancel: AtomicBool::new(false),
            };
            for (offset, value) in [
                (reg::STATUS, 1),
                (reg::STATUS, 3),
                (reg::DRIVER_FEATURES_SEL, 0),
                (
                    reg::DRIVER_FEATURES,
                    features | if queues > 1 { F_MQ } else { 0 },
                ),
                (reg::DRIVER_FEATURES_SEL, 1),
                (reg::DRIVER_FEATURES, 1),
                (reg::STATUS, 11),
                (reg::QUEUE_SEL, 0),
                (reg::QUEUE_NUM, SIZE.into()),
                (reg::QUEUE_DESC_LOW, DESC),
                (reg::QUEUE_DRIVER_LOW, AVAIL),
                (reg::QUEUE_DEVICE_LOW, USED),
                (reg::QUEUE_READY, 1),
            ]
            .into_iter()
            .chain(
                [
                    (reg::QUEUE_SEL, 1),
                    (reg::QUEUE_NUM, SIZE.into()),
                    (reg::QUEUE_DESC_LOW, Q1 + DESC),
                    (reg::QUEUE_DRIVER_LOW, Q1 + AVAIL),
                    (reg::QUEUE_DEVICE_LOW, Q1 + USED),
                    (reg::QUEUE_READY, 1),
                ]
                .into_iter()
                .filter(|_| queues > 1),
            )
            .chain([(reg::STATUS, 15)])
            {
                assert_eq!(
                    rig.r.access(0, offset, 4, Some(value)),
                    Access::Completed(0)
                );
            }
            assert_eq!(rig.r.lock().status, 15);
            rig
        }
        fn put(&self, gpa: u64, bytes: &[u8]) {
            let at = self.b.ram.range(gpa, bytes.len() as u64).unwrap();
            // SAFETY: fixture RAM in bounds; the owner only reads driver-owned bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len()) };
        }
        fn word(&self, gpa: u64) -> &AtomicU16 {
            // SAFETY: an aligned ring field of fixture RAM, accessed atomically on both sides.
            unsafe { AtomicU16::from_ptr(self.b.ram.range(gpa, 2).unwrap().cast()) }
        }
        fn flags(&self) -> u16 {
            self.word(USED).load(SeqCst)
        }
        pub(in crate::virtio) fn used_index(&self) -> u16 {
            self.word(USED + 2).load(SeqCst)
        }
        fn desc(&self, i: u16, addr: u64, len: u32, flags: u16, next: u16) {
            let mut d = [0; 16];
            d[..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..].copy_from_slice(&next.to_le_bytes());
            self.put(DESC + u64::from(i) * 16, &d);
        }
        /// Lay out request `k`: a 512-byte read of sector `k` (descriptors 3k..3k+2).
        pub(in crate::virtio) fn read_request(&self, k: u16) -> u16 {
            let header = HEADERS + u64::from(k) * 16;
            let mut h = [0; 16];
            h[..4].copy_from_slice(&T_IN.to_le_bytes());
            h[8..].copy_from_slice(&u64::from(k).to_le_bytes());
            self.put(header, &h);
            let head = 3 * k;
            self.desc(head, header, 16, 1, head + 1);
            self.desc(head + 1, DATA + u64::from(k) * 512, 512, 3, head + 2);
            self.desc(head + 2, STATUS + u64::from(k), 1, 2, 0);
            head
        }
        /// Lay out request `k` with `read_request`'s buffers, its three descriptors in an indirect table at `table`
        /// that ring descriptor `64 + k` names.
        fn indirect_read_request(&self, k: u16, table: u64) -> u16 {
            let header = HEADERS + u64::from(k) * 16;
            let mut h = [0; 16];
            h[..4].copy_from_slice(&T_IN.to_le_bytes());
            h[8..].copy_from_slice(&u64::from(k).to_le_bytes());
            self.put(header, &h);
            let mut t = [0; 48];
            for (i, (addr, len, flags, next)) in [
                (header, 16, 1, 1),
                (DATA + u64::from(k) * 512, 512, 3, 2),
                (STATUS + u64::from(k), 1, 2, 0),
            ]
            .into_iter()
            .enumerate()
            {
                let d = &mut t[i * 16..][..16];
                d[..8].copy_from_slice(&u64::to_le_bytes(addr));
                d[8..12].copy_from_slice(&u32::to_le_bytes(len));
                d[12..14].copy_from_slice(&u16::to_le_bytes(flags));
                d[14..].copy_from_slice(&u16::to_le_bytes(next));
            }
            if self.b.ram.range(table, 48).is_some() {
                self.put(table, &t);
            }
            let head = 64 + k;
            self.desc(head, table, 48, 4, 0);
            head
        }
        /// Lay out request `k`: one readable buffer of a header and `MAX_DATA` (a segment over size_max: gathered, then
        /// answered IOERR without a disk call), then its status (descriptors 2k, 2k+1).
        fn big_request(&self, k: u16) -> u16 {
            let mut h = [0; 16];
            h[..4].copy_from_slice(&T_OUT.to_le_bytes());
            self.put(BIG, &h);
            let head = 2 * k;
            self.desc(head, BIG, (MAX_DATA + HEADER) as u32, 1, head + 1);
            self.desc(head + 1, STATUS + u64::from(k), 1, 2, 0);
            head
        }
        /// Publish `head` in the available ring (no notification).
        pub(in crate::virtio) fn publish(&self, head: u16) {
            let mut idx = self.published.lock().unwrap();
            self.put(AVAIL + 4 + u64::from(*idx % SIZE) * 2, &head.to_le_bytes());
            *idx = idx.wrapping_add(1);
            self.word(AVAIL + 2).store(*idx, SeqCst);
        }
        /// Linux's `virtqueue_kick_prepare` without EVENT_IDX: notify unless the device suppressed it.
        pub(in crate::virtio) fn kick(&self) -> bool {
            fence(SeqCst);
            let kick = self.flags() & USED_NO_NOTIFY == 0;
            if kick {
                assert_eq!(
                    self.r.access(0, reg::QUEUE_NOTIFY, 4, Some(0)),
                    Access::Completed(0)
                );
            }
            kick
        }
        /// From the hook: a reset (`reg::STATUS`) or disable (`reg::QUEUE_READY`) by vCPU 1.
        fn close(&self, register: u64) {
            match self.r.access(1, register, 4, Some(0)) {
                Access::Deferred(token) => *self.deferred.lock().unwrap() = Some((1, token)),
                other => panic!("lifecycle access did not wait: {other:?}"),
            }
        }
        /// The deferred lifecycle access completed.
        fn retired(&self) -> bool {
            let Some((v, token)) = *self.deferred.lock().unwrap() else {
                return false;
            };
            self.r.poll(v, token) == Access::Completed(0)
        }
        fn on_copy(&self, hook: impl FnMut(&Rig, &[Transfer<'_>]) + Send + 'static) {
            *self.hook.lock().unwrap() = Some(Box::new(hook));
        }
        /// Run the owner while `body` drives the guest; then release the disk, stop, and require a clean owner exit.
        pub(in crate::virtio) fn run(&self, body: impl FnOnce(&Rig)) {
            self.run_owner(|rig| {
                body(rig);
                rig.disk.hold(false);
                until("flight retired", || rig.r.lock().in_flight.is_empty());
            })
            .expect("block owner failed");
        }
        /// Run the owner while `body` drives the guest; then release the disk and stop: the owner's result.
        fn run_owner(&self, body: impl FnOnce(&Rig)) -> Result<()> {
            let copy = |spans: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
                if let Some(hook) = self.hook.lock().unwrap().as_mut() {
                    hook(self, spans);
                }
                let written = spans[..publish].iter().map(|t| match t {
                    Transfer::Write { bytes, .. } => bytes.len(),
                    Transfer::Read { .. } => 0,
                });
                self.settles.lock().unwrap().push((written.sum(), publish < spans.len()));
                io::windowless_permit(&self.b, spans, publish, permit)
            };
            let guest = Guest {
                backing: &self.b,
                copier: Copier::Test(&copy),
            };
            std::thread::scope(|scope| {
                let owner = scope.spawn(|| {
                    let Profile::Block(disk) = &self.r.profile else {
                        unreachable!()
                    };
                    self.r.block_owner(guest, disk, &self.cancel)
                });
                body(self);
                self.disk.hold(false);
                self.r.stop();
                owner
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
        }
        fn by_worker(&self) -> Vec<bool> {
            self.disk.by_worker.lock().unwrap().clone()
        }
        fn get(&self, gpa: u64, len: usize) -> Vec<u8> {
            let at = self.b.ram.range(gpa, len as u64).unwrap();
            // SAFETY: fixture RAM in bounds, read once the owner is done with it.
            unsafe { std::slice::from_raw_parts(at, len) }.to_vec()
        }
        /// Lay out request 0 for a driver without the limits: its header (`kind`, `sector`) at `FREE_HEADER`, then
        /// `buffers` (address, length, device-writable) as given, then the status byte at `STATUS`; descriptors 0 up.
        /// A first buffer that is device-readable and starts at `FREE_HEADER` + 16 makes the header and it one
        /// descriptor.
        fn free_request(&self, kind: u32, sector: u64, buffers: &[(u64, usize, bool)]) -> u16 {
            let mut h = [0; 16];
            h[..4].copy_from_slice(&kind.to_le_bytes());
            h[8..].copy_from_slice(&sector.to_le_bytes());
            self.put(FREE_HEADER, &h);
            let mut chain = vec![(FREE_HEADER, 16usize, false)];
            for &(gpa, len, write) in buffers {
                if !write && gpa == FREE_HEADER + 16 && chain.len() == 1 {
                    chain[0].1 += len;
                } else {
                    chain.push((gpa, len, write));
                }
            }
            chain.push((STATUS, 1, true));
            let last = chain.len() - 1;
            for (i, (gpa, len, write)) in chain.into_iter().enumerate() {
                let flags = u16::from(i != last) | if write { 2 } else { 0 };
                self.desc(i as u16, gpa, len as u32, flags, i as u16 + 1);
            }
            0
        }
        /// Run request 0 (laid out by `free_request`) to its completion: (status byte, used length, the bytes of
        /// every copy in order as (span count, byte count, whether it wrote the status byte)).
        fn complete_one(&self) -> (u8, u32, Vec<(usize, usize, bool)>) {
            let copies = Arc::new(Mutex::new(Vec::new()));
            let seen = copies.clone();
            self.put(STATUS, &[0xee]);
            self.on_copy(move |_, spans| {
                let cost = Cost::of(spans);
                let status = spans.iter().any(|t| matches!(t, Transfer::Write { gpa: STATUS, .. }));
                seen.lock().unwrap().push((cost.spans, cost.bytes, status));
            });
            self.run(|rig| {
                rig.publish(0);
                assert!(rig.kick());
                until("the request's completion", || rig.used_index() == 1);
            });
            let used = u32::from_le_bytes(self.get(USED + 8, 4).try_into().unwrap());
            let copies = copies.lock().unwrap().clone();
            (self.get(STATUS, 1)[0], used, copies)
        }
    }

    /// Guest RAM of the rigs without the limits, their data buffers from `FREE` up, and their disk's bytes.
    const FREE_RAM: usize = 8 << 20;
    const FREE: u64 = 0x10_0000;
    /// Their request's header (data may follow it in the same descriptor).
    const FREE_HEADER: u64 = 0x70_0000;
    fn disk_bytes() -> Vec<u8> {
        (0..3usize << 20).map(|i| (i ^ (i >> 9) * 7 ^ (i >> 17) * 13) as u8).collect()
    }
    fn free_rig(name: &str, read_only: bool) -> (Rig, Vec<u8>) {
        // The driver accepts neither SIZE_MAX nor SEG_MAX (as OVMF's VirtioBlkDxe), and FEATURES_OK holds.
        free_rig_with(name, read_only, if read_only { F_RO } else { F_FLUSH })
    }
    /// [`free_rig`] whose driver accepts `features`.
    fn free_rig_with(name: &str, read_only: bool, features: u64) -> (Rig, Vec<u8>) {
        let bytes = disk_bytes();
        (Rig::build(name, 1, features, FREE_RAM, Some((&bytes, read_only, 0))), bytes)
    }
    /// Every copy is within one window of a request with the limits, and the status byte is written once, by the
    /// last copy that writes into the request's buffers.
    fn check_copies(copies: &[(usize, usize, bool)]) {
        assert!(copies.iter().all(|&(spans, bytes, _)| spans <= MAX_SEGMENTS + 8 && bytes <= MAX_DATA + 64), "{copies:?}");
        assert_eq!(copies.iter().filter(|c| c.2).count(), 1, "{copies:?}");
    }

    /// Every copy that wrote request data into the guest (more than a status byte and a used element) had a
    /// publication: the windowless copy then waits for (or parks) every vCPU holding translated code of a written
    /// page before it returns, as a completion's window does for the data of a request within the limits.
    fn settled(rig: &Rig) {
        let copies = rig.settles.lock().unwrap();
        assert!(copies.iter().any(|c| c.0 >= 4096), "some copy wrote data");
        assert!(copies.iter().all(|&(written, publication)| written < 4096 || publication), "{copies:?}");
    }

    /// virtio 1.2 5.2.3: SIZE_MAX and SEG_MAX are optional. A driver without them reads 1 MiB as one descriptor (the
    /// shape OVMF's VirtioBlkDxe sends): the device writes it in pieces within its copy window, then the status.
    #[test]
    fn a_driver_without_the_limits_reads_one_mebibyte_as_one_descriptor() {
        let (rig, disk) = free_rig("free-read", false);
        let n = 1 << 20;
        rig.free_request(T_IN, 8, &[(FREE, n, true)]);
        let (status, used, copies) = rig.complete_one();
        assert_eq!((status, used as usize), (S_OK, n + 1));
        assert!(rig.get(FREE, n) == disk[8 * 512..][..n]);
        check_copies(&copies);
        let data: Vec<usize> = copies.iter().map(|c| c.1).filter(|&b| b >= 16384).collect();
        // Each piece with its one-byte settling read.
        assert_eq!(data, [MAX_DATA + 1, MAX_DATA + 1, n - 2 * MAX_DATA + 1], "the data in pieces of the window's most");
        assert!(copies.iter().rposition(|c| c.1 >= 16384) < copies.iter().position(|c| c.2), "status after all data");
        settled(&rig);
    }
    /// Several data descriptors of any lengths, one longer than a window, the pieces crossing descriptor ends.
    #[test]
    fn a_driver_without_the_limits_reads_across_descriptors_and_windows() {
        let (rig, disk) = free_rig("free-read-many", false);
        let buffers = [(FREE, 300 << 10, true), (FREE + (2 << 20), 1000 << 10, true), (FREE + (4 << 20), 512, true), (FREE + (5 << 20), 200 << 10, true)];
        rig.free_request(T_IN, 1, &buffers);
        let (status, used, copies) = rig.complete_one();
        let n: usize = buffers.iter().map(|b| b.1).sum();
        assert_eq!((status, used as usize), (S_OK, n + 1));
        settled(&rig);
        let mut at = 512;
        for (gpa, len, _) in buffers {
            assert!(rig.get(gpa, len) == disk[at..at + len], "the buffer at {gpa:#x}");
            at += len;
        }
        check_copies(&copies);
    }
    /// A write of more than a window: the header and the first data in one descriptor, the rest in another.
    #[test]
    fn a_driver_without_the_limits_writes_more_than_a_window() {
        let (rig, disk) = free_rig("free-write", false);
        let (first, rest) = (100 << 10, (1 << 20) + 512);
        let data: Vec<u8> = (0..first + rest).map(|i| (i * 31 >> 3) as u8).collect();
        rig.put(FREE_HEADER + 16, &data[..first]);
        rig.put(FREE, &data[first..]);
        rig.free_request(T_OUT, 16, &[(FREE_HEADER + 16, first, false), (FREE, rest, false)]);
        let (status, used, copies) = rig.complete_one();
        assert_eq!((status, used), (S_OK, 1));
        check_copies(&copies);
        let file = std::fs::read(&rig.path).unwrap();
        assert!(file[16 * 512..][..data.len()] == data[..], "the data on the disk");
        assert!(file[..16 * 512] == disk[..16 * 512] && file[16 * 512 + data.len()..] == disk[16 * 512 + data.len()..]);
    }
    /// A read past the disk's end is an I/O error: no data, used length 0, the buffer untouched.
    #[test]
    fn a_driver_without_the_limits_reads_past_the_end_and_gets_an_error() {
        let (rig, disk) = free_rig("free-past", false);
        let n = 1 << 20;
        rig.put(FREE, &[0xa5; 4096]);
        rig.free_request(T_IN, (disk.len() / 512 - 8) as u64, &[(FREE, n, true)]);
        let (status, used, copies) = rig.complete_one();
        assert_eq!((status, used), (S_IOERR, 0));
        assert_eq!(rig.get(FREE, 4096), [0xa5; 4096]);
        check_copies(&copies);
        assert!(rig.settles.lock().unwrap().iter().all(|c| c.0 < 4096), "refused before any data moved");
    }
    /// A read-only disk refuses a write of any shape before reading any of its data, and the file is unchanged.
    #[test]
    fn a_driver_without_the_limits_cannot_write_a_read_only_disk() {
        let (rig, disk) = free_rig("free-ro", true);
        rig.put(FREE, &vec![0x77; 1 << 20]);
        rig.free_request(T_OUT, 0, &[(FREE, 1 << 20, false)]);
        let (status, used, copies) = rig.complete_one();
        assert_eq!((status, used), (S_IOERR, 1));
        check_copies(&copies);
        assert!(copies.iter().all(|c| c.1 < 4096), "refused from its header: no copy read its data: {copies:?}");
        assert!(std::fs::read(&rig.path).unwrap() == disk);
    }
    /// A malformed write (not whole sectors; past the disk's end) is refused from its header too, small or large.
    #[test]
    fn a_driver_without_the_limits_has_a_malformed_write_refused_before_its_data_is_read() {
        for (i, (sector, len)) in [(0u64, (1usize << 20) + 100), (0, 4196), ((3 << 20) / 512 - 1, 1 << 20), (u64::MAX / 2, 512)]
            .into_iter()
            .enumerate()
        {
            let (rig, disk) = free_rig(&format!("free-bad-{i}"), false);
            rig.free_request(T_OUT, sector, &[(FREE, len, false)]);
            let (status, used, copies) = rig.complete_one();
            assert_eq!((status, used), (S_IOERR, 1), "sector {sector}, {len} bytes");
            assert!(copies.iter().all(|c| c.1 < 4096), "{copies:?}");
            assert!(std::fs::read(&rig.path).unwrap() == disk);
        }
    }
    /// Disk calls that record the largest buffer they were given and how many bytes passed; reads give 0x3c.
    #[derive(Default)]
    struct Measured {
        largest: AtomicUsize,
        read: AtomicUsize,
        wrote: AtomicUsize,
        syncs: AtomicUsize,
    }
    impl Calls for Measured {
        fn read(&self, b: &mut [u8], _: u64) -> std::io::Result<usize> {
            self.largest.fetch_max(b.len(), SeqCst);
            self.read.fetch_add(b.len(), SeqCst);
            b.fill(0x3c);
            Ok(b.len())
        }
        fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
            self.largest.fetch_max(b.len(), SeqCst);
            self.wrote.fetch_add(b.len(), SeqCst);
            Ok(b.len())
        }
        fn sync(&self, _: bool) -> std::io::Result<()> {
            self.syncs.fetch_add(1, SeqCst);
            Ok(())
        }
        fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
            Ok(())
        }
    }
    /// Write-through (the driver declined FLUSH): a streamed write is synced once, after its last piece; with FLUSH
    /// accepted, not at all.
    #[test]
    fn a_streamed_write_through_is_synced_once() {
        for (features, syncs) in [(0, 1), (F_FLUSH, 0)] {
            let (rig, _) = free_rig_with(&format!("free-sync-{features}"), false, features);
            let disk = Arc::new(Measured::default());
            let Profile::Block(d) = &rig.r.profile else {
                unreachable!()
            };
            *d.script.lock().unwrap() = Some(disk.clone());
            let n = 2 << 20;
            rig.free_request(T_OUT, 0, &[(FREE, n, false)]);
            let (status, used, _) = rig.complete_one();
            assert_eq!((status, used), (S_OK, 1));
            assert_eq!((disk.wrote.load(SeqCst), disk.syncs.load(SeqCst)), (n, syncs));
        }
    }
    /// Each limit binds by itself: a driver that accepted SIZE_MAX alone has a buffer over 4096 bytes refused, in a
    /// request of any size and before its data moves; one that accepted SEG_MAX alone may have such a buffer.
    #[test]
    fn a_limit_the_driver_accepted_alone_still_binds() {
        for kind in [T_IN, T_OUT] {
            let (rig, _) = free_rig_with(&format!("free-size-max-{kind}"), false, F_SIZE_MAX | F_FLUSH);
            rig.free_request(kind, 0, &[(FREE, 1 << 20, kind == T_IN)]);
            let (status, used, copies) = rig.complete_one();
            assert_eq!((status, used), (S_IOERR, u32::from(kind == T_OUT)));
            assert!(copies.iter().all(|c| c.1 < 4096), "{copies:?}");
            let (rig, disk) = free_rig_with(&format!("free-seg-max-{kind}"), false, F_SEG_MAX | F_FLUSH);
            rig.free_request(kind, 0, &[(FREE, 1 << 20, kind == T_IN)]);
            let (status, _, _) = rig.complete_one();
            assert_eq!(status, S_OK);
            if kind == T_IN {
                assert!(rig.get(FREE, 1 << 20) == disk[..1 << 20]);
            }
        }
        let e = |len| Extent { gpa: 0x1000, len };
        let many = vec![e(512); MAX_SEGMENTS + 1];
        assert!(shape_valid(&many, F_SIZE_MAX) && !shape_valid(&many, F_SEG_MAX) && !shape_valid(&many, LIMITS));
        assert!(shape_valid(&[e(8192)], F_SEG_MAX) && !shape_valid(&[e(8192)], F_SIZE_MAX) && shape_valid(&[e(8192)], 0));
    }
    /// A request is judged from its header and shape before anything else of it is read: an IN with more readable
    /// bytes is an I/O error; a kind the device does not have, or did not offer, is unsupported whatever its size.
    #[test]
    fn a_driver_without_the_limits_is_answered_from_the_header_and_shape() {
        let big = 1 << 20;
        for (name, features, kind, buffers, status, used) in [
            ("in-extra", F_FLUSH, T_IN, vec![(FREE, big, false), (FREE + (2 << 20), 512, true)], S_IOERR, 0),
            ("unknown", F_FLUSH, 123, vec![(FREE, big, false)], S_UNSUPP, 1),
            ("unknown-small", F_FLUSH, 123, vec![(FREE, 512, false)], S_UNSUPP, 1),
            ("flush-declined", 0, T_FLUSH, vec![], S_UNSUPP, 1),
            ("flush-with-data", F_FLUSH, T_FLUSH, vec![(FREE, big, false)], S_IOERR, 1),
            ("discard-declined", F_FLUSH, T_DISCARD, vec![(FREE, big, false)], S_UNSUPP, 1),
            ("id-with-data", F_FLUSH, T_GET_ID, vec![(FREE, big, false), (FREE + (2 << 20), 20, true)], S_IOERR, 0),
        ] {
            let (rig, disk) = free_rig_with(&format!("free-shape-{name}"), false, features);
            rig.free_request(kind, 0, &buffers);
            let (got, len, copies) = rig.complete_one();
            assert_eq!((got, len), (status, used), "{name}");
            assert!(copies.iter().all(|c| c.1 < 4096), "{name}: nothing of it but the header is read: {copies:?}");
            assert!(std::fs::read(&rig.path).unwrap() == disk, "{name}");
        }
        // A FLUSH and a GET_ID of the right shape still work.
        let (rig, _) = free_rig("free-shape-flush", false);
        rig.free_request(T_FLUSH, 0, &[]);
        assert_eq!(rig.complete_one().0, S_OK);
        let (rig, _) = free_rig("free-shape-id", false);
        rig.free_request(T_GET_ID, 0, &[(FREE, 20, true)]);
        let (status, used, _) = rig.complete_one();
        assert_eq!((status, used), (S_OK, 21));
    }
    /// Admission charges a request of a driver without the limits for the one buffer it is streamed through.
    #[test]
    fn a_streamed_request_is_charged_its_buffer() {
        let desc = |gpa, len, write: bool| Descriptor::new(gpa, len, if write { 2 } else { 0 }, 0);
        let header = desc(0x1000, 16, false);
        let status = desc(0x9000, 1, true);
        let out = Streams::new(&[header, desc(0x10_0000, 64 << 20, false), status]).unwrap();
        assert_eq!((out.reservation(), out.reservation_unlimited()), (0, MAX_DATA + HEADER));
        let read = Streams::new(&[header, desc(0x10_0000, 64 << 20, true), status]).unwrap();
        assert_eq!((read.reservation(), read.reservation_unlimited()), (HEADER + MAX_DATA, HEADER + MAX_DATA));
        // Within the limits the two agree.
        let small = Streams::new(&[header, desc(0x10_0000, 4096, false), status]).unwrap();
        assert_eq!(small.reservation(), small.reservation_unlimited());
    }
    /// A streamed disk call is on the board like any other: one past the call limit has the watchdog cancel the VM,
    /// and the owner ends with the abandonment error once the call returns.
    #[test]
    fn a_streamed_call_past_the_call_limit_fails_the_vm() {
        let rig = Rig::build("free-overrun", 1, F_FLUSH, FREE_RAM, None);
        let limit = Duration::from_millis(500);
        let Profile::Block(d) = &rig.r.profile else {
            unreachable!()
        };
        *d.call_limit.lock().unwrap() = Some(limit);
        rig.disk.hold(true);
        rig.free_request(T_IN, 0, &[(FREE, 1 << 20, true)]);
        let result = rig.run_owner(|rig| {
            rig.publish(0);
            assert!(rig.kick());
            until("the first piece's call", || rig.disk.calls() == 1);
            let start = Instant::now();
            while !rig.cancel.load(SeqCst) {
                assert!(start.elapsed() < limit * 2, "no watchdog");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(start.elapsed() >= limit / 2);
        });
        let error = result.unwrap_err();
        assert!(error.contains("abandoned (a call that finished past the 500ms limit)"), "{error}");
        assert_eq!((rig.disk.calls(), rig.used_index()), (1, 0), "no later piece, nothing published");
    }
    /// A request far over the device's 4 MiB buffer budget (256 MiB as one descriptor, read then written) holds no
    /// buffer over one piece: every disk call and every copy is at most MAX_DATA, whatever the request's size.
    #[test]
    fn a_huge_request_of_a_driver_without_the_limits_is_streamed_through_one_piece() {
        const HUGE: usize = 256 << 20;
        const AT: u64 = 16 << 20;
        for kind in [T_IN, T_OUT] {
            let rig = Rig::build(&format!("free-huge-{kind}"), 1, F_FLUSH, AT as usize + HUGE + (1 << 20), Some((&[], false, 1 << 30)));
            let disk = Arc::new(Measured::default());
            let Profile::Block(d) = &rig.r.profile else {
                unreachable!()
            };
            *d.script.lock().unwrap() = Some(disk.clone());
            rig.free_request(kind, 2048, &[(AT, HUGE, kind == T_IN)]);
            let (status, used, copies) = rig.complete_one();
            assert_eq!(status, S_OK);
            check_copies(&copies);
            assert_eq!(disk.largest.load(SeqCst), MAX_DATA, "the largest disk buffer");
            if kind == T_IN {
                assert_eq!((used as usize, disk.read.load(SeqCst)), (HUGE + 1, HUGE));
                assert!(rig.get(AT, 4096) == [0x3c; 4096] && rig.get(AT + HUGE as u64 - 4096, 4096) == [0x3c; 4096]);
                settled(&rig);
            } else {
                assert_eq!((used, disk.wrote.load(SeqCst)), (1, HUGE));
            }
        }
    }
    /// A failed disk call is an I/O error for the whole request: nothing of it reaches the guest's buffer.
    #[test]
    fn a_driver_without_the_limits_gets_an_error_for_a_failed_read_and_no_data() {
        struct Fails;
        impl Calls for Fails {
            fn read(&self, _: &mut [u8], _: u64) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected read failure"))
            }
            fn write(&self, b: &[u8], _: u64) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn sync(&self, _: bool) -> std::io::Result<()> {
                Ok(())
            }
            fn write_zeroes(&self, _: u64, _: u64) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (rig, _) = free_rig("free-fail", false);
        let Profile::Block(d) = &rig.r.profile else {
            unreachable!()
        };
        *d.script.lock().unwrap() = Some(Arc::new(Fails));
        rig.put(FREE, &[0xa5; 4096]);
        rig.free_request(T_IN, 0, &[(FREE, 1 << 20, true)]);
        let (status, used, copies) = rig.complete_one();
        assert_eq!((status, used), (S_IOERR, 0));
        assert_eq!(rig.get(FREE, 4096), [0xa5; 4096]);
        check_copies(&copies);
    }
    /// `pieces`: any extents, cut at the window's bytes and runs, in order and whole.
    #[test]
    fn pieces_cut_extents_within_a_window() {
        let e = |gpa, len| Extent { gpa, len };
        assert_eq!(pieces(&[]).count(), 0);
        assert_eq!(pieces(&[e(0x1000, 512)]).collect::<Vec<_>>(), [vec![(0x1000, 512)]]);
        let big: Vec<_> = pieces(&[e(0x10_0000, 2 * MAX_DATA + 100), e(0x90_0000, 50)]).collect();
        assert_eq!(
            big,
            [
                vec![(0x10_0000, MAX_DATA)],
                vec![(0x10_0000 + MAX_DATA as u64, MAX_DATA)],
                vec![(0x10_0000 + 2 * MAX_DATA as u64, 100), (0x90_0000, 50)]
            ]
        );
        let many: Vec<Extent> = (0..2 * MAX_SEGMENTS + 1).map(|i| e(0x1000 * i as u64, 16)).collect();
        let cut: Vec<_> = pieces(&many).collect();
        assert_eq!(cut.iter().map(Vec::len).collect::<Vec<_>>(), [MAX_SEGMENTS, MAX_SEGMENTS, 1]);
        assert_eq!(cut.concat(), many.iter().map(|e| (e.gpa, e.len)).collect::<Vec<_>>());
        // Within the limits a request is one piece: what its own window holds.
        let most: Vec<Extent> = (0..MAX_SEGMENTS).map(|i| e(0x1000 * i as u64, MAX_SEGMENT)).collect();
        assert_eq!(pieces(&most).count(), 1);
        // Empty extents give no run.
        assert_eq!(pieces(&[e(0x1000, 0), e(0x2000, 8), e(0x3000, 0)]).collect::<Vec<_>>(), [vec![(0x2000, 8)]]);
    }

    #[test]
    fn a_reset_or_disable_racing_the_idle_clear_cancels_it_and_retires_after_the_retry() {
        for register in [reg::STATUS, reg::QUEUE_READY] {
            let rig = Rig::new(&format!("idle-{register}"));
            rig.disk.hold(true);
            let mut injected = false;
            // The idle path's clear is a lone flag write and an available-ring read.
            rig.on_copy(move |rig, spans| {
                if !injected && spans.len() == 2 && flag(spans, 0) {
                    injected = true;
                    rig.close(register);
                }
            });
            rig.run(|rig| {
                // Two requests: on the workers, so the owner idles (a lone one would be called inline).
                rig.publish(rig.read_request(0));
                rig.publish(rig.read_request(1));
                assert!(rig.kick());
                until("disk calls", || rig.disk.calls() == 2);
                // The canceled clear did not end the owner; its retry ran while the reset closed.
                until("retrying clear", || {
                    rig.deferred.lock().unwrap().is_some() && rig.flags() == 0
                });
                assert!(!rig.retired(), "the reset waits for the request on disk");
                rig.disk.hold(false);
                until("reset retired", || rig.retired());
            });
            let s = rig.r.lock();
            let generation = if register == reg::STATUS {
                s.generation
            } else {
                s.generations[0]
            };
            assert_eq!(generation, 1);
            assert_eq!(
                rig.used_index(),
                0,
                "the overtaken request was not published"
            );
        }
    }

    #[test]
    fn a_reset_overtaking_the_completion_clear_retires_after_the_retiring_clear() {
        let rig = Rig::new("completion");
        let mut injected = false;
        rig.on_copy(move |rig, spans| {
            if !injected && spans.len() > 2 && flag(spans, 0) {
                injected = true;
                rig.close(reg::STATUS);
            }
        });
        rig.run(|rig| {
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("reset retired", || rig.retired());
        });
        assert_eq!(rig.disk.calls(), 1);
        assert_eq!((rig.flags(), rig.used_index()), (0, 0));
        assert_eq!(rig.r.lock().generation, 1);
    }

    #[test]
    fn a_quiet_wait_with_a_request_on_disk_clears_the_flag_and_admits_unkicked_heads() {
        let rig = Rig::new("quiet");
        rig.disk.hold(true);
        let mut published = false;
        // Just before the idle clear the flag is still set: a head published now gets no kick, and only the clear's
        // read of the available index can find it.
        rig.on_copy(move |rig, spans| {
            if !published && spans.len() == 2 && flag(spans, 0) {
                published = true;
                assert_eq!(rig.flags(), USED_NO_NOTIFY);
                rig.publish(rig.read_request(1));
            }
        });
        rig.run(|rig| {
            // Two requests on the workers (a lone one would be called inline, and the owner would not idle).
            rig.publish(rig.read_request(0));
            rig.publish(rig.read_request(2));
            assert!(rig.kick());
            until("unkicked head admitted", || rig.disk.calls() == 3);
            rig.disk.hold(false);
            until("all completed", || rig.used_index() == 3);
            until("flag cleared", || rig.flags() == 0);
        });
        assert_eq!(rig.r.lock().generation, 0);
        let mut data = [0; 3];
        for k in 0..3 {
            let at = rig.b.ram.range(STATUS + k, 1).unwrap();
            // SAFETY: fixture RAM in bounds; the owner has stopped.
            data[k as usize] = unsafe { *at };
        }
        assert_eq!(data, [S_OK; 3]);
    }

    /// The status byte and data of request `k` (`read_request` or `indirect_read_request`).
    fn answer(rig: &Rig, k: u64) -> (u8, Vec<u8>) {
        let status = rig.b.ram.range(STATUS + k, 1).unwrap();
        let data = rig.b.ram.range(DATA + k * 512, 512).unwrap();
        // SAFETY: fixture RAM in bounds; the owner has stopped.
        unsafe { (*status, std::slice::from_raw_parts(data, 512).to_vec()) }
    }
    #[test]
    fn a_request_in_an_indirect_table_is_read_and_completed_like_a_direct_one() {
        let rig = Rig::new("indirect");
        assert_ne!(rig.r.lock().features & INDIRECT_DESC, 0);
        for k in 0..2 {
            rig.put(STATUS + k, &[0xff]);
        }
        rig.run(|rig| {
            rig.publish(rig.indirect_read_request(0, TABLES));
            rig.publish(rig.read_request(1));
            assert!(rig.kick());
            until("both completed", || rig.used_index() == 2);
        });
        for k in 0..2 {
            assert_eq!(answer(&rig, k), (S_OK, vec![0x5a; 512]), "request {k}");
        }
        assert_eq!(rig.r.lock().status & status::NEEDS_RESET, 0);
    }
    #[test]
    fn a_malformed_indirect_table_fails_the_device_after_the_requests_before_it() {
        // A table outside RAM, and one whose last entry points back at the first (a loop).
        for looped in [false, true] {
            let rig = Rig::new(&format!("indirect-bad-{looped}"));
            for k in 0..2 {
                rig.put(STATUS + k, &[0xff]);
            }
            rig.run(|rig| {
                rig.publish(rig.indirect_read_request(0, TABLES));
                if looped {
                    let head = rig.indirect_read_request(1, TABLES + 48);
                    rig.put(TABLES + 48 + 2 * 16 + 12, &u16::to_le_bytes(3));
                    rig.publish(head);
                } else {
                    rig.publish(rig.indirect_read_request(1, RAM as u64 - 16));
                }
                assert!(rig.kick());
                until("the first completed", || rig.used_index() == 1);
            });
            assert_eq!(answer(&rig, 0), (S_OK, vec![0x5a; 512]), "looped {looped}");
            assert_eq!(
                answer(&rig, 1).0,
                0xff,
                "the malformed request is never answered"
            );
            assert_ne!(rig.r.lock().status & status::NEEDS_RESET, 0);
        }
    }

    #[test]
    fn power_off_drains_with_the_flag_clear() {
        let rig = Rig::new("power");
        rig.disk.hold(true);
        rig.run(|rig| {
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("disk call", || rig.disk.calls() == 1);
            assert!(!rig.r.quiesce().unwrap());
            rig.disk.hold(false);
            until("drained", || rig.r.quiesce().unwrap());
        });
        assert_eq!((rig.flags(), rig.used_index()), (0, 1));
        // The lone request's call was the owner's (the final sync is no read or write).
        assert_eq!(rig.by_worker(), [false]);
    }

    #[test]
    fn holds_back_off_while_they_gather_too_little() {
        let mut h = Holds::new(2);
        // Queue 0 gathers one completion per hold: 1, 2, 4 ... completions pass unheld between tries.
        for skipped in [1, 2, 4, 8, 16, 32, 64, 64] {
            assert!(h.wants(0));
            h.held(0, 1);
            assert_eq!((h.total(), h.first.is_some()), (1, true));
            h.settle(1, 2);
            assert_eq!((h.total(), h.first), (0, None));
            assert_eq!((0..skipped).filter(|_| h.wants(0)).count(), 0);
            // Queue 1 is scored alone.
            assert!(h.wants(1));
        }
        // A hold that gathers enough ends the back-off; one that was not owed scores nothing.
        assert!(h.wants(0));
        h.held(0, 1);
        h.held(0, 1);
        h.held(1, 1);
        assert_eq!((h.full(2), h.full(1), h.full(3)), (1, 3, 0));
        // Queue 0's interrupt alone is raised: queue 1's hold goes on from the same start.
        h.settle(1, 2);
        assert!(h.wants(0) && h.first.is_some() && h.total() == 1);
        h.held(0, 1);
        h.clear();
        assert!(h.wants(0) && h.wants(1), "nothing scored");
        h.held(0, 1);
        h.settle(u8::MAX, 2);
        assert!(!h.wants(0) && h.wants(0), "back to one skipped");
    }
    /// The interrupt of a request completed while its target vCPU runs is held: kicks stay suppressed, the owner
    /// reads the ring itself, and the interrupt comes with the count bound or when the target halts.
    #[test]
    fn an_interrupt_is_held_while_its_target_runs() {
        let rig = Rig::new("hold");
        let interrupt = || rig.r.lock().interrupt;
        let ack = || {
            assert_eq!(
                rig.r
                    .access(0, reg::INTERRUPT_ACK, 4, Some(u64::from(USED_BUFFER))),
                Access::Completed(0)
            );
        };
        rig.run(|rig| {
            rig.r.target_runs.store(1, SeqCst);
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("first completed", || rig.used_index() == 1);
            // Held: nothing raised, the kicks still suppressed although nothing is in flight.
            until("first retired", || rig.r.lock().in_flight.is_empty());
            assert_eq!((interrupt(), rig.r.lock().owing), (0, 1));
            assert_eq!(rig.flags(), USED_NO_NOTIFY);
            // The next request needs no kick: the owner reads the ring while it holds.
            rig.publish(rig.read_request(1));
            assert!(!rig.kick());
            until("second completed", || rig.used_index() == 2);
            until("second retired", || rig.r.lock().in_flight.is_empty());
            assert_eq!((interrupt(), rig.r.lock().owing), (0, 1));
            assert!(
                rig.r.lock().busy.is_some(),
                "an owed interrupt keeps the device busy"
            );
            // The third reaches the count: one interrupt for the three.
            rig.publish(rig.read_request(2));
            assert!(!rig.kick());
            until("raised at the count", || interrupt() == USED_BUFFER);
            assert_eq!((rig.used_index(), rig.r.lock().owing), (3, 0));
            ack();
            // A held interrupt is raised once its target halts, and the queue then idles as usual: kicks again.
            rig.publish(rig.read_request(3));
            assert!(!rig.kick());
            until("fourth completed", || rig.used_index() == 4);
            until("fourth retired", || rig.r.lock().in_flight.is_empty());
            assert_eq!((interrupt(), rig.r.lock().owing), (0, 1));
            rig.r.target_runs.store(0, SeqCst);
            until("raised at the halt", || interrupt() == USED_BUFFER);
            until("kicks again", || rig.flags() == 0);
            ack();
            // That hold gathered one completion: the next is not held, though the target runs.
            rig.r.target_runs.store(1, SeqCst);
            rig.publish(rig.read_request(4));
            assert!(rig.kick());
            until("raised at once", || interrupt() == USED_BUFFER);
            until("idle", || {
                let s = rig.r.lock();
                rig.flags() == 0 && s.in_flight.is_empty() && s.busy.is_none()
            });
        });
        assert_eq!(rig.disk.calls(), 5);
    }
    #[test]
    fn two_request_queues_are_admitted_and_completed_each_on_its_own_rings() {
        let rig = Rig::with_queues("two-queues", 2);
        assert_eq!(rig.r.profile.queue_count(), 2);
        assert_ne!(rig.r.lock().features & F_MQ, 0);
        // Queue 1's request `k`: the same buffers as `read_request(k)`, its descriptors in queue 1's own table.
        let second = |k: u16| {
            let head = rig.read_request(k);
            for i in head..head + 3 {
                let at = rig.b.ram.range(DESC + u64::from(i) * 16, 16).unwrap();
                let mut d = [0; 16];
                // SAFETY: fixture RAM in bounds, written by this thread just above.
                unsafe { std::ptr::copy_nonoverlapping(at, d.as_mut_ptr(), 16) };
                rig.put(Q1 + DESC + u64::from(i) * 16, &d);
            }
            head
        };
        let (flags1, used1) = (
            || rig.word(Q1 + USED).load(SeqCst),
            || rig.word(Q1 + USED + 2).load(SeqCst),
        );
        rig.disk.hold(true);
        rig.run(|rig| {
            // Two requests on queue 0 go to the workers. (Its kick suppression comes and goes while they are on disk:
            // the quiet-wait clear.) Queue 1's flag is its own and was never set.
            rig.publish(rig.read_request(0));
            rig.publish(rig.read_request(1));
            assert!(rig.kick());
            until("queue 0 on disk", || rig.disk.calls() == 2);
            assert_eq!(flags1(), 0, "queue 1's driver still kicks");
            // Queue 1's request is admitted beside them, from its own ring, on its own kick.
            rig.put(Q1 + AVAIL + 4, &second(2).to_le_bytes());
            rig.word(Q1 + AVAIL + 2).store(1, SeqCst);
            assert_eq!(
                rig.r.access(0, reg::QUEUE_NOTIFY, 4, Some(1)),
                Access::Completed(0)
            );
            until("queue 1 on disk", || rig.disk.calls() == 3);
            assert_eq!((rig.used_index(), used1()), (0, 0));
            {
                let s = rig.r.lock();
                assert_eq!(s.in_flight.iter().filter(|id| id.queue == 1).count(), 1);
                assert_eq!(s.in_flight.iter().filter(|id| id.queue == 0).count(), 2);
            }
            rig.disk.hold(false);
            // Each completes in its own used ring, and each queue's flag clears once none of its requests is left.
            until("both queues completed", || {
                (rig.used_index(), used1()) == (2, 1)
            });
            until("both flags clear", || rig.flags() == 0 && flags1() == 0);
            let element = |used: u64, slot: u64| {
                let at = rig.b.ram.range(used + 4 + slot * 8, 8).unwrap();
                let mut e = [0; 8];
                // SAFETY: fixture RAM in bounds; the owner published these elements before the index read above.
                unsafe { std::ptr::copy_nonoverlapping(at, e.as_mut_ptr(), 8) };
                (
                    u32::from_le_bytes(e[..4].try_into().unwrap()),
                    u32::from_le_bytes(e[4..].try_into().unwrap()),
                )
            };
            let mut zero: Vec<_> = (0..2).map(|i| element(USED, i)).collect();
            zero.sort();
            assert_eq!(
                zero,
                [(0, 513), (3, 513)],
                "queue 0: heads 0 and 3, 512 bytes and a status each"
            );
            assert_eq!(element(Q1 + USED, 0), (6, 513), "queue 1: head 6");
            // (The owner updates its state after the copy that updated the rings.)
            until("state settled", || {
                let s = rig.r.lock();
                s.suppressed.iter().all(Option::is_none)
                    && (s.queues[0].next_used, s.queues[1].next_used) == (2, 1)
                    && s.in_flight.is_empty()
            });
        });
        assert_eq!(rig.disk.calls(), 3);
    }
    #[test]
    fn a_disable_of_one_request_queue_leaves_the_other_running() {
        let rig = Rig::with_queues("two-queues-disable", 2);
        rig.run(|rig| {
            // Queue 1 is disabled (a queue reset) with nothing in flight: it retires at once.
            for (register, value) in [(reg::QUEUE_SEL, 1), (reg::QUEUE_READY, 0)] {
                assert_eq!(
                    rig.r.access(0, register, 4, Some(value)),
                    Access::Completed(0)
                );
            }
            assert!(!rig.r.lock().queues[1].ready);
            // Queue 0 still serves.
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("queue 0 completed", || rig.used_index() == 1);
            // A head published on the disabled queue and its kick are dropped: nothing is admitted from it, while
            // queue 0 goes on.
            let head = rig.read_request(5);
            for i in head..head + 3 {
                let at = rig.b.ram.range(DESC + u64::from(i) * 16, 16).unwrap();
                let mut d = [0; 16];
                // SAFETY: fixture RAM in bounds, written by this thread just above.
                unsafe { std::ptr::copy_nonoverlapping(at, d.as_mut_ptr(), 16) };
                rig.put(Q1 + DESC + u64::from(i) * 16, &d);
            }
            rig.put(Q1 + AVAIL + 4, &head.to_le_bytes());
            rig.word(Q1 + AVAIL + 2).store(1, SeqCst);
            assert_eq!(
                rig.r.access(0, reg::QUEUE_NOTIFY, 4, Some(1)),
                Access::Completed(0)
            );
            rig.publish(rig.read_request(1));
            assert!(rig.kick());
            until("queue 0 again", || rig.used_index() == 2);
            assert!(rig.r.lock().in_flight.iter().all(|id| id.queue == 0));
            assert_eq!(rig.word(Q1 + USED + 2).load(SeqCst), 0);
        });
    }

    #[test]
    fn a_lone_request_is_called_inline_and_more_arriving_meanwhile_go_to_the_pool() {
        let rig = Rig::new("inline");
        rig.disk.hold(true);
        rig.run(|rig| {
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("inline call", || rig.disk.calls() == 1);
            // The owner is in the call: two more heads, unkicked (suppressed), wait for its completion's ring read.
            rig.publish(rig.read_request(1));
            rig.publish(rig.read_request(2));
            assert!(!rig.kick(), "kicks stay suppressed during the inline call");
            rig.disk.hold(false);
            until("two on the workers", || rig.used_index() == 3);
            // Nothing in flight again: a lone request is the owner's call once more.
            until("idle", || rig.flags() == 0);
            rig.publish(rig.read_request(3));
            assert!(rig.kick());
            until("inline again", || rig.used_index() == 4);
        });
        assert_eq!(rig.by_worker(), [false, true, true, false]);
    }

    /// While an interrupt is held the owner makes no disk call itself: the hold's limits are checked between calls.
    #[test]
    fn no_inline_call_while_an_interrupt_is_held() {
        let rig = Rig::new("held-inline");
        rig.run(|rig| {
            rig.r.target_runs.store(1, SeqCst);
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("first retired", || {
                rig.used_index() == 1 && rig.r.lock().in_flight.is_empty()
            });
            assert_eq!(rig.r.lock().owing, 1);
            rig.publish(rig.read_request(1));
            until("second completed", || rig.used_index() == 2);
            rig.r.target_runs.store(0, SeqCst);
        });
        assert_eq!(rig.by_worker(), [false, true]);
    }

    #[test]
    fn a_reset_or_disable_during_an_inline_call_waits_for_it_and_later_accesses_complete() {
        for register in [reg::STATUS, reg::QUEUE_READY] {
            let rig = Rig::new(&format!("inline-{register}"));
            rig.disk.hold(true);
            rig.run(|rig| {
                rig.publish(rig.read_request(0));
                assert!(rig.kick());
                until("inline call", || rig.disk.calls() == 1);
                rig.close(register);
                // A register read by another vCPU waits behind the reset, as during a worker's call.
                let Access::Deferred(read) = rig.r.access(2, reg::STATUS, 4, None) else {
                    panic!("an access behind a closing reset did not wait");
                };
                std::thread::sleep(Duration::from_millis(20));
                assert!(!rig.retired(), "the reset waits for the call");
                assert!(matches!(rig.r.poll(2, read), Access::Deferred(_)));
                rig.disk.hold(false);
                until("reset retired", || rig.retired());
                let status = if register == reg::STATUS { 0 } else { 15 };
                until("read completed", || {
                    rig.r.poll(2, read) == Access::Completed(status)
                });
            });
            assert_eq!(rig.by_worker(), [false]);
            assert_eq!((rig.flags(), rig.used_index()), (0, 0));
            let s = rig.r.lock();
            assert_eq!(s.generation + s.generations[0], 1);
        }
    }

    #[test]
    fn an_owner_panicking_in_its_inline_call_ends_with_its_watchdog() {
        let rig = Rig::new("panic");
        rig.disk.panics.store(true, SeqCst);
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rig.run_owner(|rig| {
                rig.publish(rig.read_request(0));
                assert!(rig.kick());
                until("inline call", || rig.disk.calls() == 1);
            })
        }));
        // The owner's own panic, not the body's timeout, propagates instead of hanging.
        let panic = ended.expect_err("the owner's panic propagates");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"injected disk panic"));
        assert_eq!(rig.by_worker(), [false]);
    }

    #[test]
    fn an_inline_call_past_the_call_limit_fails_the_vm() {
        let rig = Rig::new("overrun");
        let limit = Duration::from_millis(500);
        let Profile::Block(d) = &rig.r.profile else {
            unreachable!()
        };
        *d.call_limit.lock().unwrap() = Some(limit);
        rig.disk.hold(true);
        let result = rig.run_owner(|rig| {
            rig.publish(rig.read_request(0));
            assert!(rig.kick());
            until("inline call", || rig.disk.calls() == 1);
            // The watchdog cancels the VM while the owner is still in its call.
            let start = Instant::now();
            while !rig.cancel.load(SeqCst) {
                assert!(start.elapsed() < limit * 2, "no watchdog");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(start.elapsed() >= limit / 2);
            assert_eq!(rig.used_index(), 0);
        });
        let error = result.unwrap_err();
        assert!(error.contains("abandoned (a call that finished past the 500ms limit)"), "{error}");
        assert_eq!(rig.used_index(), 0, "the overrun call is not published");
    }

    #[test]
    fn spins_are_bounded_and_a_ring_is_never_lost() {
        let bell = Bell::default();
        let start = Instant::now();
        assert!(!bell.wait_spinning(Duration::from_millis(20), Duration::from_millis(5)));
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(20) && waited < Duration::from_secs(1));
        // A ring during the spin, during the sleep, and racing the switch from one to the other.
        let bell = &bell;
        std::thread::scope(|scope| {
            for i in 0..2000u32 {
                let ringer = scope.spawn(move || {
                    for _ in 0..(i * 7919) % 4096 {
                        std::hint::spin_loop();
                    }
                    bell.ring();
                });
                let spin = Duration::from_micros(u64::from(i % 3) * 2);
                assert!(
                    bell.wait_spinning(Duration::from_secs(2), spin),
                    "ring {i} lost"
                );
                ringer.join().unwrap();
            }
        });
        // A worker's spin ends at its bound, then it blocks until a job (or the pool's close).
        let (jobs, queue) = mpsc::sync_channel::<Ticket>(1);
        let start = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                jobs.send((7, Job::Flush(false))).unwrap();
            });
            let (slot, _) = receive(&queue, Duration::from_millis(5)).unwrap();
            assert_eq!(slot, 7);
        });
        assert!(start.elapsed() >= Duration::from_millis(30));
        drop(jobs);
        assert!(receive(&queue, Duration::from_millis(1)).is_err());
    }

    #[test]
    fn a_reset_canceling_a_later_gather_window_waits_for_the_flag_set_in_the_first() {
        let rig = Rig::new("gather");
        let mut windows = 0;
        // Gather windows read the large buffer; the first one also sets the flag.
        rig.on_copy(move |rig, spans| {
            let gather = spans
                .iter()
                .any(|t| matches!(t, Transfer::Read { gpa: BIG, .. }));
            if gather {
                windows += 1;
                assert_eq!(flag(spans, 1), windows == 1);
                if windows == 2 {
                    rig.close(reg::STATUS);
                }
            }
        });
        rig.run(|rig| {
            for k in 0..8 {
                rig.publish(rig.big_request(k));
            }
            assert!(rig.kick());
            until("reset retired", || rig.retired());
        });
        assert_eq!(rig.disk.calls(), 0);
        assert_eq!((rig.flags(), rig.used_index()), (0, 0));
        assert_eq!(rig.r.lock().generation, 1);
    }
}
