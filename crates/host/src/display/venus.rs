//! 3D for the virtio-gpu display (`debug.display.venus`, a prototype): Vulkan programs in the guest draw on the Mac's GPU
//! through Mesa's Venus driver, virglrenderer's render server and a Vulkan driver for the Mac. The key names the folder that
//! holds them: `lib/libvirglrenderer.dylib` (loaded here, never linked), `libexec/virgl_render_server` and the driver.
//!
//! **Threads.** The virtio owner thread parses and checks a 3D command ([`parse`]) and queues it ([`Venus::submit`]); the
//! thread in [`Venus::run`] alone calls the library and alone maps and unmaps the memory window, and answers through the
//! command's [`Answer`]. The library's own threads call [`fence_done`], which only records the fence and wakes that thread.
//! So commands run in the queue's order, and only a fence, a slow library call or an unmap's pause delays a reply.
//!
//! **Fences.** A fenced command on a ring (`FLAG_INFO_RING_IDX`) is answered when the library says that ring reached it. One
//! without a ring is on the device's own timeline, which holds no GPU work here (only Venus contexts exist), so it is answered
//! once the command, and with the queue's order every one before it, was carried out. A fenced 2D command waits for the
//! 3D commands before it the same way ([`Venus::after_queued`]).
//!
//! The library never tells of a fence on a ring the guest bound to no Vulkan queue, nor of one open when its context goes: the first
//! is answered with an error after [`FENCE_LIMIT`], the second with its context.
//!
//! **Failure.** The render server is another process, and one more per context. When one dies, library calls fail and each command
//! gets an error reply; the VM goes on, and a device reset starts anew. A context whose process died takes nothing more until the
//! guest destroys it. The guest's numbers are bounded before the library sees them. Open: a worker the guest keeps waiting blocks
//! the thread, and so every context, until a reset or the end of the run.
//!
//! **Reset and end.** A device reset arrives in a vCPU's exit: [`Venus::reset`] drops what is queued and kills the render server,
//! so that no library call goes on waiting for it, and leaves the rest to the thread, which empties the window and starts the
//! library and a server anew before it takes a later command. The end of a run ([`Venus::stop`]) kills the server too.
use super::virtio_gpu::{FLAG_RING, HDR, cmd, reply, u32_at, u64_at};
use crate::execution::io::{Drops, Revoked};
use crate::pci::live::{LiveMemory, MapError, Vm, Window};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The Venus capability set (virtio 1.2 §5.7.6.8's numbering goes on in Linux's `virtio_gpu.h`): the only one offered.
pub const CAPSET: u32 = 4;
/// Command and reply types beside the 2D ones, and their limits.
mod kind {
    pub const GET_CAPSET_INFO: u32 = 0x0108;
    pub const GET_CAPSET: u32 = 0x0109;
    pub const CREATE_BLOB: u32 = 0x010c;
    pub const CTX_CREATE: u32 = 0x0200;
    pub const CTX_DESTROY: u32 = 0x0201;
    pub const CTX_ATTACH: u32 = 0x0202;
    pub const CTX_DETACH: u32 = 0x0203;
    pub const SUBMIT: u32 = 0x0207;
    pub const MAP_BLOB: u32 = 0x0208;
    pub const UNMAP_BLOB: u32 = 0x0209;
    pub const OK_CAPSET_INFO: u32 = 0x1102;
    pub const OK_CAPSET: u32 = 0x1103;
    pub const OK_MAP_INFO: u32 = 0x1106;
    pub const ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
}
/// A context is a process of the render server's; a blob a descriptor of ours.
const MAX_CONTEXTS: usize = 64;
const MAX_BLOBS: usize = 4096;
/// virglrenderer's timelines per context.
const MAX_RINGS: u32 = 64;
const MAX_CAPSET: u32 = 4096;
/// `VIRTIO_GPU_BLOB_MEM_HOST3D`, `VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE` and every flag there is.
const HOST3D: u32 = 2;
const MAPPABLE: u32 = 1;
const BLOB_FLAGS: u32 = 7;
/// How long one try to park the vCPUs for an unmap lasts; it is repeated until they park or the run ends.
const PARK: Duration = Duration::from_secs(4);
/// How long a reply waits for its fence. Longer than any GPU work the Mac lets run.
const FENCE_LIMIT: Duration = Duration::from_secs(60);
/// Refusals written to standard error in one run: a guest makes as many as it likes.
const MAX_REFUSALS: u64 = 200;

/// Gives a command's reply, once.
pub type Answer = Box<dyn FnOnce(Vec<u8>) + Send>;

/// A parsed 3D command; the context is its header's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    CapsetInfo { index: u32 },
    Capset { id: u32, version: u32 },
    CreateContext { capset: u32, name: Vec<u8> },
    DestroyContext,
    Attach { resource: u32 },
    Detach { resource: u32 },
    /// `len` bytes of Venus commands, in 8-byte words (the library wants them aligned).
    Submit { words: Vec<u64>, len: usize },
    CreateBlob { resource: u32, flags: u32, id: u64, size: u64 },
    Map { resource: u32, offset: u64 },
    Unmap { resource: u32 },
    Unref { resource: u32 },
    /// A 2D command already carried out, with its reply ([`Venus::after_queued`]).
    Done(Vec<u8>),
}
/// Why a command is refused: the error reply's type, and what the log says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(u32, String);
type Outcome<T> = Result<T, Refusal>;
fn refuse<T>(kind: u32, why: impl Into<String>) -> Outcome<T> {
    Err(Refusal(kind, why.into()))
}
fn parameter<T>(why: impl Into<String>) -> Outcome<T> {
    refuse(cmd::ERR_INVALID_PARAMETER, why)
}

