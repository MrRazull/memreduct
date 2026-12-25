// Mem Reduct — local resource-header copy for the Rust G1 preview.
//
// Adapted from src/app.h. Identity follows the Rust preview binary and the
// Cargo package version (memreduct-rs.exe, 3.5.3-preview.1); the fixed
// VERSIONINFO tuple keeps the 3.5.3 base because a pre-release suffix cannot
// be represented there. Keep in sync with rust/Cargo.toml and
// rust/src/output.rs (BIN_NAME, PROGRAM_VERSION).

#pragma once

#define APP_NAME L"Mem Reduct"
#ifdef MEMREDUCT_GUI
#define APP_NAME_SHORT L"memreduct-rs-gui"
#else
#define APP_NAME_SHORT L"memreduct-rs"
#endif
#define APP_VERSION L"3.5.3-preview.1"
#define APP_VERSION_RES 3,5,3,0
#define APP_AUTHOR L"Henry++"
#define APP_COPYRIGHT L"(c) 2011-2026 " APP_AUTHOR L". All Rights Reversed."
