#![no_std]
#![no_main]

use core::{
    arch::{asm, global_asm},
    mem::{offset_of, size_of},
    ptr,
};
use natemu_abi::guest_memory::{GuestRam, GuestTables};
use natemu_abi::*;
use record::*;
mod bell;
mod cache_s1;
mod cache;
mod execution;
#[cfg(feature = "io-test-hooks")]
mod io_test;
mod perf;
mod record;
mod study;
mod tables;

global_asm!(include_str!("gates.S"),
    frame_size=const size_of::<NativeFrame>(),
    sp_offset=const offset_of!(NativeFrame,sp),
    q_offset=const offset_of!(NativeFrame,q),
    nzcv_offset=const offset_of!(NativeFrame,nzcv),
    fpcr_offset=const offset_of!(NativeFrame,fpcr),
    fpsr_offset=const offset_of!(NativeFrame,fpsr),
    reserved_offset=const offset_of!(NativeFrame,reserved),
    shared_address=const PRIVATE+SHARED_OFFSET as u64,
    stack_top=const STACK_TOP,
    exception_stack_top=const EXCEPTION_STACK_TOP,
    identity_table=const PRIVATE+0x11000,
    upper_root_pages=const (shadow::UPPER_ROOT-shadow::LOWER_ROOT)/4096,
    svc_miss=const natemu_abi::execution::svc::MISS,
    svc_link=const natemu_abi::execution::svc::LINK as u64,
    block_spsr=const 0x340u64,
    profile=const cfg!(feature = "profile") as u64,
    resume_time=const natemu_abi::execution::cache::LOOKUP_VA
        + (natemu_abi::execution::cache::PCID_STUDY + natemu_abi::sample::HEAD_RESUME_TIME) as u64,
    synced_ptr=const natemu_abi::execution::cache::LOOKUP_VA
        + (natemu_abi::execution::cache::CONTROL
            + offset_of!(natemu_abi::execution::cache::Control, synced_ptr)) as u64,
    fast_sys_addr=const natemu_abi::execution::cache::LOOKUP_VA
        + (natemu_abi::execution::cache::CONTROL
            + offset_of!(natemu_abi::execution::cache::Control, fast_sys)) as u64,
    barrier_epoch_addr=const natemu_abi::execution::cache::LOOKUP_VA
        + (natemu_abi::execution::cache::CONTROL
            + offset_of!(natemu_abi::execution::cache::Control, barrier_epoch)) as u64,
    control_l1_table_addr=const natemu_abi::execution::cache::LOOKUP_VA
        + (natemu_abi::execution::cache::CONTROL
            + offset_of!(natemu_abi::execution::cache::Control, l1_table)) as u64,
    state_va=const natemu_abi::execution::STATE_VA,
    frame_va=const natemu_abi::execution::FRAME_VA,
    msrs_va=const natemu_abi::execution::MSRS_VA,
    lapic_va=const natemu_abi::execution::LAPIC_VA,
    fs_armed=const offset_of!(natemu_abi::execution::cache::FastSyscall, armed),
    fs_lstar_entry=const offset_of!(natemu_abi::execution::cache::FastSyscall, lstar_entry),
    fs_lstar=const offset_of!(natemu_abi::execution::cache::FastSyscall, lstar),
    fs_fmask=const offset_of!(natemu_abi::execution::cache::FastSyscall, fmask),
    fs_cs_cpl0_lo=const offset_of!(natemu_abi::execution::cache::FastSyscall, cs_cpl0_lo),
    fs_ss_cpl0_lo=const offset_of!(natemu_abi::execution::cache::FastSyscall, ss_cpl0_lo),
    fs_cs_cpl3_lo=const offset_of!(natemu_abi::execution::cache::FastSyscall, cs_cpl3_lo),
    fs_ss_cpl3_lo=const offset_of!(natemu_abi::execution::cache::FastSyscall, ss_cpl3_lo),
    fs_verw_gdt_base=const offset_of!(natemu_abi::execution::cache::FastSyscall, verw_gdt_base),
    fs_ttbr0_cpl0=const offset_of!(natemu_abi::execution::cache::FastSyscall, ttbr0_cpl0),
    fs_ttbr0_cpl3=const offset_of!(natemu_abi::execution::cache::FastSyscall, ttbr0_cpl3),
    fs_tcr_epd1_off=const offset_of!(natemu_abi::execution::cache::FastSyscall, tcr_epd1_off),
    fs_l1_table_cpl0=const offset_of!(natemu_abi::execution::cache::FastSyscall, l1_table_cpl0),
    fs_l1_table_cpl3=const offset_of!(natemu_abi::execution::cache::FastSyscall, l1_table_cpl3),
    fs_dl1_cpl3=const offset_of!(natemu_abi::execution::cache::FastSyscall, dl1_cpl3),
    fs_dispatch_miss_va=const offset_of!(natemu_abi::execution::cache::FastSyscall, dispatch_miss_va),
    fs_cr0_am=const offset_of!(natemu_abi::execution::cache::FastSyscall, cr0_am),
    fs_stop_at=const offset_of!(natemu_abi::execution::cache::FastSyscall, stop_at),
    fs_deadline=const offset_of!(natemu_abi::execution::cache::FastSyscall, deadline),
    fs_pending_ptr=const offset_of!(natemu_abi::execution::cache::FastSyscall, pending_ptr),
    fs_barrier_req_ptr=const offset_of!(natemu_abi::execution::cache::FastSyscall, barrier_req_ptr),
    fs_events_ptr=const offset_of!(natemu_abi::execution::cache::FastSyscall, events_ptr),
    fs_io_req_ptr=const offset_of!(natemu_abi::execution::cache::FastSyscall, io_req_ptr),
    fs_io_ack_ptr=const offset_of!(natemu_abi::execution::cache::FastSyscall, io_ack_ptr),
    fs_syscall_hits=const offset_of!(natemu_abi::execution::cache::FastSyscall, syscall_hits),
    fs_sysret_hits=const offset_of!(natemu_abi::execution::cache::FastSyscall, sysret_hits),
    fs_syscall_sites=const offset_of!(natemu_abi::execution::cache::FastSyscall, syscall_sites),
    fs_sysret_sites=const offset_of!(natemu_abi::execution::cache::FastSyscall, sysret_sites),
    lapic_backlog=const offset_of!(natemu_abi::lapic::Lapic, backlog),
    events_vectors=const offset_of!(natemu_abi::execution::cache::Events, vectors),
    events_pending=const offset_of!(natemu_abi::execution::cache::Events, pending),
    events_lint0=const offset_of!(natemu_abi::execution::cache::Events, lint0),
    cpu_rflags=const offset_of!(natemu_abi::execution::State, cpu) + offset_of!(natemu_abi::execution::Cpu, rflags),
    cpu_cpl=const offset_of!(natemu_abi::execution::State, cpu) + offset_of!(natemu_abi::execution::Cpu, cpl),
    cpu_cr2=const offset_of!(natemu_abi::execution::State, cpu) + offset_of!(natemu_abi::execution::Cpu, cr2),
    cpu_cr8=const offset_of!(natemu_abi::execution::State, cpu) + offset_of!(natemu_abi::execution::Cpu, cr8),
    cpu_seg_cs=const offset_of!(natemu_abi::execution::State, cpu)
        + offset_of!(natemu_abi::execution::Cpu, seg)
        + natemu_abi::execution::SREG_CS * size_of::<natemu_abi::execution::Segment>(),
    cpu_seg_ss=const offset_of!(natemu_abi::execution::State, cpu)
        + offset_of!(natemu_abi::execution::Cpu, seg)
        + natemu_abi::execution::SREG_SS * size_of::<natemu_abi::execution::Segment>(),
    cpu_fs_base=const offset_of!(natemu_abi::execution::State, cpu)
        + offset_of!(natemu_abi::execution::Cpu, seg)
        + natemu_abi::execution::SREG_FS * size_of::<natemu_abi::execution::Segment>()
        + offset_of!(natemu_abi::execution::Segment, base),
    cpu_gs_base=const offset_of!(natemu_abi::execution::State, cpu)
        + offset_of!(natemu_abi::execution::Cpu, seg)
        + natemu_abi::execution::SREG_GS * size_of::<natemu_abi::execution::Segment>()
        + offset_of!(natemu_abi::execution::Segment, base),
    state_systems=const offset_of!(natemu_abi::execution::State, systems),
    state_blocks=const offset_of!(natemu_abi::execution::State, blocks),
    msr_kernel_gs_base_off=const (natemu_abi::cpu::msr(natemu_abi::cpu::MSR_KERNEL_GS_BASE).unwrap() * 8),
    frame_flags=const natemu_abi::execution::frame::FLAGS,
    frame_df=const natemu_abi::execution::frame::DF,
    frame_fs_base=const natemu_abi::execution::frame::FS_BASE,
    frame_gs_base=const natemu_abi::execution::frame::GS_BASE,
    frame_kernel_gs_base=const natemu_abi::execution::frame::KERNEL_GS_BASE,
    frame_cr2=const natemu_abi::execution::frame::CR2,
    frame_cr8=const natemu_abi::execution::frame::CR8,
    frame_verw_gdt_base=const natemu_abi::execution::frame::VERW_GDT_BASE,
    frame_verw_gdt_limit=const natemu_abi::execution::frame::VERW_GDT_LIMIT,
    frame_irr_any=const natemu_abi::execution::frame::IRR_ANY,
    frame_watch_armed=const natemu_abi::execution::frame::WATCH_ARMED,
    frame_x87_int_kept_rip=const natemu_abi::execution::frame::X87_INT_KEPT_RIP,
);

