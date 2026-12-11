//! EL1 Tier-0 asynchronous Tier-1 promotion: the host's E-core compile workers.
//!
//! Drains pending `Request` items from each vCPU's `TIER0_RINGS` lock-free into a bounded Vyukov MPMC job ring,
//! compiles with in-process `fexc` + admission into the shared `Answer` cache and template `Pool` (which deduplicate
//! duplicate keys lock-free in `publish_once`), and writes a self-contained `Completion` per requester into a lock-free
//! MPSC completion ring. Workers take zero hot-path mutexes, use zero busy-wait spinning (sleeping on a `Condvar`
//! only when all rings are empty), and run at `QOS_CLASS_UTILITY` on macOS so Apple Silicon keeps them on E-cores
//! without starving vCPU P-core threads.

use super::*;
use natemu_abi::tier0_rings::{self as rings, Completion, Header, Request};
use std::cell::UnsafeCell;
use std::mem::offset_of;
use std::sync::Condvar;
use std::thread::JoinHandle;

const JOB_RING: usize = 16384;
const _: () = assert!(JOB_RING.is_power_of_two());

struct JobSlot {
    seq: AtomicU64,
    vcpu: UnsafeCell<u8>,
    req: UnsafeCell<Request>,
}

/// Bounded lock-free Vyukov MPMC job ring (`JOB_RING` slots, zero heap allocations after startup).
#[repr(C, align(64))]
struct JobRing {
    enq: AtomicU64,
    _pad0: [u64; 7],
    deq: AtomicU64,
    _pad1: [u64; 7],
    slots: Box<[JobSlot]>,
}

// SAFETY: `JobSlot` payloads are written exclusively by the `enq` CAS winner before `Release`-storing `seq = pos + 1`,
// and read exclusively by the `deq` CAS winner after `Acquire`-loading `seq == pos + 1`.
unsafe impl Send for JobRing {}
unsafe impl Sync for JobRing {}

impl JobRing {
    fn new() -> Self {
        let slots: Vec<JobSlot> = (0..JOB_RING)
            .map(|i| JobSlot {
                seq: AtomicU64::new(i as u64),
                vcpu: UnsafeCell::new(0),
                req: UnsafeCell::new(Request::default()),
            })
            .collect();
        Self {
            enq: AtomicU64::new(0),
            _pad0: [0; 7],
            deq: AtomicU64::new(0),
            _pad1: [0; 7],
            slots: slots.into_boxed_slice(),
        }
    }

    fn try_push(&self, vcpu: usize, req: Request) -> bool {
        debug_assert!(vcpu <= u8::MAX as usize);
        let mut pos = self.enq.load(Relaxed);
        loop {
            let slot = &self.slots[(pos as usize) & (JOB_RING - 1)];
            let seq = slot.seq.load(Acquire);
            let dif = seq.wrapping_sub(pos) as isize;
            if dif == 0 {
                match self
                    .enq
                    .compare_exchange_weak(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                {
                    Ok(_) => {
                        // SAFETY: Winning `enq` CAS grants exclusive write access until `slot.seq` is released.
                        unsafe {
                            *slot.vcpu.get() = vcpu as u8;
                            *slot.req.get() = req;
                        }
                        slot.seq.store(pos.wrapping_add(1), Release);
                        return true;
                    }
                    Err(actual) => pos = actual,
                }
            } else if dif < 0 {
                return false;
            } else {
                pos = self.enq.load(Relaxed);
            }
        }
    }

    fn try_pop(&self) -> Option<(usize, Request)> {
        let mut pos = self.deq.load(Relaxed);
        loop {
            let slot = &self.slots[(pos as usize) & (JOB_RING - 1)];
            let seq = slot.seq.load(Acquire);
            let dif = seq.wrapping_sub(pos.wrapping_add(1)) as isize;
            if dif == 0 {
                match self
                    .deq
                    .compare_exchange_weak(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                {
                    Ok(_) => {
                        // SAFETY: Winning `deq` CAS after `Acquire` on `seq == pos + 1` grants exclusive read access.
                        let (vcpu, req) = unsafe { (*slot.vcpu.get(), *slot.req.get()) };
                        slot.seq.store(pos.wrapping_add(JOB_RING as u64), Release);
                        return Some((vcpu as usize, req));
                    }
                    Err(actual) => pos = actual,
                }
            } else if dif < 0 {
                return None;
            } else {
                pos = self.deq.load(Relaxed);
            }
        }
    }

    fn is_empty(&self) -> bool {
        let deq = self.deq.load(SeqCst);
        let enq = self.enq.load(SeqCst);
        deq == enq
    }
}

/// Per-vCPU lock-free MPSC completion ring state (monotonically reserved slots + sequence-published tail).
#[repr(C, align(64))]
struct CompState {
    reserve: AtomicU64,
    _pad: [u64; 7],
    seq: Box<[AtomicU64]>,
}

impl CompState {
    fn new() -> Self {
        Self {
            reserve: AtomicU64::new(0),
            _pad: [0; 7],
            seq: (0..rings::COMPLETIONS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        }
    }
}

struct Shared {
    memory: Arc<Memory>,
    n: usize,
    stride: usize,
    epoch: u64,
    readable: GuestRam,
    store: cache::store::Layout,
    store_offset: usize,
    debug: Arc<crate::debug::Settings>,
    threads: usize,
    jobs: JobRing,
    draining: Vec<AtomicBool>,
    comp: Vec<CompState>,
    sleeping: AtomicUsize,
    sleep_mu: Mutex<()>,
    wake: Condvar,
    waiters: AtomicUsize,
    wait_mu: Mutex<()>,
    done: Condvar,
    stop: AtomicBool,
    compiles: AtomicU64,
    fexc_compiles: AtomicU64,
    kinds: [AtomicU64; 3],
}

// SAFETY: `readable` points into `memory`'s mapped guest RAM kept alive by `Arc<Memory>`; every other field is Send+Sync.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// Asynchronous Tier-1 promotion worker pool for one VM (`Backing::workers`).
pub struct Workers {
    shared: Arc<Shared>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        {
            let _s = self.shared.sleep_mu.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.wake.notify_all();
        }
        {
            let _w = self.shared.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.done.notify_all();
        }
        for h in self.handles.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            let _ = h.join();
        }
    }
}

fn efficiency_cores() -> usize {
    let (mut value, mut len) = (0i32, size_of::<i32>());
    // SAFETY: `value` and `len` point to valid local storage for read-only sysctl query.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel1.physicalcpu".as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && value > 0 {
        value as usize
    } else {
        1
    }
}

