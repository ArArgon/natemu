//! The Windows 7 start helper (`[boot.uefi] windows7`, docs/design/boot.md "Windows 7"): `windows7.c`, an EFI program
//! that `build.rs` compiles and links. The firmware runs it at every start of the machine before its boot options
//! ([`crate::fw_cfg::FwCfg::set_first`]).

pub static PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/windows7.efi"));