fn shared() -> *mut Shared {
    (PRIVATE + SHARED_OFFSET as u64) as *mut Shared
}

fn stop(status: u64, detail: u64) -> ! {
    unsafe {
        ptr::write_volatile(&raw mut (*shared()).detail, detail);
        ptr::write_volatile(&raw mut (*shared()).status, status);
        perf::enter(perf::HOST);
        asm!("dsb sy", "hvc #0x49", "b .", options(noreturn));
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn runtime_main() -> ! {
    // The host is stopped while this owner executes; exchanged RAM stays raw.
    unsafe {
        let s = shared();
        let mut current_el: u64;
        let mut sctlr: u64;
        let mut actlr: u64;
        let mut tcr: u64;
        asm!("mrs {0}, CurrentEL", "mrs {1}, SCTLR_EL1", "mrs {2}, ACTLR_EL1", "mrs {3}, TCR_EL1",
             out(reg) current_el,out(reg) sctlr,out(reg) actlr,out(reg) tcr);
        ptr::write_volatile(&raw mut (*s).current_el, current_el);
        ptr::write_volatile(&raw mut (*s).sctlr, sctlr);
        ptr::write_volatile(&raw mut (*s).actlr, actlr);
        ptr::write_volatile(&raw mut (*s).tcr, tcr);
        // Trapped FP exceptions: the host cannot read FPCR's hardware value before a vCPU runs (HVF caches what it set), so the
        // enables are written and read back here, then FPCR is restored: nothing stays enabled.
        let (mut saved, mut back): (u64, u64);
        asm!("mrs {0}, FPCR", "msr FPCR, {2}", "isb", "mrs {1}, FPCR", "msr FPCR, {0}", "isb",
             out(reg) saved, out(reg) back, in(reg) natemu_abi::FPTRAPS_MASK);
        let _ = saved;
        ptr::write_volatile(&raw mut (*s).fpcr_traps, back);
        // M, C, I, and EOS (bit 11): an `eret` is a context synchronization event, which `tables::select` relies on to
        // make its last TCR_EL1 write visible to generated code (docs/restructure/isb-eret.md).
        if current_el != 4 || sctlr & 0x1805 != 0x1805 || actlr & 2 != 2 {
            stop(PANIC, 10);
        }
        if back & natemu_abi::FPTRAPS_MASK != natemu_abi::FPTRAPS_MASK {
            stop(PANIC, natemu_abi::FPTRAPS_DETAIL);
        }
        if natemu_abi::execution::mode_accepted(ptr::read_volatile(&raw const (*s).mode)) {
            execution::start();
        }
        stop(REJECTED, 11);
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn finish(frame: *const NativeFrame, fault: u64, esr: u64, far: u64, elr: u64) -> ! {
    unsafe {
        let s = shared();
        // EL0 sampler (`profile` builds; nothing otherwise): when this trip out of generated code began, as early as Rust
        // can. Only in execution mode, whose private tables map the study part.
        if cfg!(feature = "profile")
            && natemu_abi::execution::mode_accepted(ptr::read_volatile(&raw const (*s).mode))
        {
            bell::left();
        }
        // Perf chunk 22: a literal exit or a dispatcher miss is served from the gate's frame alone (`linker`, `missed`);
        // the copy is for the entries that may resume generated code mid-block (`resume` and its callers).
        execution::fp_cancel(frame as *mut NativeFrame, fault);
        if !(fault == 1 && execution::frame_only(esr)) {
            copy_frame(&raw mut (*s).captured, frame);
        }
        if natemu_abi::execution::mode_accepted(ptr::read_volatile(&raw const (*s).mode)) {
            // U3 (shared-code plan section 4): out of generated code until the next `eret`.
            cache::synced_enter();
            execution::returned(frame as *mut NativeFrame, fault, esr, far, elr);
        }
        stop(PANIC, 11);
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    stop(PANIC, 1)
}