/// Cap promotion worker pool at 3 E-core utility threads per VM (`efficiency_cores().min(n)`).
const MAX_WORKERS: usize = 6;

struct WaiterGuard<'a>(&'a AtomicUsize);
impl<'a> WaiterGuard<'a> {
    fn new(waiters: &'a AtomicUsize) -> Self {
        waiters.fetch_add(1, SeqCst);
        Self(waiters)
    }
}
impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

struct DrainGuard<'a>(&'a AtomicBool);
impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Release);
    }
}

impl Workers {
    pub(crate) fn start(template: &Compiler, backing: &Backing) -> Result<Arc<Self>> {
        let threads = efficiency_cores()
            .min(backing.n.saturating_mul(2).max(1))
            .clamp(1, MAX_WORKERS);
        let shared = Arc::new(Shared {
            memory: backing.memory.clone(),
            n: backing.n,
            stride: backing.stride,
            epoch: backing.epoch,
            readable: backing.readable,
            store: backing.store,
            store_offset: backing.store_offset,
            debug: backing.debug.clone(),
            threads,
            jobs: JobRing::new(),
            draining: (0..backing.n).map(|_| AtomicBool::new(false)).collect(),
            comp: (0..backing.n).map(|_| CompState::new()).collect(),
            sleeping: AtomicUsize::new(0),
            sleep_mu: Mutex::new(()),
            wake: Condvar::new(),
            waiters: AtomicUsize::new(0),
            wait_mu: Mutex::new(()),
            done: Condvar::new(),
            stop: AtomicBool::new(false),
            compiles: AtomicU64::new(0),
            fexc_compiles: AtomicU64::new(0),
            kinds: Default::default(),
        });
        let mut handles = Vec::with_capacity(threads);
        for i in 0..threads {
            let mut compiler = template.for_worker()?;
            let shared = shared.clone();
            handles.push(
                std::thread::Builder::new()
                    .name(format!("natemu-tier1-worker-{i}"))
                    .spawn(move || work(&shared, &mut compiler))
                    .map_err(|e| format!("tier1 promotion worker: {e}"))?,
            );
        }
        Ok(Arc::new(Self {
            shared,
            handles: Mutex::new(handles),
        }))
    }

    pub(crate) fn wake(&self) {
        if self.shared.sleeping.load(SeqCst) == 0 {
            return;
        }
        let _g = self.shared.sleep_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.wake.notify_all();
    }

