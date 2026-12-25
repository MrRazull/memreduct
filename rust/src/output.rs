//! Presentation layer for the G1 CLI pilot.
//!
//! This module owns the *user-visible* side of the CLI contract from
//! `src/main.c` and PLAN.md: exit codes `0/1/2/3`, the human-readable and
//! single-object JSON renderings of `status` and `clean`, the help/version/
//! usage texts, stdout vs stderr routing, `--quiet`/`--json` handling and the
//! failure of a closed output channel.
//!
//! It is deliberately pure: nothing here reads the registry, touches the
//! system, calls Windows or decides which regions to clean. Renderers produce
//! `String`s; [`emit`] writes a [`Rendered`] message to a caller-supplied
//! [`std::io::Write`] sink and maps a failed write (including a failed flush)
//! to exit code 1 instead of panicking. A real process entry point only has
//! to pass `stdout`/`stderr` (or console adapters from `win`) and return
//! [`emit`]'s [`ExitCode`] converted to `std::process::ExitCode`.
//!
//! # Contract sources
//!
//! * `src/main.c::_app_cli_status`, `_app_cli_clean`, `_app_cli_help`,
//!   `_app_cli_version`, `_app_cli_usageerror`, `_app_buildcleanupmessage`,
//!   `_app_getregionkey`, `_app_getregionname`;
//! * `src/core.c::mr_json_escape_utf8`;
//! * `tests/core_tests.c::test_json_escape`.
//!
//! # JSON
//!
//! * status: `{"command":"status","totalBytes":…,"usedBytes":…,
//!   "availableBytes":…,"usagePercent":…,"elevated":true|false}`
//! * clean: `{"command":"clean","success":…,"exitCode":0|1|2|3,
//!   "bytesBefore":…,"bytesAfter":…,"bytesReleased":…,"regionCount":…,
//!   "succeededCount":…,"failedCount":…,"skippedCount":…,
//!   "privilegesStatus":"0x%08X","firstError":"0x%08X",
//!   "statsUpdated":…,"regions":[{"key":…,"attempted":…,"succeeded":…,
//!   "status":"0x%08X","durationMs":…}, …]}`
//! * non-admin clean: `{"command":"clean","success":false,"exitCode":3,
//!   "error":"Administrator privileges are required.","regions":[]}`
//!
//! Every rendering ends with `\r\n` exactly like the C `_r_str_printf`
//! templates; human clean output includes the extra `\r\n` that
//! `_app_cli_clean` writes after `_app_buildcleanupmessage`. A successful
//! clean with no failed/skipped lists therefore ends with one `\r\n`; output
//! that has a list ends with the list line's `\r\n` plus the extra one.
//!
//! # Deliberate pilot differences from C (recorded in reports/g1-output.md)
//!
//! * the program version is the Cargo package version
//!   (`3.5.3-preview.1`), not the C `APP_VERSION` (`3.5.3`);
//! * help and usage name the pilot binary `memreduct-rs.exe`, not
//!   `memreduct.exe`;
//! * `StrFormatByteSizeEx` (locale-dependent, called by C for the released
//!   bytes in the human clean message) is replaced by a fixed English binary
//!   formatter [`format_bytes_size`]; the JSON always uses raw byte counts;
//! * a failed write to any stream yields exit code 1, including the clean and
//!   non-admin JSON paths where C ignored the write result;
//! * an optional [`usage_error_json`] helper exists for the pilot, but the
//!   default contract is C's stderr text (see its documentation).

use std::fmt::Write as FmtWrite;
use std::io::Write as IoWrite;

use crate::plan::CleanupPlan;

// ---------------------------------------------------------------------------
// Exit codes
// ---------------------------------------------------------------------------

/// Exit status of a CLI invocation (PLAN.md "Контракт переноса", C
/// `_app_cli_*` return values).
///
/// * `0` success;
/// * `1` cleanup failed or internal error;
/// * `2` invalid command line;
/// * `3` administrator privileges are required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ExitCode {
    Success = 0,
    Failure = 1,
    Usage = 2,
    ElevationRequired = 3,
}

impl ExitCode {
    /// C's `0`.
    pub const SUCCESS: Self = Self::Success;
    /// C's `1`.
    pub const FAILURE: Self = Self::Failure;
    /// C's `2` (`_app_cli_usageerror`).
    pub const USAGE: Self = Self::Usage;
    /// C's `3` (`_app_cli_clean` non-admin / `result.elevation_required`).
    pub const ELEVATION_REQUIRED: Self = Self::ElevationRequired;

    /// Numeric process exit code, exactly the value the C code returns.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Convert a numeric code to an [`ExitCode`], or `None` for values outside
    /// the 0..=3 contract.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Success),
            1 => Some(Self::Failure),
            2 => Some(Self::Usage),
            3 => Some(Self::ElevationRequired),
            _ => None,
        }
    }

    /// `true` only for [`ExitCode::Success`].
    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

impl From<ExitCode> for u8 {
    fn from(code: ExitCode) -> Self {
        code.code()
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(code: ExitCode) -> Self {
        Self::from(code.code())
    }
}

/// Numeric constants mirroring the C return values (`0/1/2/3`).
pub const EXIT_SUCCESS: u8 = ExitCode::Success.code();
pub const EXIT_FAILURE: u8 = ExitCode::Failure.code();
pub const EXIT_USAGE: u8 = ExitCode::Usage.code();
pub const EXIT_ELEVATION_REQUIRED: u8 = ExitCode::ElevationRequired.code();

// ---------------------------------------------------------------------------
// Program identity and texts
// ---------------------------------------------------------------------------

/// Product name printed by C (`g_cli_help`, `_app_cli_version`).
pub const PROGRAM_NAME: &str = "Mem Reduct";
/// File name of the separate G1 pilot binary (Cargo `[[bin]] name`).
pub const BIN_NAME: &str = "memreduct-rs.exe";
/// Package version from Cargo (C uses `APP_VERSION` = `3.5.3`).
pub const PROGRAM_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Help text for the pilot (`--help`), modelled on `g_cli_help` in
/// `src/main.c`.
///
/// Uses the C layout and CRLF line endings, with the pilot identity and
/// the Rust dry-run option.
#[must_use]
pub fn help_text() -> String {
    help_text_for(PROGRAM_VERSION, BIN_NAME)
}

/// Help text with explicit version and executable name.
///
#[must_use]
pub fn help_text_for(version: &str, exe_name: &str) -> String {
    let mut out = String::new();
    let _ = write!(out, "{PROGRAM_NAME} {version}\r\n");
    let _ = write!(out, "Usage: {exe_name} [command] [options]\r\n");
    out.push_str("\r\n");
    out.push_str("Commands:\r\n");
    out.push_str("  -clean, --clean             Clean the regions configured for cleanup.\r\n");
    out.push_str("  -clean:full, --clean:full   Clean all supported regions.\r\n");
    out.push_str("  -status, --status           Show physical memory usage.\r\n");
    out.push_str("  -help, --help, /?           Show this help.\r\n");
    out.push_str("  -version, --version         Show the version.\r\n");
    out.push_str("\r\n");
    out.push_str("Options:\r\n");
    out.push_str("  --json                      Write one JSON object (status and clean).\r\n");
    out.push_str("  -q, --quiet                 Suppress success output (clean only).\r\n");
    out.push_str("  --dry-run                   Show the candidate plan for --clean or --clean:full.\r\n");
    out.push_str("                              No cleanup or elevation. Incompatible with --quiet.\r\n");
    out.push_str("\r\n");
    out.push_str("Exit codes:\r\n");
    out.push_str("  0  success\r\n");
    out.push_str("  1  cleanup failed or internal error\r\n");
    out.push_str("  2  invalid command line\r\n");
    out.push_str("  3  administrator privileges are required\r\n");
    out.push_str("\r\n");
    out.push_str("Command-line cleanup never prompts for elevation and never starts the GUI.\r\n");
    out
}

/// Version text for the pilot (`--version`), C format: `Mem Reduct <ver>\r\n`.
#[must_use]
pub fn version_text() -> String {
    version_text_for(PROGRAM_VERSION)
}

/// Version text with an explicit version string.
#[must_use]
pub fn version_text_for(version: &str) -> String {
    format!("{PROGRAM_NAME} {version}\r\n")
}

/// The two-line usage error C prints to stderr for an invalid command line.
#[must_use]
pub fn usage_error_text() -> String {
    usage_error_text_for(BIN_NAME)
}

/// Usage error text with an explicit executable name.
#[must_use]
pub fn usage_error_text_for(exe_name: &str) -> String {
    format!("Error: invalid command line.\r\nRun {exe_name} --help for usage.\r\n")
}

/// **Optional pilot extension, not part of the C contract.**
///
/// C never emits JSON for an invalid command line: parsing fails before
/// `--json` is known, so `_app_cli_usageerror` always writes the plain
/// two-line text to stderr and returns 2. [`usage_error_output`] keeps that
/// behaviour. This helper exists only so an integrating caller that wants a
/// machine-readable usage error can opt in; it is not used by any default
/// rendering function.
#[must_use]
pub fn usage_error_json() -> String {
    format!(
        "{{\"success\":false,\"exitCode\":{},\"error\":\"Invalid command line.\"}}\r\n",
        ExitCode::Usage.code()
    )
}

/// The C JSON object for a clean attempt without administrator privileges.
///
/// C prints this to **stdout** (not stderr) when `--json` was requested.
pub const CLEAN_ELEVATION_JSON: &str = "{\"command\":\"clean\",\"success\":false,\"exitCode\":3,\"error\":\"Administrator privileges are required.\",\"regions\":[]}\r\n";

/// One-line human error for a clean attempt without administrator privileges.
pub const CLEAN_ELEVATION_TEXT: &str =
    "Error: administrator privileges are required.\r\n";

/// Return the exact non-admin clean JSON object (with CRLF).
#[must_use]
pub fn clean_elevation_json() -> String {
    CLEAN_ELEVATION_JSON.to_owned()
}

/// Why the production Global cleanup lock refused to start a new cleanup.
///
/// `Busy` means another cleaner owns the Global mutex or access to it could
/// not be checked (both are treated as busy). `Unavailable` means the Global
/// objects could not be created/opened, or a lock API failed. In neither case
/// is a cleanup started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanupLockProblem {
    Busy,
    Unavailable,
}

