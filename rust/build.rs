//! Build script for the Mem Reduct executables.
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
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/resource.rc");
    println!("cargo:rerun-if-changed=resources/resource.h");
    println!("cargo:rerun-if-changed=resources/app.h");
    println!("cargo:rerun-if-changed=resources/rconfig.h");
    println!("cargo:rerun-if-changed=resources/res/100.ico");
    println!("cargo:rerun-if-changed=resources/res/manifest.xml");
    println!("cargo:rerun-if-env-changed=RC");

    // Windows Installer compares three fields (8, 8 and 16 bits). PE and
    // assembly versions append a zero revision. Reject versions that would
    // sort differently or collapse into the same installer identity.
    let mut fields = VERSION.split('.');
    assert!(
        fields.next().is_some_and(|s| s.parse::<u8>().is_ok())
            && fields.next().is_some_and(|s| s.parse::<u8>().is_ok())
            && fields.next().is_some_and(|s| s.parse::<u16>().is_ok())
            && fields.next().is_none(),
        "expected an MSI-compatible MAJOR.MINOR.PATCH (max 255.255.65535), got {VERSION}"
    );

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
    compile_resources(&rc, &resources_dir, &out_dir, win_define, "memreduct-rs");
    if env::var_os("CARGO_FEATURE_GUI").is_some() {
        compile_resources(&rc, &resources_dir, &out_dir, win_define, "memreduct-rs-gui");
    }
}

fn compile_resources(
    rc: &std::path::Path,
    resources_dir: &std::path::Path,
    out_dir: &std::path::Path,
    win_define: &str,
    binary: &str,
) {
    // Keep generated inputs separate for each binary and out of the source tree.
    let generated = out_dir.join(binary);
    fs::create_dir_all(&generated).expect("create resource output directory");
    let header = format!(
        "#define APP_NAME_SHORT L\"{binary}\"\n\
         #define APP_VERSION L\"{VERSION}\"\n\
         #define APP_VERSION_RES {},0\n",
        VERSION.replace('.', ",")
    );
    fs::write(generated.join("cargo-version.h"), header).expect("write Cargo version header");
    let manifest = include_str!("resources/res/manifest.xml")
        .replace("@BINARY@", binary)
        .replace("@VERSION@", VERSION);
    fs::write(generated.join("cargo.manifest"), manifest).expect("write application manifest");

    let resource_file = out_dir.join(format!("{binary}.res"));
    let mut command = Command::new(rc);
    command.current_dir(resources_dir);
    command.arg("/nologo");
    command.arg("/fo").arg(&resource_file);
    command.arg("/d").arg("_UNICODE");
    command.arg("/d").arg("UNICODE");
    command.arg("/d").arg(win_define);
    command.arg("/i").arg(&generated);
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
    println!("cargo:rustc-link-arg-bin={binary}={}", resource_file.display());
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
