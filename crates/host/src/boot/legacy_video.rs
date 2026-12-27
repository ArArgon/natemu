//! The legacy video helper (`[boot.uefi] legacy_video`, docs/design/boot.md "The old video BIOS call"): `legacy_video.c`, an EFI program
//! that `build.rs` compiles and links. The firmware runs it at every start of the machine before its boot options
//! ([`crate::fw_cfg::FwCfg::set_first`]).

pub static PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/legacy_video.efi"));
