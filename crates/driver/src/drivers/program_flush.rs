//! The shared-flush fixture's real host exits. CPU 0 reads the test device before its
//! capacity workload and writes it afterwards. Its read waits for the other vCPUs and its
//! write releases them. The synchronization words belong to the test driver.
use super::super::test_devices::TestDevice;
use crate::execution::{self, Area, Backing};
use natemu_abi::execution::{self as exec, cache};
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const DEVICE: u64 = 0xfeb0_0000;
const COMPILE_RIP: u64 = 0x168000;

pub(super) struct Peers {
    device: AtomicBool,
    compiler: AtomicBool,
    began: AtomicBool,
    released: AtomicBool,
    failed: AtomicBool,
    before: AtomicU64,
    store_header: Option<usize>,
    vcpu_bases: [usize; cache::MAX_VCPUS],
    baseline_req: AtomicU64,
    baseline_rel: AtomicU64,
    released_epoch: AtomicU64,
    baseline_acks: [AtomicU64; cache::MAX_VCPUS],
    baseline_flushes: [AtomicU64; cache::MAX_VCPUS],
    baseline_b_epoch: [AtomicU64; cache::MAX_VCPUS],
    baseline_b_req: [AtomicU64; cache::MAX_VCPUS],
    baseline_b_joins: [AtomicU64; cache::MAX_VCPUS],
    reason: Mutex<Option<String>>,
}

impl Peers {
    pub(super) fn new(
        store_header: Option<usize>,
        vcpu_bases: [usize; cache::MAX_VCPUS],
    ) -> Self {
        Self {
            device: AtomicBool::new(false),
            compiler: AtomicBool::new(false),
            began: AtomicBool::new(false),
            released: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            before: AtomicU64::new(0),
            store_header,
            vcpu_bases,
            baseline_req: AtomicU64::new(0),
            baseline_rel: AtomicU64::new(0),
            released_epoch: AtomicU64::new(0),
            baseline_acks: [const { AtomicU64::new(0) }; cache::MAX_VCPUS],
            baseline_flushes: [const { AtomicU64::new(0) }; cache::MAX_VCPUS],
            baseline_b_epoch: [const { AtomicU64::new(0) }; cache::MAX_VCPUS],
            baseline_b_req: [const { AtomicU64::new(0) }; cache::MAX_VCPUS],
            baseline_b_joins: [const { AtomicU64::new(0) }; cache::MAX_VCPUS],
            reason: Mutex::new(None),
        }
    }

    fn fail(&self, msg: impl Into<String>) {
        self.failed.store(true, SeqCst);
        let mut r = self.reason.lock().unwrap();
        if r.is_none() {
            *r = Some(msg.into());
        }
    }

