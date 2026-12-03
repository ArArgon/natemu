//! natemu's launch format, shared by `natemu` and `natemu-host`: the configuration file and `--set` ([`config`]), the
//! debug keys and their listing ([`debug`], `natemu --help-debug`), and the refusal of the environment variables natemu
//! no longer reads ([`removed`]).
pub mod config;
pub mod debug;
pub mod removed;
