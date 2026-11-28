//! The shared-flush fixture's real host exits. CPU 0 reads the test device before its
//! capacity workload and writes it afterwards. Its read waits for the other vCPUs and its
//! write releases them. The synchronization words belong to the test driver.
use super::super::test_devices::TestDevice;
use crate::execution::{self, Area};
use natemu_abi::execution::{self as exec, cache};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const DEVICE: u64 = 0xfeb0_0000;
const COMPILE_RIP: u64 = 0x168000;

#[derive(Default)]
pub(super) struct Peers {
    device: AtomicBool,
    compiler: AtomicBool,
    began: AtomicBool,
    released: AtomicBool,
    failed: AtomicBool,
    before: AtomicU64,
}

impl Peers {
    fn wait(&self, ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() && !self.failed.load(SeqCst) {
            if start.elapsed() >= Duration::from_secs(15) {
                self.failed.store(true, SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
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
        let capacity = || {
            area.read_record::<u64>(
                cache::LOOKUP_OFFSET
                    + cache::CONTROL
                    + std::mem::offset_of!(cache::Control, capacity_flushes),
            )
        };
        let held = || n == 2 || (self.device.load(SeqCst) && self.compiler.load(SeqCst));
        match (area.vcpu(), m.gpa, m.write) {
            (0, DEVICE, 0) => {
                self.wait(|| execution::idle(execution::park_state(area.memory(), 1)) && held());
                self.before.store(capacity(), SeqCst);
                self.began.store(true, SeqCst);
            }
            (0, gpa, 1) if gpa == DEVICE + 8 => {
                if !self.began.load(SeqCst) || !held() || capacity() < self.before.load(SeqCst) + 2
                {
                    self.failed.store(true, SeqCst);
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

    pub(super) fn check(&self) -> Result<(), String> {
        if self.failed.load(SeqCst) || !self.released.load(SeqCst) {
            return Err(format!(
                "shared-flush hold failed: began {}, device {}, compiler {}, released {}",
                self.began.load(SeqCst),
                self.device.load(SeqCst),
                self.compiler.load(SeqCst),
                self.released.load(SeqCst)
            ));
        }
        Ok(())
    }
}
