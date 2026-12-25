//! natemu, the emulator library: the VM, guest RAM and the resident image, the per-vCPU service loop (compile, admission,
//! system-instruction decode, devices), the boot-protocol loader and ACPI tables, and the platform devices. The
//! integration entry is [`linux::Boot`]; the test driver (`natemu-host`, `crates/driver`) uses the pieces directly and
//! supplies its test-only behaviour through [`execution::Hook`].
use memory::*;
use natemu_abi::*;
use std::mem::{align_of, size_of};
use std::{ffi::c_void, fs, ptr};
use vm::*;

mod admission;
pub(crate) mod ahci;
pub use admission::corpus as admit_corpus;
pub mod boot;
pub mod clock;
pub mod compile_cache;
pub mod control;
pub mod debug;
pub mod debug_exit;
pub mod debugcon;
pub mod devices;
pub mod display;
mod disk;
pub mod execution;
pub mod fw_cfg;
pub mod hda;
pub mod host_info;
mod interp;
mod ioapic;
pub mod irq;
pub mod linux;
pub mod memory;
mod mmio_decode;
pub mod owners;
pub mod pci;
pub mod perf;
mod publisher;
mod pic;
mod pit;
pub mod priority;
mod probe;
pub mod pm;
pub mod ps2;
pub mod pvpanic;
pub mod profile_port;
mod relocation;
pub mod report;
mod rtc;
pub mod shared;
pub mod sampler;
mod system;
pub mod uart;
pub mod virtio;
pub mod vm;

pub type Result<T> = std::result::Result<T, String>;