impl CleanupLockProblem {
    /// Machine-readable code used in the JSON object.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Busy => "cleanup_busy",
            Self::Unavailable => "cleanup_lock_unavailable",
        }
    }

    /// One-line human explanation (without CRLF).
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Busy => {
                "Cleanup skipped: another cleanup owns the global cleanup lock or its state could not be checked."
            }
            Self::Unavailable => "Cleanup skipped: the global cleanup lock is unavailable.",
        }
    }
}

/// Output for a cleanup refused by the production Global lock.
///
/// `--json` prints one object on stdout with exit 1, plain text goes to
/// stderr with exit 1, and quiet suppresses the message while preserving the
/// failure exit code. No `CleanView` exists because the plan was not executed.
#[must_use]
pub fn clean_lock_problem_output(problem: CleanupLockProblem, style: OutputStyle) -> Rendered {
    clean_refusal_output(problem.code(), problem.message(), style)
}

pub fn clean_profile_unavailable_output(style: OutputStyle) -> Rendered {
    clean_refusal_output(
        "cleanup_profile_unavailable",
        "Cleanup skipped: the preview profile could not be resolved or read.",
        style,
    )
}

fn clean_refusal_output(code: &str, message: &str, style: OutputStyle) -> Rendered {
    if style.json {
        rendered(
            Stream::Stdout,
            format!(
                "{{\"command\":\"clean\",\"success\":false,\"exitCode\":1,\"error\":\"{}\",\"message\":\"{}\",\"regions\":[]}}\r\n",
                code,
                message
            ),
            ExitCode::Failure,
        )
    } else if style.quiet {
        Rendered::silent(ExitCode::Failure)
    } else {
        rendered(
            Stream::Stderr,
            format!("{message}\r\n"),
            ExitCode::Failure,
        )
    }
}

// ---------------------------------------------------------------------------
// JSON escaping
// ---------------------------------------------------------------------------

/// Escape a Rust string for inclusion **inside** JSON double quotes.
///
/// Mirrors `mr_json_escape_utf8` for every value a Rust `str` can hold:
/// `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t` get short escapes, other characters
/// below U+0020 become `\u00xx` (lower-case hex, like C), and all other
/// characters — including non-ASCII UTF-8 — are emitted verbatim. Rust strings
/// cannot contain unpaired UTF-16 surrogates, so C's U+FFFD replacement for a
/// lone surrogate has no representable input here.
///
/// The returned text does **not** include the surrounding quotes. Use
/// [`json_string`] for a complete quoted JSON string.
#[must_use]
pub fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// A complete JSON string literal (quoted and escaped) for `input`.
#[must_use]
pub fn json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    out.push_str(&json_escape(input));
    out.push('"');
    out
}

/// Lower-case JSON boolean literal, like C's `L"true"`/`L"false"`.
#[must_use]
pub const fn json_bool(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// Format a raw `NTSTATUS` as the C `"0x%08X"` string (upper-case hex, 8
/// digits).
#[must_use]
pub fn format_status(status: u32) -> String {
    format!("0x{status:08X}")
}

// ---------------------------------------------------------------------------
// Human byte formatting (pilot replacement for StrFormatByteSizeEx)
// ---------------------------------------------------------------------------

/// Deterministic English byte size for the human clean message.
///
/// C calls `_r_format_bytesize64` → `StrFormatByteSizeEx`, whose output is
/// locale-dependent. G1 has no localisation, so the pilot uses a fixed
/// English formatter: below 1 KiB integer bytes (`0 bytes`, `1 byte`,
/// `512 bytes`), otherwise 1024-based units with two decimals
/// (`1.00 KB`, `1.50 MB`, … up to `EB`). JSON never uses this function.
#[must_use]
pub fn format_bytes_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];

    if bytes < 1024 {
        return if bytes == 1 {
            "1 byte".to_owned()
        } else {
            format!("{bytes} bytes")
        };
    }

    let mut value = (bytes as f64) / 1024.0;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

/// English region display name for a JSON key, from `_app_getregionname`
/// (`IDS_MEMREGION_*` in `src/resource.rc`). Unknown keys are returned
/// unchanged so no diagnostic information is lost.
#[must_use]
pub fn region_display_name(key: &str) -> &str {
    match key {
        "workingSet" => "Working set",
        "systemFileCache" => "System file cache",
        "modifiedFileCache" => "Modified file cache",
        "modifiedPageList" => "Modified page list",
        "standbyList" => "Standby list",
        "standbyPriority0List" => "Standby list (without priority)",
        "registryCache" => "Registry cache",
        "combineMemoryLists" => "Combine memory lists",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Status view
// ---------------------------------------------------------------------------

/// Values shown by `--status`.
///
/// Fill these from `GlobalMemoryStatusEx` (or the equivalent `win` snapshot):
/// `used_bytes = total_bytes - available_bytes`; `usage_percent` is
/// `dwMemoryLoad` (0..=100). The type does not recompute them, so the
/// displayed numbers — not a second formula — are exactly the captured ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatusView {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub usage_percent: u32,
    pub elevated: bool,
}

impl StatusView {
    /// C `_app_cli_status` JSON branch, including the trailing `\r\n`.
    #[must_use]
    pub fn json(&self) -> String {
        render_status_json(self)
    }

    /// C `_app_cli_status` human branch, including the trailing `\r\n`.
    #[must_use]
    pub fn text(&self) -> String {
        render_status_text(self)
    }
}

/// JSON object for `--status [--json]` (C: `_app_cli_status`).
///
/// Field order matches C:
/// `command`, `totalBytes`, `usedBytes`, `availableBytes`, `usagePercent`,
/// `elevated`.
#[must_use]
pub fn render_status_json(view: &StatusView) -> String {
    format!(
        "{{\"command\":\"status\",\"totalBytes\":{},\"usedBytes\":{},\"availableBytes\":{},\"usagePercent\":{},\"elevated\":{}}}\r\n",
        view.total_bytes,
        view.used_bytes,
        view.available_bytes,
        view.usage_percent,
        json_bool(view.elevated),
    )
}

/// Human status text (C: `_app_cli_status` non-JSON branch).
///
/// The byte counts are printed as raw integers followed by `bytes`, exactly
/// as in C; only `usagePercent` carries a `%` sign and `elevated` is
/// `yes`/`no`.
#[must_use]
pub fn render_status_text(view: &StatusView) -> String {
    format!(
        "Memory status: {}% used\r\nTotal: {} bytes\r\nUsed: {} bytes\r\nAvailable: {} bytes\r\nElevated: {}\r\n",
        view.usage_percent,
        view.total_bytes,
        view.used_bytes,
        view.available_bytes,
        if view.elevated { "yes" } else { "no" },
    )
}

// ---------------------------------------------------------------------------
// Clean view
// ---------------------------------------------------------------------------

/// One region result as printed by `--clean --json` (C
/// `CLEANUP_REGION_RESULT` + `_app_getregionkey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionView {
    /// JSON key from `_app_getregionkey`: `workingSet`, `systemFileCache`,
    /// `modifiedFileCache`, `modifiedPageList`, `standbyList`,
    /// `standbyPriority0List`, `registryCache`, `combineMemoryLists`.
    pub key: String,
    pub attempted: bool,
    pub succeeded: bool,
    /// Raw `NTSTATUS`; JSON prints it as `"0x%08X"`.
    pub status: u32,
    pub duration_ms: u64,
}

impl RegionView {
    /// Construct one region entry.
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        attempted: bool,
        succeeded: bool,
        status: u32,
        duration_ms: u64,
    ) -> Self {
        Self {
            key: key.into(),
            attempted,
            succeeded,
            status,
            duration_ms,
        }
    }
}

/// Values shown by `--clean` / `--clean:full`.
///
/// The caller maps `plan::CleanReport` here (or any equivalent data). In a
/// report produced by C's rules the counts are consistent with the regions
/// list and `exit_code` is 0 only when cleanup succeeded (completed, zero
/// failed, at least one succeeded region); `ElevationRequired` overrides the
/// code when `elevation_required` is set.
///
/// **Success invariant:** [`CleanView::success`] is true only when
/// `exit_code == Success`, `failed_count == 0` and `succeeded_count > 0`.
/// JSON `success` and the human message both use that method, so a
/// malformed view can never be printed as a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanView {
    /// 0 success, 1 cleanup failed/internal error, 3 elevation required.
    /// (2 belongs to invalid command lines, which never reach clean.)
    pub exit_code: ExitCode,
    pub bytes_before: Option<u64>,
    pub bytes_after: Option<u64>,
    pub bytes_released: Option<u64>,
    /// C `region_count`; the count of entries in `regions`.
    pub region_count: u32,
    pub succeeded_count: u32,
    pub failed_count: u32,
    pub skipped_count: u32,
    /// Raw `NTSTATUS` from enabling cleanup privileges (C `privileges_status`).
    pub privileges_status: u32,
    pub privileges_restore_status: Option<u32>,
    pub volume_flush: Option<crate::win::VolumeFlushReport>,
    /// Raw `NTSTATUS` of the first region or privilege restoration error.
    pub first_error: u32,
    /// C `stats_updated`; G1 does not write statistics, so normally `false`.
    pub stats_updated: bool,
    pub regions: Vec<RegionView>,
}

impl CleanView {
    /// `true` only for a genuinely successful cleanup: exit code 0, zero
    /// failed regions and at least one succeeded region. `skipped_count` may
    /// be non-zero. This is C's `_app_cleanup_succeeded` (`completed &&
    /// failed_count == 0 && succeeded_count > 0`) combined with the exit
    /// code that C derives from it.
    #[must_use]
    pub const fn success(&self) -> bool {
        matches!(self.exit_code, ExitCode::Success)
            && self.failed_count == 0
            && self.succeeded_count > 0
    }

    /// C `_app_cli_clean` JSON branch, including the trailing `\r\n`.
    #[must_use]
    pub fn json(&self) -> String {
        render_clean_json(self)
    }

    /// Human clean message (C `_app_buildcleanupmessage` plus the extra
    /// `\r\n` `_app_cli_clean` writes after it).
    #[must_use]
    pub fn text(&self) -> String {
        render_clean_text(self)
    }
}

