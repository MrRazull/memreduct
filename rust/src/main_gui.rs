#![windows_subsystem = "windows"]
//! Windows preview entry point. The FFI and message loop live in the host.

fn main() {
    let exit_code = memreduct_core::g2_host::run_from_args(std::env::args_os().skip(1));
    std::process::exit(exit_code);
}