/// The 3D command in `b` (at least a header), checked as far as its own bytes and the window's length allow. `None`: not a 3D
/// command (an unref is [`Venus`]'s only for a blob, which the caller knows).
pub fn parse(b: &[u8], window: u64) -> Option<Outcome<Command>> {
    let kind = u32_at(b, 0);
    let need = match kind {
        kind::CTX_DESTROY => 0,
        kind::GET_CAPSET_INFO | kind::GET_CAPSET | kind::CTX_ATTACH | kind::CTX_DETACH | kind::UNMAP_BLOB => 8,
        kind::SUBMIT => 8,
        kind::MAP_BLOB => 16,
        kind::CREATE_BLOB => 32,
        kind::CTX_CREATE => 72,
        // The rest of the 3D range: virgl's textures and transfers, which no Venus client uses.
        0x0200..=0x02ff => return Some(refuse(cmd::ERR_UNSPEC, "not a command of a Venus device")),
        _ => return None,
    };
    let body = &b[HDR..];
    if body.len() < need {
        return Some(parameter(format!("{} bytes of {need}", body.len())));
    }
    let word = |at| u32_at(body, at);
    let resource = |at| match word(at) {
        0 => refuse(cmd::ERR_INVALID_RESOURCE_ID, "resource 0"),
        id => Ok(id),
    };
    Some((|| {
        Ok(match kind {
            kind::GET_CAPSET_INFO => Command::CapsetInfo { index: word(0) },
            kind::GET_CAPSET => Command::Capset { id: word(0), version: word(4) },
            kind::CTX_CREATE => {
                let (len, init) = (word(0) as usize, word(4));
                if len > 64 {
                    return parameter(format!("a name of {len} bytes"));
                }
                if init & !0xff != 0 {
                    return parameter(format!("context_init {init:#x}"));
                }
                Command::CreateContext { capset: init, name: body[8..8 + len].to_vec() }
            }
            kind::CTX_DESTROY => Command::DestroyContext,
            kind::CTX_ATTACH => Command::Attach { resource: resource(0)? },
            kind::CTX_DETACH => Command::Detach { resource: resource(0)? },
            kind::SUBMIT => {
                let len = word(0) as usize;
                let Some(bytes) = body[8..].get(..len).filter(|_| len % 4 == 0) else {
                    return parameter(format!("{len} bytes of commands, {} sent", body.len() - 8));
                };
                let words = bytes.chunks(8).map(|c| {
                    let mut w = [0; 8];
                    w[..c.len()].copy_from_slice(c);
                    u64::from_le_bytes(w)
                });
                Command::Submit { words: words.collect(), len }
            }
            kind::CREATE_BLOB => {
                let (mem, flags, entries) = (word(4), word(8), word(12));
                let (id, size) = (u64_at(body, 16), u64_at(body, 24));
                let resource = resource(0)?;
                if mem != HOST3D {
                    return parameter(format!("blob memory {mem}: only the Mac's (2) is there, not the guest's"));
                }
                if entries != 0 || flags & !BLOB_FLAGS != 0 {
                    return parameter(format!("{entries} guest pages, flags {flags:#x}"));
                }
                if size == 0 || size % 4096 != 0 || size > window {
                    return parameter(format!("a blob of {size:#x} bytes (window {window:#x})"));
                }
                Command::CreateBlob { resource, flags, id, size }
            }
            kind::MAP_BLOB => {
                let offset = u64_at(body, 8);
                if offset % 4096 != 0 || offset >= window {
                    return parameter(format!("offset {offset:#x} (window {window:#x})"));
                }
                Command::Map { resource: resource(0)?, offset }
            }
            _ => Command::Unmap { resource: resource(0)? },
        })
    })())
}

/// virglrenderer's `struct virgl_renderer_callbacks`, version 3.
#[repr(C)]
struct Callbacks {
    version: c_int,
    write_fence: extern "C" fn(*mut c_void, u32),
    gl: [*const c_void; 3],
    get_drm_fd: *const c_void,
    write_context_fence: extern "C" fn(*mut c_void, u32, u32, u64),
    get_server_fd: extern "C" fn(*mut c_void, u32) -> c_int,
    get_egl_display: *const c_void,
}
// SAFETY: its pointers are all null.
unsafe impl Sync for Callbacks {}
static CALLBACKS: Callbacks = Callbacks {
    version: 3,
    write_fence: device_fence_done,
    gl: [std::ptr::null(); 3],
    get_drm_fd: std::ptr::null(),
    write_context_fence: fence_done,
    get_server_fd: start_server,
    get_egl_display: std::ptr::null(),
};
/// Only for OpenGL's fences, which nothing makes.
extern "C" fn device_fence_done(_: *mut c_void, _: u32) {}
/// On a thread of the library's, under a lock of its own: record and wake.
extern "C" fn fence_done(cookie: *mut c_void, _context: u32, _ring: u32, fence: u64) {
    // SAFETY: the cookie `Venus::run` gave, valid until its `virgl_renderer_cleanup` has joined these threads.
    let venus = unsafe { &*cookie.cast::<Venus>() };
    lock(&venus.queue).retired.push(fence);
    venus.bell.notify_one();
}
/// Starts the render server; its socket, which the library owns from here on, or -1.
extern "C" fn start_server(cookie: *mut c_void, _version: u32) -> c_int {
    // SAFETY: as `fence_done`; called inside `virgl_renderer_init`.
    let venus = unsafe { &*cookie.cast::<Venus>() };
    match venus.start_server() {
        Ok(fd) => fd.into_raw_fd(),
        Err(e) => {
            eprintln!("natemu: venus: the render server did not start: {e}");
            -1
        }
    }
}
/// The library's log line; `level` 2 is a warning, 3 an error.
extern "C" fn library_log(level: c_int, message: *const c_char, data: *mut c_void) {
    if level >= 2 || !data.is_null() {
        // SAFETY: the library's string, for this call.
        let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        eprintln!("natemu: virglrenderer: {}", text.trim_end());
    }
}

/// `struct virgl_renderer_resource_create_blob_args`.
#[repr(C)]
struct BlobArgs {
    resource: u32,
    context: u32,
    mem: u32,
    flags: u32,
    id: u64,
    size: u64,
    iovecs: *const c_void,
    num_iovs: u32,
}

