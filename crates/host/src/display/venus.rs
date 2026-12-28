//! 3D for the virtio-gpu display (`display.acceleration`): Vulkan programs in the guest draw on the Mac's GPU
//! through Mesa's Venus driver, virglrenderer's render server and a Vulkan driver for the Mac; Direct3D programs in Windows through
//! the Neptune driver, the same server and DXMT or D3DMetal. `engine.renderer` names the folder that holds the Mac's half:
//! `lib/libvirglrenderer.dylib` (loaded here, never linked), `libexec/virgl_render_server` and the drivers.
//!
//! **What the guest may use.** Venus and Neptune are a capability set each. The guest is told of those the launch enables and of no
//! other; one that is off gets no answer to GET_CAPSET and no context, before the library is asked ([`Venus::capsets`]).
//!
//! **Threads.** The virtio owner thread parses and checks a 3D command ([`parse`]) and queues it ([`Venus::submit`]); the
//! thread in [`Venus::run`] alone calls the library and alone maps and unmaps the memory window, and answers through the
//! command's [`Answer`]. The library's own threads call [`fence_done`], which only records the fence and wakes that thread.
//! So commands run in the queue's order, and only a fence, a slow library call or an unmap's pause delays a reply.
//!
//! **Fences.** A fenced command on a ring (`FLAG_INFO_RING_IDX`) is answered when the library says that ring reached it. One
//! without a ring is on the device's own timeline, which holds no GPU work here (every context has rings of its own), so it is answered
//! once the command, and with the queue's order every one before it, was carried out. A fenced 2D command waits for the
//! 3D commands before it the same way ([`Venus::after_queued`]).
//!
//! The library never tells of a fence on a ring the guest bound to no Vulkan queue, nor of one open when its context goes: the first
//! is answered with an error after [`FENCE_LIMIT`], the second with its context.
//!
//! **Failure.** The render server is another process, and one more per context. When one dies, library calls fail and each command
//! gets an error reply; the VM goes on. A context whose process died takes nothing more until the guest destroys it. When a context
//! cannot be made, or a call outlasts [`CALL_LIMIT`] (a guest can make its worker wait for ever, and the call with it: a watchdog
//! then kills the server), the thread starts the library anew, and every context there was is dead. The guest's numbers are bounded
//! before the library sees them.
//!
//! **The screen.** A framebuffer over a blob is copied to the present object by the 3D thread ([`Screen::show`]), from a view of
//! the blob of our own, at the guest's flush: after the commands before it, and so before the blob's unref. Nothing here waits for
//! the GPU: no command says which work a picture needs, and Linux sends the flush without a fence. The guest program must wait
//! before it flips; Mesa's swapchains do.
//!
//! **Reset and end.** A device reset arrives in a vCPU's exit: [`Venus::reset`] drops what is queued and kills the render server,
//! so that no library call goes on waiting for it, and leaves the rest to the thread, which empties the window and starts the
//! library and a server anew before it takes a later command. The end of a run ([`Venus::stop`]) kills the server too. A process of
//! the renderer's that the kill does not end (one that left the server's group, or hangs in the kernel) can keep a call waiting: the
//! run then ends with an error, and the process without that call ([`or_exit`]).
use super::renderer::Direct3d;
use super::virtio_gpu::{CURSOR_BYTES, FLAG_RING, HDR, Screen, Show, cmd, reply, u32_at, u64_at};
use crate::execution::io::{Drops, Revoked};
use crate::pci::live::{LiveMemory, MapError, Vm, Window};
use natemu_abi::execution::cache::MAX_LIVE;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The capability sets of Venus (virtio 1.2 §5.7.6.8's numbering goes on in Linux's `virtio_gpu.h`) and Neptune (virglrenderer's).
pub const VENUS: u32 = 4;
pub const NEPTUNE: u32 = 7;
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
/// A context is a process of the render server's, and a few descriptors of ours; a blob is one descriptor. All blobs together are at
/// most as large as the window, which must hold every one the guest maps.
const MAX_CONTEXTS: usize = 64;
pub(crate) const MAX_BLOBS: usize = 4096;
// A guest may map every blob it has.
const _: () = assert!(MAX_BLOBS <= MAX_LIVE);
/// The descriptors a run with 3D needs: these and some for everything else, twice over, since the compile cache may keep half.
const DESCRIPTORS: libc::rlim_t = 2 * (MAX_BLOBS + 8 * MAX_CONTEXTS + 512) as libc::rlim_t;
// All that macOS gives a process on a Mac with 8 GB (`kern.maxfilesperproc`): with more blobs 3D would not start there.
const _: () = assert!(DESCRIPTORS <= 10240);
/// virglrenderer's timelines per context.
const MAX_RINGS: u32 = 64;
const MAX_CAPSET: u32 = 4096;
/// `VIRTIO_GPU_BLOB_MEM_HOST3D`, `VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE` and every flag there is.
const HOST3D: u32 = 2;
const MAPPABLE: u32 = 1;
const BLOB_FLAGS: u32 = 7;
/// How long one try to park the vCPUs for an unmap lasts; it is repeated until they park or the run ends.
const PARK: Duration = Duration::from_secs(4);
/// How long one library call may take. A blob waits for its context's earlier commands, among them shader compiles, for which the
/// driver has no limit of its own and one large pipeline takes seconds, on a loaded Mac tens of them: tripping early would end
/// every 3D program for one that is only slow, tripping late only makes them wait longer for a stuck one.
const CALL_LIMIT: Duration = Duration::from_secs(60);
/// How long a reply waits for its fence. Longer than any GPU work the Mac lets run.
const FENCE_LIMIT: Duration = Duration::from_secs(60);
/// How long a library call may go on once the render server is killed. Only a renderer process that is still there keeps it.
const KILL_LIMIT: Duration = Duration::from_secs(20);
/// Commands taken and not yet answered: as many as both queues hold. A guest that resets a queue while its commands wait, and
/// fills it again, gets no more than one that does not.
const MAX_UNANSWERED: usize = 256 + 16;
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
    /// `len` bytes of the context's commands, in 8-byte words (the library wants them aligned).
    Submit { words: Vec<u64>, len: usize },
    CreateBlob { resource: u32, flags: u32, id: u64, size: u64 },
    Map { resource: u32, offset: u64 },
    Unmap { resource: u32 },
    Unref { resource: u32 },
    /// A flush of a blob the scanout shows.
    Show { resource: u32, show: Show },
    /// The image of the screen's cursor `number`, which a blob holds.
    Cursor { resource: u32, number: u64 },
    /// A 2D command already carried out, with its reply ([`Venus::after_queued`]).
    Done(Vec<u8>),
}
/// Why a command is refused: the error reply's type, and what the log says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(u32, String);
impl Refusal {
    pub fn new(kind: u32, why: String) -> Refusal {
        Refusal(kind, why)
    }
}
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
                    format!("engine.renderer: {what} {}: {text}: build it again with tools/workspace config graphics.enabled=true, or remove engine.renderer", path.display())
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
/// `virgl_renderer_init`'s flags: fences told from a thread of the library's (THREAD_SYNC, ASYNC_FENCE_CB), no OpenGL (NO_VIRGL), in
/// the render server (RENDER_SERVER); and one for each capability set the launch enables.
const INIT_FLAGS: c_int = 1 << 1 | 1 << 8 | 1 << 7 | 1 << 9;
const INIT_VENUS: c_int = 1 << 6;
const INIT_NEPTUNE: c_int = 1 << 15;
/// `VIRGL_RENDERER_BLOB_FD_TYPE_SHM`.
const FD_SHM: u32 = 3;

struct Job {
    /// This job's number: what a blob it creates is known by in [`Queue::blobs`], as its resource ID may be used again.
    number: u64,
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
    /// The last job's number; never starts over.
    last: u64,
    /// A reset the thread has not done yet; the jobs all came after it.
    reset: bool,
    /// The library has been given a command since it started: a reset has something to undo.
    used: bool,
    stop: bool,
    /// The blob resources there are or will be once the queue is empty: the job that creates each, and its size.
    blobs: HashMap<u32, (u64, u64)>,
    /// Each command not yet answered holds one; a device reset starts a new count.
    unanswered: Arc<()>,
}

/// The library call the 3D thread is in.
#[derive(Default)]
struct Call {
    since: Option<Instant>,
    /// It took too long, and the watchdog killed the render server; or a context could not be made. The library starts anew.
    failed: bool,
    /// Nor did it end after that: the run is over.
    lost: bool,
}

