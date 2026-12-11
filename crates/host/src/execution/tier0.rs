//! EL1 Tier-0 asynchronous Tier-1 promotion: the host's E-core compile workers.
//!
//! Reads pending `Request` items from each vCPU's `TIER0_RINGS`, deduplicates in-flight requests by compile key
//! while preserving full per-requester metadata (`vcpu`, `seq`, `tier0_id`, `generation`, `slot_epoch`, `frames`),
//! compiles with in-process `fexc` + admission into the shared `Answer` cache and template `Pool`, and writes a
//! self-contained `Completion` per requester. Workers use zero spinning (`SPIN = Duration::ZERO`) and run at
//! `QOS_CLASS_UTILITY` on macOS so Apple Silicon keeps them on E-cores without starving vCPU P-core threads.

use super::*;
use natemu_abi::tier0_rings::{self as rings, Completion, Header, Request};
use std::mem::offset_of;
use std::sync::Condvar;
use std::thread::JoinHandle;

/// Deduplication identity across vCPUs/epochs (excludes `tier0_id`, `generation`, `slot_epoch`, and `seq`).
type Key = (u64, u64, [u64; 2], u32, u16, u8, u8, u8, u8);

fn key(r: &Request) -> Key {
    (r.rip, r.context, r.frames, r.mxcsr, r.fcw, r.xcr0, r.controls, r.cpl, r.flags)
}

#[derive(Clone, Copy)]
struct Requester {
    vcpu: usize,
    seq: u32,
    tier0_id: u32,
    generation: u64,
    slot_epoch: u64,
    frames: [u64; 2],
}

struct Queue {
    /// Distinct jobs taken from the rings in arrival order.
    jobs: VecDeque<(usize, Request)>,
    /// All requesters waiting on each queued or in-flight compile key.
    requesters: HashMap<Key, Vec<Requester>>,
    /// Workers currently asleep on `wake`.
    sleeping: usize,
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
    queue: Mutex<Queue>,
    wake: Condvar,
    done: Condvar,
    appending: Vec<Mutex<()>>,
    stop: AtomicBool,
    compiles: AtomicU64,
    fexc_compiles: AtomicU64,
    merged: AtomicU64,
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
            let _q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.wake.notify_all();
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

/// Zero busy-wait: workers block cleanly on `Condvar` when rings are empty.
const SPIN: Duration = Duration::ZERO;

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
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                requesters: HashMap::new(),
                sleeping: 0,
            }),
            wake: Condvar::new(),
            done: Condvar::new(),
            appending: (0..backing.n).map(|_| Mutex::new(())).collect(),
            stop: AtomicBool::new(false),
            compiles: AtomicU64::new(0),
            fexc_compiles: AtomicU64::new(0),
            merged: AtomicU64::new(0),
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
        let _q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.wake.notify_all();
    }

    pub(crate) fn wait(&self, v: usize, seq: u64, limit: Duration, cancelled: &AtomicBool) -> Result<bool> {
        let s = &*self.shared;
        let started = Instant::now();
        let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
        s.wake.notify_all();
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
            q = s
                .done
                .wait_timeout(q, Duration::from_millis(20))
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
            s.merged.load(Relaxed),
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
            self.word(v, offset_of!(Header, request_tail)).load(Acquire)
                != self.word(v, offset_of!(Header, request_head)).load(Relaxed)
        })
    }

    fn take(&self, q: &mut Queue) {
        for v in 0..self.n {
            let (tail, mut head) = (
                self.word(v, offset_of!(Header, request_tail)).load(Acquire),
                self.word(v, offset_of!(Header, request_head)).load(Relaxed),
            );
            if tail.wrapping_sub(head) > rings::REQUESTS as u64 {
                head = tail - rings::REQUESTS as u64;
            }
            while head != tail {
                let at = v * self.stride
                    + cache::LOOKUP_OFFSET
                    + cache::TIER0_RINGS
                    + rings::REQUESTS_AT
                    + (head as usize % rings::REQUESTS) * size_of::<Request>();
                let r: Request = self.memory.read_record(at);
                head = head.wrapping_add(1);
                let req = Requester {
                    vcpu: v,
                    seq: r.seq,
                    tier0_id: r.tier0_id,
                    generation: r.generation,
                    slot_epoch: r.slot_epoch,
                    frames: r.frames,
                };
                let k = key(&r);
                match q.requesters.get_mut(&k) {
                    Some(list) => {
                        list.push(req);
                        self.merged.fetch_add(1, Relaxed);
                        self.word(v, offset_of!(Header, merged)).fetch_add(1, Relaxed);
                    }
                    None => {
                        q.requesters.insert(k, vec![req]);
                        q.jobs.push_back((v, r));
                    }
                }
            }
            self.word(v, offset_of!(Header, request_head)).store(head, Release);
        }
    }

    fn complete(&self, v: usize, c: Completion) {
        let _one = self.appending[v].lock().unwrap_or_else(|e| e.into_inner());
        let (tail, head) = (
            self.word(v, offset_of!(Header, completion_tail)).load(Relaxed),
            self.word(v, offset_of!(Header, completion_head)).load(Acquire),
        );
        if tail.wrapping_sub(head) >= rings::COMPLETIONS as u64 {
            self.word(v, offset_of!(Header, lost)).fetch_add(1, Relaxed);
            return;
        }
        let at = v * self.stride
            + cache::LOOKUP_OFFSET
            + cache::TIER0_RINGS
            + rings::COMPLETIONS_AT
            + (tail as usize % rings::COMPLETIONS) * size_of::<Completion>();
        self.memory.write_record(at, c);
        self.word(v, offset_of!(Header, completion_tail))
            .store(tail.wrapping_add(1), Release);
    }

    fn completed(&self, v: usize, seq: u32) -> bool {
        let (tail, head) = (
            self.word(v, offset_of!(Header, completion_tail)).load(Acquire),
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
        let requesters = {
            let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.requesters.remove(&key(&r)).unwrap_or_default()
        };
        for req in requesters {
            s.kinds[kind as usize].fetch_add(1, Relaxed);
            s.complete(
                req.vcpu,
                Completion {
                    rip: r.rip,
                    context: r.context,
                    frames: req.frames,
                    generation: req.generation,
                    slot_epoch: req.slot_epoch,
                    pool,
                    tier0_id: req.tier0_id,
                    seq: req.seq,
                    kind,
                    _pad: 0,
                },
            );
        }
        let _q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
        s.done.notify_all();
    }
}

fn next(s: &Shared) -> Option<(usize, Request)> {
    let mut spun = Instant::now();
    let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if s.stop.load(SeqCst) {
            return None;
        }
        s.take(&mut q);
        if let Some(job) = q.jobs.pop_front() {
            return Some(job);
        }
        if !SPIN.is_zero() && spun.elapsed() < SPIN {
            drop(q);
            std::hint::spin_loop();
            std::thread::yield_now();
            q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        q.sleeping += 1;
        if q.sleeping == s.threads {
            s.asleep().store(1, SeqCst);
            if s.pending() {
                s.asleep().store(0, SeqCst);
                q.sleeping -= 1;
                continue;
            }
        }
        q = s
            .wake
            .wait_timeout(q, Duration::from_millis(20))
            .unwrap_or_else(|e| e.into_inner())
            .0;
        q.sleeping -= 1;
        s.asleep().store(0, SeqCst);
        spun = Instant::now();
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
}