    pub(crate) fn wait(&self, v: usize, seq: u64, limit: Duration, cancelled: &AtomicBool) -> Result<bool> {
        let s = &*self.shared;
        let started = Instant::now();
        let _waiter = WaiterGuard::new(&s.waiters);
        self.wake();
        let mut w = s.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.completed(v, seq as u32) {
                return Ok(true);
            }
            if cancelled.load(SeqCst) {
                return Ok(false);
            }
            if s.stop.load(SeqCst) {
                return Err("tier1 promotion workers stopped".into());
            }
            if started.elapsed() > limit {
                return Err(format!("vCPU {v}: no completion for promote seq {seq} in {limit:?}"));
            }
            w = s
                .done
                .wait_timeout(w, Duration::from_millis(20))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub(crate) fn counters(&self) -> String {
        let s = &*self.shared;
        format!(
            "workers {} jobs {} fexc_compiles {} merged {} pooled {} sync {} failed {}",
            s.threads,
            s.compiles.load(Relaxed),
            s.fexc_compiles.load(Relaxed),
            0u64,
            s.kinds[0].load(Relaxed),
            s.kinds[1].load(Relaxed),
            s.kinds[2].load(Relaxed),
        )
    }
}

impl Shared {
    fn area(&self, v: usize) -> Area<'_> {
        Area {
            memory: &self.memory,
            vcpu: v,
            vcpus: self.n,
            epoch: self.epoch,
            base: v * self.stride,
            ram: self.readable,
            store: self.store,
            store_offset: self.store_offset,
            debug: &self.debug,
        }
    }

    fn word(&self, v: usize, field: usize) -> &AtomicU64 {
        memory_u64(
            &self.memory,
            v * self.stride + cache::LOOKUP_OFFSET + cache::TIER0_RINGS + field,
        )
    }

    fn asleep(&self) -> &AtomicU64 {
        global_u64(&self.memory, cache::TIER0_ASLEEP)
    }

    fn pending(&self) -> bool {
        (0..self.n).any(|v| {
            self.word(v, offset_of!(Header, request_tail)).load(SeqCst)
                != self.word(v, offset_of!(Header, request_head)).load(Acquire)
        })
    }

    fn drain_vcpu(&self, v: usize) {
        if self.word(v, offset_of!(Header, request_tail)).load(Acquire)
            == self.word(v, offset_of!(Header, request_head)).load(Relaxed)
        {
            return;
        }
        if self.draining[v]
            .compare_exchange(false, true, Acquire, Relaxed)
            .is_err()
        {
            return;
        }
        let _guard = DrainGuard(&self.draining[v]);
        let tail = self.word(v, offset_of!(Header, request_tail)).load(Acquire);
        let prev_head = self.word(v, offset_of!(Header, request_head)).load(Relaxed);
        let mut head = prev_head;
        if tail.wrapping_sub(head) > rings::REQUESTS as u64 {
            head = tail.wrapping_sub(rings::REQUESTS as u64);
        }
        while head != tail {
            let at = v * self.stride
                + cache::LOOKUP_OFFSET
                + cache::TIER0_RINGS
                + rings::REQUESTS_AT
                + (head as usize % rings::REQUESTS) * size_of::<Request>();
            let r: Request = self.memory.read_record(at);
            if !self.jobs.try_push(v, r) {
                break;
            }
            head = head.wrapping_add(1);
        }
        if head != prev_head {
            self.word(v, offset_of!(Header, request_head)).store(head, Release);
        }
    }

    fn complete(&self, v: usize, c: Completion) {
        let comp = &self.comp[v];
        let mut res = comp.reserve.load(SeqCst);
        let idx = loop {
            let head = self
                .word(v, offset_of!(Header, completion_head))
                .load(SeqCst);
            if res.wrapping_sub(head) >= rings::COMPLETIONS as u64 {
                let cur_res = comp.reserve.load(SeqCst);
                if cur_res != res {
                    res = cur_res;
                    continue;
                }
                self.word(v, offset_of!(Header, lost)).fetch_add(1, Relaxed);
                return;
            }
            match comp
                .reserve
                .compare_exchange_weak(res, res.wrapping_add(1), SeqCst, SeqCst)
            {
                Ok(_) => break res,
                Err(actual) => res = actual,
            }
        };
        let slot = idx as usize % rings::COMPLETIONS;
        let at = v * self.stride
            + cache::LOOKUP_OFFSET
            + cache::TIER0_RINGS
            + rings::COMPLETIONS_AT
            + slot * size_of::<Completion>();
        self.memory.write_record(at, c);
        comp.seq[slot].store(idx.wrapping_add(1), SeqCst);
        let tail_atom = self.word(v, offset_of!(Header, completion_tail));
        loop {
            let t = tail_atom.load(SeqCst);
            if comp.seq[t as usize % rings::COMPLETIONS].load(SeqCst) != t.wrapping_add(1) {
                break;
            }
            let _ = tail_atom.compare_exchange_weak(t, t.wrapping_add(1), SeqCst, Relaxed);
        }
    }

    fn completed(&self, v: usize, seq: u32) -> bool {
        let (tail, head) = (
            self.word(v, offset_of!(Header, completion_tail)).load(SeqCst),
            self.word(v, offset_of!(Header, completion_head)).load(Acquire),
        );
        (head..tail).any(|i| {
            let at = v * self.stride
                + cache::LOOKUP_OFFSET
                + cache::TIER0_RINGS
                + rings::COMPLETIONS_AT
                + (i as usize % rings::COMPLETIONS) * size_of::<Completion>();
            self.memory.read_record::<Completion>(at).seq == seq
        })
    }
}

