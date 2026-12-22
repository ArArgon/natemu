//! Deterministic S3b VM-wide flush barrier verification controllers (`--s3b-test`).
use super::super::test_devices::DeferControl;
use crate::execution::{self, Backing, Stops};
use natemu::vm::Machine;
use natemu_abi::execution::{self as exec, State, cache};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct S3bHook {
    pub(super) hold_page_vcpu: Option<usize>,
    pub(super) page_held: AtomicBool,
    pub(super) page_release: AtomicBool,
    pub(super) page_holds: AtomicU64,
    pub(super) page_releases: AtomicU64,
    pub(super) hold_port_vcpu: Option<usize>,
    pub(super) port_held: AtomicBool,
    pub(super) port_release: AtomicBool,
    pub(super) hold_step_vcpu: Option<usize>,
    pub(super) hold_step_rip: Option<u64>,
    pub(super) translation_held: AtomicBool,
    pub(super) translation_release: AtomicBool,
    pub(super) translation_holds: AtomicU64,
    pub(super) aborted: AtomicBool,
    pub(super) expired: AtomicBool,
}

impl S3bHook {
    pub(super) fn reply(&self, kind: &execution::ReplyKind, vcpu: usize, request: u64, rip: u64) {
        match kind {
            execution::ReplyKind::Page if self.hold_page_vcpu == Some(vcpu) => {
                let seq = self.page_holds.fetch_add(1, SeqCst) + 1;
                self.page_held.store(true, SeqCst);
                let start = Instant::now();
                while !self.page_release.load(SeqCst)
                    && self.page_releases.load(SeqCst) < seq
                    && !self.aborted.load(SeqCst)
                    && start.elapsed() < Duration::from_secs(15)
                {
                    std::thread::sleep(Duration::from_micros(50));
                }
                if !self.page_release.load(SeqCst)
                    && self.page_releases.load(SeqCst) < seq
                    && !self.aborted.load(SeqCst)
                {
                    self.expired.store(true, SeqCst);
                }
                self.page_held.store(false, SeqCst);
            }
            execution::ReplyKind::Port if self.hold_port_vcpu == Some(vcpu) => {
                self.port_held.store(true, SeqCst);
                let start = Instant::now();
                while !self.port_release.load(SeqCst)
                    && !self.aborted.load(SeqCst)
                    && start.elapsed() < Duration::from_secs(15)
                {
                    std::thread::sleep(Duration::from_micros(50));
                }
                if !self.port_release.load(SeqCst) && !self.aborted.load(SeqCst) {
                    self.expired.store(true, SeqCst);
                }
                self.port_held.store(false, SeqCst);
            }
            execution::ReplyKind::Translation
                if self.hold_step_vcpu == Some(vcpu)
                    && request == exec::REQUEST_STEP
                    && self.hold_step_rip.is_none_or(|target| target == rip) =>
            {
                let seq = self.translation_holds.fetch_add(1, SeqCst) + 1;
                if seq == 1 {
                    self.translation_held.store(true, SeqCst);
                    let start = Instant::now();
                    while !self.translation_release.load(SeqCst)
                        && !self.aborted.load(SeqCst)
                        && start.elapsed() < Duration::from_secs(15)
                    {
                        std::thread::sleep(Duration::from_micros(50));
                    }
                    if !self.translation_release.load(SeqCst) && !self.aborted.load(SeqCst) {
                        self.expired.store(true, SeqCst);
                    }
                    self.translation_held.store(false, SeqCst);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Spec {
    pub(super) mode: String,
    pub(super) args: Vec<u64>,
}

impl Spec {
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut parts = text.split(',');
        let mode = parts.next().filter(|s| !s.is_empty()).ok_or("missing --s3b-test mode")?.to_string();
        let mut args = Vec::new();
        for p in parts {
            let v = u64::from_str_radix(p.trim().trim_start_matches("0x"), 16)
                .map_err(|_| format!("--s3b-test bad hex arg {p:?}"))?;
            args.push(v);
        }
        Ok(Self { mode, args })
    }

    pub(super) fn hold_page_vcpu(&self) -> Option<usize> {
        if matches!(
            self.mode.as_str(),
            "page-catchup"
                | "held-exit-race"
                | "readable-pages-retry"
                | "retfar-split"
                | "mapped-unassigned-reset"
                | "mmio-ones-page-race"
        ) {
            Some(1)
        } else if self.mode == "drop-slot-reuse" {
            Some(0)
        } else {
            None
        }
    }

    pub(super) fn hold_port_vcpu(&self) -> Option<usize> {
        (self.mode == "ins-split").then_some(1)
    }

    pub(super) fn hold_step_vcpu(&self) -> Option<usize> {
        (self.mode == "step-split").then_some(1)
    }

    pub(super) fn hold_step_rip(&self) -> Option<u64> {
        (self.mode == "step-split").then(|| self.args.get(2).copied()).flatten()
    }
}

fn wait_until(
    backing: &Backing,
    ended: &AtomicBool,
    limit: Duration,
    mut pred: impl FnMut() -> bool,
) -> Result<(), String> {
    let start = Instant::now();
    while !pred() {
        if ended.load(SeqCst) {
            // (Every vCPU the VM has: at 1 vCPU there is no vCPU 1.)
            let states: Vec<String> = (0..backing.vcpus())
                .map(|v| {
                    let st: State = backing.vcpu(v).read_record(exec::STATE_OFFSET);
                    let ev = execution::events_snapshot(backing.memory(), v);
                    let c: cache::Control = backing.vcpu(v).read_record(cache::LOOKUP_OFFSET + cache::CONTROL);
                    format!(
                        "v{v} stop={} rip={:#x} rflags={:#x} events={ev:x?} irqs={} sgis_in={} sgis_out={} halts={}",
                        st.stop, st.cpu.rip, st.cpu.rflags, c.irqs, c.irq_sgis, c.sgis, st.halts
                    )
                })
                .collect();
            return Err(format!(
                "VM ended while waiting for S3b condition ({}; barrier {:?})",
                states.join("; "),
                backing.store_barrier_snapshot()
            ));
        }
        if start.elapsed() >= limit {
            return Err("timed out waiting for S3b condition".into());
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    Ok(())
}

fn ram_u64(backing: &Backing, gpa: u64) -> Result<u64, String> {
    let mut b = [0u8; 8];
    // SAFETY: `backing.ram()` outlives this call inside `run_program`.
    if !unsafe { backing.ram() }.copy_out(gpa, &mut b) {
        return Err(format!("ram read {gpa:#x} out of range"));
    }
    Ok(u64::from_le_bytes(b))
}

fn write_ram_u64(backing: &Backing, gpa: u64, val: u64) -> Result<(), String> {
    if !unsafe { backing.ram() }.copy_in(gpa, &val.to_le_bytes()) {
        return Err(format!("ram write {gpa:#x} out of range"));
    }
    Ok(())
}

fn ctl_u64(backing: &Backing, v: usize, offset: usize) -> u64 {
    backing
        .vcpu(v)
        .read_record::<u64>(cache::LOOKUP_OFFSET + cache::CONTROL + offset)
}

#[allow(unused_variables)]
pub(super) fn run(
    spec: &Spec,
    backing: &Backing,
    machine: &Machine,
    stops: &Stops,
    ended: &AtomicBool,
    hook: &S3bHook,
    defer: Option<&Arc<DeferControl>>,
    port_reads: Option<&Arc<AtomicU64>>,
) -> Result<Value, String> {
    let timeout = Duration::from_secs(15);
    match spec.mode.as_str() {
        "page-catchup" => {
            // Args: [SIG, GO, TARGET]
            let [sig, go, target] = spec.args[..] else {
                return Err("page-catchup requires SIG,GO,TARGET".into());
            };
            wait_until(backing, ended, timeout, || ram_u64(backing, sig).unwrap_or(0) == 1 && hook.page_held.load(SeqCst))?;
            let (req0, rel0, _, away0) = backing
                .store_barrier_snapshot();
            if away0[1] == 0 {
                return Err("vCPU 1 not away while held at ReplyKind::Page".into());
            }
            if execution::record_pending_word(backing.memory(), 1) & cache::FLUSH != 0 {
                return Err("unexpected Record[1].FLUSH before patch".into());
            }
            let st1: State = backing.vcpu(1).read_record(exec::STATE_OFFSET);
            let gen_at_hold = st1.generation;
            let bjoins_before = ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_joins));
            // Patch the faulting load instruction itself in RAM (no guest-store PAGES notification)
            // from `mov r14d, dword ptr [rbx]; nop; nop; nop` (6 bytes) to `mov r14d, 0x13572468`.
            if !unsafe { backing.ram() }.copy_in(target, &[0x41, 0xbe, 0x68, 0x24, 0x57, 0x13]) {
                return Err(format!("page-catchup patch at {target:#x} out of range"));
            }
            write_ram_u64(backing, go, 1)?;
            wait_until(backing, ended, timeout, || ram_u64(backing, go).unwrap_or(0) == 2)?;
            let (req1, rel1, _, _) = backing.store_barrier_snapshot();
            if req1 <= req0 || rel1 < req1 {
                return Err(format!("barrier did not finish: req {req0}->{req1}, rel {rel0}->{rel1}"));
            }
            if execution::record_pending_word(backing.memory(), 1) & cache::FLUSH != 0 {
                return Err("Record[1].FLUSH must stay 0 in positive-store mode".into());
            }
            hook.page_release.store(true, SeqCst);
            wait_until(backing, ended, timeout, || !hook.page_held.load(SeqCst))?;
            Ok(json!({
                "mode": "page-catchup",
                "target": format!("{target:#x}"),
                "gen_at_hold": gen_at_hold,
                "req_before": req0,
                "req_after": req1,
                "bjoins_before": bjoins_before,
            }))
        }
        "host-flush-window" => {
            #[cfg(not(feature = "io-test-hooks"))]
            return Err("host-flush-window requires io-test-hooks build".into());
            #[cfg(feature = "io-test-hooks")]
            run_host_flush_window(spec, backing, machine, stops, ended)
        }
        "away-link-check" => {
            #[cfg(not(feature = "io-test-hooks"))]
            return Err("away-link-check requires io-test-hooks build".into());
            #[cfg(feature = "io-test-hooks")]
            run_away_link_check(spec, backing, machine, stops, ended)
        }
        "init-repark" => {
            // Args: [SIG, GO]
            let [sig, go] = spec.args[..] else {
                return Err("init-repark requires SIG,GO".into());
            };
            wait_until(backing, ended, timeout, || {
                ram_u64(backing, sig).unwrap_or(0) == 1
                    && execution::idle(execution::park_state(backing.memory(), 1))
            })?;
            // vCPU 1 is now parked in startup::wait after running active code and taking INIT.
            let (req0, rel0, ack0, away0) = backing
                .store_barrier_snapshot();
            if away0[1] == 0 {
                return Err("INIT-reparked AP vCPU 1 has Header::away[1] == 0 while parked in startup::wait".into());
            }
            let ack1_before = ack0[1];
            write_ram_u64(backing, go, 1)?;
            wait_until(backing, ended, timeout, || ram_u64(backing, go).unwrap_or(0) == 2)?;
            let (req1, rel1, ack1, away1) = backing.store_barrier_snapshot();
            if req1 < req0 + 2 || rel1 < req1 {
                return Err(format!("leader did not finish 2 barriers: req {req0}->{req1}, rel {rel0}->{rel1}"));
            }
            if away1[1] == 0 || ack1[1] != ack1_before {
                return Err(format!(
                    "parked AP mutated barrier state while in startup::wait: away={}, ack {} -> {}",
                    away1[1], ack1_before, ack1[1]
                ));
            }
            write_ram_u64(backing, go, 3)?;
            Ok(json!({
                "mode": "init-repark",
                "away_while_parked": away0[1],
                "ack1_before": ack1_before,
                "req_before": req0,
                "req_after": req1,
            }))
        }
        "store-test-reclaim" => {
            let start = Instant::now();
            while !ended.load(SeqCst) {
                if start.elapsed() >= Duration::from_secs(240) {
                    return Err("store-test-reclaim timed out waiting for VM end".into());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let regions = backing.store_regions();
            let last_chunk = (regions >= 2)
                .then(|| ((regions - 1) * natemu_abi::execution::cache::store::CHUNKS_PER_REGION) as usize);
            let last_chunk_epoch = last_chunk.map(|idx| backing.store_chunk_epoch(idx));
            Ok(json!({
                "mode": "store-test-reclaim",
                "code_fill": backing.store_code_fill(),
                "last_chunk_claimed": last_chunk_epoch.is_some_and(|e| e != 0),
                "last_chunk_epoch": last_chunk_epoch,
                "trampoline_ok": backing.store_trampoline_ok(),
            }))
        }
        #[cfg(feature = "io-test-hooks")]
        "drop-slot-reuse" => run_drop_slot_reuse(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "page-blocks-reuse" => run_page_blocks_reuse(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "readable-pages-retry" => run_readable_pages_retry(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "retfar-split" => run_retfar_split(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "active-peers" => run_active_peers(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "deferred-device" => run_deferred_device(spec, backing, ended, defer),
        #[cfg(feature = "io-test-hooks")]
        "held-exit-race" => run_held_exit_race(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "midblock-shadow" => run_midblock_shadow(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "ins-split" => run_ins_split(spec, backing, ended, hook, port_reads),
        #[cfg(feature = "io-test-hooks")]
        "mailbox-contended" => run_mailbox_contended(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "mapped-unassigned-reset" => run_mapped_unassigned_reset(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "step-split" => run_step_split(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "store-contended-retry" => run_store_contended_retry(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "store-fallback-step" => run_store_fallback_step(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "store-lost-epoch" => run_store_lost_epoch(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "store-epoch-rollover" => run_store_epoch_rollover(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "store-gen-rolled-dma" => run_store_gen_rolled_dma(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "gen-preset" => run_gen_preset(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "mmio-ones-page-race" => run_mmio_ones_page_race(spec, backing, ended, hook),
        #[cfg(feature = "io-test-hooks")]
        "linker-pages-race" => run_linker_pages_race(spec, backing, ended),
        #[cfg(feature = "io-test-hooks")]
        "store-dma" => run_store_dma(spec, backing, ended),
        #[cfg(not(feature = "io-test-hooks"))]
        other => Err(format!("--s3b-test {other} requires io-test-hooks build")),
        #[cfg(feature = "io-test-hooks")]
        other => Err(format!("unknown --s3b-test mode {other}")),
    }
}

#[cfg(feature = "io-test-hooks")]
fn run_active_peers(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, MISS_FAST_CHECK, REACHED, TIMEOUT};
    let [sig1, sig2, go2, phase, done] = spec.args[..] else {
        return Err("active-peers requires SIG1,SIG2,GO2,PHASE,DONE".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) == 1 && ram_u64(backing, sig2).unwrap_or(0) == 1
    })?;
    let mut witnesses = Vec::new();
    for round in 1..=2u64 {
        let tag = h.arm(2, MISS_FAST_CHECK)?;
        write_ram_u64(backing, go2, round)?;
        wait_until(backing, ended, timeout, || h.get(2, REACHED) == tag)?;
        if h.get(2, TIMEOUT) != 0 {
            return Err("active-peers MISS_FAST_CHECK timed out".into());
        }
        let (req0, _, _, _) = backing
            .store_barrier_snapshot();
        write_ram_u64(backing, phase, round)?;
        let mut witnessed = None;
        wait_until(backing, ended, timeout, || {
            let (req, rel, ack, away) = backing.store_barrier_snapshot();
            if req > req0 && away[1] == 0 && ack[1] == req && rel < req {
                witnessed = Some((req, rel, ack[1], away[1]));
                true
            } else {
                false
            }
        })?;
        let (e, _, _, _) = witnessed.unwrap();
        witnesses.push(e);
        h.release(2, tag);
        wait_until(backing, ended, timeout, || {
            let (_, rel, _, _) = backing.store_barrier_snapshot();
            rel >= e
        })?;
    }
    write_ram_u64(backing, done, 1)?;
    if witnesses[0] >= witnesses[1] {
        return Err(format!("expected 2 distinct leader epochs, got {witnesses:?}"));
    }
    Ok(json!({"mode": "active-peers", "witnesses": witnesses}))
}

#[cfg(feature = "io-test-hooks")]
fn run_host_flush_window(
    spec: &Spec,
    backing: &Backing,
    machine: &Machine,
    stops: &Stops,
    ended: &AtomicBool,
) -> Result<Value, String> {
    use natemu::execution::io_test::{HOST, HOST_FLUSH_AFTER_REQUEST, Hooks, REACHED, TIMEOUT};
    let [sig, go, pte_gpa, new_pte, code_b, new_code_word] = spec.args[..] else {
        return Err("host-flush-window requires SIG,GO,PTE_GPA,NEW_PTE,CODE_B,NEW_CODE".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig).unwrap_or(0) == 1
            && execution::idle(execution::park_state(backing.memory(), 1))
    })?;
    let bjoins_before = ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_joins));
    let (req0, _, _, away0) = backing
        .store_barrier_snapshot();
    if away0[1] == 0 {
        return Err("vCPU 1 not away while parked in HLT before host_flush_window".into());
    }
    let tag = h.arm(HOST, HOST_FLUSH_AFTER_REQUEST)?;
    let pte_bytes = new_pte.to_le_bytes();
    let code_bytes = new_code_word.to_le_bytes();
    let mut transfers = [
        execution::io::Transfer::Write { gpa: pte_gpa, bytes: &pte_bytes },
        execution::io::Transfer::Write { gpa: code_b, bytes: &code_bytes },
    ];
    let window_res = std::thread::scope(|scope| -> Result<(u64, u64), String> {
        let jh = scope.spawn(|| {
            backing.host_flush_window(machine, stops, Duration::from_secs(10), &mut transfers)
        });
        wait_until(backing, ended, timeout, || h.get(HOST, REACHED) == tag)?;
        if h.get(HOST, TIMEOUT) != 0 {
            return Err("host-flush-window HOST_FLUSH_AFTER_REQUEST timed out".into());
        }
        let (req_e, rel_mid, ack_mid, away_mid) = backing.store_barrier_snapshot();
        if req_e <= req0 || rel_mid >= req_e || away_mid[1] == 0 {
            return Err(format!(
                "unexpected barrier snapshot at HOST_FLUSH_AFTER_REQUEST: req {req0}->{req_e}, rel {rel_mid}, away1 {}",
                away_mid[1]
            ));
        }
        let ack1_mid = ack_mid[1];
        // The new page-table entry is in RAM: a global flush for vCPU 1, which it serves before the window closes.
        h.post_global_flush(1);
        // Wake vCPU 1 from HLT so it attempts to return while IoWindow is open between request & released!
        if !execution::post(backing.memory(), 1, 0x50, false) {
            return Err("failed to post wake vector 0x50 to vCPU 1".into());
        }
        stops
            .kick(machine, 1)
            .map_err(|e| format!("failed to kick vCPU 1: {e}"))?;
        wait_until(backing, ended, timeout, || {
            let st = backing.io_window_status();
            st.quiescent[1] == 0 && st.acknowledged[1] == st.request
        })?;
        // Verify vCPU 1 remains excluded until IoWindow closes!
        let st_mid = backing.io_window_status();
        let (_, rel_still, ack_still, away_still) = backing.store_barrier_snapshot();
        let bjoins_mid = ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_joins));
        wait_until(backing, ended, timeout, || h.global_flush_served(1))
            .map_err(|e| format!("vCPU 1 did not serve its global flush in the window: {e}"))?;
        if st_mid.released >= st_mid.request
            || away_still[1] == 0
            || ack_still[1] != ack1_mid
            || rel_still >= req_e
            || bjoins_mid != bjoins_before
        {
            return Err(format!(
                "peer was not kept excluded across request..released: io=({}, {}), away1={}, ack1 {}->{}, bjoins {}->{}",
                st_mid.released, st_mid.request, away_still[1], ack1_mid, ack_still[1], bjoins_before, bjoins_mid
            ));
        }
        h.release(HOST, tag);
        jh.join()
            .map_err(|_| "host_flush_window thread panicked".to_string())?
            .map_err(|e| format!("host_flush_window failed: {e}"))?;
        Ok((req_e, bjoins_before))
    })?;
    let (req_e, bjoins_before) = window_res;
    let (req1, rel1, _, _) = backing.store_barrier_snapshot();
    if req1 != req_e || rel1 < req_e {
        return Err(format!(
            "host_flush_window did not finish barrier: {req0}->{req1} (expected {req_e}), rel {rel1}"
        ));
    }
    write_ram_u64(backing, go, 1)?;
    Ok(json!({
        "mode": "host-flush-window",
        "req_before": req0,
        "req_after": req1,
        "bjoins_before": bjoins_before,
    }))
}

/// S4a (Codex P1-3): vCPU 1, parked in HLT (away) with a populated L1, misses a store reclamation (a host flush window
/// whose copy writes a page-table entry); vCPU 0 then places new blocks into the reclaimed record chunks, reusing vCPU
/// 1's record IDs. vCPU 1 is woken with a Hyper-V global flush pending: its `tlb(true)` runs before its barrier
/// catch-up, and a `link-check` resident's audit there must not follow the stale IDs.
#[cfg(feature = "io-test-hooks")]
fn run_away_link_check(
    spec: &Spec,
    backing: &Backing,
    machine: &Machine,
    stops: &Stops,
    ended: &AtomicBool,
) -> Result<Value, String> {
    let [sig, go0, placed, pte_gpa, new_pte] = spec.args[..] else {
        return Err("away-link-check requires SIG,GO0,PLACED,PTE_GPA,NEW_PTE".into());
    };
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig).unwrap_or(0) == 1
            && execution::idle(execution::park_state(backing.memory(), 1))
    })?;
    let epoch0 = backing.store_epoch();
    let (_, _, _, away0) = backing.store_barrier_snapshot();
    if away0[1] == 0 {
        return Err("vCPU 1 not away while parked in HLT".into());
    }
    // vCPU 1 may see the window while still in HLT (a doorbell wakes its wait loop): hold it right after its
    // acknowledgement, so that it is still away when vCPU 0 has placed its blocks and the flush is posted.
    use natemu::execution::io_test::{AFTER_ACK, Hooks, REACHED, TIMEOUT};
    let h = Hooks::new(backing);
    let tag = h.arm(1, AFTER_ACK)?;
    let pte_bytes = new_pte.to_le_bytes();
    let mut transfers = [execution::io::Transfer::Write { gpa: pte_gpa, bytes: &pte_bytes }];
    backing
        .host_flush_window(machine, stops, Duration::from_secs(10), &mut transfers)
        .map_err(|e| format!("host_flush_window failed: {e}"))?;
    let epoch1 = backing.store_epoch();
    if epoch1 == epoch0 {
        return Err(format!("no reclamation: epoch {epoch0} -> {epoch1}"));
    }
    // vCPU 0's next record chunk is vCPU 1's last one (still named by vCPU 1's L1): its new blocks reuse those IDs.
    let rec_end = ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, store_rec_end));
    let rec_start = rec_end.saturating_sub(cache::store::RECORD_CHUNK_BYTES);
    if rec_end == 0 {
        return Err(format!("away-link-check: vCPU 1 has no record chunk (end {rec_end:#x})"));
    }
    backing.set_store_record_fill(rec_start);
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, placed).unwrap_or(0) == 1)?;
    let held = h.get(1, REACHED) == tag;
    let (_, _, _, away1) = backing.store_barrier_snapshot();
    if away1[1] == 0 {
        return Err("vCPU 1 left HLT before vCPU 0 reused its records".into());
    }
    h.post_global_flush(1);
    if !execution::post(backing.memory(), 1, 0x50, false) {
        return Err("failed to post wake vector 0x50 to vCPU 1".into());
    }
    stops
        .kick(machine, 1)
        .map_err(|e| format!("failed to kick vCPU 1: {e}"))?;
    wait_until(backing, ended, timeout, || h.get(1, REACHED) == tag)
        .map_err(|e| format!("away-link-check: vCPU 1 never acknowledged the window: {e}"))?;
    h.release(1, tag);
    if h.get(1, TIMEOUT) == tag {
        return Err("away-link-check: vCPU 1's hold timed out".into());
    }
    Ok(json!({
        "mode": "away-link-check",
        "held_in_hlt": held,
        "reused_chunk": rec_start,
        "epoch_before": epoch0,
        "epoch_after": epoch1,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_deferred_device(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    defer: Option<&Arc<DeferControl>>,
) -> Result<Value, String> {
    use natemu::execution::io_test::{HEADER_ACCESSES, Hooks};
    let [sig, go, cmd, code_page] = spec.args[..] else {
        return Err("deferred-device requires SIG,GO,CMD,CODE_PAGE".into());
    };
    let defer = defer.ok_or("deferred-device requires --device-at")?;
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || ram_u64(backing, sig).unwrap_or(0) == 1)?;
    if !h.code_marked(1, code_page) {
        return Err("vCPU 1 did not mark CODE_PAGE before deferred MMIO".into());
    }
    let block_id = h.page_block_head(1, code_page);
    if block_id == 0 {
        return Err("vCPU 1 has no PAGE_L1_HEADS entry for CODE_PAGE before deferred MMIO".into());
    }
    let bjoins_before = ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_joins));
    defer.armed.store(true, SeqCst);
    write_ram_u64(backing, go, 1)?;
    wait_until(backing, ended, timeout, || defer.entered.load(SeqCst))?;
    // 1) Independent store::Header access check over the ENTIRE [PENDING_START, DONE_END] interval:
    // sampled before TestDevice::access returns Access::Deferred through TestDevice::poll deciding Access::Completed.
    let hdr0 = h.get(1, HEADER_ACCESSES);
    defer.start_polls.store(true, SeqCst);
    let polls_start = defer.polls.load(SeqCst);
    wait_until(backing, ended, timeout, || defer.polls.load(SeqCst) > polls_start)?;
    let p0 = defer.polls.load(SeqCst);
    wait_until(backing, ended, timeout, || defer.polls.load(SeqCst) >= p0 + 5)?;
    // 2) Trigger VM barrier on vCPU 0 and verify release while vCPU 1 is still in PENDING and ack[1] unchanged.
    let (req0, _, ack0, away0) = backing
        .store_barrier_snapshot();
    if away0[1] == 0 {
        return Err("vCPU 1 not away in PENDING".into());
    }
    write_ram_u64(backing, cmd, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, cmd).unwrap_or(0) == 2)?;
    let (req1, rel1, ack1, _) = backing.store_barrier_snapshot();
    if req1 <= req0 || rel1 < req1 || ack1[1] != ack0[1] {
        return Err(format!(
            "barrier check failed during PENDING: req {req0}->{req1}, rel {rel1}, ack1 {}->{}",
            ack0[1], ack1[1]
        ));
    }
    // 3) Invalidate CODE_PAGE and verify stale drain + block death BEFORE permitting DONE.
    write_ram_u64(backing, cmd, 3)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, cmd).unwrap_or(0) == 4)?;
    wait_until(backing, ended, timeout, || {
        let head = h.page_block_head(1, code_page);
        let (flags, st) = h.block_flags_and_state(1, block_id);
        !h.stale_marked(1, code_page)
            && (head == 0 || (flags & cache::DEAD) != 0 || (st & cache::BLOCK_DEAD) != 0)
    })?;
    let p_end = defer.polls.load(SeqCst);
    wait_until(backing, ended, timeout, || defer.polls.load(SeqCst) > p_end)?;
    // 4) Release DONE and sample hdr1 after the completing poll decides Access::Completed (before barrier_return_host).
    defer.release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || defer.completed.load(SeqCst))?;
    let hdr1 = h.get(1, HEADER_ACCESSES);
    defer.done_ack.store(true, SeqCst);
    if hdr1 != hdr0 {
        return Err(format!(
            "Header accessed {} times across [PENDING_START, DONE_END] (polls {})",
            hdr1 - hdr0,
            defer.polls.load(SeqCst)
        ));
    }
    if !defer.same_token.load(SeqCst) {
        return Err("deferred poll observed mismatched token".into());
    }
    if defer.expired.load(SeqCst) {
        return Err("deferred-device DeferControl wait_gate expired".into());
    }
    Ok(json!({
        "mode": "deferred-device",
        "polls": defer.polls.load(SeqCst),
        "header_accesses_delta": hdr1 - hdr0,
        "req_before": req0,
        "req_after": req1,
        "bjoins_before": bjoins_before,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_held_exit_race(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, REACHED, SPLIT_BEFORE_ASK, TIMEOUT};
    let [sig1, go0, go1, go2, done1, target_page] = spec.args[..] else {
        return Err("held-exit-race requires SIG1,GO0,GO1,GO2,DONE1,PAGE".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) == 1 && h.holding(1) == 1 && h.writers(1, target_page)
    })?;
    let tag = h.arm(0, SPLIT_BEFORE_ASK)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("held-exit-race SPLIT_BEFORE_ASK timed out".into());
    }
    if h.shadows(1) {
        return Err("vCPU 0 posted SHADOWS before SPLIT_BEFORE_ASK gate".into());
    }
    let resets1_before = h.resets(1);
    // Now vCPU 0 sampled HOLD[1] == 1 BEFORE posting SHADOWS. Hold vCPU 1 in host exit -> ReplyKind::Page.
    write_ram_u64(backing, go1, 1)?;
    wait_until(backing, ended, timeout, || hook.page_held.load(SeqCst))?;
    let (_, _, _, away1) = backing
        .store_barrier_snapshot();
    if away1[1] == 0 {
        return Err("vCPU 1 failed to publish away=1 on host leave".into());
    }
    // Trigger vCPU 2's barrier (waits on vCPU 0) and then release vCPU 0 from SPLIT_BEFORE_ASK.
    let (req0, _, _, _) = backing.store_barrier_snapshot();
    write_ram_u64(backing, go2, 1)?;
    wait_until(backing, ended, timeout, || {
        backing.store_barrier_snapshot().0 > req0
    })?;
    let (req_e, _, _, _) = backing.store_barrier_snapshot();
    h.release(0, tag);
    wait_until(backing, ended, timeout, || {
        let (_, rel, ack, _) = backing.store_barrier_snapshot();
        ack[0] == req_e && rel >= req_e
    })?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("held-exit-race SPLIT_BEFORE_ASK timed out before release".into());
    }
    if hook.expired.load(SeqCst)
        || hook.page_holds.load(SeqCst) != 1
        || !hook.page_held.load(SeqCst)
    {
        return Err(format!(
            "held-exit-race ReplyKind::Page hold expired or re-entered before ack[0] == req_e (expired={}, holds={}, held={})",
            hook.expired.load(SeqCst),
            hook.page_holds.load(SeqCst),
            hook.page_held.load(SeqCst),
        ));
    }
    hook.page_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.page_held.load(SeqCst) && h.resets(1) > resets1_before
    })?;
    let resets1_after = h.resets(1);
    write_ram_u64(backing, done1, 1)?;
    Ok(json!({
        "mode": "held-exit-race",
        "epoch": req_e,
        "resets1_before": resets1_before,
        "resets1_after": resets1_after,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_midblock_shadow(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{BEFORE_SPLIT, Hooks, REACHED, TIMEOUT};
    let [sig1, go0, go2, done] = spec.args[..] else {
        return Err("midblock-shadow requires SIG1,GO0,GO2,DONE".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(10);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) == 1 && h.holding(1) == 1
    })?;
    let tag = h.arm(0, BEFORE_SPLIT)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("midblock-shadow BEFORE_SPLIT timed out".into());
    }
    let (req0, _, _, _) = backing
        .store_barrier_snapshot();
    write_ram_u64(backing, go2, 1)?;
    let mut epoch = 0u64;
    wait_until(backing, ended, timeout, || {
        let (req, rel, ack, away) = backing.store_barrier_snapshot();
        if req > req0 && away[1] == 0 && ack[1] == req && rel < req {
            epoch = req;
            true
        } else {
            false
        }
    })?;
    if h.holding(1) != 1 {
        return Err("vCPU 1 unexpectedly lost holding before BEFORE_SPLIT release".into());
    }
    let resets_before = h.resets(1);
    h.release(0, tag);
    // Must observe RESETS[1] advancing inside over(e) and then barrier releasing!
    wait_until(backing, ended, Duration::from_secs(6), || {
        h.resets(1) > resets_before && backing.store_barrier_snapshot().1 >= epoch
    })?;
    write_ram_u64(backing, done, 1)?;
    Ok(json!({
        "mode": "midblock-shadow",
        "epoch": epoch,
        "resets_before": resets_before,
        "resets_after": h.resets(1),
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_ins_split(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
    port_reads: Option<&Arc<AtomicU64>>,
) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, IN_SPLIT_LOCK, REACHED, SPLIT_WAITED, TIMEOUT};
    let [go0, buf_gpa] = spec.args[..] else {
        return Err("ins-split requires GO0,BUF_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || hook.port_held.load(SeqCst))?;
    let tag_lock = h.arm(0, IN_SPLIT_LOCK)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag_lock)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("ins-split IN_SPLIT_LOCK timed out".into());
    }
    // Arm SPLIT_WAITED on vCPU 1 to witness resident arrival at destination split_wait while lock is held!
    let tag_wait = h.arm(1, SPLIT_WAITED)?;
    hook.port_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || !hook.port_held.load(SeqCst))?;
    wait_until(backing, ended, timeout, || h.get(1, REACHED) == tag_wait)?;
    if h.get(1, TIMEOUT) != 0 {
        return Err("ins-split SPLIT_WAITED timed out".into());
    }
    let during = ram_u64(backing, buf_gpa)?;
    if during != 0 {
        return Err(format!("INS wrote {during:#x} while split lock was held"));
    }
    h.release(1, tag_wait);
    h.release(0, tag_lock);
    let reads = port_reads.map_or(0, |r| r.load(SeqCst));
    if reads != 1 {
        return Err(format!("expected 1 port read, got {reads}"));
    }
    Ok(json!({"mode": "ins-split", "port_reads": reads}))
}

#[cfg(feature = "io-test-hooks")]
fn run_mailbox_contended(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{
        BEFORE_SERVE_DROPS, HEADER_ACCESSES, Hooks, MARK_AWAY_WAITS, REACHED, TIMEOUT,
    };
    let [sig0, go0, mailbox_gpa] = spec.args[..] else {
        return Err("mailbox-contended requires SIG0,GO0,MAILBOX_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1
            && execution::idle(execution::park_state(backing.memory(), 1))
            && h.code_marked(1, mailbox_gpa)
    })?;
    let hdr0 = h.get(1, HEADER_ACCESSES);
    let waits0 = h.get(1, MARK_AWAY_WAITS);
    let served0 = ctl_u64(
        backing,
        0,
        std::mem::offset_of!(cache::Control, writers)
            + natemu_abi::writers::count::SERVED * std::mem::size_of::<u64>(),
    );
    let tag = h.arm(0, BEFORE_SERVE_DROPS)?;
    write_ram_u64(backing, sig0, 2)?;
    wait_until(backing, ended, timeout, || {
        h.get(0, REACHED) == tag && h.get(1, MARK_AWAY_WAITS) > waits0
    })?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("mailbox-contended BEFORE_SERVE_DROPS timed out".into());
    }
    h.release(0, tag);
    wait_until(backing, ended, timeout, || !h.writers(0, mailbox_gpa))?;
    write_ram_u64(backing, sig0, 4)?;
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 3
    })?;
    let waits1 = h.get(1, MARK_AWAY_WAITS);
    let served1 = ctl_u64(
        backing,
        0,
        std::mem::offset_of!(cache::Control, writers)
            + natemu_abi::writers::count::SERVED * std::mem::size_of::<u64>(),
    );
    if waits1 <= waits0 {
        return Err(format!(
            "vCPU 1 did not execute contended mark({mailbox_gpa:#x}) away loop: waits {waits0}->{waits1}"
        ));
    }
    if served1 <= served0 {
        return Err(format!(
            "vCPU 1 did not execute contended mark({mailbox_gpa:#x}) inside [hdr0, hdr1]: served {served0}->{served1}"
        ));
    }
    if ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_epoch)) != 0 {
        return Err("expected vCPU 1 barrier_epoch == 0 during mailbox_wakes".into());
    }
    let hdr1 = h.get(1, HEADER_ACCESSES);
    if hdr1 != hdr0 {
        return Err(format!("Header accessed {} times during contended wait_mailbox", hdr1 - hdr0));
    }
    write_ram_u64(backing, go0, 1)?;
    Ok(json!({
        "mode": "mailbox-contended",
        "header_accesses_delta": hdr1 - hdr0,
        "writers_served_delta": served1 - served0,
        "mark_away_waits_delta": waits1 - waits0,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_drop_slot_reuse(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig0, go0, sig1, go1, target_page, done0] = spec.args[..] else {
        return Err("drop-slot-reuse requires SIG0,GO0,SIG1,GO1,TARGET_PAGE,DONE0".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    let want_slot_val = (target_page >> 12) + 1;

    for round in 1..=2u64 {
        wait_until(backing, ended, timeout, || {
            ram_u64(backing, sig0).unwrap_or(0) == round && h.writers(0, target_page)
        })?;
        write_ram_u64(backing, go0, round)?;
        wait_until(backing, ended, timeout, || {
            hook.page_held.load(SeqCst) && hook.page_holds.load(SeqCst) == round
        })?;
        if !h.writers(0, target_page) {
            return Err(format!("drop-slot-reuse round {round}: vCPU 0 lost WRITERS while HOST_AWAY"));
        }
        write_ram_u64(backing, go1, round)?;
        wait_until(backing, ended, timeout, || {
            ram_u64(backing, sig1).unwrap_or(0) == round && h.drop_slot(0, 0) == want_slot_val
        })?;
        hook.page_releases.store(round, SeqCst);
        wait_until(backing, ended, timeout, || {
            !hook.page_held.load(SeqCst) && h.drop_slot(0, 0) == 0 && !h.writers(0, target_page)
        })?;
        if round == 1 {
            write_ram_u64(backing, go0, 11)?;
        }
    }
    write_ram_u64(backing, done0, 1)?;
    Ok(json!({
        "mode": "drop-slot-reuse",
        "slot_val": want_slot_val,
        "rounds": 2,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_page_blocks_reuse(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig0, go0, frame_a, frame_b, target_ptr] = spec.args[..] else {
        return Err("page-blocks-reuse requires SIG0,GO0,FRAME_A,FRAME_B,TARGET_PTR".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);

    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 1)?;
    let id_a = h.page_block_head(0, frame_a);
    if id_a == 0 {
        return Err("page-blocks-reuse: Frame A has no PAGE_L1_HEADS head".into());
    }
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)?;
    let head_a_after_reset = h.page_block_head(0, frame_a);
    if head_a_after_reset != 0 {
        return Err(format!(
            "page-blocks-reuse: Frame A head {head_a_after_reset} != 0 after cache::reset()"
        ));
    }
    write_ram_u64(backing, target_ptr, frame_b)?;
    write_ram_u64(backing, go0, 2)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 3)?;
    let id_b = h.page_block_head(0, frame_b);
    if id_b != id_a {
        return Err(format!(
            "page-blocks-reuse: expected Frame B to reuse block_id {id_a}, got {id_b}"
        ));
    }
    if h.page_block_head(0, frame_a) != 0 {
        return Err("page-blocks-reuse: Frame A head became nonzero before Frame B invalidation".into());
    }
    write_ram_u64(backing, go0, 3)?;
    Ok(json!({
        "mode": "page-blocks-reuse",
        "id_a": id_a,
        "id_b": id_b,
        "head_a_after_reset": head_a_after_reset,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_readable_pages_retry(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig1, go0, done1] = spec.args[..] else {
        return Err("readable-pages-retry requires SIG1,GO0,DONE1".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);

    // 1) Release ReplyKind::Page #1 (warm up U0).
    wait_until(backing, ended, timeout, || {
        hook.page_held.load(SeqCst) && hook.page_holds.load(SeqCst) == 1
    }).map_err(|e| format!("readable-pages-retry step 1 hold: {e}"))?;
    hook.page_releases.store(1, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.page_held.load(SeqCst) && ram_u64(backing, sig1).unwrap_or(0) == 1
    }).map_err(|e| format!("readable-pages-retry step 1 sig1: {e}"))?;
    write_ram_u64(backing, done1, 1)?;

    // 2) Wait for ReplyKind::Page #2 (cross-page load U0+U1, classifying cold U1).
    wait_until(backing, ended, timeout, || {
        hook.page_held.load(SeqCst) && hook.page_holds.load(SeqCst) == 2
    }).map_err(|e| format!("readable-pages-retry step 2 hold: {e}"))?;
    // Trigger vCPU 0 split lock to post SHADOWS to Record[1] while vCPU 1 is away classifying U1.
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.shadows(1))
        .map_err(|e| format!("readable-pages-retry step 2 shadows(1): {e}"))?;
    // Release U1 classification: vCPU 1 runs serve_pending_shadows (drops U0 all-ones shadow) and MUST
    // install BOTH U0 and U1 without taking a 3rd ReplyKind::Page on U0!
    hook.page_releases.store(2, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.page_held.load(SeqCst) && ram_u64(backing, sig1).unwrap_or(0) == 2
    }).map_err(|e| format!("readable-pages-retry step 2 sig1: {e}"))?;
    if hook.page_holds.load(SeqCst) != 2 {
        return Err(format!(
            "readable-pages-retry: expected 2 page holds after U0+U1 load, got {}",
            hook.page_holds.load(SeqCst)
        ));
    }
    write_ram_u64(backing, done1, 2)?;

    // 3) Wait for ReplyKind::Page #3 (cold RAM + unassigned crossing) and force a SHADOWS shootdown while away.
    wait_until(backing, ended, timeout, || {
        hook.page_held.load(SeqCst) && hook.page_holds.load(SeqCst) == 3
    }).map_err(|e| format!("readable-pages-retry step 3 hold (holds={}): {e}", hook.page_holds.load(SeqCst)))?;
    write_ram_u64(backing, go0, 2)?;
    wait_until(backing, ended, timeout, || h.shadows(1))
        .map_err(|e| format!("readable-pages-retry step 3 shadows(1): {e}"))?;
    if hook.expired.load(SeqCst) || !hook.page_held.load(SeqCst) {
        return Err(format!(
            "readable-pages-retry step 3 Page #3 hold expired before shadows(1) (expired={}, held={})",
            hook.expired.load(SeqCst),
            hook.page_held.load(SeqCst),
        ));
    }
    let resets3_before = h.resets(1);
    hook.page_releases.store(3, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.page_held.load(SeqCst) && h.resets(1) > resets3_before
    })
    .map_err(|e| format!("readable-pages-retry step 3 release: {e}"))?;
    write_ram_u64(backing, done1, 3)?;
    Ok(json!({
        "mode": "readable-pages-retry",
        "page_holds": hook.page_holds.load(SeqCst),
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_retfar_split(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, IN_SPLIT_LOCK, REACHED, SPLIT_WAITED, TIMEOUT};
    let [go0, slot_gpa] = spec.args[..] else {
        return Err("retfar-split requires GO0,SLOT_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || hook.page_held.load(SeqCst))?;
    let tag_lock = h.arm(0, IN_SPLIT_LOCK)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag_lock)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("retfar-split IN_SPLIT_LOCK timed out".into());
    }
    // Write torn intermediate offset 0x0010 (0xffff:0x0010 = 0x100000) before releasing unassigned selector classification.
    if !unsafe { backing.ram() }.copy_in(slot_gpa, &0x0010u16.to_le_bytes()) {
        return Err("retfar-split torn write out of range".into());
    }
    let tag_wait = h.arm(1, SPLIT_WAITED)?;
    hook.page_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || !hook.page_held.load(SeqCst))?;
    wait_until(backing, ended, timeout, || h.get(1, REACHED) == tag_wait)?;
    if h.get(1, TIMEOUT) != 0 {
        return Err("retfar-split SPLIT_WAITED timed out".into());
    }
    // Complete final offset 0x0017 (0xffff:0x0017 = 0x100007) while split lock is held, then release SPLIT_WAITED and IN_SPLIT_LOCK.
    if !unsafe { backing.ram() }.copy_in(slot_gpa, &0x0017u16.to_le_bytes()) {
        return Err("retfar-split final write out of range".into());
    }
    h.release(1, tag_wait);
    h.release(0, tag_lock);
    Ok(json!({"mode": "retfar-split"}))
}

#[cfg(feature = "io-test-hooks")]
fn run_mapped_unassigned_reset(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [go0] = spec.args[..] else {
        return Err("mapped-unassigned-reset requires GO0".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        hook.page_held.load(SeqCst) && hook.page_holds.load(SeqCst) == 1
    })?;
    if h.holding(1) != 1 {
        return Err("mapped-unassigned-reset: expected HOLD[1] == 1 during unassigned classification".into());
    }
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.shadows(1))?;
    let resets_before = h.resets(1);
    hook.page_releases.store(1, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.page_held.load(SeqCst)
            && h.resets(1) > resets_before
            && execution::idle(execution::park_state(backing.memory(), 1))
    })?;
    if h.holding(1) != 1 {
        return Err("mapped-unassigned-reset: HOLD[1] not restored after Mem::check SHADOWS replay".into());
    }
    let page_holds = hook.page_holds.load(SeqCst);
    if page_holds != 1 {
        return Err(format!("mapped-unassigned-reset: expected 1 page hold, got {page_holds}"));
    }
    let resets_after_page = h.resets(1);
    // Trigger region 0 BAR MOVE on vCPU 0; shoot_peers MUST observe HOLD[1] == 1 and shoot down vCPU 1.
    write_ram_u64(backing, go0, 2)?;
    wait_until(backing, ended, timeout, || h.resets(1) > resets_after_page)?;
    let resets_after_remap = h.resets(1);
    Ok(json!({
        "mode": "mapped-unassigned-reset",
        "page_holds": page_holds,
        "resets_before": resets_before,
        "resets_after_page": resets_after_page,
        "resets_after_remap": resets_after_remap,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_step_split(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig0, go0, target] = spec.args[..] else {
        return Err("step-split requires SIG0,GO0,TARGET".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        hook.translation_held.load(SeqCst) && hook.translation_holds.load(SeqCst) == 1
    })?;
    let gen0 = h.split_gen(target);
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1 && h.split_gen(target) > gen0
    })?;
    let gen1 = h.split_gen(target);
    if hook.expired.load(SeqCst) || !hook.translation_held.load(SeqCst) {
        return Err(format!(
            "step-split translation hold expired before release (expired={}, held={})",
            hook.expired.load(SeqCst),
            hook.translation_held.load(SeqCst),
        ));
    }
    hook.translation_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || {
        !hook.translation_held.load(SeqCst) && hook.translation_holds.load(SeqCst) >= 2
    })?;
    if hook.expired.load(SeqCst) {
        return Err("step-split hook expired".into());
    }
    Ok(json!({
        "mode": "step-split",
        "split_seq_delta": gen1 - gen0,
        "split_gen_delta": gen1 - gen0,
        "translation_holds": hook.translation_holds.load(SeqCst),
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_store_contended_retry(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{AFTER_STORE_RETRY, Hooks, REACHED, TIMEOUT};
    let [sig0, go0, sig1, done1] = spec.args[..] else {
        return Err("store-contended-retry requires SIG0,GO0,SIG1,DONE1".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    // vCPU 0 parked in its HLT first (U7): until then its APIC may still be software disabled, and the IPI vCPU 1 sends at
    // `go0` is discarded (SDM Vol.3 11.4.7.2), or the hook armed below is reached by its prologue's own reclamations.
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) >= 1
            && backing.store_code_fill() >= 262_144
            && execution::idle(execution::park_state(backing.memory(), 0))
    })
    .map_err(|e| format!("start: {e}"))?;
    let tag = h.arm(0, AFTER_STORE_RETRY)?;
    // U7 diagnostics: vCPU 0's event record (its published APIC word, `halted`) as vCPU 1 is told to send.
    let at_go = format!("at go0 v0 events={:x?}", execution::events_snapshot(backing.memory(), 0));
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag).map_err(|e| format!("reach: {e}; {at_go}"))?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("store-contended-retry AFTER_STORE_RETRY timed out".into());
    }
    wait_until(backing, ended, timeout, || backing.store_code_fill() >= 262_144)
        .map_err(|e| format!("refill: {e}; {at_go}"))?;
    h.release(0, tag);
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)
        .map_err(|e| format!("sig0==2: {e}; {at_go}"))?;
    write_ram_u64(backing, done1, 1)?;
    Ok(json!({
        "mode": "store-contended-retry",
        "code_fill": backing.store_code_fill(),
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_store_fallback_step(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{AFTER_STORE_RETRY, BEFORE_STORE_FALLBACK, Hooks, REACHED, TIMEOUT};
    let [sig0, go0, sig1, done1, ipi_req, ipi_ack, target_gpa, new_imm] = spec.args[..] else {
        return Err("store-fallback-step requires SIG0,GO0,SIG1,DONE1,IPI_REQ,IPI_ACK,TARGET_GPA,NEW_IMM".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    // vCPU 0 parked in its HLT first (U7, as in `run_store_contended_retry`).
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) == 1
            && backing.store_l2_live() == 1
            && execution::idle(execution::park_state(backing.memory(), 0))
    })
    .map_err(|e| format!("store-fallback-step start: {e}"))?;
    // One reclamation per guest instruction (`handle_store_full`): the peer takes the freed L2 entry once, and the
    // requester's next `Full` goes to the step slot.
    const RECLAIMS: u64 = 1;
    let mut tag = h.arm(0, AFTER_STORE_RETRY)?;
    let at_go = format!("at go0 v0 events={:x?}", execution::events_snapshot(backing.memory(), 0));
    write_ram_u64(backing, go0, 1)?;
    for round in 1..=RECLAIMS {
        wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)
            .map_err(|e| format!("store-fallback-step round {round} reach: {e}; {at_go}"))?;
        if h.get(0, TIMEOUT) != 0 {
            return Err(format!("store-fallback-step round {round} timed out"));
        }
        wait_until(backing, ended, timeout, || backing.store_l2_live() == 1)
            .map_err(|e| format!("store-fallback-step round {round} l2_live: {e} (l2={:?})", backing.store_l2_live()))?;
        let next = if round < RECLAIMS {
            h.arm(0, AFTER_STORE_RETRY)?
        } else {
            h.arm(0, BEFORE_STORE_FALLBACK)?
        };
        h.release(0, tag);
        tag = next;
    }
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)
        .map_err(|e| format!("store-fallback-step BEFORE_STORE_FALLBACK reach: {e}; {at_go}"))?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("store-fallback-step BEFORE_STORE_FALLBACK timed out".into());
    }
    let req_before = backing
        .store_barrier_snapshot()
        .0;
    write_ram_u64(backing, ipi_req, 1)?;
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, ipi_ack).unwrap_or(0) == 1
            && backing
                .store_barrier_snapshot()
                .0
                > req_before
    })?;
    if !h.rewrite_quiet(target_gpa, &(new_imm as u32).to_le_bytes()) {
        return Err("store-fallback-step rewrite_quiet failed".into());
    }
    h.release(0, tag);
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)
        .map_err(|e| format!("store-fallback-step sig0==2: {e} (sig0={:?}); {at_go}", ram_u64(backing, sig0)))?;
    write_ram_u64(backing, done1, 1)?;
    Ok(json!({
        "mode": "store-fallback-step",
        "l2_live": backing.store_l2_live(),
    }))
}

/// S4a forward progress: vCPU 0 loops (`inc [CTR]`, a call) while vCPU 1 keeps the store's L2 full, so vCPU 0's
/// lookups keep revalidating pooled answers. Each time vCPU 0 is between a pooled answer's byte compare and its drain
/// (`POOLED_BEFORE_DRAIN`), it is held until a peer's reclamation is in progress, so the drain loses the epoch. Without
/// a bound vCPU 0 retries the same pooled answer forever; with one it steps the instruction after a second loss. Fails
/// when `STUCK` lost epochs in a row leave `CTR` unchanged.
#[cfg(feature = "io-test-hooks")]
fn run_store_lost_epoch(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, POOLED_BEFORE_DRAIN, REACHED, TIMEOUT};
    let [sig0, stop0, sig1, done1, ctr] = spec.args[..] else {
        return Err("store-lost-epoch requires SIG0,STOP0,SIG1,DONE1,CTR".into());
    };
    const ADVANCES: u64 = 3;
    const STUCK: u64 = 12;
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) >= 1 && ram_u64(backing, sig1).unwrap_or(0) >= 1
    })?;
    let (mut forced, mut advanced, mut stuck, mut most_stuck) = (0u64, 0u64, 0u64, 0u64);
    let mut last = ram_u64(backing, ctr)?;
    // The next hold is armed before each release, so vCPU 0's retry of the same lookup is held (and loses) again.
    let mut tag = h.arm(0, POOLED_BEFORE_DRAIN)?;
    loop {
        wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)
            .map_err(|e| format!("store-lost-epoch round {forced} reach: {e}"))?;
        // (Held: the counter is stable.)
        let now = ram_u64(backing, ctr)?;
        if now != last {
            (advanced, stuck, last) = (advanced + 1, 0, now);
        } else if forced != 0 {
            stuck += 1;
            most_stuck = most_stuck.max(stuck);
            if stuck >= STUCK {
                h.release(0, tag);
                return Err(format!(
                    "store-lost-epoch: {stuck} lost epochs in a row without progress (counter {now}, {forced} forced)"
                ));
            }
        }
        if advanced >= ADVANCES {
            h.release(0, tag);
            break;
        }
        // A peer's reclamation in progress (requested, not released): vCPU 0 cannot have acknowledged it while held.
        wait_until(backing, ended, timeout, || {
            {
                let (req, rel, ..) = backing.store_barrier_snapshot();
                req > rel
            }
        })
        .map_err(|e| format!("store-lost-epoch round {forced} barrier: {e}"))?;
        let next = h.arm(0, POOLED_BEFORE_DRAIN)?;
        h.release(0, tag);
        if h.get(0, TIMEOUT) == tag {
            return Err(format!("store-lost-epoch round {forced} hold timed out"));
        }
        forced += 1;
        tag = next;
    }
    write_ram_u64(backing, stop0, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)
        .map_err(|e| format!("store-lost-epoch sig0==2: {e}"))?;
    write_ram_u64(backing, done1, 1)?;
    Ok(json!({
        "mode": "store-lost-epoch",
        "forced": forced,
        "advanced": advanced,
        "most_stuck": most_stuck,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_store_epoch_rollover(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    let [sig0, go0] = spec.args[..] else {
        return Err("store-epoch-rollover requires SIG0,GO0".into());
    };
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1 && backing.store_epoch() == u64::MAX
    })?;
    backing.set_store_chunk_epoch(3, u64::MAX, 7);
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)?;
    let epoch_after = backing.store_epoch();
    let chunk0_after = backing.store_chunk_epoch(0);
    let chunk3_after = backing.store_chunk_epoch(3);
    if epoch_after == 0 || epoch_after >= 1_000_000 {
        return Err(format!("store-epoch-rollover epoch_after={epoch_after:#x}, want >= 1 and < 1_000_000"));
    }
    if chunk0_after == u64::MAX || chunk3_after != 0 {
        return Err(format!(
            "store-epoch-rollover left stale ChunkTable epoch: chunk0={chunk0_after:#x}, chunk3={chunk3_after:#x}"
        ));
    }
    Ok(json!({
        "mode": "store-epoch-rollover",
        "epoch_after": epoch_after,
        "chunk0_epoch_after": chunk0_after,
        "chunk3_epoch_after": chunk3_after,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_store_gen_rolled_dma(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    // (U2: an optional fifth argument, the generation to preset; `GEN_ROLLED - 1` without it.)
    let (sig0, go0, target_gpa, new_imm, value) = match spec.args[..] {
        [sig0, go0, target_gpa, new_imm] => (sig0, go0, target_gpa, new_imm, u64::from(cache::store::GEN_ROLLED - 1)),
        [sig0, go0, target_gpa, new_imm, value] if value <= u64::from(u32::MAX) => (sig0, go0, target_gpa, new_imm, value),
        _ => return Err("store-gen-rolled-dma requires SIG0,GO0,TARGET_GPA,NEW_IMM[,VALUE]".into()),
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1 && h.code_marked(0, target_gpa)
    })?;
    if !backing.set_store_page_gen((target_gpa >> 12) as usize, value as u32) {
        return Err("store-gen-rolled-dma set_store_page_gen failed".into());
    }
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 2 && h.code_marked(0, target_gpa)
    })?;
    if !h.rewrite_quiet(target_gpa, &(new_imm as u32).to_le_bytes()) {
        return Err("store-gen-rolled-dma rewrite_quiet failed".into());
    }
    write_ram_u64(backing, go0, 2)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 3)?;
    Ok(json!({
        "mode": "store-gen-rolled-dma",
        "epoch": backing.store_epoch(),
    }))
}

