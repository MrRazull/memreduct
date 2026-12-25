//! Build script for the Rust preview executables.
//!
//! Compiles the adapted resource script under `resources/` with the Windows
//! SDK resource compiler (`rc.exe`) and passes the resulting `.res` file to
//! the linker for binary targets. `rc.exe` is a build-time tool only: no C or
//! `routine` code is compiled in or needed at runtime, and there are no new
//! crate dependencies.
//!
//! Resource embedding runs for Windows MSVC targets (`*-pc-windows-msvc`).
//! Other targets skip it with a warning so cross-compilation checks keep
//! working. `RC` may name an explicit `rc.exe`; otherwise it is searched in
//! `PATH` (as prepared by `scripts/rust-env.ps1`).

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/resource.rc");
    println!("cargo:rerun-if-changed=resources/resource.h");
    println!("cargo:rerun-if-changed=resources/app.h");
    println!("cargo:rerun-if-changed=resources/rconfig.h");
    println!("cargo:rerun-if-changed=resources/res/100.ico");
    println!("cargo:rerun-if-changed=resources/res/manifest.xml");
    println!("cargo:rerun-if-env-changed=RC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    if target_os != "windows" || target_env != "msvc" {
        println!(
            "cargo:warning=memreduct-rs: Windows resources are skipped for target \
             {target_arch}-{target_os}-{target_env}; embedding needs the MSVC linker and rc.exe"
        );
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let resources_dir = manifest_dir.join("resources");
    let rc = match find_rc() {
        Ok(rc) => rc,
        Err(message) => panic!("memreduct-rs build: {message}"),
    };

    let pointer_width = env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap_or_default();
    let win_define = if pointer_width == "64" { "_WIN64" } else { "_WIN32" };
    let cli = out_dir.join("memreduct-rs.res");
    compile_resources(&rc, &resources_dir, &cli, win_define, false);
    println!("cargo:rustc-link-arg-bin=memreduct-rs={}", cli.display());
    if env::var_os("CARGO_FEATURE_GUI").is_some() {
        let gui = out_dir.join("memreduct-rs-gui.res");
        compile_resources(&rc, &resources_dir, &gui, win_define, true);
        println!("cargo:rustc-link-arg-bin=memreduct-rs-gui={}", gui.display());
    }
}

fn compile_resources(
    rc: &std::path::Path,
    resources_dir: &std::path::Path,
    resource_file: &std::path::Path,
    win_define: &str,
    gui: bool,
) {
    let mut command = Command::new(rc);
    command.current_dir(resources_dir);
    command.arg("/nologo");
    command.arg("/fo").arg(resource_file);
    command.arg("/d").arg("_UNICODE");
    command.arg("/d").arg("UNICODE");
    command.arg("/d").arg(win_define);
    if gui {
        command.arg("/d").arg("MEMREDUCT_GUI");
    }
    command.arg("/i").arg(resources_dir);
    command.arg(resources_dir.join("resource.rc"));

    let output = match command.output() {
        Ok(output) => output,
        Err(error) => panic!(
            "memreduct-rs build: failed to run rc.exe at {}: {error}. \
             Run scripts/rust-env.ps1 or the MSVC developer environment so rc.exe is in PATH, \
             or point RC at it.",
            rc.display()
        ),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        panic!(
            "memreduct-rs build: rc.exe failed with {}.\n\
             command: {command:?}\n\
             --- rc.exe stdout ---\n{stdout}\n\
             --- rc.exe stderr ---\n{stderr}\n\
             Check that INCLUDE points at the Windows SDK (scripts/rust-env.ps1 sets it) \
             and that RC is a usable resource compiler.",
            output.status
        );
    }
    for line in stdout.lines().chain(stderr.lines()) {
        let line = line.trim();
        if !line.is_empty() {
            println!("cargo:warning=rc.exe: {line}");
        }
    }
    if !resource_file.is_file() {
        panic!(
            "memreduct-rs build: rc.exe reported success but produced no file at {}",
            resource_file.display()
        );
    }
}

/// Return the resource compiler to invoke: `RC` if it names an existing file,
/// otherwise `rc.exe` from `PATH`. A missing tool is a hard build error with
/// actionable text; resources are never silently skipped on Windows MSVC.
fn find_rc() -> Result<PathBuf, String> {
    if let Some(value) = env::var_os("RC") {
        if !value.is_empty() {
            let candidate = PathBuf::from(&value);
            if candidate.is_file() {
                return Ok(candidate);
            }
            // A bare command name in RC is still resolved through PATH below.
            if candidate.components().count() > 1 || candidate.is_absolute() {
                return Err(format!(
                    "RC={} does not point to an existing file",
                    candidate.display()
                ));
            }
        }
    }

    let path_value = env::var_os("PATH").ok_or_else(|| {
        "PATH is not set, so rc.exe cannot be found. Run scripts/rust-env.ps1 (or the MSVC \
         developer environment), or set RC to the full path of rc.exe."
            .to_string()
    })?;

    let mut directories = 0usize;
    for directory in env::split_paths(&path_value) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        directories += 1;
        let candidate = directory.join("rc.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(format!(
        "rc.exe was not found in PATH ({directories} directories searched). Run \
         scripts/rust-env.ps1 (or a Visual Studio developer prompt) so the Windows SDK \
         resource compiler is in PATH and INCLUDE is set, or set RC to the full path of \
         rc.exe. Windows resources cannot be skipped for a Windows MSVC target."
    ))
}
