//! Core library for the Mem Reduct Rust port (G1 CLI and G2.0 GUI modules).
//!
//! The pure modules (`cli`, `mask`, `plan`, `status`, `output`) hold the G1
//! contract, `win` is the G1 FFI layer, and `backend` maps the ordered plan
//! to safe wrappers from `win`. `src/main.rs` is the thin CLI host.
//!
//! `win`, `g2_lock` and `g2_win_gui` contain the Windows API bindings.
//! `g2_host` decodes two pointer-bearing messages at its window procedure
//! boundary. The GUI is compiled only with `--features gui`.

#![deny(unsafe_code)]

pub mod cli;
pub mod cli_host;
pub mod config;
/// Read-only G2 profile reader: `[memreduct]` into `g2_locale::G2Settings`.
pub mod g2_config;
/// G2 persistence: `StatisticLastReduct` and safe `[memreduct]` INI updates.
pub mod g2_store;
pub mod mask;
pub mod plan;
pub mod status;
pub mod output;
pub mod backend;
pub mod g2_timer;
pub mod g2_icon;
pub mod g2_locale;
pub mod g2_coordinator;
#[allow(unsafe_code)] pub mod g2_lock;
/// GUI preview host and its self-exiting smoke entry points.
/// Compiled only with `--features gui`; linked only into `memreduct-rs-gui`.
#[cfg(feature = "gui")]
pub mod g2_host;
#[cfg(all(windows, feature = "gui"))]
mod g2_dashboard;
#[cfg(all(windows, feature = "gui"))]
mod g2_diagnostics;
#[cfg(all(windows, feature = "gui"))]
mod g2_plan_preview;
#[cfg(all(windows, feature = "gui"))]
mod g2_rules;
#[cfg(all(windows, feature = "gui"))]
mod g2_outcome;
#[cfg(feature = "gui")]
#[allow(unsafe_code)]
pub mod g2_desktop;
#[cfg(feature = "gui")]
pub mod g2_settings_ui;
/// G2 Win32 GUI FFI (window, tray, timers, hooks). Separate from `win`, which
/// stays the G1 non-GUI boundary; this module also carries `unsafe`.
#[allow(unsafe_code)]
pub mod g2_win_gui;

/// G1 non-GUI FFI: memory/privilege/information APIs. Everything it exposes is
/// a safe typed wrapper; G2 GUI FFI lives in `g2_win_gui`.
#[allow(unsafe_code)]
pub mod win;

/// Package version shared by the library and the binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
