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
    pub(super) hold_port_vcpu: Option<usize>,
    pub(super) port_held: AtomicBool,
    pub(super) port_release: AtomicBool,
    pub(super) aborted: AtomicBool,
}

impl S3bHook {
    pub(super) fn reply(&self, kind: &execution::ReplyKind, vcpu: usize) {
        let (target, held, release) = match kind {
            execution::ReplyKind::Page => (self.hold_page_vcpu, &self.page_held, &self.page_release),
            execution::ReplyKind::Port => (self.hold_port_vcpu, &self.port_held, &self.port_release),
            _ => return,
        };
        if target != Some(vcpu) {
            return;
        }
        held.store(true, SeqCst);
        let start = Instant::now();
        while !release.load(SeqCst)
            && !self.aborted.load(SeqCst)
            && start.elapsed() < Duration::from_secs(15)
        {
            std::thread::sleep(Duration::from_micros(50));
        }
        held.store(false, SeqCst);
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
        matches!(self.mode.as_str(), "page-catchup" | "held-exit-race").then_some(1)
    }

    pub(super) fn hold_port_vcpu(&self) -> Option<usize> {
        (self.mode == "ins-split").then_some(1)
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
            let st0: State = backing.vcpu(0).read_record(exec::STATE_OFFSET);
            let st1: State = backing.vcpu(1).read_record(exec::STATE_OFFSET);
            return Err(format!(
                "VM ended while waiting for S3b condition (v0 stop={} rip={:#x}; v1 stop={} rip={:#x})",
                st0.stop, st0.cpu.rip, st1.stop, st1.cpu.rip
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
                .store_barrier_snapshot()
                .ok_or("page-catchup requires positive store")?;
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
            let (req1, rel1, _, _) = backing.store_barrier_snapshot().unwrap();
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
            // Args: [SIG, GO, PTE_GPA, PAGE_C_VAL_OR_PTE, CODE_B, NEW_CODE_U64]
            let [sig, go, pte_gpa, new_pte, code_b, new_code_word] = spec.args[..] else {
                return Err("host-flush-window requires SIG,GO,PTE_GPA,NEW_PTE,CODE_B,NEW_CODE".into());
            };
            wait_until(backing, ended, timeout, || ram_u64(backing, sig).unwrap_or(0) == 1)?;
            let req0 = backing.store_barrier_snapshot().map(|s| s.0).unwrap_or(0);
            let pte_bytes = new_pte.to_le_bytes();
            let code_bytes = new_code_word.to_le_bytes();
            let mut transfers = [
                execution::io::Transfer::Write { gpa: pte_gpa, bytes: &pte_bytes },
                execution::io::Transfer::Write { gpa: code_b, bytes: &code_bytes },
            ];
            backing.host_flush_window(machine, stops, Duration::from_secs(5), &mut transfers)?;
            let io_status = backing.io_window_status();
            if io_status.tables_written == 0 {
                return Err("host_flush_window did not mark IoWindow::tables_written".into());
            }
            if let Some((req1, rel1, _, _)) = backing.store_barrier_snapshot()
                && (req1 <= req0 || rel1 < req1)
            {
                return Err(format!("host_flush_window did not advance barrier: {req0}->{req1}, rel {rel1}"));
            }
            write_ram_u64(backing, go, 1)?;
            Ok(json!({
                "mode": "host-flush-window",
                "tables_written": io_status.tables_written,
                "req_before": req0,
            }))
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
                .store_barrier_snapshot()
                .ok_or("init-repark requires positive store")?;
            if away0[1] == 0 {
                return Err("INIT-reparked AP vCPU 1 has Header::away[1] == 0 while parked in startup::wait".into());
            }
            let ack1_before = ack0[1];
            write_ram_u64(backing, go, 1)?;
            wait_until(backing, ended, timeout, || ram_u64(backing, go).unwrap_or(0) == 2)?;
            let (req1, rel1, ack1, away1) = backing.store_barrier_snapshot().unwrap();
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
        "drop-slot-reuse" | "page-blocks-reuse" => {
            // Pure guest/driver coordination without extra hooks.
            Ok(json!({"mode": spec.mode}))
        }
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
            .store_barrier_snapshot()
            .ok_or("active-peers requires positive store")?;
        write_ram_u64(backing, phase, round)?;
        let mut witnessed = None;
        wait_until(backing, ended, timeout, || {
            let (req, rel, ack, away) = backing.store_barrier_snapshot().unwrap();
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
            let (_, rel, _, _) = backing.store_barrier_snapshot().unwrap();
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
        return Err("vCPU 1 has no PAGE_BLOCKS entry for CODE_PAGE before deferred MMIO".into());
    }
    defer.armed.store(true, SeqCst);
    write_ram_u64(backing, go, 1)?;
    wait_until(backing, ended, timeout, || defer.entered.load(SeqCst))?;
    // 1) Independent store::Header access check during PENDING (not gated by Control::away).
    let polls_start = defer.polls.load(SeqCst);
    wait_until(backing, ended, timeout, || defer.polls.load(SeqCst) > polls_start)?;
    let hdr0 = h.get(1, HEADER_ACCESSES);
    let p0 = defer.polls.load(SeqCst);
    wait_until(backing, ended, timeout, || defer.polls.load(SeqCst) >= p0 + 5)?;
    let hdr1 = h.get(1, HEADER_ACCESSES);
    if hdr1 != hdr0 {
        return Err(format!("Header accessed {} times during PENDING", hdr1 - hdr0));
    }
    // 2) Trigger VM barrier on vCPU 0 and verify release while vCPU 1 is still in PENDING and ack[1] unchanged.
    let (req0, _, ack0, away0) = backing
        .store_barrier_snapshot()
        .ok_or("deferred-device requires positive store")?;
    if away0[1] == 0 {
        return Err("vCPU 1 not away in PENDING".into());
    }
    write_ram_u64(backing, cmd, 1)?;
    wait_until(backing, ended, timeout, || ram_u64(backing, cmd).unwrap_or(0) == 2)?;
    let (req1, rel1, ack1, _) = backing.store_barrier_snapshot().unwrap();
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
    // 4) Release DONE and verify single accepted access & same token.
    defer.release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || defer.completed.load(SeqCst))?;
    if !defer.same_token.load(SeqCst) {
        return Err("deferred poll observed mismatched token".into());
    }
    Ok(json!({
        "mode": "deferred-device",
        "polls": defer.polls.load(SeqCst),
        "header_accesses_delta": hdr1 - hdr0,
        "req_before": req0,
        "req_after": req1,
    }))
}

#[cfg(feature = "io-test-hooks")]
fn run_held_exit_race(
    spec: &Spec,
    backing: &Backing,
    ended: &AtomicBool,
    hook: &S3bHook,
) -> Result<Value, String> {
    use natemu::execution::io_test::{Hooks, REACHED, SPLIT_AFTER_ASK, TIMEOUT};
    let [sig1, go0, go1, go2, target_page] = spec.args[..] else {
        return Err("held-exit-race requires SIG1,GO0,GO1,GO2,PAGE".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig1).unwrap_or(0) == 1 && h.holding(1) == 1 && h.writers(1, target_page)
    })?;
    let tag = h.arm(0, SPLIT_AFTER_ASK)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("held-exit-race SPLIT_AFTER_ASK timed out".into());
    }
    // Now vCPU 0 sampled HOLD[1] == 1 and posted SHADOWS. Move vCPU 1 into barrier_leave_host -> held at ReplyKind::Page.
    write_ram_u64(backing, go1, 1)?;
    wait_until(backing, ended, timeout, || hook.page_held.load(SeqCst))?;
    let (_, _, _, away1) = backing
        .store_barrier_snapshot()
        .ok_or("held-exit-race requires positive store")?;
    if away1[1] == 0 || h.holding(1) != 0 || h.writers(1, target_page) {
        return Err("vCPU 1 failed to retire HOLD/WRITERS or publish away=1 on leave".into());
    }
    // Trigger vCPU 2's barrier (waits on vCPU 0) and then release vCPU 0 from SPLIT_AFTER_ASK.
    let (req0, _, _, _) = backing.store_barrier_snapshot().unwrap();
    write_ram_u64(backing, go2, 1)?;
    wait_until(backing, ended, timeout, || {
        backing.store_barrier_snapshot().unwrap().0 > req0
    })?;
    let (req_e, _, _, _) = backing.store_barrier_snapshot().unwrap();
    h.release(0, tag);
    wait_until(backing, ended, timeout, || {
        backing.store_barrier_snapshot().unwrap().1 >= req_e
    })?;
    hook.page_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || !hook.page_held.load(SeqCst))?;
    Ok(json!({"mode": "held-exit-race", "epoch": req_e}))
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
        .store_barrier_snapshot()
        .ok_or("midblock-shadow requires positive store")?;
    write_ram_u64(backing, go2, 1)?;
    let mut epoch = 0u64;
    wait_until(backing, ended, timeout, || {
        let (req, rel, ack, away) = backing.store_barrier_snapshot().unwrap();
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
        h.resets(1) > resets_before && backing.store_barrier_snapshot().unwrap().1 >= epoch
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
    use natemu::execution::io_test::{Hooks, IN_SPLIT_LOCK, REACHED, TIMEOUT};
    let [go0, buf_gpa] = spec.args[..] else {
        return Err("ins-split requires GO0,BUF_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || hook.port_held.load(SeqCst))?;
    let tag = h.arm(0, IN_SPLIT_LOCK)?;
    write_ram_u64(backing, go0, 1)?;
    wait_until(backing, ended, timeout, || h.get(0, REACHED) == tag)?;
    if h.get(0, TIMEOUT) != 0 {
        return Err("ins-split IN_SPLIT_LOCK timed out".into());
    }
    // Release INS ReplyKind::Port while vCPU 0 holds the split lock over BUF_GPA!
    hook.port_release.store(true, SeqCst);
    wait_until(backing, ended, timeout, || !hook.port_held.load(SeqCst))?;
    std::thread::sleep(Duration::from_millis(50));
    let during = ram_u64(backing, buf_gpa)?;
    if during != 0 {
        return Err(format!("INS wrote {during:#x} while split lock was held"));
    }
    h.release(0, tag);
    let reads = port_reads.map_or(0, |r| r.load(SeqCst));
    if reads != 1 {
        return Err(format!("expected 1 port read, got {reads}"));
    }
    Ok(json!({"mode": "ins-split", "port_reads": reads}))
}

#[cfg(feature = "io-test-hooks")]
fn run_mailbox_contended(spec: &Spec, backing: &Backing, ended: &AtomicBool) -> Result<Value, String> {
    use natemu::execution::io_test::{HEADER_ACCESSES, Hooks};
    let [sig0, go0, _mailbox_gpa] = spec.args[..] else {
        return Err("mailbox-contended requires SIG0,GO0,MAILBOX_GPA".into());
    };
    let h = Hooks::new(backing);
    let timeout = Duration::from_secs(15);
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 1
    })?;
    let hdr0 = h.get(1, HEADER_ACCESSES);
    write_ram_u64(backing, sig0, 2)?;
    wait_until(backing, ended, timeout, || {
        ram_u64(backing, sig0).unwrap_or(0) == 3
    })?;
    if ctl_u64(backing, 1, std::mem::offset_of!(cache::Control, barrier_epoch)) != 0 {
        return Err("expected vCPU 1 barrier_epoch == 0 during mailbox_wakes".into());
    }
    let hdr1 = h.get(1, HEADER_ACCESSES);
    if hdr1 != hdr0 {
        return Err(format!("Header accessed {} times during contended wait_mailbox", hdr1 - hdr0));
    }
    write_ram_u64(backing, go0, 1)?;
    Ok(json!({"mode": "mailbox-contended", "header_accesses_delta": hdr1 - hdr0}))
}