/// JSON object for `--clean --json` (C: `_app_cli_clean` JSON branch).
///
/// Field order matches C: `command`, `success`, `exitCode`, `bytesBefore`,
/// `bytesAfter`, `bytesReleased`, `regionCount`, `succeededCount`,
/// `failedCount`, `skippedCount`, `privilegesStatus`, `firstError`,
/// `statsUpdated`, `regions`. Numbers are JSON numbers, booleans are JSON
/// booleans and the two status fields are strings formatted `0x%08X`.
/// Missing measurements keep the C-compatible numeric fields and add
/// `memoryReadings` so callers can distinguish those zeroes from measurements.
#[must_use]
pub fn render_clean_json(view: &CleanView) -> String {
    let mut out = String::with_capacity(256 + view.regions.len() * 96);
    let _ = write!(
        out,
        "{{\"command\":\"clean\",\"success\":{},\"exitCode\":{},\"bytesBefore\":{},\"bytesAfter\":{},\"bytesReleased\":{},\"regionCount\":{},\"succeededCount\":{},\"failedCount\":{},\"skippedCount\":{},\"privilegesStatus\":\"{}\",\"firstError\":\"{}\",\"statsUpdated\":{},\"regions\":[",
        json_bool(view.success()),
        view.exit_code.code(),
        view.bytes_before.unwrap_or(0),
        view.bytes_after.unwrap_or(0),
        view.bytes_released.unwrap_or(0),
        view.region_count,
        view.succeeded_count,
        view.failed_count,
        view.skipped_count,
        format_status(view.privileges_status),
        format_status(view.first_error),
        json_bool(view.stats_updated),
    );

    for (index, region) in view.regions.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"key\":{},\"attempted\":{},\"succeeded\":{},\"status\":\"{}\",\"durationMs\":{}}}",
            json_string(&region.key),
            json_bool(region.attempted),
            json_bool(region.succeeded),
            format_status(region.status),
            region.duration_ms,
        );
    }

    out.push(']');
    if let Some(status) = view.privileges_restore_status {
        let _ = write!(out, ",\"privilegesRestoreStatus\":\"{}\"", format_status(status));
    }
    if let Some(volume) = view.volume_flush {
        let _ = write!(
            out,
            ",\"volumeFlush\":{{\"seen\":{},\"opened\":{},\"flushed\":{},\"openFailures\":{},\"flushFailures\":{},\"firstError\":\"{}\",\"enumerationError\":{}}}",
            volume.volumes_seen, volume.volumes_opened, volume.volumes_flushed,
            volume.open_failures, volume.flush_failures,
            format_status(volume.first_error.unwrap_or(0) as u32),
            volume.enumeration_error.map_or(0, |error| error.code()),
        );
    }
    if view.bytes_before.is_none() || view.bytes_after.is_none() {
        let _ = write!(
            out,
            ",\"memoryReadings\":{{\"beforeAvailable\":{},\"afterAvailable\":{}}}",
            view.bytes_before.is_some(),
            view.bytes_after.is_some(),
        );
    }
    out.push_str("}\r\n");
    out
}

/// Human clean message, following `_app_buildcleanupmessage` in `src/main.c`.
///
/// * success — `Memory was released with <size> result.`
/// * partial — `Cleanup partially failed: F of A attempted regions failed.
///   Memory was released with <size> result.`
/// * nothing succeeded — `Cleanup failed: no memory region was cleaned
///   (F attempted).`
///
/// (`A = succeeded_count + failed_count`, the C definition of attempted
/// regions.) Failed regions are listed with their English display name and
/// `0x%08X` status; skipped regions get the "unsupported on this Windows
/// version" list. The message ends with the extra `\r\n` that
/// `_app_cli_clean` writes after the buffer. The success sentence itself has
/// no line terminator, so a clean without failure/skip lists ends with a
/// single `\r\n`; when a list is present its last line's `\r\n` plus the
/// extra one make stdout end in `\r\n\r\n`.
///
/// Success is decided by [`CleanView::success`] (exit code 0 plus the C
/// count conditions), never by `succeeded_count > 0` alone: an exit code of
/// 1 or 3 can therefore never produce the success sentence.
#[must_use]
pub fn render_clean_text(view: &CleanView) -> String {
    let released = view.bytes_released.map_or_else(
        || String::from("Released memory measurement unavailable."),
        |bytes| format!("Memory was released with {} result.", format_bytes_size(bytes)),
    );
    let mut out = String::new();

    if let Some(status) = view.privileges_restore_status.filter(|&status| status != 0) {
        let _ = write!(
            out, "Cleanup failed to restore token privileges ({}). Regions succeeded: {}.",
            format_status(status), view.succeeded_count,
        );
    } else if view.success() {
        if view.bytes_released.is_none() {
            out.push_str("Cleanup completed. ");
        }
        out.push_str(&released);
    } else if view.succeeded_count > 0 {
        let _ = write!(
            out,
            "Cleanup partially failed: {} of {} attempted regions failed. {released}",
            view.failed_count,
            view.succeeded_count.saturating_add(view.failed_count),
        );
    } else {
        let _ = write!(
            out,
            "Cleanup failed: no memory region was cleaned ({} attempted).",
            view.failed_count
        );
    }

    if view.failed_count > 0 {
        out.push_str("\r\n\r\nFailed regions:\r\n");
        for region in &view.regions {
            if region.attempted && !region.succeeded {
                let _ = write!(
                    out,
                    "- {}: {}\r\n",
                    region_display_name(&region.key),
                    format_status(region.status),
                );
            }
        }
    }

    if view.skipped_count > 0 {
        out.push_str("\r\nSkipped regions (unsupported on this Windows version):\r\n");
        for region in &view.regions {
            if !region.attempted {
                let _ = write!(out, "- {}\r\n", region_display_name(&region.key));
            }
        }
    }

    // _app_cli_clean writes the buffer and then a separate L"\r\n".
    out.push_str("\r\n");
    out
}

// ---------------------------------------------------------------------------
// Stream selection: pure plans for every CLI outcome
// ---------------------------------------------------------------------------

/// Output stream of a rendered message. The names match C's stdout/stderr
/// split: ordinary output goes to stdout, usage/elevation errors to stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// The two CLI output modifiers that influence rendering (C
/// `MR_CLI_OPTION_QUIET` / `MR_CLI_OPTION_JSON`). The parser already rejects
/// disallowed combinations; these builders still follow C's branch order
/// (`json` first, then `quiet`) defensively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OutputStyle {
    pub quiet: bool,
    pub json: bool,
}

impl OutputStyle {
    /// Construct a style from the accepted parser flags.
    #[must_use]
    pub const fn new(quiet: bool, json: bool) -> Self {
        Self { quiet, json }
    }
}

/// A rendered CLI output: where the text goes, what it is, and the exit code
/// the invocation should return if writing succeeds.
///
/// `stream == None` means "print nothing" (quiet clean, silent internal
/// failure); `text` is then empty. [`emit`] turns this into an actual write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub stream: Option<Stream>,
    pub text: String,
    pub exit: ExitCode,
}

impl Rendered {
    /// Silent result with an exit code and no bytes.
    #[must_use]
    pub fn silent(exit: ExitCode) -> Self {
        Self {
            stream: None,
            text: String::new(),
            exit,
        }
    }
}

impl From<ExitCode> for Rendered {
    fn from(exit: ExitCode) -> Self {
        Self::silent(exit)
    }
}

fn rendered(stream: Stream, text: String, exit: ExitCode) -> Rendered {
    Rendered {
        stream: Some(stream),
        text,
        exit,
    }
}

/// Print the selected regions in execution order without reporting outcomes.
pub fn cleanup_plan_output(plan: &CleanupPlan, json: bool) -> Rendered {
    let text = if json {
        let regions = plan.regions.iter()
            .map(|region| format!("\"{}\"", region.key()))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            concat!(
                "{{\"command\":\"clean-plan\",\"dryRun\":true,",
                "\"requestedMask\":{},\"configuredMask\":{},\"effectiveMask\":{},",
                "\"unknownBits\":{},\"zeroMaskFallback\":{},\"regions\":[{}]}}\r\n"
            ),
            plan.requested_mask(), plan.request.configured_mask, plan.effective_mask,
            plan.unknown_bits, plan.defaulted, regions
        )
    } else {
        let mut text = format!(
            "Candidate cleanup plan (dry run, no operations performed).\r\nEffective mask: 0x{:02X}\r\n",
            plan.effective_mask
        );
        if plan.unknown_bits != 0 {
            let _ = write!(text, "Ignored mask bits: 0x{:X}\r\n", plan.unknown_bits);
        }
        for region in &plan.regions {
            let _ = write!(text, "  0x{:02X} {}\r\n", region.bit(), region.name());
        }
        text
    };
    rendered(Stream::Stdout, text, ExitCode::Success)
}

pub fn cleanup_plan_profile_unavailable_output(json: bool) -> Rendered {
    let (stream, text) = if json {
        (Stream::Stdout, "{\"command\":\"clean-plan\",\"dryRun\":true,\"error\":\"cleanup_profile_unavailable\"}\r\n")
    } else {
        (Stream::Stderr, "Error: could not read the preview profile for the candidate cleanup plan.\r\n")
    };
    rendered(stream, text.to_owned(), ExitCode::Failure)
}

/// `--help`: help text on stdout, exit 0 (C: `_app_cli_out(g_cli_help)`).
#[must_use]
pub fn help_output() -> Rendered {
    rendered(Stream::Stdout, help_text(), ExitCode::Success)
}

/// `--version`: version text on stdout, exit 0.
#[must_use]
pub fn version_output() -> Rendered {
    rendered(Stream::Stdout, version_text(), ExitCode::Success)
}

/// `--status`: JSON or human text on stdout, exit 0.
///
/// C's branch order: `json` wins; without JSON and with `quiet` the C
/// function returns 0 silently (the parser never accepts `--status --quiet`,
/// but the pure builder honours it); otherwise the human block is printed.
#[must_use]
pub fn status_output(view: &StatusView, style: OutputStyle) -> Rendered {
    if style.json {
        rendered(Stream::Stdout, render_status_json(view), ExitCode::Success)
    } else if style.quiet {
        Rendered::silent(ExitCode::Success)
    } else {
        rendered(Stream::Stdout, render_status_text(view), ExitCode::Success)
    }
}

