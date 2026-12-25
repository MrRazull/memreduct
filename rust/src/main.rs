#![windows_subsystem = "windows"]
//! Entry point for the standalone CLI pilot.

fn main() -> std::process::ExitCode {
    memreduct_core::cli_host::run(std::env::args_os().skip(1), false).into()
}