/// The 3D half of a virtio-gpu display.
pub struct Venus {
    library: Library,
    found: super::renderer::Renderer,
    /// The capability sets the guest may use, in the order it is told of them.
    capsets: Vec<u32>,
    /// The memory window's length.
    window: u64,
    /// `debug.display.venus_log`: a line for each command.
    log: bool,
    queue: Mutex<Queue>,
    bell: Condvar,
    /// The render server's process ID, until it is waited for.
    server: Mutex<Option<libc::pid_t>>,
    refusals: AtomicU64,
    /// The refusals that had their line without `venus_log`: command and error, at most [`MAX_REFUSALS`].
    refused: Mutex<Vec<(u32, u32)>>,
    call: Mutex<Call>,
    /// [`CALL_LIMIT`], [`FENCE_LIMIT`] and [`KILL_LIMIT`], but for tests.
    limits: (Duration, Duration, Duration),
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Venus {
    /// Loads the library of the renderer that [`super::renderer::find`] found, for a window of `window` bytes.
    pub fn new(found: super::renderer::Renderer, window: u64, log: bool) -> crate::Result<Arc<Venus>> {
        let library = Library::load(&found.folder.join("lib/libvirglrenderer.dylib"))?;
        raise_descriptors()?;
        let venus = Self::with(library, found, window, log);
        // The library fills in Neptune's capability set in this process, from the variables its workers get: ours, and no others.
        // SAFETY: the C library's lock is over every getenv and setenv of the process, and natemu keeps no pointer to a value.
        unsafe {
            std::env::vars_os().filter(|(k, _)| k.as_encoded_bytes().starts_with(b"NPT_")).for_each(|(k, _)| std::env::remove_var(k));
            venus.variables().into_iter().filter(|(k, _)| k.starts_with("NPT_")).for_each(|(k, v)| std::env::set_var(k, v));
        }
        Ok(Arc::new(venus))
    }
    fn with(library: Library, found: super::renderer::Renderer, window: u64, log: bool) -> Venus {
        let capsets = found.driver.map(|_| VENUS).into_iter().chain(found.direct3d.map(|_| NEPTUNE)).collect();
        Venus {
            library,
            found,
            capsets,
            window,
            log,
            queue: Mutex::default(),
            bell: Condvar::new(),
            server: Mutex::new(None),
            refusals: AtomicU64::new(0),
            refused: Mutex::default(),
            call: Mutex::default(),
            limits: (CALL_LIMIT, FENCE_LIMIT, KILL_LIMIT),
        }
    }
    pub fn window(&self) -> u64 {
        self.window
    }
    pub fn capsets(&self) -> &[u32] {
        &self.capsets
    }
    /// Whether `resource` is a blob, as the queued commands leave it.
    pub fn is_blob(&self, resource: u32) -> bool {
        self.blob_size(resource).is_some()
    }
    pub fn blob_size(&self, resource: u32) -> Option<u64> {
        lock(&self.queue).blobs.get(&resource).map(|b| b.1)
    }
    /// Queues a command of the owner thread's; `header` is the request's.
    pub fn submit(&self, header: &[u8], command: Command, answer: Answer) {
        let mut q = lock(&self.queue);
        q.last += 1;
        let number = q.last;
        let new = match command {
            _ if Arc::strong_count(&q.unanswered) > MAX_UNANSWERED => {
                Some(Refusal(cmd::ERR_OUT_OF_MEMORY, format!("{MAX_UNANSWERED} commands wait already")))
            }
            Command::CreateBlob { resource, .. } if q.blobs.len() >= MAX_BLOBS => {
                Some(Refusal(cmd::ERR_OUT_OF_MEMORY, format!("resource {resource}: {MAX_BLOBS} blobs already")))
            }
            Command::CreateBlob { resource, .. } if q.blobs.contains_key(&resource) => {
                Some(Refusal(cmd::ERR_INVALID_RESOURCE_ID, format!("resource {resource} is there already")))
            }
            Command::CreateBlob { resource, size, .. } => {
                q.blobs.insert(resource, (number, size));
                None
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
        let one = q.unanswered.clone();
        // (First, as the guest may send another as soon as it has the answer.)
        let answer = Box::new(move |r| {
            drop(one);
            answer(r)
        });
        let job = Job { number, header: header[..HDR].try_into().unwrap(), command, answer };
        q.jobs.push_back(job);
        self.bell.notify_one();
    }
    /// Whether a fenced command that is done must still wait for queued ones ([`Command::Done`]).
    pub fn after_queued(&self) -> bool {
        let q = lock(&self.queue);
        q.working || !q.jobs.is_empty()
    }
    /// The error reply for a refused command, and its line in the log. Without `venus_log` a command refused with the same error
    /// again has no second line: Windows' drivers repeat some in normal use (a fence as an empty SUBMIT_3D of context 0).
    pub fn refused(&self, header: &[u8], Refusal(kind, why): &Refusal) -> Vec<u8> {
        // Windows' driver ends contexts, mappings and attachments that are not there, in normal use.
        let ends_nothing = [
            (kind::CTX_DESTROY, kind::ERR_INVALID_CONTEXT_ID),
            (kind::UNMAP_BLOB, cmd::ERR_INVALID_RESOURCE_ID),
            (kind::CTX_DETACH, cmd::ERR_INVALID_RESOURCE_ID),
        ];
        if !self.log && ends_nothing.contains(&(u32_at(header, 0), *kind)) {
            return answer_header(header, *kind);
        }
        if !self.log {
            let (mut seen, this) = (lock(&self.refused), (u32_at(header, 0), *kind));
            if seen.contains(&this) {
                return answer_header(header, *kind);
            }
            if seen.len() < MAX_REFUSALS as usize {
                seen.push(this);
            }
        }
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
        let next = Queue { last: q.last, working: q.working, reset: q.reset | q.used, used: q.used, stop: q.stop, ..Queue::default() };
        let old = std::mem::replace(&mut *q, next);
        if old.used {
            // Under the queue's lock, so that the thread, which takes the reset there, cannot have started another server yet.
            self.kill_server();
        }
        drop(q);
        drop(old);
        self.bell.notify_one();
    }
    /// The run is ending: nothing more is answered, and no library call goes on waiting for the render server.
    pub fn stop(&self) {
        let mut q = lock(&self.queue);
        q.stop = true;
        self.kill_server();
        drop(q);
        self.bell.notify_one();
    }
    /// Kills the render server when a library call has lasted too long, until `done`; ends the run when that does not end the call.
    fn watch(&self, done: &AtomicBool, cancel: &AtomicBool) {
        while !done.load(SeqCst) {
            std::thread::park_timeout((self.limits.0 / 8).min(Duration::from_secs(1)));
            // Held over the kill: the call cannot end, and another server start, in between.
            let mut call = lock(&self.call);
            if !call.failed && call.since.is_some_and(|t| t.elapsed() > self.limits.0) {
                call.failed = true;
                eprintln!("natemu: venus: the renderer has not answered for {:?}", self.limits.0);
                self.kill_server();
            } else if !call.lost && call.since.is_some_and(|t| t.elapsed() > self.limits.0 + self.limits.2) {
                call.lost = true;
                eprintln!("natemu: venus: a renderer process does not end: the run is over");
                crate::owners::cancel_owners(cancel);
            }
        }
    }
    /// (Takes the server's lock alone, which nothing holds while it takes another.) The server leads a process group of its own, which
    /// its workers are in: all of it goes, and the server also if it left the group.
    fn kill_server(&self) {
        if let Some(server) = *lock(&self.server) {
            // SAFETY: signals to a child not yet waited for, and to its group.
            unsafe {
                libc::kill(-server, libc::SIGKILL);
                libc::kill(server, libc::SIGKILL);
            }
        }
    }
    /// What the render server and its workers read from their environment. An inherited variable never takes the place of one of these.
    fn variables(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let mut own = vec![("RENDER_SERVER_EXEC_PATH", self.found.server().into())];
        // DXMT and MoltenVK write a line for each thing an application does that they note; errors only, unless the log is asked for.
        if self.log {
            own.push(("VIRGL_LOG_LEVEL", "debug".into()));
        } else {
            own.extend([("DXMT_LOG_LEVEL", "error".into()), ("MVK_CONFIG_LOG_LEVEL", "1".into())]);
        }
        if let Some(driver) = self.found.driver {
            let driver = self.found.folder.join("drivers").join(driver);
            own.extend([
                ("VK_DRIVER_FILES", driver.join("icd.json").into()),
                ("DYLD_LIBRARY_PATH", driver.into()),
                ("DYLD_FRAMEWORK_PATH", self.found.folder.join("frameworks").into()),
            ]);
        }
        if let Some(direct3d) = self.found.direct3d {
            let library = self.found.folder.join(direct3d.library());
            own.push(("NPT_BACKEND", direct3d.name().into()));
            own.extend(["NPT_D3D11_LIBRARY_PATH", "NPT_DXGI_LIBRARY_PATH", "NPT_D3D12_LIBRARY_PATH"].map(|k| (k, library.clone().into())));
            own.extend(match direct3d {
                // DXMT has no Direct3D 12, and would write a log file into the current folder.
                Direct3d::Dxmt => [("NPT_CAPSET_D3D12", "0".into()), ("DXMT_LOG_PATH", "none".into())],
                // (Metal 3: D3DMetal passed more of its connector's tests with it than with Metal 4.)
                Direct3d::D3dMetal => [("NPT_CAPSET_D3D12", "1".into()), ("D3DM_MTL4", "0".into())],
            });
        }
        own
    }
    /// Starts the render server on one end of a socket pair; the other end. Only the child gets the variables it and its workers
    /// read, and of our descriptors only its socket and standard error (standard output may be the guest's console).
    fn start_server(&self) -> crate::Result<OwnedFd> {
        unsafe extern "C" {
            fn posix_spawn_file_actions_addinherit_np(actions: *mut libc::posix_spawn_file_actions_t, fd: c_int) -> c_int;
        }
        let text = |s: &std::ffi::OsStr| CString::new(s.as_encoded_bytes()).map_err(|e| e.to_string());
        let program = self.found.server();
        let own = self.variables();
        let mut env = Vec::new();
        // (VIRGL_DISABLE_MT turns the fence callbacks off.)
        let inherited = std::env::vars_os().filter(|(k, _)| k != "VIRGL_DISABLE_MT" && own.iter().all(|o| k != o.0));
        for (k, v) in inherited.chain(own.iter().map(|(k, v)| (k.into(), v.clone()))) {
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
    pub fn run(&self, vm: Vm, window: &Window, irqs: &crate::irq::Irqs, screen: &Screen, cancel: &AtomicBool) -> crate::Result<()> {
        self.serve(&Live { vm, window, irqs, screen, cancel }, cancel)
    }
    fn serve(&self, place: &dyn Place, cancel: &AtomicBool) -> crate::Result<()> {
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let watchdog = scope.spawn(|| self.watch(&done, cancel));
            /// Ends the watchdog, however the thread ends.
            struct Off<'a>(&'a AtomicBool, &'a std::thread::Thread);
            impl Drop for Off<'_> {
                fn drop(&mut self) {
                    self.0.store(true, SeqCst);
                    self.1.unpark();
                }
            }
            let _off = Off(&done, watchdog.thread());
            let renderer = match Renderer::start(self) {
                Ok(renderer) => Some(renderer),
                Err(_) if lock(&self.queue).stop => return Ok(()),
                Err(e) => return Err(e),
            };
            let thread = Thread { venus: self, renderer, place, cancel, contexts: HashMap::new(), blobs: HashMap::new(), fences: BTreeMap::new(), last: 0 };
            match thread.serve() {
                Err(End::Failed(e)) => Err(format!("venus: {e}")),
                _ if lock(&self.call).lost => Err("venus: a renderer process did not end".into()),
                _ => Ok(()),
            }
        })
    }
}
/// Waits until the 3D thread has `finished` after [`Venus::stop`], as the last of the run's threads. If a renderer process keeps it
/// ([`KILL_LIMIT`]), nothing can end it: the process exits without it.
pub(crate) fn or_exit(limit: Option<Duration>, finished: impl Fn() -> bool) {
    let end = Instant::now() + limit.unwrap_or(KILL_LIMIT);
    while !finished() {
        if Instant::now() > end {
            eprintln!("natemu: venus: a renderer process does not end: natemu exits without it");
            crate::linux::restore_terminal();
            // SAFETY: ends the process; not `exit`, whose handlers would run beside the thread.
            unsafe { libc::_exit(1) };
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
/// Raises the process's descriptor limit to [`DESCRIPTORS`], or says that it cannot.
fn raise_descriptors() -> crate::Result<()> {
    // SAFETY: plain numbers in a local.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur >= DESCRIPTORS {
            return Ok(());
        }
        limit.rlim_cur = DESCRIPTORS;
        if limit.rlim_max < DESCRIPTORS || libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
            return Err(format!("display.acceleration: needs {DESCRIPTORS} file descriptors (ulimit -n)"));
        }
    }
    Ok(())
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
            let sets = venus.capsets.iter().fold(0, |flags, &set| flags | if set == VENUS { INIT_VENUS } else { INIT_NEPTUNE });
            (venus.library.init)(cookie, INIT_FLAGS | sets, &CALLBACKS)
        };
        if started == 0 { Ok(renderer) } else { Err(format!("display.acceleration: virgl_renderer_init: {started}")) }
    }
}
impl Drop for Renderer<'_> {
    fn drop(&mut self) {
        self.0.kill_server();
        // SAFETY: on the thread that initialized it (after a failed start, it does nothing). It joins the fence threads.
        unsafe { (self.0.library.cleanup)(std::ptr::null_mut()) };
        // (Not waited for under the lock, which a vCPU's reset takes.)
        let server = lock(&self.0.server).take();
        if let Some(pid) = server {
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
    /// Keeps the VM from ending while every vCPU is halted. (A command not yet answered does so by itself.)
    fn busy(&self) -> Option<crate::irq::Busy>;
    fn screen(&self) -> Option<&Screen>;
}
/// The running VM's window.
struct Live<'a> {
    vm: Vm<'a>,
    window: &'a Window,
    irqs: &'a crate::irq::Irqs,
    screen: &'a Screen,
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
    fn busy(&self) -> Option<crate::irq::Busy> {
        Some(self.irqs.busy())
    }
    fn screen(&self) -> Option<&Screen> {
        Some(self.screen)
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
        cmd::RESOURCE_FLUSH => "RESOURCE_FLUSH",
        cmd::SET_SCANOUT_BLOB => "SET_SCANOUT_BLOB",
        cmd::UPDATE_CURSOR => "UPDATE_CURSOR",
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
    /// Our own view of it, once the screen showed it: it need not be mapped, and its context may be gone.
    seen: Option<LiveMemory>,
}
/// A reply on a ring, waiting for its fence, or only for its turn behind the ring's earlier ones: Linux takes a fence's reply for
/// all before it on the ring.
struct Fence {
    context: u32,
    ring: u32,
    since: Instant,
    /// The library has no fence for it.
    ready: bool,
    reply: Vec<u8>,
    answer: Answer,
}
/// A context: the library's, working or with its process dead, or only ours (Linux makes one of no capability set for each
/// program that opens a 2D buffer, which the library refuses).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Context {
    Works,
    Dead,
    Ours,
}
/// Why the thread ends: the run is over, or the VM cannot go on.
enum End {
    Stopped,
    Failed(String),
}
/// The 3D thread's state.
struct Thread<'a> {
    venus: &'a Venus,
    /// `None`: it did not start again after a reset or a failure.
    renderer: Option<Renderer<'a>>,
    place: &'a dyn Place,
    cancel: &'a AtomicBool,
    contexts: HashMap<u32, Context>,
    blobs: HashMap<u32, Blob>,
    /// The replies waiting for a fence, by our own number: the guest's need not be unique, and ours never start
    /// over, so a callback of an earlier library's names none.
    fences: BTreeMap<u64, Fence>,
    last: u64,
}
impl Thread<'_> {
    /// Serves the queue; what it leaves open when it returns, nobody waits for any more.
    fn serve(mut self) -> Result<(), End> {
        loop {
            let (retired, reset, job, _busy) = {
                let mut q = lock(&self.venus.queue);
                q.working = false;
                loop {
                    if q.stop || self.cancel.load(SeqCst) {
                        return Err(End::Stopped);
                    }
                    if q.reset || !q.retired.is_empty() || !q.jobs.is_empty() {
                        break;
                    }
                    let (guard, timeout) = self.venus.bell.wait_timeout(q, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner());
                    q = guard;
                    // (Rung for each of the above but `cancel`.)
                    if timeout.timed_out() && !self.fences.is_empty() {
                        break;
                    }
                }
                let reset = std::mem::take(&mut q.reset);
                let job = if reset { None } else { q.jobs.pop_front() };
                q.working = reset || job.is_some();
                q.used = !reset && (q.used || q.working);
                let busy = if q.working { self.place.busy() } else { None };
                (std::mem::take(&mut q.retired), reset, job, busy)
            };
            if reset {
                self.place.clear()?;
                self.blobs.clear();
                self.contexts.clear();
                self.fences.clear();
                self.start_anew();
                continue;
            }
            for fence in retired {
                self.reached(fence);
            }
            let limit = self.venus.limits.1;
            let late: Vec<u64> = self.fences.iter().filter(|(_, f)| f.since.elapsed() > limit).map(|(&n, _)| n).collect();
            for n in late {
                self.give_up(n, "its fence never came");
            }
            if let Some(job) = job {
                self.carry_out(job)?;
            }
            if lock(&self.venus.call).failed {
                eprintln!("natemu: venus: the renderer starts anew: every 3D context there was is lost");
                // The guest still has what it had, to give back: its contexts, dead, and its blobs, whose memory is ours too.
                self.contexts.values_mut().filter(|c| **c == Context::Works).for_each(|c| *c = Context::Dead);
                for n in self.fences.keys().copied().collect::<Vec<_>>() {
                    self.give_up(n, "the renderer failed");
                }
                self.start_anew();
            }
        }
    }
    fn start_anew(&mut self) {
        drop(self.renderer.take());
        lock(&self.venus.call).failed = false;
        // (Another reset or the end may kill this server too: the next turn sees that.)
        let started = Renderer::start(self.venus);
        self.renderer = started.map_err(|e| eprintln!("natemu: {e}: every 3D command fails until the next reset")).ok();
    }
    /// A call into the library, under the watchdog's eye; `None` if it is not started.
    fn call<T>(&self, call: impl FnOnce(&Library) -> T) -> Option<T> {
        let library = &self.renderer.as_ref()?.0.library;
        lock(&self.venus.call).since = Some(Instant::now());
        let result = call(library);
        lock(&self.venus.call).since = None;
        Some(result)
    }
    /// Answers `fence`, and those that waited only for their turn behind it.
    fn reached(&mut self, fence: u64) {
        let Some(f) = self.fences.remove(&fence) else { return };
        (f.answer)(f.reply);
        loop {
            let next = self.fences.iter().find(|(_, n)| (n.context, n.ring) == (f.context, f.ring));
            let Some((&n, _)) = next.filter(|(_, n)| n.ready) else { return };
            let f = self.fences.remove(&n).unwrap();
            (f.answer)(f.reply);
        }
    }
    /// Answers `fence` with an error, if it is still open.
    fn give_up(&mut self, fence: u64, why: &str) {
        if let Some(f) = self.fences.get_mut(&fence) {
            f.reply = self.venus.refused(&f.reply, &Refusal(cmd::ERR_UNSPEC, format!("{why} (ring {})", f.ring)));
            self.reached(fence);
        }
    }
    /// Carries out a command and answers it, now or at its fence.
    fn carry_out(&mut self, job: Job) -> Result<(), End> {
        let Job { number, header, command, answer } = job;
        let (context, flags) = (u32_at(&header, 16), u32_at(&header, 4));
        let began = Instant::now();
        let what = self.venus.log.then(|| match &command {
            Command::Submit { len, .. } => format!("{len} bytes"),
            Command::Done(_) => "2D".into(),
            other => format!("{other:x?}"),
        });
        let created = if let Command::CreateBlob { resource, .. } = command { Some(resource) } else { None };
        let mut reply = match self.command(context, command)? {
            Ok((kind, body)) => {
                let mut r = if kind == 0 { Vec::new() } else { answer_header(&header, kind) };
                r.extend(body);
                r
            }
            Err(refusal) => {
                // The blob the owner counted on is not there.
                let mut q = lock(&self.venus.queue);
                if let Some(resource) = created.filter(|r| q.blobs.get(r).is_some_and(|b| b.0 == number)) {
                    q.blobs.remove(&resource);
                }
                drop(q);
                self.venus.refused(&header, &refusal)
            }
        };
        let ring = u32::from(header[20]);
        let waits = flags & cmd::FLAG_FENCE != 0 && flags & FLAG_RING != 0;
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
            // A refused command's too: its reply must not overtake the ring's earlier ones.
            self.last += 1;
            let fence = self.last;
            let mut ready = true;
            if self.contexts.get(&context) == Some(&Context::Works) {
                // SAFETY: plain numbers, the ring one the library has.
                let made = if ring < MAX_RINGS { self.call(|l| unsafe { (l.create_fence)(context, 0, ring, fence) }) } else { None };
                ready = made != Some(0);
                if ready {
                    if made.is_some() {
                        self.contexts.insert(context, Context::Dead);
                    }
                    reply = self.venus.refused(&header, &Refusal(cmd::ERR_UNSPEC, format!("no fence on ring {ring}: {made:?}")));
                }
            }
            if ready && !self.fences.values().any(|f| (f.context, f.ring) == (context, ring)) {
                answer(reply);
            } else {
                self.fences.insert(fence, Fence { context, ring, since: Instant::now(), ready, reply, answer });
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
        let off = || Ok(refuse(cmd::ERR_UNSPEC, "the renderer did not start"));
        let ok = Ok(Ok((cmd::OK_NODATA, Vec::new())));
        let known = self.contexts.get(&context).copied();
        let no_context = || {
            Ok(refuse(kind::ERR_INVALID_CONTEXT_ID, if known == Some(Context::Dead) { "its process died" } else { "no such 3D context" }))
        };
        // SAFETY of the library calls below: this is the thread that initialized it, every pointer is to a live local of the
        // type the header gives, and contexts and resources are ones it made and still has.
        match command {
            Command::Done(_) => unreachable!("above"),
            Command::CapsetInfo { index } => {
                let id = self.venus.capsets.get(index as usize).copied();
                let Some((version, size)) = self.call(|l| id.map_or((0, 0), |id| capset(l, id))) else { return off() };
                let id = id.unwrap_or(0);
                Ok(Ok((kind::OK_CAPSET_INFO, [id, version, size, 0].iter().flat_map(|w| w.to_le_bytes()).collect())))
            }
            Command::Capset { id, version } => {
                let on = self.venus.capsets.contains(&id);
                let Some((max, size)) = self.call(|l| if on { capset(l, id) } else { (0, 0) }) else { return off() };
                if version > max || size == 0 {
                    return Ok(parameter(format!("capability set {id} version {version}")));
                }
                let mut words = vec![0u64; size.div_ceil(8) as usize];
                self.call(|l| unsafe { (l.capset)(id, version, words.as_mut_ptr().cast()) });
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
                if capset != 0 && !self.venus.capsets.contains(&capset) {
                    return Ok(parameter(format!("capability set {capset}")));
                }
                if capset != 0 {
                    let made = self.call(|l| unsafe { (l.create_context)(context, capset, name.len() as u32, name.as_ptr().cast()) });
                    let Some(made) = made else { return off() };
                    if made != 0 {
                        // The server died, or its connection is of no use any more: the next context may do better.
                        lock(&self.venus.call).failed = true;
                        return Ok(refuse(cmd::ERR_UNSPEC, format!("the library made no context: {made}")));
                    }
                }
                self.contexts.insert(context, if capset != 0 { Context::Works } else { Context::Ours });
                ok
            }
            Command::DestroyContext => {
                match self.contexts.remove(&context) {
                    None => return no_context(),
                    Some(Context::Ours) => {}
                    Some(_) => {
                        // (After a new start the library does not know it, which it lets pass.)
                        self.call(|l| unsafe { (l.destroy_context)(context) });
                        // Its fences are never told now.
                        let left: Vec<u64> = self.fences.iter().filter(|(_, f)| f.context == context).map(|(&n, _)| n).collect();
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
                if known == Context::Works {
                    let attach = matches!(command, Command::Attach { .. });
                    self.call(|l| unsafe { (if attach { l.attach } else { l.detach })(context as c_int, resource as c_int) });
                }
                ok
            }
            Command::Submit { words, len } => {
                if known != Some(Context::Works) {
                    return no_context();
                }
                let send = |l: &Library| if len == 0 { 0 } else { unsafe { (l.submit)(words.as_ptr().cast(), context as c_int, (len / 4) as c_int) } };
                let Some(sent) = self.call(send) else { return off() };
                if sent != 0 {
                    self.contexts.insert(context, Context::Dead);
                    return Ok(refuse(cmd::ERR_UNSPEC, format!("{len} bytes not taken: {sent}")));
                }
                ok
            }
            Command::CreateBlob { resource, flags, id, size } => {
                if known != Some(Context::Works) {
                    return no_context();
                }
                let args = BlobArgs { resource, context, mem: HOST3D, flags, id, size, iovecs: std::ptr::null(), num_iovs: 0 };
                // (The queue's count leaves out blobs whose unref is still queued.)
                if self.blobs.len() >= MAX_BLOBS || self.blobs.values().map(|b| b.size).sum::<u64>() + size > self.venus.window {
                    return Ok(refuse(cmd::ERR_OUT_OF_MEMORY, format!("blob {resource}, {size:#x} bytes: over {MAX_BLOBS} blobs, or the window's length in all")));
                }
                let Some(made) = self.call(|l| unsafe { (l.create_blob)(&args) }) else { return off() };
                if made != 0 {
                    return Ok(refuse(cmd::ERR_UNSPEC, format!("no blob {resource} of memory {id:#x}, {size:#x} bytes: {made}")));
                }
                self.blobs.insert(resource, Blob { flags, size, mapped: None, seen: None });
                ok
            }
            Command::Map { resource, offset } => Ok(self.map(resource, offset)),
            Command::Show { resource, show } => {
                // Linux ends a page flip without waiting for its flush, so a program faster than the copies queues many: only the
                // newest picture is worth one, and the other 3D commands wait less. (Such a program still draws into a buffer being
                // copied.)
                let replaced = |job: &Job| matches!(&job.command, Command::Show { show: later, .. } if later.replaces(&show));
                if lock(&self.venus.queue).jobs.iter().any(replaced) {
                    return ok;
                }
                match self.see(resource, show.end()) {
                    Ok((screen, memory)) => screen.map(|s| s.show(&show, memory)),
                    Err(e) => return Ok(Err(e)),
                };
                ok
            }
            Command::Cursor { resource, number } => {
                match self.see(resource, CURSOR_BYTES) {
                    Ok((screen, memory)) => screen.map(|s| s.cursor_image(number, memory)),
                    Err(e) => return Ok(Err(e)),
                };
                ok
            }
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
                self.call(|l| unsafe { (l.unref)(resource) });
                ok
            }
        }
    }
    /// The screen, and our own view of a blob of at least `len` bytes to show there.
    fn see(&mut self, resource: u32, len: u64) -> Outcome<(Option<&Screen>, &LiveMemory)> {
        let (library, place) = (self.renderer.as_ref().map(|_| &self.venus.library), self.place);
        let blob = self.blob(resource)?;
        if len > blob.size {
            return parameter(format!("blob {resource} is shorter than its picture"));
        }
        if blob.seen.is_none() {
            let Some(library) = library else { return refuse(cmd::ERR_UNSPEC, "the renderer did not start") };
            blob.seen = Some(memory(library, resource, blob.size)?);
        }
        Ok((place.screen(), blob.seen.as_ref().unwrap()))
    }
    fn map(&mut self, resource: u32, offset: u64) -> Outcome<(u32, Vec<u8>)> {
        let (venus, place) = (self.venus, self.place);
        let Some(library) = self.renderer.as_ref().map(|_| &venus.library) else {
            return refuse(cmd::ERR_UNSPEC, "the renderer did not start");
        };
        let blob = self.blob(resource)?;
        if blob.flags & MAPPABLE == 0 || blob.mapped.is_some() {
            return parameter(format!("blob {resource} is mapped already, or was not made to be"));
        }
        let mut info = 0;
        let memory = memory(library, resource, blob.size)?;
        // SAFETY: as `command`.
        if unsafe { (library.map_info)(resource, &mut info) } != 0 {
            return refuse(cmd::ERR_UNSPEC, format!("blob {resource} has no caching type"));
        }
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
/// A blob's memory.
fn memory(library: &Library, resource: u32, size: u64) -> Outcome<LiveMemory> {
    let (mut kind, mut fd) = (0, -1);
    // SAFETY: as `Thread::command`; the descriptor is a new one, ours.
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
    // (The object is as long as the blob, up to the Mac's next page: checked there.)
    LiveMemory::from_fd(fd, size).map_err(|e| Refusal(cmd::ERR_UNSPEC, e))
}
/// A capability set's greatest version and its size; no size if the library has none (or one too large).
fn capset(library: &Library, id: u32) -> (u32, u32) {
    let (mut version, mut size) = (0, 0);
    // SAFETY: as `Thread::command`.
    unsafe { (library.capset_info)(id, &mut version, &mut size) };
    (version, if size > MAX_CAPSET { 0 } else { size })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::virtio_gpu::{VirtioGpu, field};
    use crate::virtio::{GuestReader, Model, Read, Reply};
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
    struct Kept(RefCell<HashMap<u64, LiveMemory>>, Option<Arc<Screen>>);
    impl Place for Kept {
        fn map(&self, offset: u64, _: u64, memory: LiveMemory) -> Result<(), MapError> {
            assert!(self.0.borrow_mut().insert(offset, memory).is_none(), "{offset:#x} is still mapped");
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
        fn busy(&self) -> Option<crate::irq::Busy> {
            None
        }
        fn screen(&self) -> Option<&Screen> {
            self.1.as_deref()
        }
    }
    /// A library that keeps its render server's socket (a `cat` holds the other end) and, as the real one, waits on it for ever
    /// when a worker is stuck: until the server is killed.
    mod fake {
        use super::*;
        /// One test at a time: the library's state is the process's.
        pub static ONE: Mutex<()> = Mutex::new(());
        #[derive(Clone, Copy)]
        struct State {
            cookie: usize,
            socket: c_int,
        }
        static STATE: Mutex<Option<State>> = Mutex::new(None);
        static FENCES: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
        pub const STUCK: u32 = 0xdead;
        pub const FAILS: u32 = 0xbad;
        pub const NO_SUCH_MEMORY: u32 = 99;
        pub const NO_SUCH_CONTEXT: u32 = 98;
        extern "C" fn set_log(_: extern "C" fn(c_int, *const c_char, *mut c_void), _: *mut c_void, _: *const c_void) {}
        /// The flags the library was started with, and the capability sets it was asked for since the test cleared them.
        pub static FLAGS: Mutex<c_int> = Mutex::new(0);
        pub static ASKED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        extern "C" fn init(cookie: *mut c_void, flags: c_int, calls: *const Callbacks) -> c_int {
            *lock(&FLAGS) = flags;
            let socket = unsafe { ((*calls).get_server_fd)(cookie, 0) };
            *lock(&STATE) = Some(State { cookie: cookie as usize, socket });
            if socket < 0 { -1 } else { 0 }
        }
        extern "C" fn cleanup(_: *mut c_void) {
            if let Some(s) = lock(&STATE).take() {
                unsafe { libc::close(s.socket) };
            }
            lock(&FENCES).clear();
        }
        extern "C" fn capset_info(id: u32, version: *mut u32, size: *mut u32) {
            lock(&ASKED).push(id);
            unsafe { (*version, *size) = (0, 160) };
        }
        extern "C" fn capset(id: u32, _: u32, _: *mut c_void) {
            lock(&ASKED).push(id);
        }
        extern "C" fn create_context(context: u32, id: u32, _: u32, _: *const c_char) -> c_int {
            lock(&ASKED).push(id);
            if context == NO_SUCH_CONTEXT { 12 } else { 0 }
        }
        extern "C" fn one(_: u32) {}
        extern "C" fn two(_: c_int, _: c_int) {}
        extern "C" fn submit(words: *const c_void, _: c_int, _: c_int) -> c_int {
            match unsafe { *words.cast::<u32>() } {
                STUCK => {}
                FAILS => return -1,
                _ => return 0,
            }
            let socket = lock(&STATE).unwrap().socket;
            let mut byte = 0u8;
            assert_eq!(unsafe { libc::read(socket, (&raw mut byte).cast(), 1) }, 0, "the server's end closed");
            -1
        }
        /// Ring 9 cannot have one; the others' wait for [`reach`].
        extern "C" fn create_fence(_: u32, _: u32, ring: u32, fence: u64) -> c_int {
            if ring == 9 {
                return -1;
            }
            lock(&FENCES).push((ring, fence));
            0
        }
        /// The library tells of its oldest fence on `ring`.
        pub fn reach(ring: u32) {
            let mut fences = lock(&FENCES);
            let i = fences.iter().position(|f| f.0 == ring).unwrap();
            let (_, fence) = fences.remove(i);
            let cookie = lock(&STATE).unwrap().cookie;
            fence_done(cookie as *mut c_void, 1, ring, fence);
        }
        extern "C" fn create_blob(args: *const BlobArgs) -> c_int {
            if unsafe { (*args).id } == u64::from(NO_SUCH_MEMORY) { -1 } else { 0 }
        }
        /// Every blob's memory, if a test has given one.
        pub static MEMORY: Mutex<Option<OwnedFd>> = Mutex::new(None);
        extern "C" fn export_blob(_: u32, kind: *mut u32, fd: *mut c_int) -> c_int {
            let Some(memory) = &*lock(&MEMORY) else { return -1 };
            unsafe { (*kind, *fd) = (FD_SHM, memory.try_clone().unwrap().into_raw_fd()) };
            0
        }
        extern "C" fn map_info(_: u32, info: *mut u32) -> c_int {
            unsafe { *info = 1 };
            0
        }
        pub fn venus(limits: (Duration, Duration)) -> Arc<Venus> {
            with_server((limits.0, limits.1, KILL_LIMIT), "exec cat <&$2 >/dev/null")
        }
        /// Its render server is the shell script `script`, its socket descriptor `$2`.
        pub fn with_server(limits: (Duration, Duration, Duration), script: &str) -> Arc<Venus> {
            with_routes(limits, script, Some("none"), None)
        }
        pub fn with_routes(limits: (Duration, Duration, Duration), script: &str, driver: Option<&'static str>, direct3d: Option<Direct3d>) -> Arc<Venus> {
            use std::os::unix::fs::PermissionsExt;
            let folder = std::env::temp_dir().join(format!("natemu-venus-{}", std::process::id()));
            std::fs::create_dir_all(folder.join("libexec")).unwrap();
            let server = folder.join("libexec/virgl_render_server");
            let _ = std::fs::remove_file(folder.join("left"));
            std::fs::write(&server, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
            let library = Library {
                set_log, init, cleanup, capset_info, capset, create_context, destroy_context: one, attach: two, detach: two,
                submit, create_fence, create_blob, export_blob, map_info, unref: one,
            };
            let mut venus = Venus::with(library, crate::display::renderer::Renderer { folder, driver, direct3d }, WINDOW, false);
            venus.limits = limits;
            Arc::new(venus)
        }
    }
    const HOUR: Duration = Duration::from_secs(3600);
    fn start(venus: &Arc<Venus>) -> std::thread::JoinHandle<crate::Result<()>> {
        let v = venus.clone();
        std::thread::spawn(move || v.serve(&Kept::default(), &AtomicBool::new(false)))
    }
    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn finish(venus: &Venus, thread: std::thread::JoinHandle<crate::Result<()>>) {
        venus.stop();
        until("the thread's end", || thread.is_finished());
        thread.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&venus.found.folder);
    }
    /// Sends requests as the owner thread does; each answer comes with its request's label.
    struct Guest(Arc<Venus>, std::sync::mpsc::Sender<(&'static str, u32)>, Receiver<(&'static str, u32)>);
    impl Guest {
        fn new(venus: &Arc<Venus>) -> Guest {
            let (tx, rx) = channel();
            Guest(venus.clone(), tx, rx)
        }
        fn send(&self, label: &'static str, b: Vec<u8>) {
            let command = match parse(&b, WINDOW) {
                Some(Ok(c)) => c,
                Some(Err(refusal)) => Command::Done(self.0.refused(&b, &refusal)),
                None if u32_at(&b, 0) == cmd::RESOURCE_UNREF => Command::Unref { resource: u32_at(&b, HDR) },
                None => Command::Done(reply(&b, cmd::OK_NODATA)),
            };
            let tx = self.1.clone();
            self.0.submit(&b, command, Box::new(move |r| tx.send((label, u32_at(&r, 0))).unwrap_or(())));
        }
        fn next(&self) -> (&'static str, u32) {
            self.2.recv_timeout(Duration::from_secs(20)).expect("an answer")
        }
        fn none(&self) {
            assert!(self.2.recv_timeout(Duration::from_millis(300)).is_err());
        }
        fn context(&self, context: u32) {
            let mut body = vec![4, VENUS];
            body.extend([0x6161_6161; 16]);
            self.send("context", request(kind::CTX_CREATE, context, &body));
        }
    }
    fn unref(resource: u32) -> Vec<u8> {
        request(cmd::RESOURCE_UNREF, 0, &[resource, 0])
    }
    fn commands(context: u32, word: u32) -> Vec<u8> {
        request(kind::SUBMIT, context, &[4, 0, word])
    }
    const OK: u32 = cmd::OK_NODATA;
    const FAILED: u32 = cmd::ERR_UNSPEC;

    struct NoRam;
    impl GuestReader for NoRam {
        fn read(&mut self, _: &[(u64, usize)], _: &mut [u8]) -> crate::Result<Read> {
            Ok(Read::Outside)
        }
        fn in_ram(&self, _: u64, _: u64) -> bool {
            false
        }
        fn current(&self) -> bool {
            true
        }
        fn ticket(&self) -> crate::virtio::Ticket {
            crate::virtio::Ticket::test(0)
        }
    }
    /// Every address is RAM, but none may be read.
    struct Untouched;
    impl GuestReader for Untouched {
        fn read(&mut self, extents: &[(u64, usize)], bytes: &mut [u8]) -> crate::Result<Read> {
            panic!("a read of {} bytes: {extents:x?}", bytes.len())
        }
        fn in_ram(&self, _: u64, _: u64) -> bool {
            true
        }
        fn current(&self) -> bool {
            true
        }
        fn ticket(&self) -> crate::virtio::Ticket {
            crate::virtio::Ticket::test(0)
        }
    }
    /// A display with 3D, its blobs all one shared memory whose word i is i, driven as the guest does.
    struct Screened {
        gpu: Arc<VirtioGpu>,
        venus: Arc<Venus>,
        words: LiveMemory,
    }
    impl Screened {
        const LEN: u64 = 1 << 20;
        fn new() -> Screened {
            Self::with((128, 128), Self::LEN)
        }
        fn with(max: (u32, u32), len: u64) -> Screened {
            let name = CString::new(format!("/natemu.t{}", std::process::id())).unwrap();
            // SAFETY: a fresh object, unlinked at once.
            let fd = unsafe {
                let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint);
                assert!(fd >= 0 && libc::shm_unlink(name.as_ptr()) == 0 && libc::ftruncate(fd, len as _) == 0);
                OwnedFd::from_raw_fd(fd)
            };
            let words = LiveMemory::from_fd(fd.try_clone().unwrap(), len).unwrap();
            for i in 0..len / 8 {
                words.word(i).store((2 * i + 1) << 32 | 2 * i, Relaxed);
            }
            *lock(&fake::MEMORY) = Some(fd);
            let venus = fake::venus((HOUR, HOUR));
            let gpu = VirtioGpu::new((64, 64), max, Some(venus.clone()), Box::new(|_| ())).unwrap();
            let s = Screened { gpu, venus, words };
            let mut context = vec![4, VENUS];
            context.extend([0x6161_6161; 16]);
            assert_eq!(s.send(request(kind::CTX_CREATE, 1, &context)), None);
            s
        }
        /// The reply's type, or `None` for one that comes later.
        fn send(&self, b: Vec<u8>) -> Option<u32> {
            self.send_on(0, b)
        }
        fn cursor(&self, command: u32, x: i32, y: i32, resource: u32) -> Option<u32> {
            self.send_on(1, request(command, 0, &[0, x as u32, y as u32, 0, resource, 4, 5, 0]))
        }
        /// Visible, where, and the image's first and last pixel.
        fn cursor_shown(&self) -> (u64, i64, i64, u32, u32) {
            let px = |i: u64| (self.header(field::CURSOR_IMAGE + i / 2 * 8) >> (i % 2 * 32)) as u32;
            (self.header(field::CURSOR_VISIBLE), self.header(field::CURSOR_X) as i64, self.header(field::CURSOR_Y) as i64, px(0), px(4095))
        }
        fn send_on(&self, queue: u16, b: Vec<u8>) -> Option<u32> {
            match self.gpu.request_with(queue, &b, true, 4096, &mut NoRam) {
                Reply::Done(r) => Some(u32_at(&r.unwrap(), 0)),
                Reply::Later => None,
                Reply::Busy => panic!("busy"),
            }
        }
        /// Shows `rect` of a 100 x 50 picture, 110 words a row, 3 words into the blob.
        fn scanout(&self, blob: u32, rect: [u32; 4]) -> Option<u32> {
            self.set([rect[0], rect[1], rect[2], rect[3], 0, blob, 100, 50, 2, 0, 440, 12])
        }
        fn set(&self, w: [u32; 12]) -> Option<u32> {
            let mut body = w[..11].to_vec();
            body.extend([0, 0, 0, w[11], 0, 0, 0]);
            self.send(request(cmd::SET_SCANOUT_BLOB, 0, &body))
        }
        fn flush(&self, blob: u32, rect: [u32; 4]) -> Option<u32> {
            self.send(request(cmd::RESOURCE_FLUSH, 0, &[rect[0], rect[1], rect[2], rect[3], blob, 0]))
        }
        fn start(&self) -> std::thread::JoinHandle<crate::Result<()>> {
            let (v, screen) = (self.venus.clone(), self.gpu.screen().clone());
            std::thread::spawn(move || v.serve(&Kept(RefCell::default(), Some(screen)), &AtomicBool::new(false)))
        }
        fn settle(&self) {
            until("nothing queued", || !self.venus.after_queued());
        }
        fn pixel(&self, x: u64, y: u64) -> u32 {
            let present = self.gpu.present();
            u32_at(&present.shared().read_data(y * present.stride() + 4 * x, 4), 0)
        }
        fn header(&self, field: u64) -> u64 {
            self.gpu.present().shared().word(field).load(Relaxed)
        }
        fn finish(self, thread: std::thread::JoinHandle<crate::Result<()>>) {
            finish(&self.venus, thread);
            *lock(&fake::MEMORY) = None;
        }
    }
    const ALL: [u32; 4] = [0, 0, 100, 50];

    /// The guest finds the capability sets that are on, in order, and reaches no other: not by its number, not with a context.
    #[test]
    fn only_the_capability_sets_that_are_on_are_offered() {
        let _one = lock(&fake::ONE);
        for (driver, direct3d, on, flags) in [
            (Some("none"), None, vec![VENUS], INIT_VENUS),
            (None, Some(Direct3d::Dxmt), vec![NEPTUNE], INIT_NEPTUNE),
            (Some("none"), Some(Direct3d::Dxmt), vec![VENUS, NEPTUNE], INIT_VENUS | INIT_NEPTUNE),
        ] {
            let venus = fake::with_routes((HOUR, HOUR, KILL_LIMIT), "exec cat <&$2 >/dev/null", driver, direct3d);
            let gpu = VirtioGpu::new((64, 64), (128, 128), Some(venus.clone()), Box::new(|_| ())).unwrap();
            assert_eq!(gpu.config()[12] as usize, on.len());
            let thread = start(&venus);
            let ask = |b: Vec<u8>| {
                let (tx, rx) = channel();
                let command = parse(&b, WINDOW).unwrap().unwrap();
                venus.submit(&b, command, Box::new(move |r| tx.send(r).unwrap()));
                rx.recv_timeout(Duration::from_secs(20)).expect("an answer")
            };
            lock(&fake::ASKED).clear();
            let told: Vec<u32> = (0..4).map(|i| u32_at(&ask(request(kind::GET_CAPSET_INFO, 0, &[i, 0])), HDR)).collect();
            assert_eq!(told, on.iter().copied().chain([0; 4]).take(4).collect::<Vec<_>>());
            for set in 0..256 {
                let there = u32_at(&ask(request(kind::GET_CAPSET, 0, &[set, 0])), 0) == kind::OK_CAPSET;
                let mut body = vec![4, set];
                body.extend([0x6161_6161; 16]);
                let made = u32_at(&ask(request(kind::CTX_CREATE, 1, &body)), 0) == OK;
                assert_eq!((there, made), (on.contains(&set), set == 0 || on.contains(&set)), "set {set} with {on:?}");
                if made {
                    // (Linux's context of no set is ours alone: it takes no commands.)
                    assert_eq!(u32_at(&ask(commands(1, 0)), 0) == OK, set != 0);
                    assert_eq!(u32_at(&ask(request(kind::CTX_DESTROY, 1, &[])), 0), OK);
                }
            }
            assert!(lock(&fake::ASKED).iter().all(|set| on.contains(set)), "the library heard of a set that is off");
            assert_eq!(*lock(&fake::FLAGS), INIT_FLAGS | flags);
            finish(&venus, thread);
        }
    }
    /// The server gets the chosen backend's library, and nothing of a route that is off.
    #[test]
    fn the_server_s_variables_go_by_the_routes() {
        let _one = lock(&fake::ONE);
        let variables = |driver, direct3d| {
            let venus = fake::with_routes((HOUR, HOUR, KILL_LIMIT), "env > \"${0%/*}/../left\"; exec cat <&$2 >/dev/null", driver, direct3d);
            let thread = start(&venus);
            let left = venus.found.folder.join("left");
            until("the server's variables", || std::fs::read_to_string(&left).is_ok_and(|t| t.contains("RENDER_SERVER_EXEC_PATH=")));
            let text = std::fs::read_to_string(&left).unwrap();
            let folder = format!("{}/", venus.found.folder.display());
            finish(&venus, thread);
            move |k: &str| text.lines().find_map(|l| Some(l.strip_prefix(k)?.strip_prefix('=')?.replace(&folder, "")))
        };
        let v = variables(Some("none"), None);
        assert_eq!((v("VK_DRIVER_FILES").as_deref(), v("NPT_BACKEND")), (Some("drivers/none/icd.json"), None));
        let v = variables(None, Some(Direct3d::Dxmt));
        assert_eq!((v("NPT_BACKEND").as_deref(), v("NPT_CAPSET_D3D12").as_deref(), v("VK_DRIVER_FILES")), (Some("dxmt"), Some("0"), None));
        for k in ["NPT_D3D11_LIBRARY_PATH", "NPT_DXGI_LIBRARY_PATH", "NPT_D3D12_LIBRARY_PATH"] {
            assert_eq!(v(k).as_deref(), Some("neptune/dxmt/libdxmt-native.dylib"));
        }
        // Without the log, errors only.
        assert_eq!((v("DXMT_LOG_LEVEL").as_deref(), v("MVK_CONFIG_LOG_LEVEL").as_deref(), v("VIRGL_LOG_LEVEL")), (Some("error"), Some("1"), None));
    }
    /// Windows' driver ends contexts, mappings and attachments that are not there: refused, but no line in the terminal. Other refusals have theirs.
    #[test]
    fn ending_what_is_not_there_is_not_logged() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        let venus = &s.venus;
        for (command, kind) in [
            (kind::CTX_DESTROY, kind::ERR_INVALID_CONTEXT_ID),
            (kind::UNMAP_BLOB, cmd::ERR_INVALID_RESOURCE_ID),
            (kind::CTX_DETACH, cmd::ERR_INVALID_RESOURCE_ID),
        ] {
            let reply = venus.refused(&request(command, 9, &[7, 0]), &Refusal(kind, "none".into()));
            assert_eq!((u32_at(&reply, 0), venus.refusals.load(Relaxed)), (kind, 0));
        }
        venus.refused(&request(kind::SUBMIT, 9, &[0, 0]), &Refusal(kind::ERR_INVALID_CONTEXT_ID, "none".into()));
        assert_eq!(venus.refusals.load(Relaxed), 1);
        // The same again has no second line, another error does.
        for (kind, lines) in [(kind::ERR_INVALID_CONTEXT_ID, 1), (cmd::ERR_UNSPEC, 2)] {
            venus.refused(&request(kind::SUBMIT, 9, &[0, 0]), &Refusal(kind, "none".into()));
            assert_eq!(venus.refusals.load(Relaxed), lines);
        }
    }
    #[test]
    fn a_blob_s_picture_must_lie_inside_it() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        // 3 words, 49 rows of 110 and one of 100 are 22 KiB less some: 6 pages hold it, 5 do not.
        assert_eq!([s.send(blob(1, 7, 6 * 4096)), s.send(blob(1, 8, 5 * 4096))], [None; 2]);
        assert_eq!((s.scanout(7, ALL), s.scanout(8, ALL)), (Some(OK), Some(cmd::ERR_INVALID_PARAMETER)));
        assert_eq!(s.scanout(9, ALL), Some(cmd::ERR_INVALID_RESOURCE_ID));
        let good = [0, 0, 100, 50, 0, 7, 100, 50, 2, 0, 440, 12];
        let end = 6 * 4096 - (49 * 440 + 400);
        for (at, value, right) in [
            (11, end, true), (11, end + 4, false), (11, 13, false), (11, u32::MAX - 3, false),
            (10, 400, true), (10, 396, false), (10, 442, false), (10, u32::MAX - 3, false),
            (8, 4, true), (8, 67, true), (8, 134, true), (8, 68, false), (8, 0, false), (4, 1, false),
            (6, 0, false), (6, 16385, false), (7, 0, false), (7, u32::MAX, false),
            (0, 1, false), (0, u32::MAX, false), (2, 0, false), (3, 51, false),
        ] {
            let mut w = good;
            w[at] = value;
            assert_eq!(s.set(w) == Some(OK), right, "word {at}: {value}");
        }
        // Larger than the screen's most, though the blob holds it.
        assert_eq!(s.set([0, 0, 129, 1, 0, 7, 129, 1, 2, 0, 516, 0]), Some(cmd::ERR_INVALID_PARAMETER));
        assert_eq!(s.send(request(cmd::SET_SCANOUT_BLOB, 0, &good)), Some(cmd::ERR_INVALID_PARAMETER), "short");
        assert_eq!(s.scanout(7, ALL), Some(OK));
        assert_eq!(s.flush(7, [0, 0, 101, 50]), Some(cmd::ERR_INVALID_PARAMETER));
        let thread = s.start();
        s.finish(thread);
    }
    #[test]
    fn a_flush_shows_the_damaged_part_of_a_blob() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        assert_eq!([s.send(blob(1, 7, 1 << 20)), s.send(blob(1, 8, 4096))], [None; 2]);
        // Its own screen part, 5 right and 7 down.
        assert_eq!((s.scanout(7, [5, 7, 81, 40]), s.flush(7, [0, 0, 1, 1])), (Some(OK), None));
        let thread = s.start();
        s.settle();
        let word = |x: u64, y: u64| (3 + (y + 7) * 110 + x + 5) as u32;
        let shown = || (0..40).all(|y| (0..81).all(|x| s.pixel(x, y) == word(x, y)));
        assert!(shown(), "the first flush shows all of it");
        assert_eq!([field::ENABLED, field::WIDTH, field::HEIGHT].map(|f| s.header(f)), [1, 81, 40]);
        assert_eq!((s.pixel(81, 0), s.pixel(0, 40)), (0, 0));
        // Everything changes, two rectangles are flushed, one outside the screen's part.
        for i in 0..Screened::LEN / 8 {
            s.words.word(i).store(0, Relaxed);
        }
        assert_eq!((s.flush(7, [0, 0, 5, 50]), s.flush(8, [0, 0, 1, 1])), (Some(OK), Some(OK)), "nothing of it shows");
        assert_eq!(s.flush(7, [8, 7, 2, 3]), None);
        s.settle();
        for (x, y) in (0..81).flat_map(|x| (0..40).map(move |y| (x, y))) {
            assert_eq!(s.pixel(x, y), if (3..5).contains(&x) && y < 3 { 0 } else { word(x, y) }, "{x}, {y}");
        }
        // Its unref and its context's end leave the picture.
        assert_eq!([s.send(unref(7)), s.send(request(kind::CTX_DESTROY, 1, &[]))], [None; 2]);
        s.settle();
        assert_eq!((s.header(field::ENABLED), s.pixel(80, 39)), (1, word(80, 39)));
        assert_ne!(s.flush(7, ALL), None, "no such resource");
        s.finish(thread);
    }
    #[test]
    fn a_red_first_blob_is_shown_with_its_colours() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        for i in 0..Screened::LEN / 8 {
            s.words.word(i).store(0x4433_2211_4433_2211, Relaxed);
        }
        assert_eq!(s.send(blob(1, 7, 1 << 20)), None);
        let thread = s.start();
        for (format, pixel) in [(67, 0x4411_2233), (2, 0x4433_2211), (134, 0x4411_2233)] {
            assert_eq!((s.set([0, 0, 100, 50, 0, 7, 100, 50, format, 0, 440, 12]), s.flush(7, ALL)), (Some(OK), None));
            s.settle();
            assert_eq!([s.pixel(0, 0), s.pixel(99, 49)], [pixel; 2], "format {format}");
        }
        s.finish(thread);
    }
    #[test]
    fn a_queued_flush_yields_to_a_later_picture() {
        let _one = lock(&fake::ONE);
        for end in ["a later flush", "unref", "off", "2D", "reset"] {
            let s = Screened::new();
            assert_eq!(s.send(blob(1, 7, 1 << 20)), None);
            assert_eq!((s.scanout(7, ALL), s.flush(7, ALL)), (Some(OK), None));
            match end {
                // One of a part does not make up for it; one of all does.
                "a later flush" => assert_eq!((s.flush(7, [0, 0, 1, 1]), s.flush(7, ALL), s.flush(7, [0, 0, 2, 2])), (None, None, None)),
                "unref" => assert_eq!(s.send(unref(7)), None),
                "off" => assert_eq!(s.send(request(cmd::SET_SCANOUT, 0, &[0, 0, 0, 0, 0, 0])), Some(OK)),
                "2D" => {
                    assert_eq!(s.send(request(cmd::RESOURCE_CREATE_2D, 0, &[2, 2, 64, 64])), Some(OK));
                    assert_eq!(s.send(request(cmd::SET_SCANOUT, 0, &[0, 0, 64, 64, 0, 2])), Some(OK));
                }
                _ => s.gpu.reset(),
            }
            let thread = s.start();
            s.settle();
            let flushes = match end {
                "a later flush" => 2,
                "unref" => 1,
                _ => 0,
            };
            // (A reset counts as a publication of its own.)
            assert_eq!(s.gpu.stats.flushes.load(Relaxed), flushes, "{end}");
            let got = (s.header(field::ENABLED), s.pixel(0, 0), s.pixel(99, 49));
            assert_eq!(got, if flushes == 0 { (0, 0, 0) } else { (1, 3, 3 + 49 * 110 + 99) }, "{end}");
            s.finish(thread);
        }
    }
    /// The renderer refuses a blob the scanout already shows: a 2D resource of its number, smaller than that picture, is not on the
    /// screen.
    #[test]
    fn a_2d_resource_is_not_shown_where_a_refused_blob_was() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        let refused = [7, HOST3D, MAPPABLE, 0, fake::NO_SUCH_MEMORY, 0, 1 << 20, 0];
        assert_eq!((s.send(request(kind::CREATE_BLOB, 1, &refused)), s.scanout(7, ALL)), (None, Some(OK)));
        let thread = s.start();
        s.settle();
        assert!(!s.venus.is_blob(7));
        for (command, body) in [
            (cmd::RESOURCE_CREATE_2D, &[7, 2, 4, 4][..]),
            (cmd::RESOURCE_ATTACH_BACKING, &[7, 1, 0x1000, 0, 680, 0]),
            (cmd::RESOURCE_FLUSH, &[0, 0, 4, 4, 7, 0]),
        ] {
            let answer = s.gpu.request_with(0, &request(command, 0, body), true, 4096, &mut Untouched);
            assert!(matches!(answer, Reply::Done(Some(r)) if u32_at(&r, 0) == OK), "{command:#x}");
        }
        assert_eq!((s.header(field::ENABLED), s.gpu.stats.flushes.load(Relaxed)), (0, 0));
        s.finish(thread);
    }
    #[test]
    fn a_cursor_s_image_may_be_a_blob() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        assert_eq!([s.send(blob(1, 7, 16384)), s.send(blob(1, 8, 12288))], [None; 2]);
        let (update, step) = (cmd::UPDATE_CURSOR, cmd::MOVE_CURSOR);
        assert_eq!(s.cursor(update, 1, 2, 8), None);
        assert_eq!(s.cursor(update, 10, 20, 7), None);
        assert_eq!(s.cursor_shown().0, 0, "not before its image is there");
        // It moves before that.
        assert_eq!(s.cursor(step, -3, 30, 7), Some(OK));
        let thread = s.start();
        s.settle();
        assert_eq!(s.cursor_shown(), (1, -3, 30, 0, 4095));
        assert_eq!([field::CURSOR_HOT_X, field::CURSOR_HOT_Y, field::CURSOR_SHAPE].map(|f| s.header(f)), [4, 5, 1], "one image: the other blob is too short");
        s.finish(thread);
        // Hidden, or reset, before the image is there: it stays so.
        for reset in [false, true] {
            let s = Screened::new();
            assert_eq!([s.send(blob(1, 7, 16384)), s.cursor(update, 10, 20, 7)], [None; 2]);
            if reset {
                s.gpu.reset();
            } else {
                assert_eq!(s.cursor(update, 11, 21, 0), Some(OK));
            }
            let thread = s.start();
            s.settle();
            assert_eq!((s.cursor_shown().0, s.header(field::CURSOR_SHAPE)), (0, 0));
            s.finish(thread);
        }
    }
    /// Whoever comes while a band is copied goes next: a reset and another scanout end the copy there, a cursor move is shown.
    #[test]
    fn a_copy_lets_others_in_between_its_bands() {
        let _one = lock(&fake::ONE);
        for other in ["reset", "scanout", "cursor"] {
            let s = Screened::with((1024, 1024), 8 << 20);
            assert_eq!(s.send(blob(1, 7, 8 << 20)), None);
            // 4 MiB: four bands.
            assert_eq!(s.set([0, 0, 1024, 1024, 0, 7, 1024, 1024, 2, 0, 4096, 4]), Some(OK));
            assert_eq!(s.flush(7, [0, 0, 1024, 1024]), None);
            let (gpu, (came, comes), (seen, sees)) = (s.gpu.clone(), channel(), channel());
            *lock(&s.gpu.screen().band) = Some(Box::new(move || {
                let waiter = gpu.clone();
                let step = request(cmd::MOVE_CURSOR, 0, &[0, 5, 6, 0, 0, 0, 0, 0]);
                let off = request(cmd::SET_SCANOUT, 0, &[0, 0, 0, 0, 0, 0]);
                let waits = std::thread::spawn(move || match other {
                    "reset" => waiter.reset(),
                    "scanout" => drop(waiter.request_with(0, &off, true, 4096, &mut NoRam)),
                    _ => drop(waiter.request_with(1, &step, true, 4096, &mut NoRam)),
                });
                came.send(waits).unwrap();
                while gpu.screen().waiting() == 0 {
                    std::thread::yield_now();
                }
                // The next band's end, if there is one.
                let present = gpu.present().clone();
                *lock(&gpu.screen().band) = Some(Box::new(move || {
                    let at = |f| present.shared().word(f).load(Relaxed);
                    seen.send((at(field::CURSOR_X), at(field::CURSOR_Y))).unwrap();
                }));
            }));
            let thread = s.start();
            comes.recv_timeout(Duration::from_secs(20)).expect("a band").join().unwrap();
            s.settle();
            if other == "cursor" {
                assert_eq!(sees.try_recv(), Ok((5, 6)), "shown before the copy went on");
                assert_eq!(s.gpu.stats.flushes.load(Relaxed), 1);
            } else {
                assert!(sees.try_recv().is_err(), "a second band");
                assert_eq!((s.pixel(1023, 255), s.pixel(0, 256)), (1 + 256 * 1024 - 1, 0), "one band, and nothing after");
                assert_eq!((s.header(field::ENABLED), s.gpu.stats.flushes.load(Relaxed)), (0, 0));
            }
            s.finish(thread);
        }
    }
    #[test]
    fn a_reset_drops_what_is_queued() {
        let _one = lock(&fake::ONE);
        let venus = fake::venus((HOUR, HOUR));
        let guest = Guest::new(&venus);
        guest.context(1);
        guest.send("blob", blob(1, 7, 4096));
        assert!(venus.is_blob(7) && venus.after_queued());
        venus.reset();
        assert!(!venus.is_blob(7) && !venus.after_queued());
        let thread = start(&venus);
        guest.none();
        // Nothing of it was carried out: the context is not there, and can be made.
        guest.send("blob", blob(1, 7, 4096));
        assert_eq!(guest.next(), ("blob", kind::ERR_INVALID_CONTEXT_ID));
        guest.context(1);
        assert_eq!(guest.next(), ("context", OK));
        finish(&venus, thread);
    }
    /// What a guest that resets a queue and fills it again, over and over, can leave waiting: behind a stuck call, and for a fence
    /// that never comes.
    #[test]
    fn unanswered_commands_are_bounded() {
        let _one = lock(&fake::ONE);
        for stuck in [true, false] {
            let venus = fake::venus((HOUR, HOUR));
            let (guest, thread) = (Guest::new(&venus), start(&venus));
            let fill = |n: usize| {
                for _ in 0..n {
                    guest.send("waits", fenced(commands(1, 0), 1, 1));
                }
            };
            let full = |n: usize| {
                for _ in 0..n {
                    guest.send("one more", blob(1, 7, 4096));
                    assert_eq!(guest.next(), ("one more", cmd::ERR_OUT_OF_MEMORY));
                }
                assert!(!venus.is_blob(7));
            };
            guest.context(1);
            assert_eq!(guest.next(), ("context", OK));
            if stuck {
                guest.send("waits", commands(1, fake::STUCK));
            }
            fill(MAX_UNANSWERED - usize::from(stuck));
            full(300);
            if !stuck {
                // One answered makes room for one.
                until("nothing queued", || !venus.after_queued());
                fake::reach(1);
                assert_eq!(guest.next(), ("waits", OK));
                fill(1);
                full(1);
            }
            // A device reset drops them all, and none of them counts for what comes after.
            // (The stuck one ends, with an error.)
            venus.reset();
            guest.context(1);
            while guest.next() != ("context", OK) {}
            fill(MAX_UNANSWERED);
            full(1);
            finish(&venus, thread);
        }
    }
    #[test]
    fn a_stuck_call_ends_and_everything_waiting_is_answered() {
        let _one = lock(&fake::ONE);
        let venus = fake::venus((Duration::from_millis(400), HOUR));
        let (guest, thread) = (Guest::new(&venus), start(&venus));
        for context in [1, 2] {
            guest.context(context);
            assert_eq!(guest.next(), ("context", OK));
        }
        guest.send("blob", blob(1, 7, 4096));
        assert_eq!(guest.next(), ("blob", OK));
        guest.send("fence", fenced(commands(1, 0), 1, 5));
        guest.send("stuck", commands(1, fake::STUCK));
        guest.send("2D", request(cmd::RESOURCE_FLUSH, 0, &[]));
        guest.send("other", commands(2, 0));
        let got = [(); 4].map(|_| guest.next());
        assert_eq!(got, [("stuck", FAILED), ("fence", FAILED), ("2D", OK), ("other", kind::ERR_INVALID_CONTEXT_ID)]);
        // The guest gives back what it had, and goes on.
        guest.send("unref", unref(7));
        guest.send("destroy", request(kind::CTX_DESTROY, 1, &[]));
        guest.context(1);
        guest.send("commands", commands(1, 0));
        assert_eq!([(); 4].map(|_| guest.next().1), [OK; 4]);
        // A context that cannot be made: the same, at once.
        guest.context(fake::NO_SUCH_CONTEXT);
        guest.send("commands", commands(1, 0));
        guest.context(3);
        assert_eq!([(); 3].map(|_| guest.next().1), [FAILED, kind::ERR_INVALID_CONTEXT_ID, OK]);
        finish(&venus, thread);
    }
    /// Without the watchdog, whose limit is far off.
    #[test]
    fn a_reset_and_the_end_stop_a_stuck_call() {
        let _one = lock(&fake::ONE);
        let venus = fake::venus((HOUR, HOUR));
        let (guest, thread) = (Guest::new(&venus), start(&venus));
        for round in 0..2 {
            guest.context(1);
            while guest.next() != ("context", OK) {}
            guest.send("stuck", commands(1, fake::STUCK));
            until("the call", || lock(&venus.call).since.is_some());
            if round == 0 {
                venus.reset();
            }
        }
        finish(&venus, thread);
    }
    #[test]
    fn what_a_guest_may_not_do_with_contexts_and_blobs() {
        let _one = lock(&fake::ONE);
        // (For its blobs' memory.)
        let s = Screened::new();
        let (guest, thread) = (Guest::new(&s.venus), s.start());
        let ask = |b, answer, what| {
            guest.send("it", b);
            assert_eq!(guest.next(), ("it", answer), "{what}");
        };
        let map = |resource, offset| request(kind::MAP_BLOB, 0, &[resource, 0, offset, 0]);
        ask(blob(1, 7, 4096), OK, "a blob");
        ask(map(7, 0), kind::OK_MAP_INFO, "a mapping");
        ask(map(7, 0x10000), cmd::ERR_INVALID_PARAMETER, "a second one");
        ask(request(kind::CREATE_BLOB, 1, &[8, HOST3D, 0, 0, 0, 0, 4096, 0]), OK, "a blob not to be mapped");
        ask(map(8, 0x10000), cmd::ERR_INVALID_PARAMETER, "its mapping");
        // A context's end answers its fences, which the library then never tells.
        guest.send("fence", fenced(commands(1, 0), 1, 1));
        guest.send("destroy", request(kind::CTX_DESTROY, 1, &[]));
        assert_eq!([guest.next(), guest.next()], [("fence", OK), ("destroy", OK)]);
        for context in 1..=MAX_CONTEXTS as u32 {
            guest.context(context);
            assert_eq!(guest.next(), ("context", OK), "{context}");
        }
        guest.context(MAX_CONTEXTS as u32 + 1);
        assert_eq!(guest.next(), ("context", cmd::ERR_OUT_OF_MEMORY));
        ask(commands(1, fake::FAILS), FAILED, "commands the library does not take");
        ask(commands(1, 0), kind::ERR_INVALID_CONTEXT_ID, "its context is dead");
        ask(commands(2, 0), OK, "another is not");
        s.finish(thread);
    }
    /// The owner's side: a number names one resource, and a fence on the device's timeline waits for the 3D commands before it.
    #[test]
    fn blobs_and_2d_resources_share_numbers_and_fences() {
        let _one = lock(&fake::ONE);
        let s = Screened::new();
        let create = |id| request(cmd::RESOURCE_CREATE_2D, 0, &[id, 2, 64, 64]);
        assert_eq!(s.send(blob(1, 7, 4096)), None);
        assert_eq!((s.send(create(7)), s.send(create(8))), (Some(cmd::ERR_INVALID_RESOURCE_ID), Some(OK)));
        assert_eq!(s.send(blob(1, 8, 4096)), Some(cmd::ERR_INVALID_RESOURCE_ID));
        let mut fence = create(9);
        fence[4] = cmd::FLAG_FENCE as u8;
        assert_eq!(s.send(fence.clone()), None, "3D commands are queued");
        let thread = s.start();
        s.settle();
        fence[HDR] = 10;
        assert_eq!(s.send(fence), Some(OK), "none is");
        s.finish(thread);
    }
    /// A command of the server's script: a process that goes to the process group `GROUP`, says so and holds the socket.
    const LEAVES: &str = r#"/usr/bin/perl -e 'setpgrp(0, GROUP); open(F, ">$ARGV[0]"); close(F); exec "cat"' "${0%/*}/../left" <&$2 >/dev/null"#;
    fn left(venus: &Venus) {
        until("it left", || venus.found.folder.join("left").exists());
    }
    #[test]
    fn a_server_that_left_its_group_is_killed() {
        let _one = lock(&fake::ONE);
        let script = format!("exec {}", LEAVES.replace("GROUP", "getpgrp(getppid)"));
        let venus = fake::with_server((Duration::from_millis(400), HOUR, HOUR), &script);
        let (guest, thread) = (Guest::new(&venus), start(&venus));
        guest.context(1);
        assert_eq!(guest.next(), ("context", OK));
        left(&venus);
        guest.send("stuck", commands(1, fake::STUCK));
        assert_eq!(guest.next(), ("stuck", FAILED));
        finish(&venus, thread);
    }
    const CHILD: &str = "NATEMU_TEST_VENUS_CHILD";
    /// A worker that no kill of ours reaches holds a call: the run is told to end, and the process ends without the 3D thread.
    #[test]
    fn a_worker_that_does_not_end_holds_up_nothing() {
        let _one = lock(&fake::ONE);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "display::venus::tests::held_child", "--ignored", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stderr);
        assert_eq!(child.status.code(), Some(1), "{said}");
        assert!(said.contains("the run is over") && said.contains("natemu exits without it"), "{said}");
    }
    /// The process that must end, with 1. In any ordinary run of ignored tests it does nothing.
    #[test]
    #[ignore = "run by a_worker_that_does_not_end_holds_up_nothing in a child process"]
    fn held_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let script = format!("{} &\nexec sleep 1000", LEAVES.replace("GROUP", "0"));
        let limit = Duration::from_millis(400);
        let venus = fake::with_server((limit, HOUR, limit), &script);
        let (guest, cancel) = (Guest::new(&venus), Arc::new(AtomicBool::new(false)));
        let (v, c) = (venus.clone(), cancel.clone());
        let thread = std::thread::spawn(move || v.serve(&Kept::default(), &c));
        guest.context(1);
        assert_eq!(guest.next(), ("context", OK));
        left(&venus);
        guest.send("stuck", commands(1, fake::STUCK));
        until("the run is told to end", || cancel.load(SeqCst));
        let _ = std::fs::remove_dir_all(&venus.found.folder);
        venus.stop();
        or_exit(Some(limit), || thread.is_finished());
        unsafe { libc::_exit(4) };
    }
    #[test]
    fn a_ring_s_replies_keep_their_order() {
        let _one = lock(&fake::ONE);
        let venus = fake::venus((HOUR, Duration::from_secs(4)));
        let (guest, thread) = (Guest::new(&venus), start(&venus));
        guest.context(1);
        assert_eq!(guest.next(), ("context", OK));
        guest.send("first", fenced(commands(1, 0), 1, 1));
        guest.send("other ring", fenced(commands(1, 0), 2, 2));
        guest.send("malformed", fenced(request(kind::SUBMIT, 1, &[3, 0]), 1, 3));
        guest.none();
        fake::reach(1);
        assert_eq!(guest.next(), ("first", OK));
        guest.none();
        fake::reach(1);
        assert_eq!(guest.next(), ("malformed", cmd::ERR_INVALID_PARAMETER));
        // The library refuses a fence: the context is dead, and what follows on ring 2 still waits for that ring's first.
        guest.send("no fence", fenced(commands(1, 0), 9, 4));
        assert_eq!(guest.next(), ("no fence", FAILED));
        guest.send("dead", fenced(commands(1, 0), 2, 5));
        guest.none();
        fake::reach(2);
        assert_eq!(guest.next(), ("other ring", OK));
        assert_eq!(guest.next(), ("dead", kind::ERR_INVALID_CONTEXT_ID));
        // A fence that never comes.
        guest.context(2);
        assert_eq!(guest.next(), ("context", OK));
        guest.send("never", fenced(commands(2, 0), 5, 6));
        assert_eq!(guest.next(), ("never", FAILED));
        finish(&venus, thread);
    }
    #[test]
    fn a_failed_blob_s_number_may_be_in_use_again_and_all_are_bounded() {
        let _one = lock(&fake::ONE);
        let venus = fake::venus((HOUR, HOUR));
        let guest = Guest::new(&venus);
        guest.context(1);
        guest.send("fails", request(kind::CREATE_BLOB, 1, &[7, HOST3D, MAPPABLE, 0, fake::NO_SUCH_MEMORY, 0, 4096, 0]));
        guest.send("unref", unref(7));
        guest.send("again", blob(1, 7, 4096));
        let thread = start(&venus);
        let got = [(); 4].map(|_| guest.next());
        assert_eq!(got, [("context", OK), ("fails", FAILED), ("unref", cmd::ERR_INVALID_RESOURCE_ID), ("again", OK)]);
        assert!(venus.is_blob(7), "the second one");
        guest.send("too much", blob(1, 8, WINDOW as u32));
        assert_eq!(guest.next(), ("too much", cmd::ERR_OUT_OF_MEMORY));
        guest.send("the rest", blob(1, 8, WINDOW as u32 - 4096));
        assert_eq!(guest.next(), ("the rest", OK));
        finish(&venus, thread);
    }

    /// The guest maps every blob it may have, is told it is out of memory at the next one, and can do it all again after it gave
    /// them back, with an unmap first (as Linux does) or without: no mapping stays behind.
    #[test]
    fn every_blob_may_be_mapped_and_none_stays_mapped() {
        const LAST: u32 = MAX_BLOBS as u32;
        let _one = lock(&fake::ONE);
        let venus = fake::venus((HOUR, HOUR));
        let name = CString::new(format!("/natemu-blobs-{}", std::process::id())).unwrap();
        *lock(&fake::MEMORY) = Some(unsafe {
            let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600 as c_int);
            assert!(fd >= 0 && libc::shm_unlink(name.as_ptr()) == 0 && libc::ftruncate(fd, 16384) == 0);
            OwnedFd::from_raw_fd(fd)
        });
        let guest = Guest::new(&venus);
        guest.context(1);
        let thread = start(&venus);
        assert_eq!(guest.next(), ("context", OK));
        let ask = |label, b, answer| {
            guest.send(label, b);
            assert_eq!(guest.next(), (label, answer));
        };
        for _ in 0..2 {
            for r in 1..=LAST {
                ask("create", blob(1, r, 4096), OK);
                ask("map", request(kind::MAP_BLOB, 0, &[r, 0, r * 4096, 0]), kind::OK_MAP_INFO);
            }
            ask("one more", blob(1, LAST + 1, 4096), cmd::ERR_OUT_OF_MEMORY);
            for r in 1..=LAST {
                if r % 2 == 0 {
                    ask("unmap", request(kind::UNMAP_BLOB, 0, &[r, 0]), OK);
                }
                ask("unref", unref(r), OK);
            }
        }
        finish(&venus, thread);
        *lock(&fake::MEMORY) = None;
    }

    fn real(driver: Option<&'static str>, direct3d: Option<Direct3d>) -> crate::display::renderer::Renderer {
        let folder = std::env::var_os("NATEMU_TEST_RENDERER").expect("run by the suite rust-renderer").into();
        crate::display::renderer::Renderer { folder, driver, direct3d }
    }
    /// The real library and render server with Venus and Neptune both on: each has its set and a working context with memory, side by
    /// side. (Neptune's process starts without its backend's library too; only Direct3D calls need that.)
    #[test]
    #[ignore = "needs the renderer: the suite rust-renderer of tests/unit names its folder in NATEMU_TEST_RENDERER"]
    fn the_real_library_answers_for_neptune_beside_venus() {
        // SAFETY: nothing else in this process reads or writes the environment now.
        unsafe { std::env::set_var("NPT_CAPSET_CAPS", "0x1") };
        let venus = Venus::new(real(Some("moltenvk"), Some(Direct3d::Dxmt)), WINDOW, true).unwrap();
        let thread = start(&venus);
        let ask = |b: Vec<u8>| {
            let (tx, rx) = channel();
            venus.submit(&b, parse(&b, WINDOW).unwrap().unwrap(), Box::new(move |r| tx.send(r).unwrap()));
            rx.recv_timeout(Duration::from_secs(20)).expect("an answer")
        };
        for (index, set, size) in [(0, VENUS, 160), (1, NEPTUNE, 60), (2, 0, 0)] {
            let info = ask(request(kind::GET_CAPSET_INFO, 0, &[index, 0]));
            assert_eq!([24, 28, 32].map(|at| u32_at(&info, at)), [set, 0, size]);
        }
        // Wire version 2; DXMT's abilities, and no Direct3D 12 (bit 0), whatever the environment asks for.
        let caps = ask(request(kind::GET_CAPSET, 0, &[NEPTUNE, 0]));
        assert_eq!((u32_at(&caps, 0), u32_at(&caps, 24)), (kind::OK_CAPSET, 2));
        assert!(u32_at(&caps, 28) != 0 && u32_at(&caps, 28) & 1 == 0, "{:#x}", u32_at(&caps, 28));
        for (context, set) in [(1, VENUS), (2, NEPTUNE)] {
            let mut create = vec![4, set];
            create.extend([0x7473_6574; 16]);
            assert_eq!(u32_at(&ask(request(kind::CTX_CREATE, context, &create)), 0), OK, "set {set}");
            assert_eq!(u32_at(&ask(blob(context, 6 + context, 0x21000)), 0), OK, "set {set}");
            assert_eq!(u32_at(&ask(request(kind::MAP_BLOB, 0, &[6 + context, 0, context << 20, 0])), 0), kind::OK_MAP_INFO, "set {set}");
        }
        venus.stop();
        thread.join().unwrap().unwrap();
    }
    /// The real library and render server, without a VM.
    #[test]
    #[ignore = "needs the renderer: the suite rust-renderer of tests/unit names its folder in NATEMU_TEST_RENDERER"]
    fn the_real_library_answers() {
        let venus = Venus::new(real(Some("moltenvk"), None), WINDOW, true).unwrap();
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
        let mut create = vec![4, VENUS];
        create.extend([0x7473_6574; 16]);
        let submit = || request(super::kind::SUBMIT, 1, &[0, 0]);
        for round in 0..3 {
            let info = wait(&send(request(super::kind::GET_CAPSET_INFO, 0, &[0, 0])));
            assert_eq!([0, 24, 28, 32].map(|at| u32_at(&info, at)), [super::kind::OK_CAPSET_INFO, VENUS, 0, 160]);
            let capset = wait(&send(request(super::kind::GET_CAPSET, 0, &[VENUS, 0])));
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
                    // The first context finds the server gone, and the next one another server.
                    assert_ne!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
                    assert_eq!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
                }
            }
            venus.reset();
        }
        // No descriptor left for a blob: the library loses the reply and gives the context up, so no later blob finds it.
        assert_eq!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
        assert_eq!(kind(blob(1, 7, 4096)), cmd::OK_NODATA);
        let mut all = Vec::new();
        while let Ok(f) = std::fs::File::open("/dev/null") {
            all.push(f);
        }
        assert_eq!(kind(blob(1, 8, 4096)), cmd::ERR_UNSPEC);
        drop(all);
        assert_eq!(kind(blob(1, 9, 4096)), cmd::ERR_UNSPEC);
        assert_eq!(kind(request(super::kind::CTX_DESTROY, 1, &[])), cmd::OK_NODATA);
        assert_eq!(kind(request(super::kind::CTX_CREATE, 1, &create)), cmd::OK_NODATA);
        assert_eq!(kind(blob(1, 9, 4096)), cmd::OK_NODATA);
        venus.stop();
        thread.join().unwrap().unwrap();
    }
}