macro_rules! library {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)? = $symbol:literal;)*) => {
        /// The functions of libvirglrenderer used here (`virglrenderer.h`). The library stays loaded.
        struct Library { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Library {
            fn load(path: &Path) -> crate::Result<Library> {
                let error = |what: &str| {
                    // SAFETY: dlerror's string is read at once.
                    let text = unsafe {
                        let e = libc::dlerror();
                        if e.is_null() { "no reason given".into() } else { CStr::from_ptr(e).to_string_lossy().into_owned() }
                    };
                    format!("debug.display.venus: {what} {}: {text}", path.display())
                };
                let name = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
                // SAFETY: loads the library the user named; each symbol has the type its header gives it.
                unsafe {
                    let handle = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                    if handle.is_null() {
                        return Err(error("cannot load"));
                    }
                    Ok(Library { $($name: {
                        let symbol = libc::dlsym(handle, concat!($symbol, "\0").as_ptr().cast());
                        if symbol.is_null() {
                            return Err(error(concat!("no ", $symbol, " in")));
                        }
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(symbol)
                    },)* })
                }
            }
        }
    };
}
library! {
    set_log: fn(extern "C" fn(c_int, *const c_char, *mut c_void), *mut c_void, *const c_void) = "virgl_set_log_callback";
    init: fn(*mut c_void, c_int, *const Callbacks) -> c_int = "virgl_renderer_init";
    cleanup: fn(*mut c_void) = "virgl_renderer_cleanup";
    capset_info: fn(u32, *mut u32, *mut u32) = "virgl_renderer_get_cap_set";
    capset: fn(u32, u32, *mut c_void) = "virgl_renderer_fill_caps";
    create_context: fn(u32, u32, u32, *const c_char) -> c_int = "virgl_renderer_context_create_with_flags";
    destroy_context: fn(u32) = "virgl_renderer_context_destroy";
    attach: fn(c_int, c_int) = "virgl_renderer_ctx_attach_resource";
    detach: fn(c_int, c_int) = "virgl_renderer_ctx_detach_resource";
    submit: fn(*const c_void, c_int, c_int) -> c_int = "virgl_renderer_submit_cmd";
    create_fence: fn(u32, u32, u32, u64) -> c_int = "virgl_renderer_context_create_fence";
    create_blob: fn(*const BlobArgs) -> c_int = "virgl_renderer_resource_create_blob";
    export_blob: fn(u32, *mut u32, *mut c_int) -> c_int = "virgl_renderer_resource_export_blob";
    map_info: fn(u32, *mut u32) -> c_int = "virgl_renderer_resource_get_map_info";
    unref: fn(u32) = "virgl_renderer_resource_unref";
}
/// `virgl_renderer_init`'s flags: fences told from a thread of the library's (THREAD_SYNC, ASYNC_FENCE_CB), Venus and no
/// OpenGL (VENUS, NO_VIRGL), in the render server (RENDER_SERVER).
const INIT_FLAGS: c_int = 1 << 1 | 1 << 8 | 1 << 6 | 1 << 7 | 1 << 9;
/// `VIRGL_RENDERER_BLOB_FD_TYPE_SHM`.
const FD_SHM: u32 = 3;

struct Job {
    /// The queue's reset count when it came.
    epoch: u64,
    header: [u8; HDR],
    command: Command,
    answer: Answer,
}
#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// The thread is carrying out a command it took.
    working: bool,
    /// Our numbers of the fences reached.
    retired: Vec<u64>,
    epoch: u64,
    /// A reset the thread has not done yet; the jobs all came after it.
    reset: bool,
    /// The library has been given a command since it started: a reset has something to undo.
    used: bool,
    stop: bool,
    /// The blob resources there are or will be once the queue is empty.
    blobs: HashSet<u32>,
}