/// Result of a clean attempt (admin path): JSON or human message on stdout
/// with the view's exit code, or nothing at all in quiet mode (exit code
/// preserved). JSON ignores quiet, as in C.
#[must_use]
pub fn clean_output(view: &CleanView, style: OutputStyle) -> Rendered {
    if style.json {
        rendered(Stream::Stdout, render_clean_json(view), view.exit_code)
    } else if style.quiet {
        Rendered::silent(view.exit_code)
    } else {
        rendered(Stream::Stdout, render_clean_text(view), view.exit_code)
    }
}

/// Clean attempt without administrator privileges (C: `_app_cli_clean`
/// early branch).
///
/// * `--json`: the special error object goes to **stdout**, exit 3;
/// * plain: the one-line error goes to **stderr**, exit 3;
/// * quiet and not JSON: no output at all (C suppresses the error too),
///   exit 3.
#[must_use]
pub fn clean_elevation_required_output(style: OutputStyle) -> Rendered {
    if style.json {
        rendered(
            Stream::Stdout,
            clean_elevation_json(),
            ExitCode::ElevationRequired,
        )
    } else if style.quiet {
        Rendered::silent(ExitCode::ElevationRequired)
    } else {
        rendered(
            Stream::Stderr,
            CLEAN_ELEVATION_TEXT.to_owned(),
            ExitCode::ElevationRequired,
        )
    }
}

/// Invalid command line (C: `_app_cli_usageerror`): the two-line error on
/// stderr, exit 2. C prints this even if `--json` appeared among the
/// arguments, because parsing has already failed; use [`usage_error_json`]
/// only if a caller explicitly wants the optional machine-readable variant.
#[must_use]
pub fn usage_error_output() -> Rendered {
    rendered(Stream::Stderr, usage_error_text(), ExitCode::Usage)
}

