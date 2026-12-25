//! The host priority of natemu's threads. One rule: what serves a vCPU runs above it.
//!
//! - A vCPU thread takes the user-initiated QoS class (priority 37, [`vcpu`]): above compilers and other command-line programs (31),
//!   below the interface of the Mac's apps (46).
//! - Every other thread starts at the user-interactive class (46): disk, net, console, control socket, 3D. They mostly sleep. With
//!   every core running a vCPU, a thread below the vCPUs gets next to no time, and one level with them waits its turn behind them.
//!
//! libpthread calls [`hook`] on each new thread, whoever starts it, so none can be forgotten. Its limits: the SDK's header calls the
//! hook a debugging interface and warns against shipping code that relies on it, and it does not govern libdispatch's workers, whose
//! class is their queue's. If a macOS stops calling it, the vCPUs stay at the default class too ([`vcpu`]), below nothing they wait for.
//!
//! A thread that sets a class or a policy of its own keeps it (the timers' and sound's time-constraint policy, 97; [`background`]).
//!
//! macOS ignores a thread's class in a process without a task role. A program started from a shell has none, and a child inherits
//! neither, so the children a guest waits for set role and class themselves: the 3D renderer and, in subprocess mode, `fexc --serve`
//! (tools/fexc/fexc.cpp). By default a vCPU compiles on its own thread.
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

type Hook = unsafe extern "C" fn(event: u32, thread: usize, addr: *mut libc::c_void, size: usize);
unsafe extern "C" {
    static mach_task_self_: u32;
    fn task_policy_set(task: u32, flavor: u32, policy: *const i32, count: u32) -> i32;
    fn pthread_introspection_hook_install(hook: Hook) -> Option<Hook>;
    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    fn qos_class_self() -> u32;
}
const TASK_CATEGORY_POLICY: u32 = 1;
const TASK_DEFAULT_APPLICATION: i32 = 7;
const THREAD_START: u32 = 2; // PTHREAD_INTROSPECTION_THREAD_START: sent on the new thread itself
const QOS_CLASS_DEFAULT: u32 = 0x15;
const QOS_CLASS_USER_INITIATED: u32 = 0x19;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

/// The hook that was there before.
static BEFORE: AtomicUsize = AtomicUsize::new(0);

/// The hook has run: the threads that serve a vCPU are above it.
static HOOKED: AtomicBool = AtomicBool::new(false);

/// Puts the calling thread, a vCPU's, below the threads that serve it.
pub fn vcpu() {
    let class = if HOOKED.load(Relaxed) { QOS_CLASS_USER_INITIATED } else { QOS_CLASS_DEFAULT };
    unsafe { pthread_set_qos_class_self_np(class, 0) };
}

/// Puts the calling thread, whose work no vCPU waits for, at the default class (31).
pub fn background() {
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, 0) };
}

/// Gives the process its role, and the calling thread and every one started from now on the serving class. Called first thing by a
/// program that runs a guest. A failure leaves the old priorities.
pub fn raise() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        task_policy_set(mach_task_self_, TASK_CATEGORY_POLICY, &TASK_DEFAULT_APPLICATION, 1);
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        if let Some(before) = pthread_introspection_hook_install(hook) {
            BEFORE.store(before as usize, Relaxed);
        }
    });
}

unsafe extern "C" fn hook(event: u32, thread: usize, addr: *mut libc::c_void, size: usize) {
    unsafe {
        if event == THREAD_START && qos_class_self() == QOS_CLASS_DEFAULT {
            pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
            HOOKED.store(true, Relaxed);
        }
        let before = BEFORE.load(Relaxed);
        if before != 0 {
            std::mem::transmute::<usize, Hook>(before)(event, thread, addr, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_thread_is_above_a_vcpu_and_its_own_choice_stays() {
        raise();
        let class = || std::thread::spawn(|| unsafe { qos_class_self() }).join().unwrap();
        assert_eq!(class(), QOS_CLASS_USER_INTERACTIVE);
        const QOS_CLASS_UTILITY: u32 = 0x11;
        let own = std::thread::spawn(|| unsafe {
            pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
            qos_class_self()
        });
        assert_eq!(own.join().unwrap(), QOS_CLASS_UTILITY);
        let below = std::thread::spawn(|| {
            vcpu();
            unsafe { qos_class_self() }
        });
        assert_eq!(below.join().unwrap(), QOS_CLASS_USER_INITIATED);
    }
}