/// The 3D half of a virtio-gpu display.
pub struct Venus {
    library: Library,
    folder: PathBuf,
    /// `debug.display.venus_driver`: a folder of `drivers/`.
    driver: String,
    /// The memory window's length.
    window: u64,
    /// `debug.display.venus_log`: a line for each command.
    log: bool,
    queue: Mutex<Queue>,
    bell: Condvar,
    /// The render server's process ID, until it is waited for.
    server: Mutex<Option<libc::pid_t>>,
    refusals: AtomicU64,
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Venus {
    /// Loads the library in `folder`, for a window of `window` bytes.
    pub fn new(folder: &Path, driver: &str, window: u64, log: bool) -> crate::Result<Arc<Venus>> {
        let folder = folder.canonicalize().map_err(|e| format!("debug.display.venus: {}: {e}", folder.display()))?;
        if driver.contains('/') || !folder.join("drivers").join(driver).join("libvulkan.dylib").exists() {
            return Err(format!("debug.display.venus_driver: no {driver:?} in {}", folder.join("drivers").display()));
        }
        let library = Library::load(&folder.join("lib/libvirglrenderer.dylib"))?;
        Ok(Arc::new(Venus {
            library,
            folder,
            driver: driver.into(),
            window,
            log,
            queue: Mutex::default(),
            bell: Condvar::new(),
            server: Mutex::new(None),
            refusals: AtomicU64::new(0),
        }))
    }
    pub fn window(&self) -> u64 {
        self.window
    }
    /// Whether `resource` is a blob, as the queued commands leave it.
    pub fn is_blob(&self, resource: u32) -> bool {
        lock(&self.queue).blobs.contains(&resource)
    }
    /// Queues a command of the owner thread's; `header` is the request's.
    pub fn submit(&self, header: &[u8], command: Command, answer: Answer) {
        let mut q = lock(&self.queue);
        let new = match command {
            Command::CreateBlob { resource, .. } if q.blobs.len() >= MAX_BLOBS => {
                Some(Refusal(cmd::ERR_OUT_OF_MEMORY, format!("resource {resource}: {MAX_BLOBS} blobs already")))
            }
            Command::CreateBlob { resource, .. } if !q.blobs.insert(resource) => {
                Some(Refusal(cmd::ERR_INVALID_RESOURCE_ID, format!("resource {resource} is there already")))
            }
            Command::Unref { resource } => {
                q.blobs.remove(&resource);
                None
            }
            _ => None,
        };
        if let Some(refusal) = new {
            drop(q);
            return answer(self.refused(header, &refusal));
        }
        let job = Job { epoch: q.epoch, header: header[..HDR].try_into().unwrap(), command, answer };
        q.jobs.push_back(job);
        self.bell.notify_one();
    }
    /// Whether a fenced command that is done must still wait for queued ones ([`Command::Done`]).
    pub fn after_queued(&self) -> bool {
        let q = lock(&self.queue);
        q.working || !q.jobs.is_empty()
    }
    /// The error reply for a refused command, and its line in the log.
    pub fn refused(&self, header: &[u8], Refusal(kind, why): &Refusal) -> Vec<u8> {
        let n = self.refusals.fetch_add(1, Relaxed);
        if n < MAX_REFUSALS {
            let (command, context) = (u32_at(header, 0), u32_at(header, 16));
            eprintln!("natemu: venus: {} of context {context} refused ({kind:#x}): {why}", name(command));
        } else if n == MAX_REFUSALS {
            eprintln!("natemu: venus: no further refusals are written");
        }
        answer_header(header, *kind)
    }
    /// A device reset, under the virtio state lock: records and signals.
    pub fn reset(&self) {
        let mut q = lock(&self.queue);
        let next = Queue { epoch: q.epoch + 1, working: q.working, reset: q.reset | q.used, used: q.used, stop: q.stop, ..Queue::default() };
        let old = std::mem::replace(&mut *q, next);
        let undo = old.used;
        drop(q);
        drop(old);
        if undo {
            self.kill_server();
        }
        self.bell.notify_one();
    }
    /// The run is ending: nothing more is answered, and no library call goes on waiting for the render server.
    pub fn stop(&self) {
        lock(&self.queue).stop = true;
        self.kill_server();
        self.bell.notify_one();
    }
    /// The server leads a process group of its own, which its workers are in: all of it goes.
    fn kill_server(&self) {
        if let Some(server) = *lock(&self.server) {
            // SAFETY: a signal to the group of a child not yet waited for.
            unsafe { libc::kill(-server, libc::SIGKILL) };
        }
    }
    /// Starts the render server on one end of a socket pair; the other end. Only the child gets the variables it and its workers
    /// read, and of our descriptors only its socket and standard error (standard output may be the guest's console).
    fn start_server(&self) -> crate::Result<OwnedFd> {
        unsafe extern "C" {
            fn posix_spawn_file_actions_addinherit_np(actions: *mut libc::posix_spawn_file_actions_t, fd: c_int) -> c_int;
        }
        let text = |s: &std::ffi::OsStr| CString::new(s.as_encoded_bytes()).map_err(|e| e.to_string());
        let program = self.folder.join("libexec/virgl_render_server");
        let driver = self.folder.join("drivers").join(&self.driver);
        let own = [
            ("RENDER_SERVER_EXEC_PATH", program.clone()),
            ("DYLD_LIBRARY_PATH", driver.clone()),
            ("DYLD_FRAMEWORK_PATH", self.folder.join("frameworks")),
            ("VK_DRIVER_FILES", driver.join("icd.json")),
        ];
        let mut env = Vec::new();
        // (VIRGL_DISABLE_MT turns the fence callbacks off.)
        let inherited = std::env::vars_os().filter(|(k, _)| k != "VIRGL_DISABLE_MT" && own.iter().all(|o| k != o.0));
        for (k, v) in inherited.chain(own.iter().map(|(k, v)| (k.into(), v.clone().into_os_string()))) {
            let mut pair = k;
            pair.push("=");
            pair.push(v);
            env.push(text(&pair)?);
        }
        let mut fds = [0; 2];
        // SAFETY: two new descriptors, owned from here on.
        let (ours, theirs) = unsafe {
            if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        let program = text(program.as_os_str())?;
        let args = [program.clone(), c"--socket-fd".into(), CString::new(theirs.as_raw_fd().to_string()).unwrap()];
        let pointers = |list: &[CString]| -> Vec<*mut c_char> {
            list.iter().map(|s| s.as_ptr().cast_mut()).chain([std::ptr::null_mut()]).collect()
        };
        let (argv, envp) = (pointers(&args), pointers(&env));
        let mut server = lock(&self.server);
        // SAFETY: the strings outlive the call; the attributes and actions are initialized, used and destroyed here.
        let error = unsafe {
            let (mut attr, mut actions) = (std::mem::zeroed(), std::mem::zeroed());
            libc::posix_spawnattr_init(&mut attr);
            libc::posix_spawn_file_actions_init(&mut actions);
            libc::posix_spawnattr_setflags(&mut attr, (libc::POSIX_SPAWN_CLOEXEC_DEFAULT | libc::POSIX_SPAWN_SETPGROUP) as _);
            libc::posix_spawnattr_setpgroup(&mut attr, 0);
            libc::posix_spawn_file_actions_addopen(&mut actions, 0, c"/dev/null".as_ptr(), libc::O_RDONLY, 0);
            libc::posix_spawn_file_actions_adddup2(&mut actions, 2, 1);
            posix_spawn_file_actions_addinherit_np(&mut actions, 2);
            posix_spawn_file_actions_addinherit_np(&mut actions, theirs.as_raw_fd());
            let mut pid = 0;
            let error = libc::posix_spawn(&mut pid, program.as_ptr(), &actions, &attr, argv.as_ptr(), envp.as_ptr());
            if error == 0 {
                *server = Some(pid);
            }
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            error
        };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).to_string());
        }
        Ok(ours)
    }

    /// The 3D thread: serves the queue until the run ends (`cancel`, or [`Venus::stop`]). `window` is where the guest sees blobs.
    pub fn run(&self, vm: Vm, window: &Window, irqs: &crate::irq::Irqs, cancel: &AtomicBool) -> crate::Result<()> {
        // As the live test device: a guest whose vCPUs all halt for an answer is not ended.
        let _busy = irqs.busy();
        self.serve(&Live { vm, window, cancel }, cancel)
    }
    fn serve(&self, place: &dyn Place, cancel: &AtomicBool) -> crate::Result<()> {
        let mut renderer = Some(Renderer::start(self)?);
        loop {
            let library = renderer.as_ref().map(|r| &r.0.library);
            let thread = Thread { venus: self, library, place, cancel, contexts: HashMap::new(), blobs: HashMap::new(), fences: HashMap::new(), last: 0 };
            match thread.serve() {
                Ok(()) | Err(End::Stopped) => return Ok(()),
                Err(End::Failed(e)) => return Err(format!("venus: {e}")),
                Err(End::Reset) => {}
            }
            match place.clear() {
                Ok(()) => {}
                Err(End::Failed(e)) => return Err(format!("venus: {e}")),
                Err(_) => return Ok(()),
            }
            drop(renderer.take());
            // (Another reset or the end may kill this server too: the next turn sees that.)
            renderer = Renderer::start(self).map_err(|e| eprintln!("natemu: {e}: every 3D command fails until the next reset")).ok();
        }
    }
}

/// The library, started: its state is the process's, and gone when this is, however the thread ends.
struct Renderer<'a>(&'a Venus);
impl Renderer<'_> {
    fn start(venus: &Venus) -> crate::Result<Renderer<'_>> {
        let cookie = std::ptr::from_ref(venus).cast_mut().cast::<c_void>();
        let renderer = Renderer(venus);
        // SAFETY: `venus` outlives the value, whose drop ends the library's use of it.
        let started = unsafe {
            let log = if venus.log { cookie } else { std::ptr::null_mut() };
            (venus.library.set_log)(library_log, log, std::ptr::null());
            (venus.library.init)(cookie, INIT_FLAGS, &CALLBACKS)
        };
        if started == 0 { Ok(renderer) } else { Err(format!("debug.display.venus: virgl_renderer_init: {started}")) }
    }
}
impl Drop for Renderer<'_> {
    fn drop(&mut self) {
        self.0.kill_server();
        // SAFETY: on the thread that initialized it (after a failed start, it does nothing). It joins the fence threads.
        unsafe { (self.0.library.cleanup)(std::ptr::null_mut()) };
        let mut server = lock(&self.0.server);
        if let Some(pid) = server.take() {
            // SAFETY: our own child, killed above, waited for once.
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        }
    }
}