/// Internal failure (e.g. the memory snapshot could not be taken): C returns
/// 1 without printing anything. The caller decides whether a diagnostic is
/// needed elsewhere; the CLI contract prints nothing.
#[must_use]
pub fn internal_failure_output() -> Rendered {
    Rendered::silent(ExitCode::Failure)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// Write `text` as UTF-8 bytes by `write_all`. Any I/O error (including a
/// short/zero write reported by `write_all`) is returned, never panicked on.
///
/// This does not flush; [`emit`] does.
///
/// # Errors
///
/// Propagates the error from [`IoWrite::write_all`].
pub fn write_text<W: IoWrite + ?Sized>(writer: &mut W, text: &str) -> std::io::Result<()> {
    writer.write_all(text.as_bytes())
}

/// Write a [`Rendered`] message to the appropriate stream and return the
/// process exit code.
///
/// * no stream/text: returns `rendered.exit` without touching either writer;
/// * stdout message → `stdout`, stderr message → `stderr`;
/// * a write **or flush** failure on the chosen stream → [`ExitCode::Failure`]
///   (1), regardless of `rendered.exit` (closed channel handling; C returned
///   1 for help/version/status but ignored the write result on clean paths —
///   the pilot treats any closed stream as an internal output failure).
///
/// The integrator normally passes `&mut stdout`/`&mut stderr` or locked
/// handles (or UTF-8/console adapters from `win`) and converts the returned
/// [`ExitCode`] into `std::process::ExitCode`.
pub fn emit<OutW, ErrW>(rendered: &Rendered, stdout: &mut OutW, stderr: &mut ErrW) -> ExitCode
where
    OutW: IoWrite,
    ErrW: IoWrite,
{
    let Some(stream) = rendered.stream else {
        return rendered.exit;
    };

    let writer: &mut dyn IoWrite = match stream {
        Stream::Stdout => stdout,
        Stream::Stderr => stderr,
    };

    if write_text(writer, &rendered.text).is_err() || writer.flush().is_err() {
        return ExitCode::Failure;
    }

    rendered.exit
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};

    // ---- a tiny JSON parser used only to prove the output is valid JSON ----

    #[derive(Debug, Clone, PartialEq)]
    enum J {
        Null,
        Bool(bool),
        Num(String),
        Str(String),
        Arr(Vec<J>),
        Obj(Vec<(String, J)>),
    }

    impl J {
        fn get(&self, key: &str) -> &J {
            match self {
                J::Obj(pairs) => pairs
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v)
                    .unwrap_or_else(|| panic!("missing JSON key {key:?}")),
                _ => panic!("not a JSON object"),
            }
        }

        fn keys(&self) -> Vec<&str> {
            match self {
                J::Obj(pairs) => pairs.iter().map(|(k, _)| k.as_str()).collect(),
                _ => panic!("not a JSON object"),
            }
        }

        fn str(&self) -> &str {
            match self {
                J::Str(s) => s,
                other => panic!("not a JSON string: {other:?}"),
            }
        }

        fn num(&self) -> &str {
            match self {
                J::Num(n) => n,
                other => panic!("not a JSON number: {other:?}"),
            }
        }

        fn bool(&self) -> bool {
            match self {
                J::Bool(b) => *b,
                other => panic!("not a JSON boolean: {other:?}"),
            }
        }

        fn arr(&self) -> &[J] {
            match self {
                J::Arr(items) => items,
                other => panic!("not a JSON array: {other:?}"),
            }
        }
    }

    struct P<'a> {
        s: &'a [u8],
        pos: usize,
    }

    impl<'a> P<'a> {
        fn new(input: &'a str) -> Self {
            Self {
                s: input.as_bytes(),
                pos: 0,
            }
        }

        fn ws(&mut self) {
            while matches!(
                self.s.get(self.pos),
                Some(b' ' | b'\t' | b'\r' | b'\n')
            ) {
                self.pos += 1;
            }
        }

        fn parse(mut self) -> Result<J, String> {
            self.ws();
            let value = self.value()?;
            self.ws();
            if self.pos != self.s.len() {
                return Err(format!("trailing bytes at {}", self.pos));
            }
            Ok(value)
        }

        fn value(&mut self) -> Result<J, String> {
            match self.s.get(self.pos).copied() {
                Some(b'{') => self.object(),
                Some(b'[') => self.array(),
                Some(b'"') => self.string().map(J::Str),
                Some(b't') => {
                    self.literal(b"true")?;
                    Ok(J::Bool(true))
                }
                Some(b'f') => {
                    self.literal(b"false")?;
                    Ok(J::Bool(false))
                }
                Some(b'n') => {
                    self.literal(b"null")?;
                    Ok(J::Null)
                }
                Some(b'-' | b'0'..=b'9') => self.number(),
                Some(c) => Err(format!("unexpected byte {c:#x} at {}", self.pos)),
                None => Err("unexpected end of JSON".to_owned()),
            }
        }

        fn literal(&mut self, text: &[u8]) -> Result<(), String> {
            if self.s.get(self.pos..self.pos + text.len()) == Some(text) {
                self.pos += text.len();
                Ok(())
            } else {
                Err(format!("bad literal at {}", self.pos))
            }
        }

        fn object(&mut self) -> Result<J, String> {
            self.pos += 1;
            self.ws();
            let mut pairs = Vec::new();
            if self.s.get(self.pos) == Some(&b'}') {
                self.pos += 1;
                return Ok(J::Obj(pairs));
            }
            loop {
                self.ws();
                let key = self.string()?;
                self.ws();
                if self.s.get(self.pos) != Some(&b':') {
                    return Err(format!("expected ':' at {}", self.pos));
                }
                self.pos += 1;
                self.ws();
                let value = self.value()?;
                pairs.push((key, value));
                self.ws();
                match self.s.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(J::Obj(pairs));
                    }
                    _ => return Err(format!("expected ',' or '}}' at {}", self.pos)),
                }
            }
        }

        fn array(&mut self) -> Result<J, String> {
            self.pos += 1;
            self.ws();
            let mut items = Vec::new();
            if self.s.get(self.pos) == Some(&b']') {
                self.pos += 1;
                return Ok(J::Arr(items));
            }
            loop {
                self.ws();
                items.push(self.value()?);
                self.ws();
                match self.s.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(J::Arr(items));
                    }
                    _ => return Err(format!("expected ',' or ']' at {}", self.pos)),
                }
            }
        }

        fn string(&mut self) -> Result<String, String> {
            if self.s.get(self.pos) != Some(&b'"') {
                return Err(format!("expected string at {}", self.pos));
            }
            self.pos += 1;
            let mut out = String::new();
            loop {
                let byte = *self
                    .s
                    .get(self.pos)
                    .ok_or_else(|| "unterminated string".to_owned())?;
                self.pos += 1;
                match byte {
                    b'"' => return Ok(out),
                    b'\\' => {
                        let esc = *self
                            .s
                            .get(self.pos)
                            .ok_or_else(|| "unterminated escape".to_owned())?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000C}'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let high = self.hex4()?;
                                if (0xD800..=0xDBFF).contains(&high) {
                                    if self.s.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                        return Err("unpaired high surrogate".to_owned());
                                    }
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return Err("bad low surrogate".to_owned());
                                    }
                                    let cp = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                                    out.push(
                                        char::from_u32(cp)
                                            .ok_or_else(|| "bad code point".to_owned())?,
                                    );
                                } else {
                                    out.push(
                                        char::from_u32(high)
                                            .ok_or_else(|| "bad code point".to_owned())?,
                                    );
                                }
                            }
                            _ => return Err("unknown escape".to_owned()),
                        }
                    }
                    0x00..=0x1F => return Err("raw control character in string".to_owned()),
                    _ => {
                        let start = self.pos - 1;
                        let rest = std::str::from_utf8(&self.s[start..])
                            .map_err(|_| "invalid UTF-8 in string".to_owned())?;
                        let ch = rest.chars().next().ok_or_else(|| "bad UTF-8".to_owned())?;
                        out.push(ch);
                        self.pos = start + ch.len_utf8();
                    }
                }
            }
        }

        fn hex4(&mut self) -> Result<u32, String> {
            let bytes = self
                .s
                .get(self.pos..self.pos + 4)
                .ok_or_else(|| "short \\u escape".to_owned())?;
            let text = std::str::from_utf8(bytes).map_err(|_| "bad \\u escape".to_owned())?;
            let value = u32::from_str_radix(text, 16).map_err(|_| "bad hex digits".to_owned())?;
            self.pos += 4;
            Ok(value)
        }

        fn number(&mut self) -> Result<J, String> {
            let start = self.pos;
            while matches!(
                self.s.get(self.pos),
                Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            ) {
                self.pos += 1;
            }
            let text = std::str::from_utf8(&self.s[start..self.pos])
                .map_err(|_| "bad number".to_owned())?;
            text.parse::<f64>().map_err(|_| "bad number".to_owned())?;
            Ok(J::Num(text.to_owned()))
        }
    }

    fn parse_json(text: &str) -> J {
        P::new(text)
            .parse()
            .unwrap_or_else(|error| panic!("invalid JSON: {error}\n{text:?}"))
    }

    // ---- views ---------------------------------------------------------------

    fn status_view() -> StatusView {
        StatusView {
            total_bytes: 17_179_869_184,
            used_bytes: 9_126_402_048,
            available_bytes: 8_053_467_136,
            usage_percent: 53,
            elevated: true,
        }
    }

    fn success_view() -> CleanView {
        CleanView {
            exit_code: ExitCode::Success,
            bytes_before: Some(6_000_000_000),
            bytes_after: Some(5_999_998_976),
            bytes_released: Some(1024),
            region_count: 1,
            succeeded_count: 1,
            failed_count: 0,
            skipped_count: 0,
            privileges_status: 0,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0,
            stats_updated: false,
            regions: vec![RegionView::new("workingSet", true, true, 0, 12)],
        }
    }

    fn mixed_view() -> CleanView {
        CleanView {
            exit_code: ExitCode::Failure,
            bytes_before: Some(1000),
            bytes_after: Some(500),
            bytes_released: Some(500),
            region_count: 4,
            succeeded_count: 1,
            failed_count: 2,
            skipped_count: 1,
            privileges_status: 0xC000_0061,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0xC000_0022,
            stats_updated: false,
            regions: vec![
                RegionView::new("workingSet", true, true, 0, 9),
                RegionView::new("systemFileCache", true, false, 0xC000_0022, 2),
                RegionView::new("modifiedFileCache", true, false, 0xC000_000D, 1),
                RegionView::new("standbyList", false, false, 0xC000_00BB, 0),
            ],
        }
    }

    fn all_failed_view() -> CleanView {
        CleanView {
            exit_code: ExitCode::Failure,
            bytes_before: Some(2000),
            bytes_after: Some(2000),
            bytes_released: Some(0),
            region_count: 2,
            succeeded_count: 0,
            failed_count: 2,
            skipped_count: 0,
            privileges_status: 0,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0xC000_0001,
            stats_updated: false,
            regions: vec![
                RegionView::new("workingSet", true, false, 0xC000_0001, 1),
                RegionView::new("systemFileCache", true, false, 0xC000_0022, 2),
            ],
        }
    }

    fn skipped_only_view() -> CleanView {
        CleanView {
            exit_code: ExitCode::Failure,
            bytes_before: Some(0),
            bytes_after: Some(0),
            bytes_released: Some(0),
            region_count: 1,
            succeeded_count: 0,
            failed_count: 0,
            skipped_count: 1,
            privileges_status: 0,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0,
            stats_updated: false,
            regions: vec![RegionView::new("standbyList", false, false, 0xC000_00BB, 0)],
        }
    }

    // ---- small fake writers --------------------------------------------------

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }
    }

    /// Accepts at most one byte per `write` call: `write_all` must loop.
    struct Trickle {
        data: Vec<u8>,
    }

    impl Write for Trickle {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let take = buf.len().min(1);
            self.data.extend_from_slice(&buf[..take]);
            Ok(take)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Accepts nothing and reports success: `write_all` must turn this into
    /// `ErrorKind::WriteZero`.
    struct ZeroWriter;

    impl Write for ZeroWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Ok(0)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Stores bytes, then fails on `flush` (buffered stream losing data).
    struct FlushFails {
        data: Vec<u8>,
    }

    impl Write for FlushFails {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.data.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush failed"))
        }
    }

    fn run(rendered: &Rendered) -> (ExitCode, String, String) {
        let mut stdout: Vec<u8> = Vec::new();
        let mut stderr: Vec<u8> = Vec::new();
        let code = emit(rendered, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).expect("stdout must be UTF-8"),
            String::from_utf8(stderr).expect("stderr must be UTF-8"),
        )
    }

    // ---- exit codes ----------------------------------------------------------

    #[test]
    fn exit_code_values_match_plan_and_c() {
        assert_eq!(ExitCode::Success.code(), 0);
        assert_eq!(ExitCode::Failure.code(), 1);
        assert_eq!(ExitCode::Usage.code(), 2);
        assert_eq!(ExitCode::ElevationRequired.code(), 3);
        assert_eq!(EXIT_SUCCESS, 0);
        assert_eq!(EXIT_FAILURE, 1);
        assert_eq!(EXIT_USAGE, 2);
        assert_eq!(EXIT_ELEVATION_REQUIRED, 3);
        assert_eq!(u8::from(ExitCode::Success), 0);
        assert_eq!(u8::from(ExitCode::Failure), 1);
        assert_eq!(u8::from(ExitCode::Usage), 2);
        assert_eq!(u8::from(ExitCode::ElevationRequired), 3);
    }

    #[test]
    fn exit_code_roundtrip_and_success_predicate() {
        for code in 0..=3u8 {
            let exit = ExitCode::from_code(code).expect("0..=3 is the contract");
            assert_eq!(exit.code(), code);
            assert_eq!(exit.is_success(), code == 0);
            assert_eq!(exit.is_success(), exit == ExitCode::Success);
        }
        for code in [4u8, 5, 127, 128, 254, 255] {
            assert_eq!(ExitCode::from_code(code), None, "code {code}");
        }
        assert!(ExitCode::SUCCESS.is_success());
        assert!(!ExitCode::FAILURE.is_success());
        assert!(!ExitCode::USAGE.is_success());
        assert!(!ExitCode::ELEVATION_REQUIRED.is_success());

        // Conversion to std::process::ExitCode exists and preserves the value
        // (its numeric value is opaque, but Debug differs per variant).
        let process: std::process::ExitCode = ExitCode::Usage.into();
        assert!(format!("{process:?}").contains('2'));
    }

    // ---- JSON escaping -------------------------------------------------------

    #[test]
    fn json_escape_ported_from_c_tests() {
        // Values from tests/core_tests.c::test_json_escape (without the C NUL
        // terminator, which Rust strings do not carry).
        assert_eq!(json_escape(""), "");
        assert_eq!(json_escape("abc"), "abc");
        assert_eq!(
            json_escape("a\"b\\c\n\t\r\u{0008}\u{000C}"),
            "a\\\"b\\\\c\\n\\t\\r\\b\\f"
        );
        assert_eq!(json_escape("\u{0001}\u{001F}"), "\\u0001\\u001f");
        assert_eq!(json_escape("Ж"), "Ж");
        assert_eq!(json_escape("Ж").as_bytes(), b"\xD0\x96");
        assert_eq!(json_escape("€").as_bytes(), b"\xE2\x82\xAC");
        assert_eq!(json_escape("😀").as_bytes(), b"\xF0\x9F\x98\x80");
        assert_eq!(
            json_escape("quote=\" slash=\\ line=\n"),
            "quote=\\\" slash=\\\\ line=\\n"
        );
    }

    #[test]
    fn json_escape_control_characters_and_printable_unicode() {
        assert_eq!(json_escape("\u{0000}"), "\\u0000");
        assert_eq!(json_escape("\u{000B}"), "\\u000b");
        assert_eq!(json_escape("\u{000E}"), "\\u000e");
        assert_eq!(json_escape("\u{001E}"), "\\u001e");
        // C does not escape DEL, U+2028/U+2029 or '/'.
        assert_eq!(json_escape("\u{007F}"), "\u{007F}");
        assert_eq!(json_escape("/"), "/");
        assert_eq!(json_escape("\u{2028}\u{2029}"), "\u{2028}\u{2029}");
        // Valid pair of non-BMP code points survives untouched.
        assert_eq!(json_escape("a😀€Жz"), "a😀€Жz");
    }

    #[test]
    fn json_escape_roundtrips_through_a_json_parser() {
        let samples = [
            "",
            "plain",
            "quote \" and slash \\ and /",
            "line1\nline2\r\n\ttab\0nul",
            "\u{0001}\u{001f}\u{007f}",
            "Журнал — ёлка",
            "€ 😀 𝄞",
            "region\"key\\with\nnewline",
        ];
        for sample in samples {
            let text = format!("\"{}\"", json_escape(sample));
            assert_eq!(parse_json(&text), J::Str(sample.to_owned()), "{sample:?}");
            assert_eq!(json_string(sample), text);
        }
    }

    #[test]
    fn json_string_quotes_and_escapes() {
        assert_eq!(json_string("abc"), "\"abc\"");
        assert_eq!(json_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        assert_eq!(json_string("Ж"), "\"Ж\"");
    }

    // ---- status --------------------------------------------------------------

    #[test]
    fn status_json_is_exact_c_shape() {
        let text = render_status_json(&status_view());
        assert_eq!(
            text,
            "{\"command\":\"status\",\"totalBytes\":17179869184,\"usedBytes\":9126402048,\"availableBytes\":8053467136,\"usagePercent\":53,\"elevated\":true}\r\n"
        );
        let json = parse_json(&text);
        assert_eq!(
            json.keys(),
            ["command", "totalBytes", "usedBytes", "availableBytes", "usagePercent", "elevated"]
        );
        assert_eq!(json.get("command").str(), "status");
        assert_eq!(json.get("totalBytes").num(), "17179869184");
        assert_eq!(json.get("usedBytes").num(), "9126402048");
        assert_eq!(json.get("availableBytes").num(), "8053467136");
        assert_eq!(json.get("usagePercent").num(), "53");
        assert_eq!(json.get("elevated").bool(), true);
        assert_eq!(json.keys().len(), 6);
        assert_eq!(status_view().json(), text);
    }

    #[test]
    fn status_json_handles_false_and_zero_values() {
        let view = StatusView {
            total_bytes: 0,
            used_bytes: 0,
            available_bytes: 0,
            usage_percent: 0,
            elevated: false,
        };
        let json = parse_json(&render_status_json(&view));
        assert_eq!(json.get("command").str(), "status");
        assert_eq!(json.get("totalBytes").num(), "0");
        assert_eq!(json.get("usagePercent").num(), "0");
        assert_eq!(json.get("elevated").bool(), false);
    }

    #[test]
    fn status_text_is_exact_c_shape() {
        let text = render_status_text(&status_view());
        assert_eq!(
            text,
            "Memory status: 53% used\r\nTotal: 17179869184 bytes\r\nUsed: 9126402048 bytes\r\nAvailable: 8053467136 bytes\r\nElevated: yes\r\n"
        );
        assert_eq!(status_view().text(), text);

        let plain = StatusView {
            elevated: false,
            ..status_view()
        };
        let text = render_status_text(&plain);
        assert!(text.ends_with("Elevated: no\r\n"));
        assert!(text.contains("Memory status: 53% used\r\n"));
    }

    #[test]
    fn status_output_style_matrix() {
        let view = status_view();

        let normal = status_output(&view, OutputStyle::default());
        assert_eq!(normal.stream, Some(Stream::Stdout));
        assert_eq!(normal.exit, ExitCode::Success);
        assert_eq!(normal.text, render_status_text(&view));

        let json = status_output(&view, OutputStyle::new(false, true));
        assert_eq!(json.stream, Some(Stream::Stdout));
        assert_eq!(json.exit, ExitCode::Success);
        assert_eq!(json.text, render_status_json(&view));

        // Unreachable via the parser, but C's _app_cli_status would return 0
        // silently for quiet and would print JSON when both flags are set.
        let quiet = status_output(&view, OutputStyle::new(true, false));
        assert_eq!(quiet, Rendered::silent(ExitCode::Success));
        let both = status_output(&view, OutputStyle::new(true, true));
        assert_eq!(both.text, render_status_json(&view));
        assert_eq!(both.stream, Some(Stream::Stdout));
    }

    // ---- clean JSON ----------------------------------------------------------

    #[test]
    fn clean_json_success_is_exact_c_shape() {
        let text = render_clean_json(&success_view());
        assert_eq!(
            text,
            "{\"command\":\"clean\",\"success\":true,\"exitCode\":0,\"bytesBefore\":6000000000,\"bytesAfter\":5999998976,\"bytesReleased\":1024,\"regionCount\":1,\"succeededCount\":1,\"failedCount\":0,\"skippedCount\":0,\"privilegesStatus\":\"0x00000000\",\"firstError\":\"0x00000000\",\"statsUpdated\":false,\"regions\":[{\"key\":\"workingSet\",\"attempted\":true,\"succeeded\":true,\"status\":\"0x00000000\",\"durationMs\":12}]}\r\n"
        );
        assert_eq!(success_view().json(), text);

        let json = parse_json(&text);
        assert_eq!(
            json.keys(),
            [
                "command",
                "success",
                "exitCode",
                "bytesBefore",
                "bytesAfter",
                "bytesReleased",
                "regionCount",
                "succeededCount",
                "failedCount",
                "skippedCount",
                "privilegesStatus",
                "firstError",
                "statsUpdated",
                "regions"
            ]
        );
        assert_eq!(json.get("command").str(), "clean");
        assert_eq!(json.get("success").bool(), true);
        assert_eq!(json.get("exitCode").num(), "0");
        assert_eq!(json.get("bytesBefore").num(), "6000000000");
        assert_eq!(json.get("bytesAfter").num(), "5999998976");
        assert_eq!(json.get("bytesReleased").num(), "1024");
        assert_eq!(json.get("regionCount").num(), "1");
        assert_eq!(json.get("succeededCount").num(), "1");
        assert_eq!(json.get("failedCount").num(), "0");
        assert_eq!(json.get("skippedCount").num(), "0");
        assert_eq!(json.get("privilegesStatus").str(), "0x00000000");
        assert_eq!(json.get("firstError").str(), "0x00000000");
        assert_eq!(json.get("statsUpdated").bool(), false);

        let regions = json.get("regions").arr();
        assert_eq!(regions.len(), 1);
        let region = &regions[0];
        assert_eq!(
            region.keys(),
            ["key", "attempted", "succeeded", "status", "durationMs"]
        );
        assert_eq!(region.get("key").str(), "workingSet");
        assert_eq!(region.get("attempted").bool(), true);
        assert_eq!(region.get("succeeded").bool(), true);
        assert_eq!(region.get("status").str(), "0x00000000");
        assert_eq!(region.get("durationMs").num(), "12");
    }

    #[test]
    fn clean_json_partial_failure_is_exact_c_shape_and_types() {
        let text = render_clean_json(&mixed_view());
        assert_eq!(
            text,
            "{\"command\":\"clean\",\"success\":false,\"exitCode\":1,\"bytesBefore\":1000,\"bytesAfter\":500,\"bytesReleased\":500,\"regionCount\":4,\"succeededCount\":1,\"failedCount\":2,\"skippedCount\":1,\"privilegesStatus\":\"0xC0000061\",\"firstError\":\"0xC0000022\",\"statsUpdated\":false,\"regions\":[{\"key\":\"workingSet\",\"attempted\":true,\"succeeded\":true,\"status\":\"0x00000000\",\"durationMs\":9},{\"key\":\"systemFileCache\",\"attempted\":true,\"succeeded\":false,\"status\":\"0xC0000022\",\"durationMs\":2},{\"key\":\"modifiedFileCache\",\"attempted\":true,\"succeeded\":false,\"status\":\"0xC000000D\",\"durationMs\":1},{\"key\":\"standbyList\",\"attempted\":false,\"succeeded\":false,\"status\":\"0xC00000BB\",\"durationMs\":0}]}\r\n"
        );
        let json = parse_json(&text);
        assert_eq!(json.get("success").bool(), false);
        assert_eq!(json.get("exitCode").num(), "1");
        assert_eq!(json.get("regionCount").num(), "4");
        assert_eq!(json.get("succeededCount").num(), "1");
        assert_eq!(json.get("failedCount").num(), "2");
        assert_eq!(json.get("skippedCount").num(), "1");
        assert_eq!(json.get("privilegesStatus").str(), "0xC0000061");
        assert_eq!(json.get("firstError").str(), "0xC0000022");
        let regions = json.get("regions").arr();
        assert_eq!(regions.len(), 4);
        assert_eq!(regions[2].get("key").str(), "modifiedFileCache");
        assert_eq!(regions[2].get("status").str(), "0xC000000D");
        assert_eq!(regions[3].get("attempted").bool(), false);
        assert_eq!(regions[3].get("durationMs").num(), "0");
    }

    #[test]
    fn clean_json_empty_regions_and_key_escaping() {
        let mut view = success_view();
        view.regions.clear();
        view.region_count = 0;
        view.succeeded_count = 0;
        let text = render_clean_json(&view);
        assert!(text.ends_with("\"regions\":[]}\r\n"), "{text}");
        let json = parse_json(&text);
        assert_eq!(json.get("regions").arr().len(), 0);

        // Keys are data too: quotes, backslashes and control characters must
        // not break the JSON even though C inserted _app_getregionkey raw.
        let mut view = mixed_view();
        view.regions = vec![RegionView::new("weird\"key\\\n\t\u{0001}", true, false, 0x8000_0001, 3)];
        let text = render_clean_json(&view);
        let json = parse_json(&text);
        assert_eq!(
            json.get("regions").arr()[0].get("key").str(),
            "weird\"key\\\n\t\u{0001}"
        );
        assert_eq!(json.get("regions").arr()[0].get("status").str(), "0x80000001");
    }

    #[test]
    fn hex_status_format_is_upper_case_eight_digits() {
        assert_eq!(format_status(0), "0x00000000");
        assert_eq!(format_status(0xA), "0x0000000A");
        assert_eq!(format_status(0xC000_0022), "0xC0000022");
        assert_eq!(format_status(u32::MAX), "0xFFFFFFFF");
    }

    #[test]
    fn success_true_only_for_exit_zero_with_real_success() {
        let ok = success_view();
        assert_eq!(ok.exit_code, ExitCode::Success);
        assert!(ok.success());
        assert_eq!(parse_json(&ok.json()).get("success").bool(), true);

        // Non-zero exit codes never report success, regardless of counts.
        for exit in [ExitCode::Failure, ExitCode::Usage, ExitCode::ElevationRequired] {
            let mut view = success_view();
            view.exit_code = exit;
            assert!(!view.success(), "{exit:?}");
            let json = parse_json(&view.json());
            assert_eq!(json.get("success").bool(), false, "{exit:?}");
            assert_eq!(json.get("exitCode").num(), exit.code().to_string());
            let text = render_clean_text(&view);
            assert!(
                !text.starts_with("Memory was released"),
                "no false success for {exit:?}: {text:?}"
            );
        }

        // exit code 0 is necessary but not sufficient for a malformed view.
        let mut zero_succeeded = success_view();
        zero_succeeded.succeeded_count = 0;
        zero_succeeded.failed_count = 0;
        assert!(!zero_succeeded.success());
        assert_eq!(parse_json(&zero_succeeded.json()).get("success").bool(), false);
        assert!(render_clean_text(&zero_succeeded).starts_with("Cleanup failed:"));

        let mut has_failure = success_view();
        has_failure.succeeded_count = 2;
        has_failure.failed_count = 1;
        assert!(!has_failure.success());
        assert_eq!(parse_json(&has_failure.json()).get("success").bool(), false);
        assert!(render_clean_text(&has_failure).starts_with("Cleanup partially failed:"));

        // A skipped region does not veto success when everything attempted
        // succeeded (C: failed_count == 0 && succeeded_count > 0).
        let mut with_skip = success_view();
        with_skip.region_count = 2;
        with_skip.skipped_count = 1;
        with_skip.regions.push(RegionView::new("standbyList", false, false, 0xC000_00BB, 0));
        assert!(with_skip.success());
        assert_eq!(parse_json(&with_skip.json()).get("success").bool(), true);
        assert_eq!(parse_json(&with_skip.json()).get("skippedCount").num(), "1");
    }

    // ---- clean human text ----------------------------------------------------

    #[test]
    fn clean_text_success_is_exact_c_message_plus_extra_crlf() {
        let text = render_clean_text(&success_view());
        // The success sentence has no CRLF of its own; only the separate
        // L"\r\n" from _app_cli_clean follows it.
        assert_eq!(text, "Memory was released with 1.00 KB result.\r\n");
        assert_eq!(success_view().text(), text);
    }

    #[test]
    fn clean_text_partial_failure_lists_failed_and_skipped() {
        let text = render_clean_text(&mixed_view());
        assert_eq!(
            text,
            "Cleanup partially failed: 2 of 3 attempted regions failed. Memory was released with 500 bytes result.\r\n\r\nFailed regions:\r\n- System file cache: 0xC0000022\r\n- Modified file cache: 0xC000000D\r\n\r\nSkipped regions (unsupported on this Windows version):\r\n- Standby list\r\n\r\n"
        );
    }

    #[test]
    fn clean_text_total_failure_and_skipped_only() {
        assert_eq!(
            render_clean_text(&all_failed_view()),
            "Cleanup failed: no memory region was cleaned (2 attempted).\r\n\r\nFailed regions:\r\n- Working set: 0xC0000001\r\n- System file cache: 0xC0000022\r\n\r\n"
        );
        // C uses a single CRLF before the skipped header when no failed list
        // precedes it; the caller's trailing CRLF makes the final blank line.
        assert_eq!(
            render_clean_text(&skipped_only_view()),
            "Cleanup failed: no memory region was cleaned (0 attempted).\r\nSkipped regions (unsupported on this Windows version):\r\n- Standby list\r\n\r\n"
        );
    }

    #[test]
    fn clean_text_empty_plan_has_no_lists() {
        let mut view = skipped_only_view();
        view.region_count = 0;
        view.skipped_count = 0;
        view.regions.clear();
        assert_eq!(
            render_clean_text(&view),
            "Cleanup failed: no memory region was cleaned (0 attempted).\r\n"
        );
    }

    #[test]
    fn clean_text_unknown_region_key_is_kept() {
        let mut view = success_view();
        view.exit_code = ExitCode::Failure;
        view.succeeded_count = 0;
        view.failed_count = 1;
        view.regions = vec![RegionView::new("futureRegion", true, false, 0xC000_0001, 1)];
        assert!(render_clean_text(&view).contains("- futureRegion: 0xC0000001\r\n"));
    }

    #[test]
    fn clean_text_unexpected_exit_with_successful_counts_does_not_claim_success() {
        let mut view = success_view();
        view.exit_code = ExitCode::ElevationRequired;
        let text = render_clean_text(&view);
        assert!(!text.starts_with("Memory was released"), "{text}");
        assert!(text.starts_with("Cleanup partially failed: 0 of 1 attempted regions failed."));
    }

    #[test]
    fn bytes_formatter_is_fixed_english_binary() {
        assert_eq!(format_bytes_size(0), "0 bytes");
        assert_eq!(format_bytes_size(1), "1 byte");
        assert_eq!(format_bytes_size(512), "512 bytes");
        assert_eq!(format_bytes_size(1023), "1023 bytes");
        assert_eq!(format_bytes_size(1024), "1.00 KB");
        assert_eq!(format_bytes_size(1536), "1.50 KB");
        assert_eq!(format_bytes_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes_size(1024 * 1024 * 1024), "1.00 GB");
        assert_eq!(format_bytes_size(3 * 1024 * 1024 * 1024), "3.00 GB");
        assert_eq!(format_bytes_size(1 << 60), "1.00 EB");
        assert_eq!(format_bytes_size(u64::MAX), "16.00 EB");
        // Free function used by the human clean message.
        let mut view = success_view();
        view.bytes_released = Some(2 * 1024 * 1024);
        assert!(render_clean_text(&view).starts_with("Memory was released with 2.00 MB result."));
    }

    #[test]
    fn region_display_names_match_resource_rc() {
        let pairs = [
            ("workingSet", "Working set"),
            ("systemFileCache", "System file cache"),
            ("modifiedFileCache", "Modified file cache"),
            ("modifiedPageList", "Modified page list"),
            ("standbyList", "Standby list"),
            ("standbyPriority0List", "Standby list (without priority)"),
            ("registryCache", "Registry cache"),
            ("combineMemoryLists", "Combine memory lists"),
            ("futureRegion", "futureRegion"),
        ];
        for (key, name) in pairs {
            assert_eq!(region_display_name(key), name, "{key}");
        }
    }

    // ---- routing, quiet, JSON, errors ---------------------------------------

    #[test]
    fn help_version_and_usage_texts_are_exact() {
        assert_eq!(PROGRAM_VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(version_text(), "Mem Reduct 3.5.3-preview.1\r\n");

        let expected_help = "Mem Reduct 3.5.3-preview.1\r\nUsage: memreduct-rs.exe [command] [options]\r\n\r\nCommands:\r\n  -clean, --clean             Clean the regions configured for cleanup.\r\n  -clean:full, --clean:full   Clean all supported regions.\r\n  -status, --status           Show physical memory usage.\r\n  -help, --help, /?           Show this help.\r\n  -version, --version         Show the version.\r\n\r\nOptions:\r\n  --json                      Write one JSON object (status and clean).\r\n  -q, --quiet                 Suppress success output (clean only).\r\n\r\nExit codes:\r\n  0  success\r\n  1  cleanup failed or internal error\r\n  2  invalid command line\r\n  3  administrator privileges are required\r\n\r\nCommand-line cleanup never prompts for elevation and never starts the GUI.\r\n";
        let expected_help = expected_help.replace(
            "\r\nExit codes:\r\n",
            concat!(
                "  --dry-run                   Show the candidate plan for --clean or --clean:full.\r\n",
                "                              No cleanup or elevation. Incompatible with --quiet.\r\n",
                "\r\nExit codes:\r\n"
            ),
        );
        assert_eq!(help_text(), expected_help);
        assert_eq!(help_text(),
            help_text_for(PROGRAM_VERSION, BIN_NAME));
        for unsupported in ["--mask", "--info"] {
            assert!(!help_text().contains(unsupported), "{unsupported}");
        }
        assert!(help_text().contains("--clean:full"));
        assert!(help_text().contains("Exit codes:\r\n"));
        assert_eq!(usage_error_text(),
            "Error: invalid command line.\r\nRun memreduct-rs.exe --help for usage.\r\n");

        // The same layout supports an explicit version and executable name.
        let c_help = help_text_for("3.5.3", "memreduct.exe");
        assert!(c_help.starts_with("Mem Reduct 3.5.3\r\nUsage: memreduct.exe [command] [options]\r\n"));
        assert_eq!(c_help.replace("3.5.3", "3.5.3-preview.1").replace("memreduct.exe", "memreduct-rs.exe"), expected_help);
        assert_eq!(version_text_for("3.5.3"), "Mem Reduct 3.5.3\r\n");
        assert_eq!(usage_error_text_for("memreduct.exe"),
            "Error: invalid command line.\r\nRun memreduct.exe --help for usage.\r\n");
    }

    #[test]
    fn usage_error_goes_to_stderr_with_exit_two() {
        let rendered = usage_error_output();
        assert_eq!(rendered.stream, Some(Stream::Stderr));
        assert_eq!(rendered.exit, ExitCode::Usage);
        assert_eq!(rendered.text, usage_error_text());
        let (code, stdout, stderr) = run(&rendered);
        assert_eq!(code, ExitCode::Usage);
        assert_eq!(stdout, "");
        assert_eq!(stderr, usage_error_text());
    }

    #[test]
    fn help_and_version_go_to_stdout_with_exit_zero() {
        let (code, stdout, stderr) = run(&help_output());
        assert_eq!(code, ExitCode::Success);
        assert_eq!(stdout, help_text());
        assert_eq!(stderr, "");

        let (code, stdout, stderr) = run(&version_output());
        assert_eq!(code, ExitCode::Success);
        assert_eq!(stdout, version_text());
        assert_eq!(stderr, "");
    }

    #[test]
    fn non_admin_clean_json_goes_to_stdout_even_for_quiet() {
        let normal = clean_elevation_required_output(OutputStyle::default());
        assert_eq!(normal.stream, Some(Stream::Stderr));
        assert_eq!(normal.exit, ExitCode::ElevationRequired);
        assert_eq!(normal.text, CLEAN_ELEVATION_TEXT);
        let (code, stdout, stderr) = run(&normal);
        assert_eq!(code, ExitCode::ElevationRequired);
        assert_eq!(stdout, "");
        assert_eq!(stderr, "Error: administrator privileges are required.\r\n");

        let json = clean_elevation_required_output(OutputStyle::new(false, true));
        assert_eq!(json.stream, Some(Stream::Stdout));
        assert_eq!(json.exit, ExitCode::ElevationRequired);
        assert_eq!(json.text,
            "{\"command\":\"clean\",\"success\":false,\"exitCode\":3,\"error\":\"Administrator privileges are required.\",\"regions\":[]}\r\n");
        assert_eq!(json.text, CLEAN_ELEVATION_JSON);
        let parsed = parse_json(&json.text);
        assert_eq!(parsed.keys(), ["command", "success", "exitCode", "error", "regions"]);
        assert_eq!(parsed.get("command").str(), "clean");
        assert_eq!(parsed.get("success").bool(), false);
        assert_eq!(parsed.get("exitCode").num(), "3");
        assert_eq!(parsed.get("error").str(), "Administrator privileges are required.");
        assert_eq!(parsed.get("regions").arr().len(), 0);
        let (code, stdout, stderr) = run(&json);
        assert_eq!(code, ExitCode::ElevationRequired);
        assert_eq!(stdout, CLEAN_ELEVATION_JSON);
        assert_eq!(stderr, "");

        // C's _app_cli_clean: quiet (non-JSON) suppresses the error text too.
        let quiet = clean_elevation_required_output(OutputStyle::new(true, false));
        assert_eq!(quiet, Rendered::silent(ExitCode::ElevationRequired));
        let (code, stdout, stderr) = run(&quiet);
        assert_eq!(code, ExitCode::ElevationRequired);
        assert_eq!(stdout, "");
        assert_eq!(stderr, "");

        // Branch order is json first, as in C.
        let both = clean_elevation_required_output(OutputStyle::new(true, true));
        assert_eq!(both.stream, Some(Stream::Stdout));
        assert_eq!(both.text, CLEAN_ELEVATION_JSON);
    }

    #[test]
    fn lock_problem_outputs_are_failure_and_honour_json_and_quiet() {
        let busy = clean_lock_problem_output(CleanupLockProblem::Busy, OutputStyle::default());
        assert_eq!(busy.stream, Some(Stream::Stderr));
        assert_eq!(busy.exit, ExitCode::Failure);
        assert_eq!(
            busy.text,
            "Cleanup skipped: another cleanup owns the global cleanup lock or its state could not be checked.\r\n"
        );
        let (code, stdout, stderr) = run(&busy);
        assert_eq!(code, ExitCode::Failure);
        assert_eq!(stdout, "");
        assert_eq!(stderr, busy.text);

        let unavailable = clean_lock_problem_output(
            CleanupLockProblem::Unavailable,
            OutputStyle::new(false, true),
        );
        assert_eq!(unavailable.stream, Some(Stream::Stdout));
        assert_eq!(unavailable.exit, ExitCode::Failure);
        let parsed = parse_json(&unavailable.text);
        assert_eq!(parsed.keys(), ["command", "success", "exitCode", "error", "message", "regions"]);
        assert_eq!(parsed.get("command").str(), "clean");
        assert_eq!(parsed.get("success").bool(), false);
        assert_eq!(parsed.get("exitCode").num(), "1");
        assert_eq!(parsed.get("error").str(), "cleanup_lock_unavailable");
        assert_eq!(parsed.get("regions").arr().len(), 0);

        let quiet_busy = clean_lock_problem_output(
            CleanupLockProblem::Busy,
            OutputStyle::new(true, false),
        );
        assert_eq!(quiet_busy, Rendered::silent(ExitCode::Failure));
        let quiet_json = clean_lock_problem_output(
            CleanupLockProblem::Busy,
            OutputStyle::new(true, true),
        );
        assert_eq!(quiet_json.stream, Some(Stream::Stdout));
        assert!(quiet_json.text.contains("\"error\":\"cleanup_busy\""));
    }

    #[test]
    fn clean_output_matrix_honours_json_and_quiet() {
        let ok = success_view();
        let human = clean_output(&ok, OutputStyle::default());
        assert_eq!(human.stream, Some(Stream::Stdout));
        assert_eq!(human.exit, ExitCode::Success);
        assert_eq!(human.text, "Memory was released with 1.00 KB result.\r\n");

        let json = clean_output(&ok, OutputStyle::new(false, true));
        assert_eq!(json.stream, Some(Stream::Stdout));
        assert_eq!(json.exit, ExitCode::Success);
        assert_eq!(json.text, render_clean_json(&ok));

        // Quiet suppresses the whole human output, not the exit code.
        let quiet_ok = clean_output(&ok, OutputStyle::new(true, false));
        assert_eq!(quiet_ok, Rendered::silent(ExitCode::Success));

        let failed = mixed_view();
        let quiet_failed = clean_output(&failed, OutputStyle::new(true, false));
        assert_eq!(quiet_failed, Rendered::silent(ExitCode::Failure));
        let failed_human = clean_output(&failed, OutputStyle::default());
        assert_eq!(failed_human.exit, ExitCode::Failure);
        assert_eq!(failed_human.stream, Some(Stream::Stdout));
        assert!(failed_human.text.contains("Cleanup partially failed: 2 of 3"));
        // Even in JSON mode quiet cannot suppress the object.
        let failed_json = clean_output(&failed, OutputStyle::new(true, true));
        assert_eq!(failed_json.stream, Some(Stream::Stdout));
        assert_eq!(failed_json.text, render_clean_json(&failed));
        assert_eq!(failed_json.exit, ExitCode::Failure);
    }

    #[test]
    fn emit_routes_each_outcome_to_the_right_stream() {
        let status = status_view();
        let ok = success_view();
        let mixed = mixed_view();

        let cases: Vec<(Rendered, ExitCode, bool)> = vec![
            // (rendered, expected code, expect stdout rather than stderr)
            (help_output(), ExitCode::Success, true),
            (version_output(), ExitCode::Success, true),
            (status_output(&status, OutputStyle::default()), ExitCode::Success, true),
            (status_output(&status, OutputStyle::new(false, true)), ExitCode::Success, true),
            (clean_output(&ok, OutputStyle::default()), ExitCode::Success, true),
            (clean_output(&ok, OutputStyle::new(false, true)), ExitCode::Success, true),
            (clean_output(&mixed, OutputStyle::default()), ExitCode::Failure, true),
            (clean_output(&mixed, OutputStyle::new(false, true)), ExitCode::Failure, true),
            (clean_elevation_required_output(OutputStyle::default()), ExitCode::ElevationRequired, false),
            (clean_elevation_required_output(OutputStyle::new(false, true)), ExitCode::ElevationRequired, true),
            (usage_error_output(), ExitCode::Usage, false),
            (internal_failure_output(), ExitCode::Failure, true),
        ];

        for (rendered, expected_code, stdout_expected) in cases {
            let (code, stdout, stderr) = run(&rendered);
            assert_eq!(code, expected_code, "rendered = {rendered:?}");
            if rendered.stream == Some(Stream::Stdout) {
                assert_eq!(stdout, rendered.text);
                assert_eq!(stderr, "");
            } else if rendered.stream == Some(Stream::Stderr) {
                assert_eq!(stderr, rendered.text);
                assert_eq!(stdout, "");
            } else {
                assert_eq!(stdout, "");
                assert_eq!(stderr, "");
            }
            if stdout_expected && rendered.stream.is_some() {
                assert_eq!(rendered.stream, Some(Stream::Stdout));
            }
        }

        // Silent outcomes touch neither stream and keep their exit code.
        for rendered in [
            internal_failure_output(),
            clean_output(&ok, OutputStyle::new(true, false)),
            clean_elevation_required_output(OutputStyle::new(true, false)),
        ] {
            let mut stdout = FailingWriter;
            let mut stderr = FailingWriter;
            assert_eq!(emit(&rendered, &mut stdout, &mut stderr), rendered.exit);
            assert_eq!(rendered.stream, None);
            assert_eq!(rendered.text, "");
        }
    }

    #[test]
    fn closed_stdout_returns_exit_one_without_panicking() {
        // A writer that always returns BrokenPipe stands in for a closed pipe.
        let mut stderr: Vec<u8> = Vec::new();
        assert_eq!(emit(&help_output(), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        assert_eq!(emit(&version_output(), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        assert_eq!(emit(&status_output(&status_view(), OutputStyle::default()), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        assert_eq!(emit(&clean_output(&success_view(), OutputStyle::default()), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        assert_eq!(emit(&clean_output(&success_view(), OutputStyle::new(false, true)), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        // The non-admin JSON object is on stdout too: its closed stream also
        // wins over the original exit code 3.
        assert_eq!(emit(&clean_elevation_required_output(OutputStyle::new(false, true)), &mut FailingWriter, &mut stderr), ExitCode::Failure);
        // Usage output goes to stderr: fail that stream, not stdout.
        let mut stdout_sink: Vec<u8> = Vec::new();
        assert_eq!(emit(&usage_error_output(), &mut stdout_sink, &mut FailingWriter), ExitCode::Failure);
        assert!(stdout_sink.is_empty());
        assert!(stderr.is_empty());
    }

    #[test]
    fn closed_stderr_returns_exit_one() {
        let mut stdout: Vec<u8> = Vec::new();
        assert_eq!(emit(&usage_error_output(), &mut stdout, &mut FailingWriter), ExitCode::Failure);
        assert_eq!(emit(&clean_elevation_required_output(OutputStyle::default()), &mut stdout, &mut FailingWriter), ExitCode::Failure);
        assert!(stdout.is_empty());
    }

    #[test]
    fn short_writes_are_looped_and_zero_writes_fail() {
        // A valid sink may accept one byte at a time; write_all must deliver
        // the whole help text, including every CRLF and multi-byte char.
        let rendered = help_output();
        let mut out = Trickle { data: Vec::new() };
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(emit(&rendered, &mut out, &mut err), ExitCode::Success);
        assert_eq!(out.data, rendered.text.as_bytes());
        assert!(err.is_empty());

        // write_all turns Ok(0) into ErrorKind::WriteZero → exit code 1.
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(emit(&help_output(), &mut ZeroWriter, &mut err), ExitCode::Failure);
        assert!(err.is_empty());
    }

    #[test]
    fn flush_failure_returns_exit_one() {
        let mut out = FlushFails { data: Vec::new() };
        let mut err: Vec<u8> = Vec::new();
        assert_eq!(emit(&help_output(), &mut out, &mut err), ExitCode::Failure);
        // The bytes reached the buffer; the failed flush is what surfaces the
        // closed channel to the exit code.
        assert_eq!(out.data, help_text().as_bytes());
    }

    #[test]
    fn write_text_reports_io_errors_without_panicking() {
        assert!(write_text(&mut FailingWriter, "abc").is_err());
        assert!(write_text(&mut ZeroWriter, "abc").is_err());
        let mut out: Vec<u8> = Vec::new();
        write_text(&mut out, "Ж\r\n").expect("writing to Vec cannot fail");
        assert_eq!(String::from_utf8(out).unwrap(), "Ж\r\n");
    }

    #[test]
    fn optional_usage_error_json_is_valid_and_is_not_the_default() {
        // The default contract is C's plain stderr text (checked elsewhere).
        assert_eq!(usage_error_output().stream, Some(Stream::Stderr));
        assert!(!usage_error_output().text.starts_with('{'));

        // The opt-in helper is a well-formed, minimal JSON error object.
        let text = usage_error_json();
        let json = parse_json(&text);
        assert_eq!(json.keys(), ["success", "exitCode", "error"]);
        assert_eq!(json.get("success").bool(), false);
        assert_eq!(json.get("exitCode").num(), "2");
        assert_eq!(json.get("error").str(), "Invalid command line.");
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn every_json_rendering_parses_and_its_round_document_ends_with_crlf() {
        let status = render_status_json(&status_view());
        let clean = render_clean_json(&mixed_view());
        let error = clean_elevation_json();
        for text in [&status, &clean, &error, &usage_error_json()] {
            assert!(text.ends_with("\r\n"), "{text:?}");
            let _ = parse_json(text);
            assert!(text.contains("\"exitCode\"") || text.contains("\"command\":\"status\""));
            assert!(!text.contains('\n') || text.matches('\n').count() == text.matches("\r\n").count());
        }
    }
}