/// U2 (docs/restructure/u2-u3-impl.md, piece 5): `gen-preset,SIG,GO,TARGET,VALUE`. When the guest raises `[SIG] = 1`,
/// stores VALUE as the code generation of TARGET's page and answers `[GO] = 1`; the guest's own writes then do the
/// bumps (so a case presets `0xFFFC` and wraps the low 16 bits on its fourth kill). The page must hold no vCPU's code
/// mark then: a preset under live code would be a kill that posts nobody. Reports the generation when the guest raises
/// `[SIG] = 2`, or when the run ends.
#[cfg(feature = "io-test-hooks")]
fn run_gen_preset(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig, go, target_gpa, value] = spec.args[..] else {
        return Err("gen-preset requires SIG,GO,TARGET_GPA,VALUE".into());
    };
    if value > u64::from(u32::MAX) {
        return Err(format!("gen-preset: VALUE {value:#x} is not a 32-bit generation"));
    }
    let h = Hooks::new(backing);
    let page = (target_gpa >> 12) as usize;
    wait_until(backing, ended, Duration::from_secs(15), || ram_u64(backing, sig).unwrap_or(0) == 1)?;
    let marked = || (0..backing.vcpus()).find(|&v| h.code_marked(v, target_gpa));
    if let Some(v) = marked() {
        return Err(format!("gen-preset: vCPU {v} holds a code mark of {target_gpa:#x}: raise SIG before the page is first executed"));
    }
    // (Review M7.) Only forward and inside the current 16-bit window: going back would make a dead record's generation
    // current again, and crossing a window (or landing on its first value) needs the wrap latch and its flush, which
    // only a real bump takes.
    let current = backing.store_page_gen(page).ok_or("gen-preset: no such page")?;
    let value = value as u32;
    if value <= current || value >> 16 != current >> 16 || value & 0xffff == 0 {
        return Err(format!("gen-preset: VALUE {value:#x} must be above the page's generation {current:#x} and in its 16-bit window"));
    }
    if !backing.advance_store_page_gen(page, current, value) {
        return Err("gen-preset: the page's generation moved under the preset".into());
    }
    if let Some(v) = marked() {
        return Err(format!("gen-preset: vCPU {v} marked {target_gpa:#x} during the preset"));
    }
    write_ram_u64(backing, go, 1)?;
    // (The guest may never raise 2: the generation is then read when the run ends.)
    let _ = wait_until(backing, ended, Duration::from_secs(120), || ram_u64(backing, sig).unwrap_or(0) == 2);
    Ok(json!({
        "mode": "gen-preset",
        "value": value,
        "gen16_wraps": backing.store_gen16_wraps(),
        "gen_after": backing.store_page_gen(page),
        "epoch": backing.store_epoch(),
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_mmio_ones_page_race(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [target_gpa, new_imm] = spec.args[..] else {
        return Err("mmio-ones-page-race requires TARGET_GPA,NEW_IMM".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        hook.page_held.load(SeqCst) && h.code_marked(1, target_gpa)
    })?;
    if !h.rewrite_quiet(target_gpa, &(new_imm as u32).to_le_bytes()) {
        return Err("mmio-ones-page-race rewrite_quiet failed".into());
    }
    hook.page_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || !hook.page_held.load(SeqCst))?;
    Ok(json!({"mode": "mmio-ones-page-race"}))
}

#[cfg(feature = "io-test-hooks")]
fn run_linker_pages_race(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{BEFORE_LINKER_SOURCE, Hooks, REACHED, TIMEOUT};
    let [sig0, go0, target_gpa] = spec.args[..] else {
        return Err("linker-pages-race requires SIG0,GO0,TARGET_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1 && h.code_marked(0, target_gpa)
    })?;
    let tag = h.arm(0, BEFORE_LINKER_SOURCE)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("linker-pages-race BEFORE_LINKER_SOURCE timed out".into());
    }
    if !h.rewrite_quiet(target_gpa, &[0x90]) {
        h.release(0, tag);
        return Err("linker-pages-race rewrite_quiet failed".into());
    }
    write_ram_u64(backing, go0, 1)?;
    h.release(0, tag);
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 2)?;
    Ok(json!({"mode": "linker-pages-race"}))
}

#[cfg(feature = "io-test-hooks")]
/// Host DMA into code pages (`Hooks::rewrite_quiet`) while vCPU 0 waits at each round's signal: the K1 harness's
/// host-DMA path (U4's `u4-xsmc-storm-dma`).
fn run_store_dma(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::Hooks;
    let [sig0, go0, gpa1, imm1, gpa2, imm2] = spec.args[..] else {
        return Err("store-dma requires SIG0,GO0,GPA1,IMM1,GPA2,IMM2".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    for (round, (gpa, imm)) in [(gpa1, imm1), (gpa2, imm2)].into_iter().enumerate() {
        let want_sig = (round + 1) as u64;
        wait_until(backing, ended, timeout, || {
            ram_u64(backing, sig0).unwrap_or(0) == want_sig && h.code_marked(0, gpa)
        })?;
        if !h.rewrite_quiet(gpa, &(imm as u32).to_le_bytes()) {
            return Err(format!("store-dma round {round} rewrite_quiet failed"));
        }
        write_ram_u64(backing, go0, want_sig)?;
    }
    wait_until(backing, ended, timeout, || ram_u64(backing, sig0).unwrap_or(0) == 3)?;
    Ok(json!({"mode": "store-dma"}))
}