/// Where blobs are put for the guest to see.
trait Place {
    fn map(&self, offset: u64, len: u64, memory: LiveMemory) -> Result<(), MapError>;
    /// Returns once the guest can no longer reach the mapping at `offset`.
    fn unmap(&self, offset: u64) -> Result<(), End>;
    fn clear(&self) -> Result<(), End>;
}
/// The running VM's window.
struct Live<'a> {
    vm: Vm<'a>,
    window: &'a Window,
    cancel: &'a AtomicBool,
}
impl Live<'_> {
    /// Tries `unmap` again until every vCPU parked for it.
    fn leave<T>(&self, unmap: impl Fn() -> Result<T, Revoked>) -> Result<(), End> {
        loop {
            match unmap() {
                Ok(_) => return Ok(()),
                Err(Revoked::Stopping) => return Err(End::Stopped),
                Err(Revoked::NotParked) if self.cancel.load(SeqCst) => return Err(End::Stopped),
                Err(Revoked::NotParked) => eprintln!("natemu: venus: an unmap waits for a vCPU that does not park"),
                Err(Revoked::Refused(e) | Revoked::Failed(e)) => return Err(End::Failed(e)),
            }
        }
    }
}
impl Place for Live<'_> {
    fn map(&self, offset: u64, len: u64, memory: LiveMemory) -> Result<(), MapError> {
        self.window.map(self.vm, offset, len, memory)
    }
    fn unmap(&self, offset: u64) -> Result<(), End> {
        self.leave(|| self.window.unmap(self.vm, &[offset], PARK, Drops::Needed))
    }
    fn clear(&self) -> Result<(), End> {
        self.leave(|| self.window.clear(self.vm, PARK))
    }
}

/// A reply header of `kind`: [`reply`]'s, with the ring flag echoed too.
fn answer_header(header: &[u8], kind: u32) -> Vec<u8> {
    let mut r = reply(header, kind);
    r[4] |= (u32_at(header, 4) & FLAG_RING) as u8;
    r
}
fn name(command: u32) -> String {
    match command {
        cmd::RESOURCE_UNREF => "RESOURCE_UNREF",
        kind::GET_CAPSET_INFO => "GET_CAPSET_INFO",
        kind::GET_CAPSET => "GET_CAPSET",
        kind::CREATE_BLOB => "RESOURCE_CREATE_BLOB",
        kind::CTX_CREATE => "CTX_CREATE",
        kind::CTX_DESTROY => "CTX_DESTROY",
        kind::CTX_ATTACH => "CTX_ATTACH_RESOURCE",
        kind::CTX_DETACH => "CTX_DETACH_RESOURCE",
        kind::SUBMIT => "SUBMIT_3D",
        kind::MAP_BLOB => "RESOURCE_MAP_BLOB",
        kind::UNMAP_BLOB => "RESOURCE_UNMAP_BLOB",
        other => return format!("command {other:#x}"),
    }
    .into()
}