    fn wait(&self, ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() && !self.failed.load(SeqCst) {
            if start.elapsed() >= Duration::from_secs(15) {
                self.fail("timeout waiting for peer hold/release");
                break;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    fn ctl_u64(area: Area, offset: usize) -> u64 {
        area.read_record::<u64>(cache::LOOKUP_OFFSET + cache::CONTROL + offset)
    }

    pub(super) fn posted(&self, rip: u64) {
        if rip == COMPILE_RIP {
            self.compiler.store(true, SeqCst);
            self.wait(|| self.released.load(SeqCst));
            self.compiler.store(false, SeqCst);
        }
    }

    pub(super) fn device_reply(&self, area: Area, n: usize) {
        let m: exec::Mmio = area.read_record(exec::MMIO_OFFSET);
        if m.status != exec::mmio::DONE {
            return;
        }
        let capacity = || Self::ctl_u64(area, std::mem::offset_of!(cache::Control, capacity_flushes));
        let held = || n == 2 || (self.device.load(SeqCst) && self.compiler.load(SeqCst));
        match (area.vcpu(), m.gpa, m.write) {
            (0, DEVICE, 0) => {
                self.wait(|| execution::idle(execution::park_state(area.memory(), 1)) && held());
                //Wait until held peers with store_header also show away[p] == 1.
                if let Some(hdr) = self.store_header {
                    self.wait(|| {
                        let (_, _, _, away) =
                            execution::store_barrier_snapshot_at(area.memory(), hdr);
                        (1..n).all(|p| away[p] != 0)
                    });
                    let (req, rel, ack, away) =
                        execution::store_barrier_snapshot_at(area.memory(), hdr);
                    self.baseline_req.store(req, SeqCst);
                    self.baseline_rel.store(rel, SeqCst);
                    for p in 0..n {
                        self.baseline_acks[p].store(ack[p], SeqCst);
                        if p > 0 && away[p] == 0 {
                            self.fail(format!("held peer {p} had away == 0 at baseline"));
                        }
                    }
                }
                for p in 0..n {
                    let base = self.vcpu_bases[p];
                    let mem = area.memory();
                    let read_ctl = |off: usize| -> u64 {
                        Backing::control_u64(mem, base, off)
                    };
                    self.baseline_flushes[p].store(
                        read_ctl(std::mem::offset_of!(cache::Control, flushes)),
                        SeqCst,
                    );
                    self.baseline_b_epoch[p].store(
                        read_ctl(std::mem::offset_of!(cache::Control, barrier_epoch)),
                        SeqCst,
                    );
                    self.baseline_b_req[p].store(
                        read_ctl(std::mem::offset_of!(cache::Control, barrier_requests)),
                        SeqCst,
                    );
                    self.baseline_b_joins[p].store(
                        read_ctl(std::mem::offset_of!(cache::Control, barrier_joins)),
                        SeqCst,
                    );
                }
                self.before.store(capacity(), SeqCst);
                self.began.store(true, SeqCst);
            }
            (0, gpa, 1) if gpa == DEVICE + 8 => {
                if !self.began.load(SeqCst) || !held() || capacity() < self.before.load(SeqCst) + 2
                {
                    self.fail(format!(
                        "bad capacity/hold state at release: began={}, held={}, cap={} (before {})",
                        self.began.load(SeqCst),
                        held(),
                        capacity(),
                        self.before.load(SeqCst)
                    ));
                } else if let Some(hdr) = self.store_header {
                    let (req, rel, ack, away) =
                        execution::store_barrier_snapshot_at(area.memory(), hdr);
                    let req0 = self.baseline_req.load(SeqCst);
                    let breq_after = Self::ctl_u64(
                        area,
                        std::mem::offset_of!(cache::Control, barrier_requests),
                    );
                    let breq_before = self.baseline_b_req[0].load(SeqCst);
                    if breq_after < breq_before + 2 || req < req0 + 2 || rel < req {
                        self.fail(format!(
                            "barrier did not advance across capacity flushes: breq {breq_before}->{breq_after}, req {req0}->{req}, rel {rel}"
                        ));
                    }
                    for p in 1..n {
                        if away[p] == 0 {
                            self.fail(format!("held peer {p} left away across barrier"));
                        }
                        if ack[p] != self.baseline_acks[p].load(SeqCst) {
                            self.fail(format!(
                                "held peer {p} ack changed while held: {} -> {}",
                                self.baseline_acks[p].load(SeqCst),
                                ack[p]
                            ));
                        }
                    }
                    self.released_epoch.store(rel, SeqCst);
                }
                self.released.store(true, SeqCst);
            }
            (2, gpa, 0) if gpa == DEVICE + TestDevice::COUNTER && m.value == 0 => {
                // The device has already counted this read. Return its reply to the resident only after release.
                self.device.store(true, SeqCst);
                self.wait(|| self.released.load(SeqCst));
                self.device.store(false, SeqCst);
            }
            _ => {}
        }
    }

    pub(super) fn check(&self, n: usize) -> Result<(), String> {
        let info = json!({
            "baseline_req": self.baseline_req.load(SeqCst),
            "baseline_rel": self.baseline_rel.load(SeqCst),
            "released_epoch": self.released_epoch.load(SeqCst),
            "baseline_acks": (0..n).map(|p| self.baseline_acks[p].load(SeqCst)).collect::<Vec<_>>(),
            "baseline_flushes": (0..n).map(|p| self.baseline_flushes[p].load(SeqCst)).collect::<Vec<_>>(),
            "baseline_barrier_epoch": (0..n).map(|p| self.baseline_b_epoch[p].load(SeqCst)).collect::<Vec<_>>(),
            "baseline_barrier_requests": (0..n).map(|p| self.baseline_b_req[p].load(SeqCst)).collect::<Vec<_>>(),
            "baseline_barrier_joins": (0..n).map(|p| self.baseline_b_joins[p].load(SeqCst)).collect::<Vec<_>>(),
            "leader_baseline_flushes": self.baseline_flushes[0].load(SeqCst),
            "leader_baseline_barrier_epoch": self.baseline_b_epoch[0].load(SeqCst),
            "leader_baseline_barrier_requests": self.baseline_b_req[0].load(SeqCst),
            "leader_baseline_barrier_joins": self.baseline_b_joins[0].load(SeqCst),
        });
        eprintln!("flush-peers: {info}");
        if self.failed.load(SeqCst) || !self.released.load(SeqCst) {
            return Err(format!(
                "shared-flush hold failed ({}): began {}, device {}, compiler {}, released {}",
                self.reason.lock().unwrap().as_deref().unwrap_or("none"),
                self.began.load(SeqCst),
                self.device.load(SeqCst),
                self.compiler.load(SeqCst),
                self.released.load(SeqCst)
            ));
        }
        Ok(())
    }
}