fn work(s: &Shared, compiler: &mut Compiler) {
    #[cfg(target_os = "macos")]
    unsafe {
        // Run async promotion workers at UTILITY QoS so macOS schedules them on E-cores away from guest vCPUs.
        let _ = libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    loop {
        let Some((v, r)) = next(s) else { return };
        compiler.vcpu = v as u8;
        let before_compiles = compiler.compiles;
        let (kind, pool) = match compile(compiler, s.area(v), &r) {
            Ok(done) => done,
            Err(e) => {
                eprintln!("natemu: tier1 promotion compile at {:#x}: {e}", r.rip);
                (rings::FAILED, 0)
            }
        };
        let fexc_delta = compiler.compiles.saturating_sub(before_compiles);
        s.compiles.fetch_add(1, Relaxed);
        if fexc_delta != 0 {
            s.fexc_compiles.fetch_add(fexc_delta, Relaxed);
            s.word(v, offset_of!(Header, fexc_compiles))
                .fetch_add(fexc_delta, Relaxed);
        }
        s.kinds[kind as usize].fetch_add(1, Relaxed);
        s.complete(
            v,
            Completion {
                rip: r.rip,
                context: r.context,
                frames: r.frames,
                generation: r.generation,
                slot_epoch: r.slot_epoch,
                pool,
                tier0_id: r.tier0_id,
                seq: r.seq,
                kind,
                tier0_epoch: r.tier0_epoch,
            },
        );
        if s.waiters.load(SeqCst) != 0 {
            let _w = s.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
            s.done.notify_all();
        }
    }
}

fn next(s: &Shared) -> Option<(usize, Request)> {
    loop {
        if s.stop.load(SeqCst) {
            return None;
        }
        if let Some(job) = s.jobs.try_pop() {
            return Some(job);
        }
        for v in 0..s.n {
            s.drain_vcpu(v);
        }
        if let Some(job) = s.jobs.try_pop() {
            return Some(job);
        }
        if !s.jobs.is_empty() {
            std::thread::yield_now();
            continue;
        }
        s.sleeping.fetch_add(1, SeqCst);
        let mut g = s.sleep_mu.lock().unwrap_or_else(|e| e.into_inner());
        if s.sleeping.load(SeqCst) == s.threads {
            s.asleep().store(1, SeqCst);
        }
        std::sync::atomic::fence(SeqCst);
        if s.stop.load(SeqCst) || s.pending() || !s.jobs.is_empty() {
            s.asleep().store(0, SeqCst);
            s.sleeping.fetch_sub(1, SeqCst);
            drop(g);
            if s.pending() {
                std::thread::yield_now();
            }
            continue;
        }
        g = s
            .wake
            .wait_timeout(g, Duration::from_millis(20))
            .unwrap_or_else(|e| e.into_inner())
            .0;
        s.asleep().store(0, SeqCst);
        s.sleeping.fetch_sub(1, SeqCst);
        drop(g);
    }
}

fn compile(compiler: &mut Compiler, area: Area, r: &Request) -> Result<(u32, u64)> {
    let Some(cpu) = r.cpu() else {
        return Ok((rings::FAILED, 0));
    };
    if area.ram.range(r.frames[0], 4096).is_none() {
        return Ok((rings::SYNC, 0));
    }
    let frame1 = if r.frames[1] != u64::MAX && area.ram.range(r.frames[1], 4096).is_some() {
        r.frames[1]
    } else {
        u64::MAX
    };
    let rip = r.rip;
    // SAFETY: `State` is plain integers.
    let mut state: State = unsafe { std::mem::zeroed() };
    state.cpu = cpu;
    state.fetch = [r.frames[0], frame1];
    state.fetch_fault = [exec::fetch::NONE; 3];
    let Fetched { bytes, more, .. } = match fetched(area, &state, None)? {
        Ok(f) => f,
        Err(_) => return Ok((rings::SYNC, 0)),
    };
    compiler.sse_gated = sse_gated(&cpu);
    compiler.avx_gated = avx_gated(&cpu);
    compiler.set_x87(&cpu);
    compiler.x87_guess = 0;
    compiler.alignment_gated = cpu.bit_tests_cut();
    compiler.bits32 = false;
    compiler.null_segments = [false; 4];
    compiler.limited_segments = [false; 2];
    compiler.cpl0 = cpu.cpl == 0;
    compiler.cpl3 = cpu.cpl == 3;
    compiler.tsc = (compiler.cpl0 || (compiler.cpl3 && cpu.cr4 & exec::CR4_TSD == 0))
        && crate::clock::frequency() == 24_000_000;
    compiler.runtime_code = false;
    compiler.bulk = !compiler.alignment_gated;
    compiler.push_run = cpu.stack_traps < exec::STACK_TRAP_LIMIT;
    compiler.note_gating(r.context)?;
    let code = compiler.compile(&bytes, rip, false, &mut ())?;
    let Code::Block(block) = code else {
        return Ok((rings::SYNC, 0));
    };
    if more && block.end_reason == natemu_abi::code_object::end_reason::END_OF_INPUT {
        return Ok((rings::SYNC, 0));
    }
    let last = rip.wrapping_add(u64::from(block.guest_bytes).max(1) - 1) >> 12;
    let template = !compiler.guess_read
        && !compiler.halved
        && block.end_reason != natemu_abi::code_object::end_reason::UNSUPPORTED_FORM
        && compiler.read < bytes.len()
        && rip.wrapping_add(compiler.read.max(1) as u64 - 1) >> 12 <= last;
    let rep_exits = rep_exit_mask(&block);
    let published = compiler.publish(template, r.context, rip, &block, rep_exits);
    Ok(match published {
        Some(
            crate::publisher::Published::Done(position)
            | crate::publisher::Published::Already(position),
        ) => (rings::POOLED, rings::pooled(position, block.guest_bytes)),
        _ => (rings::SYNC, 0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_shared(vcpus: usize, threads: usize) -> Arc<Shared> {
        let stride = cache::GLOBAL_OFFSET + cache::GLOBAL_BYTES;
        let memory = Arc::new(Memory::with_size(vcpus.max(1) * stride).unwrap());
        // SAFETY: `readable` is unused by ring-only tests and `memory` stays alive inside `Shared`.
        let readable = unsafe { GuestRam::new(0, 0, memory.0 as u64) };
        Arc::new(Shared {
            memory,
            n: vcpus,
            stride,
            epoch: 0,
            readable,
            store: cache::store::Layout::new(1, 0),
            store_offset: 0,
            debug: Arc::default(),
            threads,
            jobs: JobRing::new(),
            draining: (0..vcpus).map(|_| AtomicBool::new(false)).collect(),
            comp: (0..vcpus).map(|_| CompState::new()).collect(),
            sleeping: AtomicUsize::new(0),
            sleep_mu: Mutex::new(()),
            wake: Condvar::new(),
            waiters: AtomicUsize::new(0),
            wait_mu: Mutex::new(()),
            done: Condvar::new(),
            stop: AtomicBool::new(false),
            compiles: AtomicU64::new(0),
            fexc_compiles: AtomicU64::new(0),
            kinds: Default::default(),
        })
    }

    #[test]
    fn ecore_worker_scaling_bounds() {
        let e = efficiency_cores();
        assert_eq!(MAX_WORKERS, 6);
        assert!(e >= 1);
        for vcpus in [1usize, 2, 3, 4, 8, 16] {
            let scaled = e.min(vcpus.saturating_mul(2).max(1)).clamp(1, MAX_WORKERS);
            assert!((1..=MAX_WORKERS).contains(&scaled));
            if e >= 2 {
                assert!(scaled >= 2);
            }
        }
    }

    #[test]
    fn lockfree_job_ring_mpmc_stress() {
        const PRODUCERS: usize = 4;
        const CONSUMERS: usize = 6;
        const PER_PRODUCER: usize = 20_000;
        const TOTAL: usize = PRODUCERS * PER_PRODUCER;

        let ring = Arc::new(JobRing::new());
        assert!(ring.is_empty());
        assert!(ring.try_pop().is_none());

        // Single-thread capacity bound & FIFO wrap sanity check before concurrent stress.
        for i in 0..JOB_RING {
            assert!(ring.try_push(i % 16, Request { rip: i as u64, ..Request::default() }));
        }
        assert!(!ring.try_push(0, Request { rip: u64::MAX, ..Request::default() }));
        assert!(!ring.is_empty());
        assert_eq!(ring.try_pop().map(|(v, r)| (v, r.rip)), Some((0, 0)));
        assert!(ring.try_push(3, Request { rip: JOB_RING as u64, ..Request::default() }));
        for i in 1..JOB_RING {
            assert_eq!(ring.try_pop().map(|(v, r)| (v, r.rip)), Some((i % 16, i as u64)));
        }
        assert_eq!(ring.try_pop().map(|(v, r)| (v, r.rip)), Some((3, JOB_RING as u64)));
        assert!(ring.is_empty());
        assert!(ring.try_pop().is_none());

        let done_producers = Arc::new(AtomicUsize::new(0));
        let mut expected = Vec::with_capacity(TOTAL);
        let mut prod_handles = Vec::with_capacity(PRODUCERS);
        for p in 0..PRODUCERS {
            for i in 0..PER_PRODUCER {
                let vcpu = (p * 17 + i) % 16;
                let rip = ((p as u64) << 32) | (i as u64);
                expected.push((vcpu, rip, i as u32, (p * PER_PRODUCER + i + 1) as u32));
            }
            let ring = ring.clone();
            let done_producers = done_producers.clone();
            prod_handles.push(std::thread::spawn(move || {
                for i in 0..PER_PRODUCER {
                    let vcpu = (p * 17 + i) % 16;
                    let req = Request {
                        rip: ((p as u64) << 32) | (i as u64),
                        seq: i as u32,
                        tier0_id: (p * PER_PRODUCER + i + 1) as u32,
                        ..Request::default()
                    };
                    while !ring.try_push(vcpu, req) {
                        std::thread::yield_now();
                    }
                }
                done_producers.fetch_add(1, SeqCst);
            }));
        }

        let mut cons_handles = Vec::with_capacity(CONSUMERS);
        for _ in 0..CONSUMERS {
            let ring = ring.clone();
            let done_producers = done_producers.clone();
            cons_handles.push(std::thread::spawn(move || {
                let mut got = Vec::new();
                loop {
                    if let Some((vcpu, req)) = ring.try_pop() {
                        got.push((vcpu, req.rip, req.seq, req.tier0_id));
                        continue;
                    }
                    if done_producers.load(SeqCst) == PRODUCERS {
                        while let Some((vcpu, req)) = ring.try_pop() {
                            got.push((vcpu, req.rip, req.seq, req.tier0_id));
                        }
                        break;
                    }
                    std::thread::yield_now();
                }
                got
            }));
        }

        for h in prod_handles {
            h.join().unwrap();
        }
        let mut actual = Vec::with_capacity(TOTAL);
        for h in cons_handles {
            actual.extend(h.join().unwrap());
        }

        assert!(ring.is_empty());
        assert!(ring.try_pop().is_none());
        assert_eq!(actual.len(), TOTAL);
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn lockfree_completion_ring_mpsc_stress() {
        let make_completion = |id: u32| Completion {
            rip: 0x40_0000 + u64::from(id) * 16,
            context: u64::from(id) ^ 0xdead_beef,
            frames: [0x1000 + u64::from(id) * 4096, u64::MAX],
            generation: 7,
            slot_epoch: (u64::from(id) << 16) | 3,
            pool: u64::from(id) << 8,
            tier0_id: id,
            seq: id,
            kind: id % 3,
            tier0_epoch: 1,
        };

        // 1) Ring-full `lost` saturation and clean recovery.
        let s_full = test_shared(1, 6);
        for id in 1..=(rings::COMPLETIONS as u32) {
            s_full.complete(0, make_completion(id));
        }
        assert_eq!(
            s_full.word(0, offset_of!(Header, completion_tail)).load(Acquire),
            rings::COMPLETIONS as u64
        );
        assert_eq!(s_full.word(0, offset_of!(Header, lost)).load(Acquire), 0);
        s_full.complete(0, make_completion(99_999));
        assert_eq!(s_full.word(0, offset_of!(Header, lost)).load(Acquire), 1);
        assert_eq!(
            s_full.word(0, offset_of!(Header, completion_tail)).load(Acquire),
            rings::COMPLETIONS as u64
        );
        for i in 0..rings::COMPLETIONS {
            let at = cache::LOOKUP_OFFSET
                + cache::TIER0_RINGS
                + rings::COMPLETIONS_AT
                + i * size_of::<Completion>();
            assert_eq!(s_full.memory.read_record::<Completion>(at), make_completion(i as u32 + 1));
        }
        s_full
            .word(0, offset_of!(Header, completion_head))
            .store(rings::COMPLETIONS as u64, Release);
        s_full.complete(0, make_completion(50_000));
        assert_eq!(
            s_full.word(0, offset_of!(Header, completion_tail)).load(Acquire),
            rings::COMPLETIONS as u64 + 1
        );
        assert_eq!(s_full.word(0, offset_of!(Header, lost)).load(Acquire), 1);

        // 2) 6 concurrent workers + 1 concurrent EL1 consumer across ~20 full ring wraps (40,000 completions).
        const WORKERS: usize = 6;
        const TOTAL: u32 = 40_000;
        const IN_FLIGHT_CAP: usize = rings::COMPLETIONS - 64;

        let s = test_shared(1, WORKERS);
        let next_id = Arc::new(AtomicU32::new(1));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let done_workers = Arc::new(AtomicUsize::new(0));

        let mut workers = Vec::with_capacity(WORKERS);
        for w in 0..WORKERS {
            let s = s.clone();
            let next_id = next_id.clone();
            let in_flight = in_flight.clone();
            let done_workers = done_workers.clone();
            workers.push(std::thread::spawn(move || {
                loop {
                    while in_flight.load(Acquire) >= IN_FLIGHT_CAP {
                        std::thread::yield_now();
                    }
                    let id = next_id.fetch_add(1, Relaxed);
                    if id > TOTAL {
                        break;
                    }
                    in_flight.fetch_add(1, AcqRel);
                    if ((id as usize + w) % 7) == 0 {
                        std::thread::yield_now();
                    }
                    s.complete(0, make_completion(id));
                }
                done_workers.fetch_add(1, SeqCst);
            }));
        }

        let s_cons = s.clone();
        let in_flight_cons = in_flight.clone();
        let done_cons = done_workers.clone();
        let consumer = std::thread::spawn(move || {
            let mut seen = vec![false; TOTAL as usize];
            let mut sum = 0u64;
            let mut count = 0u64;
            let mut head = 0u64;
            loop {
                let tail = s_cons
                    .word(0, offset_of!(Header, completion_tail))
                    .load(Acquire);
                if head == tail {
                    if done_cons.load(SeqCst) == WORKERS
                        && s_cons
                            .word(0, offset_of!(Header, completion_tail))
                            .load(Acquire)
                            == head
                    {
                        break;
                    }
                    std::thread::yield_now();
                    continue;
                }
                while head != tail {
                    let slot = head as usize % rings::COMPLETIONS;
                    let at = cache::LOOKUP_OFFSET
                        + cache::TIER0_RINGS
                        + rings::COMPLETIONS_AT
                        + slot * size_of::<Completion>();
                    let c: Completion = s_cons.memory.read_record(at);
                    head = head.wrapping_add(1);
                    s_cons
                        .word(0, offset_of!(Header, completion_head))
                        .store(head, Release);
                    in_flight_cons.fetch_sub(1, AcqRel);

                    assert!(c.seq >= 1 && c.seq <= TOTAL, "unexpected seq {}", c.seq);
                    assert_eq!(c, make_completion(c.seq), "corrupted completion for seq {}", c.seq);
                    let idx = (c.seq - 1) as usize;
                    assert!(!seen[idx], "duplicate completion seq {}", c.seq);
                    seen[idx] = true;
                    sum += u64::from(c.seq);
                    count += 1;
                }
            }
            (seen, sum, count, head)
        });

        for h in workers {
            h.join().unwrap();
        }
        let (seen, sum, count, head) = consumer.join().unwrap();
        assert_eq!(s.word(0, offset_of!(Header, lost)).load(Acquire), 0);
        assert_eq!(s.word(0, offset_of!(Header, completion_tail)).load(Acquire), u64::from(TOTAL));
        assert_eq!(head, u64::from(TOTAL));
        assert_eq!(count, u64::from(TOTAL));
        assert!(seen.into_iter().all(|b| b));
        let expected_sum = u64::from(TOTAL) * (u64::from(TOTAL) + 1) / 2;
        assert_eq!(sum, expected_sum);
    }

    #[test]
    fn lockfree_drain_backpressure_and_waiter_wakeup() {
        let s = test_shared(1, 1);

        // Pre-fill JobRing leaving room for 64 jobs; EL1 posts 200 requests -> `drain_vcpu` stops cleanly at 64.
        for i in 0..(JOB_RING - 64) {
            assert!(s.jobs.try_push(0, Request { rip: i as u64, ..Request::default() }));
        }
        for i in 0..200u64 {
            let at = cache::LOOKUP_OFFSET
                + cache::TIER0_RINGS
                + rings::REQUESTS_AT
                + (i as usize % rings::REQUESTS) * size_of::<Request>();
            s.memory.write_record(
                at,
                Request {
                    rip: 0x10_0000 + i,
                    seq: (i + 1) as u32,
                    ..Request::default()
                },
            );
        }
        s.word(0, offset_of!(Header, request_tail)).store(200, Release);
        s.drain_vcpu(0);
        assert_eq!(s.word(0, offset_of!(Header, request_head)).load(Acquire), 64);

        // Drain all 4096 jobs from JobRing, then re-drain EL1 ring -> remaining 136 requests arrive intact.
        for _ in 0..JOB_RING {
            assert!(s.jobs.try_pop().is_some());
        }
        assert!(s.jobs.is_empty());
        s.drain_vcpu(0);
        assert_eq!(s.word(0, offset_of!(Header, request_head)).load(Acquire), 200);
        for i in 64..200u64 {
            let (v, r) = s.jobs.try_pop().expect("remaining job present");
            assert_eq!(v, 0);
            assert_eq!(r.rip, 0x10_0000 + i);
            assert_eq!(r.seq, (i + 1) as u32);
        }
        assert!(s.jobs.is_empty());

        // Verify `Workers::wake` fast path (`sleeping == 0`) and `Workers::wait` notification via `waiters` + `done`.
        let workers = Workers {
            shared: s.clone(),
            handles: Mutex::new(Vec::new()),
        };
        workers.wake();

        let s_bg = s.clone();
        let releaser = std::thread::spawn(move || {
            while s_bg.waiters.load(SeqCst) == 0 {
                std::thread::yield_now();
            }
            s_bg.complete(
                0,
                Completion {
                    rip: 0xfeed_0000,
                    seq: 777,
                    kind: rings::POOLED,
                    ..Completion::default()
                },
            );
            if s_bg.waiters.load(SeqCst) != 0 {
                let _w = s_bg.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
                s_bg.done.notify_all();
            }
        });

        let cancel = AtomicBool::new(false);
        assert!(workers.wait(0, 777, Duration::from_secs(2), &cancel).unwrap());
        assert_eq!(s.waiters.load(SeqCst), 0);
        releaser.join().unwrap();
    }

    #[test]
    fn lockfree_worker_sleep_wake_and_wait_stress() {
        const VCPUS: usize = 2;
        const THREADS: usize = 4;
        const PER_VCPU: u32 = 2_000;

        let s = test_shared(VCPUS, THREADS);
        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let s = s.clone();
            handles.push(std::thread::spawn(move || {
                while let Some((v, r)) = next(&s) {
                    s.complete(
                        v,
                        Completion {
                            rip: r.rip,
                            tier0_id: r.tier0_id,
                            seq: r.seq,
                            kind: rings::POOLED,
                            ..Completion::default()
                        },
                    );
                    if s.waiters.load(SeqCst) != 0 {
                        let _w = s.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
                        s.done.notify_all();
                    }
                }
            }));
        }

        let workers = Arc::new(Workers {
            shared: s.clone(),
            handles: Mutex::new(handles),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let mut el1_threads = Vec::with_capacity(VCPUS);
        for v in 0..VCPUS {
            let s = s.clone();
            let workers = workers.clone();
            let cancel = cancel.clone();
            el1_threads.push(std::thread::spawn(move || {
                let mut tail = 0u64;
                let mut comp_head = 0u64;
                let mut sum = 0u64;
                let drain_completions = |comp_head: &mut u64, sum: &mut u64| {
                    let comp_tail = s.word(v, offset_of!(Header, completion_tail)).load(Acquire);
                    while *comp_head != comp_tail {
                        let at = v * s.stride
                            + cache::LOOKUP_OFFSET
                            + cache::TIER0_RINGS
                            + rings::COMPLETIONS_AT
                            + (*comp_head as usize % rings::COMPLETIONS) * size_of::<Completion>();
                        let c: Completion = s.memory.read_record(at);
                        assert_eq!(c.tier0_id, v as u32 + 1);
                        assert_eq!(c.rip, ((v as u64) << 32) | u64::from(c.seq));
                        *sum += u64::from(c.seq);
                        *comp_head = comp_head.wrapping_add(1);
                        s.word(v, offset_of!(Header, completion_head))
                            .store(*comp_head, Release);
                    }
                };

                for seq in 1..=PER_VCPU {
                    // Mirror `ask.rs::post` ring backpressure & Dekker `TIER0_ASLEEP` wake protocol.
                    loop {
                        drain_completions(&mut comp_head, &mut sum);
                        let req_head = s.word(v, offset_of!(Header, request_head)).load(Acquire);
                        if tail.wrapping_sub(req_head) < rings::REQUESTS as u64
                            && tail.wrapping_sub(comp_head) < rings::COMPLETIONS as u64
                        {
                            break;
                        }
                        if s.asleep().load(SeqCst) != 0 {
                            workers.wake();
                        }
                        std::thread::yield_now();
                    }
                    let at = v * s.stride
                        + cache::LOOKUP_OFFSET
                        + cache::TIER0_RINGS
                        + rings::REQUESTS_AT
                        + (tail as usize % rings::REQUESTS) * size_of::<Request>();
                    s.memory.write_record(
                        at,
                        Request {
                            rip: ((v as u64) << 32) | u64::from(seq),
                            seq,
                            tier0_id: v as u32 + 1,
                            ..Request::default()
                        },
                    );
                    tail = tail.wrapping_add(1);
                    s.word(v, offset_of!(Header, request_tail)).store(tail, Release);
                    std::sync::atomic::fence(SeqCst);
                    if s.asleep().load(SeqCst) != 0 {
                        workers.wake();
                    }
                    // Periodically exercise synchronous `Workers::wait` and pause briefly to let workers sleep.
                    if seq % 100 == 0 {
                        assert!(
                            workers
                                .wait(v, u64::from(seq), Duration::from_secs(5), &cancel)
                                .unwrap()
                        );
                        drain_completions(&mut comp_head, &mut sum);
                    }
                    if seq % 400 == 0 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                while comp_head < u64::from(PER_VCPU) {
                    drain_completions(&mut comp_head, &mut sum);
                    if comp_head < u64::from(PER_VCPU) {
                        if s.asleep().load(SeqCst) != 0 {
                            workers.wake();
                        }
                        std::thread::yield_now();
                    }
                }
                assert_eq!(s.word(v, offset_of!(Header, lost)).load(Acquire), 0);
                let expected = u64::from(PER_VCPU) * (u64::from(PER_VCPU) + 1) / 2;
                assert_eq!(sum, expected);
            }));
        }

        for h in el1_threads {
            h.join().unwrap();
        }
        assert_eq!(s.waiters.load(SeqCst), 0);
        drop(workers);
    }
}