struct Blob {
    flags: u32,
    size: u64,
    /// Where the guest sees it.
    mapped: Option<u64>,
}
struct Fence {
    context: u32,
    since: Instant,
    reply: Vec<u8>,
    answer: Answer,
}
/// A context: the library's, working or with its process dead, or only ours (Linux makes one of no capability set for each
/// program that opens a 2D buffer, which the library refuses).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Venus,
    Dead,
    Ours,
}
/// Why the thread leaves its loop: the run is over, the device was reset, or the VM cannot go on.
enum End {
    Stopped,
    Reset,
    Failed(String),
}
/// The 3D thread's state.
struct Thread<'a> {
    venus: &'a Venus,
    /// `None`: it did not start again after a reset.
    library: Option<&'a Library>,
    place: &'a dyn Place,
    cancel: &'a AtomicBool,
    contexts: HashMap<u32, Context>,
    blobs: HashMap<u32, Blob>,
    /// The replies waiting for a fence, by our own number: the guest's need not be unique.
    fences: HashMap<u64, Fence>,
    last: u64,
}
impl Thread<'_> {
    /// Serves the queue; what it leaves open when it returns, nobody waits for any more.
    fn serve(mut self) -> Result<(), End> {
        loop {
            let (retired, job) = {
                let mut q = lock(&self.venus.queue);
                q.working = false;
                loop {
                    if q.stop || self.cancel.load(SeqCst) {
                        return Err(End::Stopped);
                    }
                    if std::mem::take(&mut q.reset) {
                        q.used = false;
                        return Err(End::Reset);
                    }
                    if !q.retired.is_empty() || !q.jobs.is_empty() {
                        break;
                    }
                    let (guard, timeout) = self.venus.bell.wait_timeout(q, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner());
                    q = guard;
                    // (Rung for each of the above but `cancel`.)
                    if timeout.timed_out() && !self.fences.is_empty() {
                        break;
                    }
                }
                let job = q.jobs.pop_front();
                q.working = job.is_some();
                q.used |= q.working;
                (std::mem::take(&mut q.retired), job)
            };
            for fence in retired {
                if let Some(f) = self.fences.remove(&fence) {
                    (f.answer)(f.reply);
                }
            }
            let mut late: Vec<u64> = self.fences.iter().filter(|(_, f)| f.since.elapsed() > FENCE_LIMIT).map(|(&n, _)| n).collect();
            late.sort_unstable();
            for f in late.iter().filter_map(|n| self.fences.remove(n)) {
                (f.answer)(self.venus.refused(&f.reply, &Refusal(cmd::ERR_UNSPEC, format!("its fence never came (ring {})", f.reply[20]))));
            }
            if let Some(job) = job {
                self.carry_out(job)?;
            }
        }
    }
    /// Carries out a command and answers it, now or at its fence.
    fn carry_out(&mut self, job: Job) -> Result<(), End> {
        let Job { epoch, header, command, answer } = job;
        let (context, flags) = (u32_at(&header, 16), u32_at(&header, 4));
        let began = Instant::now();
        let what = self.venus.log.then(|| match &command {
            Command::Submit { len, .. } => format!("{len} bytes"),
            Command::Done(_) => "2D".into(),
            other => format!("{other:x?}"),
        });
        let created = if let Command::CreateBlob { resource, .. } = command { Some(resource) } else { None };
        let reply = match self.command(context, command)? {
            Ok((kind, body)) => {
                let mut r = if kind == 0 { Vec::new() } else { answer_header(&header, kind) };
                r.extend(body);
                r
            }
            Err(refusal) => {
                // The blob the owner counted on is not there.
                let mut q = lock(&self.venus.queue);
                if let Some(resource) = created.filter(|_| q.epoch == epoch) {
                    q.blobs.remove(&resource);
                }
                drop(q);
                self.venus.refused(&header, &refusal)
            }
        };
        let ring = u32::from(header[20]);
        let waits = flags & cmd::FLAG_FENCE != 0 && flags & FLAG_RING != 0 && self.contexts.get(&context) == Some(&Context::Venus);
        if let Some(what) = what {
            let fence = if waits { format!(", fence {:#x} on ring {ring}", u64_at(&header, 8)) } else { String::new() };
            eprintln!(
                "natemu: venus: context {context} {} {what} -> {:#x} in {} us{fence}",
                name(u32_at(&header, 0)),
                u32_at(&reply, 0),
                began.elapsed().as_micros()
            );
        }
        if waits {
            // A refused command's too: its reply must not overtake the ring's earlier fences.
            self.last += 1;
            let fence = self.last;
            self.fences.insert(fence, Fence { context, since: Instant::now(), reply, answer });
            // SAFETY: plain numbers, the ring one the library has.
            let made = self.library.filter(|_| ring < MAX_RINGS).map_or(-1, |l| unsafe { (l.create_fence)(context, 0, ring, fence) });
            if made != 0 {
                if ring < MAX_RINGS {
                    self.contexts.insert(context, Context::Dead);
                }
                if let Some(f) = self.fences.remove(&fence) {
                    (f.answer)(self.venus.refused(&header, &Refusal(cmd::ERR_UNSPEC, format!("no fence on ring {ring}: {made}"))));
                }
            }
        } else {
            answer(reply);
        }
        Ok(())
    }
    fn blob(&mut self, resource: u32) -> Outcome<&mut Blob> {
        let blob = self.blobs.get_mut(&resource);
        blob.ok_or_else(|| Refusal(cmd::ERR_INVALID_RESOURCE_ID, format!("no blob {resource}")))
    }
    /// A command's reply: its type and what follows the header.
    fn command(&mut self, context: u32, command: Command) -> Result<Outcome<(u32, Vec<u8>)>, End> {
        if let Command::Done(reply) = command {
            return Ok(Ok((0, reply)));
        }
        let Some(library) = self.library else { return Ok(refuse(cmd::ERR_UNSPEC, "the renderer did not start")) };
        let ok = Ok(Ok((cmd::OK_NODATA, Vec::new())));
        let known = self.contexts.get(&context).copied();
        let no_context = || {
            Ok(refuse(kind::ERR_INVALID_CONTEXT_ID, if known == Some(Context::Dead) { "its process died" } else { "no such Venus context" }))
        };
        // SAFETY of the library calls below: this is the thread that initialized it, every pointer is to a live local of the
        // type the header gives, and contexts and resources are ones it made and still has.
        match command {
            Command::Done(_) => unreachable!("above"),
            Command::CapsetInfo { index } => {
                let (id, version, size) = if index == 0 { capset(library) } else { (0, 0, 0) };
                Ok(Ok((kind::OK_CAPSET_INFO, [id, version, size, 0].iter().flat_map(|w| w.to_le_bytes()).collect())))
            }
            Command::Capset { id, version } => {
                let (ours, max, size) = capset(library);
                if id != ours || version > max || size == 0 {
                    return Ok(parameter(format!("capability set {id} version {version}")));
                }
                let mut words = vec![0u64; size.div_ceil(8) as usize];
                unsafe { (library.capset)(id, version, words.as_mut_ptr().cast()) };
                let mut bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                bytes.truncate(size as usize);
                Ok(Ok((kind::OK_CAPSET, bytes)))
            }
            Command::CreateContext { capset, name } => {
                if context == 0 || known.is_some() {
                    return Ok(refuse(kind::ERR_INVALID_CONTEXT_ID, "context 0, or one there already"));
                }
                if self.contexts.len() >= MAX_CONTEXTS {
                    return Ok(refuse(cmd::ERR_OUT_OF_MEMORY, format!("{MAX_CONTEXTS} contexts already")));
                }
                if capset != 0 && capset != CAPSET {
                    return Ok(parameter(format!("capability set {capset}")));
                }
                if capset == CAPSET {
                    let made = unsafe { (library.create_context)(context, capset, name.len() as u32, name.as_ptr().cast()) };
                    if made != 0 {
                        return Ok(refuse(cmd::ERR_UNSPEC, format!("the library made no context: {made}")));
                    }
                }
                self.contexts.insert(context, if capset == CAPSET { Context::Venus } else { Context::Ours });
                ok
            }
            Command::DestroyContext => {
                match self.contexts.remove(&context) {
                    None => return no_context(),
                    Some(Context::Ours) => {}
                    Some(_) => {
                        unsafe { (library.destroy_context)(context) };
                        // Its fences are never told now.
                        let mut left: Vec<u64> = self.fences.iter().filter(|(_, f)| f.context == context).map(|(&n, _)| n).collect();
                        left.sort_unstable();
                        for f in left.iter().filter_map(|n| self.fences.remove(n)) {
                            (f.answer)(f.reply);
                        }
                    }
                }
                ok
            }
            Command::Attach { resource } | Command::Detach { resource } => {
                let Some(known) = known else { return no_context() };
                if let Err(e) = self.blob(resource) {
                    return Ok(Err(e));
                }
                if known == Context::Venus {
                    let call = if matches!(command, Command::Attach { .. }) { library.attach } else { library.detach };
                    unsafe { call(context as c_int, resource as c_int) };
                }
                ok
            }
            Command::Submit { words, len } => {
                if known != Some(Context::Venus) {
                    return no_context();
                }
                let sent = if len == 0 { 0 } else { unsafe { (library.submit)(words.as_ptr().cast(), context as c_int, (len / 4) as c_int) } };
                if sent != 0 {
                    self.contexts.insert(context, Context::Dead);
                    return Ok(refuse(cmd::ERR_UNSPEC, format!("{len} bytes not taken: {sent}")));
                }
                ok
            }
            Command::CreateBlob { resource, flags, id, size } => {
                if known != Some(Context::Venus) {
                    return no_context();
                }
                let args = BlobArgs { resource, context, mem: HOST3D, flags, id, size, iovecs: std::ptr::null(), num_iovs: 0 };
                let made = unsafe { (library.create_blob)(&args) };
                if made != 0 {
                    return Ok(refuse(cmd::ERR_UNSPEC, format!("no blob {resource} of memory {id:#x}, {size:#x} bytes: {made}")));
                }
                self.blobs.insert(resource, Blob { flags, size, mapped: None });
                ok
            }
            Command::Map { resource, offset } => Ok(self.map(library, resource, offset)),
            Command::Unmap { resource } => {
                let at = match self.blob(resource) {
                    Ok(blob) => blob.mapped,
                    Err(e) => return Ok(Err(e)),
                };
                let Some(offset) = at else { return Ok(parameter(format!("blob {resource} is not mapped"))) };
                self.place.unmap(offset)?;
                self.blobs.get_mut(&resource).unwrap().mapped = None;
                ok
            }
            Command::Unref { resource } => {
                let at = match self.blob(resource) {
                    Ok(blob) => blob.mapped,
                    Err(e) => return Ok(Err(e)),
                };
                if let Some(offset) = at {
                    self.place.unmap(offset)?;
                }
                self.blobs.remove(&resource);
                unsafe { (library.unref)(resource) };
                ok
            }
        }
    }
    fn map(&mut self, library: &Library, resource: u32, offset: u64) -> Outcome<(u32, Vec<u8>)> {
        let place = self.place;
        let blob = self.blob(resource)?;
        if blob.flags & MAPPABLE == 0 || blob.mapped.is_some() {
            return parameter(format!("blob {resource} is mapped already, or was not made to be"));
        }
        let (mut info, mut kind, mut fd) = (0, 0, -1);
        // SAFETY: as `command`; the descriptor is a new one, ours.
        let (exported, fd) = unsafe {
            let exported = (library.export_blob)(resource, &mut kind, &mut fd);
            (exported, (exported == 0 && fd >= 0).then(|| OwnedFd::from_raw_fd(fd)))
        };
        let Some(fd) = fd else {
            return refuse(cmd::ERR_UNSPEC, format!("blob {resource} has no descriptor: {exported}"));
        };
        if kind != FD_SHM {
            return refuse(cmd::ERR_UNSPEC, format!("blob {resource}: descriptor type {kind}, not shared memory"));
        }
        // SAFETY: as `command`.
        if unsafe { (library.map_info)(resource, &mut info) } != 0 {
            return refuse(cmd::ERR_UNSPEC, format!("blob {resource} has no caching type"));
        }
        // (The object is as long as the blob, up to the Mac's next page: checked there.)
        let memory = LiveMemory::from_fd(fd, blob.size).map_err(|e| Refusal(cmd::ERR_UNSPEC, e))?;
        if let Err(e) = place.map(offset, blob.size, memory) {
            let kind = match e {
                MapError::BadRange | MapError::Overlap => cmd::ERR_INVALID_PARAMETER,
                MapError::TableFull | MapError::PoolFull => cmd::ERR_OUT_OF_MEMORY,
                MapError::Host(_) => cmd::ERR_UNSPEC,
            };
            return refuse(kind, format!("blob {resource}, {:#x} bytes at {offset:#x}: {e:?}", blob.size));
        }
        blob.mapped = Some(offset);
        Ok((kind::OK_MAP_INFO, [info & 0xf, 0].iter().flat_map(|w: &u32| w.to_le_bytes()).collect()))
    }
}
/// The Venus capability set's number, greatest version and size; no size if the library has none (or one too large).
fn capset(library: &Library) -> (u32, u32, u32) {
    let (mut version, mut size) = (0, 0);
    // SAFETY: as `Thread::command`.
    unsafe { (library.capset_info)(CAPSET, &mut version, &mut size) };
    (CAPSET, version, if size > MAX_CAPSET { 0 } else { size })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc::{Receiver, channel};

    const WINDOW: u64 = 1 << 30;
    fn request(kind: u32, context: u32, body: &[u32]) -> Vec<u8> {
        let mut b: Vec<u8> = [kind, 0, 0, 0, context, 0].iter().chain(body).flat_map(|w| w.to_le_bytes()).collect();
        b.resize(b.len().max(HDR), 0);
        b
    }
    /// `b` with a fence on `ring`.
    fn fenced(mut b: Vec<u8>, ring: u8, id: u64) -> Vec<u8> {
        b[4] = (cmd::FLAG_FENCE | FLAG_RING) as u8;
        b[8..16].copy_from_slice(&id.to_le_bytes());
        b[20] = ring;
        b
    }
    fn blob(context: u32, resource: u32, size: u32) -> Vec<u8> {
        request(kind::CREATE_BLOB, context, &[resource, HOST3D, MAPPABLE, 0, 0, 0, size, 0])
    }

    #[test]
    fn a_guest_s_numbers_are_bounded() {
        let error = |b: &[u8]| parse(b, WINDOW).unwrap().unwrap_err().0;
        assert!(parse(&request(cmd::GET_DISPLAY_INFO, 0, &[]), WINDOW).is_none(), "2D");
        assert_eq!(error(&request(0x0204, 1, &[0; 12])), cmd::ERR_UNSPEC, "virgl's RESOURCE_CREATE_3D");
        for kind in [0x0108, 0x0109, 0x010c, 0x0200, 0x0202, 0x0203, 0x0207, 0x0208, 0x0209] {
            assert_eq!(error(&request(kind, 1, &[1])), cmd::ERR_INVALID_PARAMETER, "{kind:#x} cut short");
        }
        // SUBMIT_3D: size, padding, bytes. No bytes is legal; more than were sent, or half a word, is not.
        let submit = |body: &[u32]| parse(&request(kind::SUBMIT, 1, body), WINDOW).unwrap();
        assert_eq!(submit(&[0, 0]), Ok(Command::Submit { words: vec![], len: 0 }));
        assert_eq!(submit(&[12, 0, 1, 2, 3]), Ok(Command::Submit { words: vec![1 | 2 << 32, 3], len: 12 }));
        for size in [13, 10, 16, u32::MAX, u32::MAX - 3] {
            assert!(submit(&[size, 0, 1, 2, 3]).is_err(), "{size}");
        }
        assert!(parse(&blob(1, 7, 4096), WINDOW).unwrap().is_ok());
        let create = |body: [u32; 8]| parse(&request(kind::CREATE_BLOB, 1, &body), WINDOW).unwrap();
        for (body, why) in [
            ([0, 2, 1, 0, 0, 0, 4096, 0], "resource 0"),
            ([7, 1, 1, 0, 0, 0, 4096, 0], "the guest's memory"),
            ([7, 3, 1, 0, 0, 0, 4096, 0], "both"),
            ([7, 2, 8, 0, 0, 0, 4096, 0], "a flag there is not"),
            ([7, 2, 1, 1, 0, 0, 4096, 0], "guest pages"),
            ([7, 2, 1, 0, 0, 0, 0, 0], "no size"),
            ([7, 2, 1, 0, 0, 0, 4097, 0], "part of a page"),
            ([7, 2, 1, 0, 0, 0, 4096, 1], "longer than the window"),
        ] {
            assert!(create(body).is_err(), "{why}");
        }
        let map = |offset: u64| parse(&request(kind::MAP_BLOB, 0, &[7, 0, offset as u32, (offset >> 32) as u32]), WINDOW).unwrap();
        assert_eq!(map(4096), Ok(Command::Map { resource: 7, offset: 4096 }));
        assert!(map(1).is_err() && map(WINDOW).is_err() && map(u64::MAX - 4095).is_err());
        let context = |len: u32, init: u32| {
            let mut body = vec![len, init];
            body.extend([0x6161_6161; 16]);
            parse(&request(kind::CTX_CREATE, 1, &body), WINDOW).unwrap()
        };
        assert_eq!(context(3, 4), Ok(Command::CreateContext { capset: 4, name: b"aaa".into() }));
        assert!(context(65, 4).is_err() && context(3, 0x104).is_err());
    }

    /// Keeps what is mapped, by offset.
    #[derive(Default)]
    struct Kept(RefCell<HashMap<u64, LiveMemory>>);
    impl Place for Kept {
        fn map(&self, offset: u64, _: u64, memory: LiveMemory) -> Result<(), MapError> {
            self.0.borrow_mut().insert(offset, memory);
            Ok(())
        }
        fn unmap(&self, offset: u64) -> Result<(), End> {
            assert!(self.0.borrow_mut().remove(&offset).is_some());
            Ok(())
        }
        fn clear(&self) -> Result<(), End> {
            self.0.borrow_mut().clear();
            Ok(())
        }
    }
    /// The real library and render server, without a VM: `cargo test -- --ignored` with the renderer's folder in the file
    /// `target/venus-folder`.
    #[test]
    #[ignore = "a lab check of the prototype: needs a renderer, which the framework does not build yet"]
    fn the_real_library_answers() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/venus-folder");
        let folder = PathBuf::from(std::fs::read_to_string(file).unwrap().trim());
        let venus = Venus::new(&folder, "moltenvk", WINDOW, true).unwrap();
        let v = venus.clone();
        let thread = std::thread::spawn(move || v.serve(&Kept::default(), &AtomicBool::new(false)));
        let send = |b: Vec<u8>| -> Receiver<Vec<u8>> {
            let (tx, rx) = channel();
            let command = match parse(&b, WINDOW) {
                Some(c) => c.unwrap(),
                None => Command::Unref { resource: u32_at(&b, HDR) },
            };
            venus.submit(&b, command, Box::new(move |r| drop(tx.send(r))));
            rx
        };
        let wait = |rx: &Receiver<Vec<u8>>| rx.recv_timeout(Duration::from_secs(20)).expect("an answer");
        let kind = |b: Vec<u8>| u32_at(&wait(&send(b)), 0);
        let mut create = vec![4, CAPSET];
        create.extend([0x7473_6574; 16]);
        let submit = || request(super::kind::SUBMIT, 1, &[0, 0]);
        for round in 0..3 {
            let info = wait(&send(request(super::kind::GET_CAPSET_INFO, 0, &[0, 0])));
            assert_eq!([0, 24, 28, 32].map(|at| u32_at(&info, at)), [super::kind::OK_CAPSET_INFO, CAPSET, 0, 160]);
            let capset = wait(&send(request(super::kind::GET_CAPSET, 0, &[CAPSET, 0])));
            assert_eq!((u32_at(&capset, 0), capset.len(), u32_at(&capset, 24)), (super::kind::OK_CAPSET, 184, 1), "wire format 1");
            assert_eq!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
            // A blob first, so the worker has its driver.
            assert_eq!(kind(blob(1, 7, 0x21000)), cmd::OK_NODATA);
            let map = wait(&send(request(super::kind::MAP_BLOB, 0, &[7, 0, 0x5000, 0])));
            assert_eq!((u32_at(&map, 0), u32_at(&map, 24)), (super::kind::OK_MAP_INFO, 1));
            assert_eq!(kind(request(super::kind::CTX_ATTACH, 1, &[7, 0])), cmd::OK_NODATA);
            // A fence on ring 0 comes; one on a ring without a queue does not, and holds nothing else up.
            let never = send(fenced(submit(), 5, 1 << 40));
            let reached = wait(&send(fenced(submit(), 0, 0x1_0000_0001)));
            assert_eq!([0, 4, 8, 12, 16, 20].map(|at| u32_at(&reached, at)), [cmd::OK_NODATA, 3, 1, 1, 1, 0]);
            assert_eq!(kind(fenced(submit(), 64, 1)), cmd::ERR_UNSPEC, "no such ring");
            assert!(never.try_recv().is_err());
            match round {
                // Its context's end answers it.
                0 => {
                    assert_eq!(kind(request(super::kind::UNMAP_BLOB, 0, &[7, 0])), cmd::OK_NODATA);
                    assert_eq!(kind(request(cmd::RESOURCE_UNREF, 0, &[7, 0])), cmd::OK_NODATA);
                    assert_eq!(kind(request(super::kind::CTX_DESTROY, 1, &[])), cmd::OK_NODATA);
                    assert_eq!(u32_at(&wait(&never), 0), cmd::OK_NODATA);
                }
                // A reset drops it, and everything can be made again under the same numbers.
                1 => {}
                // The render server and its worker die: errors, not a hang.
                _ => {
                    venus.kill_server();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while kind(blob(1, 8, 4096)) == cmd::OK_NODATA {
                        assert!(Instant::now() < deadline);
                    }
                    assert_eq!(kind(request(super::kind::CTX_DESTROY, 1, &[])), cmd::OK_NODATA);
                    assert_ne!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
                }
            }
            venus.reset();
        }
        venus.stop();
        thread.join().unwrap().unwrap();
    }
}
