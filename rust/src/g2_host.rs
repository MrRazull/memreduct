//! Native Win32 GUI with an isolated profile, a single adaptive timer and
//! one cleanup worker created on demand. The desktop uses the same Windows
//! backend and Global lock as the CLI. Explicit smoke modes run FakeBackend
//! through the same message loop and may write only to an opted-in TEMP copy.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::g2_coordinator::{
    ActiveJob, AutoEvaluation, CompletionResult, Coordinator, JobId, JobOutcome,
    ManualRequestResult, StartFailure,
};
use crate::backend::{self, WindowsCleanupError};
use crate::g2_rules::{self, RuleMode, Access};
use crate::config::{self, ProfileEnvironment};
use crate::{g2_config, g2_dashboard, g2_desktop, g2_diagnostics, g2_outcome, g2_plan_preview, g2_settings_ui};
use crate::g2_icon::{
    FlushOutcome, IconKey, IconSettings, IconToken, TooltipLabels, TrayChange, TrayPresenter, TraySink,
};
use crate::g2_locale::{self, G2Settings, Labels, LocaleCatalog, PreviewText, TrayAction, ids};
use crate::g2_lock::{self, AcquireOutcome};
use crate::g2_store::{self, StatisticRead, StatisticStatus};
use crate::g2_timer::{
    AdaptiveTimer, CycleKind, SnapshotKind, TimerCycle, TimerDeadlines, TimerMode,
};
use crate::g2_win_gui::{
    self, Font, Hwnd, Icon, Lparam, NotifyIconAction, NotifyIconDataW, PopupMenu, TrayCommand, Wparam,
    HotKeyModifiers, Window, WindowClass, WindowClassParams, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED, WM_HOTKEY, WM_NOTIFY, WM_POWERBROADCAST,
    WM_SIZE, WM_TIMER,
};
use crate::plan::{
    self, CleanReport, CleanupPlan, CleanupRequest, CleanupSource, ExecutionContext, FakeBackend,
};
use crate::status::{
    AttemptOutcome, AutoPolicy, MAX_INTERVAL_MINUTES, MemoryMetrics, MemorySnapshot, Reading, Sample,
};
use crate::{mask, win};

/// The one Win32 timer id used for both the adaptive tick and the smoke
/// deadline (and the exit watchdog while a worker is still running).
pub const TIMER_SCHED: usize = 1;
/// `WM_APP + 1`: the tray callback message (`NOTIFYICONDATAW::uCallbackMessage`).
pub const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;
/// `WM_APP + 2`: posted by the worker; `wParam` = window generation,
/// `lParam` = job id.
pub const WM_APP_JOB_DONE: u32 = WM_APP + 2;
/// Restore the tray after returning from Explorer's TaskbarCreated broadcast.
/// WM_APP + 3 belongs to g2_desktop::ACTIVATE_MESSAGE.
const WM_APP_RESTORE_TRAY: u32 = WM_APP + 4;
/// `WM_APP + 150`: smoke-only internal driver that exercises the settings tab
/// selection after the queued Settings command has opened the scaffold.
const WM_APP_SMOKE_SETTINGS: u32 = WM_APP + 150;
/// `WM_APP + 151`: smoke-only driver for WM_SIZE and a synthetic per-monitor
/// WM_DPICHANGED (144 DPI) on the main window.
const WM_APP_SMOKE_LAYOUT: u32 = WM_APP + 151;
/// `WM_APP + 152`: smoke-only probe that sends WM_CLOSE while the Host is
/// already in the `exiting` state and checks that the close path is a no-op.
const WM_APP_SMOKE_EXITING_CLOSE: u32 = WM_APP + 152;
/// Bench-only synchronous latency probe; the return value records whether
/// the coordinator had an active worker when the UI dispatched the message.
#[cfg(feature = "bench")]
const WM_APP_BENCH_PING: u32 = WM_APP + 153;

const TRAY_ICON_ID: u32 = 1;
const WINDOW_CLASS_NAME: &str = "MemReduct.RsGui.G2Host";
const DESKTOP_WINDOW_CLASS: &str = "MemReduct.RsGui.Preview";
const DESKTOP_WINDOW_TITLE: &str = concat!("Mem Reduct ", env!("CARGO_PKG_VERSION"));
const WINDOW_TITLE: &str = "Mem Reduct Rust GUI (G2.0)";
const SETTINGS_WINDOW_TITLE: &str = "Mem Reduct - Settings (G2 scaffold)";
const SETTINGS_TITLES: [&str; 5] = ["General", "Memory", "Appearance", "Tray", "Advanced"];
/// Child button id of the settings scaffold; handled before tray commands.
const SETTINGS_CLOSE_COMMAND: u32 = 200;
const SETTINGS_APPLY_COMMAND: u32 = 201;
const SETTINGS_AUTOSTART_COMMAND: u32 = 202;
// Keep the native control ID stable for the standard-token primary button.
const ELEVATE_CLEAN_COMMAND: u32 = 203;
const SETTINGS_TOOL_COMMAND: u32 = 205;
const TRAY_OBSERVE: u32 = 206;
const TRAY_PAUSE: u32 = 207;
const VIEW_PLAN_COMMAND: u32 = 208;
const CLEAN_HOTKEY_IDS: [i32; 2] = [1, 2];
const DEFAULT_SMOKE_MS: u64 = 2_500;
const MIN_SMOKE_MS: u64 = 1_000;
const MAX_SMOKE_MS: u64 = 3_000;
const FAKE_WORKER_DELAY_MS: u64 = 120;
/// `--smoke-auto` needs one 1 s tick while the FakeBackend job is active, so
/// its worker sleeps longer than the manual smoke's 120 ms worker.
const FAKE_AUTO_WORKER_DELAY_MS: u64 = 1_800;
/// A shorter `--smoke-auto` could finish before the busy-cycle `Deferred`.
const MIN_AUTO_SMOKE_MS: u64 = 2_000;
/// Simulated threshold: every valid physical-memory sample is at or above 0 %.
const AUTO_THRESHOLD_PERCENT: u32 = 0;
const EXIT_GRACE_MS: u64 = 3_000;
const DESKTOP_EXIT_GRACE_MS: u64 = 5_000;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_MBUTTONDOWN: u32 = 0x0207;
const NIN_KEYSELECT: u32 = 0x0401;
const WM_GETMINMAXINFO: u32 = 0x0024;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_THEMECHANGED: u32 = 0x031A;
const WM_SYSCOLORCHANGE: u32 = 0x0015;
const SETTINGS_DEFAULT_SIZE: (i32, i32) = (654, 534);
const SETTINGS_MINIMUM_SIZE: (i32, i32) = (570, 458);
const PBT_APMRESUMEAUTOMATIC: Wparam = 0x0012;
const MAX_LOG_ARM_FAILURES: u32 = 3;

fn queue_resume_refresh(timer: &mut AdaptiveTimer, event: Wparam) -> bool {
    // Windows sends AUTOMATIC for every wake. RESUMESUSPEND can arrive later
    // for the same wake when the user returns, even after the refresh ran.
    if event != PBT_APMRESUMEAUTOMATIC {
        return false;
    }
    timer.on_resume();
    true
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Logger {
    origin: Instant,
    inner: Option<Arc<Mutex<LoggerInner>>>,
}

struct LoggerInner {
    file: File,
    stdout: bool,
}

impl Logger {
    fn smoke(path: &Path, origin: Instant) -> std::io::Result<Self> {
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create_new(true).write(true).open(path)?;
        Ok(Self {
            origin,
            inner: Some(Arc::new(Mutex::new(LoggerInner { file, stdout: true }))),
        })
    }

    fn line(&self, message: &str) {
        self.line_args(format_args!("{message}"));
    }

    fn line_args(&self, message: std::fmt::Arguments<'_>) {
        let Some(inner) = &self.inner else { return; };
        let elapsed_ms = self.origin.elapsed().as_millis();
        let line = format!("[t={elapsed_ms:>6}ms] {message}");
        if let Ok(mut guard) = inner.lock() {
            let _ = writeln!(guard.file, "{line}");
            let _ = guard.file.flush();
            if guard.stdout {
                let mut stdout = std::io::stdout().lock();
                if writeln!(stdout, "{line}").and_then(|()| stdout.flush()).is_err() {
                    guard.stdout = false;
                }
            }
        }
    }

    fn silent(origin: Instant) -> Self {
        Self { origin, inner: None }
    }
}

// ---------------------------------------------------------------------------
// Command line: the GUI binary is smoke-only in G2.0
// ---------------------------------------------------------------------------

/// Options of the smoke modes, `--smoke` (manual) and `--smoke-auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeOptions {
    /// Whole run time in milliseconds; constrained to 1000..=3000.
    pub duration_ms: u64,
    /// Optional smoke log path (default: `%TEMP%\memreduct-rs-gui-smoke.log`).
    pub log: Option<PathBuf>,
    /// `--smoke-auto`: `TrayAutoOn` + a simulated elevated threshold trigger
    /// (threshold 0 %) instead of the manual `WM_COMMAND 165` path. The only
    /// worker is still `FakeBackend`.
    pub auto: bool,
    /// `--smoke-profile PATH`: read exactly this INI through `g2_config`.
    /// No profile is read without the flag; the real user profile is never
    /// consulted or written. A missing file yields `G2Settings::default()`
    /// plus `read_error=Some(NotFound)` and `section_present=false` evidence.
    pub profile: Option<PathBuf>,
    /// `--smoke-write-profile`: explicit smoke-only opt-in to write
    /// `StatisticLastReduct` into the same explicitly supplied
    /// `--smoke-profile` path on an accepted full-success cleanup. Without
    /// this flag a supplied profile is strictly read-only.
    pub write_profile: bool,
}

/// Smoke-only lock modes. `None` keeps the historical FakeBackend smoke
/// without a mutex. `Local` makes the worker exercise the real
/// `g2_lock` protocol on `Local\MemReduct.RsDev.Smoke.<pid>.*` names without
/// elevation. `LocalBusy` additionally pre-acquires those Local objects on
/// the UI thread so the worker must report `NotStarted(LockBusy)`. Production
/// code never uses Local names; its entry point is `g2_lock::try_acquire_cleanup`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmokeLockMode {
    None,
    Local,
    LocalBusy,
}

/// Result of parsing the process arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Version,
    Desktop(DesktopOptions),
    Run(SmokeOptions),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DesktopOptions {
    start_minimized: bool,
    portable: bool,
    allow_auto: bool,
    elevated_handoff: bool,
    handoff_ticket: Option<g2_desktop::HandoffTicket>,
    import_profile: Option<ProfileImport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProfileImport {
    ByteCopy(PathBuf),
    LegacyAnsi(PathBuf),
}

/// Parses the arguments after the executable name, keeping paths in UTF-16.
pub fn parse_args<I>(arguments: I) -> CliAction
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    let mut smoke = false;
    let mut auto = false;
    let mut duration_ms = DEFAULT_SMOKE_MS;
    let mut log: Option<PathBuf> = None;
    let mut profile: Option<PathBuf> = None;
    let mut write_profile = false;
    let mut desktop = DesktopOptions::default();
    let mut index = 0;
    while index < arguments.len() {
        let Some(argument) = arguments[index].to_str() else {
            return CliAction::Error("invalid option encoding".to_owned());
        };
        match argument {
            "--help" | "-h" if arguments.len() == 1 => return CliAction::Help,
            "--version" | "-V" if arguments.len() == 1 => return CliAction::Version,
            "--start-minimized" => desktop.start_minimized = true,
            "--portable" => desktop.portable = true,
            "--enable-preview-auto" => desktop.allow_auto = true,
            g2_desktop::ELEVATED_HANDOFF_ARG if !desktop.elevated_handoff => desktop.elevated_handoff = true,
            argument if argument.starts_with(g2_desktop::HANDOFF_PREFIX) => {
                let Some(ticket) = g2_desktop::parse_handoff_intent(argument) else {
                    return CliAction::Error("invalid cleanup handoff".to_owned());
                };
                if desktop.handoff_ticket.replace(ticket).is_some() {
                    return CliAction::Error("duplicate cleanup handoff".to_owned());
                }
            }
            "--import-profile" | "--import-ansi-profile" => {
                let ansi = argument == "--import-ansi-profile";
                if desktop.import_profile.as_ref().is_some_and(|previous| {
                    matches!(previous, ProfileImport::LegacyAnsi(_)) != ansi
                }) {
                    return CliAction::Error("Choose one profile import mode.".to_owned());
                }
                index += 1;
                let Some(path) = arguments.get(index).filter(|path| !path.is_empty()) else {
                    return CliAction::Error(format!("{argument} needs an INI path"));
                };
                let path = PathBuf::from(path);
                desktop.import_profile = Some(if ansi {
                    ProfileImport::LegacyAnsi(path)
                } else {
                    ProfileImport::ByteCopy(path)
                });
            }
            "--smoke" => smoke = true,
            "--smoke-auto" => {
                smoke = true;
                auto = true;
            }
            "--smoke-ms" => {
                index += 1;
                let Some(raw) = arguments.get(index) else {
                    return CliAction::Error("--smoke-ms needs a value".to_owned());
                };
                match raw.to_str().and_then(|value| value.parse::<u64>().ok()) {
                    Some(value) if (MIN_SMOKE_MS..=MAX_SMOKE_MS).contains(&value) => {
                        duration_ms = value;
                        smoke = true;
                    }
                    _ => {
                        return CliAction::Error(format!(
                            "--smoke-ms must be an integer in {MIN_SMOKE_MS}..={MAX_SMOKE_MS}, got {raw:?}"
                        ));
                    }
                }
            }
            "--log" => {
                index += 1;
                let Some(raw) = arguments.get(index) else {
                    return CliAction::Error("--log needs a path".to_owned());
                };
                if raw.is_empty() {
                    return CliAction::Error("--log path must not be empty".to_owned());
                }
                log = Some(PathBuf::from(raw));
            }
            "--smoke-profile" => {
                index += 1;
                let Some(raw) = arguments.get(index) else {
                    return CliAction::Error("--smoke-profile needs a path".to_owned());
                };
                if raw.is_empty() {
                    return CliAction::Error("--smoke-profile path must not be empty".to_owned());
                }
                profile = Some(PathBuf::from(raw));
            }
            "--smoke-write-profile" => write_profile = true,
            _ if config::portable_switch_present(&arguments[index..=index]) => {
                desktop.portable = true;
            }
            argument if ["-minimized", "--minimized", "/minimized"].iter()
                .any(|value| argument.eq_ignore_ascii_case(value)) =>
            {
                desktop.start_minimized = true;
            }
            // Legacy C shortcuts can include this switch. The preview has
            // separate native binaries and no WOW64 relaunch path.
            argument if ["-nowow64", "--nowow64", "/nowow64"].iter()
                .any(|value| argument.eq_ignore_ascii_case(value)) => {}
            other => return CliAction::Error(format!("unknown argument: {other}")),
        }
        index += 1;
    }
    if !smoke {
        if log.is_some() || profile.is_some() || write_profile {
            return CliAction::Error("smoke options require --smoke or --smoke-auto".to_owned());
        }
        if desktop.handoff_ticket.is_some() && !desktop.elevated_handoff {
            return CliAction::Error("cleanup handoff requires an elevation request".to_owned());
        }
        if desktop.elevated_handoff && (desktop.allow_auto || desktop.import_profile.is_some()
            || desktop.start_minimized)
        {
            return CliAction::Error("elevation handoff requires an interactive desktop without import or auto opt-in".to_owned());
        }
        return CliAction::Desktop(desktop);
    }
    if desktop != DesktopOptions::default() {
        return CliAction::Error("desktop options cannot be used with smoke".to_owned());
    }
    if write_profile && profile.is_none() {
        return CliAction::Error(
            "--smoke-write-profile requires --smoke-profile PATH (statistics are never written \
             without an explicit profile)"
                .to_owned(),
        );
    }
    if auto && duration_ms < MIN_AUTO_SMOKE_MS {
        return CliAction::Error(format!(
            "--smoke-auto needs a run of at least {MIN_AUTO_SMOKE_MS} ms (got {duration_ms}; \
             --smoke-ms range {MIN_SMOKE_MS}..={MAX_SMOKE_MS}, default {DEFAULT_SMOKE_MS})"
        ));
    }
    CliAction::Run(SmokeOptions {
        duration_ms,
        log,
        auto,
        profile,
        write_profile,
    })
}

fn help_text() -> String {
    format!("{DESKTOP_WINDOW_TITLE}\n\
     \n\
     USAGE:\n\
       memreduct-rs-gui.exe [--start-minimized] [--portable] [--import-profile PATH | --import-ansi-profile PATH] [--enable-preview-auto]\n\
       memreduct-rs-gui.exe --smoke [--smoke-ms N] [--log PATH] [--smoke-profile PATH [--smoke-write-profile]]\n\
       memreduct-rs-gui.exe --smoke-auto [--smoke-ms N] [--log PATH] [--smoke-profile PATH [--smoke-write-profile]]\n\
       memreduct-rs-gui.exe --status [--json] | --clean[:full] [--json | --quiet]\n\
       memreduct-rs-gui.exe --clean[:full] --dry-run [--json] [--portable]\n\
       memreduct-rs-gui.exe --help | --version\n\
     \n\
     Desktop settings use a separate Rust profile. --portable uses a\n\
     profile next to the executable. --import-profile copies an existing INI\n\
     into a new Rust profile. Use --import-ansi-profile for an unmarked C INI\n\
     that uses the system locale's ANSI code page. It copies the text as UTF-16LE.\n\
     Automatic cleanup requires --enable-preview-auto,\n\
     an elevated token, and at least one enabled trigger in Settings.\n\
     --dry-run shows the candidate plan without cleanup or elevation.\n\
     \n\
     Smoke modes run a FakeBackend job and exit automatically. --smoke-ms takes\n\
     1000..=3000 (default 2500; automatic smoke needs at least 2000).\n\
     Only --smoke-write-profile may write StatisticLastReduct, after a fully\n\
     successful FakeBackend run and only to the explicit profile under TEMP.\n")
}

/// Entry point used by `src/main_gui.rs`; returns the process exit code.
pub fn run_from_args<I>(arguments: I) -> i32
where
    I: IntoIterator,
    I::Item: Into<OsString>,
{
    let arguments: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    let action = match crate::cli::parse_args(arguments.iter().cloned()).map(|request| request.command) {
        Ok(crate::cli::Command::Status | crate::cli::Command::Clean) => {
            return u8::from(crate::cli_host::run(arguments, true)).into();
        }
        Ok(crate::cli::Command::Help) => CliAction::Help,
        Ok(crate::cli::Command::Version) => CliAction::Version,
        _ => parse_args(arguments),
    };
    match action {
        CliAction::Help => i32::from(win::ConsoleStream::stdout().write_all(help_text().as_bytes()).is_err()),
        CliAction::Version => i32::from(win::ConsoleStream::stdout()
            .write_all(crate::output::version_text().as_bytes()).is_err()),
        CliAction::Desktop(options) => run_desktop(options),
        CliAction::Error(error) => {
            let _ = writeln!(win::ConsoleStream::stderr(), "memreduct-rs-gui: {error}\nTry --help.");
            2
        }
        CliAction::Run(options) => run_smoke(options),
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

fn tooltip_labels(labels: &Labels) -> TooltipLabels {
    use g2_locale::ids::IDS_GROUP_1;
    TooltipLabels {
        physical: labels.text(IDS_GROUP_1).to_owned(),
        pagefile: labels.pagefile_title().to_owned(),
        system_cache: labels.cache_title().to_owned(),
        unknown: "n/a".to_owned(),
        russian: labels.language() == "Русский",
    }
}

/// Keep the tray icon visible even on a transparent background while a
/// reading is missing or stale. Its tooltip carries the last good value.
fn icon_text(percent: Option<u32>) -> String {
    match percent {
        Some(value) => value.to_string(),
        None => "?".to_owned(),
    }
}

fn runtime_ms(elapsed_ms: u64) -> u64 {
    // Reserve room before process startup for the entire persisted interval.
    (MAX_INTERVAL_MINUTES * 60_000).saturating_add(elapsed_ms)
}

fn tray_timer_mode(auto: bool) -> TimerMode {
    if auto { TimerMode::TrayAutoOn } else { TimerMode::TrayAutoOff }
}

fn decode_hotkey(value: u16) -> Option<(HotKeyModifiers, u32)> {
    let [key, flags] = value.to_le_bytes();
    if key == 0 || flags & !0x0f != 0 {
        return None;
    }
    let mut modifiers = HotKeyModifiers::NOREPEAT;
    for (flag, modifier) in [
        (1, HotKeyModifiers::SHIFT),
        (2, HotKeyModifiers::CONTROL),
        (4, HotKeyModifiers::ALT),
    ] {
        if flags & flag != 0 {
            modifiers = modifiers | modifier;
        }
    }
    Some((modifiers, u32::from(key)))
}

fn append_desktop_cleanup_log(
    profile: &Path,
    text: &str,
    report: Option<&CleanReport>,
) -> std::io::Result<()> {
    let path = profile.with_extension("cleanup.log");
    let mut file = OpenOptions::new().append(true).create(true)
        .share_mode(1) // FILE_SHARE_READ
        .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(&path)?;
    if file.metadata()?.file_attributes() & 0x400 != 0 {
        return Err(std::io::Error::other("The cleanup log is a reparse point."));
    }
    // Keep a single timestamped header even for the two-line GUI result.
    // Subsequent lines belong to this event and are always indented.
    let heading = text.lines().collect::<Vec<_>>().join(" · ");
    let mut entry = format!("{} {heading}\r\n", unix_now_secs());
    if let Some(report) = report {
        use std::fmt::Write as _;
        let restore = report.privileges_restore_status
            .map_or_else(|| "n/a".to_owned(), |status| format!("0x{status:08X}"));
        let _ = write!(entry, "  operations: succeeded={} skipped={} failed={}\r\n",
            report.succeeded_count, report.skipped_count, report.failed_count);
        let _ = write!(entry, "  privileges: enable=0x{:08X} restore={restore}\r\n",
            report.privileges_status);
        for region in &report.regions {
            let _ = write!(entry, "  {}: attempted={} status=0x{:08X} duration={} ms\r\n",
                region.key(), region.attempted, region.status, region.duration_ms);
        }
        if let Some(volume) = report.volume_flush {
            let _ = write!(entry,
                "  volumes: seen={} opened={} flushed={} open_failures={} flush_failures={} enumeration_error={:?}\r\n",
                volume.volumes_seen, volume.volumes_opened, volume.volumes_flushed,
                volume.open_failures, volume.flush_failures, volume.enumeration_error.map(|error| error.code()),
            );
        }
    }
    file.write_all(entry.as_bytes())
}

/// Loads tooltip labels from `<exe_dir>\memreduct.lng` when present, else
/// falls back to the built-in English labels. The menu labels stay the two
/// Russian G2.0 strings from `g2_win_gui::TrayCommand::label`.
fn load_tooltip_labels(log: &Logger) -> TooltipLabels {
    let english = tooltip_labels(&Labels::english());
    let Ok(executable) = std::env::current_exe() else {
        log.line("locale: current_exe unavailable; using built-in English tooltip labels");
        return english;
    };
    let Some(directory) = executable.parent() else {
        log.line("locale: executable has no directory; using built-in English tooltip labels");
        return english;
    };
    let path = g2_locale::locale_path(directory);
    if !path.is_file() {
        log.line(&format!(
            "locale: {} not found; using built-in English tooltip labels",
            path.display()
        ));
        return english;
    }
    match LocaleCatalog::load(&path) {
        Ok(catalog) => {
            let labels = catalog.select(None);
            let tooltip = tooltip_labels(&labels);
            log.line(&format!(
                "locale: loaded {}; tooltip labels: {:?} / {:?} / {:?}",
                path.display(),
                tooltip.physical,
                tooltip.pagefile,
                tooltip.system_cache
            ));
            tooltip
        }
        Err(error) => {
            log.line(&format!(
                "locale: failed to load {} ({error:?}); using built-in English tooltip labels",
                path.display()
            ));
            english
        }
    }
}

fn read_light_sample(
    read_physical: impl FnOnce() -> Reading<MemoryMetrics>,
    now_ms: impl FnOnce() -> u64,
) -> Sample {
    let physical = read_physical();
    Sample {
        observed_at_ms: now_ms(),
        physical,
    }
}

// A completion and a regular cycle can share one WM_TIMER dispatch. Keep
// the completion timestamp, and never reuse it across a slow history write
// or for an automatic decision after the history has been validated.
fn cycle_sample(
    completion: Option<Sample>,
    automatic: bool,
    read_physical: impl FnOnce() -> Reading<MemoryMetrics>,
    now_ms: impl Fn() -> u64,
) -> Sample {
    if !automatic && let Some(sample) = completion
        && sample.fresh_usage_percent(now_ms(), 0).is_some()
    {
        return sample;
    }
    read_light_sample(read_physical, now_ms)
}

/// Builds the read-only snapshot for one timer cycle.
///
/// The physical reading (`win::light_memory_reading`) is taken exactly once
/// for both kinds and timestamped before any heavy queries.
///
/// * `Light`: only that physical reading. Pagefile, commit and system cache
///   are explicit `Reading::Unavailable` — never zero, never a made-up value;
///   the heavy reader and its buffer are not touched.
/// * `Heavy`: that same physical reading plus `win::heavy_memory_snapshot_with`
///   (pagefile, commit and system cache). The heavy reader has no physical
///   field and uses a single system-wide `GetPerformanceInfo` result for
///   charge, limit, peak and page size. No second light reading. A persistent
///   `PagefileBuffer` is reused across heavy ticks.
fn capture_snapshot(
    kind: SnapshotKind,
    sample: Sample,
    pagefile_buffer: &mut win::PagefileBuffer,
) -> MemorySnapshot {
    let Sample { observed_at_ms, physical } = sample;
    match kind {
        SnapshotKind::Light => MemorySnapshot {
            observed_at_ms,
            physical,
            pagefile: Reading::Unavailable,
            commit: Reading::Unavailable,
            system_cache: Reading::Unavailable,
        },
        SnapshotKind::Heavy => {
            // The NT sample above remains the only source of physical
            // readings and C-compatible percentages on this cycle.
            let heavy = win::heavy_memory_snapshot_with(pagefile_buffer);
            MemorySnapshot {
                observed_at_ms,
                physical,
                pagefile: heavy.pagefile,
                commit: heavy.commit,
                system_cache: heavy.system_cache,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TraySinkStats {
    created: u32,
    render_failures: u32,
    add_ok: u32,
    modify_ok: u32,
    delete_ok: u32,
    failures: u32,
}

/// The real `g2_icon::TraySink`: renders a HICON through GDI and performs
/// `Shell_NotifyIconW(NIM_ADD/MODIFY/DELETE)`.
struct RealTraySink {
    hwnd: Hwnd,
    icons: Vec<(IconToken, Icon)>,
    next_token: u64,
    shell_present: bool,
    stats: TraySinkStats,
    log: Logger,
}

impl RealTraySink {
    fn new(hwnd: Hwnd, log: Logger) -> Self {
        Self {
            hwnd,
            icons: Vec::new(),
            next_token: 0,
            shell_present: false,
            stats: TraySinkStats::default(),
            log,
        }
    }

    fn icon(&self, token: IconToken) -> Option<&Icon> {
        self.icons
            .iter()
            .find_map(|(candidate, icon)| (*candidate == token).then_some(icon))
    }

    /// Last-resort `NIM_DELETE` when the presenter cannot confirm removal.
    /// Returns `(attempted, succeeded)`. Only attempts while the sink believes
    /// the shell still has the icon.
    fn force_delete(&mut self) -> (bool, bool) {
        if !self.shell_present {
            return (false, false);
        }
        self.stats.delete_ok = 0;
        let data = NotifyIconDataW::new(self.hwnd, TRAY_ICON_ID);
        let ok = g2_win_gui::shell_notify_icon(NotifyIconAction::Delete, &data);
        if ok {
            self.shell_present = false;
            self.stats.delete_ok += 1;
        } else {
            self.stats.failures += 1;
        }
        (true, ok)
    }
}

/// Explorer may retain the registration across a taskbar DPI change. Only
/// accept a refused ADD if a single full MODIFY confirms that it survived.
fn send_tray_update(
    change: TrayChange,
    mut notify: impl FnMut(NotifyIconAction) -> bool,
) -> Option<NotifyIconAction> {
    use NotifyIconAction::{Add, Modify};
    match change {
        TrayChange::Add if notify(Add) => Some(Add),
        TrayChange::Add | TrayChange::Modify if notify(Modify) => Some(Modify),
        _ => None,
    }
}

impl TraySink for RealTraySink {
    fn create_icon(&mut self, key: &IconKey) -> Option<IconToken> {
        self.next_token = self.next_token.wrapping_add(1);
        let token = IconToken(self.next_token);
        let paint = key.paint_spec();
        let text = icon_text(key.percent);
        let (width, height) = g2_win_gui::small_icon_size_for_dpi(key.dpi);
        match g2_win_gui::render_tray_icon(&paint, &text, width, height) {
            Ok(icon) => {
                self.icons.push((token, icon));
                self.stats.created += 1;
                self.log.line_args(format_args!(
                    "tray: rendered HICON token={} text={text:?} percent={:?}",
                    token.0, key.percent
                ));
                Some(token)
            }
            Err(error) => {
                self.stats.render_failures += 1;
                self.log.line_args(format_args!(
                    "tray: render_tray_icon failed: {error} (token {} has no icon)",
                    token.0
                ));
                None
            }
        }
    }

    fn send(&mut self, change: TrayChange, icon: Option<IconToken>, tooltip: &[u16]) -> bool {
        match change {
            TrayChange::None => true,
            TrayChange::Add | TrayChange::Modify => {
                let Some(token) = icon else {
                    self.stats.failures += 1;
                    self.log.line("tray: send without an icon token");
                    return false;
                };
                let Some(hicon) = self.icon(token) else {
                    self.stats.failures += 1;
                    self.log.line_args(format_args!("tray: unknown icon token {}", token.0));
                    return false;
                };
                let data = NotifyIconDataW::new(self.hwnd, TRAY_ICON_ID)
                    .with_callback_message(TRAY_CALLBACK_MSG)
                    .with_icon(hicon)
                    .with_tooltip_units(tooltip);
                let accepted = send_tray_update(change, |action| {
                    g2_win_gui::shell_notify_icon(action, &data)
                });
                if let Some(action) = accepted {
                    self.shell_present = true;
                    match action {
                        NotifyIconAction::Add => self.stats.add_ok += 1,
                        NotifyIconAction::Modify => self.stats.modify_ok += 1,
                        _ => {}
                    }
                    if change == TrayChange::Add {
                        let version = NotifyIconDataW::new(self.hwnd, TRAY_ICON_ID)
                            .with_version(g2_win_gui::NOTIFYICON_VERSION_4);
                        let version_ok = g2_win_gui::shell_notify_icon(
                            NotifyIconAction::SetVersion,
                            &version,
                        );
                        let reused = action == NotifyIconAction::Modify;
                        let method = if reused { "NIM_MODIFY reused icon" } else { "NIM_ADD ok" };
                        self.log.line_args(format_args!(
                            "tray: {method}; NIM_SETVERSION({}) ok={version_ok}",
                            g2_win_gui::NOTIFYICON_VERSION_4
                        ));
                    } else {
                        self.log.line("tray: NIM_MODIFY ok");
                    }
                } else {
                    self.stats.failures += 1;
                    self.log.line_args(format_args!("tray: {change:?} failed (Shell_NotifyIconW=false)"));
                }
                accepted.is_some()
            }
            TrayChange::Delete => {
                let data = NotifyIconDataW::new(self.hwnd, TRAY_ICON_ID);
                let ok = g2_win_gui::shell_notify_icon(NotifyIconAction::Delete, &data);
                if ok {
                    self.shell_present = false;
                    self.stats.delete_ok += 1;
                    self.log.line("tray: NIM_DELETE ok");
                } else {
                    self.stats.failures += 1;
                    self.log.line("tray: NIM_DELETE failed (Shell_NotifyIconW=false)");
                }
                ok
            }
        }
    }

    fn destroy_icon(&mut self, token: IconToken) {
        if let Some(index) = self.icons.iter().position(|(candidate, _)| *candidate == token) {
            let (_, icon) = self.icons.swap_remove(index);
            drop(icon);
        }
    }
}

// ---------------------------------------------------------------------------
// Fake worker
// ---------------------------------------------------------------------------

struct WorkerRecord {
    id: JobId,
    #[allow(dead_code)]
    generation: u64,
    slot: Arc<Mutex<Option<JobOutcome>>>,
    progress: Option<Arc<Mutex<Option<OperationProgress>>>>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct OperationProgress {
    step: usize,
    count: usize,
    region: mask::Region,
    since_ms: u64,
}

impl OperationProgress {
    fn caption(self, labels: &Labels, now: u64) -> String {
        let secs = now.saturating_sub(self.since_ms) / 1000;
        let name = g2_plan_preview::region_name(labels, self.region);
        let mut text = format!("{} / {}  ·  {}", self.step, self.count, name);
        if secs >= 1 {
            text.push_str(&if labels.language() == "Русский" {
                format!("\r\nЖдём Windows · {secs} с")
            } else {
                format!("\r\nWaiting for Windows · {secs} s")
            });
        }
        text
    }
}

#[derive(Clone, Copy)]
enum WorkerKind {
    Smoke { delay: u64, lock: SmokeLockMode, drop_job_done: bool },
    Windows { configured_mask: u32, allow_standby: bool },
}

// A split-button choice belongs only to this manual job. Automatic jobs,
// including deferred evaluations, always use the configured mask and filter.
fn desktop_cleanup_request(
    configured_mask: u32, allow_standby: bool, is_auto: bool, only: Option<mask::Region>,
) -> CleanupRequest {
    let (source, mask) = match (is_auto, only) {
        (true, _) => (CleanupSource::Auto, 0),
        (false, Some(region)) => (CleanupSource::Cmdline, region.bit()),
        (false, None) => (CleanupSource::Manual, 0),
    };
    CleanupRequest { mask, configured_mask, source, allow_standby }
}

impl WorkerKind {
    fn launch(
        self, job: &ActiveJob, worker: &mut Option<WorkerRecord>, hwnd: Hwnd,
        origin: Instant, log: Logger, only: Option<mask::Region>,
    ) -> Result<(), StartFailure> {
        match self {
            Self::Smoke { delay, lock, drop_job_done } => {
                launch_fake_worker(job, worker, hwnd, origin, log, delay, lock, drop_job_done)
            }
            Self::Windows { configured_mask, allow_standby } => {
                let request = desktop_cleanup_request(configured_mask, allow_standby, job.is_auto(), only);
                launch_windows_worker(job, worker, origin, request)
            }
        }
    }
}

fn launch_windows_worker(
    job: &ActiveJob, worker: &mut Option<WorkerRecord>, origin: Instant,
    request: CleanupRequest,
) -> Result<(), StartFailure> {
    if worker.is_some() {
        return Err(StartFailure::Other);
    }
    let slot = Arc::new(Mutex::new(None));
    let worker_slot = Arc::clone(&slot);
    let id = job.id;
    let generation = job.generation;
    let progress = Arc::new(Mutex::new(None));
    let writer = Arc::clone(&progress);
    let handle = std::thread::Builder::new().name("memreduct-cleanup".to_owned()).spawn(move || {
        let result = backend::run_windows_cleanup_with_progress(|| Ok(request), |step, count, region| {
            let since_ms = runtime_ms(origin.elapsed().as_millis() as u64);
            *writer.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(OperationProgress { step, count, region, since_ms });
        });
        let finished_ms = runtime_ms(origin.elapsed().as_millis() as u64);
        let outcome = match result {
            Ok(report) => JobOutcome::from_report(id, report, finished_ms),
            Err(error) => {
                let reason = match error {
                    WindowsCleanupError::Busy => StartFailure::LockBusy,
                    WindowsCleanupError::ElevationRequired => StartFailure::NotElevated,
                    WindowsCleanupError::TokenUnavailable | WindowsCleanupError::LockUnavailable
                    | WindowsCleanupError::ProfileUnavailable => StartFailure::Other,
                };
                JobOutcome::not_started(id, reason, finished_ms)
            }
        };
        *worker_slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
    }).map_err(|_| StartFailure::ThreadStart)?;
    *worker = Some(WorkerRecord { id, generation, slot, progress: Some(progress), handle: Some(handle) });
    Ok(())
}

/// The auto policy used ONLY by `--smoke-auto`: threshold trigger enabled at
/// 0 % (any valid physical sample is enough), interval trigger disabled, the
/// G1-default 30 s min-pause and 15 min backoff cap. The interval minutes
/// argument only seeds the (disabled) interval field; `from_config` keeps
/// the C clamps (1..=1440).
fn smoke_auto_policy() -> AutoPolicy {
    AutoPolicy::from_config(
        true,
        u64::from(AUTO_THRESHOLD_PERCENT),
        false,
        30,
    )
}

/// Chooses the coordinator policy for a smoke mode.
///
/// Manual `--smoke` is always deterministic `AutoPolicy::default()` even when a
/// profile supplies `Autoreduct*` keys (the manual job is driven by the smoke
/// command, not by the scheduler). `--smoke-auto` without a profile keeps the
/// threshold=0 simulation; with a profile (even a missing/unreadable one whose
/// settings are defaults) it uses exactly `g2_config::auto_policy`.
fn auto_policy_for_smoke(auto_smoke: bool, profile_settings: Option<&G2Settings>) -> AutoPolicy {
    if !auto_smoke {
        AutoPolicy::default()
    } else if let Some(settings) = profile_settings {
        g2_config::auto_policy(settings)
    } else {
        smoke_auto_policy()
    }
}

/// Applies the G2Settings tray levels that this icon slice supports. The
/// remaining G2Settings fields (actions, language, notifications, ...) are
/// parsed and logged but not applied by the G2.0 host.
fn icon_settings_for_profile(dpi: u32, settings: &G2Settings) -> IconSettings {
    let mut icon = IconSettings::for_dpi(dpi);
    icon.warning_threshold = u32::from(settings.tray_level_warning);
    icon.danger_threshold = u32::from(settings.tray_level_danger);
    icon.text_color = settings.tray_color_text;
    icon.bg_color = settings.tray_color_bg;
    icon.warning_color = settings.tray_color_warning;
    icon.danger_color = settings.tray_color_danger;
    icon.tray_use_transparency = settings.tray_use_transparency;
    icon.tray_show_border = settings.tray_show_border;
    icon.tray_round_corners = settings.tray_round_corners;
    icon.tray_change_bg = settings.tray_change_bg;
    icon.tray_use_antialiasing = settings.tray_use_antialiasing;
    if let Some(font) = &settings.tray_font {
        icon.font = font.to_icon_font(dpi);
    }
    icon
}

/// Reads the single explicitly supplied smoke profile (never a searched real
/// user profile) and logs the complete `g2_config` evidence. No flag => no
/// file I/O at all; `G2Settings::default()`. A flag pointing at a missing or
/// unreadable file => defaults + `read_error`/`section_present=false` evidence.
fn load_smoke_profile(path: Option<&Path>, log: &Logger) -> G2Settings {
    let Some(path) = path else {
        log.line(
            "profile: no --smoke-profile supplied; G2Settings::default() is used; \
             evidence=none; the real user profile is NOT read or written",
        );
        return G2Settings::default();
    };
    // Only an explicit override: exe_dir/roaming_appdata stay empty, so
    // resolve_profile_path cannot fall back to the real user profile.
    let environment = ProfileEnvironment {
        explicit: Some(path.to_path_buf()),
        ..ProfileEnvironment::default()
    };
    let read = g2_config::load_settings(&environment);
    let resolution = &read.resolution;
    let resolved_path = resolution
        .path
        .as_ref()
        .map(|value| value.display().to_string())
        .unwrap_or_else(|| "<none>".to_owned());
    let read_error = format!("{:?}", read.read_error);
    log.line(&format!(
        "profile: --smoke-profile {:?} (explicit only; read-only; the real user profile is NOT read or written)",
        path.display()
    ));
    log.line(&format!(
        "profile: G2Settings load result: resolution.path={resolved_path}; resolution.source={:?}; \
         resolution.evidence={:?}; read_error={read_error}; section_present={}; profile_loaded={}",
        resolution.source,
        resolution.evidence,
        read.section_present,
        read.profile_loaded()
    ));
    if read.profile_loaded() {
        log.line(&format!("profile: G2Settings loaded: {:?}", read.settings));
    } else {
        log.line(&format!(
            "profile: G2Settings defaults used because the explicitly supplied profile could not be loaded; \
             read_error={read_error}; section_present={}",
            read.section_present
        ));
    }
    read.settings
}

/// Wall-clock Unix seconds at the moment of the call. A clock before the Unix
/// epoch is treated as 0 (it cannot produce a plausible saved success).
fn unix_now_secs() -> u64 {
    unix_now_millis() / 1000
}

fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The optional seed accepted by
/// `Coordinator::with_last_success_from_unix_secs`. Only a valid
/// `StatisticLastReduct` (`FromProfile`) with a non-negative value can seed
/// history; Missing/Empty/Invalid and negative values mean "no saved success".
fn statistic_seed_from_read(read: &StatisticRead) -> Option<u64> {
    if read.status == StatisticStatus::FromProfile && read.unix_seconds >= 0 {
        u64::try_from(read.unix_seconds).ok()
    } else {
        None
    }
}

/// Reads `StatisticLastReduct` read-only from the one explicit smoke profile
/// path and logs status/raw/unix/section evidence plus the resulting seed.
/// Missing/empty/invalid values are normal results (status logged, seed None);
/// a missing/unreadable file is also logged and becomes seed None, never a
/// startup failure. No other path is ever consulted.
fn read_statistic_seed(path: &Path, log: &Logger) -> Option<u64> {
    match g2_store::read_statistic_last_reduct(path) {
        Ok(read) => {
            let seed = statistic_seed_from_read(&read);
            log.line(&format!(
                "statistic: read path={:?}; status={:?}; raw={:?}; unix={}; section_present={}; \
                 seed={seed:?} (missing/empty/invalid is not an error; C default 0)",
                path.display(),
                read.status,
                read.raw,
                read.unix_seconds,
                read.section_present
            ));
            seed
        }
        Err(error) => {
            log.line(&format!(
                "statistic: read path={:?}; read_error=Some({error:?}); status=none; raw=None; \
                 unix=None; section_present=none; seed=None (unreadable statistic is not a startup \
                 failure; defaults used)",
                path.display()
            ));
            None
        }
    }
}

/// Explicit full-success predicate for the statistics write: the accepted
/// cleanup report completed, at least one region succeeded, no region failed
/// or was skipped, and every planned region succeeded. A partial report,
/// failed/empty report, Busy/not-started job or stale completion therefore
/// never writes statistics. (The scheduler's success rule ignores skipped
/// regions, so it is deliberately not used alone here.)
fn full_clean_success(report: &CleanReport) -> bool {
    report.completed
        && report.succeeded_count > 0
        && report.failed_count == 0
        && report.skipped_count == 0
        && report.succeeded_count == report.region_count
}

/// The frozen cleanup request of one FakeBackend job: C default mask, no
/// standby permission, and the source of the coordinator job (`Manual` for
/// `--smoke`, `Auto` for `--smoke-auto`; `Auto` lets the existing plan filter
/// apply). Nothing is read from config or the OS.
fn fake_cleanup_plan_for(source: CleanupSource) -> CleanupPlan {
    let request = CleanupRequest {
        mask: mask::DEFAULT,
        configured_mask: mask::DEFAULT,
        source,
        allow_standby: false,
    };
    plan::plan_cleanup(&request)
}

#[cfg(test)]
fn fake_cleanup_plan() -> CleanupPlan {
    fake_cleanup_plan_for(CleanupSource::Manual)
}

/// Starts the one FakeBackend worker for `job`.
///
/// The plan is frozen on the UI thread before the thread starts; the worker
/// only calls `plan::execute_with(&plan, &ExecutionContext::default(),
/// &mut FakeBackend::all_success())`, stores the report in the shared slot and
/// posts `WM_APP_JOB_DONE` with `wParam = generation`, `lParam = id`.
fn launch_fake_worker(
    job: &ActiveJob,
    worker: &mut Option<WorkerRecord>,
    hwnd: Hwnd,
    origin: Instant,
    log: Logger,
    delay_ms: u64,
    smoke_lock: SmokeLockMode,
    drop_job_done: bool,
) -> Result<(), StartFailure> {
    if worker.is_some() {
        log.line("worker: launch refused — a worker slot is already occupied");
        return Err(StartFailure::Other);
    }
    let source = if job.source.is_auto() {
        CleanupSource::Auto
    } else {
        CleanupSource::Manual
    };
    let plan = fake_cleanup_plan_for(source);
    let region_count = plan.regions.len();
    let slot: Arc<Mutex<Option<JobOutcome>>> = Arc::new(Mutex::new(None));
    let worker_slot = Arc::clone(&slot);
    let id = job.id;
    let generation = job.generation;
    let worker_log = log.clone();
    let handle = std::thread::Builder::new()
        .name(format!("mr-g2-fake-clean-{id}"))
        .spawn(move || {
            // The ordinary path posts WM_APP_JOB_DONE. The smoke-only
            // drop_job_done mode suppresses that message to prove that the
            // UI timer still discovers the worker outcome from its slot.
            let notify_ui = |message_id: JobId| -> Result<(), String> {
                if drop_job_done {
                    return Err("suppressed by MEMREDUCT_RS_SMOKE_DROP_JOB_DONE".to_owned());
                }
                g2_win_gui::post_message(
                    hwnd,
                    WM_APP_JOB_DONE,
                    generation as usize,
                    message_id as isize,
                )
                .map_err(|error| error.to_string())
            };
            let mut lock_guard = None;
            if matches!(smoke_lock, SmokeLockMode::Local | SmokeLockMode::LocalBusy) {
                let (mutex_name, event_name) = g2_lock::smoke_local_names();
                match g2_lock::try_acquire_smoke_local(&mutex_name, &event_name) {
                    Ok(AcquireOutcome::Acquired(guard)) => {
                        worker_log.line(&format!(
                            "worker[{id}]: Local smoke lock acquired (acquired) on {mutex_name}"
                        ));
                        lock_guard = Some(guard);
                    }
                    Ok(AcquireOutcome::Abandoned(guard)) => {
                        worker_log.line(&format!(
                            "worker[{id}]: Local smoke lock acquired (abandoned) on {mutex_name}"
                        ));
                        lock_guard = Some(guard);
                    }
                    Ok(AcquireOutcome::Busy) | Ok(AcquireOutcome::BusyOrUnknown) => {
                        let finished_ms = runtime_ms(origin.elapsed().as_millis() as u64);
                        let outcome =
                            JobOutcome::not_started(id, StartFailure::LockBusy, finished_ms);
                        if let Ok(mut guard) = worker_slot.lock() {
                            *guard = Some(outcome);
                        }
                        let wake = notify_ui(id);
                        worker_log.line(&format!(
                            "worker[{id}]: Local smoke lock BUSY: not started (LockBusy), no \
                             FakeBackend call; PostMessage(WM_APP_JOB_DONE, wParam=gen {generation}, \
                             lParam=id {id}) = {}",
                            match &wake {
                                Ok(()) => "ok".to_owned(),
                                Err(error) => format!("FAILED ({error})"),
                            }
                        ));
                        return;
                    }
                    other => {
                        let reason = match &other {
                            Ok(AcquireOutcome::NotPresent) => "NotPresent",
                            Ok(_) => "unexpected acquisition outcome",
                            Err(_) => "LockError",
                        };
                        worker_log.line(&format!(
                            "worker[{id}]: Local smoke lock not acquired ({reason}): \
                             not started (Other), no FakeBackend call"
                        ));
                        let finished_ms = runtime_ms(origin.elapsed().as_millis() as u64);
                        let outcome =
                            JobOutcome::not_started(id, StartFailure::Other, finished_ms);
                        if let Ok(mut guard) = worker_slot.lock() {
                            *guard = Some(outcome);
                        }
                        let wake = notify_ui(id);
                        worker_log.line(&format!(
                            "worker[{id}]: PostMessage(WM_APP_JOB_DONE, wParam=gen {generation}, \
                             lParam=id {id}) = {}",
                            match &wake {
                                Ok(()) => "ok".to_owned(),
                                Err(error) => format!("FAILED ({error})"),
                            }
                        ));
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(delay_ms));
            let started = Instant::now();
            let report = plan::execute_with(
                &plan,
                &ExecutionContext::default(),
                &mut FakeBackend::all_success(),
            );
            if let Some(mut guard) = lock_guard.take() {
                match guard.release() {
                    Ok(()) => worker_log.line(&format!(
                        "worker[{id}]: Local smoke lock released (after FakeBackend run)"
                    )),
                    Err(error) => worker_log.line(&format!(
                        "worker[{id}]: Local smoke lock release FAILED: {error}"
                    )),
                }
            }
            let finished_ms = runtime_ms(origin.elapsed().as_millis() as u64);
            let outcome = JobOutcome::from_report(id, report, finished_ms);
            if let Ok(mut guard) = worker_slot.lock() {
                *guard = Some(outcome);
            }
            let wake = notify_ui(id);
            worker_log.line(&format!(
                "worker[{id}]: FakeBackend cleanup done in {} ms; PostMessage(WM_APP_JOB_DONE, wParam=gen {generation}, lParam=id {id}) = {}",
                started.elapsed().as_millis(),
                match &wake {
                    Ok(()) => "ok".to_owned(),
                    Err(error) => format!("FAILED ({error})"),
                }
            ));
        })
        .map_err(|error| {
            log.line(&format!("worker[{id}]: thread spawn failed: {error}"));
            StartFailure::ThreadStart
        })?;
    *worker = Some(WorkerRecord {
        id,
        generation,
        slot,
        progress: None,
        handle: Some(handle),
    });
    log.line(&format!(
        "worker[{id}]: spawned (FakeBackend, generation={generation}, delay={delay_ms} ms, regions={})",
        region_count
    ));
    Ok(())
}

// ---------------------------------------------------------------------------
// Host state and the window procedure
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct SmokeState {
    deadline_ms: u64,
    hard_deadline_ms: u64,
    clean_post_ok: bool,
    pending_periodic: Option<(TimerMode, u64, SnapshotKind)>,
}

impl SmokeState {
    fn observe_cycle(&mut self, cycle: TimerCycle) {
        if let CycleKind::Periodic { tick } = cycle.kind
            && self.pending_periodic == Some((cycle.mode, tick, cycle.snapshot))
        {
            self.pending_periodic = None;
        }
    }

    fn should_exit(self, now: u64, worker_busy: bool) -> bool {
        now >= self.deadline_ms && (now >= self.hard_deadline_ms
            || (self.pending_periodic.is_none() && !worker_busy))
    }
}

struct Host {
    // Drop order matters: Window first (DestroyWindow), then WindowClass
    // (UnregisterClassW). Both are dropped after the message loop and after
    // the tray icon/timer were removed by `stop_resources`.
    desktop: Option<Box<DesktopRuntime>>,
    /// Owned top-level settings scaffold; hidden on its WM_CLOSE so closing it
    /// never requests application exit and the same instance can be reshown.
    settings_window: Option<Window>,
    window: Option<Window>,
    dashboard: Option<g2_dashboard::Dashboard>,
    // Kept alive for the whole run; `WindowClass` unregisters on drop.
    _class: Option<WindowClass>,
    sink: RealTraySink,
    tray: TrayPresenter,
    coordinator: Coordinator,
    timer: AdaptiveTimer,
    origin: Instant,
    log: Logger,
    taskbar_message: u32,
    worker: Option<WorkerRecord>,
    /// Read-only report-mode ListView of the visible preview window shell.
    list_view: Option<Hwnd>,
    settings_tab: Option<Hwnd>,
    settings_pages: [Option<Hwnd>; 5],
    settings_close_button: Option<Hwnd>,
    settings_apply_button: Option<Hwnd>,
    settings_tool_button: Option<Hwnd>,
    settings_autostart_button: Option<Hwnd>,
    settings_autostart_hint: Option<Hwnd>,
    settings_status: Option<Hwnd>,
    settings_editor: Option<g2_settings_ui::SettingsControls>,
    active_settings_page: usize,
    /// Current per-monitor DPI and UI font for each top-level window.
    main_dpi: u32,
    settings_dpi: u32,
    main_font: Option<Font>,
    settings_font: Option<Font>,
    /// Small STATIC below the table holding the commit-charge line.
    commit_label: Option<Hwnd>,
    clean_button: Option<Hwnd>,
    settings_button: Option<Hwnd>,
    elevate_button: Option<Hwnd>,
    last_commit_text: Option<String>,
    /// Last nine cell pairs actually written to the ListView. `None` means a
    /// full refill is required (first heavy snapshot or failed update).
    last_rows: Option<[(String, String); 9]>,
    /// `MemoREDUCT_RS_SMOKE_LISTVIEW=1`: read the cells back after each fill.
    smoke_listview: bool,
    /// `MEMREDUCT_RS_SMOKE_SETTINGS=1`: open from WM_COMMAND 152, then verify
    /// five tabs and the 0 -> 1 -> 4 selection sequence from an internal post.
    smoke_settings: bool,
    /// Bitmask of settings pages successfully selected during the smoke:
    /// expected bits 0, 1 and 4 (initial, then the two WM_NOTIFY selections).
    settings_smoke_mask: u8,
    smoke: Option<SmokeState>,
    fake_delay_ms: u64,
    auto_smoke: bool,
    simulated_elevation: bool,
    /// Expected coordinator policy derived from the supplied `--smoke-profile`
    /// (only for `--smoke-auto`); `None` means the threshold=0 smoke default.
    profile_policy: Option<AutoPolicy>,
    /// Smoke-only lock exercise selected by the test environment variable
    /// `MEMREDUCT_RS_SMOKE_LOCK` (`local` / `local-busy`). Empty/unset => None.
    smoke_lock: SmokeLockMode,
    /// Smoke-only fault injection: suppress WM_APP_JOB_DONE and require the
    /// UI timer's slot poll to accept the worker outcome.
    drop_job_done: bool,
    lock_busy_jobs: u32,
    /// True only for the explicit `--smoke-write-profile` opt-in. Controls the
    /// smoke verdict even if the write path could not be set (it always is
    /// set for an opt-in because the CLI requires `--smoke-profile`).
    statistics_write_requested: bool,
    /// The one explicitly supplied `--smoke-profile` path when writing was
    /// opted in; `None` means this run can never write statistics. It is
    /// never derived from the real user profile or from any search.
    statistics_write_path: Option<PathBuf>,
    /// Successful calls to `write_statistic_last_reduct` (Ok, whether or not
    /// the bytes changed), Ok outcomes with `changed=true`, and Err calls.
    stats_writes: u32,
    stats_write_changes: u32,
    stats_write_failures: u32,
    snapshots: u32,
    light_cycles: u32,
    heavy_cycles: u32,
    snapshots_with_physical: u32,
    jobs_started: u32,
    jobs_accepted: u32,
    jobs_stale: u32,
    clean_reports: u32,
    clean_successes: u32,
    auto_evaluations: u32,
    auto_starts: u32,
    auto_accepts: u32,
    auto_successes: u32,
    auto_deferred: u32,
    auto_throttled: u32,
    auto_idle: u32,
    auto_start_failures: u32,
    auto_reevals: u32,
    auto_reeval_throttled: u32,
    auto_reeval_started: u32,
    auto_reeval_wait_ms: u64,
    menu_open: bool,
    exiting: bool,
    timer_killed: bool,
    tray_stopped: bool,
    quit_posted: bool,
    exit_deadline_ms: Option<u64>,
    timer_arm_failures: u32,
    auto_timer_deadline: Option<u64>,
    last_snapshot: Option<MemorySnapshot>,
    last_sample: Option<Sample>,
    /// Reused only by heavy cycles (`heavy_memory_snapshot_with`); light
    /// cycles and light auto samples never touch it.
    pagefile_buffer: win::PagefileBuffer,
    /// Bench build only: Local named event to signal after the first accepted
    /// tray Add and heavy snapshot. Unset in the normal GUI build.
    #[cfg(feature = "bench")]
    bench_ready_event: Option<String>,
    /// Bench build only: JSONL self-log path written together with the event.
    #[cfg(feature = "bench")]
    bench_selflog: Option<PathBuf>,
    #[cfg(feature = "bench")]
    bench_ready_signaled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LogHealth { Unknown, Written, Full, Failed }

impl LogHealth {
    fn test_control(self, ru: bool, saved: bool, draft: bool) -> (&'static str, bool) {
        match (saved, draft, ru) {
            (true, false, true) => ("Нажмите «Применить», чтобы отключить диагностику.", false),
            (true, false, false) => ("Select Apply to turn off diagnostics.", false),
            (false, true, true) => ("Нажмите «Применить», чтобы включить диагностику.", false),
            (false, true, false) => ("Select Apply to turn on diagnostics.", false),
            _ => (self.label(ru, saved), saved && draft),
        }
    }

    fn label(self, ru: bool, enabled: bool) -> &'static str {
        match (enabled, self, ru) {
            (false, _, true) => "Для проверки включите диагностику и нажмите «Применить».",
            (false, _, false) => "To test logging, enable diagnostics and select Apply.",
            (_, Self::Unknown, true) => "Диагностика включена. В этом сеансе записей ещё нет.",
            (_, Self::Unknown, false) => "Diagnostics enabled. No events written this session.",
            (_, Self::Written, true) => "Последняя запись в журнал прошла успешно.",
            (_, Self::Written, false) => "Last write to the log succeeded.",
            (_, Self::Full, true) => "Достигнут предел 1 МиБ. Перенесите журнал и повторите проверку.",
            (_, Self::Full, false) => "Limit of 1 MiB reached. Move the file and test again.",
            (_, Self::Failed, true) => "Сбой записи. Проверьте доступ, свободное место и целостность журнала.",
            (_, Self::Failed, false) => "Write failed. Check folder access, disk space and the log file.",
        }
    }
}

// A transient sharing/writer conflict does not invalidate the in-memory
// scheduler. Undecodable or incompatible history does, even after startup.
fn history_problem_on_write(error: &g2_store::StoreError) -> Option<g2_store::HistoryProblem> {
    use g2_store::{HistoryProblem, StoreError};
    match error {
        StoreError::InvalidValue { key, .. } if key == g2_store::STATISTIC_LAST_REDUCT_KEY =>
            Some(HistoryProblem::InvalidStatistic),
        StoreError::InvalidValue { .. } => Some(HistoryProblem::InvalidAutoHistory),
        StoreError::Profile(_) => Some(HistoryProblem::Unreadable),
        StoreError::Io { .. } | StoreError::InvalidKey { .. } => None,
    }
}

struct DesktopRuntime {
    profile: PathBuf,
    settings: G2Settings,
    catalog: LocaleCatalog,
    labels: Labels,
    elevated: bool,
    cleanup_available: bool,
    allow_auto: bool,
    startup_history: g2_store::StartupHistory,
    start_minimized: bool,
    portable: bool,
    hotkey: Option<(i32, u16)>,
    hotkey_startup_error: Option<String>,
    cleanup_status: DesktopStatus,
    rule_mode: RuleMode,
    low_notification: Option<Result<win::LowMemoryNotification, win::Win32Error>>,
    low_sample: Option<g2_rules::LowSample>,
    log_health: Cell<LogHealth>,
    modal_action_open: bool,
    elevation_pending: bool,
    tray_available: bool,
    autostart_action: Option<bool>,
    dark: bool,
}

impl DesktopRuntime {
    fn record_write(&self, result: std::io::Result<()>) -> std::io::Result<()> {
        self.log_health.set(match &result {
            Ok(()) => LogHealth::Written,
            Err(error) if error.kind() == std::io::ErrorKind::FileTooLarge => LogHealth::Full,
            Err(_) => LogHealth::Failed,
        });
        result
    }

    fn access(&self, busy: bool, menu: bool) -> Access {
        Access { elevated: self.elevated, opted_in: self.allow_auto, available: self.cleanup_available,
            history_problem: self.startup_history.err(),
            busy, modal: menu || self.modal_action_open, mode: self.rule_mode }
    }
}

// Current hints follow the selected language. A recorded result stays exactly
// as displayed (and logged) when it was received.
enum DesktopStatus {
    Hint(PreviewText),
    Message(String),
    Result {
        outcome: g2_outcome::CleanupOutcome,
        notice: Option<String>,
    },
}

impl DesktopStatus {
    fn completed(outcome: g2_outcome::CleanupOutcome) -> Self {
        Self::Result { outcome, notice: None }
    }

    fn set_message(&mut self, text: String, cleanup_available: bool) {
        let Self::Result { outcome, notice } = self else {
            *self = Self::Message(text);
            return;
        };
        // Shell and settings errors share the dashboard's two lines. Keep the
        // restart instruction visible if cleanup was blocked after the result.
        *notice = if text.is_empty() {
            None
        } else if cleanup_available {
            Some(text)
        } else {
            // A restore failure blocks further jobs. Its first summary line
            // already contains the compact, localized restart instruction.
            let restart = outcome.summary.lines().next().unwrap_or_default();
            Some(format!("{restart}\r\n{text}"))
        };
    }

    fn visible_result(&self, busy: bool) -> Option<&g2_outcome::CleanupOutcome> {
        match self {
            Self::Result { outcome, .. } if !busy => Some(outcome),
            _ => None,
        }
    }

    fn text<'a>(&'a self, labels: &Labels, busy: bool, elevated: bool, hotkey_error: Option<&'a str>) -> &'a str {
        if busy {
            return PreviewText::Cleaning.get(labels);
        }
        match self {
            Self::Hint(hint) => hint.get(labels),
            Self::Result { outcome, notice } => notice.as_deref().unwrap_or(&outcome.summary),
            Self::Message(text) if !text.is_empty() => text,
            _ => hotkey_error.unwrap_or_else(|| {
                if elevated { "" } else { PreviewText::ElevationHint.get(labels) }
            }),
        }
    }
}

enum HostMode<'a> {
    Smoke(&'a SmokeOptions),
    Desktop(Box<DesktopRuntime>),
}

fn desktop_policy(desktop: &DesktopRuntime) -> AutoPolicy {
    active_policy(&desktop.settings, desktop.access(false, false))
}

// The scheduler still owns pauses and busy jobs. An empty automatic plan,
// however, must never count as a failed attempt or alter retry history.
fn active_policy(settings: &G2Settings, access: Access) -> AutoPolicy {
    if access.opted_in && access.elevated && access.available && access.history_problem.is_none()
        && g2_rules::has_automatic_actions(settings)
    {
        g2_config::auto_policy(settings)
    } else {
        AutoPolicy::default()
    }
}

fn auto_enabled(policy: AutoPolicy) -> bool {
    policy.threshold_enabled || policy.interval_enabled
}

fn uses_rtl(labels: &Labels) -> bool {
    matches!(labels.language(), "العربية" | "עברית" | "فارسی")
}

fn desktop_settings_title(labels: &Labels) -> String {
    format!("{DESKTOP_WINDOW_TITLE} • {}", labels.text(ids::IDS_SETTINGS))
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    // Explorer can synchronously broadcast while a Win32 call holds HOST.
    // Keep the receiver and its one pending request accessible in that case.
    static TASKBAR_TARGET: Cell<Option<(Hwnd, u32)>> = const { Cell::new(None) };
    static TRAY_RESTORE_PENDING: Cell<bool> = const { Cell::new(false) };
}

fn replace_host(host: Option<Host>) -> Option<Host> {
    let target = host.as_ref().and_then(|host| Some((host.main_hwnd()?, host.taskbar_message)));
    TASKBAR_TARGET.set(target.filter(|&(_, message)| message != 0));
    TRAY_RESTORE_PENDING.set(false);
    HOST.with(|cell| cell.replace(host))
}

fn queue_tray_restore(hwnd: Hwnd, message: u32, wake: impl FnOnce()) -> bool {
    if TASKBAR_TARGET.get() != Some((hwnd, message)) {
        return false;
    }
    // Mark first. A failed post or a nested dispatch that cannot borrow
    // HOST leaves the request for the existing timer, without a repost loop.
    if !TRAY_RESTORE_PENDING.replace(true) {
        wake();
    }
    true
}

fn with_host<R>(action: impl FnOnce(&mut Host) -> R) -> Option<R> {
    HOST.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => guard.as_mut().map(action),
        Err(_) => None,
    })
}

/// `WM_APP_SMOKE_LAYOUT`: resize the real preview top-level (which makes
/// Windows send WM_SIZE synchronously) and then inject a per-monitor
/// WM_DPICHANGED(144) with a live suggested RECT. `SendMessageW` is called
/// without holding the Host borrow, so the nested WndProc can lay out.
fn drive_layout_smoke(main_hwnd: Hwnd) {
    let details = with_host(|host| {
        if !host
            .window
            .as_ref()
            .is_some_and(|window| window.hwnd() == main_hwnd)
        {
            return None;
        }
        match g2_win_gui::get_window_rect(main_hwnd) {
            Ok(rect) => Some((rect, host.main_dpi)),
            Err(error) => {
                host.log.line(&format!(
                    "layout smoke: initial GetWindowRect failed: {error}"
                ));
                None
            }
        }
    })
    .flatten();
    let Some((initial, dpi)) = details else {
        with_host(|host| {
            host.log
                .line("layout smoke: after_resize ok=false; main window missing")
        });
        return;
    };
    let width = g2_win_gui::scale_for_dpi(760, dpi);
    let height = g2_win_gui::scale_for_dpi(520, dpi);
    with_host(|host| {
        host.log.line(&format!(
            "layout smoke: resizing real main window to {width}x{height} at dpi={dpi}"
        ))
    });
    if let Err(error) =
        g2_win_gui::move_window(main_hwnd, initial.left, initial.top, width, height)
    {
        with_host(|host| {
            host.log.line(&format!(
                "layout smoke: after_resize ok=false; MoveWindow failed: {error}"
            ))
        });
        return;
    }
    with_host(|host| {
        host.verify_main_layout(dpi, "after_resize");
    });

    let synthetic_dpi = 144u32;
    let width = g2_win_gui::scale_for_dpi(760, synthetic_dpi);
    let height = g2_win_gui::scale_for_dpi(520, synthetic_dpi);
    let suggested = g2_win_gui::Rect::new(
        initial.left,
        initial.top,
        initial.left + width,
        initial.top + height,
    );
    g2_win_gui::send_dpi_change(main_hwnd, synthetic_dpi as u16, &suggested);
    with_host(|host| {
        host.verify_main_layout(synthetic_dpi, "after_dpi144");
    });

    // When -Settings and -Layout are combined, the settings window already
    // exists (the queued Settings messages precede this driver). Exercise a
    // real resize and the same synthetic per-monitor DPI change for it too.
    let settings = with_host(|host| {
        host.settings_window.as_ref().and_then(|window| {
            let hwnd = window.hwnd();
            g2_win_gui::get_window_rect(hwnd)
                .ok()
                .map(|rect| (hwnd, rect, host.settings_dpi))
        })
    })
    .flatten();
    if let Some((settings_hwnd, rect, settings_dpi)) = settings {
        let width = g2_win_gui::scale_for_dpi(700, settings_dpi);
        let height = g2_win_gui::scale_for_dpi(460, settings_dpi);
        with_host(|host| {
            host.log.line(&format!(
                "layout smoke: resizing real settings window to {width}x{height} at dpi={settings_dpi}"
            ))
        });
        if let Err(error) =
            g2_win_gui::move_window(settings_hwnd, rect.left, rect.top, width, height)
        {
            with_host(|host| {
                host.log.line(&format!(
                    "layout smoke: settings_after_resize ok=false; MoveWindow failed: {error}"
                ))
            });
            return;
        }
        with_host(|host| {
            host.verify_settings_layout(settings_dpi, "settings_after_resize");
        });

        let width = g2_win_gui::scale_for_dpi(700, synthetic_dpi);
        let height = g2_win_gui::scale_for_dpi(460, synthetic_dpi);
        let suggested = g2_win_gui::Rect::new(
            rect.left,
            rect.top,
            rect.left + width,
            rect.top + height,
        );
        g2_win_gui::send_dpi_change(settings_hwnd, synthetic_dpi as u16, &suggested);
        with_host(|host| {
            host.verify_settings_layout(synthetic_dpi, "settings_after_dpi144");
        });
    }
}

/// Smoke probe for the residual contract: WM_CLOSE while `exiting` is already
/// set must be consumed without hiding the window, killing the timer, posting
/// WM_QUIT again, or starting another exit. The probe sets the same `exiting`
/// flag the real `request_exit` sets, sends a real synchronous WM_CLOSE via
/// window_proc, checks the state, then restores the flag so the normal smoke
/// deadline/close path can continue.
fn drive_exiting_close_smoke(main_hwnd: Hwnd) {
    let visible_before = with_host(|host| {
        if !host
            .window
            .as_ref()
            .is_some_and(|window| window.hwnd() == main_hwnd)
        {
            host.log
                .line("exiting close smoke: ok=false; main window missing");
            return Some(false);
        }
        let visible = g2_win_gui::is_window_visible(main_hwnd);
        host.log.line(&format!(
            "exiting close smoke: set exiting=true; sending WM_CLOSE (visible_before={visible})"
        ));
        host.exiting = true;
        Some(visible)
    })
    .flatten();
    let Some(visible_before) = visible_before else {
        return;
    };
    g2_win_gui::send_close(main_hwnd);
    with_host(|host| {
        let visible_after = g2_win_gui::is_window_visible(main_hwnd);
        let timer_untouched = !host.timer_killed;
        let quit_not_posted = !host.quit_posted;
        let ok = visible_before
            && visible_after
            && host.exiting
            && timer_untouched
            && quit_not_posted;
        host.exiting = false;
        host.log.line(&format!(
            "exiting close smoke: ok={ok} visible_before={visible_before} visible_after={visible_after} timer_killed={} quit_posted={} exiting_after_restore={}",
            host.timer_killed, host.quit_posted, host.exiting
        ));
    });
}

fn smoke_probe_allowed(hwnd: Hwnd) -> bool {
    with_host(|host| host.smoke.is_some() && !host.exiting && host.main_hwnd() == Some(hwnd))
        .unwrap_or(false)
}

extern "system" fn window_proc(
    hwnd: Hwnd,
    message: u32,
    wparam: Wparam,
    lparam: Lparam,
) -> g2_win_gui::Lresult {
    if let Some(result) = g2_dashboard::handle_paint(hwnd, message, wparam, lparam) {
        return result;
    }
    match message {
        0x0138 => g2_win_gui::window_static_colors(wparam), // WM_CTLCOLORSTATIC
        // IsDialogMessageW asks a modeless window for the default button
        // when Enter is pressed in an edit control. This is a custom window,
        // so DefDlgProc does not provide the answer for us.
        0x0400 if with_host(|host| {
            host.settings_window.as_ref().map(Window::hwnd) == Some(hwnd)
                && host.settings_apply_button.is_some()
        }) == Some(true) => ((0x534b << 16) | SETTINGS_APPLY_COMMAND) as isize, // DM_GETDEFID
        WM_TIMER => {
            with_host(|host| host.on_wm_timer(wparam));
            0
        }
        WM_APP_JOB_DONE => {
            with_host(|host| host.on_job_done(hwnd, wparam, lparam));
            0
        }
        g2_settings_ui::DIAGNOSTIC_DRAFT_CHANGED => {
            with_host(|host| {
                if !host.exiting && host.settings_window.as_ref().map(Window::hwnd) == Some(hwnd)
                    && host.active_settings_page == 4 && g2_win_gui::is_window_visible(hwnd) {
                    host.refresh_settings_tool();
                }
            });
            0
        }
        WM_APP_RESTORE_TRAY => {
            with_host(|host| {
                if host.main_hwnd() == Some(hwnd) && !host.exiting && TRAY_RESTORE_PENDING.replace(false) {
                    host.on_taskbar_created();
                }
            });
            0
        }
        #[cfg(feature = "bench")]
        WM_APP_BENCH_PING => with_host(|host| host.coordinator.is_busy() as isize).unwrap_or(2),
        WM_APP_SMOKE_SETTINGS if smoke_probe_allowed(hwnd) => {
            let tab = with_host(Host::begin_settings_smoke_notifications).flatten();
            let settings_hwnd =
                with_host(|host| host.settings_window.as_ref().map(Window::hwnd)).flatten();
            if let (Some(settings_hwnd), Some(tab)) = (settings_hwnd, tab) {
                for index in [1usize, 4usize] {
                    let prepared =
                        with_host(|host| host.prepare_settings_tab_for_notify(index)).unwrap_or(false);
                    if !prepared {
                        with_host(|host| {
                            host.log.line(&format!(
                                "settings smoke: could not preselect tab {index}"
                            ));
                        });
                        continue;
                    }
                    let header = g2_win_gui::NmHdr {
                        hwnd_from: tab,
                        id_from: 0,
                        code: g2_win_gui::TCN_SELCHANGE,
                    };
                    with_host(|host| {
                        host.log.line(&format!(
                            "settings smoke: SendMessage WM_NOTIFY TCN_SELCHANGE (cur_sel={index})"
                        ));
                    });
                    // Synchronous, in-process, with a live NMHDR on this stack
                    // frame. The nested WndProc consumes it as WM_NOTIFY; the
                    // pointer never crosses a process or outlives SendMessageW.
                    g2_win_gui::send_tab_notification(settings_hwnd, &header);
                }
            }
            if let Some(settings_hwnd) = settings_hwnd {
                // Real WM_CLOSE through window_proc: closing the owned settings
                // window must hide it without touching the main window/tray.
                g2_win_gui::send_close(settings_hwnd);
            }
            with_host(|host| host.finish_settings_smoke_notifications());
            0
        }
        WM_APP_SMOKE_LAYOUT if smoke_probe_allowed(hwnd) => {
            drive_layout_smoke(hwnd);
            0
        }
        WM_APP_SMOKE_EXITING_CLOSE if smoke_probe_allowed(hwnd) => {
            drive_exiting_close_smoke(hwnd);
            0
        }
        WM_SIZE => {
            with_host(|host| host.on_window_size(hwnd, lparam));
            0
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            with_host(|host| {
                if host.main_hwnd() == Some(hwnd) && !host.exiting {
                    host.refresh_desktop_appearance();
                }
            });
            // SAFETY: forward the original message to preserve system behavior.
            #[allow(unsafe_code)]
            unsafe { g2_win_gui::def_window_proc(hwnd, message, wparam, lparam) }
        }
        WM_GETMINMAXINFO => {
            if let Some((dpi, (width, height))) = with_host(|host| {
                host.desktop.as_ref()?;
                if host.main_hwnd() == Some(hwnd) {
                    Some((host.main_dpi, g2_dashboard::MINIMUM_SIZE))
                } else if host.settings_window.as_ref().map(Window::hwnd) == Some(hwnd) {
                    Some((host.settings_dpi, SETTINGS_MINIMUM_SIZE))
                } else {
                    None
                }
            }).flatten() {
                let mut min_w = g2_win_gui::scale_for_dpi(width, dpi);
                let mut min_h = g2_win_gui::scale_for_dpi(height, dpi);
                if let Ok(work) = g2_win_gui::monitor_work_area(hwnd) {
                    let (work_width, work_height) = rect_size(work);
                    min_w = min_w.min(work_width);
                    min_h = min_h.min(work_height);
                }
                // SAFETY: WM_GETMINMAXINFO receives a live writable MINMAXINFO.
                #[allow(unsafe_code)]
                unsafe { g2_win_gui::set_minimum_track_size(lparam, min_w, min_h) };
            }
            0
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xFFFF) as u32;
            if with_host(|host| host.prepare_dpi_change(hwnd, new_dpi)).unwrap_or(false) {
                // SAFETY: Windows supplies a live RECT for WM_DPICHANGED.
                // The in-process layout smoke sends a live stack RECT.
                #[allow(unsafe_code)]
                let suggested = unsafe { g2_win_gui::suggested_rect(lparam) };
                if let Some(mut rect) = suggested {
                    let is_desktop = with_host(|host| host.desktop.is_some()).unwrap_or(false);
                    if is_desktop && let Ok(work) = g2_win_gui::work_area_for_rect(&rect) {
                        rect = fit_window_to_work_area(rect, work);
                    }
                    let result = g2_win_gui::move_window(
                        hwnd,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                    );
                    if let Err(error) = result {
                        with_host(|host| {
                            host.log.line(&format!(
                                "layout: WM_DPICHANGED suggested-rect MoveWindow failed: {error}"
                            ));
                        });
                    }
                }
                with_host(|host| host.layout_for_window(hwnd, "WM_DPICHANGED"));
            }
            0
        }
        WM_COMMAND => {
            let command = (wparam & 0xFFFF) as u32;
            match command {
                id if id == TrayCommand::Clean.id() && with_host(|host| {
                    is_clean_command(wparam, lparam, host.clean_button)
                }) == Some(true) => run_manual_command(hwnd, ManualEntry::Normal, None),
                id if wparam >> 16 == 0 && lparam == 0 && let Some(entry) = cleanup_menu_entry(id) => {
                    run_manual_command(hwnd, ManualEntry::Normal, Some(entry.region));
                }
                g2_win_gui::ABOUT_COMMAND => run_about_command(hwnd),
                TRAY_ABOUT if wparam >> 16 == 0 && lparam == 0 => run_about_command(hwnd),
                TRAY_WEBSITE if wparam >> 16 == 0 && lparam == 0 => run_tray_website(hwnd),
                ELEVATE_CLEAN_COMMAND if with_host(|host| {
                    is_elevate_click(wparam, lparam, host.elevate_button)
                }) == Some(true) => run_manual_command(hwnd, ManualEntry::Normal, None),
                VIEW_PLAN_COMMAND if wparam >> 16 == 0 && lparam == 0 => run_plan_view(hwnd),
                g2_dashboard::DETAILS_COMMAND if wparam >> 16 == 0 => run_result_details(hwnd, lparam),
                SETTINGS_APPLY_COMMAND if wparam >> 16 == 0 => run_apply_command(hwnd, lparam),
                SETTINGS_TOOL_COMMAND if wparam >> 16 == 0 => run_settings_tool(hwnd, lparam),
                TRAY_OBSERVE | TRAY_PAUSE if wparam >> 16 == 0 && lparam == 0 => {
                    with_host(|host| {
                        if host.main_hwnd() == Some(hwnd) {
                            host.toggle_rule_mode(if command == TRAY_OBSERVE { RuleMode::Observe } else { RuleMode::Paused });
                        }
                    });
                }
                _ => match TraySetting::from_command(command) {
                    Some(edit) if wparam >> 16 == 0 && lparam == 0 => run_tray_setting(hwnd, edit),
                    _ => { with_host(|host| host.on_command(hwnd, wparam, lparam)); }
                }
            }
            0
        }
        WM_HOTKEY => {
            if with_host(|host| {
                host.main_hwnd() == Some(hwnd)
                    && host.desktop.as_ref().and_then(|desktop| desktop.hotkey)
                        .is_some_and(|(id, _)| id as usize == wparam)
            }).unwrap_or(false) {
                run_manual_command(hwnd, ManualEntry::Normal, None);
            }
            0
        }
        WM_CONTEXTMENU if show_plan_menu(hwnd, wparam, lparam) => 0,
        g2_desktop::ACTIVATE_MESSAGE => {
            with_host(|host| {
                if host.desktop.is_some() && host.main_hwnd() == Some(hwnd) && !host.exiting {
                    host.show_window_from_tray(hwnd);
                }
            });
            0
        }
        WM_NOTIFY => {
            // Only style the real desktop push buttons. The native split
            // button retains its entire renderer, including its arrow hit area.
            if matches!(wparam as u32, ELEVATE_CLEAN_COMMAND | g2_dashboard::DETAILS_COMMAND | SETTINGS_APPLY_COMMAND
                | SETTINGS_CLOSE_COMMAND | SETTINGS_AUTOSTART_COMMAND | SETTINGS_TOOL_COMMAND)
                || wparam == TrayCommand::Settings.id() as usize
            {
                // SAFETY: This is the synchronous WM_NOTIFY payload. The
                // callback verifies the sender against desktop button HWNDs
                // even while a nested paint occurs during a host operation.
                #[allow(unsafe_code)]
                let drawn = unsafe {
                    g2_win_gui::draw_action_button(lparam, |button| g2_dashboard::button_style(hwnd, button))
                };
                if let Some(result) = drawn {
                    return result;
                }
            }
            if wparam == TrayCommand::Clean.id() as usize && show_cleanup_dropdown(hwnd, lparam) {
                return 0;
            }
            let handled = with_host(|host| {
                if host.settings_window.as_ref().map(Window::hwnd) != Some(hwnd) {
                    return false;
                }
                // SAFETY: comctl32 sends a live NMHDR to its parent. The
                // settings smoke likewise sends a live header synchronously.
                #[allow(unsafe_code)]
                let header = unsafe { g2_win_gui::notification_header(lparam) };
                header.is_some_and(|header| host.on_wm_notify(header))
            });
            if handled.unwrap_or(false) {
                0
            } else {
                // SAFETY: all message parameters come from this WndProc call.
                #[allow(unsafe_code)]
                unsafe { g2_win_gui::def_window_proc(hwnd, message, wparam, lparam) }
            }
        }
        WM_CLOSE => {
            with_host(|host| host.on_window_close(hwnd));
            0
        }
        WM_DESTROY => {
            with_host(|host| {
                if host.main_hwnd() == Some(hwnd) {
                    host.post_quit_once();
                }
            });
            0
        }
        TRAY_CALLBACK_MSG => {
            dispatch_tray_callback(hwnd, wparam, lparam);
            0
        }
        WM_POWERBROADCAST => {
            with_host(|host| {
                if host.main_hwnd() == Some(hwnd) {
                    host.on_power_broadcast(wparam);
                }
            });
            1
        }
        _ => {
            if queue_tray_restore(hwnd, message, || {
                let _ = g2_win_gui::post_message(hwnd, WM_APP_RESTORE_TRAY, 0, 0);
            }) {
                0
            } else {
                // SAFETY: all message parameters come from this WndProc call.
                #[allow(unsafe_code)]
                unsafe { g2_win_gui::def_window_proc(hwnd, message, wparam, lparam) }
            }
        }
    }
}

fn dispatch_tray_callback(hwnd: Hwnd, wparam: Wparam, lparam: Lparam) {
    let payload = lparam as u32;
    let event = payload & 0xFFFF;
    let is_v4 = (payload >> 16) == TRAY_ICON_ID;
    if !is_v4 && !(payload >> 16 == 0 && wparam == TRAY_ICON_ID as usize) {
        return;
    }
    let Some(is_desktop) = with_host(|host| {
        if host.main_hwnd() != Some(hwnd) || host.exiting || host.menu_open
            || host.desktop.as_ref().is_some_and(|desktop| desktop.modal_action_open)
        {
            return None;
        }
        Some(host.desktop.is_some())
    }).flatten() else { return; };

    match event {
        WM_CONTEXTMENU | WM_RBUTTONUP => {
            let Some(menu) = with_host(|host| {
                host.menu_open = true;
                host.desktop.as_ref().map(|desktop| {
                    build_desktop_tray_menu(
                        &desktop.labels, &desktop.settings, desktop.elevated,
                        win::windows_version().ok(), desktop.rule_mode,
                        desktop.cleanup_available && !host.coordinator.is_busy() && !desktop.modal_action_open,
                    )
                })
            }) else { return; };
            let result = match menu {
                Some(menu) => menu.and_then(|menu| {
                    // Version 4 passes the icon anchor in wParam, including for
                    // keyboard context-menu invocation and negative monitors.
                    let position = (is_v4 && event == WM_CONTEXTMENU).then(|| g2_win_gui::Point {
                        x: wparam as i16 as i32,
                        y: (wparam >> 16) as i16 as i32,
                    });
                    menu.track_tray_popup(hwnd, position)
                }),
                None => g2_win_gui::show_tray_menu(hwnd),
            };
            with_host(|host| {
                host.menu_open = false;
                if let Err(error) = result {
                    host.log.line(&format!("tray menu failed: {error}"));
                }
                let _ = host.arm_timer(host.now_ms());
            });
        }
        NIN_KEYSELECT => { with_host(|host| host.show_window_from_tray(hwnd)); }
        WM_LBUTTONDOWN | WM_MBUTTONDOWN if is_desktop => {
            let action = with_host(|host| host.desktop.as_ref().map(|desktop| {
                if event == WM_LBUTTONDOWN { desktop.settings.tray_action_dc }
                else { desktop.settings.tray_action_mc }
            })).flatten();
            match action {
                Some(TrayAction::ShowHide) => {
                    with_host(|host| host.toggle_desktop_window_from_tray(hwnd));
                }
                Some(TrayAction::Clean) => run_manual_command(hwnd, ManualEntry::Normal, None),
                Some(TrayAction::TaskManager) => run_task_manager_action(hwnd),
                None => {}
            }
        }
        _ => {}
    }
}

// See src/resource.h for the static menu ids. Numeric commands encode the
// value instead of a changing position within the generated preset list.
const TRAY_DISABLE_THRESHOLD: u32 = 166;
const TRAY_DISABLE_INTERVAL: u32 = 167;
const TRAY_SETTINGS: u32 = 168;
const TRAY_WEBSITE: u32 = 169;
const TRAY_ABOUT: u32 = 170;
const TRAY_THRESHOLD_BASE: u32 = 2000;
const TRAY_INTERVAL_BASE: u32 = 3000;
const TRAY_MAX_THRESHOLD: u32 = 100;
const TRAY_MAX_INTERVAL: u32 = MAX_INTERVAL_MINUTES as u32;

#[derive(Clone, Copy)]
struct TrayRegion {
    command: u32,
    region: mask::Region,
    label: u16,
    suffix: &'static str,
}

const TRAY_REGIONS: [TrayRegion; 8] = [
    TrayRegion { command: 172, region: mask::Region::WorkingSet, label: ids::IDS_MEMREGION_WORKINGSET, suffix: "" },
    TrayRegion { command: 173, region: mask::Region::SystemFileCache, label: ids::IDS_MEMREGION_SYSTEMFILECACHE, suffix: "" },
    TrayRegion { command: 174, region: mask::Region::ModifiedFileCache, label: ids::IDS_MEMREGION_MODIFIEDFILECACHE, suffix: "" },
    TrayRegion { command: 177, region: mask::Region::StandbyPriority0List, label: ids::IDS_MEMREGION_STANDBYLISTPRIORITY0, suffix: "" },
    TrayRegion { command: 176, region: mask::Region::StandbyList, label: ids::IDS_MEMREGION_STANDBYLIST, suffix: "*" },
    TrayRegion { command: 175, region: mask::Region::ModifiedPageList, label: ids::IDS_MEMREGION_MODIFIEDLIST, suffix: "*" },
    TrayRegion { command: 178, region: mask::Region::RegistryCache, label: ids::IDS_MEMREGION_REGISTRYCACHE, suffix: " (win8.1+)" },
    TrayRegion { command: 179, region: mask::Region::CombineMemoryLists, label: ids::IDS_MEMREGION_COMBINEMEMORYLISTS, suffix: " (win10+)" },
];

pub(crate) fn region_label_id(region: mask::Region) -> u16 {
    TRAY_REGIONS.iter().find(|entry| entry.region == region)
        .expect("every cleanup region has a tray label").label
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TraySetting {
    Region(mask::Region),
    Threshold(Option<u8>),
    Interval(Option<u16>),
}

impl TraySetting {
    fn from_command(command: u32) -> Option<Self> {
        match command {
            TRAY_DISABLE_THRESHOLD => Some(Self::Threshold(None)),
            TRAY_DISABLE_INTERVAL => Some(Self::Interval(None)),
            id if (TRAY_THRESHOLD_BASE..=TRAY_THRESHOLD_BASE + TRAY_MAX_THRESHOLD).contains(&id) => {
                Some(Self::Threshold(Some((id - TRAY_THRESHOLD_BASE) as u8)))
            }
            id if (TRAY_INTERVAL_BASE + 1..=TRAY_INTERVAL_BASE + TRAY_MAX_INTERVAL).contains(&id) => {
                Some(Self::Interval(Some((id - TRAY_INTERVAL_BASE) as u16)))
            }
            id => TRAY_REGIONS.iter().find(|region| region.command == id)
                .map(|entry| Self::Region(entry.region)),
        }
    }

    fn enabled(self, elevated: bool, version: Option<win::WindowsVersion>) -> bool {
        match self {
            Self::Threshold(None) | Self::Interval(None) => true,
            Self::Region(region) => elevated && g2_plan_preview::region_available(region, version),
            Self::Threshold(Some(_)) | Self::Interval(Some(_)) => elevated,
        }
    }

    fn requires_warning(self, settings: &G2Settings) -> bool {
        match self {
            Self::Region(region) => region.bit() & mask::FREEZES != 0
                && g2_settings_ui::displayed_mask(settings.reduct_mask) & region.bit() == 0,
            _ => false,
        }
    }

    fn edited(self, settings: &G2Settings) -> Result<G2Settings, String> {
        let mut next = settings.clone();
        match self {
            Self::Region(region) => {
                let selected = g2_settings_ui::displayed_mask(settings.reduct_mask) ^ region.bit();
                next.reduct_mask = g2_settings_ui::edited_mask(settings.reduct_mask, selected)?;
            }
            Self::Threshold(value) => {
                next.autoreduct_enable = value.is_some();
                if let Some(value) = value {
                    next.autoreduct_value = value;
                }
            }
            Self::Interval(value) => {
                next.autoreduct_interval_enable = value.is_some();
                if let Some(value) = value {
                    next.autoreduct_interval_value = value;
                }
            }
        }
        Ok(next)
    }
}

fn tray_presets(current: u32, max_nearby: u32) -> Vec<u32> {
    let mut values: Vec<_> = (1..=8).map(|index| index * 10).collect();
    values.extend((current.saturating_sub(2).max(5))..=current.saturating_add(2).min(max_nearby));
    // Keep an existing edge value visible and selected, even when it falls
    // outside the C generator's nearby suggestions.
    values.push(current);
    values.sort_unstable();
    values.dedup();
    values
}

fn build_desktop_tray_menu(
    labels: &Labels,
    settings: &G2Settings,
    elevated: bool,
    version: Option<win::WindowsVersion>,
    mode: RuleMode,
    can_clean: bool,
) -> Result<PopupMenu, win::Win32Error> {
    let mut menu = PopupMenu::new()?;
    menu.append_item(TrayCommand::ShowWindow.id(), labels.text(ids::IDS_TRAY_SHOW))?;
    menu.append_separator()?;
    let ru = labels.language() == "Русский";
    menu.append_item_state(TrayCommand::Clean.id(), if can_clean { labels.text(ids::IDS_CLEAN) }
        else if ru { "Очистка недоступна" } else { "Cleanup unavailable" }, false, can_clean)?;
    menu.append_separator()?;

    let mut regions = PopupMenu::new()?;
    let selected = g2_settings_ui::displayed_mask(settings.reduct_mask);
    for entry in &TRAY_REGIONS {
        regions.append_item_state(
            entry.command,
            &format!("{}{}", labels.text(entry.label), entry.suffix),
            selected & entry.region.bit() != 0,
            TraySetting::Region(entry.region).enabled(elevated, version),
        )?;
    }
    menu.append_submenu(regions, if ru { "Области в профиле" } else if labels.language() == "English" {
        "Saved memory areas"
    } else { labels.text(ids::IDS_TRAY_POPUP_1) })?;

    let mut threshold = PopupMenu::new()?;
    threshold.append_item_state(
        TRAY_DISABLE_THRESHOLD, labels.text(ids::IDS_TRAY_DISABLE), !settings.autoreduct_enable, true,
    )?;
    threshold.append_separator()?;
    let current = u32::from(settings.autoreduct_value);
    for value in tray_presets(current, TRAY_MAX_THRESHOLD - 1) {
        threshold.append_item_state(
            TRAY_THRESHOLD_BASE + value, &format!("{value}%"),
            settings.autoreduct_enable && current == value, elevated,
        )?;
    }
    menu.append_submenu(threshold, labels.threshold_label(ids::IDS_TRAY_POPUP_2))?;

    let mut interval = PopupMenu::new()?;
    interval.append_item_state(
        TRAY_DISABLE_INTERVAL, labels.text(ids::IDS_TRAY_DISABLE), !settings.autoreduct_interval_enable, true,
    )?;
    interval.append_separator()?;
    let current = u32::from(settings.autoreduct_interval_value);
    for value in tray_presets(current, TRAY_MAX_INTERVAL) {
        interval.append_item_state(
            TRAY_INTERVAL_BASE + value, &format!("{value} {}", if ru { "мин." } else { "min." }),
            settings.autoreduct_interval_enable && current == value, elevated,
        )?;
    }
    menu.append_submenu(interval, labels.text(ids::IDS_TRAY_POPUP_3))?;

    menu.append_item_state(TRAY_OBSERVE,
        if ru { "Наблюдать за правилами без автоочистки" } else { "Observe rules without auto cleanup" },
        mode == RuleMode::Observe, mode != RuleMode::Paused)?;
    menu.append_item_state(TRAY_PAUSE,
        if ru { "Приостановить автоочистку" } else { "Pause auto cleanup" },
        mode == RuleMode::Paused, mode != RuleMode::Observe)?;

    menu.append_separator()?;
    menu.append_item(TRAY_SETTINGS, &format!("{}...", labels.text(ids::IDS_SETTINGS)))?;
    menu.append_separator()?;
    menu.append_item(TRAY_WEBSITE, labels.text(ids::IDS_WEBSITE))?;
    menu.append_item(TRAY_ABOUT, labels.text(ids::IDS_ABOUT))?;
    menu.append_separator()?;
    menu.append_item(TrayCommand::Exit.id(), labels.text(ids::IDS_EXIT))?;
    Ok(menu)
}

// C's IDM_CLEAN_* commands (180..187) follow the execution order. The
// separate tray checkboxes (172..179) edit ReductMask2 in a different order.
const CLEAN_REGION_BASE: u32 = 180;
const CLEAN_ONCE_HEADING: u32 = 188;

fn cleanup_menu_entry(command: u32) -> Option<TrayRegion> {
    let region = *mask::Region::ORDER.get(command.checked_sub(CLEAN_REGION_BASE)? as usize)?;
    TRAY_REGIONS.into_iter().find(|entry| entry.region == region)
}

fn build_cleanup_dropdown(
    labels: &Labels, version: Option<win::WindowsVersion>,
) -> Result<PopupMenu, win::Win32Error> {
    let mut menu = PopupMenu::new()?;
    let mut entries = TRAY_REGIONS;
    menu.append_item_state(CLEAN_ONCE_HEADING,
        if labels.language() == "Русский" { "Очистить один раз" } else { "Clean once" }, false, false)?;
    menu.append_separator()?;
    entries.sort_unstable_by_key(|entry| entry.region.index());
    for entry in entries {
        menu.append_item_state(
            CLEAN_REGION_BASE + entry.region.index() as u32,
            &format!("{}{}", labels.text(entry.label), entry.suffix),
            false, TraySetting::Region(entry.region).enabled(true, version),
        )?;
    }
    Ok(menu)
}

fn show_cleanup_dropdown(hwnd: Hwnd, lparam: Lparam) -> bool {
    let popup = with_host(|host| {
        let button = host.clean_button?;
        let desktop = host.desktop.as_ref()?;
        if host.main_hwnd() != Some(hwnd) || host.exiting || host.menu_open || host.coordinator.is_busy()
            || desktop.modal_action_open || !desktop.elevated || !desktop.cleanup_available
        {
            return None;
        }
        // SAFETY: this is a synchronous WM_NOTIFY for the main window's
        // clean button. Copy its NMHDR before entering the nested menu loop.
        #[allow(unsafe_code)]
        let header = unsafe { g2_win_gui::notification_header(lparam) }?;
        if header.code != g2_win_gui::BCN_DROPDOWN || header.hwnd_from != button
            || header.id_from != TrayCommand::Clean.id() as usize
        {
            return None;
        }
        host.menu_open = true;
        Some((button, build_cleanup_dropdown(&desktop.labels, win::windows_version().ok())))
    }).flatten();
    let Some((button, menu)) = popup else { return false; };
    // TrackPopupMenu pumps messages. Never keep the host borrowed here.
    let result = menu.and_then(|menu| {
        let rect = g2_win_gui::get_window_rect(button)?;
        menu.track_popup(hwnd, rect.left, rect.bottom)
    });
    with_host(|host| {
        host.menu_open = false;
        if let Err(error) = result && let Some(desktop) = &host.desktop {
            host.set_cleanup_status(PreviewText::CleanupMenuFailed.with_error(&desktop.labels, error));
        }
        if !host.exiting {
            let _ = host.arm_timer(host.now_ms());
        }
    });
    true
}

// A menu command has no source window. A split button sends BN_CLICKED
// (zero) with its own HWND. Ignore other notifications carrying the same ID.
fn is_clean_command(wparam: Wparam, lparam: Lparam, button: Option<Hwnd>) -> bool {
    wparam == TrayCommand::Clean.id() as Wparam
        && (lparam == 0 || button.is_some_and(|button| button.as_raw() as Lparam == lparam))
}

fn is_elevate_click(wparam: Wparam, lparam: Lparam, button: Option<Hwnd>) -> bool {
    wparam == ELEVATE_CLEAN_COMMAND as Wparam && lparam != 0
        && button.is_some_and(|item| item.as_raw() as Lparam == lparam)
}

/// Right-click or the keyboard context key is the only menu for the optional
/// preview. Neither this menu nor the read-only dialog contains a start action.
fn show_plan_menu(hwnd: Hwnd, source: Wparam, position: Lparam) -> bool {
    let context = with_host(|host| {
        let desktop = host.desktop.as_ref()?;
        let button = host.elevate_button.or(host.clean_button)?;
        if host.main_hwnd() != Some(hwnd) || button.as_raw() as Wparam != source || host.exiting
            || host.menu_open || desktop.modal_action_open || host.coordinator.is_busy()
            || !desktop.cleanup_available
        {
            return None;
        }
        let title = g2_plan_preview::title(&desktop.labels);
        host.menu_open = true;
        Some((button, title))
    }).flatten();
    let Some((button, title)) = context else { return false; };
    let result = PopupMenu::new().and_then(|mut menu| {
        menu.append_item(VIEW_PLAN_COMMAND, &format!("{title}…"))?;
        if position == -1 {
            let rect = g2_win_gui::get_window_rect(button)?;
            menu.track_popup(hwnd, rect.left, rect.bottom)
        } else {
            menu.track_popup(hwnd, position as i16 as i32, (position >> 16) as i16 as i32)
        }
    });
    with_host(|host| {
        host.menu_open = false;
        if let Err(error) = result && let Some(desktop) = &host.desktop {
            host.set_cleanup_status(PreviewText::CleanupMenuFailed.with_error(&desktop.labels, error));
        }
        if !host.exiting { let _ = host.arm_timer(host.now_ms()); }
    });
    true
}

fn run_plan_view(hwnd: Hwnd) {
    let view = with_host(|host| {
        if host.main_hwnd() != Some(hwnd) || host.exiting || host.menu_open || host.coordinator.is_busy() {
            return None;
        }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open || !desktop.cleanup_available { return None; }
        let plan = manual_request(&desktop.settings, None).plan();
        let labels = &desktop.labels;
        let content = g2_plan_preview::format_plan(labels, &plan, win::windows_version().ok());
        desktop.modal_action_open = true;
        Some((g2_plan_preview::title(labels), content, uses_rtl(labels)))
    }).flatten();
    let Some((title, content, rtl)) = view else { return; };
    let previous = g2_win_gui::focused_window();
    let _ = g2_win_gui::set_foreground_window(hwnd);
    if let Err(hr) = g2_win_gui::action_dialog::inspect(hwnd, DESKTOP_WINDOW_TITLE, title, &content, rtl) {
        report_dialog_error(hr);
    }
    finish_modal_action(hwnd, previous);
}

fn report_dialog_error(hr: i32) {
    with_host(|host| {
        if let Some(desktop) = host.desktop.as_ref() {
            host.set_cleanup_status(PreviewText::PlanFailed.with_error(&desktop.labels, format_args!("0x{hr:08X}")));
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ManualEntry {
    Normal,
    // These are considered only after Windows has granted elevation.
    VerifiedHandoff,
    RecheckHandoff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManualRoute {
    Elevate,
    Confirm,
    Start,
}

fn manual_route(
    elevated: bool, entry: ManualEntry, confirmation: bool, plan: &CleanupPlan,
) -> ManualRoute {
    // A verified, single-use request includes any consent already given in
    // the previous process. Never ask twice for the same operation.
    if entry == ManualEntry::VerifiedHandoff && elevated {
        return ManualRoute::Start;
    }
    if entry != ManualEntry::Normal || confirmation || plan.defaulted || plan.unknown_bits != 0
        || plan.effective_mask & mask::FREEZES != 0
    {
        return ManualRoute::Confirm;
    }
    if elevated { ManualRoute::Start } else { ManualRoute::Elevate }
}

fn manual_request(settings: &G2Settings, only: Option<mask::Region>) -> CleanupRequest {
    desktop_cleanup_request(settings.reduct_mask, settings.allow_standby_list_cleanup, false, only)
}

fn cleanup_intent(desktop: &DesktopRuntime) -> g2_desktop::HandoffIntent {
    g2_desktop::HandoffIntent::new(&desktop.profile, desktop.settings.reduct_mask,
        desktop.settings.is_show_reduct_confirmation, desktop.portable)
}

fn handoff_entry(
    received: Option<&g2_desktop::HandoffIntent>, current: &g2_desktop::HandoffIntent,
) -> ManualEntry {
    if received == Some(current) { ManualEntry::VerifiedHandoff } else { ManualEntry::RecheckHandoff }
}

struct ManualPrompt {
    request: CleanupRequest,
    title: &'static str,
    content: Option<String>,
    action: &'static str,
    rtl: bool,
    elevate: bool,
    confirmation: bool,
}

fn run_manual_command(hwnd: Hwnd, entry: ManualEntry, only: Option<mask::Region>) {
    let prompt = with_host(|host| {
        if host.main_hwnd() != Some(hwnd) || host.exiting || host.menu_open {
            return None;
        }
        let Some(desktop) = host.desktop.as_mut() else {
            if only.is_none() {
                host.start_manual_clean(hwnd, None);
            }
            return None;
        };
        if desktop.modal_action_open || host.coordinator.is_busy() {
            return None;
        }
        if !desktop.cleanup_available {
            if matches!(&desktop.cleanup_status, DesktopStatus::Message(text) if text.is_empty()) {
                desktop.cleanup_status = DesktopStatus::Hint(PreviewText::CleanupUnavailable);
            }
            host.show_window_from_tray(hwnd);
            host.update_dashboard_status();
            return None;
        }
        // Split-button actions never cross the elevation boundary.
        if only.is_some_and(|region| !TraySetting::Region(region).enabled(
            desktop.elevated, win::windows_version().ok(),
        )) {
            return None;
        }
        let request = manual_request(&desktop.settings, only);
        let plan = request.plan();
        let confirmation = desktop.settings.is_show_reduct_confirmation;
        let route = manual_route(desktop.elevated, entry, confirmation, &plan);
        if route == ManualRoute::Start {
            host.start_manual_clean(hwnd, only);
            return None;
        }
        let labels = &desktop.labels;
        let elevate = !desktop.elevated;
        let content = (route == ManualRoute::Confirm).then(|| {
            let mut text = g2_plan_preview::format_plan(labels, &plan, win::windows_version().ok());
            if elevate || entry == ManualEntry::RecheckHandoff {
                text.push_str("\n\n");
                text.push_str(if elevate { PreviewText::ElevationPlan } else { PreviewText::ReviewPlan }.get(labels));
            }
            text
        });
        let action = if elevate { PreviewText::Elevate } else { PreviewText::ConfirmCleanup };
        let prompt = ManualPrompt {
            request, title: g2_plan_preview::title(labels), content, action: action.get(labels),
            rtl: uses_rtl(labels), elevate, confirmation,
        };
        desktop.modal_action_open = true;
        if prompt.content.is_some() {
            host.show_window_from_tray(hwnd);
        }
        Some(prompt)
    }).flatten();
    let Some(prompt) = prompt else { return; };
    let previous = g2_win_gui::focused_window();
    // TaskDialog and ShellExecute pump window messages. Never retain a Host
    // borrow over either call. The modal guard also pauses auto decisions.
    if let Some(content) = &prompt.content {
        let _ = g2_win_gui::set_foreground_window(hwnd);
        let confirmed = g2_win_gui::action_dialog::confirm(
            hwnd, DESKTOP_WINDOW_TITLE, prompt.title, content, prompt.action, prompt.elevate, prompt.rtl,
        );
        if confirmed != Ok(true) {
            if let Err(hr) = confirmed { report_dialog_error(hr); }
            finish_modal_action(hwnd, previous);
            return;
        }
    }
    let handoff = with_host(|host| {
        if host.main_hwnd() != Some(hwnd) || host.exiting || host.coordinator.is_busy() { return None; }
        let desktop = host.desktop.as_mut()?;
        if !desktop.cleanup_available || !desktop.modal_action_open
            || manual_request(&desktop.settings, only) != prompt.request
            || desktop.settings.is_show_reduct_confirmation != prompt.confirmation
            || desktop.elevated == prompt.elevate
        {
            return None;
        }
        if !prompt.elevate {
            desktop.modal_action_open = false;
            host.start_manual_clean(hwnd, only);
            return None;
        }
        let intent = cleanup_intent(desktop);
        let portable = desktop.portable;
        desktop.elevation_pending = true;
        host.update_dashboard_status();
        Some((portable, intent))
    }).flatten();
    if let Some((portable, intent)) = handoff {
        let previous_args = portable.then(|| OsString::from("--portable"));
        let outcome = g2_desktop::request_elevated_handoff(hwnd, previous_args, &intent);
        with_host(|host| {
            let Some(desktop) = host.desktop.as_mut() else { return; };
            desktop.elevation_pending = false;
            if host.exiting { return; }
            match outcome {
                Ok(g2_desktop::ElevationOutcome::Started) => host.request_exit(hwnd, "elevated handoff"),
                // Returning to the dashboard is the entire cancellation flow.
                Ok(g2_desktop::ElevationOutcome::Cancelled) => {
                    let text = PreviewText::ElevationCancelled.get(&desktop.labels).to_owned();
                    host.set_cleanup_status(text);
                }
                Err(error) => {
                    let text = PreviewText::ElevationFailed.with_error(&desktop.labels, error);
                    // A request from the tray can fail while the window is
                    // hidden. Surface the existing status area, not a popup.
                    host.show_window_from_tray(hwnd);
                    host.set_cleanup_status(text);
                }
            }
        });
    }
    finish_modal_action(hwnd, previous);
}

fn finish_modal_action(hwnd: Hwnd, previous: Hwnd) {
    let fallback = with_host(|host| {
        host.desktop.as_mut()?.modal_action_open = false;
        if host.exiting || host.main_hwnd() != Some(hwnd) { return None; }
        let _ = host.arm_timer(host.now_ms());
        host.elevate_button.or(host.clean_button)
    }).flatten();
    if let Some(button) = fallback && !g2_win_gui::focus_child(hwnd, previous) {
        g2_win_gui::focus_child(hwnd, button);
    }
}

fn run_result_details(hwnd: Hwnd, control: Lparam) {
    let details = with_host(|host| {
        if host.exiting || host.main_hwnd() != Some(hwnd)
            || !host.dashboard.as_ref()?.is_details_button(control)
        {
            return None;
        }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open { return None; }
        let outcome = desktop.cleanup_status.visible_result(host.coordinator.is_busy())?;
        desktop.modal_action_open = true;
        Some((PreviewText::CleanupResult.get(&desktop.labels), outcome.details.clone()))
    }).flatten();
    if let Some((title, text)) = details {
        let previous = g2_win_gui::focused_window();
        g2_win_gui::show_information(hwnd, title, &text);
        finish_modal_action(hwnd, previous);
    }
}

fn run_task_manager_action(hwnd: Hwnd) {
    let prompt = with_host(|host| {
        if host.exiting || host.main_hwnd() != Some(hwnd) || host.menu_open { return None; }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open { return None; }
        desktop.modal_action_open = true;
        Some((desktop.elevated, desktop.labels.language() == "Русский"))
    }).flatten();
    let Some((elevated, ru)) = prompt else { return; };
    let accepted = !elevated || g2_win_gui::confirm(hwnd, DESKTOP_WINDOW_TITLE,
        if ru { "Открыть Диспетчер задач?" } else { "Open Task Manager?" });
    let active = with_host(|host| !host.exiting && host.main_hwnd() == Some(hwnd)).unwrap_or(false);
    let result = (accepted && active).then(g2_desktop::open_task_manager);
    with_host(|host| {
        if let Some(desktop) = host.desktop.as_mut() {
            desktop.modal_action_open = false;
        }
        if let Some(Err(error)) = result {
            host.show_window_from_tray(hwnd);
            let hint = if ru { "Не удалось открыть Диспетчер задач" } else { "Cannot open Task Manager" };
            host.set_cleanup_status(format!("{hint}: {error}"));
        }
        let _ = host.arm_timer(host.now_ms());
    });
}

fn about_text() -> String {
    format!(
        "{DESKTOP_WINDOW_TITLE}\nMem Reduct Rust contributors\n{}\n\n\
         Original Mem Reduct © 2011–2026 Henry++\n{}",
        env!("CARGO_PKG_REPOSITORY"), env!("CARGO_PKG_LICENSE")
    )
}

fn run_about_command(hwnd: Hwnd) {
    let title = with_host(|host| {
        if host.exiting || host.main_hwnd() != Some(hwnd) {
            return None;
        }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open {
            return None;
        }
        desktop.modal_action_open = true;
        Some(desktop.labels.text(ids::IDS_ABOUT).to_owned())
    }).flatten();
    if let Some(title) = title {
        g2_win_gui::show_information(hwnd, &title, &about_text());
        with_host(|host| {
            if let Some(desktop) = host.desktop.as_mut() {
                desktop.modal_action_open = false;
            }
        });
    }
}

fn run_tray_website(hwnd: Hwnd) {
    let allowed = with_host(|host| {
        if host.exiting || host.main_hwnd() != Some(hwnd) {
            return false;
        }
        let Some(desktop) = host.desktop.as_mut() else { return false; };
        if desktop.modal_action_open {
            return false;
        }
        desktop.modal_action_open = true;
        true
    }).unwrap_or(false);
    if allowed {
        let result = g2_win_gui::open_project_website(hwnd);
        with_host(|host| {
            if let Some(desktop) = host.desktop.as_mut() {
                desktop.modal_action_open = false;
            }
            if let Err(error) = result {
                host.show_window_from_tray(hwnd);
                host.set_cleanup_status(error);
            }
        });
    }
}

fn run_tray_setting(hwnd: Hwnd, edit: TraySetting) {
    let prompt = with_host(|host| {
        if host.exiting || host.main_hwnd() != Some(hwnd) {
            return None;
        }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open || !edit.enabled(desktop.elevated, win::windows_version().ok()) {
            return None;
        }
        if edit.requires_warning(&desktop.settings) {
            desktop.modal_action_open = true;
            Some((desktop.labels.text(ids::IDS_QUESTION_WARNING).to_owned(), desktop.settings.clone()))
        } else {
            host.apply_tray_setting(hwnd, edit);
            None
        }
    }).flatten();
    if let Some((question, reviewed)) = prompt {
        let accepted = g2_win_gui::confirm(hwnd, DESKTOP_WINDOW_TITLE, &question);
        with_host(|host| {
            let Some(desktop) = host.desktop.as_mut() else { return; };
            desktop.modal_action_open = false;
            let unchanged = desktop.settings == reviewed;
            if accepted && unchanged && !host.exiting && host.main_hwnd() == Some(hwnd) {
                host.apply_tray_setting(hwnd, edit);
            }
            if !host.exiting { let _ = host.arm_timer(host.now_ms()); }
        });
    }
}

fn run_settings_tool(hwnd: Hwnd, control: Lparam) {
    let prompt = with_host(|host| {
        if host.exiting || host.settings_window.as_ref().map(Window::hwnd) != Some(hwnd)
            || host.settings_tool_button.map(|b| b.as_raw() as Lparam) != Some(control)
            || !g2_win_gui::is_window_visible(hwnd) { return None; }
        let desktop = host.desktop.as_ref()?;
        if desktop.modal_action_open { return None; }
        let ru = desktop.labels.language() == "Русский";
        match host.active_settings_page {
            1 => {
                let draft = match host.settings_editor.as_ref()?.read(&desktop.settings) {
                    Ok(draft) => draft,
                    Err(error) => { host.set_settings_status(&error); return None; }
                };
                let route = manual_route(desktop.elevated, ManualEntry::Normal,
                    draft.is_show_reduct_confirmation, &manual_request(&draft, None).plan());
                let access = desktop.access(host.coordinator.is_busy(), host.menu_open);
                let content = g2_rules::compare(&desktop.labels, &draft, access, route != ManualRoute::Confirm);
                host.desktop.as_mut()?.modal_action_open = true;
                Some((if ru { "Сравнение команд" } else { "Compare commands" }, content))
            }
            2 => {
                let message = match host.settings_editor.as_ref()?.improve_contrast() {
                    Ok(true) if ru => "Цвета в черновике изменены. Нажмите «Применить», чтобы сохранить.",
                    Ok(true) => "Draft colors adjusted. Select Apply to save them.",
                    Ok(false) if ru => "Для непрозрачных пар коррекция не нужна. Прозрачный фон зависит от панели задач.",
                    Ok(false) => "Opaque pairs need no adjustment. Transparent colors depend on the taskbar.",
                    Err(error) => { host.set_settings_status(&error); return None; }
                };
                host.set_settings_status(message);
                None
            }
            3 => { host.toggle_rule_mode(RuleMode::Observe); None }
            4 => {
                // A draft never grants permission to write a file. Also respect
                // a pending opt-out while the user is still editing the page.
                let (hint, allowed) = desktop.log_health.get().test_control(ru,
                    desktop.settings.diagnostic_logging, host.settings_editor.as_ref()?.diagnostics_checked());
                if allowed {
                    let result = desktop.record_write(g2_diagnostics::append_check(&desktop.profile));
                    let mut text = desktop.log_health.get().label(ru, true).to_owned();
                    if let Err(error) = result { text.push_str(&format!(" ({error})")); }
                    host.set_settings_status(&text);
                } else {
                    host.set_settings_status(hint);
                }
                None
            }
            _ => None,
        }
    }).flatten();
    if let Some((title, content)) = prompt {
        let previous = g2_win_gui::focused_window();
        g2_win_gui::show_information(hwnd, title, &content);
        let fallback = with_host(|host| {
            host.desktop.as_mut()?.modal_action_open = false;
            if host.exiting || host.settings_window.as_ref().map(Window::hwnd) != Some(hwnd) {
                return None;
            }
            let _ = host.arm_timer(host.now_ms());
            host.settings_tab
        }).flatten();
        if let Some(tab) = fallback && !g2_win_gui::focus_child(hwnd, previous) {
            g2_win_gui::focus_child(hwnd, tab);
        }
    }
}

fn approved_settings(
    accepted: bool, reviewed: G2Settings, current: impl FnOnce() -> Result<G2Settings, String>, ru: bool,
) -> Result<Option<G2Settings>, String> {
    if !accepted { return Ok(None); }
    if current()? != reviewed {
        return Err(if ru { "Настройки изменились. Проверьте их и нажмите «Применить» ещё раз." }
            else { "Settings changed. Review them and select Apply again." }.to_owned());
    }
    Ok(Some(reviewed))
}

fn run_apply_command(hwnd: Hwnd, control: Lparam) {
    let prompt = with_host(|host| {
        if host.exiting || host.settings_window.as_ref().map(Window::hwnd) != Some(hwnd)
            || host.settings_apply_button.map(|button| button.as_raw() as Lparam) != Some(control)
            || !g2_win_gui::is_window_visible(hwnd)
        {
            return None;
        }
        let desktop = host.desktop.as_mut()?;
        if desktop.modal_action_open {
            return None;
        }
        let editor = host.settings_editor.as_ref()?;
        let settings = match editor.read(&desktop.settings) {
            Ok(settings) => settings,
            Err(error) => {
                host.set_settings_status(&error);
                return None;
            }
        };
        let enables_freeze_regions = (settings.reduct_mask & !desktop.settings.reduct_mask)
            & mask::FREEZES != 0;
        if enables_freeze_regions || (settings.allow_standby_list_cleanup && !desktop.settings.allow_standby_list_cleanup) {
            desktop.modal_action_open = true;
            Some((desktop.labels.text(ids::IDS_QUESTION_WARNING).to_owned(), settings))
        } else {
            host.apply_settings(settings);
            None
        }
    }).flatten();
    if let Some((question, reviewed)) = prompt {
        let previous = g2_win_gui::focused_window();
        let accepted = g2_win_gui::confirm(hwnd, DESKTOP_WINDOW_TITLE, &question);
        let tab = with_host(|host| {
            let desktop = host.desktop.as_mut()?;
            desktop.modal_action_open = false;
            if host.exiting || host.settings_window.as_ref().map(Window::hwnd) != Some(hwnd)
                || host.settings_apply_button.map(|b| b.as_raw() as Lparam) != Some(control)
                || !g2_win_gui::is_window_visible(hwnd) { return None; }
            // MessageBox runs a nested event loop. Never transfer its approval
            // to a different draft, including a changed hotkey or logging flag.
            let editor = host.settings_editor.as_ref()?;
            let current = || editor.read(&desktop.settings);
            match approved_settings(accepted, reviewed, current, desktop.labels.language() == "Русский") {
                Ok(Some(settings)) => host.apply_settings(settings),
                Ok(None) => {}
                Err(error) => host.set_settings_status(&error),
            }
            let _ = host.arm_timer(host.now_ms());
            host.settings_tab
        }).flatten();
        // MessageBox can return focus to the modeless parent. Changes to
        // settings can also hide the previous child. Never hold the host
        // borrow across SetFocus and its synchronous notifications.
        if let Some(tab) = tab && !g2_win_gui::focus_child(hwnd, previous) {
            g2_win_gui::focus_child(hwnd, tab);
        }
    }
}

/// Compact size used by the visible-window status label (C shows bytes too,
/// but the Rust preview uses readable binary units).
fn window_size(bytes: u64) -> String {
    g2_dashboard::memory_amount(bytes, false)
}

fn desktop_worker_start_failure(labels: &Labels, is_auto: bool, reason: StartFailure) -> String {
    let action = if is_auto { PreviewText::AutoStartFailed } else { PreviewText::ManualStartFailed };
    let action = action.get(labels);
    if labels.language() != "Русский" {
        return format!("{action}: {reason:?}");
    }
    let detail = match reason {
        StartFailure::LockBusy => PreviewText::CleanupLocked,
        StartFailure::NotElevated => PreviewText::NeedsAdministrator,
        StartFailure::ThreadStart => PreviewText::ThreadStartFailed,
        StartFailure::Other => PreviewText::CheckCleanupAccess,
    };
    format!("{action} {}", detail.get(labels))
}

fn desktop_cleanup_result(
    labels: &Labels, report: Option<&CleanReport>, not_started: Option<StartFailure>,
) -> g2_outcome::CleanupOutcome {
    if let Some(report) = report {
        return g2_outcome::cleanup_outcome(labels, report);
    }
    let summary = match not_started {
        Some(StartFailure::LockBusy) => PreviewText::CleanupLocked.get(labels).to_owned(),
        Some(StartFailure::NotElevated) => labels.text(ids::IDS_STATUS_NOPRIVILEGES).to_owned(),
        reason if labels.language() == "Русский" => {
            desktop_worker_start_failure(labels, false, reason.unwrap_or(StartFailure::Other))
        }
        _ => format!("Cleanup could not start. {}", PreviewText::CheckCleanupAccess.get(labels)),
    };
    g2_outcome::CleanupOutcome { warning: true, save_failed: false, details: summary.clone(), summary }
}

fn diagnostic_error(error: &std::io::Error) -> PreviewText {
    if error.kind() == std::io::ErrorKind::FileTooLarge {
        PreviewText::DiagnosticFull
    } else {
        PreviewText::DiagnosticWriteFailed
    }
}

fn result_save_error(
    outcome: &mut g2_outcome::CleanupOutcome, labels: &Labels,
    reason: PreviewText, error: impl std::fmt::Display,
) {
    outcome.save_failed = true;
    outcome.warning = true;
    outcome.details.push_str("\r\n");
    outcome.details.push_str(&reason.with_error(labels, error));
}

/// Builds the nine Region/Value cells of the read-only table: for each group
/// (physical, pagefile, system cache) a percent row, a free row and a total
/// row, in the same order as C. Every cell is filled; unavailable/API-error
/// readings are shown as text, never as zero.
fn window_memory_cells(snapshot: &MemorySnapshot, labels: Option<&Labels>) -> [(String, String); 9] {
    let groups: [(&str, &Reading<MemoryMetrics>); 3] = [
        ("Physical memory", &snapshot.physical),
        ("Pagefile", &snapshot.pagefile),
        ("System cache", &snapshot.system_cache),
    ];
    std::array::from_fn(|index| {
        let (english_label, reading) = groups[index / 3];
        let label = labels.map_or_else(
            || english_label.to_owned(),
            |labels| format!("{} · {}", labels.text(ids::IDS_GROUP_1 + (index / 3) as u16),
                labels.text(ids::IDS_ITEM_1 + (index % 3) as u16)),
        );
        let value = match reading {
            Reading::Available(metrics) => match index % 3 {
                0 => match metrics.usage_percent {
                    Some(percent) => format!("{percent}% used"),
                    None => "n/a".to_owned(),
                },
                1 => format!("{} free", window_size(metrics.available_bytes)),
                _ => format!("{} total", window_size(metrics.total_bytes)),
            },
            Reading::Unavailable => {
                if index % 3 == 0 {
                    "Unavailable".to_owned()
                } else {
                    "n/a".to_owned()
                }
            }
            Reading::ApiError { api, code } => {
                if index % 3 == 0 {
                    format!("{api} error 0x{code:08X}")
                } else {
                    "n/a".to_owned()
                }
            }
        };
        (label, value)
    })
}

/// Returns the cells that must be sent to LVM_SETITEMTEXTW. `None` means the
/// control has no usable mirror yet (first fill or a failed earlier update) and
/// all 18 cells are returned. Otherwise only value changes are returned; the
/// row labels are stable and are not rewritten on a periodic refresh.
fn memory_cell_changes(
    previous: Option<&[(String, String); 9]>,
    current: &[(String, String); 9],
) -> Vec<(usize, usize)> {
    let Some(previous) = previous else {
        return (0..9)
            .flat_map(|row| [(row, 0), (row, 1)])
            .collect::<Vec<_>>();
    };
    let mut changes = Vec::new();
    for row in 0..9 {
        if previous[row].0 != current[row].0 {
            changes.push((row, 0));
        }
        if previous[row].1 != current[row].1 {
            changes.push((row, 1));
        }
    }
    changes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn rect_size(rect: g2_win_gui::Rect) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn control_outer_size(hwnd: Hwnd) -> Option<(i32, i32)> {
    g2_win_gui::get_window_rect(hwnd).ok().map(rect_size)
}

fn fit_window_to_work_area(rect: g2_win_gui::Rect, work: g2_win_gui::Rect) -> g2_win_gui::Rect {
    let (width, height) = rect_size(rect);
    let (work_width, work_height) = rect_size(work);
    let width = width.clamp(0, work_width);
    let height = height.clamp(0, work_height);
    let left = rect.left.clamp(work.left, work.right - width);
    let top = rect.top.clamp(work.top, work.bottom - height);
    g2_win_gui::Rect { left, top, right: left + width, bottom: top + height }
}

fn place_desktop_window(
    hwnd: Hwnd, relative_to: Hwnd, use_owner_bounds: bool, (width, height): (i32, i32),
) -> Result<(), win::Win32Error> {
    let dpi = g2_win_gui::get_dpi_for_window(relative_to);
    let work = g2_win_gui::monitor_work_area(relative_to)?;
    let bounds = if use_owner_bounds && !g2_win_gui::is_minimized(relative_to) {
        g2_win_gui::get_window_rect(relative_to).unwrap_or(work)
    } else {
        work
    };
    let width = g2_win_gui::scale_for_dpi(width, dpi);
    let height = g2_win_gui::scale_for_dpi(height, dpi);
    let (bounds_width, bounds_height) = rect_size(bounds);
    let left = bounds.left + (bounds_width - width) / 2;
    let top = bounds.top + (bounds_height - height) / 2;
    let rect = fit_window_to_work_area(g2_win_gui::Rect { left, top, right: left + width, bottom: top + height }, work);
    let (width, height) = rect_size(rect);
    g2_win_gui::move_window(hwnd, rect.left, rect.top, width, height)
}

/// Client-area layout for the preview shell at a given per-monitor DPI.
fn main_layout(width: i32, height: i32, dpi: u32) -> (LayoutRect, LayoutRect) {
    let margin = g2_win_gui::scale_for_dpi(16, dpi);
    let gap = g2_win_gui::scale_for_dpi(8, dpi);
    let label_h = g2_win_gui::scale_for_dpi(24, dpi);
    let inner_w = (width - 2 * margin).max(0);
    let list_h = (height - 2 * margin - label_h - gap).max(0);
    let list = LayoutRect {
        x: margin,
        y: margin,
        w: inner_w,
        h: list_h,
    };
    let label = LayoutRect {
        x: margin,
        y: margin + list_h + gap,
        w: inner_w,
        h: label_h,
    };
    (list, label)
}

/// Client-area layout for the five-tab settings scaffold at a given DPI.
/// Returns (tab control, active page, Close button).
fn settings_layout(width: i32, height: i32, dpi: u32) -> (LayoutRect, LayoutRect, LayoutRect) {
    let margin = g2_win_gui::scale_for_dpi(12, dpi);
    let gap = g2_win_gui::scale_for_dpi(8, dpi);
    let button_h = g2_win_gui::scale_for_dpi(28, dpi);
    let button_w = g2_win_gui::scale_for_dpi(96, dpi);
    let tab = LayoutRect {
        x: margin,
        y: margin,
        w: (width - 2 * margin).max(0),
        h: (height - 2 * margin - button_h - gap).max(0),
    };
    let page_pad_x = g2_win_gui::scale_for_dpi(12, dpi);
    let page_top = g2_win_gui::scale_for_dpi(40, dpi);
    let page_bottom = g2_win_gui::scale_for_dpi(12, dpi);
    let page = LayoutRect {
        x: tab.x + page_pad_x,
        y: tab.y + page_top,
        w: (tab.w - 2 * page_pad_x).max(0),
        h: (tab.h - page_top - page_bottom).max(0),
    };
    let button = LayoutRect {
        x: width - margin - button_w,
        y: height - margin - button_h,
        w: button_w,
        h: button_h,
    };
    (tab, page, button)
}

impl Host {
    fn new(origin: Instant, mode: HostMode<'_>, log: Logger) -> Result<Self, String> {
        let desktop_defaults = SmokeOptions {
            duration_ms: 0,
            log: None,
            auto: false,
            profile: None,
            write_profile: false,
        };
        let (options, desktop) = match mode {
            HostMode::Smoke(options) => (options, None),
            HostMode::Desktop(desktop) => (&desktop_defaults, Some(desktop)),
        };
        let desktop_preview = desktop.is_some();
        let class_name = if desktop_preview { DESKTOP_WINDOW_CLASS } else { WINDOW_CLASS_NAME };
        let window_title = if desktop_preview { DESKTOP_WINDOW_TITLE } else { WINDOW_TITLE };
        let instance =
            g2_win_gui::module_handle().map_err(|error| format!("GetModuleHandleW: {error}"))?;
        match g2_win_gui::init_common_controls() {
            Ok(()) => log.line("window: comctl32 v6 initialized (ListView + Tab classes)"),
            Err(error) => log.line(&format!(
                "window: InitCommonControlsEx failed: {error}; the memory table may be unavailable"
            )),
        }
        let class_params = WindowClassParams {
            icon: if desktop_preview { g2_win_gui::application_icon(instance) } else { None },
            background: g2_win_gui::system_window_brush(),
            ..WindowClassParams::default()
        };
        let class = WindowClass::register(
            instance,
            class_name,
            window_proc,
            class_params,
        )
        .map_err(|error| format!("RegisterClassExW({class_name}): {error}"))?;
        let smoke_window = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_WINDOW")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_tray_show = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_TRAY_SHOW")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_close_to_tray = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_CLOSE_TO_TRAY")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_listview = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_LISTVIEW")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_settings = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_SETTINGS")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_layout = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_LAYOUT")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let smoke_exiting_close = !desktop_preview && matches!(
            std::env::var("MEMREDUCT_RS_SMOKE_EXITING_CLOSE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        let wants_main_window =
            desktop_preview
                || smoke_window
                || smoke_tray_show
                || smoke_close_to_tray
                || smoke_listview
                || smoke_settings
                || smoke_layout
                || smoke_exiting_close;
        let window = if wants_main_window {
            g2_win_gui::create_main_window(&class, window_title)
        } else {
            g2_win_gui::create_hidden_window(&class, window_title)
        }
            .map_err(|error| format!("CreateWindowExW: {error}"))?;
        let hwnd = window.hwnd();
        let atom = class.atom();
        let now_ms = runtime_ms(origin.elapsed().as_millis() as u64);
        let mut list_view = None;
        let mut commit_label = None;
        let mut clean_button = None;
        let mut settings_button = None;
        let mut elevate_button = None;
        let mut dashboard = None;
        if let Some(desktop) = desktop.as_ref() {
            place_desktop_window(hwnd, hwnd, false, g2_dashboard::DEFAULT_SIZE)
                .map_err(|error| format!("Cannot place the main window: {error}"))?;
            dashboard = Some(g2_dashboard::Dashboard::new(hwnd, desktop.elevated)
                .map_err(|error| format!("Cannot create the memory dashboard: {error}"))?);
            let button = |id, text| {
                g2_win_gui::create_button(hwnd, id, text, 0, 0, 0, 0)
                    .map_err(|error| format!("CreateWindowExW(button {id}): {error}"))
            };
            settings_button = Some(button(TrayCommand::Settings.id(), desktop.labels.text(ids::IDS_SETTINGS))?);
            if desktop.elevated {
                clean_button = Some(g2_win_gui::create_split_button(
                    hwnd, TrayCommand::Clean.id(), desktop.labels.text(ids::IDS_CLEAN),
                ).map_err(|error| format!("Cannot create the cleanup button: {error}"))?);
            } else {
                elevate_button = Some(button(ELEVATE_CLEAN_COMMAND, desktop.labels.text(ids::IDS_CLEAN))?);
            }
            let _ = g2_win_gui::set_topmost(hwnd, desktop.settings.always_on_top);
        } else if wants_main_window {
            match g2_win_gui::create_listview(hwnd, 16, 16, 680, 300) {
                Ok(view) => {
                    let mut initialized = g2_win_gui::init_listview_columns(view);
                    if initialized.is_ok() {
                        for row in 0..9 {
                            if let Err(error) = g2_win_gui::insert_listview_row(view, row) {
                                initialized = Err(error);
                                break;
                            }
                        }
                    }
                    match initialized {
                        Ok(()) => {
                            let count = g2_win_gui::listview_item_count(view).unwrap_or(-1);
                            log.line(&format!(
                                "listview created: rows=9 cols=2 items={count}"
                            ));
                            list_view = Some(view);
                        }
                        Err(error) => log.line(&format!(
                            "window: memory ListView initialization failed: {error}; showing empty shell"
                        )),
                    }
                }
                Err(error) => log.line(&format!(
                    "window: memory ListView creation failed: {error}; showing empty shell"
                )),
            }
            match g2_win_gui::create_static_text(
                hwnd,
                "Read-only smoke test (no real cleanup). Commit charge: waiting for the first heavy memory snapshot...",
                16,
                326,
                680,
                24,
            ) {
                Ok(label) => {
                    commit_label = Some(label);
                    log.line("window: preview shell and STATIC status label created");
                }
                Err(error) => log.line(&format!(
                    "window: commit STATIC label creation failed: {error}; showing empty shell"
                )),
            }
            if smoke_window
                || smoke_listview
                || smoke_settings
                || smoke_layout
                || smoke_exiting_close
            {
                g2_win_gui::show_window_no_activate(&window);
                log.line(&format!(
                    "window: preview shell shown (visible={}); top-level window with read-only ListView",
                    g2_win_gui::is_window_visible(hwnd)
                ));
            } else {
                log.line("window: main window created hidden for the tray ShowWindow smoke");
            }
            if smoke_tray_show {
                match window.post_message(WM_COMMAND, TrayCommand::ShowWindow.id() as usize, 0) {
                    Ok(()) => log.line(
                        "window: posted WM_COMMAND 164 (TrayCommand::ShowWindow) to the UI queue",
                    ),
                    Err(error) => log.line(&format!(
                        "window: PostMessageW(WM_COMMAND ShowWindow) failed: {error}"
                    )),
                }
            }
            if smoke_close_to_tray {
                match window.post_message(WM_CLOSE, 0, 0) {
                    Ok(()) => log.line(
                        "window: posted WM_CLOSE for the close-to-tray smoke; tray/timer must continue",
                    ),
                    Err(error) => {
                        log.line(&format!("window: PostMessageW(WM_CLOSE) failed: {error}"))
                    }
                }
            }
            if smoke_settings {
                for attempt in 1..=2 {
                    match window.post_message(WM_COMMAND, TrayCommand::Settings.id() as usize, 0) {
                        Ok(()) => log.line(&format!(
                            "settings smoke: queued WM_COMMAND id=152 (Settings, attempt={attempt})"
                        )),
                        Err(error) => log.line(&format!(
                            "settings smoke: PostMessageW(WM_COMMAND 152, attempt={attempt}) failed: {error}"
                        )),
                    }
                }
                match window.post_message(WM_APP_SMOKE_SETTINGS, 0, 0) {
                    Ok(()) => log.line("settings smoke: queued internal WM_APP verification"),
                    Err(error) => log.line(&format!(
                        "settings smoke: PostMessageW(WM_APP_SMOKE_SETTINGS) failed: {error}"
                    )),
                }
            }
            if smoke_layout {
                match window.post_message(WM_APP_SMOKE_LAYOUT, 0, 0) {
                    Ok(()) => log.line(
                        "layout smoke: queued internal WM_APP resize + WM_DPICHANGED(144) check",
                    ),
                    Err(error) => log.line(&format!(
                        "layout smoke: PostMessageW(WM_APP_SMOKE_LAYOUT) failed: {error}"
                    )),
                }
            }
            if smoke_exiting_close {
                match window.post_message(WM_APP_SMOKE_EXITING_CLOSE, 0, 0) {
                    Ok(()) => log.line(
                        "exiting close smoke: queued internal WM_APP probe (exiting=true, then WM_CLOSE)",
                    ),
                    Err(error) => log.line(&format!(
                        "exiting close smoke: PostMessageW(WM_APP_SMOKE_EXITING_CLOSE) failed: {error}"
                    )),
                }
            }
        } else {
            log.line("window: hidden top-level window (no visible shell; set MEMREDUCT_RS_SMOKE_WINDOW=1 for the preview shell)");
        }

        let taskbar_message = match g2_win_gui::register_window_message("TaskbarCreated") {
            Ok(message) => message,
            Err(error) => {
                log.line(&format!(
                    "startup: RegisterWindowMessageW(TaskbarCreated) failed: {error}; \
                     explorer restarts will not be tracked"
                ));
                0
            }
        };

        if desktop.as_ref().is_some_and(|desktop| desktop.elevated) && taskbar_message != 0
            && let Err(error) = g2_desktop::allow_elevated_messages(hwnd, taskbar_message)
        {
            log.line(&format!("Window message filter: {error}"));
        }
        let labels = desktop.as_ref().map_or_else(
            || load_tooltip_labels(&log),
            |desktop| tooltip_labels(&desktop.labels),
        );
        let dpi = match g2_win_gui::get_dpi_for_window(hwnd) {
            0 => 96,
            dpi => dpi,
        };
        let g2_settings = desktop.as_ref().map_or_else(
            || load_smoke_profile(options.profile.as_deref(), &log),
            |desktop| desktop.settings.clone(),
        );
        let icon_settings = icon_settings_for_profile(g2_desktop::taskbar_dpi(), &g2_settings);
        log.line(&format!(
            "settings: icon applied: dpi={dpi}; TrayLevelWarning={} -> warning_threshold={}; \
             TrayLevelDanger={} -> danger_threshold={}",
            g2_settings.tray_level_warning,
            icon_settings.warning_threshold,
            g2_settings.tray_level_danger,
            icon_settings.danger_threshold
        ));
        log.line(&format!(
            "settings: tray actions parsed but NOT dispatched in G2.0: TrayActionDc={:?} TrayActionMc={:?}; \
             other fields parsed/logged but NOT applied in G2.0: language={:?} always_on_top={} \
             is_start_minimized={} is_show_reduct_confirmation={} is_notifications_sound={} \
             balloon_clean_results={} log_clean_results={} check_updates_period={}",
            g2_settings.tray_action_dc,
            g2_settings.tray_action_mc,
            g2_settings.language,
            g2_settings.always_on_top,
            g2_settings.is_start_minimized,
            g2_settings.is_show_reduct_confirmation,
            g2_settings.is_notifications_sound,
            g2_settings.balloon_clean_results,
            g2_settings.log_clean_results,
            g2_settings.check_updates_period
        ));
        let tray = TrayPresenter::new(icon_settings, labels);
        let sink = RealTraySink::new(hwnd, log.clone());

        let auto_smoke = options.auto;
        let simulated_elevation = auto_smoke;
        let fake_delay_ms = if auto_smoke {
            FAKE_AUTO_WORKER_DELAY_MS
        } else {
            FAKE_WORKER_DELAY_MS
        };
        #[cfg(feature = "bench")]
        let fake_delay_ms = if desktop_preview {
            fake_delay_ms
        } else {
            std::env::var("MEMREDUCT_RS_BENCH_FAKE_WORKER_MS").ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|&value| (1..=30_000).contains(&value))
                .unwrap_or(fake_delay_ms)
        };
        // Manual smoke never takes its coordinator policy from a profile. For
        // --smoke-auto a supplied profile is authoritative (even if unreadable
        // -> defaults -> disabled triggers -> Idle); no profile keeps the
        // threshold=0 simulation.
        let profile_policy = if auto_smoke && options.profile.is_some() {
            Some(auto_policy_for_smoke(true, Some(&g2_settings)))
        } else {
            None
        };
        let auto_policy = if let Some(desktop) = desktop.as_ref() {
            desktop_policy(desktop)
        } else { auto_policy_for_smoke(
            auto_smoke,
            if options.profile.is_some() {
                Some(&g2_settings)
            } else {
                None
            },
        ) };
        let policy_source = if !auto_smoke {
            "manual_deterministic"
        } else if options.profile.is_some() {
            "profile"
        } else {
            "smoke_auto_default"
        };
        log.line(&format!(
            "policy: source={policy_source} ({}); threshold_enabled={} threshold_percent={} \
             interval_enabled={} interval_ms={} min_pause_ms={} max_backoff_ms={} max_snapshot_age_ms={}",
            if !auto_smoke {
                "--smoke keeps AutoPolicy::default(); profile Autoreduct* fields are ignored"
            } else if options.profile.is_some() {
                "--smoke-auto uses g2_config::auto_policy(&G2Settings) from --smoke-profile"
            } else {
                "--smoke-auto without a profile uses smoke_auto_policy() = from_config(true, 0, false, 30)"
            },
            auto_policy.threshold_enabled,
            auto_policy.threshold_percent,
            auto_policy.interval_enabled,
            auto_policy.interval_ms,
            auto_policy.min_pause_ms,
            auto_policy.max_backoff_ms,
            auto_policy.max_snapshot_age_ms
        ));
        if auto_smoke && !(auto_policy.threshold_enabled || auto_policy.interval_enabled) {
            log.line(
                "auto: WARNING: auto triggers are DISABLED in the effective policy \
                 (threshold_enabled=false, interval_enabled=false): --smoke-auto will evaluate to Idle, \
                 auto_starts=0 and auto_ok=false with exit 1 are the EXPECTED outcome for this profile; \
                 this is not a startup failure",
            );
        }
        let (statistic_seed, auto_history) = if let Some(desktop) = desktop.as_ref() {
            // A failed read blocks only automatic jobs when settings are valid.
            // The coordinator interlock below survives toggling a session mode.
            desktop.startup_history.unwrap_or_default()
        } else if let Some(path) = options.profile.as_deref() {
            (read_statistic_seed(path, &log), None)
        } else {
            log.line("statistic: no --smoke-profile supplied; statistic read skipped; seed=None; coordinator=Coordinator::new");
            (None, None)
        };
        if options.write_profile {
            log.line(&format!(
                "statistic: write opt-in ENABLED (--smoke-write-profile): target={:?}; ONLY an \
                 accepted full-success FakeBackend report writes StatisticLastReduct via g2_store; \
                 partial/failed/skipped, Busy/not-started and stale results never write",
                options.profile.as_deref().map(|path| path.display().to_string())
            ));
        } else {
            log.line(
                "statistic: write opt-in disabled (--smoke-write-profile not supplied): the \
                 explicit profile is read-only; no statistics writes",
            );
        }
        // Read mono/wall for the same instant for the seed conversion. After
        // startup only the monotonic clock is used by the scheduler.
        let coordinator_now_ms = runtime_ms(origin.elapsed().as_millis() as u64);
        let coordinator_wall_ms = unix_now_millis();
        let coordinator_wall_secs = coordinator_wall_ms / 1000;
        let auto_policy = desktop.as_ref().map_or(auto_policy, |desktop| desktop_policy(desktop));
        let mut coordinator = if desktop_preview {
            Coordinator::with_persisted_history(
                AutoPolicy { interval_ms: MAX_INTERVAL_MINUTES * 60_000, ..auto_policy },
                coordinator_now_ms,
                coordinator_wall_ms,
                statistic_seed,
                auto_history,
            )
        } else if options.profile.is_some() {
            Coordinator::with_last_success_from_unix_secs(
                auto_policy,
                coordinator_now_ms,
                coordinator_wall_secs,
                statistic_seed,
            )
        } else {
            Coordinator::new(auto_policy)
        };
        coordinator.set_policy(auto_policy);
        if let Some(desktop) = desktop.as_ref() {
            coordinator.suspend_auto(desktop.access(false, false).suspends_auto());
        }
        if options.profile.is_some() {
            log.line(&format!(
                "statistic: coordinator seeded via with_last_success_from_unix_secs: \
                 saved_seed={statistic_seed:?} now_mono_ms={coordinator_now_ms} \
                 now_wall_secs={coordinator_wall_secs} last_success_ms={:?}",
                coordinator.scheduler().last_success_ms()
            ));
        } else {
            log.line(&format!(
                "statistic: coordinator=Coordinator::new; last_success_ms={:?}",
                coordinator.scheduler().last_success_ms()
            ));
        }
        // generation 1 is the one hidden window of this slice
        coordinator.advance_generation();

        let timer_mode = if desktop.as_ref().is_some_and(|desktop| !desktop.start_minimized)
            || g2_win_gui::is_window_visible(hwnd)
        {
            TimerMode::WindowVisible
        } else {
            tray_timer_mode(auto_smoke || auto_enabled(auto_policy))
        };
        let mut timer = AdaptiveTimer::new(timer_mode, now_ms);
        timer.on_start(); // first WM_TIMER delivers Refresh(Start) with a heavy snapshot

        let smoke = (!desktop_preview).then(|| SmokeState {
            deadline_ms: now_ms.saturating_add(options.duration_ms),
            hard_deadline_ms: now_ms
                .saturating_add(options.duration_ms)
                .saturating_add(EXIT_GRACE_MS),
            clean_post_ok: false,
            pending_periodic: match std::env::var("MEMREDUCT_RS_SMOKE_EXPECT_PERIODIC").as_deref() {
                Ok("window-heavy") => Some((TimerMode::WindowVisible, 2, SnapshotKind::Heavy)),
                Ok("tray-light") => Some((TimerMode::TrayAutoOff, 1, SnapshotKind::Light)),
                _ => None,
            },
        });

        log.line(&format!(
                "window: top-level created hwnd=0x{:X} class_atom=0x{atom:04X} taskbar_message=0x{taskbar_message:04X} dpi={dpi}",
            hwnd.as_raw() as usize
        ));
        if auto_smoke {
            let policy = coordinator.scheduler().policy();
            log.line(&format!(
                "startup: SMOKE-AUTO SIMULATION: elevated gate = true (simulated only; no token/UAC \
                 check); policy_source={policy_source}; threshold_enabled={} threshold_percent={} \
                 interval_enabled={} min_pause_ms={} max_backoff_ms={} max_snapshot_age_ms={}",
                policy.threshold_enabled,
                policy.threshold_percent,
                policy.interval_enabled,
                policy.min_pause_ms,
                policy.max_backoff_ms,
                policy.max_snapshot_age_ms
            ));
        }
        if !desktop_preview {
            log.line(&format!(
                "startup: timer={timer_mode:?} (Win32 timer id {TIMER_SCHED}, base {} ms, heavy \
                 every {} ticks); auto={auto_smoke}; coordinator generation=1; FakeBackend worker delay={fake_delay_ms} ms",
                timer_mode.base_period_ms(), timer_mode.heavy_every_ticks(),
            ));
            log.line(
                "startup: real cleanup/UAC/settings/hotkeys are disabled in G2.0; statistics: see \
                 the explicit statistic: scope lines",
            );
        }

        #[cfg(feature = "bench")]
        let bench_ready_event = std::env::var("MEMREDUCT_RS_BENCH_READY_EVENT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        #[cfg(feature = "bench")]
        let bench_selflog = std::env::var("MEMREDUCT_RS_BENCH_SELFLOG")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let mut host = Self {
            desktop,
            window: Some(window),
            dashboard,
            _class: Some(class),
            sink,
            tray,
            coordinator,
            timer,
            origin,
            log,
            taskbar_message,
            worker: None,
            list_view,
            settings_window: None,
            settings_tab: None,
            settings_pages: [None; 5],
            settings_close_button: None,
            settings_apply_button: None,
            settings_tool_button: None,
            settings_autostart_button: None,
            settings_autostart_hint: None,
            settings_status: None,
            settings_editor: None,
            active_settings_page: 0,
            main_dpi: dpi,
            settings_dpi: dpi,
            main_font: None,
            settings_font: None,
            commit_label,
            clean_button,
            settings_button,
            elevate_button,
            last_commit_text: None,
            last_rows: None,
            smoke_listview,
            smoke_settings,
            settings_smoke_mask: 0,
            smoke,
            fake_delay_ms,
            auto_smoke,
            simulated_elevation,
            profile_policy,
            smoke_lock: SmokeLockMode::None,
            drop_job_done: false,
            lock_busy_jobs: 0,
            statistics_write_requested: options.write_profile,
            statistics_write_path: if options.write_profile {
                options.profile.clone()
            } else {
                None
            },
            stats_writes: 0,
            stats_write_changes: 0,
            stats_write_failures: 0,
            snapshots: 0,
            light_cycles: 0,
            heavy_cycles: 0,
            snapshots_with_physical: 0,
            jobs_started: 0,
            jobs_accepted: 0,
            jobs_stale: 0,
            clean_reports: 0,
            clean_successes: 0,
            auto_evaluations: 0,
            auto_starts: 0,
            auto_accepts: 0,
            auto_successes: 0,
            auto_deferred: 0,
            auto_throttled: 0,
            auto_idle: 0,
            auto_start_failures: 0,
            auto_reevals: 0,
            auto_reeval_throttled: 0,
            auto_reeval_started: 0,
            auto_reeval_wait_ms: 0,
            menu_open: false,
            exiting: false,
            timer_killed: false,
            tray_stopped: false,
            quit_posted: false,
            exit_deadline_ms: None,
            timer_arm_failures: 0,
            auto_timer_deadline: None,
            last_snapshot: None,
            last_sample: None,
            pagefile_buffer: win::PagefileBuffer::new(),
            #[cfg(feature = "bench")]
            bench_ready_event,
            #[cfg(feature = "bench")]
            bench_selflog,
            #[cfg(feature = "bench")]
            bench_ready_signaled: false,
        };
        if host.dashboard.is_some() || host.list_view.is_some() || host.commit_label.is_some() {
            host.rebuild_ui_font(false);
            host.layout_for_window(hwnd, "initial");
        }
        Ok(host)
    }

    fn now_ms(&self) -> u64 {
        runtime_ms(self.origin.elapsed().as_millis() as u64)
    }

    fn main_hwnd(&self) -> Option<Hwnd> {
        self.window.as_ref().map(Window::hwnd)
    }

    fn worker_kind(&self) -> WorkerKind {
        if let Some(desktop) = self.desktop.as_ref() {
            WorkerKind::Windows {
                configured_mask: desktop.settings.reduct_mask,
                allow_standby: desktop.settings.allow_standby_list_cleanup,
            }
        } else {
            WorkerKind::Smoke {
                delay: self.fake_delay_ms, lock: self.smoke_lock, drop_job_done: self.drop_job_done,
            }
        }
    }

    fn auto_active(&self) -> bool {
        if self.desktop.is_some() {
            !self.coordinator.auto_suspended() && auto_enabled(self.coordinator.scheduler().policy())
        } else {
            self.auto_smoke && self.simulated_elevation
        }
    }

    fn show_rule_status(&mut self) {
        let now = self.now_ms();
        let (Some(dashboard), Some(desktop)) = (self.dashboard.as_mut(), self.desktop.as_ref()) else { return; };
        let access = desktop.access(self.coordinator.is_busy(), self.menu_open);
        let (mut state, mut detail) = g2_rules::describe(&desktop.settings, self.coordinator.scheduler(),
            self.last_sample.as_ref(), now, access, desktop.labels.language() == "Русский");
        if desktop.rule_mode == RuleMode::Observe && access.history_problem.is_none()
            && g2_rules::has_automatic_actions(&desktop.settings)
        {
            g2_rules::observation_notes(&desktop.settings, desktop.low_sample, now,
                desktop.labels.language() == "Русский", &mut state, &mut detail);
        }
        dashboard.show_rules(&state, &detail);
    }

    fn toggle_rule_mode(&mut self, desired: RuleMode) {
        let Some(desktop) = self.desktop.as_mut() else { return; };
        if desktop.modal_action_open || self.exiting || self.menu_open { return; }
        // Observation cannot inadvertently clear a separately selected pause.
        if desktop.rule_mode != RuleMode::Normal && desktop.rule_mode != desired { return; }
        let mode = if desktop.rule_mode == desired { RuleMode::Normal } else { desired };
        desktop.rule_mode = mode;
        desktop.low_sample = None;
        desktop.low_notification = (mode == RuleMode::Observe).then(win::LowMemoryNotification::new);
        self.coordinator.suspend_auto(desktop.access(false, false).suspends_auto());
        self.auto_timer_deadline = None;
        // No synthetic success or catch-up run. A subsequent timer uses a new sample.
        self.refresh_timer_mode();
        self.show_rule_status();
        self.refresh_settings_tool();
        let _ = self.arm_timer(self.now_ms());
    }

    fn show_operation_progress(&mut self) {
        if self.exiting || self.timer.mode() != TimerMode::WindowVisible { return; }
        let (Some(worker), Some(active)) = (self.worker.as_ref(), self.coordinator.active()) else { return; };
        if worker.id != active.id || worker.generation != active.generation
            || active.generation != self.coordinator.generation() { return; }
        // Copy the tiny snapshot and release the lock before any Win32 calls.
        let progress = worker.progress.as_ref().and_then(|p| p.try_lock().ok().and_then(|slot| *slot));
        if let (Some(step), Some(desktop)) = (progress, self.desktop.as_ref()) {
            let caption = step.caption(&desktop.labels, self.now_ms());
            if let Some(dashboard) = self.dashboard.as_mut() {
                dashboard.show_status(&caption, None);
            }
        }
    }

    fn set_cleanup_status(&mut self, text: String) {
        if let Some(desktop) = self.desktop.as_mut() {
            desktop.cleanup_status.set_message(text, desktop.cleanup_available);
            self.update_dashboard_status();
        }
    }

    fn update_dashboard_status(&mut self) {
        self.show_rule_status();
        let (Some(dashboard), Some(desktop)) = (self.dashboard.as_mut(), self.desktop.as_ref()) else {
            return;
        };
        let busy = self.coordinator.is_busy();
        let status = desktop.cleanup_status.text(
            &desktop.labels, busy, desktop.elevated, desktop.hotkey_startup_error.as_deref(),
        );
        let details = desktop.cleanup_status.visible_result(busy)
            .map(|outcome| outcome.details_label(&desktop.labels));
        let layout_changed = dashboard.show_status(status, details);
        if let Some(clean) = self.clean_button.or(self.elevate_button) {
            let text = if desktop.elevation_pending { PreviewText::RequestingElevation.get(&desktop.labels) }
                else if busy { PreviewText::Cleaning.get(&desktop.labels) }
                else { desktop.labels.text(ids::IDS_CLEAN) };
            let _ = g2_win_gui::set_window_text(clean, text);
            g2_win_gui::enable_control(clean, desktop.cleanup_available && !busy && !desktop.elevation_pending);
        }
        if layout_changed { self.layout_main("result details"); }
    }

    fn initialize_desktop(&mut self) {
        let Some(desktop) = self.desktop.as_ref() else { return; };
        let desired = desktop.settings.hotkey_clean_enable.then_some(desktop.settings.hotkey_clean_value);
        match self.reserve_hotkey(desired) {
            Ok(hotkey) => {
                if let Some(desktop) = self.desktop.as_mut() {
                    desktop.hotkey = hotkey;
                }
            }
            Err(error) => {
                if let Some(desktop) = self.desktop.as_mut() {
                    desktop.hotkey_startup_error = Some(error);
                }
            }
        }
        self.refresh_desktop_appearance();
        // Host::new laid out the controls before the window adopted WS_EX_LAYOUTRTL.
        if self.desktop.as_ref().is_some_and(|desktop| uses_rtl(&desktop.labels)) {
            self.layout_main("initial RTL");
        }
        self.update_window_status();
        self.update_dashboard_status();
        if let (Some(window), Some(desktop)) = (self.window.as_ref(), self.desktop.as_ref()) {
            if !desktop.start_minimized {
                g2_win_gui::show_window_no_activate(window);
            }
        }
    }

    fn refresh_desktop_appearance(&mut self) {
        let Some(desktop) = self.desktop.as_mut() else { return; };
        desktop.dark = g2_desktop::windows_prefers_dark_apps();
        let high_contrast = g2_win_gui::high_contrast_enabled();
        let dark = desktop.dark && !high_contrast;
        let rtl = uses_rtl(&desktop.labels);
        let mut icon = icon_settings_for_profile(g2_desktop::taskbar_dpi(), &desktop.settings);
        icon.dark = dark;
        if self.tray.set_settings(icon) {
            self.timer.on_taskbar_created();
            let _ = self.arm_timer(self.now_ms());
        }
        for hwnd in [self.main_hwnd(), self.settings_window.as_ref().map(Window::hwnd)]
            .into_iter().flatten()
        {
            // The settings editor hosts conventional light Win32 controls.
            g2_win_gui::set_dark_caption(hwnd, dark && self.main_hwnd() == Some(hwnd));
            g2_win_gui::set_rtl_layout(hwnd, rtl);
        }
        for hwnd in [self.clean_button, self.settings_button, self.elevate_button, self.settings_tab,
            self.settings_status, self.settings_apply_button, self.settings_close_button,
            self.settings_tool_button, self.settings_autostart_button, self.settings_autostart_hint].into_iter().flatten()
        {
            g2_win_gui::set_rtl_layout(hwnd, rtl);
        }
        if let Some(editor) = self.settings_editor.as_ref() {
            editor.set_rtl(rtl);
        }
        if let Some(dashboard) = self.dashboard.as_mut() {
            dashboard.set_rtl(rtl);
            dashboard.set_palette(g2_dashboard::Palette::system(dark, high_contrast));
        }
    }

    fn reserve_hotkey(&self, desired: Option<u16>) -> Result<Option<(i32, u16)>, String> {
        let Some(value) = desired else { return Ok(None); };
        let old = self.desktop.as_ref().and_then(|desktop| desktop.hotkey);
        if old.is_some_and(|(_, registered)| registered == value) {
            return Ok(old);
        }
        let (modifiers, key) = decode_hotkey(value).ok_or("Invalid cleanup hotkey.")?;
        let window = self.window.as_ref().ok_or("The Mem Reduct window is unavailable.")?;
        let id = if old.is_some_and(|(id, _)| id == CLEAN_HOTKEY_IDS[0]) {
            CLEAN_HOTKEY_IDS[1]
        } else {
            CLEAN_HOTKEY_IDS[0]
        };
        window.register_hot_key(id, modifiers, key)
            .map_err(|error| format!("Cannot register cleanup hotkey: {error}"))?;
        Ok(Some((id, value)))
    }

    fn unregister_hotkey(&self, hotkey: Option<(i32, u16)>) -> Result<(), String> {
        if let (Some((id, _)), Some(window)) = (hotkey, self.window.as_ref()) {
            window.unregister_hot_key(id)
                .map_err(|error| format!("Cannot unregister cleanup hotkey: {error}"))?;
        }
        Ok(())
    }

    fn refresh_timer_mode(&mut self) {
        let Some(hwnd) = self.main_hwnd() else { return; };
        if self.exiting {
            return;
        }
        let mode = if g2_win_gui::is_window_visible(hwnd) && !g2_win_gui::is_minimized(hwnd) {
            TimerMode::WindowVisible
        } else {
            tray_timer_mode(self.auto_active())
        };
        let now = self.now_ms();
        if self.timer.set_mode(mode, now) {
            if mode == TimerMode::WindowVisible {
                self.timer.on_window_shown();
            }
            let _ = self.arm_timer(now);
        }
    }

    fn post_command(&self, command: TrayCommand) -> Result<(), String> {
        let Some(window) = &self.window else {
            return Err("window is gone".to_owned());
        };
        window
            .post_message(WM_COMMAND, command.id() as usize, 0)
            .map_err(|error| format!("PostMessageW(WM_COMMAND {}): {error}", command.id()))
    }

    fn on_command(&mut self, hwnd: Hwnd, wparam: Wparam, lparam: Lparam) {
        let command_id = (wparam & 0xFFFF) as u32;
        if self.settings_window.as_ref().map(Window::hwnd) == Some(hwnd) {
            let control = Hwnd::from_raw(lparam as _);
            match command_id {
                SETTINGS_CLOSE_COMMAND if Some(control) == self.settings_close_button => {
                    self.hide_settings_window("WM_COMMAND: settings Close");
                }
                2 => self.hide_settings_window("keyboard Cancel"),
                SETTINGS_AUTOSTART_COMMAND if self.active_settings_page == 0 && wparam >> 16 == 0
                    && !self.exiting && !self.menu_open && self.desktop.as_ref().is_some_and(|d| !d.modal_action_open)
                    && Some(control) == self.settings_autostart_button
                    && g2_win_gui::is_window_visible(control) => {
                    self.toggle_autostart();
                }
                _ => {}
            }
            return;
        }
        if self.main_hwnd() != Some(hwnd) {
            return;
        }
        if command_id == TRAY_SETTINGS && wparam >> 16 == 0 && lparam == 0 && self.desktop.is_some() {
            self.show_settings_window("WM_COMMAND: tray Settings");
            return;
        }
        match TrayCommand::from_id(command_id) {
            Some(TrayCommand::ShowWindow) if self.desktop.is_some() => {
                self.toggle_desktop_window_from_tray(hwnd);
            }
            Some(TrayCommand::ShowWindow) => self.show_window_from_tray(hwnd),
            Some(TrayCommand::Settings) => {
                self.show_settings_window("WM_COMMAND: tray 'Настройки' (id=152)")
            }
            Some(TrayCommand::Clean) => {}
            Some(TrayCommand::Exit) => self.request_exit(hwnd, "WM_COMMAND: tray Выход"),
            None => self
                .log
                .line(&format!("WM_COMMAND: unknown command id {command_id} ignored")),
        }
    }

    fn toggle_desktop_window_from_tray(&mut self, hwnd: Hwnd) {
        if self.exiting {
            return;
        }
        if self.desktop.as_ref().is_some_and(|desktop| desktop.tray_available)
            && g2_win_gui::is_window_visible(hwnd) && !g2_win_gui::is_minimized(hwnd)
        {
            self.on_window_close(hwnd);
        } else {
            self.show_window_from_tray(hwnd);
        }
    }

    fn show_window_from_tray(&mut self, _hwnd: Hwnd) {
        let Some(window) = &self.window else {
            self.log
                .line("WM_COMMAND: tray 'Показать окно' ignored: window is gone");
            return;
        };
        let visible = g2_win_gui::show_window_activate(window);
        self.log.line(&format!(
            "WM_COMMAND: tray 'Показать окно' (id=164) -> visible={visible}"
        ));
        if visible {
            let now = self.now_ms();
            if self.timer.set_mode(TimerMode::WindowVisible, now) {
                self.timer.on_window_shown();
                let _ = self.arm_timer(now);
            }
        }
    }

    fn rebuild_ui_font(&mut self, settings: bool) -> bool {
        let dpi = if settings {
            self.settings_dpi
        } else {
            self.main_dpi
        };
        let font = match if self.desktop.is_some() {
            Font::create("Segoe UI", -g2_win_gui::scale_for_dpi(14, dpi), 400, false)
        } else {
            g2_win_gui::create_ui_font(dpi)
        } {
            Ok(font) => font,
            Err(error) => {
                self.log.line(&format!(
                    "layout: UI font creation failed (settings={settings}, dpi={dpi}): {error}"
                ));
                return false;
            }
        };
        let mut handles = Vec::new();
        if settings {
            if let Some(tab) = self.settings_tab {
                handles.push(tab);
            }
            for page in self.settings_pages.iter().flatten() {
                handles.push(*page);
            }
            if let Some(button) = self.settings_close_button {
                handles.push(button);
            }
            handles.extend(self.settings_apply_button);
            handles.extend(self.settings_tool_button);
            handles.extend(self.settings_autostart_button);
            handles.extend(self.settings_autostart_hint);
            handles.extend(self.settings_status);
            if let Some(editor) = self.settings_editor.as_mut() {
                editor.set_font(&font, dpi);
            }
        } else {
            if let Some(list) = self.list_view {
                handles.push(list);
            }
            if let Some(label) = self.commit_label {
                handles.push(label);
            }
            handles.extend(self.clean_button);
            handles.extend(self.settings_button);
            handles.extend(self.elevate_button);
        }
        for handle in &handles {
            g2_win_gui::set_control_font(*handle, &font);
        }
        let old = if settings {
            self.settings_font.replace(font)
        } else {
            self.main_font.replace(font)
        };
        drop(old);
        self.log.line(&format!(
            "layout: UI font applied settings={settings} dpi={dpi} px={} controls={}",
            g2_win_gui::scale_for_dpi(12, dpi),
            handles.len()
        ));
        true
    }

    fn prepare_dpi_change(&mut self, hwnd: Hwnd, dpi: u32) -> bool {
        if !(48..=768).contains(&dpi) {
            self.log
                .line(&format!("layout: WM_DPICHANGED ignored: invalid dpi={dpi}"));
            return false;
        }
        let is_main = self
            .window
            .as_ref()
            .is_some_and(|window| window.hwnd() == hwnd);
        let is_settings = self
            .settings_window
            .as_ref()
            .is_some_and(|window| window.hwnd() == hwnd);
        if is_main {
            self.main_dpi = dpi;
            self.rebuild_ui_font(false);
            self.refresh_desktop_appearance();
        } else if is_settings {
            self.settings_dpi = dpi;
            self.rebuild_ui_font(true);
        } else {
            self.log
                .line("layout: WM_DPICHANGED ignored: unknown window");
            return false;
        }
        true
    }

    fn on_window_size(&mut self, hwnd: Hwnd, lparam: Lparam) {
        let packed = lparam as u32;
        let width = (packed & 0xFFFF) as i32;
        let height = (packed >> 16) as i32;
        if width == 0 || height == 0 {
            if self.desktop.is_some() && self.main_hwnd() == Some(hwnd) {
                self.refresh_timer_mode();
            }
            self.log
                .line(&format!("layout: WM_SIZE skipped for minimized window hwnd=0x{:X}", hwnd.as_raw() as usize));
            return;
        }
        self.layout_for_window(hwnd, "WM_SIZE");
        if self.desktop.is_some() && self.main_hwnd() == Some(hwnd) {
            self.refresh_timer_mode();
        }
    }

    fn layout_for_window(&mut self, hwnd: Hwnd, source: &str) {
        if self
            .window
            .as_ref()
            .is_some_and(|window| window.hwnd() == hwnd)
        {
            self.layout_main(source);
        } else if self
            .settings_window
            .as_ref()
            .is_some_and(|window| window.hwnd() == hwnd)
        {
            self.layout_settings(source);
        }
    }

    fn layout_main(&mut self, source: &str) {
        let Some(hwnd) = self.window.as_ref().map(Window::hwnd) else {
            return;
        };
        let dpi = self.main_dpi;
        let client = match g2_win_gui::get_client_rect(hwnd) {
            Ok(rect) => rect,
            Err(error) => {
                self.log.line(&format!(
                    "layout: main GetClientRect failed source={source}: {error}"
                ));
                return;
            }
        };
        let (width, height) = rect_size(client);
        if width <= 0 || height <= 0 {
            return;
        }
        if let (Some(dashboard), Some(settings), Some(primary)) = (
            self.dashboard.as_mut(), self.settings_button, self.clean_button.or(self.elevate_button),
        ) {
            if let Err(error) = dashboard.layout(width, height, dpi, settings, primary) {
                self.log.line(&format!("layout: dashboard update failed: {error}"));
            }
            // Dashboard moves are batched without synchronous WM_PAINT.
            // Repaint even if an individual child could not be positioned.
            g2_win_gui::repaint_controls(hwnd);
            return;
        }
        let (list, label) = main_layout(width, height, dpi);
        let mut moved_ok = true;
        for (handle, rect) in [(self.list_view, list), (self.commit_label, label)] {
            if let Some(handle) = handle {
                if let Err(error) = g2_win_gui::move_window(handle, rect.x, rect.y, rect.w, rect.h)
                {
                    moved_ok = false;
                    self.log
                        .line(&format!("layout: main child MoveWindow failed: {error}"));
                }
            }
        }
        let list_actual = self.list_view.and_then(control_outer_size);
        let label_actual = self.commit_label.and_then(control_outer_size);
        let ok = moved_ok
            && list_actual == Some((list.w, list.h))
            && label_actual == Some((label.w, label.h));
        self.log.line(&format!(
            "layout: main source={source} dpi={dpi} client={width}x{height} list={}x{} actual_list={list_actual:?} label={}x{} actual_label={label_actual:?} ok={ok}",
            list.w, list.h, label.w, label.h
        ));
    }

    fn layout_settings(&mut self, source: &str) {
        let Some(hwnd) = self.settings_window.as_ref().map(Window::hwnd) else {
            return;
        };
        let dpi = self.settings_dpi;
        let client = match g2_win_gui::get_client_rect(hwnd) {
            Ok(rect) => rect,
            Err(error) => {
                self.log.line(&format!(
                    "layout: settings GetClientRect failed source={source}: {error}"
                ));
                return;
            }
        };
        let (width, height) = rect_size(client);
        if width <= 0 || height <= 0 {
            return;
        }
        if let Some(editor) = self.settings_editor.as_ref() {
            let px = |value| g2_win_gui::scale_for_dpi(value, dpi);
            let compact = height < px(400);
            let margin = px(if compact { 12 } else { 16 }).max((width - px(744)) / 2);
            let content_w = (width - 2 * margin).max(0);
            let tab_top = px(if compact { 8 } else { 12 });
            let buttons_y = (height - px(if compact { 42 } else { 50 })).max(0);
            let buttons_h = px(if compact { 36 } else { 40 });
            let general = self.active_settings_page == 0;
            let footer = if general { px(70) } else { px(48) };
            let tab_h = (buttons_y - footer - tab_top).max(0);
            if let Some(tab) = self.settings_tab {
                let _ = g2_win_gui::move_window(tab, margin, tab_top, content_w, tab_h);
                let display = g2_win_gui::tab_display_area(tab, content_w, tab_h, dpi);
                if let Err(error) = editor.layout(
                    margin + display.left,
                    tab_top + display.top,
                    (display.right - display.left).max(0),
                    (display.bottom - display.top).max(0),
                    dpi,
                ) {
                    self.set_settings_status(&error);
                }
            }
            let button_w = px(124).min(content_w / 3);
            let close_x = width - margin - button_w;
            let apply_x = close_x - px(8) - button_w;
            let auto_w = (apply_x - margin - px(16)).clamp(0, px(234));
            // Keep the entire width for two lines of status. Only General
            // needs an additional line for the immediate-autostart hint.
            let status_y = buttons_y - footer + px(4);
            for (control, x, y, w, h) in [
                (self.settings_autostart_button, margin, buttons_y, auto_w, buttons_h),
                (self.settings_tool_button, margin, buttons_y, auto_w, buttons_h),
                (self.settings_autostart_hint, margin + px(2), buttons_y - px(24), auto_w, px(22)),
                (self.settings_apply_button, apply_x, buttons_y, button_w, buttons_h),
                (self.settings_close_button, close_x, buttons_y, button_w, buttons_h),
                (self.settings_status, margin + px(2), status_y, (content_w - px(4)).max(0), px(40)),
            ] {
                if let Some(control) = control {
                    let _ = g2_win_gui::place_child(control, x, y, w, h);
                }
            }
            g2_win_gui::repaint_controls(hwnd);
            return;
        }
        let (tab, page, button) = settings_layout(width, height, dpi);
        let mut moved_ok = true;
        for handle in self
            .settings_tab
            .into_iter()
            .chain(self.settings_pages.iter().flatten().copied())
            .chain(self.settings_close_button)
        {
            let rect = if Some(handle) == self.settings_close_button {
                button
            } else if Some(handle) == self.settings_tab {
                tab
            } else {
                page
            };
            if let Err(error) = g2_win_gui::move_window(handle, rect.x, rect.y, rect.w, rect.h) {
                moved_ok = false;
                self.log
                    .line(&format!("layout: settings child MoveWindow failed: {error}"));
            }
        }
        let actual_page = self
            .settings_pages
            .iter()
            .flatten()
            .next()
            .and_then(|handle| control_outer_size(*handle));
        let ok = moved_ok
            && self.settings_tab.and_then(control_outer_size) == Some((tab.w, tab.h))
            && actual_page == Some((page.w, page.h))
            && self.settings_close_button.and_then(control_outer_size)
                == Some((button.w, button.h));
        self.log.line(&format!(
            "layout: settings source={source} dpi={dpi} client={width}x{height} tab={}x{} page={}x{} button={}x{} page_actual={actual_page:?} ok={ok}",
            tab.w, tab.h, page.w, page.h, button.w, button.h
        ));
    }

    /// Logs a stable, script-checkable summary of the main layout at the
    /// current DPI. Used only by the WM_APP layout smoke.
    fn verify_main_layout(&self, expected_dpi: u32, phase: &str) -> bool {
        let Some(hwnd) = self.window.as_ref().map(Window::hwnd) else {
            self.log
                .line(&format!("layout smoke: {phase} ok=false; window missing"));
            return false;
        };
        let client = g2_win_gui::get_client_rect(hwnd).unwrap_or_default();
        let (width, height) = rect_size(client);
        let (list, label) = main_layout(width, height, self.main_dpi);
        let ok = self.main_dpi == expected_dpi
            && self.list_view.and_then(control_outer_size) == Some((list.w, list.h))
            && self.commit_label.and_then(control_outer_size) == Some((label.w, label.h));
        self.log.line(&format!(
            "layout smoke: {phase} ok={ok} expected_dpi={expected_dpi} dpi={} client={width}x{height} list={}x{} label={}x{}",
            self.main_dpi, list.w, list.h, label.w, label.h
        ));
        ok
    }

    fn verify_settings_layout(&self, expected_dpi: u32, phase: &str) -> bool {
        let Some(hwnd) = self.settings_window.as_ref().map(Window::hwnd) else {
            self.log
                .line(&format!("layout smoke: {phase} ok=false; settings missing"));
            return false;
        };
        let client = g2_win_gui::get_client_rect(hwnd).unwrap_or_default();
        let (width, height) = rect_size(client);
        let (tab, page, button) = settings_layout(width, height, self.settings_dpi);
        let tab_actual = self.settings_tab.and_then(control_outer_size);
        let page_actual = self
            .settings_pages
            .iter()
            .flatten()
            .next()
            .and_then(|handle| control_outer_size(*handle));
        let button_actual = self.settings_close_button.and_then(control_outer_size);
        let ok = self.settings_dpi == expected_dpi
            && tab_actual == Some((tab.w, tab.h))
            && page_actual == Some((page.w, page.h))
            && button_actual == Some((button.w, button.h));
        self.log.line(&format!(
            "layout smoke: {phase} ok={ok} expected_dpi={expected_dpi} dpi={} client={width}x{height} tab={}x{} page={}x{} button={}x{}",
            self.settings_dpi, tab.w, tab.h, page.w, page.h, button.w, button.h
        ));
        ok
    }

    /// Opens the single owned settings window. A second request reshows it.
    /// The desktop creates editable controls, and the smoke uses read-only pages.
    fn show_settings_window(&mut self, source: &str) {
        if self.exiting {
            self.log
                .line("settings: ignored — the host is closing");
            return;
        }
        if let Some(window) = self.settings_window.as_ref() {
            let visible = if self.smoke_settings {
                g2_win_gui::show_window_no_activate(window);
                g2_win_gui::is_window_visible(window.hwnd())
            } else {
                g2_win_gui::show_window_activate(window)
            };
            self.log.line(&format!(
                "settings window already exists; shown again: visible={visible} source={source}"
            ));
            // Reassert the active page after a hide/show cycle. Windows does
            // not report hidden-parent children as visible until their own
            // ShowWindow(SW_SHOW) runs again.
            let active = self.active_settings_page;
            let settings_hwnd = window.hwnd();
            self.select_settings_page(active, "reshow");
            if self.desktop.is_some() && let Some(tab) = self.settings_tab {
                g2_win_gui::focus_child(settings_hwnd, tab);
            }
            return;
        }

        if self.desktop.is_some() {
            if let Err(error) = self.create_desktop_settings() {
                self.set_cleanup_status(format!("Cannot open settings: {error}"));
            }
            return;
        }

        let created = match (self._class.as_ref(), self.window.as_ref()) {
            (Some(class), Some(main)) => {
                g2_win_gui::create_settings_window(class, main.hwnd(), SETTINGS_WINDOW_TITLE)
                    .map_err(|error| error.to_string())
            }
            _ => Err("window class or main window is missing".to_owned()),
        };
        let window = match created {
            Ok(window) => window,
            Err(error) => {
                self.log.line(&format!(
                    "settings window creation failed: {error}; source={source}"
                ));
                return;
            }
        };
        let settings_hwnd = window.hwnd();
        let tab = match g2_win_gui::create_tab_control(settings_hwnd, 12, 12, 520, 290) {
            Ok(tab) => tab,
            Err(error) => {
                self.log.line(&format!(
                    "settings tab control creation failed: {error}; source={source}"
                ));
                return;
            }
        };
        if let Err(error) = g2_win_gui::init_settings_tabs(tab, &SETTINGS_TITLES) {
            self.log.line(&format!(
                "settings tab insertion failed: {error}; source={source}"
            ));
            return;
        }
        let mut pages: [Option<Hwnd>; 5] = [None; 5];
        for (index, title) in SETTINGS_TITLES.iter().enumerate() {
            let text = format!(
                "{title}\n\nSettings are not implemented yet.\nRead-only G2 settings scaffold; no editable controls, no Apply, no INI writes."
            );
            match g2_win_gui::create_static_text(settings_hwnd, &text, 24, 52, 496, 180) {
                Ok(page) => pages[index] = Some(page),
                Err(error) => {
                    self.log.line(&format!(
                        "settings page static creation failed (index={index}): {error}; source={source}"
                    ));
                    return;
                }
            }
        }
        let close_button = match g2_win_gui::create_button(
            settings_hwnd,
            SETTINGS_CLOSE_COMMAND,
            "Close",
            430,
            314,
            96,
            28,
        ) {
            Ok(button) => button,
            Err(error) => {
                self.log.line(&format!(
                    "settings Close button creation failed: {error}; source={source}"
                ));
                return;
            }
        };

        self.settings_window = Some(window);
        self.settings_tab = Some(tab);
        self.settings_pages = pages;
        self.settings_close_button = Some(close_button);
        self.active_settings_page = 0;
        self.settings_dpi = g2_win_gui::get_dpi_for_window(settings_hwnd);
        self.rebuild_ui_font(true);
        self.layout_settings("initial");

        let items = g2_win_gui::tab_item_count(tab).unwrap_or(-1);
        let owner = self
            .window
            .as_ref()
            .map_or(0, |main| main.hwnd().as_raw() as usize);
        self.log.line(&format!(
            "settings window created: tabs={items} owner=0x{owner:X} hwnd=0x{:X} source={source}",
            settings_hwnd.as_raw() as usize
        ));
        let visible = match self.settings_window.as_ref() {
            Some(window) if self.smoke_settings => {
                g2_win_gui::show_window_no_activate(window);
                g2_win_gui::is_window_visible(window.hwnd())
            }
            Some(window) => g2_win_gui::show_window_activate(window),
            None => false,
        };
        self.log.line(&format!(
            "settings window shown: visible={visible} source={source}"
        ));
        // Select after showing: IsWindowVisible on a child also reflects the
        // visibility of its owner/parent, so the page readback is meaningful
        // only now. The initial page is General (index 0).
        self.select_settings_page(0, "initial");
    }

    fn create_desktop_settings(&mut self) -> Result<(), String> {
        let desktop = self.desktop.as_ref().ok_or("Desktop settings are unavailable.")?;
        let class = self._class.as_ref().ok_or("The window class is unavailable.")?;
        let owner = self.main_hwnd().ok_or("The Mem Reduct window is unavailable.")?;
        let title = desktop_settings_title(&desktop.labels);
        let window = g2_win_gui::create_settings_window(class, owner, &title)
            .map_err(|error| error.to_string())?;
        let hwnd = window.hwnd();
        let tab = g2_win_gui::create_tab_control(hwnd, 0, 0, 0, 0)
            .map_err(|error| error.to_string())?;
        g2_win_gui::init_settings_tabs(tab, &g2_settings_ui::page_titles(&desktop.labels))
            .map_err(|error| error.to_string())?;
        g2_settings_ui::style_navigation(tab)?;
        let mut editor = g2_settings_ui::SettingsControls::create(hwnd, &desktop.labels)?;
        editor.set_diagnostic_path(&g2_diagnostics::path(&desktop.profile))?;
        editor.set_languages(desktop.catalog.language_names())?;
        editor.load(&desktop.settings);
        let button = |id, title| {
            g2_win_gui::create_button(hwnd, id, title, 0, 0, 0, 0).map_err(|error| error.to_string())
        };
        let close = button(SETTINGS_CLOSE_COMMAND, desktop.labels.text(ids::IDS_CLOSE))?;
        let apply = button(SETTINGS_APPLY_COMMAND, PreviewText::Apply.get(&desktop.labels))?;
        // create_button validates a non-empty accessible name even before the
        // first tab selection. refresh_settings_tool assigns the page action.
        let tool = button(SETTINGS_TOOL_COMMAND, if desktop.labels.language() == "Русский" {
            "Сравнить команды…"
        } else { "Compare commands…" })?;
        g2_win_gui::set_control_visible(tool, false);
        g2_win_gui::style_default_button(apply);
        let autostart = button(SETTINGS_AUTOSTART_COMMAND, PreviewText::EnableAutostart.get(&desktop.labels))?;
        let autostart_hint = g2_win_gui::create_display_text(hwnd, 0, g2_win_gui::TextAlignment::Start)
            .map_err(|error| error.to_string())?;
        let status = g2_win_gui::create_display_text(hwnd, 0, g2_win_gui::TextAlignment::Wrapped)
            .map_err(|error| error.to_string())?;
        g2_win_gui::set_control_visible(status, false);
        place_desktop_window(hwnd, owner, true, SETTINGS_DEFAULT_SIZE)
            .map_err(|error| error.to_string())?;
        self.settings_window = Some(window);
        self.settings_tab = Some(tab);
        self.settings_editor = Some(editor);
        self.settings_close_button = Some(close);
        self.settings_apply_button = Some(apply);
        self.settings_tool_button = Some(tool);
        self.settings_autostart_button = Some(autostart);
        self.settings_autostart_hint = Some(autostart_hint);
        self.settings_status = Some(status);
        g2_dashboard::attach_settings(hwnd, apply, close, autostart, tool);
        self.settings_dpi = g2_win_gui::get_dpi_for_window(hwnd);
        self.refresh_desktop_appearance();
        self.rebuild_ui_font(true);
        self.layout_settings("initial");
        self.update_autostart_button();
        if let Some(window) = self.settings_window.as_ref() {
            g2_win_gui::show_window_activate(window);
        }
        self.select_settings_page(0, "initial");
        g2_win_gui::focus_child(hwnd, tab);
        Ok(())
    }

    fn set_settings_status(&self, text: &str) {
        if let Some(hwnd) = self.settings_status {
            let _ = g2_win_gui::set_window_text(hwnd, text);
            g2_win_gui::set_control_visible(hwnd, !text.is_empty());
        }
    }

    fn refresh_settings_tool(&self) {
        let (Some(button), Some(desktop)) = (self.settings_tool_button, self.desktop.as_ref()) else { return; };
        let ru = desktop.labels.language() == "Русский";
        let t = |r: &'static str, e: &'static str| if ru { r } else { e };
        let (caption, hint, enabled) = match self.active_settings_page {
            1 => (t("Сравнить команды…", "Compare commands…"),
                  t("Можно сравнить черновик без сохранения.", "Compare the draft before applying it."), true),
            2 => (t("Повысить контраст", "Improve contrast"),
                  t("Для цифр нужен контраст от 4,5:1. Прозрачный фон зависит от панели задач.",
                    "Aim for at least 4.5:1. Transparent backgrounds depend on the taskbar."), true),
            3 if desktop.rule_mode == RuleMode::Observe =>
                (t("Завершить наблюдение", "Stop observing"),
                 t("Автоочистка на паузе. Low — сигнал нехватки памяти Windows в момент опроса.",
                   "Auto cleanup paused. Low is the Windows low memory signal at the time of the sample."), true),
            3 => (t("Наблюдать за правилами", "Observe rules"),
                  if desktop.rule_mode == RuleMode::Paused {
                      t("Сначала снимите паузу в меню значка.", "Resume from the tray menu first.")
                  } else {
                      t("Только на этот сеанс. Наблюдение приостанавливает автоочистку.",
                        "This session only. Observing suspends automatic cleanup.")
                  }, desktop.rule_mode != RuleMode::Paused),
            4 => {
                let draft = self.settings_editor.as_ref().is_some_and(|editor| editor.diagnostics_checked());
                let (hint, enabled) = desktop.log_health.get().test_control(
                    ru, desktop.settings.diagnostic_logging, draft);
                (t("Проверить запись", "Test log write"), hint, enabled)
            }
            _ => {
                g2_win_gui::set_control_visible(button, false);
                self.set_settings_status("");
                return;
            }
        };
        g2_win_gui::enable_control(button, enabled);
        let _ = g2_win_gui::set_window_text(button, caption);
        g2_win_gui::set_control_visible(button, true);
        if self.active_settings_page == 3 && let Err(problem) = desktop.startup_history {
            self.set_settings_status(&format!("{}\r\n{}", t("Автоочистка заблокирована", "Auto cleanup blocked"),
                g2_rules::history_warning(problem, ru)));
        } else if self.active_settings_page == 3 && desktop.rule_mode == RuleMode::Observe
            && let Some(reason) = desktop.access(self.coordinator.is_busy(), self.menu_open).blocked(ru) {
            self.set_settings_status(&format!("{hint}\r\n{} {reason}.",
                t("Дополнительное ограничение —", "Also blocked by")));
        } else {
            self.set_settings_status(hint);
        }
    }

    fn update_autostart_button(&mut self) {
        if let (Some(hwnd), Some(desktop)) = (self.settings_autostart_button, self.desktop.as_mut()) {
            use g2_desktop::AutostartState;
            let (text, action) = match g2_desktop::read_autostart(desktop.portable) {
                Ok(AutostartState::Enabled) => (PreviewText::DisableAutostart, Some(false)),
                Ok(AutostartState::Disabled) => (PreviewText::EnableAutostart, Some(true)),
                Ok(AutostartState::OwnershipConflict) => (PreviewText::AutostartConflict, None),
                Err(_) => (PreviewText::AutostartUnavailable, None),
            };
            desktop.autostart_action = action;
            let _ = g2_win_gui::set_window_text(hwnd, text.get(&desktop.labels));
            g2_win_gui::enable_control(hwnd, action.is_some());
            if let Some(hint) = self.settings_autostart_hint {
                let info = match (text, desktop.labels.language() == "Русский") {
                    (PreviewText::AutostartConflict, true) => "Запись автозапуска отличается",
                    (PreviewText::AutostartConflict, false) => "The saved startup entry differs",
                    (PreviewText::AutostartUnavailable, true) => "Проверьте доступ к автозапуску",
                    (PreviewText::AutostartUnavailable, false) => "Check access to startup settings",
                    _ => PreviewText::AutostartImmediate.get(&desktop.labels),
                };
                let _ = g2_win_gui::set_window_text(hint, info);
            }
        }
    }

    fn toggle_autostart(&mut self) {
        use g2_desktop::AutostartState;
        let Some(desktop) = self.desktop.as_ref() else { return; };
        let Some(enabled) = desktop.autostart_action else { return; };
        let portable = desktop.portable;
        let changed = PreviewText::AutostartChanged.get(&desktop.labels);
        let updated = PreviewText::AutostartUpdated.get(&desktop.labels);
        let failed = PreviewText::AutostartFailed.get(&desktop.labels);
        let result = match g2_desktop::read_autostart(portable) {
            Ok(AutostartState::Enabled) if !enabled => g2_desktop::set_autostart_from_user_action(false, portable),
            Ok(AutostartState::Disabled) if enabled => g2_desktop::set_autostart_from_user_action(true, portable),
            Ok(_) => {
                self.update_autostart_button();
                self.set_settings_status(changed);
                return;
            }
            Err(error) => Err(error),
        };
        self.update_autostart_button();
        match result {
            Ok(()) => self.set_settings_status(updated),
            Err(error) => self.set_settings_status(&format!("{failed}: {error}")),
        }
    }

    fn apply_settings(&mut self, settings: G2Settings) {
        let result = self.apply_settings_transaction(settings);
        match result {
            Ok(text) => self.set_settings_status(&text),
            Err(error) => self.set_settings_status(&error),
        }
    }

    fn apply_tray_setting(&mut self, hwnd: Hwnd, edit: TraySetting) {
        let Some(desktop) = self.desktop.as_mut() else { return; };
        let settings = edit.edited(&desktop.settings).and_then(|settings| {
            persist_desktop_settings(&desktop.profile, &desktop.settings, &settings)?;
            Ok(settings)
        });
        let settings = match settings {
            Ok(settings) => settings,
            Err(error) => {
                self.show_window_from_tray(hwnd);
                self.set_cleanup_status(error.clone());
                self.set_settings_status(&error);
                return;
            }
        };
        desktop.settings = settings;
        self.coordinator.set_policy(desktop_policy(desktop));
        if let Some(editor) = self.settings_editor.as_ref() {
            match edit {
                TraySetting::Region(region) => editor.sync_tray_region(region.bit(), &desktop.settings),
                TraySetting::Threshold(value) => editor.sync_tray_auto_threshold(&desktop.settings, value.is_some()),
                TraySetting::Interval(value) => editor.sync_tray_auto_interval(&desktop.settings, value.is_some()),
            }
        }
        self.refresh_timer_mode();
        self.show_rule_status();
        let _ = self.arm_timer(self.now_ms());
    }

    fn apply_settings_transaction(&mut self, settings: G2Settings) -> Result<String, String> {
        let desktop = self.desktop.as_ref().ok_or("The Rust profile is unavailable.")?;
        let enable_diagnostics = settings.diagnostic_logging && !desktop.settings.diagnostic_logging;
        let previous_hotkey = desktop.hotkey;
        let desired = settings.hotkey_clean_enable.then_some(settings.hotkey_clean_value);
        let previous_choice = desktop.settings.hotkey_clean_enable.then_some(desktop.settings.hotkey_clean_value);
        let unchanged_and_registered = desired == previous_choice
            && (desired.is_none() || previous_hotkey.is_some());
        let hotkey = if unchanged_and_registered {
            previous_hotkey
        } else {
            self.reserve_hotkey(desired)?
        };
        if let Err(error) = persist_desktop_settings(&desktop.profile, &desktop.settings, &settings) {
            if hotkey != previous_hotkey {
                let _ = self.unregister_hotkey(hotkey);
            }
            return Err(error);
        }
        let hotkey_warning = if hotkey != previous_hotkey {
            self.unregister_hotkey(previous_hotkey).err()
        } else {
            None
        };
        let hwnd = self.main_hwnd();
        let desktop = self.desktop.as_mut().ok_or("The Rust profile is unavailable.")?;
        desktop.settings = settings;
        desktop.hotkey = hotkey;
        if hotkey.is_some() || !desktop.settings.hotkey_clean_enable {
            desktop.hotkey_startup_error = None;
        }
        desktop.labels = desktop.catalog.select(desktop.settings.language.as_deref());
        // A catalog switch can change every caption even when both languages
        // are LTR. Invalidate before any fallible editor updates or Win32 calls.
        if let Some(dashboard) = self.dashboard.as_mut() {
            dashboard.invalidate_readings();
        }
        self.coordinator.set_policy(desktop_policy(desktop));
        let _ = self.tray.set_labels(tooltip_labels(&desktop.labels));
        if let Some(hwnd) = hwnd {
            let _ = g2_win_gui::set_topmost(hwnd, desktop.settings.always_on_top);
        }
        if let Some(editor) = self.settings_editor.as_mut() {
            editor.set_labels(&desktop.labels)?;
            editor.load(&desktop.settings);
        }
        if let Some(tab) = self.settings_tab {
            g2_win_gui::update_settings_tabs(tab, &g2_settings_ui::page_titles(&desktop.labels))
                .map_err(|error| error.to_string())?;
        }
        for (hwnd, id) in [
            (self.settings_button, ids::IDS_SETTINGS),
            (self.settings_close_button, ids::IDS_CLOSE),
        ] {
            if let Some(hwnd) = hwnd {
                let _ = g2_win_gui::set_window_text(hwnd, desktop.labels.text(id));
            }
        }
        if let Some(button) = self.settings_apply_button {
            let _ = g2_win_gui::set_window_text(button, PreviewText::Apply.get(&desktop.labels));
        }
        if let Some(window) = self.settings_window.as_ref() {
            let _ = g2_win_gui::set_window_text(window.hwnd(), &desktop_settings_title(&desktop.labels));
        }
        let mut message = hotkey_warning.unwrap_or_else(|| {
            if desktop.settings.autoreduct_enable || desktop.settings.autoreduct_interval_enable {
                if let Err(problem) = desktop.startup_history {
                    return g2_rules::history_warning(problem, desktop.labels.language() == "Русский").to_owned();
                }
                if !g2_rules::has_automatic_actions(&desktop.settings) {
                    return if desktop.labels.language() == "Русский" {
                        "Сохранено. Для автоочистки нет доступных операций. Проверьте раздел «Очистка памяти»."
                    } else {
                        "Saved. No actions are available for automatic cleanup. Check Memory cleaning."
                    }.to_owned();
                }
                if !desktop.allow_auto || !desktop.elevated {
                    return PreviewText::AutoOptIn.get(&desktop.labels).to_owned();
                }
            }
            PreviewText::SettingsSaved.get(&desktop.labels).to_owned()
        });
        // Never create a journal for a cancelled edit or a failed INI transaction.
        // A log failure does not roll back a settings change that was already saved.
        if enable_diagnostics {
            if let Err(error) = desktop.record_write(g2_diagnostics::append_enabled(&desktop.profile)) {
                diagnostic_error(&error).append_error(&desktop.labels, &mut message, error);
            } else if self.active_settings_page == 4 {
                message.push(' ');
                message.push_str(desktop.log_health.get().label(desktop.labels.language() == "Русский", true));
            }
        }
        self.refresh_desktop_appearance();
        self.refresh_settings_tool();
        self.layout_main("Apply");
        self.layout_settings("Apply");
        self.update_autostart_button();
        self.update_dashboard_status();
        self.update_window_status();
        self.refresh_timer_mode();
        let now = self.now_ms();
        self.flush_tray(now);
        let _ = self.arm_timer(now);
        Ok(message)
    }

    fn hide_settings_window(&mut self, source: &str) {
        if let (Some(editor), Some(desktop)) = (self.settings_editor.as_mut(), self.desktop.as_ref()) {
            editor.load(&desktop.settings);
            self.set_settings_status("");
            self.update_autostart_button();
        }
        let visible = match self.settings_window.as_ref() {
            Some(window) => {
                if let (Some(main), Some(button)) = (self.main_hwnd(), self.settings_button) {
                    g2_win_gui::return_focus_to_owner(window.hwnd(), main, button);
                }
                g2_win_gui::hide_window(window)
            }
            None => {
                self.log
                    .line(&format!("settings close ignored: no settings window; source={source}"));
                return;
            }
        };
        self.log.line(&format!(
            "settings window hidden: visible={visible} source={source}; application keeps running"
        ));
    }

    /// Verifies the tab count, selects `index` and ensures exactly that STATIC
    /// page is visible. Returns true only when all readbacks agree. Logs the
    /// selection with the tab's current index and the visibility vector.
    fn select_settings_page(&mut self, index: usize, source: &str) -> bool {
        if index >= SETTINGS_TITLES.len() {
            self.log.line(&format!(
                "settings page selected: {index} invalid; source={source} ok=false"
            ));
            return false;
        }
        if let (Some(editor), Some(tab)) = (self.settings_editor.as_mut(), self.settings_tab) {
            g2_win_gui::set_tab_selected_index(tab, index as i32);
            editor.set_page(index);
            let footer_changed = (self.active_settings_page == 0) != (index == 0);
            self.active_settings_page = index;
            self.refresh_settings_tool();
            for control in [self.settings_autostart_button, self.settings_autostart_hint].into_iter().flatten() {
                g2_win_gui::set_control_visible(control, index == 0);
            }
            if footer_changed {
                self.layout_settings("page");
            }
            return true;
        }
        let (Some(tab), Some(pages)) = (
            self.settings_tab,
            self.settings_pages.iter().copied().collect::<Option<Vec<_>>>(),
        ) else {
            self.log.line(&format!(
                "settings page selected: {index} unavailable (no tab/pages); source={source} ok=false"
            ));
            return false;
        };
        let previous = self.active_settings_page;
        let items = g2_win_gui::tab_item_count(tab).unwrap_or(-1);
        g2_win_gui::set_tab_selected_index(tab, index as i32);
        let current = g2_win_gui::tab_selected_index(tab).ok().flatten();
        let visible: [bool; 5] = std::array::from_fn(|page| {
            g2_win_gui::set_control_visible(pages[page], page == index)
        });
        let visible_ok = visible.iter().enumerate().all(|(page, &shown)| shown == (page == index));
        let ok = items == 5 && current == Some(index as i32) && visible_ok;
        if ok {
            self.active_settings_page = index;
            if self.smoke_settings {
                self.settings_smoke_mask |= 1u8 << index;
            }
        }
        self.log.line(&format!(
            "settings page selected: {index} source={source}; previous={previous} cur_sel={current:?} tabs={items} visible=[{}] ok={ok}",
            visible
                .iter()
                .map(|shown| if *shown { "true" } else { "false" })
                .collect::<Vec<_>>()
                .join(",")
        ));
        ok
    }

    /// Handles only the settings tab's TCN_SELCHANGE; every other WM_NOTIFY
    /// returns false so the window procedure can pass it to DefWindowProcW.
    fn on_wm_notify(&mut self, header: g2_win_gui::NmHdr) -> bool {
        if header.code != g2_win_gui::TCN_SELCHANGE
            || self.settings_tab != Some(header.hwnd_from)
        {
            return false;
        }
        let Some(tab) = self.settings_tab else {
            return false;
        };
        match g2_win_gui::tab_selected_index(tab) {
            Ok(Some(index)) if (0..SETTINGS_TITLES.len() as i32).contains(&index) => {
                let selected =
                    self.select_settings_page(index as usize, "WM_NOTIFY: TCN_SELCHANGE");
                self.log.line(&format!(
                    "settings notify: code=TCN_SELCHANGE index={index} handled={selected}"
                ));
            }
            Ok(other) => self.log.line(&format!(
                "settings selection ignored: TCM_GETCURSEL returned {other:?}"
            )),
            Err(error) => self.log.line(&format!(
                "settings selection ignored: TCM_GETCURSEL failed: {error}"
            )),
        }
        true
    }

    fn visible_settings_pages(&self) -> Vec<usize> {
        self.settings_pages
            .iter()
            .enumerate()
            .filter_map(|(index, page)| {
                page.filter(|hwnd| g2_win_gui::is_window_visible(*hwnd))
                    .map(|_| index)
            })
            .collect()
    }

    /// First smoke phase, after two queued Settings WM_COMMANDs have opened
    /// the one instance: validate tabs=5 and the initial page 0, returning
    /// the tab HWND for the synchronous WM_NOTIFY injections that follow.
    fn begin_settings_smoke_notifications(&mut self) -> Option<Hwnd> {
        let Some(tab) = self.settings_tab else {
            self.log
                .line("settings smoke: failed: no settings tab was created");
            return None;
        };
        let items = g2_win_gui::tab_item_count(tab).unwrap_or(-1);
        let initial = g2_win_gui::tab_selected_index(tab).ok().flatten();
        let initial_visible = self.visible_settings_pages();
        let ok = items == 5
            && initial == Some(0)
            && self.active_settings_page == 0
            && initial_visible == vec![0];
        self.log.line(&format!(
            "settings smoke: initial tabs={items} cur_sel={initial:?} active_page={} visible_pages=[{}] ok={ok}",
            self.active_settings_page,
            initial_visible
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ));
        if !ok {
            // Any later bits must not mask a failed initial state.
            self.settings_smoke_mask = 0;
            None
        } else {
            Some(tab)
        }
    }

    fn prepare_settings_tab_for_notify(&mut self, index: usize) -> bool {
        if index >= SETTINGS_TITLES.len() {
            return false;
        }
        let Some(tab) = self.settings_tab else {
            return false;
        };
        // A real tab click changes the control selection first, then sends
        // WM_NOTIFY/TCN_SELCHANGE. Mirror that step; our handler reads the
        // already changed selection and performs the panel visibility switch.
        g2_win_gui::set_tab_selected_index(tab, index as i32);
        true
    }

    /// Final smoke phase after both synchronous WM_NOTIFY notifications.
    fn finish_settings_smoke_notifications(&mut self) {
        let Some(tab) = self.settings_tab else {
            self.log
                .line("settings smoke: ok=false: no settings tab was created");
            return;
        };
        let Some(settings_hwnd) = self.settings_window.as_ref().map(Window::hwnd) else {
            self.log
                .line("settings smoke: ok=false: no settings window was created");
            return;
        };
        let items = g2_win_gui::tab_item_count(tab).unwrap_or(-1);
        let final_index = g2_win_gui::tab_selected_index(tab).ok().flatten();
        let mask = self.settings_smoke_mask;
        let selected: Vec<usize> = (0..SETTINGS_TITLES.len())
            .filter(|index| mask & (1u8 << index) != 0)
            .collect();
        let initial = if mask & 1 != 0 { Some(0i32) } else { None };
        let mut ok = mask == 0b1_0011
            && items == 5
            && final_index == Some(4)
            && self.active_settings_page == 4;

        // window_proc has already delivered a real WM_CLOSE to the settings
        // HWND. The handler must only hide it: the main window, timer and tray
        // continue, and the same instance is reshown afterwards.
        let hidden_after_close = !g2_win_gui::is_window_visible(settings_hwnd);
        let close_handled = hidden_after_close && !self.exiting && self.settings_window.is_some();
        self.log.line(&format!(
            "settings close smoke: handled={close_handled} settings_visible={} exiting={}",
            !hidden_after_close,
            self.exiting
        ));
        self.show_settings_window("smoke: reopen after settings close");
        let reopened_visible = g2_win_gui::is_window_visible(settings_hwnd);
        let same_instance = self
            .settings_window
            .as_ref()
            .is_some_and(|window| window.hwnd() == settings_hwnd);
        let visible_after_reopen = self.visible_settings_pages();
        ok = ok
            && close_handled
            && reopened_visible
            && same_instance
            && visible_after_reopen == vec![4]
            && g2_win_gui::tab_selected_index(tab).ok().flatten() == Some(4);
        let instances = usize::from(self.settings_window.is_some());
        self.log.line(&format!(
            "settings smoke: ok={ok} tabs={items} initial={initial:?} selected=[{}] cur_sel={final_index:?} active_page={} visible_pages=[{}] instances={instances} reopened_visible={reopened_visible} same_instance={same_instance}",
            selected
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
            self.active_settings_page,
            visible_after_reopen
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ));
    }

    /// The X button hides the window to the tray; only the explicit tray
    /// "Выход" command tears down the timer/tray and exits. The process,
    /// worker and timer stay alive while hidden, so a later tray "Показать
    /// окно" can bring the same window back.
    fn on_window_close(&mut self, hwnd: Hwnd) {
        if self.exiting {
            return;
        }
        if self
            .settings_window
            .as_ref()
            .is_some_and(|settings| settings.hwnd() == hwnd)
        {
            self.hide_settings_window("WM_CLOSE: settings");
            return;
        }
        if let Some(window) = &self.window {
            if self.desktop.as_ref().is_some_and(|desktop| !desktop.tray_available) {
                self.request_exit(hwnd, "window closed with no tray icon");
                return;
            }
            let visible = g2_win_gui::hide_window(window);
            self.log.line(&format!(
                "WM_CLOSE: window hidden to tray (visible={visible}); tray/timer continue"
            ));
            if !visible {
                let now = self.now_ms();
                if self.timer.set_mode(tray_timer_mode(self.auto_active()), now) {
                    let _ = self.arm_timer(now);
                }
            }
            return;
        }
        self.log
            .line("WM_CLOSE: no window to hide; requesting exit");
        self.request_exit(hwnd, "WM_CLOSE");
    }

    fn start_manual_clean(&mut self, hwnd: Hwnd, only: Option<mask::Region>) {
        let now = self.now_ms();
        if self.exiting {
            self.log.line("clean: ignored — the host is closing");
            return;
        }
        if self.desktop.as_ref().is_some_and(|desktop| !desktop.elevated || !desktop.cleanup_available) {
            return;
        }
        let kind = self.worker_kind();
        let worker = &mut self.worker;
        let coordinator = &mut self.coordinator;
        let origin = self.origin;
        let log = self.log.clone();
        let mut launch = |job: &ActiveJob| kind.launch(job, worker, hwnd, origin, log.clone(), only);
        let result = coordinator.request_manual(now, &mut launch);
        match result {
            ManualRequestResult::Started { job } => {
                self.jobs_started += 1;
                self.log.line(&format!(
                    "clean: accepted one manual job id={} generation={} started_ms={} (tray command path)",
                    job.id, job.generation, job.started_ms
                ));
                self.update_dashboard_status();
                if self.desktop.is_some() {
                    let _ = self.arm_timer(now);
                }
            }
            ManualRequestResult::Busy {
                active_id,
                active_source,
            } => {
                self.update_dashboard_status();
                self.log.line(&format!(
                    "clean: busy — job id={active_id} ({active_source:?}) is still active; \
                     no second worker and no queue"
                ));
            }
            ManualRequestResult::StartFailed { reason } => {
                self.show_worker_start_failure(false, reason);
                self.log
                    .line(&format!("clean: worker did not start: {reason:?}"));
            }
            ManualRequestResult::Closing => {
                self.log.line("clean: ignored — coordinator is closing");
            }
        }
    }

    /// Evaluates the automatic policy once for an auto-capable timer cycle.
    ///
    /// The desktop path uses its opt-in policy and Windows worker. Automatic
    /// smoke supplies its own policy and launches a FakeBackend worker. A
    /// `Deferred` result means
    /// the coordinator set its single `auto_reeval` flag because a job is
    /// active. Only smoke repeats inside `complete`. The desktop persists
    /// history first and re-evaluates on the next fresh timer sample.
    fn evaluate_auto_now(&mut self, now: u64, context: &str) {
        if !self.auto_active() || self.exiting || self.menu_open
            || self.desktop.as_ref().is_some_and(|desktop| desktop.modal_action_open)
        {
            return;
        }
        let number = self.auto_evaluations + 1;
        let sample = self.last_sample;
        let sample_physical = self.smoke.as_ref().map(|_| {
            sample.and_then(|value| value.usage_percent())
                .map_or_else(|| "n/a".to_owned(), |percent| format!("{percent}%"))
        }).unwrap_or_default();
        let hwnd = self
            .window
            .as_ref()
            .map(Window::hwnd)
            .unwrap_or_else(Hwnd::null);
        let kind = self.worker_kind();
        let worker = &mut self.worker;
        let coordinator = &mut self.coordinator;
        let origin = self.origin;
        let log = self.log.clone();
        let mut launch = |job: &ActiveJob| kind.launch(job, worker, hwnd, origin, log.clone(), None);
        let evaluation = coordinator.evaluate_auto(now, sample.as_ref(), &mut launch);
        self.auto_evaluations = number;
        match evaluation {
            AutoEvaluation::Started { job } => {
                self.update_dashboard_status();
                self.auto_starts += 1;
                self.jobs_started += 1;
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) sample_physical={sample_physical} -> \
                     Started job id={} source={:?} triggers={:?} started_ms={} generation={} \
                     (FakeBackend only; elevation SIMULATED)",
                    job.id, job.source, job.triggers, job.started_ms, job.generation
                ));
            }
            AutoEvaluation::Throttled {
                triggers,
                wait_remaining_ms,
            } => {
                self.auto_throttled += 1;
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) sample_physical={sample_physical} -> \
                     Throttled triggers={triggers:?} wait_remaining_ms={wait_remaining_ms} \
                     (min_pause/backoff; no start)"
                ));
            }
            AutoEvaluation::Idle => {
                self.auto_idle += 1;
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) sample_physical={sample_physical} -> Idle"
                ));
            }
            AutoEvaluation::Deferred { active_id } => {
                self.auto_deferred += 1;
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) sample_physical={sample_physical} -> \
                     Deferred active_id={active_id} (auto_reeval pending; no decide while a job is active)"
                ));
            }
            AutoEvaluation::StartFailed { triggers, reason } => {
                self.show_worker_start_failure(true, reason);
                self.auto_start_failures += 1;
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) sample_physical={sample_physical} -> \
                     StartFailed triggers={triggers:?} reason={reason:?} (no retry here)"
                ));
            }
            AutoEvaluation::Closing => {
                self.log
                    .line_args(format_args!("auto: eval#{number} at {now} ms ({context}) -> Closing"));
            }
            AutoEvaluation::Inconsistent => {
                self.log.line_args(format_args!(
                    "auto: eval#{number} at {now} ms ({context}) -> Inconsistent \
                     (scheduler in_flight without an active job)"
                ));
            }
        }
    }

    /// Applies the one automatic re-evaluation that `Coordinator::complete`
    /// performed after accepting an auto job. With the smoke's 30 s min-pause
    /// a successful attempt must yield `Throttled`, i.e. no second job starts
    /// immediately; `Started` here is recorded so the smoke verdict can fail.
    fn note_auto_reeval(&mut self, evaluation: AutoEvaluation, now: u64) {
        self.auto_reevals += 1;
        match evaluation {
            AutoEvaluation::Throttled {
                triggers,
                wait_remaining_ms,
            } => {
                self.auto_reeval_throttled += 1;
                self.auto_reeval_wait_ms = wait_remaining_ms;
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Throttled triggers={triggers:?} \
                     wait_remaining_ms={wait_remaining_ms} (min_pause/backoff; no immediate second job)"
                ));
            }
            AutoEvaluation::Started { job } => {
                self.auto_reeval_started += 1;
                self.auto_starts += 1;
                self.jobs_started += 1;
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Started job id={} source={:?} \
                     triggers={:?} started_ms={} (UNEXPECTED within min_pause)",
                    job.id, job.source, job.triggers, job.started_ms
                ));
            }
            AutoEvaluation::Idle => {
                self.auto_idle += 1;
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Idle"
                ));
            }
            AutoEvaluation::Deferred { active_id } => {
                self.auto_deferred += 1;
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Deferred active_id={active_id}"
                ));
            }
            AutoEvaluation::StartFailed { triggers, reason } => {
                self.show_worker_start_failure(true, reason);
                self.auto_start_failures += 1;
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> StartFailed triggers={triggers:?} \
                     reason={reason:?}"
                ));
            }
            AutoEvaluation::Closing => {
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Closing"
                ));
            }
            AutoEvaluation::Inconsistent => {
                self.log.line(&format!(
                    "auto: post-completion reeval at {now} ms -> Inconsistent"
                ));
            }
        }
    }

    fn block_invalid_history(&mut self, problem: g2_store::HistoryProblem) {
        let Some(desktop) = self.desktop.as_mut() else { return; };
        desktop.startup_history = Err(problem);
        self.coordinator.suspend_auto(true);
        self.coordinator.set_policy(desktop_policy(desktop));
        self.auto_timer_deadline = None;
        self.refresh_timer_mode();
        if self.active_settings_page == 3 { self.refresh_settings_tool(); }
    }

    fn show_worker_start_failure(&mut self, is_auto: bool, reason: StartFailure) {
        let Some(desktop) = &self.desktop else { return; };
        let mut text = desktop_worker_start_failure(&desktop.labels, is_auto, reason);
        let mut history_saved = None;
        let mut problem = None;
        if !reason.is_busy() {
            let history = self.coordinator.scheduler().completion_history();
            let saved = profile_parent(&desktop.profile).and_then(|_| {
                g2_store::write_scheduled_attempt(
                    &desktop.profile, history, is_auto, AttemptOutcome::Failure,
                    || (self.now_ms(), unix_now_millis()),
                ).map_err(|error| {
                    problem = history_problem_on_write(&error);
                    error.to_string()
                })
            });
            history_saved = Some(saved.is_ok());
            if let Err(error) = saved {
                PreviewText::CleanupHistoryWriteFailed.append_error(&desktop.labels, &mut text, error);
            }
        }
        if desktop.settings.diagnostic_logging
            && let Err(error) = desktop.record_write(g2_diagnostics::append_start_failure(
                &desktop.profile, is_auto, reason, history_saved,
            ))
        {
            diagnostic_error(&error).append_error(&desktop.labels, &mut text, error);
        }
        if desktop.settings.diagnostic_logging && self.active_settings_page == 4 {
            self.refresh_settings_tool();
        }
        if let Some(problem) = problem { self.block_invalid_history(problem); }
        self.set_cleanup_status(text);
    }

    /// Fallback for a lost worker wakeup. The worker stores its outcome in
    /// the shared slot before posting `WM_APP_JOB_DONE`; the UI timer checks
    /// that slot so a failed/suppressed post can no longer leave the job
    /// active forever. Completion still goes through the same coordinator
    /// path as the normal message.
    fn poll_worker_completion(&mut self) -> Option<Sample> {
        let record = self.worker.as_ref()?;
        if record.handle.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return None;
        }
        let hwnd = self.main_hwnd()?;
        let record = self.worker.take()?;
        self.log.line_args(format_args!(
            "worker: timer poll found completed job id={} generation={} (WM_APP_JOB_DONE not required)",
            record.id, record.generation
        ));
        let sample = self.complete_worker(hwnd, record);
        self.desktop.as_ref().map(|_| sample)
    }

    fn on_job_done(&mut self, hwnd: Hwnd, wparam: Wparam, lparam: Lparam) {
        if self.main_hwnd() != Some(hwnd) {
            return;
        }
        let Ok(message_id) = u64::try_from(lparam) else {
            self.log.line(&format!("job done: bad lParam {lparam}"));
            return;
        };
        let message_generation = wparam as u64;
        let Some(record) = self.worker.take() else {
            self.log.line(&format!(
                "job done: no active worker for id={message_id}; stale or duplicate message ignored"
            ));
            return;
        };
        if record.id != message_id || record.generation != message_generation {
            self.log.line(&format!(
                "job done: mismatched message id={message_id} generation={message_generation} \
                 (worker id={} generation={}); stale message ignored",
                record.id, record.generation
            ));
            self.worker = Some(record);
            return;
        }
        self.log.line(&format!(
            "WM_APP_JOB_DONE: wParam generation={message_generation} lParam id={message_id} \
             (worker record generation={})",
            record.generation
        ));
        if record.handle.as_ref().is_some_and(|handle| !handle.is_finished()) {
            self.worker = Some(record);
            return;
        }
        self.complete_worker(hwnd, record);
    }

    /// Accepts an already-matched worker outcome. Shared by the posted
    /// message and by the UI timer's slot poll.
    fn complete_worker(&mut self, hwnd: Hwnd, record: WorkerRecord) -> Sample {
        let now = self.now_ms();
        let WorkerRecord {
        id,
        generation: _,
            progress: _,
            slot,
            handle,
        } = record;
        if let Some(handle) = handle {
            if handle.join().is_err() {
                self.log
                    .line(&format!("worker[{id}]: thread panicked (join error)"));
            }
        }
        let outcome = match slot.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        let outcome = outcome.unwrap_or_else(|| {
            self.log.line(&format!(
                "worker[{id}]: no outcome in the slot; offering NotStarted(Other)"
            ));
            JobOutcome::not_started(id, StartFailure::Other, now)
        });
        let sample = read_light_sample(win::light_memory_reading, || self.now_ms());
        let evaluated_at = self.now_ms();
        let kind = self.worker_kind();
        // Desktop writes the accepted history below. A follow-up launch inside
        // complete() would precede validation of that file. Wait for the next
        // fresh timer sample instead. The fake host has no persistent scheduler.
        if self.menu_open || self.desktop.is_some() {
            self.coordinator.skip_pending_auto_reevaluation();
        }
        let worker = &mut self.worker;
        let coordinator = &mut self.coordinator;
        let origin = self.origin;
        let log = self.log.clone();
        let exiting = self.exiting;
        let mut launch = |job: &ActiveJob| {
            if exiting { return Err(StartFailure::Other); }
            kind.launch(job, worker, hwnd, origin, log.clone(), None)
        };
        let finished_ms = outcome.finished_ms;
        let result = coordinator.complete(outcome, evaluated_at, Some(&sample), &mut launch);
        self.show_light_sample(sample);
        match result {
            CompletionResult::Accepted(completion) => {
                self.jobs_accepted += 1;
                if completion.not_started == Some(StartFailure::LockBusy) {
                    self.lock_busy_jobs += 1;
                }
                let accepted_id = completion.job.id;
                let generation = completion.job.generation;
                let attempt = completion.attempt_outcome;
                let job_is_auto = completion.job.source.is_auto();
                if job_is_auto {
                    self.auto_accepts += 1;
                }
                if let Some(report) = &completion.report {
                    self.clean_reports += 1;
                    if attempt == Some(AttemptOutcome::Success) {
                        self.clean_successes += 1;
                        if job_is_auto {
                            self.auto_successes += 1;
                        }
                    }
                    self.log.line(&format!(
                        "clean result accepted: job id={accepted_id} generation={generation} \
                         attempt={attempt:?}; FakeBackend report: completed={} regions={} succeeded={} \
                         failed={} skipped={} bytes_released={:?} effective_mask=0x{:X} bytes_before={:?} bytes_after={:?}",
                        report.completed,
                        report.region_count,
                        report.succeeded_count,
                        report.failed_count,
                        report.skipped_count,
                        report.bytes_released,
                        report.effective_mask,
                        report.bytes_before,
                        report.bytes_after
                    ));
                } else if let Some(reason) = completion.not_started {
                    self.log.line(&format!(
                        "clean result accepted: job id={accepted_id} generation={generation}; \
                         not started: {reason:?}; attempt={attempt:?}"
                    ));
                } else {
                    self.log.line(&format!(
                        "clean result accepted: job id={accepted_id} generation={generation}; \
                         attempt={attempt:?} (lock busy — not an attempt)"
                    ));
                }
                if self.desktop.is_some() {
                    self.finish_desktop_cleanup(hwnd, &completion, finished_ms);
                } else {
                    self.handle_statistic_write(completion.report.as_ref(), now);
                }
                match completion.auto {
                    Some(evaluation) if self.auto_active() => {
                        self.note_auto_reeval(evaluation, now);
                    }
                    Some(_) => {
                        self.log.line(
                            "note: auto re-evaluation ran after completion (auto is disabled in G2.0)",
                        );
                    }
                    None => {}
                }
            }
            CompletionResult::Stale(stale) => {
                self.jobs_stale += 1;
                self.log
                    .line(&format!("job result stale and not applied: {:?}", stale.reason));
            }
        }
        if self.exiting {
            self.post_quit_once();
        }
        sample
    }

    fn finish_desktop_cleanup(
        &mut self, hwnd: Hwnd, completion: &crate::g2_coordinator::AcceptedCompletion, finished_ms: u64,
    ) {
        let Some(desktop) = self.desktop.as_ref() else { return; };
        let mut outcome = desktop_cleanup_result(
            &desktop.labels, completion.report.as_ref(), completion.not_started,
        );
        let mut history_saved = None;
        let mut problem = None;
        if completion.auto_history.is_some() {
            let recorded = profile_parent(&desktop.profile).and_then(|_| {
                g2_store::write_auto_completion(&desktop.profile, completion, || {
                    (self.now_ms(), unix_now_millis())
                }).map_err(|error| {
                    problem = history_problem_on_write(&error);
                    error.to_string()
                })
            });
            history_saved = Some(recorded.is_ok());
            if let Err(error) = recorded {
                result_save_error(&mut outcome, &desktop.labels, PreviewText::CleanupHistoryWriteFailed, error);
            }
        }
        let restore_failed = completion.report.as_ref().is_some_and(CleanReport::privilege_restore_failed);
        if desktop.settings.log_clean_results
            && let Err(error) = append_desktop_cleanup_log(
                &desktop.profile, &outcome.notification_text(&desktop.labels), completion.report.as_ref(),
            )
        {
            result_save_error(&mut outcome, &desktop.labels, PreviewText::CleanupLogWriteFailed, error);
        }
        if desktop.settings.diagnostic_logging
            && let Err(error) = desktop.record_write(g2_diagnostics::append_completion(
                &desktop.profile, completion, finished_ms, history_saved,
            ))
        {
            result_save_error(&mut outcome, &desktop.labels, diagnostic_error(&error), error);
        }
        if desktop.settings.diagnostic_logging && self.active_settings_page == 4 {
            self.refresh_settings_tool();
        }
        if (desktop.settings.balloon_clean_results || restore_failed) && !self.exiting {
            let data = NotifyIconDataW::new(hwnd, TRAY_ICON_ID).with_balloon(
                DESKTOP_WINDOW_TITLE, &outcome.notification_text(&desktop.labels),
                outcome.warning, desktop.settings.is_notifications_sound,
            );
            g2_win_gui::shell_notify_icon(NotifyIconAction::Modify, &data);
        }
        if let Some(problem) = problem { self.block_invalid_history(problem); }
        if restore_failed {
            if let Some(desktop) = self.desktop.as_mut() {
                desktop.cleanup_available = false;
            }
            self.coordinator.set_policy(AutoPolicy::default());
            self.refresh_timer_mode();
        }
        if let Some(desktop) = self.desktop.as_mut() {
            desktop.cleanup_status = DesktopStatus::completed(outcome);
        }
        self.update_dashboard_status();
    }

    /// Called only from the `CompletionResult::Accepted` branch. A stale,
    /// duplicate or never-accepted result never reaches this method. The
    /// write itself is gated by the explicit `--smoke-write-profile` opt-in
    /// and by [`full_clean_success`]; without the opt-in this only logs that
    /// a full-success report was deliberately left read-only.
    fn handle_statistic_write(&mut self, report: Option<&CleanReport>, now_ms: u64) {
        if !self.statistics_write_requested {
            if report.is_some_and(full_clean_success) {
                self.log.line(
                    "statistic: write skipped: --smoke-write-profile not supplied (explicit \
                     profile is read-only; stats_writes=0)",
                );
            }
            return;
        }
        let Some(path) = self.statistics_write_path.clone() else {
            self.log.line(
                "statistic: write skipped: no explicit --smoke-profile path for the opt-in; \
                 stats_writes=0",
            );
            return;
        };
        let Some(report) = report else {
            self.log.line(
                "statistic: write skipped: accepted completion has no clean report \
                 (Busy/not-started); no write",
            );
            return;
        };
        if !full_clean_success(report) {
            self.log.line(&format!(
                "statistic: write skipped: report is not a full clean success \
                 (completed={} succeeded={} failed={} skipped={} regions={}); no write",
                report.completed,
                report.succeeded_count,
                report.failed_count,
                report.skipped_count,
                report.region_count
            ));
            return;
        }
        let path = match smoke_write_target(&path) {
            Ok(path) => path,
            Err(error) => {
                self.stats_write_failures += 1;
                self.log.line(&format!("statistic: write target rejected: {error}"));
                return;
            }
        };
        let unix_now = i64::try_from(unix_now_secs()).unwrap_or(i64::MAX);
        self.log.line(&format!(
            "statistic: write requested: path={:?}; unix={unix_now}; accepted full success \
             (completed=true succeeded={} failed=0 skipped=0 regions={}); at_mono_ms={now_ms}",
            path.display(),
            report.succeeded_count,
            report.region_count
        ));
        match g2_store::write_statistic_last_reduct(&path, unix_now) {
            Ok(outcome) => {
                self.stats_writes += 1;
                if outcome.changed {
                    self.stats_write_changes += 1;
                }
                self.log.line(&format!(
                    "statistic: write outcome=Ok({outcome:?}); stats_writes={} \
                     stats_write_changes={} stats_write_failures={}; unix={unix_now}",
                    self.stats_writes, self.stats_write_changes, self.stats_write_failures
                ));
            }
            Err(error) => {
                self.stats_write_failures += 1;
                self.log.line(&format!(
                    "statistic: write outcome=Err({error:?}); stats_writes={} \
                     stats_write_changes={} stats_write_failures={}; unix={unix_now} \
                     (error logged; smoke verdict reflects it)",
                    self.stats_writes, self.stats_write_changes, self.stats_write_failures
                ));
            }
        }
    }

    /// Also surface the existing deadline and worker samples. No new read,
    /// timer cycle or decision is requested by this presentation step.
    fn show_light_sample(&mut self, sample: Sample) {
        if self.exiting || self.desktop.is_none() {
            return;
        }
        let now = self.now_ms();
        self.last_sample = Some(sample);
        self.tray.observe_light(sample, self.timer.mode(), now);
        let _ = self.flush_tray(now);
        if self.timer.mode() == TimerMode::WindowVisible {
            self.update_window_status();
        }
    }

    fn handle_cycle(&mut self, cycle: TimerCycle, now: u64, completion: Option<Sample>) {
        let origin = self.origin;
        let sample = cycle_sample(completion, cycle.auto_decision && self.auto_active(),
            win::light_memory_reading, || self.now_ms());
        let snapshot = capture_snapshot(cycle.snapshot, sample, &mut self.pagefile_buffer);
        let physical_percent = snapshot.physical.as_ref().and_then(|metrics| metrics.usage_percent);
        let kind = match cycle.snapshot {
            SnapshotKind::Light => "light",
            SnapshotKind::Heavy => "heavy",
        };
        let cycle_name = self.smoke.as_ref().map(|_| match cycle.kind {
            CycleKind::Periodic { tick } => format!("periodic#{tick}"),
            CycleKind::Refresh { reason } => format!("refresh({reason:?})"),
        });
        if let Some(cycle_name) = &cycle_name {
        let metrics_percent = |metrics: &MemoryMetrics| match metrics.usage_percent {
            Some(value) => format!("{value}%"),
            None => "n/a".to_owned(),
        };
        let pagefile = match &snapshot.pagefile {
            Reading::Available(metrics) => format!("available({})", metrics_percent(metrics)),
            Reading::Unavailable => "Unavailable".to_owned(),
            Reading::ApiError { code, .. } => format!("ApiError(0x{code:08X})"),
        };
        let cache = match &snapshot.system_cache {
            Reading::Available(metrics) => format!("available({})", metrics_percent(metrics)),
            Reading::Unavailable => "Unavailable".to_owned(),
            Reading::ApiError { code, .. } => format!("ApiError(0x{code:08X})"),
        };
        let commit = match &snapshot.commit {
            Reading::Available(metrics) => format!("{:?}%", metrics.usage_percent),
            Reading::Unavailable => "Unavailable".to_owned(),
            Reading::ApiError { code, .. } => format!("ApiError(0x{code:08X})"),
        };
        let pagefile_total = snapshot.pagefile.as_ref().map(|metrics| metrics.total_bytes);
        let cache_total = snapshot.system_cache.as_ref().map(|metrics| metrics.total_bytes);
        let auto_note = if self.auto_smoke {
            "auto=true: evaluate_auto is called (elevation SIMULATED)"
        } else {
            "not used: auto disabled"
        };
        self.log.line(&format!(
            "cycle: {cycle_name} snapshot={kind} physical={}% pagefile={pagefile} cache={cache} \
             commit={commit} pagefile_total={pagefile_total:?} cache_total={cache_total:?} \
             mode={:?} auto_decision={} ({auto_note})",
            match physical_percent {
                Some(value) => value.to_string(),
                None => "n/a".to_owned(),
            },
            cycle.mode, cycle.auto_decision
        ));
        }

        self.tray.observe_cycle(&snapshot, cycle, self.now_ms());
        // Actual presenter state after observe: on a heavy cycle pagefile and
        // system cache must carry real percentages in the tooltip/values; on
        // a later light cycle the tray keeps the last good heavy values even
        // though the light snapshot itself left those fields Unavailable.
        if self.smoke.is_some() {
            self.log.line(&format!(
                "tray: tooltip={:?} values={:?}", self.tray.tooltip().text(), self.tray.values()
            ));
        }
        let _flush = self.flush_tray(now);

        // Bench feature only: the first heavy snapshot plus an accepted tray
        // Add is the ready point. Normal builds compile this block out.
        #[cfg(feature = "bench")]
        if !self.bench_ready_signaled
            && cycle.snapshot == SnapshotKind::Heavy
            && matches!(_flush, FlushOutcome::Applied(TrayChange::Add))
        {
            self.bench_ready_signaled = true;
            self.emit_bench_ready();
        }

        self.snapshots += 1;
        match cycle.snapshot {
            SnapshotKind::Light => self.light_cycles += 1,
            SnapshotKind::Heavy => self.heavy_cycles += 1,
        }
        if physical_percent.is_some() {
            self.snapshots_with_physical += 1;
        }
        self.last_sample = Some(snapshot.sample());
        // Only observe on the existing periodic/refresh cycle. Redrawing the
        // window or rendering a rule never polls the kernel or starts a job.
        if let Some(desktop) = self.desktop.as_mut()
            && let Some(notification) = desktop.low_notification.as_ref() {
            desktop.low_sample = Some(g2_rules::LowSample {
                at_ms: runtime_ms(origin.elapsed().as_millis() as u64),
                mode: cycle.mode,
                value: match notification { Ok(handle) => handle.query(), Err(error) => Err(*error) },
            });
        }
        if cycle.snapshot == SnapshotKind::Heavy {
            self.last_snapshot = Some(snapshot);
        }
        // The dashboard and tray share per-channel history. The legacy smoke
        // table still receives complete snapshots only.
        if (self.dashboard.is_some() && self.timer.mode() == TimerMode::WindowVisible)
            || (self.smoke.is_some() && cycle.snapshot == SnapshotKind::Heavy)
        {
            self.update_window_status();
        }

        if self.auto_active() && cycle.auto_decision {
            let context = cycle_name.map(|name| format!("cycle={name} mode={:?} snapshot={kind}", cycle.mode))
                .unwrap_or_default();
            self.evaluate_auto_now(self.now_ms(), &context);
        }
    }

    fn flush_tray(&mut self, now: u64) -> FlushOutcome {
        let flush = self.tray.flush(now, &mut self.sink);
        if self.smoke.is_some() {
            self.log.line(&format!("tray.flush -> {flush:?}"));
            if let FlushOutcome::Failed { change, failures, retry_at_ms } = flush {
                self.log.line(&format!(
                    "tray: {change:?} failed {failures} time(s); next retry at {retry_at_ms} ms"
                ));
            }
        } else if let Some(desktop) = self.desktop.as_mut() {
            if matches!(flush, FlushOutcome::Applied(TrayChange::Add)) {
                desktop.tray_available = true;
            }
            if matches!(flush, FlushOutcome::Failed { change: TrayChange::Add, .. }) {
                desktop.tray_available = false;
                if let Some(window) = self.window.as_ref()
                    && !g2_win_gui::is_window_visible(window.hwnd())
                    && g2_win_gui::show_window_activate(window)
                {
                    // This is a recovery path, not a user request to show the
                    // window. Its refresh must never initiate auto cleanup.
                    self.timer.on_tray_fallback_shown(self.now_ms());
                }
            }
        }
        flush
    }

    /// Bench-only ready signal: write a JSONL line and signal the Local event
    /// supplied by the harness. A failed write is logged; the event is still
    /// signalled so the harness can report the missing self-log explicitly.
    #[cfg(feature = "bench")]
    fn emit_bench_ready(&self) {
        let elapsed_ms = self.origin.elapsed().as_millis();
        let utc_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis());
        let pid = std::process::id();
        let hwnd = self
            .window
            .as_ref()
            .map_or(0, |window| window.hwnd().as_raw() as usize);
        let line = format!(
            "{{\"event\":\"ready\",\"probe_version\":1,\"utc_ms\":{utc_ms},\"elapsed_ms\":{elapsed_ms},\"pid\":{pid},\"hwnd\":{hwnd}}}\n"
        );
        if let Some(path) = &self.bench_selflog {
            match std::fs::write(path, &line) {
                Ok(()) => self.log.line(&format!(
                    "bench: selflog written path={} bytes={}",
                    path.display(),
                    line.len()
                )),
                Err(error) => self.log.line(&format!(
                    "bench: selflog write FAILED path={} error={error}",
                    path.display()
                )),
            }
        }
        if let Some(name) = &self.bench_ready_event {
            match g2_lock::signal_bench_event(name) {
                Ok(()) => self.log.line(&format!("bench: ready event signalled name={name}")),
                Err(error) => self
                    .log
                    .line(&format!("bench: ready event signal FAILED name={name} error={error}")),
            }
        }
        self.log.line(&format!(
            "bench: ready elapsed_ms={elapsed_ms} utc_ms={utc_ms} pid={pid} hwnd=0x{hwnd:X}"
        ));
    }

    /// Updates the read-only ListView and commit line of the visible preview
    /// shell. No-op for normal hidden smoke. Called only after a Heavy snapshot,
    /// so the rows (including explicit Unavailable/ApiError) are current; light
    /// cycles never erase them.
    ///
    /// On the first update all 18 cells are written. Later updates compare with
    /// `last_rows` and call LVM_SETITEMTEXTW only for changed cells; an open or
    /// recreated table (with `last_rows == None`) always receives a full refill.
    fn update_window_status(&mut self) {
        self.show_rule_status();
        if let (Some(dashboard), Some(desktop)) = (self.dashboard.as_mut(), self.desktop.as_ref()) {
            dashboard.show_readings(self.tray.monitor(), &desktop.labels, [
                u32::from(desktop.settings.tray_level_warning),
                u32::from(desktop.settings.tray_level_danger),
            ]);
            return;
        }
        self.update_commit_label();
        if self.list_view.is_none() && self.commit_label.is_none() {
            return;
        }
        let Some(snapshot) = self.last_snapshot.as_ref() else {
            return;
        };
        let cells = window_memory_cells(snapshot, None);
        let Some(list) = self.list_view else {
            return;
        };
        let full_refill = self.last_rows.is_none();
        let changes = memory_cell_changes(self.last_rows.as_ref(), &cells);
        for (row, column) in &changes {
            let new_text = if *column == 0 {
                &cells[*row].0
            } else {
                &cells[*row].1
            };
            if let Err(error) =
                g2_win_gui::set_listview_cell(list, *row as i32, *column as i32, new_text)
            {
                self.log.line(&format!(
                    "window: LVM_SETITEMTEXTW(row={row}, column={column}) failed: {error}; \
                     the next heavy snapshot will refill the table"
                ));
                self.last_rows = None;
                return;
            }
        }
        let changed = changes.len();
        self.last_rows = Some(cells);
        if self.smoke.is_some() {
            self.log.line(&format!(
                "window: listview updated: changed={changed} cells, rows=9 cols=2 full_refill={full_refill}"
            ));
        }
        if self.smoke_listview {
            self.verify_listview_smoke();
        }
    }

    fn update_commit_label(&mut self) {
        let Some(label) = self.commit_label else { return; };
        let commit = match self.last_snapshot.as_ref().map(|snapshot| &snapshot.commit) {
            Some(Reading::Available(metrics)) => format!(
                "{} used of {} total",
                window_size(metrics.committed_bytes),
                window_size(metrics.limit_bytes)
            ),
            Some(Reading::Unavailable) => "Unavailable".to_owned(),
            Some(Reading::ApiError { code, .. }) => format!("ApiError(0x{code:08X})"),
            None => "pending".to_owned(),
        };
        let text = format!("Read-only smoke test (no real cleanup). Commit charge: {commit}");
        if self.last_commit_text.as_deref() != Some(&text) {
            match g2_win_gui::set_window_text(label, &text) {
                Ok(()) => self.last_commit_text = Some(text),
                Err(error) => self.log.line(&format!("window: SetWindowTextW(commit label) failed: {error}")),
            }
        }
    }

    /// Reads all 18 cells back through LVM_GETITEMTEXTW in the same process.
    /// This is the evidence that the table contains real text, not just that
    /// `LVM_INSERTITEMW` returned a row index. Smoke-only.
    fn verify_listview_smoke(&self) {
        let Some(list) = self.list_view else {
            self.log
                .line("listview readback: unavailable (the ListView was not created)");
            return;
        };
        let count = match g2_win_gui::listview_item_count(list) {
            Ok(count) => count,
            Err(error) => {
                self.log.line(&format!(
                    "listview readback: LVM_GETITEMCOUNT failed: {error}"
                ));
                return;
            }
        };
        let mut rows = Vec::with_capacity(9);
        let mut all_nonempty = count == 9;
        for row in 0..9 {
            let region = g2_win_gui::get_listview_cell(list, row, 0).unwrap_or_default();
            let value = g2_win_gui::get_listview_cell(list, row, 1).unwrap_or_default();
            if region.is_empty() || value.is_empty() {
                all_nonempty = false;
            }
            rows.push(format!("{row}=[{region}|{value}]"));
        }
        self.log.line(&format!(
            "listview readback: item_count={count} cols=2 all_nonempty={all_nonempty} rows: {}",
            rows.join("; ")
        ));
    }

    fn on_taskbar_created(&mut self) {
        // Keep the normal coalesced heavy refresh, but deliver the cached
        // HICON and tooltip before waiting for WM_TIMER or sampling memory.
        // Before the initial snapshot, Start still owns the first ADD.
        let needs_wakeup = self.timer.pending_refresh().is_none();
        self.prepare_taskbar_refresh();
        if self.last_snapshot.is_some() {
            self.flush_tray(self.now_ms());
        }
        // Repeated signals must not keep pushing an armed refresh back.
        if needs_wakeup {
            let _ = self.arm_timer(self.now_ms());
        }
    }

    fn prepare_taskbar_refresh(&mut self) {
        self.timer.on_taskbar_created();
        self.tray.refresh_age(self.now_ms());
        self.tray.taskbar_created();
        if let Some(desktop) = self.desktop.as_ref() {
            let mut icon = icon_settings_for_profile(g2_desktop::taskbar_dpi(), &desktop.settings);
            icon.dark = desktop.dark && !g2_win_gui::high_contrast_enabled();
            let _ = self.tray.set_settings(icon);
        }
        self.log.line(
            "TaskbarCreated: tray resync (full NIM_ADD) + heavy refresh queued; no auto decision",
        );
    }

    fn on_power_broadcast(&mut self, event: Wparam) {
        if self.exiting || !queue_resume_refresh(&mut self.timer, event) {
            return;
        }
        self.log.line("power resume: heavy refresh queued");
        let now = self.now_ms();
        self.last_sample = None;
        if let Some(desktop) = self.desktop.as_mut() { desktop.low_sample = None; }
        self.tray.note_resume(now);
        if self.desktop.is_some() && self.last_snapshot.is_some() {
            let _ = self.flush_tray(now);
            if self.timer.mode() == TimerMode::WindowVisible {
                self.update_window_status();
            }
        }
        let _ = self.arm_timer(now);
    }

    fn on_wm_timer(&mut self, wparam: Wparam) {
        if wparam != TIMER_SCHED {
            return;
        }
        let now = self.now_ms();
        // A posted WM_APP_JOB_DONE is only an optimization. The worker has
        // already published its outcome in the slot before posting, so if the
        // post was lost the timer is still able to complete the active job.
        let completion = self.poll_worker_completion();
        self.show_operation_progress();
        if self.menu_open && self.smoke.is_some() {
            // The menu's modal loop is running; do not take a cycle or exit
            // while the user is looking at the context menu.
            let _ = self.arm_timer(now);
            return;
        }
        if self.exiting {
            if !self.coordinator.is_busy() {
                self.post_quit_once();
            } else if self.exit_deadline_ms.is_some_and(|deadline| now >= deadline) {
                self.log.line(
                    "exit: grace period expired with an active worker; leaving the process \
                     (the worker handle is detached)",
                );
                self.post_quit_once();
            } else {
                let _ = self.arm_timer(now);
            }
            return;
        }

        // A dropped or nested WM_APP_RESTORE_TRAY cannot lose the broadcast.
        // This tick already performs the snapshot and flush, so do both once.
        if TRAY_RESTORE_PENDING.replace(false) {
            self.prepare_taskbar_refresh();
        }
        let auto_due = self.auto_timer_deadline.take().is_some_and(|due| now >= due);
        if let Some(cycle) = self.timer.on_timer(now) {
            self.handle_cycle(cycle, now, completion);
            if let Some(smoke) = &mut self.smoke {
                smoke.observe_cycle(cycle);
            }
        } else if auto_due && self.auto_active() {
            let sample = read_light_sample(win::light_memory_reading, || self.now_ms());
            self.last_sample = Some(sample);
            self.evaluate_auto_now(self.now_ms(), "automatic cleanup deadline");
            self.show_light_sample(sample);
        }
        if self.desktop.is_some() && self.tray.next_attempt_at_ms().is_some_and(|due| now >= due) {
            self.flush_tray(now);
        }

        if let Some(smoke) = self.smoke {
            let worker_busy = self.coordinator.is_busy();
            if smoke.should_exit(now, worker_busy) {
                let hwnd = self.window.as_ref().map(Window::hwnd).unwrap_or_else(Hwnd::null);
                self.request_exit(hwnd, "smoke deadline");
                return;
            }
            if now >= smoke.deadline_ms && worker_busy {
                self.log.line("smoke: deadline reached while the FakeBackend worker is active; waiting");
            }
        }
        let _ = self.arm_timer(self.now_ms());
    }

    /// Arms the ONLY Win32 timer for the next adaptive tick, the smoke
    /// deadline, or the exit watchdog (whichever is earlier).
    fn arm_timer(&mut self, now: u64) -> Result<(), String> {
        let mut deadlines = TimerDeadlines::default();
        if self.desktop.is_some() && !self.exiting && !self.menu_open {
            if self.auto_active() && !self.coordinator.is_busy()
                && !self.desktop.as_ref().is_some_and(|desktop| desktop.modal_action_open)
            {
                deadlines = TimerDeadlines::from_scheduler(now, self.coordinator.scheduler());
            }
            deadlines.next_shell_retry_ms = self.tray.next_attempt_at_ms().filter(|&due| due > now);
        }
        self.auto_timer_deadline = [deadlines.next_interval_deadline_ms, deadlines.next_backoff_expiry_ms]
            .into_iter().flatten().min();
        let mut delay = self.timer.next_delay_ms(now, deadlines);
        if self.exiting {
            delay = delay.min(100);
        } else if let Some(smoke) = self.smoke {
            let remaining = smoke.deadline_ms.saturating_sub(now);
            if remaining == 0 {
                delay = 50;
            } else {
                delay = delay.min(u32::try_from(remaining).unwrap_or(u32::MAX).max(50));
            }
        } else if self.worker.is_some() {
            delay = delay.min(100);
        }
        let timer_result: Result<(), String> = match &self.window {
            Some(window) => window
                .set_timer(TIMER_SCHED, delay)
                .map_err(|error| error.to_string()),
            None => Err("window is gone".to_owned()),
        };
        match timer_result {
            Ok(()) => {
                if self.exiting {
                    // Exit with an active job re-arms a short watchdog timer
                    // after stop_resources() killed the main one; mark it as
                    // needing another KillTimer when the loop ends.
                    self.timer_killed = false;
                }
                Ok(())
            }
            Err(error) => {
                self.timer_arm_failures += 1;
                let detail = format!("SetTimer({TIMER_SCHED}, {delay}) failed: {error}");
                if self.timer_arm_failures <= MAX_LOG_ARM_FAILURES {
                    self.log.line(&detail);
                }
                self.abort_after_timer_failure(&detail);
                Err(detail)
            }
        }
    }

    /// There is no second timer to retry with. If SetTimer fails, the message
    /// loop would otherwise keep running forever without periodic refresh and
    /// without the smoke deadline. Stop resources and post WM_QUIT now; the
    /// smoke verdict also requires `timer_arm_failures == 0`.
    fn abort_after_timer_failure(&mut self, reason: &str) {
        if self.quit_posted {
            return;
        }
        self.exiting = true;
        self.coordinator.begin_close();
        let now = self.now_ms();
        self.log.line(&format!(
            "SetTimer failure is fatal: no retry timer exists; closing without waiting for a worker ({reason})"
        ));
        self.stop_resources(now, "SetTimer failure");
        self.post_quit_once();
    }

    fn request_exit(&mut self, hwnd: Hwnd, reason: &str) {
        let _ = hwnd;
        if self.exiting {
            return;
        }
        self.exiting = true;
        self.coordinator.begin_close();
        if self.desktop.is_some() {
            if let Some(settings) = self.settings_window.as_ref() {
                g2_win_gui::hide_window(settings);
            }
            if let Some(window) = self.window.as_ref() {
                g2_win_gui::hide_window(window);
            }
        }
        let now = self.now_ms();
        self.log.line(&format!("exit requested ({reason}); coordinator.begin_close()"));
        self.stop_resources(now, reason);
        if self.coordinator.is_busy() {
            let grace = if self.desktop.is_some() { DESKTOP_EXIT_GRACE_MS } else { EXIT_GRACE_MS };
            self.exit_deadline_ms = Some(now.saturating_add(grace));
            self.log.line(
                "exit: active job present; waiting for its WM_APP_JOB_DONE (the result will be stale)",
            );
            let _ = self.arm_timer(now);
        } else {
            self.post_quit_once();
        }
    }

    /// Removes the tray icon and kills the single Win32 timer exactly once
    /// (idempotent; also used if the message loop returns unexpectedly).
    fn stop_resources(&mut self, now: u64, reason: &str) {
        if let Some(desktop) = self.desktop.as_mut() {
            let registered = desktop.hotkey.take();
            if let Err(error) = self.unregister_hotkey(registered) {
                self.log.line(&error);
            }
        }
        if !self.timer_killed {
            if let Some(window) = &self.window {
                match window.kill_timer(TIMER_SCHED) {
                    Ok(()) => {
                        self.timer_killed = true;
                        self.log.line(&format!("KillTimer({TIMER_SCHED}) ok ({reason})"));
                    }
                    Err(error) => {
                        self.log
                            .line(&format!("KillTimer({TIMER_SCHED}) failed: {error}"));
                    }
                }
            }
        }
        if !self.tray_stopped {
            self.tray.set_visible(false);
            let flush = self.tray.flush(now, &mut self.sink);
            self.log.line(&format!(
                "tray cleanup ({reason}): set_visible(false) + flush -> {flush:?}"
            ));
            let (attempted, ok) = self.sink.force_delete();
            self.log.line(&format!(
                "tray cleanup: defensive NIM_DELETE attempted={attempted} ok={ok}"
            ));
            self.tray_stopped = true;
        }
    }

    fn post_quit_once(&mut self) {
        if !self.quit_posted {
            self.quit_posted = true;
            g2_win_gui::post_quit_message(0);
            self.log.line("PostQuitMessage(0)");
        }
    }

    /// Safety net for a message loop that returned without the normal exit
    /// path (for example a stray WM_QUIT). Never leaves the tray icon behind.
    fn ensure_stopped(&mut self, reason: &str) {
        if !self.timer_killed || !self.tray_stopped {
            self.exiting = true;
            self.coordinator.begin_close();
            let now = self.now_ms();
            self.stop_resources(now, reason);
        }
        if let Some(mut worker) = self.worker.take() {
            if let Some(handle) = worker.handle.take().filter(JoinHandle::is_finished) {
                let _ = handle.join();
            }
            self.log.line(
                "message loop ended with a worker recorded; the process stops any unfinished worker",
            );
        }
    }

    /// Smoke pass/fail checks and the one-line evidence summary.
    fn smoke_verdict(&self) -> (bool, String) {
        // A light periodic cycle is not a hard pass condition: with the
        // minimum --smoke-ms (1000) the run legitimately ends before the
        // 2 s TrayAutoOff base period. The default 2500 ms smoke does take
        // the periodic light cycle, and the test script asserts that marker.
        let lock_busy_expected = self.smoke_lock == SmokeLockMode::LocalBusy;
        let mut checks: Vec<(&str, bool)> = vec![
            ("snapshots>=1", self.snapshots >= 1),
            ("heavy>=1", self.heavy_cycles >= 1),
            ("required_periodic", self.smoke.is_none_or(|smoke| smoke.pending_periodic.is_none())),
            ("physical_percent", self.snapshots_with_physical >= 1),
            ("tray_added", self.sink.stats.add_ok >= 1),
            ("jobs_started==1", self.jobs_started == 1),
            ("jobs_accepted==1", self.jobs_accepted == 1),
            ("tray_deleted", self.sink.stats.delete_ok >= 1),
            ("timer_killed", self.timer_killed),
            ("timer_arm_failures==0", self.timer_arm_failures == 0),
            ("quit_posted", self.quit_posted),
        ];
        if lock_busy_expected {
            checks.push(("fake_clean_success==0", self.clean_successes == 0));
            checks.push(("lock_busy==1", self.lock_busy_jobs == 1));
        } else {
            checks.push(("fake_clean_success==1", self.clean_successes == 1));
        }
        if self.statistics_write_requested {
            checks.push(("stats_writes==1", self.stats_writes == 1));
            checks.push(("stats_write_failures==0", self.stats_write_failures == 0));
        } else {
            checks.push(("stats_writes==0", self.stats_writes == 0));
            checks.push(("stats_write_failures==0", self.stats_write_failures == 0));
        }
        let ok = checks.iter().all(|(_, passed)| *passed);
        let detail = checks
            .iter()
            .map(|(name, passed)| format!("{name}={}", if *passed { "ok" } else { "MISSING" }))
            .collect::<Vec<_>>()
            .join(" ");
        let counts = format!(
            "snapshots={} heavy={} light={} physical={} jobs_started={} jobs_accepted={} \
             jobs_stale={} clean_reports={} clean_successes={} lock_busy_jobs={} tray_add_ok={} tray_modify_ok={} \
             tray_delete_ok={} tray_create={} tray_render_failures={} tray_failures={} \
             timer_killed={} tray_stopped={} quit_posted={} timer_arm_failures={} \
             stats_writes={} stats_write_changes={} stats_write_failures={}",
            self.snapshots,
            self.heavy_cycles,
            self.light_cycles,
            self.snapshots_with_physical,
            self.jobs_started,
            self.jobs_accepted,
            self.jobs_stale,
            self.clean_reports,
            self.clean_successes,
            self.lock_busy_jobs,
            self.sink.stats.add_ok,
            self.sink.stats.modify_ok,
            self.sink.stats.delete_ok,
            self.sink.stats.created,
            self.sink.stats.render_failures,
            self.sink.stats.failures,
            self.timer_killed,
            self.tray_stopped,
            self.quit_posted,
            self.timer_arm_failures,
            self.stats_writes,
            self.stats_write_changes,
            self.stats_write_failures
        );
        (ok, format!("{detail} | {counts}"))
    }

    /// Pass/fail checks unique to `--smoke-auto`: the automatic path must have
    /// started exactly one FakeBackend job under the expected policy (profile
    /// `auto_policy` when a profile was supplied, otherwise the threshold=0
    /// simulation), accepted its successful report, and let the one pending
    /// post-completion re-evaluation run — with a positive min-pause wait and
    /// no second start. With a profile whose auto triggers are disabled the
    /// smoke is expected to end Idle and this verdict is false. The manual
    /// `SMOKE_RESULT` line does not include these fields.
    fn auto_verdict(&self) -> (bool, String) {
        let policy = self.coordinator.scheduler().policy();
        let expected_policy = self.profile_policy.unwrap_or_else(smoke_auto_policy);
        let policy_matches_source = policy == expected_policy;
        let policy_has_enabled_trigger =
            policy.threshold_enabled || policy.interval_enabled;
        let policy_source = if self.profile_policy.is_some() {
            "profile"
        } else {
            "smoke_auto_default"
        };
        let checks: Vec<(&str, bool)> = vec![
            ("auto_evaluations>=2", self.auto_evaluations >= 2),
            ("auto_starts==1", self.auto_starts == 1),
            ("auto_accepts==1", self.auto_accepts == 1),
            ("auto_successes==1", self.auto_successes == 1),
            ("auto_deferred>=1", self.auto_deferred >= 1),
            ("auto_reevals==1", self.auto_reevals == 1),
            (
                "auto_reeval_throttled==1",
                self.auto_reeval_throttled == 1,
            ),
            (
                "auto_reeval_started==0",
                self.auto_reeval_started == 0 && self.auto_starts == 1,
            ),
            ("auto_reeval_wait>0", self.auto_reeval_wait_ms > 0),
            (
                "simulated_elevation",
                self.auto_smoke && self.simulated_elevation,
            ),
            ("policy_matches_source", policy_matches_source),
            ("policy_has_enabled_trigger", policy_has_enabled_trigger),
        ];
        let ok = checks.iter().all(|(_, passed)| *passed);
        let detail = checks
            .iter()
            .map(|(name, passed)| format!("{name}={}", if *passed { "ok" } else { "MISSING" }))
            .collect::<Vec<_>>()
            .join(" ");
        let counts = format!(
            "auto_evaluations={} auto_starts={} auto_accepts={} auto_successes={} \
             auto_deferred={} auto_throttled={} auto_idle={} auto_start_failures={} \
             auto_reevals={} auto_reeval_throttled={} auto_reeval_started={} \
             auto_reeval_wait_ms={}",
            self.auto_evaluations,
            self.auto_starts,
            self.auto_accepts,
            self.auto_successes,
            self.auto_deferred,
            self.auto_throttled,
            self.auto_idle,
            self.auto_start_failures,
            self.auto_reevals,
            self.auto_reeval_throttled,
            self.auto_reeval_started,
            self.auto_reeval_wait_ms
        );
        (ok, format!("{detail} | {counts} | policy_source={policy_source}"))
    }
}

// ---------------------------------------------------------------------------
// Desktop and smoke entry points
// ---------------------------------------------------------------------------

fn desktop_error(error: impl std::fmt::Display) -> i32 {
    let text = error.to_string();
    if writeln!(win::ConsoleStream::stderr(), "memreduct-rs-gui: {text}").is_err() {
        g2_win_gui::show_error(Hwnd::null(), DESKTOP_WINDOW_TITLE, &text);
    }
    1
}

fn profile_parent(path: &Path) -> Result<&Path, String> {
    let parent = path.parent().ok_or("The Rust profile has no parent directory.")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    Ok(parent)
}

fn persist_desktop_settings(path: &Path, before: &G2Settings, after: &G2Settings) -> Result<(), String> {
    let updates = g2_settings_ui::changes(before, after);
    if updates.is_empty() {
        return Ok(());
    }
    profile_parent(path).and_then(|_| {
        g2_store::write_values(path, updates)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }).map_err(|error| format!("Settings could not be saved: {error}"))
}

fn run_desktop(options: DesktopOptions) -> i32 {
    let origin = Instant::now();
    let elevated = match win::try_is_elevated() {
        Ok(elevated) => elevated,
        Err(error) => return desktop_error(format!("Cannot read process token: {error}")),
    };
    if options.elevated_handoff && !elevated {
        return desktop_error("Elevation handoff requires an elevated token.");
    }
    // In a live handoff, the old window holds the mutex until its successor
    // has loaded the profile and built the hidden controls. Ordinary launches
    // still acquire before any profile access or import.
    let initial_guard = if options.handoff_ticket.is_some() {
        None
    } else {
        match g2_desktop::SingleInstanceGuard::acquire(options.elevated_handoff) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) if options.import_profile.is_some() => {
                return desktop_error("Exit Mem Reduct before importing a profile.");
            }
            Ok(None) if options.elevated_handoff => {
                return desktop_error("The previous instance of Mem Reduct did not exit.");
            }
            Ok(None) => match g2_desktop::signal_existing_instance(DESKTOP_WINDOW_CLASS, DESKTOP_WINDOW_TITLE) {
                Ok(true) => return 0,
                Ok(false) => return desktop_error("The running Mem Reduct window is unavailable."),
                Err(error) => return desktop_error(format!("Cannot activate Mem Reduct: {error}")),
            },
            Err(error) => return desktop_error(format!("Cannot open the Mem Reduct instance mutex: {error}")),
        }
    };
    let log = Logger::silent(origin);
    let environment = ProfileEnvironment::from_process(options.portable);
    let profile = match config::preview_profile_path(&environment) {
        Ok(profile) => profile,
        Err(error) => return desktop_error(error),
    };
    if let Some(source) = &options.import_profile
        && let Err(error) = profile_parent(&profile).and_then(|_| {
            match source {
                ProfileImport::ByteCopy(path) => g2_store::import_profile_copy(path, &profile),
                ProfileImport::LegacyAnsi(path) => g2_store::import_ansi_profile(path, &profile),
            }.map_err(|error| error.to_string())
        })
    {
        return desktop_error(format!("Profile import failed: {error}"));
    }
    let (loaded, startup_history) = g2_config::load_startup(&ProfileEnvironment {
        explicit: Some(profile.clone()),
        ..environment.clone()
    });
    let profile_error = loaded.read_error.as_ref()
        .filter(|error| **error != config::ProfileError::NotFound);
    if options.handoff_ticket.is_some() && profile_error.is_some() {
        // The requesting process retains its window and reports the failure.
        return 1;
    }
    let catalog = LocaleCatalog::load(&g2_locale::locale_path(&environment.exe_dir)).unwrap_or_default();
    let labels = catalog.select(loaded.settings.language.as_deref());
    let desktop = DesktopRuntime {
        profile,
        start_minimized: !options.elevated_handoff && (options.start_minimized || loaded.settings.is_start_minimized),
        portable: options.portable,
        settings: loaded.settings,
        catalog,
        labels,
        elevated,
        cleanup_available: profile_error.is_none(),
        allow_auto: options.allow_auto && profile_error.is_none(),
        startup_history,
        hotkey: None,
        hotkey_startup_error: None,
        cleanup_status: DesktopStatus::Message(profile_error.map_or_else(String::new, ToString::to_string)),
        rule_mode: RuleMode::Normal,
        low_notification: None,
        low_sample: None,
        log_health: Cell::new(LogHealth::Unknown),
        modal_action_open: false,
        elevation_pending: false,
        tray_available: false,
        autostart_action: None,
        dark: false,
    };
    let mut host = match Host::new(origin, HostMode::Desktop(Box::new(desktop)), log.clone()) {
        Ok(host) => host,
        Err(error) => return desktop_error(error),
    };
    let Some(main_window) = host.main_hwnd() else {
        return desktop_error("The Mem Reduct window is unavailable.");
    };
    let (_instance, received) = if let Some(ticket) = &options.handoff_ticket {
        // Prove the timer can be armed before allowing the old UI to exit.
        // Do not register a competing hotkey, publish a tray icon, dispatch
        // work or show this window until ownership has actually transferred.
        if host.arm_timer(host.now_ms()).is_err() { return 1; }
        let (received, receipt) = match ticket.claim() {
            Ok(intent) => intent,
            Err(_) => return 1,
        };
        match g2_desktop::SingleInstanceGuard::acquire(true) {
            Ok(Some(guard)) if receipt.committed() => (Some(guard), received),
            // A later ordinary exit must never turn a failed handoff into a cleanup.
            Ok(Some(_)) => return 1,
            Ok(None) => return desktop_error("The previous instance of Mem Reduct did not exit."),
            Err(error) => return desktop_error(format!("Cannot open the Mem Reduct instance mutex: {error}")),
        }
    } else { (initial_guard, None) };
    replace_host(Some(host));
    let started = with_host(|host| {
        host.initialize_desktop();
        if options.handoff_ticket.is_some() { Ok(()) } else { host.arm_timer(host.now_ms()) }
    });
    if let Some(Err(error)) = started {
        drop_host_with_cleanup(&log, "SetTimer failure");
        return desktop_error(error);
    }
    if options.elevated_handoff {
        let entry = with_host(|host| host.desktop.as_ref().map(|desktop| {
            handoff_entry(received.as_ref(), &cleanup_intent(desktop))
        })).flatten();
        if let Some(entry) = entry {
            run_manual_command(main_window, entry, None);
        }
    }
    let loop_result = g2_win_gui::run_desktop_message_loop(main_window, |hwnd| {
        g2_win_gui::is_window_visible(hwnd) && with_host(|host| {
            host.main_hwnd() == Some(hwnd) || host.settings_window.as_ref().map(Window::hwnd) == Some(hwnd)
        }).unwrap_or(false)
    });
    let failed = with_host(|host| host.timer_arm_failures != 0).unwrap_or(true);
    drop_host_with_cleanup(&log, "message loop returned");
    match loop_result {
        Ok(0) if failed => desktop_error("The Mem Reduct timer stopped."),
        Ok(code) => code,
        Err(error) => desktop_error(format!("Windows message loop: {error}")),
    }
}

fn smoke_write_target(path: &Path) -> Result<PathBuf, String> {
    let temp = fs::canonicalize(std::env::temp_dir())
        .map_err(|error| format!("cannot resolve TEMP: {error}"))?;
    let path = fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve smoke profile {}: {error}", path.display()))?;
    if path == temp || !path.starts_with(&temp) || !path.is_file() {
        return Err(format!(
            "--smoke-write-profile requires an existing profile copy under TEMP: {}",
            path.display()
        ));
    }
    Ok(path)
}

fn run_smoke(mut options: SmokeOptions) -> i32 {
    let origin = Instant::now();
    let log_path = options
        .log
        .clone()
        .unwrap_or_else(|| {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            std::env::temp_dir().join(format!("memreduct-rs-gui-smoke-{}-{stamp}.log", std::process::id()))
        });
    if let Some(profile) = options.profile.as_mut() {
        if options.write_profile {
            match smoke_write_target(profile) {
                Ok(path) => *profile = path,
                Err(error) => {
                    eprintln!("{error}");
                    return 2;
                }
            }
        }
        if *profile == log_path
            || fs::canonicalize(&log_path)
                .is_ok_and(|log| fs::canonicalize(profile).is_ok_and(|profile| profile == log))
        {
            eprintln!("--log and --smoke-profile must point to separate files");
            return 2;
        }
    }
    let log = match Logger::smoke(&log_path, origin) {
        Ok(log) => log,
        Err(error) => {
            let _ = writeln!(win::ConsoleStream::stderr(), "cannot create smoke log {}: {error}", log_path.display());
            return 2;
        }
    };
    log.line(&format!(
        "memreduct-rs-gui {} G2.0 smoke start (duration={} ms, pid={}, log={})",
        crate::VERSION,
        options.duration_ms,
        std::process::id(),
        log_path.display()
    ));
    let smoke_lock = match std::env::var("MEMREDUCT_RS_SMOKE_LOCK")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "local" => SmokeLockMode::Local,
        "local-busy" | "busy" => SmokeLockMode::LocalBusy,
        _ => SmokeLockMode::None,
    };
    let drop_job_done = matches!(
        std::env::var("MEMREDUCT_RS_SMOKE_DROP_JOB_DONE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    if drop_job_done {
        log.line(
            "smoke: MEMREDUCT_RS_SMOKE_DROP_JOB_DONE=1 suppresses WM_APP_JOB_DONE; \
             the UI timer must poll the worker outcome slot",
        );
    }
    let mut smoke_busy_guard = None;
    match smoke_lock {
        SmokeLockMode::Local => log.line(
            "smoke lock: Local mode (MEMREDUCT_RS_SMOKE_LOCK=local); the worker exercises \
             g2_lock on Local\\MemReduct.RsDev.Smoke.<pid>.* names; no Global object and no UAC",
        ),
        SmokeLockMode::LocalBusy => {
            let (mutex_name, event_name) = g2_lock::smoke_local_names();
            match g2_lock::try_acquire_smoke_local(&mutex_name, &event_name) {
                Ok(AcquireOutcome::Acquired(guard)) | Ok(AcquireOutcome::Abandoned(guard)) => {
                    log.line(&format!(
                        "smoke lock: LocalBusy pre-acquired {mutex_name} on the UI thread; the \
                         worker must report NotStarted(LockBusy)"
                    ));
                    smoke_busy_guard = Some(guard);
                }
                other => {
                    log.line(&format!(
                        "smoke lock: LocalBusy pre-acquire failed: {other:?}; cannot exercise Busy"
                    ));
                    log.line("SMOKE_RESULT ok=false exit=1");
                    return 1;
                }
            }
        }
        SmokeLockMode::None => {}
    }
    let statistics_scope = if options.write_profile {
        "explicit --smoke-write-profile opt-in for the supplied --smoke-profile; ONLY an accepted \
         full-success FakeBackend report writes StatisticLastReduct"
    } else {
        "statistics read-only; no statistics writes"
    };
    if options.auto {
        log.line(
            "mode: --smoke-auto (auto path ONLY in this self-exiting smoke; elevation gate \
             SIMULATED; no real cleanup or UAC)",
        );
        log.line(&format!(
            "scope: hidden top-level window + tray menu/tooltip + TrayAutoOn timer + simulated \
             elevated threshold auto selection of one FakeBackend job; no manual WM_COMMAND; \
             settings read-only (optional explicit profile); {statistics_scope}"
        ));
    } else {
        log.line(&format!(
            "scope: hidden top-level window + tray menu/tooltip + one adaptive timer + FakeBackend \
             worker; no real cleanup, no UAC, no auto mode, no settings writes; {statistics_scope}"
        ));
    }

    let mut host = match Host::new(origin, HostMode::Smoke(&options), log.clone()) {
        Ok(host) => host,
        Err(error) => {
            log.line(&format!("startup failed: {error}"));
            log.line("SMOKE_RESULT ok=false exit=1");
            return 1;
        }
    };
    host.smoke_lock = smoke_lock;
    host.drop_job_done = drop_job_done;
    replace_host(Some(host));

    // on_start() queued Refresh(Start): next_delay_ms is 50 ms, so the first
    // WM_TIMER arrives through the real message loop and the real timer.
    match with_host(|host| host.arm_timer(host.now_ms())) {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            log.line(&format!("startup failed: {error}"));
            drop_host_with_cleanup(&log, "SetTimer failure");
            log.line("SMOKE_RESULT ok=false exit=1");
            return 1;
        }
        None => {
            log.line("startup failed: host state missing while arming the timer");
            log.line("SMOKE_RESULT ok=false exit=1");
            return 1;
        }
    }

    if options.auto {
        log.line(
            "smoke-auto: no WM_COMMAND 165 is posted; the Refresh(Start) cycle's auto evaluation \
             selects the only FakeBackend job (elevation gate SIMULATED)",
        );
    } else {
        // Drive exactly the WM_COMMAND a real menu selection would post. The menu
        // is not opened in smoke mode (TrackPopupMenu would block waiting for input).
        match with_host(|host| {
            host.post_command(TrayCommand::Clean).map(|()| {
                if let Some(smoke) = host.smoke.as_mut() {
                    smoke.clean_post_ok = true;
                }
            })
        }) {
            Some(Ok(())) => log.line(
                "smoke: posted WM_COMMAND id=165 (TrayCommand::Clean), the same path as the tray menu",
            ),
            Some(Err(error)) => {
                log.line(&format!("smoke: could not post the clean command: {error}"))
            }
            None => log.line("smoke: could not post the clean command: host state missing"),
        }
    }

    let loop_result = g2_win_gui::run_message_loop();
    let mut host = replace_host(None);
    if let Some(host) = host.as_mut() {
        host.ensure_stopped("message loop returned");
    }
    let (loop_ok, loop_detail) = match loop_result {
        Ok(code) => (code == 0, format!("run_message_loop=Ok({code})")),
        Err(error) => (false, format!("run_message_loop=Err({error})")),
    };
    log.line(&format!("smoke: {loop_detail}"));

    let (mut ok, summary) = match host.as_ref() {
        Some(host) => host.smoke_verdict(),
        None => (false, "host state missing".to_owned()),
    };
    let (auto_ok, auto_summary) = if options.auto {
        match host.as_ref() {
            Some(host) => host.auto_verdict(),
            None => (false, "host state missing".to_owned()),
        }
    } else {
        (true, String::new())
    };
    ok = ok && loop_ok && (!options.auto || auto_ok);

    // Window first, then class: Window::drop calls DestroyWindow, which runs
    // WM_DESTROY (posting WM_QUIT to the already-returned loop is harmless).
    drop(host);
    // Release the busy-test Local lock (if any) only after the host/worker are
    // gone; in production this guard would be the worker's Global lock.
    drop(smoke_busy_guard);
    log.line("smoke: window/class dropped (DestroyWindow + UnregisterClassW)");

    let exit_code = if ok { 0 } else { 1 };
    if options.auto {
        log.line(&format!(
            "SMOKE_RESULT auto_ok={auto_ok} ok={ok} exit={exit_code} {summary} | {auto_summary}"
        ));
    } else {
        log.line(&format!("SMOKE_RESULT ok={ok} exit={exit_code} {summary}"));
    }
    log.line(&format!("log: {}", log_path.display()));
    exit_code
}

/// Used only when startup fails after the host was installed in TLS: take the
/// host out, stop its resources (tray/timer) and drop it so an early failure
/// cannot leave a tray icon behind.
fn drop_host_with_cleanup(log: &Logger, reason: &str) {
    let mut host = replace_host(None);
    if let Some(host) = host.as_mut() {
        host.ensure_stopped(reason);
    }
    drop(host);
    log.line("cleanup: host state dropped");
}

// ---------------------------------------------------------------------------
// Unit tests (headless: no window, tray or message loop is created)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g2_coordinator::JobSource;
    use crate::status::{AutoDecision, AutoScheduler, Triggers};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_PROFILE: AtomicU64 = AtomicU64::new(0);

    struct TempProfile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempProfile {
        fn new(contents: &[u8]) -> Self {
            let serial = NEXT_TEMP_PROFILE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "memreduct-g2-store-wire-test-{}-{serial}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp profile dir");
            let path = dir.join("profile.ini");
            std::fs::write(&path, contents).expect("write temp profile");
            Self { dir, path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempProfile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn silent_desktop_skips_formatting_while_smoke_keeps_its_log() {
        struct CountDisplay(Cell<usize>);
        impl std::fmt::Display for CountDisplay {
            fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.set(self.0.get() + 1);
                out.write_str("Idle")
            }
        }
        let value = CountDisplay(Cell::new(0));
        let desktop = Logger::silent(Instant::now());
        for _ in 0..120 {
            desktop.line_args(format_args!("auto: {value}"));
        }
        assert_eq!(value.0.get(), 0);

        let folder = TempProfile::new(b"");
        let path = folder.dir.join("smoke.log");
        let smoke = Logger::smoke(&path, Instant::now()).unwrap();
        smoke.inner.as_ref().unwrap().lock().unwrap().stdout = false;
        smoke.line_args(format_args!("auto: {value}"));
        smoke.clone().line("second line");
        assert_eq!(value.0.get(), 1);
        let log = std::fs::read_to_string(path).unwrap();
        let messages: Vec<_> = log.lines().map(|line| line.split_once("ms] ").unwrap().1).collect();
        assert_eq!(messages, ["auto: Idle", "second line"]);
    }

    fn report_with(
        completed: bool,
        succeeded: u32,
        failed: u32,
        skipped: u32,
        regions: u32,
    ) -> CleanReport {
        CleanReport {
            requested_mask: 0,
            effective_mask: 0,
            regions: Vec::new(),
            region_count: regions,
            succeeded_count: succeeded,
            failed_count: failed,
            skipped_count: skipped,
            bytes_before: None,
            bytes_after: None,
            bytes_released: None,
            memory_before: None,
            memory_after: None,
            privileges_status: 0,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0,
            elevation_required: false,
            completed,
            stats_updated: false,
        }
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn desktop_cleanup_result_separates_counts_change_and_start_refusal() {
        let catalog = LocaleCatalog::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/memreduct.lng")).unwrap();
        let mut report = report_with(true, 1, 0, 0, 1);
        report.set_test_used_memory(Some(12 << 20), Some(0));
        for (language, expected) in [
            ("Русский", "Выполнено 1 из 1\r\nДоступная RAM +12,0 МиБ"),
            ("Türkçe", "Completed 1 of 1\r\nAvailable RAM +12.0 MiB"),
            ("العربية", "Completed 1 of 1\r\nAvailable RAM +12.0 MiB"),
        ] {
            let labels = catalog.select(Some(language));
            let complete = desktop_cleanup_result(&labels, Some(&report), None);
            assert!(!complete.warning);
            assert_eq!(complete.summary, expected);
            let denied = desktop_cleanup_result(&labels, None, Some(StartFailure::NotElevated));
            assert!(denied.warning);
            assert_eq!(denied.summary, labels.text(ids::IDS_STATUS_NOPRIVILEGES));
        }
    }

    #[test]
    fn desktop_cleanup_result_distinguishes_zero_unknown_and_failure() {
        let labels = Labels::english();
        let mut report = report_with(true, 1, 0, 0, 1);
        let missing = desktop_cleanup_result(&labels, Some(&report), None);
        assert!(!missing.warning && missing.summary.contains("unavailable"));
        report.set_test_used_memory(Some(0), Some(0));
        let unchanged = desktop_cleanup_result(&labels, Some(&report), None);
        assert!(!unchanged.warning && unchanged.summary.ends_with("Available RAM unchanged"));
        report.record_privilege_restore(0xC000_0022);
        let failure = desktop_cleanup_result(&labels, Some(&report), None);
        assert!(failure.warning && failure.details.contains("0xC0000022"));
        assert!(failure.summary.contains("Restart"));
        let busy = desktop_cleanup_result(&labels, None, Some(StartFailure::LockBusy));
        assert!(busy.warning && busy.summary.contains("busy"));
    }

    #[test]
    fn failed_writes_keep_the_measurement_and_report_both_errors_without_leaking_paths_in_the_tray() {
        let mut report = report_with(true, 1, 0, 0, 1);
        report.set_test_used_memory(Some(0), Some(1 << 20));
        let russian = LocaleCatalog::parse("[Русский]\n017=Очистить\n").select(Some("ru"));
        for (labels, warning, change) in [
            (Labels::english(), "Save failed", "−1.0 MiB"),
            (russian, "Сбой записи", "−1,0 МиБ"),
        ] {
            let mut result = desktop_cleanup_result(&labels, Some(&report), None);
            let summary = result.summary.clone();
            assert!(!result.save_failed);
            assert_eq!(result.details_label(&labels), PreviewText::Details.get(&labels));
            assert_eq!(result.notification_text(&labels), summary);
            result_save_error(&mut result, &labels, PreviewText::CleanupHistoryWriteFailed, "temp.ini");
            result_save_error(&mut result, &labels, PreviewText::CleanupLogWriteFailed, "temp.log");
            assert!(result.warning && result.save_failed);
            assert_eq!(result.summary, summary);
            assert_eq!(result.summary.lines().count(), 2);
            assert_eq!(result.details_label(&labels), warning);
            let balloon = result.notification_text(&labels);
            assert_eq!(balloon.matches(warning).count(), 1);
            assert!(balloon.contains(change) && !balloon.contains("temp."));
            assert!(result.details.contains("temp.ini") && result.details.contains("temp.log"));
        }
    }

    #[test]
    fn desktop_cleanup_log_groups_the_result_and_preserves_privilege_codes() {
        let original = b"[memreduct]\r\nReductMask2=0xff\r\n";
        let profile = TempProfile::new(original);
        let labels = Labels::english();
        let plan = CleanupRequest::new(mask::FULL, CleanupSource::Manual).plan();
        let mut report = crate::plan::execute(&plan, &mut crate::plan::FakeBackend::mixed());
        report.set_test_used_memory(Some(0), Some(4096));
        report.privileges_status = win::STATUS_NOT_ALL_ASSIGNED as u32;
        report.record_privilege_restore(crate::plan::STATUS_UNSUCCESSFUL);
        let mut result = desktop_cleanup_result(&labels, Some(&report), None);
        result_save_error(&mut result, &labels, PreviewText::CleanupHistoryWriteFailed, "private-path.ini");
        append_desktop_cleanup_log(profile.path(), &result.notification_text(&labels), Some(&report)).unwrap();

        // A missing privilege guard is different from a successful restore.
        let mut next = report_with(true, 1, 0, 0, 1);
        for restore in [None, Some(0)] {
            next.privileges_restore_status = restore;
            let result = desktop_cleanup_result(&labels, Some(&next), None);
            append_desktop_cleanup_log(profile.path(), &result.summary, Some(&next)).unwrap();
        }
        let data = std::fs::read_to_string(profile.path().with_extension("cleanup.log")).unwrap();
        let headings: Vec<_> = data.lines().filter(|line| !line.starts_with("  ")).collect();
        assert_eq!(headings.len(), 3);
        assert!(headings[0].ends_with("Restart Mem Reduct. · 4/8 · Available RAM −4.0 KiB · Save failed"));
        assert!(data.contains("  operations: succeeded=4 skipped=2 failed=2\r\n"));
        assert!(data.contains("  privileges: enable=0x00000107 restore=0xC0000001\r\n"));
        assert!(data.contains("  privileges: enable=0x00000000 restore=n/a\r\n"));
        assert!(data.contains("  privileges: enable=0x00000000 restore=0x00000000\r\n"));
        assert!(data.contains("  modifiedFileCache: attempted=true status=0xC0000022"));
        assert!(!data.contains("private-path"));
        assert_eq!(std::fs::read(profile.path()).unwrap(), original);
    }

    #[test]
    fn clean_command_accepts_only_the_menu_or_a_click_from_the_real_button() {
        let button = Hwnd::from_raw(0x1234usize as _);
        let clean = TrayCommand::Clean.id() as Wparam;
        assert!(is_clean_command(clean, 0, None));
        assert!(is_clean_command(clean, 0, Some(button)));
        assert!(is_clean_command(clean, 0x1234, Some(button)));
        assert!(!is_clean_command(clean, 0x5678, Some(button)));
        assert!(!is_clean_command(clean, 0x1234, None));
        assert!(!is_clean_command(clean | (1 << 16), 0x1234, Some(button)));
        assert!(!is_clean_command(ELEVATE_CLEAN_COMMAND as Wparam, 0, Some(button)));
    }

    #[test]
    fn standard_token_button_only_accepts_a_click_from_the_actual_control() {
        let button = Hwnd::from_raw(0x5678usize as _);
        let id = ELEVATE_CLEAN_COMMAND as Wparam;
        assert!(is_elevate_click(id, 0x5678, Some(button)));
        assert!(!is_elevate_click(id, 0x5678, None));
        assert!(!is_elevate_click(id, 0, Some(button)));
        assert!(!is_elevate_click(id, 0xbeef, Some(button)));
        assert!(!is_elevate_click(id | (1 << 16), 0x5678, Some(button)));
        assert!(!is_elevate_click(VIEW_PLAN_COMMAND as Wparam, 0, Some(button)));
        assert!(!is_clean_command(VIEW_PLAN_COMMAND as Wparam, 0, Some(button)));
    }

    #[test]
    fn default_manual_action_goes_straight_to_windows_or_the_worker() {
        let settings = G2Settings::default();
        assert!(!settings.is_show_reduct_confirmation && !settings.balloon_clean_results);
        let plan = manual_request(&settings, None).plan();
        assert_eq!(plan.effective_mask, mask::DEFAULT);
        for (elevated, route) in [(false, ManualRoute::Elevate), (true, ManualRoute::Start)] {
            assert_eq!(manual_route(elevated, ManualEntry::Normal, false, &plan), route);
            assert_eq!(manual_route(elevated, ManualEntry::Normal, true, &plan), ManualRoute::Confirm);
        }
    }

    #[test]
    fn manual_masks_and_split_actions_never_silently_substitute_or_run_freeze_regions() {
        for raw in 0..=0x1ff {
            let settings = G2Settings { reduct_mask: raw, ..G2Settings::default() };
            let plan = manual_request(&settings, None).plan();
            let warn = raw == 0 || raw > 0xff || raw & mask::FREEZES != 0;
            for elevated in [false, true] {
                let route = if warn { ManualRoute::Confirm }
                    else if elevated { ManualRoute::Start } else { ManualRoute::Elevate };
                assert_eq!(manual_route(elevated, ManualEntry::Normal, false, &plan), route, "{raw:#x}");
                assert_eq!(manual_route(elevated, ManualEntry::Normal, true, &plan), ManualRoute::Confirm);
            }
        }
        let profile = G2Settings { reduct_mask: 0xff, ..G2Settings::default() };
        for region in mask::Region::ORDER {
            let plan = manual_request(&profile, Some(region)).plan();
            let warn = region.bit() & mask::FREEZES != 0;
            assert_eq!(manual_route(true, ManualEntry::Normal, false, &plan) == ManualRoute::Confirm, warn);
        }
    }

    #[test]
    fn handoff_consent_is_bound_to_profile_mask_confirmation_and_portability() {
        use g2_desktop::HandoffIntent;
        let path = Path::new(r"C:\Temp\Профиль.ini");
        for (raw, ask) in [(mask::DEFAULT, false), (mask::FREEZES, false), (1, true), (0x100, false)] {
            let plan = manual_request(&G2Settings { reduct_mask: raw, ..G2Settings::default() }, None).plan();
            let request = HandoffIntent::new(path, raw, ask, true);
            let fresh = HandoffIntent::new(path, raw, ask, true);
            let verified = handoff_entry(Some(&request), &fresh);
            assert_eq!(verified, ManualEntry::VerifiedHandoff);
            assert_eq!(manual_route(true, verified, ask, &plan), ManualRoute::Start);
            assert_ne!(manual_route(false, verified, ask, &plan), ManualRoute::Start);
            for changed in [
                None,
                Some(HandoffIntent::new(path, raw ^ 1, ask, true)),
                Some(HandoffIntent::new(path, raw, !ask, true)),
                Some(HandoffIntent::new(path, raw, ask, false)),
                Some(HandoffIntent::new(Path::new("other.ini"), raw, ask, true)),
            ] {
                let entry = handoff_entry(changed.as_ref(), &fresh);
                assert_eq!(entry, ManualEntry::RecheckHandoff);
                assert_eq!(manual_route(true, entry, ask, &plan), ManualRoute::Confirm);
            }
        }
    }

    #[test]
    fn internal_handoff_switches_cannot_be_combined_with_other_launch_modes() {
        let flag = g2_desktop::ELEVATED_HANDOFF_ARG;
        for arg in ["--enable-preview-auto", "--import-profile", "--import-ansi-profile",
            "--start-minimized", "--smoke", flag, "--handoff-intent=", "--handoff-intent=bad"] {
            let mut args = vec![flag, arg];
            if arg.contains("import") { args.push("ignored.ini"); }
            assert!(matches!(parse_args(args), CliAction::Error(_)), "{arg}");
        }
        assert!(matches!(parse_args([flag]), CliAction::Desktop(
            DesktopOptions { elevated_handoff: true, handoff_ticket: None, .. }
        )));
    }

    #[test]
    fn desktop_status_retranslates_live_hints_but_keeps_reported_results() {
        let catalog = LocaleCatalog::parse("[Русский]\n017=Очистить память\n[Türkçe]\n017=Temizle\n");
        let english = Labels::english();
        let russian = catalog.select(Some("ru"));
        let turkish = catalog.select(Some("Türkçe"));
        let hint = DesktopStatus::Hint(PreviewText::ElevationHint);
        assert_eq!(hint.text(&english, false, false, None), "Windows will ask for permission to clean memory.");
        assert_eq!(hint.text(&russian, false, false, Some("hotkey")), "При запуске очистки Windows запросит разрешение.");
        let empty = DesktopStatus::Message(String::new());
        assert_eq!(empty.text(&russian, false, false, None), hint.text(&russian, false, false, None));
        assert_eq!(empty.text(&russian, false, false, Some("hotkey")), "hotkey");
        assert_eq!(empty.text(&russian, false, true, None), "");
        let previous = "Completed 1 of 1\r\nAvailable RAM +12.0 MiB";
        let status = DesktopStatus::Message(previous.to_owned());
        for (labels, progress) in [
            (&english, "Cleaning memory…"), (&russian, "Очистка памяти…"), (&turkish, "Cleaning memory…"),
        ] {
            assert_eq!(status.text(labels, true, true, None), progress);
            assert_eq!(status.text(labels, false, true, Some("hotkey")), previous);
        }
    }

    #[test]
    fn desktop_notices_keep_the_last_result_until_the_next_completion() {
        let labels = Labels::english();
        let mut status = DesktopStatus::Message(String::new());
        status.set_message("Cannot open settings".to_owned(), true);
        assert_eq!(status.text(&labels, false, true, None), "Cannot open settings");
        assert!(status.visible_result(false).is_none());

        let mut report = report_with(true, 1, 0, 0, 1);
        report.set_test_used_memory(Some(12 << 20), Some(0));
        let mut first = desktop_cleanup_result(&labels, Some(&report), None);
        result_save_error(&mut first, &labels, PreviewText::CleanupLogWriteFailed, "temp.log");
        status = DesktopStatus::completed(first.clone());
        for error in ["Cannot open Task Manager", "Cannot open website", "Cannot save tray settings"] {
            status.set_message(error.to_owned(), true);
            assert_eq!(status.text(&labels, false, true, None), error);
            assert_eq!(status.visible_result(false), Some(&first));
            assert_eq!(status.visible_result(false).unwrap().details_label(&labels), "Save failed");
        }
        assert_eq!(status.text(&labels, true, true, None), PreviewText::Cleaning.get(&labels));
        assert!(status.visible_result(true).is_none());
        assert_eq!(status.visible_result(false), Some(&first));

        report.set_test_used_memory(Some(0), Some(0));
        let next = desktop_cleanup_result(&labels, Some(&report), None);
        status = DesktopStatus::completed(next.clone());
        assert_eq!(status.text(&labels, false, true, None), next.summary);
        assert_eq!(status.visible_result(false), Some(&next));
    }

    #[test]
    fn blocked_cleanup_keeps_the_restart_instruction_and_restore_details_after_an_error() {
        let mut report = report_with(true, 1, 0, 0, 1);
        report.record_privilege_restore(0xC000_0022);
        let russian = LocaleCatalog::parse("[Русский]\n017=Очистить\n").select(Some("ru"));
        for (labels, prompt) in [
            (Labels::english(), "Privileges not restored. Restart Mem Reduct."),
            (russian, "Права не восстановлены. Перезапустите утилиту."),
        ] {
            let result = desktop_cleanup_result(&labels, Some(&report), None);
            let mut status = DesktopStatus::completed(result.clone());
            for error in ["Task Manager", "Website"] {
                status.set_message(error.to_owned(), false);
                let restart = PreviewText::RestartCleanup.get(&labels);
                assert_eq!(status.text(&labels, false, true, None), format!("{prompt}\r\n{error}"));
                let previous = status.visible_result(false).unwrap();
                assert_eq!(previous, &result);
                assert!(previous.details.contains("0xC0000022") && previous.details.contains(restart));
            }
            status.set_message(String::new(), false);
            assert_eq!(status.text(&labels, false, true, None), result.summary);
        }
    }

    #[test]
    fn desktop_cleanup_errors_keep_counts_status_and_start_reason_in_each_locale() {
        let catalog = LocaleCatalog::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/memreduct.lng")).unwrap();
        let russian = catalog.select(Some("Russian"));
        let mut partial = report_with(true, 3, 1, 2, 6);
        partial.first_error = 0xC000_0022;
        partial.set_test_used_memory(Some(1 << 20), Some(0));
        let result = desktop_cleanup_result(&russian, Some(&partial), None);
        assert!(result.warning && result.details.contains("0xC0000022"));
        assert_eq!(result.summary, "Выполнено 3 из 6 · пропущено 2 · ошибок 1\r\nДоступная RAM +1,0 МиБ");
        assert_eq!(desktop_cleanup_result(&russian, None, Some(StartFailure::LockBusy)).summary,
            "Другой процесс уже очищает память.");
        for (reason, detail) in [
            (StartFailure::LockBusy, "Другой процесс"),
            (StartFailure::NotElevated, "права администратора"),
            (StartFailure::ThreadStart, "рабочий поток"),
            (StartFailure::Other, "блокировку очистки"),
        ] {
            for auto in [true, false] {
                let message = desktop_worker_start_failure(&russian, auto, reason);
                assert!(message.contains(detail) && message.contains("автоочистку") == auto, "{message}");
            }
        }
        for language in ["English", "Türkçe", "missing"] {
            let labels = catalog.select(Some(language));
            let result = desktop_cleanup_result(&labels, Some(&partial), None);
            assert!(result.warning && result.details.contains("0xC0000022"));
            assert_eq!(result.summary, "Completed 3 of 6 · 2 skipped · 1 failed\r\nAvailable RAM +1.0 MiB");
            assert_eq!(desktop_cleanup_result(&labels, None, Some(StartFailure::LockBusy)).summary,
                "Cleanup is busy in another process.");
            assert_eq!(desktop_cleanup_result(&labels, None, Some(StartFailure::Other)).summary,
                "Cleanup could not start. Check the Windows token and cleanup lock.");
            assert_eq!(desktop_worker_start_failure(&labels, true, StartFailure::ThreadStart),
                "Cannot start automatic cleanup: ThreadStart");
        }
    }

    #[test]
    fn taskbar_update_confirms_an_existing_icon_or_fails_after_one_modify() {
        use NotifyIconAction::{Add, Modify};
        for (change, succeeds, expected) in [
            (TrayChange::Add, Some(Add), &[Add][..]),
            (TrayChange::Add, Some(Modify), &[Add, Modify][..]),
            (TrayChange::Add, None, &[Add, Modify][..]),
            (TrayChange::Modify, None, &[Modify][..]),
        ] {
            let mut calls = Vec::new();
            let accepted = send_tray_update(change, |action| {
                calls.push(action);
                Some(action) == succeeds
            });
            assert_eq!(calls, expected);
            assert_eq!(accepted, succeeds);
        }
    }

    #[test]
    fn taskbar_broadcast_survives_nested_dispatch_and_a_dropped_wakeup() {
        let hwnd = Hwnd::from_raw(1usize as _);
        let message = 0xc123;
        TASKBAR_TARGET.set(Some((hwnd, message)));
        assert!(!queue_tray_restore(Hwnd::null(), message, || unreachable!()));
        assert!(!queue_tray_restore(hwnd, message + 1, || unreachable!()));
        assert!(!TRAY_RESTORE_PENDING.get());

        HOST.with(|host| {
            let _guard = host.borrow_mut();
            assert!(queue_tray_restore(hwnd, message, || {
                // A nested message pump cannot enter a busy host.
                assert_eq!(window_proc(hwnd, WM_APP_RESTORE_TRAY, 0, 0), 0);
            }));
            assert!(queue_tray_restore(hwnd, message, || unreachable!("no repost loop")));
        });
        assert!(TRAY_RESTORE_PENDING.replace(false), "timer can still consume the request");
        assert!(!TRAY_RESTORE_PENDING.replace(false));
        assert!(queue_tray_restore(hwnd, message, || {})); // simulate PostMessage failure
        assert!(TRAY_RESTORE_PENDING.get());
        replace_host(None);
        assert!(!TRAY_RESTORE_PENDING.get());
        assert!(!queue_tray_restore(hwnd, message, || unreachable!()));
    }

    #[test]
    fn cleanup_dropdown_routes_each_c_command_once_without_editing_the_profile() {
        let original = b"[memreduct]\r\nReductMask2=0x11B\r\nIsAllowStandbyListCleanup=0\r\nUnknown=keep\r\n";
        let profile = TempProfile::new(original);
        let loaded = g2_config::load_settings(&ProfileEnvironment {
            explicit: Some(profile.path().to_owned()), ..ProfileEnvironment::default()
        });
        assert!(loaded.profile_loaded());
        let settings = loaded.settings;
        assert_eq!(settings.reduct_mask, 0x11B);
        let windows = Some(win::WindowsVersion { major: 10, minor: 0, build: 22621 });
        let menu = build_cleanup_dropdown(&Labels::english(), windows).unwrap();
        assert_eq!(menu.item_state_at(&[0]), Some((CLEAN_ONCE_HEADING, false, false)));
        let request = |auto, only| desktop_cleanup_request(
            settings.reduct_mask, settings.allow_standby_list_cleanup, auto, only,
        );
        for (index, bit) in [0x01, 0x02, 0x80, 0x10, 0x08, 0x04, 0x40, 0x20].into_iter().enumerate() {
            let id = 180 + index as u32;
            assert_eq!(menu.item_state_at(&[index as i32 + 2]), Some((id, false, true)));
            assert_eq!(TraySetting::from_command(id), None);
            let region = cleanup_menu_entry(id).unwrap().region;
            assert_eq!(region.bit(), bit);
            let mut backend = FakeBackend::all_success();
            let mut coordinator = Coordinator::new(AutoPolicy::default());
            let started = coordinator.request_manual(1_000, &mut |job: &ActiveJob| {
                let selected = request(job.is_auto(), Some(region));
                assert_eq!(selected.source, CleanupSource::Cmdline);
                let report = plan::execute(&selected.plan(), &mut backend);
                assert!(report.is_success());
                assert_eq!(report.effective_mask, bit);
                Ok(())
            });
            assert!(matches!(started, ManualRequestResult::Started { .. }));
            assert_eq!(backend.calls(), &[region]);
            assert_eq!(request(false, None).plan().effective_mask, 0x1B);
            assert_eq!(request(true, Some(region)).plan().effective_mask, 0x03);
            assert_eq!(fs::read(profile.path()).unwrap(), original);
        }
        assert_eq!(menu.item_state_at(&[10]), None);
        for id in [0, 165, 172, 179, 188, u32::MAX] {
            assert!(cleanup_menu_entry(id).is_none());
        }
        let old_os = build_cleanup_dropdown(&Labels::english(), None).unwrap();
        assert_eq!(old_os.item_state_at(&[8]), Some((186, false, false)));
        assert_eq!(old_os.item_state_at(&[9]), Some((187, false, false)));
    }

    #[test]
    fn progress_uses_the_current_operation_without_simulating_a_percentage() {
        let step = OperationProgress { step: 3, count: 6, region: mask::Region::ModifiedFileCache, since_ms: 1000 };
        let labels = Labels::english();
        let start = step.caption(&labels, 999);
        assert!(start.starts_with("3 / 6") && !start.contains("Waiting"));
        assert!(step.caption(&labels, 3100).ends_with("Waiting for Windows · 2 s"));
    }

    #[test]
    fn tray_menu_native_order_and_medium_item_states() {
        assert_eq!(Labels::english().threshold_label(ids::IDS_TRAY_POPUP_2), "Clean at or above");
        let settings = G2Settings { reduct_mask: mask::DEFAULT, autoreduct_enable: true, ..G2Settings::default() };
        let menu = build_desktop_tray_menu(&Labels::english(), &settings, false, None, RuleMode::Normal, true).unwrap();
        let locked = build_desktop_tray_menu(&Labels::english(), &settings, true, None, RuleMode::Paused, false).unwrap();
        assert_eq!(locked.item_state_at(&[2]), Some((TrayCommand::Clean.id(), false, false)));
        assert_eq!(locked.item_state_at(&[7]), Some((TRAY_OBSERVE, false, false)));
        assert_eq!(locked.item_state_at(&[8]), Some((TRAY_PAUSE, true, true)));
        let top_level_items = [(0, 164), (2, 165), (7, TRAY_OBSERVE), (8, TRAY_PAUSE), (10, 168), (12, 169), (13, 170), (15, 171)];
        for (index, id) in top_level_items {
            assert_eq!(menu.item_state_at(&[index]), Some((id, false, true)));
        }
        assert_eq!(menu.item_state_at(&[16]), None);
        for (position, (id, checked)) in [
            (172, true), (173, true), (174, true), (177, true),
            (176, false), (175, false), (178, true), (179, true),
        ].into_iter().enumerate() {
            assert_eq!(menu.item_state_at(&[4, position as i32]), Some((id, checked, false)));
        }
        assert_eq!(menu.item_state_at(&[4, 8]), None);
        assert_eq!(menu.item_state_at(&[5, 0]), Some((166, false, true)));
        assert_eq!(menu.item_state_at(&[5, 12]), Some((2090, true, false)));
        assert_eq!(menu.item_state_at(&[6, 0]), Some((167, true, true)));
        assert_eq!(menu.item_state_at(&[6, 6]), Some((3030, false, false)));
    }

    #[test]
    fn tray_menu_presets_keep_edge_values_and_commands_are_distinct() {
        assert_eq!(tray_presets(90, 99), vec![10, 20, 30, 40, 50, 60, 70, 80, 88, 89, 90, 91, 92]);
        assert_eq!(tray_presets(100, 99), vec![10, 20, 30, 40, 50, 60, 70, 80, 98, 99, 100]);
        assert_eq!(tray_presets(0, 99), vec![0, 10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(tray_presets(1, 1440), vec![1, 10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(tray_presets(1440, 1440), vec![10, 20, 30, 40, 50, 60, 70, 80, 1438, 1439, 1440]);
        assert_eq!(TraySetting::from_command(2100), Some(TraySetting::Threshold(Some(100))));
        assert_eq!(TraySetting::from_command(4440), Some(TraySetting::Interval(Some(1440))));
        for command in [0, 152, 163, 164, 165, 169, 170, 171, 2101, 3000, 4441] {
            assert_eq!(TraySetting::from_command(command), None);
        }
    }

    #[test]
    fn tray_menu_edits_gate_medium_and_warn_only_when_enabling_freeze_regions() {
        let current = G2Settings { reduct_mask: 0x100 | mask::DEFAULT, ..G2Settings::default() };
        let windows8 = Some(win::WindowsVersion { major: 6, minor: 2, build: 0 });
        for entry in &TRAY_REGIONS {
            let edit = TraySetting::Region(entry.region);
            assert!(!edit.enabled(false, windows8));
            let requires_newer = matches!(entry.region, mask::Region::RegistryCache | mask::Region::CombineMemoryLists);
            assert_eq!(edit.enabled(true, windows8), !requires_newer);
            let freezes = entry.region.bit() & mask::FREEZES != 0;
            assert_eq!(edit.requires_warning(&current), freezes);
            let changed = edit.edited(&current).unwrap();
            assert_eq!(changed.reduct_mask, current.reduct_mask ^ entry.region.bit());
            assert!(!edit.requires_warning(&changed));
        }
        for edit in [TraySetting::Threshold(Some(95)), TraySetting::Interval(Some(1440))] {
            assert!(!edit.enabled(false, None));
            assert!(edit.enabled(true, None));
            assert!(!edit.requires_warning(&current));
        }
        let only_working_set = G2Settings { reduct_mask: mask::WORKING_SET, ..current };
        assert!(TraySetting::Region(mask::Region::WorkingSet).edited(&only_working_set).is_err());
    }

    #[test]
    fn tray_menu_persists_only_selected_values_and_disable_is_idempotent() {
        let original = "[memreduct]\r\nAutoreductEnable=1\r\nAutoreductValue=94\r\nAutoreductIntervalValue=30\r\nUnknown=retained\r\n";
        let profile = TempProfile::new(original.as_bytes());
        let current = G2Settings { autoreduct_enable: true, autoreduct_value: 94, ..G2Settings::default() };
        let disable = TraySetting::Threshold(None);
        assert!(disable.enabled(false, None));
        let disabled = disable.edited(&current).unwrap();
        assert_eq!(disabled.autoreduct_value, 94);
        assert!(!disabled.autoreduct_enable);
        persist_desktop_settings(profile.path(), &current, &disabled).unwrap();
        let content = fs::read_to_string(profile.path()).unwrap();
        assert_eq!(content, original.replace("AutoreductEnable=1", "AutoreductEnable=0"));
        let disabled_again = disable.edited(&disabled).unwrap();
        assert_eq!(disabled, disabled_again);
        assert!(persist_desktop_settings(&profile.path().join("unwritable"), &disabled, &disabled_again).is_ok());

        let interval = TraySetting::Interval(Some(60)).edited(&disabled).unwrap();
        assert_eq!(g2_settings_ui::changes(&disabled, &interval), vec![
            ("AutoreductIntervalEnable", "1".to_owned()),
            ("AutoreductIntervalValue", "60".to_owned()),
        ]);
        assert!(persist_desktop_settings(&profile.path().join("unwritable"), &disabled, &interval).is_err());
        assert_eq!(fs::read_to_string(profile.path()).unwrap(), content);
        persist_desktop_settings(profile.path(), &disabled, &interval).unwrap();
        let interval_disabled = TraySetting::Interval(None).edited(&interval).unwrap();
        assert!(!interval_disabled.autoreduct_interval_enable);
        assert_eq!(interval_disabled.autoreduct_interval_value, 60);
        assert_eq!(g2_settings_ui::changes(&interval, &interval_disabled), vec![
            ("AutoreductIntervalEnable", "0".to_owned()),
        ]);
    }

    #[test]
    fn no_arguments_start_the_desktop_and_smoke_options_need_smoke() {
        assert_eq!(parse_args(args(&[])), CliAction::Desktop(DesktopOptions::default()));
        assert!(matches!(parse_args(args(&["--log", "x.log"])), CliAction::Error(_)));
    }

    #[test]
    fn ansi_profile_import_is_an_explicit_desktop_option() {
        assert_eq!(
            parse_args(args(&["--import-ansi-profile", "legacy profile.ini"])),
            CliAction::Desktop(DesktopOptions {
                import_profile: Some(ProfileImport::LegacyAnsi(PathBuf::from("legacy profile.ini"))),
                ..DesktopOptions::default()
            }),
        );
        assert!(matches!(parse_args(args(&["--import-ansi-profile"])), CliAction::Error(_)));
        assert!(matches!(
            parse_args(args(&["--smoke", "--import-ansi-profile", "legacy profile.ini"])),
            CliAction::Error(_),
        ));
        for (first, second) in [("--import-profile", "--import-ansi-profile"), ("--import-ansi-profile", "--import-profile")] {
            assert!(matches!(
                parse_args(args(&[first, "first.ini", second, "second.ini"])),
                CliAction::Error(_),
            ));
        }
    }

    #[test]
    fn legacy_gui_shortcuts_accept_nowow64_with_minimized() {
        for flag in ["-nowow64", "--NoWOW64", "/NOWOW64"] {
            assert_eq!(
                parse_args(args(&["-minimized", flag])),
                CliAction::Desktop(DesktopOptions { start_minimized: true, ..DesktopOptions::default() }),
            );
        }
        for flag in ["-install", "/uninstall"] {
            assert!(matches!(parse_args(args(&[flag])), CliAction::Error(_)));
        }
    }

    #[test]
    fn smoke_waits_for_the_expected_periodic_cycle_with_a_bounded_grace() {
        let mut smoke = SmokeState {
            deadline_ms: 2_500,
            hard_deadline_ms: 5_500,
            clean_post_ok: true,
            pending_periodic: Some((TimerMode::WindowVisible, 2, SnapshotKind::Heavy)),
        };
        let mut cycle = TimerCycle {
            at_ms: 1_600,
            mode: TimerMode::WindowVisible,
            kind: CycleKind::Periodic { tick: 1 },
            snapshot: SnapshotKind::Light,
            auto_decision: true,
        };
        smoke.observe_cycle(cycle);
        assert!(!smoke.should_exit(2_500, false));
        assert!(smoke.should_exit(5_500, false));
        cycle.at_ms = 2_700;
        cycle.kind = CycleKind::Periodic { tick: 2 };
        cycle.snapshot = SnapshotKind::Heavy;
        cycle.mode = TimerMode::TrayAutoOff;
        smoke.observe_cycle(cycle);
        assert!(!smoke.should_exit(2_700, false));
        cycle.mode = TimerMode::WindowVisible;
        smoke.observe_cycle(cycle);
        assert!(smoke.should_exit(2_700, false));
        assert!(!smoke.should_exit(2_700, true));

        smoke.pending_periodic = Some((TimerMode::TrayAutoOff, 1, SnapshotKind::Light));
        assert!(!smoke.should_exit(2_700, false));
        cycle.mode = TimerMode::TrayAutoOff;
        cycle.kind = CycleKind::Periodic { tick: 1 };
        cycle.snapshot = SnapshotKind::Light;
        smoke.observe_cycle(cycle);
        assert!(smoke.should_exit(2_700, false));
    }

    #[test]
    fn desktop_identity_matches_cli_and_package() {
        let version = crate::output::version_text();
        assert_eq!(DESKTOP_WINDOW_TITLE, version.trim_end());
        assert_eq!(help_text().lines().next(), Some(DESKTOP_WINDOW_TITLE));
        let about = about_text();
        assert_eq!(about.lines().next(), Some(DESKTOP_WINDOW_TITLE));
        assert!(about.contains(env!("CARGO_PKG_REPOSITORY")));
        assert!(about.contains("Henry++"));
        assert!(about.contains(env!("CARGO_PKG_LICENSE")));
    }

    #[test]
    fn help_and_version_are_recognised() {
        assert_eq!(parse_args(args(&["--help"])), CliAction::Help);
        assert_eq!(parse_args(args(&["-h"])), CliAction::Help);
        assert_eq!(parse_args(args(&["--version"])), CliAction::Version);
        assert_eq!(parse_args(args(&["-V"])), CliAction::Version);
    }

    #[test]
    fn smoke_defaults_and_custom_duration() {
        assert_eq!(
            parse_args(args(&["--smoke"])),
            CliAction::Run(SmokeOptions {
                duration_ms: DEFAULT_SMOKE_MS,
                log: None,
                auto: false,
                profile: None,
                write_profile: false
            })
        );
        assert_eq!(
            parse_args(args(&["--smoke-ms", "2000", "--log", "out.log"])),
            CliAction::Run(SmokeOptions {
                duration_ms: 2000,
                log: Some(PathBuf::from("out.log")),
                auto: false,
                profile: None,
                write_profile: false
            })
        );
        assert_eq!(
            parse_args(args(&["--smoke", "--smoke-ms", "1000"])),
            CliAction::Run(SmokeOptions {
                duration_ms: 1000,
                log: None,
                auto: false,
                profile: None,
                write_profile: false
            })
        );
    }

    #[test]
    fn smoke_auto_flag_parses_and_requires_two_seconds() {
        assert_eq!(
            parse_args(args(&["--smoke-auto"])),
            CliAction::Run(SmokeOptions {
                duration_ms: DEFAULT_SMOKE_MS,
                log: None,
                auto: true,
                profile: None,
                write_profile: false
            })
        );
        assert_eq!(
            parse_args(args(&[
                "--smoke-auto",
                "--smoke-ms",
                "2000",
                "--log",
                "auto.log"
            ])),
            CliAction::Run(SmokeOptions {
                duration_ms: 2000,
                log: Some(PathBuf::from("auto.log")),
                auto: true,
                profile: None,
                write_profile: false
            })
        );
        assert_eq!(
            parse_args(args(&["--smoke", "--smoke-auto", "--smoke-ms", "2000"])),
            CliAction::Run(SmokeOptions {
                duration_ms: 2000,
                log: None,
                auto: true,
                profile: None,
                write_profile: false
            })
        );
        // A plain --smoke / --smoke-ms invocation stays manual.
        assert_eq!(
            parse_args(args(&["--smoke-ms", "2000"])),
            CliAction::Run(SmokeOptions {
                duration_ms: 2000,
                log: None,
                auto: false,
                profile: None,
                write_profile: false
            })
        );
        for value in ["1000", "1999"] {
            assert!(
                matches!(
                    parse_args(args(&["--smoke-auto", "--smoke-ms", value])),
                    CliAction::Error(message) if message.contains("--smoke-auto")
                ),
                "--smoke-auto with {value} ms should be rejected"
            );
        }
    }

    #[test]
    fn smoke_auto_policy_starts_once_then_throttles_for_min_pause() {
        let policy = smoke_auto_policy();
        assert!(policy.threshold_enabled);
        assert_eq!(policy.threshold_percent, AUTO_THRESHOLD_PERCENT);
        assert_eq!(policy.threshold_percent, 0);
        assert!(!policy.interval_enabled);
        assert_eq!(policy.min_pause_ms, 30_000);
        assert_eq!(policy.retry_delay_ms(0), 30_000);

        let sample = Sample::available(100, MemoryMetrics::from_total_available(1_000, 500));
        let mut scheduler = AutoScheduler::new(policy);
        match scheduler.decide(100, Some(&sample)) {
            AutoDecision::Start { triggers } => {
                assert!(triggers.threshold);
                assert!(!triggers.interval);
            }
            other => panic!("expected Start, got {other:?}"),
        }
        scheduler
            .complete(200, AttemptOutcome::Success)
            .expect("in-flight auto attempt must complete");
        match scheduler.decide(300, Some(&sample)) {
            AutoDecision::Throttled {
                triggers,
                wait_remaining_ms,
            } => {
                assert!(triggers.threshold);
                assert!(wait_remaining_ms > 0);
                assert!(wait_remaining_ms <= policy.min_pause_ms);
            }
            other => panic!("expected Throttled after success, got {other:?}"),
        }
        assert_eq!(scheduler.last_success_ms(), Some(200));
        assert_eq!(scheduler.consecutive_failures(), 0);
    }

    #[test]
    fn smoke_profile_flag_parses_and_does_not_imply_smoke() {
        assert!(matches!(parse_args(args(&["--smoke-profile", "temp.ini"])), CliAction::Error(_)));
        assert_eq!(
            parse_args(args(&["--smoke", "--smoke-profile", "temp.ini"])),
            CliAction::Run(SmokeOptions {
                duration_ms: DEFAULT_SMOKE_MS,
                log: None,
                auto: false,
                profile: Some(PathBuf::from("temp.ini")),
                write_profile: false
            })
        );
        assert_eq!(
            parse_args(args(&[
                "--smoke-auto",
                "--smoke-ms",
                "2000",
                "--smoke-profile",
                "C:\\Temp\\memreduct smoke.ini"
            ])),
            CliAction::Run(SmokeOptions {
                duration_ms: 2000,
                log: None,
                auto: true,
                profile: Some(PathBuf::from("C:\\Temp\\memreduct smoke.ini")),
                write_profile: false
            })
        );
        assert!(
            matches!(
                parse_args(args(&["--smoke", "--smoke-profile"])),
                CliAction::Error(message) if message.contains("--smoke-profile needs a path")
            )
        );
        assert!(
            matches!(
                parse_args(args(&["--smoke", "--smoke-profile", ""])),
                CliAction::Error(message) if message.contains("must not be empty")
            )
        );
        assert!(
            matches!(
                parse_args(args(&["--smoke", "--profile", "temp.ini"])),
                CliAction::Error(_)
            ),
            "--profile is not an alias; only --smoke-profile is accepted"
        );
    }

    #[test]
    fn profile_auto_policy_applies_only_to_auto_smoke() {
        let settings = G2Settings::from_pairs([
            ("AutoreductEnable", "1"),
            ("AutoreductValue", "55"),
            ("AutoreductIntervalEnable", "0"),
            ("AutoreductIntervalValue", "15"),
        ]);
        let from_profile = auto_policy_for_smoke(true, Some(&settings));
        assert!(from_profile.threshold_enabled);
        assert_eq!(from_profile.threshold_percent, 55);
        assert!(!from_profile.interval_enabled);
        assert_eq!(from_profile.min_pause_ms, AutoPolicy::default().min_pause_ms);
        assert_eq!(from_profile.max_backoff_ms, AutoPolicy::default().max_backoff_ms);
        assert_eq!(from_profile.max_snapshot_age_ms, 5_000);

        // Manual smoke stays deterministic, whatever the profile says.
        assert_eq!(
            auto_policy_for_smoke(false, Some(&settings)),
            AutoPolicy::default()
        );
        // No profile keeps the old threshold=0 auto simulation.
        assert_eq!(auto_policy_for_smoke(true, None), smoke_auto_policy());
        assert_eq!(auto_policy_for_smoke(true, None).threshold_percent, 0);
        assert!(auto_policy_for_smoke(true, None).threshold_enabled);
        assert!(!auto_policy_for_smoke(true, None).interval_enabled);

        // Default settings (also what an unreadable profile yields) disable
        // both auto triggers: evaluate_auto must then stay Idle.
        let disabled = auto_policy_for_smoke(true, Some(&G2Settings::default()));
        assert!(!disabled.threshold_enabled);
        assert!(!disabled.interval_enabled);
        assert_eq!(disabled, AutoPolicy::default());

        // Interval-only profile policy is taken verbatim too.
        let interval = G2Settings::from_pairs([
            ("AutoreductEnable", "0"),
            ("AutoreductIntervalEnable", "1"),
            ("AutoreductIntervalValue", "15"),
        ]);
        let interval_policy = auto_policy_for_smoke(true, Some(&interval));
        assert!(!interval_policy.threshold_enabled);
        assert!(interval_policy.interval_enabled);
        assert_eq!(interval_policy.interval_ms, 15 * 60_000);
    }

    #[test]
    fn profile_tray_levels_are_applied_to_the_icon_settings() {
        let settings = G2Settings::from_pairs([
            ("TrayLevelWarning", "15"),
            ("TrayLevelDanger", "85"),
        ]);
        let icon = icon_settings_for_profile(120, &settings);
        assert_eq!(icon.dpi, 120);
        assert_eq!(icon.warning_threshold, 15);
        assert_eq!(icon.danger_threshold, 85);

        let warning_only = IconKey::from_settings(&icon, Some(20));
        assert!(warning_only.warning);
        assert!(!warning_only.danger);
        let danger = IconKey::from_settings(&icon, Some(90));
        assert!(danger.warning);
        assert!(danger.danger);

        let defaults = icon_settings_for_profile(96, &G2Settings::default());
        assert_eq!(defaults.warning_threshold, 70);
        assert_eq!(defaults.danger_threshold, 90);
    }

    #[test]
    fn out_of_range_and_unknown_arguments_are_errors() {
        for value in ["999", "3001", "abc", "-1"] {
            assert!(
                matches!(
                    parse_args(args(&["--smoke-ms", value])),
                    CliAction::Error(_)
                ),
                "value {value} should be rejected"
            );
        }
        assert!(matches!(
            parse_args(args(&["--smoke", "--bogus"])),
            CliAction::Error(_)
        ));
        assert!(matches!(
            parse_args(args(&["--smoke-ms"])),
            CliAction::Error(_)
        ));
        assert!(matches!(
            parse_args(args(&["--smoke", "--log"])),
            CliAction::Error(_)
        ));
    }

    #[test]
    fn icon_text_never_fabricates_zero() {
        assert_eq!(icon_text(Some(81)), "81");
        assert_eq!(icon_text(Some(0)), "0");
        assert_eq!(icon_text(None), "?");
    }

    #[test]
    fn english_tooltip_labels_come_from_the_locale_catalog() {
        let labels = tooltip_labels(&Labels::english());
        assert_eq!(labels.physical, "Physical memory");
        assert_eq!(labels.pagefile, "Pagefile on disk");
        assert_eq!(labels.system_cache, "System cache");
        assert_eq!(labels.unknown, "n/a");
    }

    #[test]
    fn invalid_history_after_start_is_distinct_from_a_competing_writer() {
        use g2_store::{HistoryProblem, StoreError};
        for (key, problem) in [
            ("RustPreviewAutoHistory", HistoryProblem::InvalidAutoHistory),
            ("StatisticLastReduct", HistoryProblem::InvalidStatistic),
        ] {
            let error = StoreError::InvalidValue { key: key.to_owned(), reason: "invalid" };
            assert_eq!(history_problem_on_write(&error), Some(problem));
        }
        let busy = StoreError::Io { kind: std::io::ErrorKind::WouldBlock, message: "busy".to_owned() };
        assert_eq!(history_problem_on_write(&busy), None);
    }

    #[test]
    fn desktop_never_schedules_a_filtered_out_plan_or_bypasses_an_interlock() {
        let access = Access { elevated: true, opted_in: true, available: true, history_problem: None,
            busy: false, modal: false, mode: RuleMode::Normal };
        let mut settings = G2Settings { reduct_mask: mask::FREEZES, allow_standby_list_cleanup: false,
            autoreduct_enable: true, autoreduct_interval_enable: true, ..G2Settings::default() };
        assert!(!auto_enabled(active_policy(&settings, access)));
        settings.allow_standby_list_cleanup = true;
        let allowed = active_policy(&settings, access);
        assert!(allowed.threshold_enabled && allowed.interval_enabled);
        for blocked in [
            Access { elevated: false, ..access }, Access { opted_in: false, ..access },
            Access { available: false, ..access },
            Access { history_problem: Some(g2_store::HistoryProblem::InvalidAutoHistory), ..access },
        ] {
            assert!(!auto_enabled(active_policy(&settings, blocked)));
        }
        settings.allow_standby_list_cleanup = false;
        settings.reduct_mask |= 1;
        assert!(auto_enabled(active_policy(&settings, access)));
    }

    #[test]
    fn approval_never_moves_to_another_or_invalid_settings_draft() {
        let draft = G2Settings { reduct_mask: mask::FREEZES, ..G2Settings::default() };
        let mut changed = draft.clone();
        changed.diagnostic_logging = !changed.diagnostic_logging;
        assert!(approved_settings(true, draft.clone(), || Ok(changed), true).unwrap_err().contains("изменились"));
        assert!(approved_settings(true, draft.clone(), || Err("bad".to_owned()), false).is_err());
        assert_eq!(approved_settings(false, draft.clone(), || panic!("cancelled draft read"), false), Ok(None));
        assert_eq!(approved_settings(true, draft.clone(), || Ok(draft.clone()), false), Ok(Some(draft)));
    }

    #[test]
    fn diagnostic_test_needs_saved_and_current_consent_even_after_a_successful_write() {
        for ru in [true, false] {
            for saved in [true, false] {
                for draft in [true, false] {
                    let (hint, enabled) = LogHealth::Written.test_control(ru, saved, draft);
                    assert_eq!(enabled, saved && draft);
                    assert_eq!(hint == LogHealth::Written.label(ru, true), enabled);
                    if draft != saved { assert!(hint.contains(if ru { "Применить" } else { "Apply" })); }
                }
            }
        }
    }

    #[test]
    fn fake_plan_is_a_non_empty_manual_request() {
        let plan = fake_cleanup_plan();
        assert_eq!(plan.request.source, CleanupSource::Manual);
        assert_eq!(plan.request.mask, mask::DEFAULT);
        assert!(!plan.regions.is_empty());
        assert!(!plan.is_empty());
    }

    #[test]
    fn fake_auto_plan_uses_auto_source_and_is_non_empty() {
        let plan = fake_cleanup_plan_for(CleanupSource::Auto);
        assert_eq!(plan.request.source, CleanupSource::Auto);
        assert_eq!(plan.request.mask, mask::DEFAULT);
        assert!(!plan.is_empty());
    }

    #[test]
    fn fake_worker_delivers_a_successful_report_and_success_attempt() {
        let origin = Instant::now();
        let log = Logger::silent(origin);
        let job = ActiveJob {
            id: 7,
            source: JobSource::Manual,
            triggers: Triggers::default(),
            started_ms: 0,
            generation: 1,
        };
        let mut worker = None;
        // A null HWND makes the worker's PostMessage fail (logged, ignored);
        // the slot/outcome part is what this headless test checks.
        launch_fake_worker(
            &job,
            &mut worker,
            Hwnd::null(),
            origin,
            log,
            0,
            SmokeLockMode::None,
            false,
        )
            .expect("fake worker should start");
        let record = worker.take().expect("worker record");
        assert_eq!(record.id, 7);
        record.handle.expect("handle").join().expect("worker thread");
        let outcome = record
            .slot
            .lock()
            .expect("slot lock")
            .take()
            .expect("worker outcome");
        assert_eq!(outcome.id, 7);
        let report = outcome.report().expect("executed report");
        assert!(report.completed);
        assert_eq!(report.failed_count, 0);
        assert!(report.succeeded_count > 0);
        assert_eq!(
            AttemptOutcome::from_region_counts(
                report.completed,
                report.succeeded_count,
                report.failed_count
            ),
            AttemptOutcome::Success
        );
    }

    #[test]
    fn cycle_reuses_only_a_valid_same_millisecond_desktop_completion_without_auto() {
        let recent = Sample::available(50, MemoryMetrics::from_total_used(100, 42));
        let current = Sample::available(50, MemoryMetrics::from_total_used(100, 70));
        for (prior, automatic, reuse) in [
            (Some(recent), false, true),
            (Some(recent), true, false),
            (None, false, false),
            (Some(Sample::unavailable(50)), false, false),
            (Some(Sample::api_error(50, "fixture", 5)), false, false),
            (Some(Sample::available(50, MemoryMetrics::default())), false, false),
            (Some(Sample { observed_at_ms: 49, ..recent }), false, false),
            (Some(Sample { observed_at_ms: 51, ..recent }), false, false),
        ] {
            let reads = Cell::new(0);
            let result = cycle_sample(prior, automatic, || {
                reads.set(reads.get() + 1);
                current.physical
            }, || 50);
            assert_eq!(reads.get(), if reuse { 0 } else { 1 });
            assert_eq!(result, if reuse { recent } else { current });
        }
    }

    #[test]
    fn physical_sample_is_timestamped_after_the_read() {
        let clock_ms = std::cell::Cell::new(1_000);
        let physical = Reading::Available(MemoryMetrics::from_total_used(100, 90));
        let sample = read_light_sample(
            || {
                clock_ms.set(7_000);
                physical
            },
            || clock_ms.get(),
        );

        assert_eq!(sample.physical, physical);
        assert_eq!(sample.observed_at_ms, 7_000);
        assert_eq!(sample.fresh_usage_percent(7_010, 5_000), Some(90));
    }

    #[test]
    fn light_snapshot_reads_only_physical_and_keeps_heavy_fields_unavailable() {
        let mut pagefile_buffer = win::PagefileBuffer::new();
        let snapshot = capture_snapshot(SnapshotKind::Light, read_light_sample(win::light_memory_reading, || 123), &mut pagefile_buffer);
        assert_eq!(snapshot.observed_at_ms, 123);
        match &snapshot.physical {
            Reading::Available(metrics) => {
                assert!(metrics.total_bytes > 0);
                assert!(metrics.usage_percent.is_some());
            }
            other => panic!("physical memory should be readable, got {other:?}"),
        }
        assert_eq!(snapshot.pagefile, Reading::Unavailable);
        assert_eq!(snapshot.system_cache, Reading::Unavailable);
        assert_eq!(snapshot.commit, Reading::Unavailable);
    }

    #[test]
    fn heavy_snapshot_fills_pagefile_cache_and_commit_from_heavy_reader() {
        let mut pagefile_buffer = win::PagefileBuffer::new();
        let snapshot = capture_snapshot(SnapshotKind::Heavy, read_light_sample(win::light_memory_reading, || 456), &mut pagefile_buffer);
        assert_eq!(snapshot.observed_at_ms, 456);
        assert!(matches!(snapshot.physical, Reading::Available(_)));
        match &snapshot.commit {
            Reading::Available(metrics) => assert!(metrics.limit_bytes > 0),
            other => panic!("heavy commit should be readable, got {other:?}"),
        }
        match &snapshot.pagefile {
            Reading::Available(metrics) => {
                assert!(metrics.total_bytes > 0);
                assert!(metrics.used_bytes <= metrics.total_bytes);
                assert_eq!(
                    metrics.available_bytes,
                    metrics.total_bytes - metrics.used_bytes
                );
                assert_eq!(
                    metrics.usage_percent,
                    crate::status::usage_percent(metrics.used_bytes, metrics.total_bytes)
                );
                assert!(metrics.usage_percent.is_some());
            }
            other => panic!("heavy pagefile should be readable, got {other:?}"),
        }
        match &snapshot.system_cache {
            Reading::Available(metrics) => {
                assert!(metrics.total_bytes > 0);
                assert!(metrics.used_bytes <= metrics.total_bytes);
                assert_eq!(
                    metrics.available_bytes,
                    metrics.total_bytes - metrics.used_bytes
                );
                assert_eq!(
                    metrics.usage_percent,
                    crate::status::usage_percent(metrics.used_bytes, metrics.total_bytes)
                );
                assert!(metrics.usage_percent.is_some());
            }
            other => panic!("heavy system cache should be readable, got {other:?}"),
        }

        // The same persistent buffer serves the next heavy cycle; the light
        // path still does not request any heavy fields.
        let second = capture_snapshot(SnapshotKind::Heavy, read_light_sample(win::light_memory_reading, || 789), &mut pagefile_buffer);
        assert!(matches!(second.pagefile, Reading::Available(_)));
        assert!(matches!(second.system_cache, Reading::Available(_)));
        let light = capture_snapshot(SnapshotKind::Light, read_light_sample(win::light_memory_reading, || 790), &mut pagefile_buffer);
        assert_eq!(light.pagefile, Reading::Unavailable);
        assert_eq!(light.system_cache, Reading::Unavailable);
        assert_eq!(light.commit, Reading::Unavailable);
    }

    #[test]
    fn statistics_full_success_requires_completed_nonempty_and_no_failed_or_skipped_regions() {
        let full = report_with(true, 6, 0, 0, 6);
        assert!(full_clean_success(&full));
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 6, 0),
            AttemptOutcome::Success
        );

        // Not completed, failed, skipped/partial, empty and inconsistent
        // reports never qualify for the statistics write.
        assert!(!full_clean_success(&report_with(false, 6, 0, 0, 6)));
        assert!(!full_clean_success(&report_with(true, 5, 1, 0, 6)));
        assert!(!full_clean_success(&report_with(true, 5, 0, 1, 6)));
        assert!(!full_clean_success(&report_with(true, 0, 0, 0, 0)));
        assert!(!full_clean_success(&report_with(true, 5, 0, 0, 6)));
        // The scheduler's C-compatible success ignores skipped regions; the
        // statistics full-success predicate deliberately does not.
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 5, 0),
            AttemptOutcome::Success
        );
        assert!(!full_clean_success(&report_with(true, 5, 0, 1, 6)));
    }

    #[test]
    fn statistic_read_maps_valid_missing_empty_invalid_negative_and_unreadable_to_seed() {
        let origin = Instant::now();
        let log = Logger::silent(origin);

        let valid = TempProfile::new(
            b"[memreduct]\r\nStatisticLastReduct=1766500000\r\nLanguage=ru-RU\r\n",
        );
        let read = g2_store::read_statistic_last_reduct(valid.path()).unwrap();
        assert_eq!(read.status, StatisticStatus::FromProfile);
        assert_eq!(read.raw.as_deref(), Some("1766500000"));
        assert_eq!(read.unix_seconds, 1_766_500_000);
        assert!(read.section_present);
        assert_eq!(statistic_seed_from_read(&read), Some(1_766_500_000));
        assert_eq!(
            read_statistic_seed(valid.path(), &log),
            Some(1_766_500_000)
        );

        let missing = TempProfile::new(b"[memreduct]\r\nLanguage=ru-RU\r\n");
        let read = g2_store::read_statistic_last_reduct(missing.path()).unwrap();
        assert_eq!(read.status, StatisticStatus::Missing);
        assert_eq!(read.raw, None);
        assert_eq!(read.unix_seconds, 0);
        assert!(read.section_present);
        assert_eq!(statistic_seed_from_read(&read), None);
        assert_eq!(read_statistic_seed(missing.path(), &log), None);

        let empty = TempProfile::new(b"[memreduct]\r\nStatisticLastReduct=\r\n");
        let read = g2_store::read_statistic_last_reduct(empty.path()).unwrap();
        assert_eq!(read.status, StatisticStatus::Empty);
        assert_eq!(read.raw.as_deref(), Some(""));
        assert_eq!(read.unix_seconds, 0);
        assert_eq!(statistic_seed_from_read(&read), None);
        assert_eq!(read_statistic_seed(empty.path(), &log), None);

        let invalid = TempProfile::new(b"[memreduct]\r\nStatisticLastReduct=12 apples\r\n");
        let read = g2_store::read_statistic_last_reduct(invalid.path()).unwrap();
        assert_eq!(read.status, StatisticStatus::Invalid);
        assert_eq!(read.raw.as_deref(), Some("12 apples"));
        assert_eq!(read.unix_seconds, 0);
        assert_eq!(statistic_seed_from_read(&read), None);
        assert_eq!(read_statistic_seed(invalid.path(), &log), None);

        let negative = TempProfile::new(b"[memreduct]\r\nStatisticLastReduct=-5\r\n");
        let read = g2_store::read_statistic_last_reduct(negative.path()).unwrap();
        assert_eq!(read.status, StatisticStatus::FromProfile);
        assert_eq!(read.unix_seconds, -5);
        assert_eq!(statistic_seed_from_read(&read), None);
        assert_eq!(read_statistic_seed(negative.path(), &log), None);

        let gone = TempProfile::new(b"[memreduct]\r\nStatisticLastReduct=1\r\n");
        std::fs::remove_file(gone.path()).unwrap();
        assert!(g2_store::read_statistic_last_reduct(gone.path()).is_err());
        assert_eq!(read_statistic_seed(gone.path(), &log), None);
    }

    #[test]
    fn statistic_read_seeds_coordinator_interval_history_with_unix_secs() {
        let policy = AutoPolicy::from_config(false, 90, true, 15);
        let now_wall = 1_800_000_000u64;
        let saved = now_wall - 600;
        let contents = format!("[memreduct]\r\nStatisticLastReduct={saved}\r\n");
        let profile = TempProfile::new(contents.as_bytes());
        let seed = read_statistic_seed(profile.path(), &Logger::silent(Instant::now()));
        assert_eq!(seed, Some(saved));

        // The process itself is only 50 ms old when it reads the profile.
        let now_mono = runtime_ms(50);
        let seeded = Coordinator::with_last_success_from_unix_secs(policy, now_mono, now_wall, seed);
        assert_eq!(seeded.scheduler().last_success_ms(), Some(now_mono - 600_000));
        assert!(!seeded
            .scheduler()
            .policy()
            .interval_due(now_mono, seeded.scheduler().last_success_ms()));

        let unseeded =
            Coordinator::with_last_success_from_unix_secs(policy, now_mono, now_wall, None);
        assert_eq!(unseeded.scheduler().last_success_ms(), None);
        assert!(unseeded
            .scheduler()
            .policy()
            .interval_due(now_mono, unseeded.scheduler().last_success_ms()));

        let invalid = TempProfile::new(b"[memreduct]\r\nStatisticLastReduct=12 apples\r\n");
        let invalid_seed = read_statistic_seed(invalid.path(), &Logger::silent(Instant::now()));
        assert_eq!(invalid_seed, None);
        let invalid_coordinator =
            Coordinator::with_last_success_from_unix_secs(policy, now_mono, now_wall, invalid_seed);
        assert_eq!(invalid_coordinator.scheduler().last_success_ms(), None);

        // A future saved value is rejected by the seed function as well.
        let future = Coordinator::with_last_success_from_unix_secs(
            policy,
            now_mono,
            now_wall,
            Some(now_wall + 10),
        );
        assert_eq!(future.scheduler().last_success_ms(), None);
    }

    #[test]
    fn smoke_write_profile_flag_requires_an_explicit_profile_and_does_not_imply_smoke() {
        assert!(matches!(parse_args(args(&["--smoke-write-profile"])), CliAction::Error(_)));
        assert!(matches!(parse_args(args(&["--smoke-profile", "temp.ini", "--smoke-write-profile"])), CliAction::Error(_)));
        assert_eq!(
            parse_args(args(&[
                "--smoke",
                "--smoke-profile",
                "temp.ini",
                "--smoke-write-profile"
            ])),
            CliAction::Run(SmokeOptions {
                duration_ms: DEFAULT_SMOKE_MS,
                log: None,
                auto: false,
                profile: Some(PathBuf::from("temp.ini")),
                write_profile: true
            })
        );
        assert!(matches!(
            parse_args(args(&["--smoke", "--smoke-write-profile"])),
            CliAction::Error(message)
                if message.contains("--smoke-write-profile requires --smoke-profile")
        ));
        assert!(matches!(
            parse_args(args(&["--smoke-auto", "--smoke-write-profile"])),
            CliAction::Error(message)
                if message.contains("--smoke-write-profile requires --smoke-profile")
        ));
    }

    #[test]
    fn resume_user_activity_after_refresh_does_not_schedule_a_second_cycle() {
        use crate::g2_timer::RefreshReason;

        const PBT_APMSUSPEND: Wparam = 0x0004;
        const PBT_APMRESUMESUSPEND: Wparam = 0x0007;
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);

        for event in [PBT_APMSUSPEND, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND] {
            assert_eq!(window_proc(Hwnd::null(), WM_POWERBROADCAST, event, 0), 1);
        }

        assert!(!queue_resume_refresh(&mut timer, PBT_APMSUSPEND));
        assert!(queue_resume_refresh(&mut timer, PBT_APMRESUMEAUTOMATIC));
        let resumed = timer.on_timer(60_000).expect("refresh after wake");
        assert_eq!(resumed.kind, CycleKind::Refresh { reason: RefreshReason::Resume });
        assert_eq!(resumed.snapshot, SnapshotKind::Heavy);
        assert!(resumed.auto_decision);

        assert!(!queue_resume_refresh(&mut timer, PBT_APMRESUMESUSPEND));
        assert_eq!(timer.pending_refresh(), None);
        assert_eq!(timer.on_timer(60_500), None);
        let periodic = timer.on_timer(61_000).expect("ordinary periodic cycle");
        assert_eq!(periodic.kind, CycleKind::Periodic { tick: 1 });

        assert!(queue_resume_refresh(&mut timer, PBT_APMRESUMEAUTOMATIC));
        let next_wake = timer.on_timer(120_000).expect("refresh after the next wake");
        assert_eq!(next_wake.kind, resumed.kind);
        assert!(next_wake.auto_decision);
    }

    #[test]
    fn constant_values_match_the_win32_contract() {
        assert_eq!(TIMER_SCHED, 1);
        assert_eq!(TRAY_CALLBACK_MSG, 0x8001);
        assert_eq!(WM_APP_JOB_DONE, 0x8002);
        assert_eq!(TrayCommand::Settings.id(), 152);
        assert_eq!(TrayCommand::Clean.id(), 165);
        assert_eq!(TrayCommand::Exit.id(), 171);
        assert_eq!(WM_APP_SMOKE_LAYOUT, WM_APP + 151);
    }

    #[test]
    fn responsive_layout_scales_with_per_monitor_dpi() {
        assert_eq!(g2_win_gui::scale_for_dpi(16, 96), 16);
        assert_eq!(g2_win_gui::scale_for_dpi(16, 144), 24);
        assert_eq!(g2_win_gui::scale_for_dpi(12, 144), 18);

        let (list, label) = main_layout(744, 481, 96);
        assert_eq!(list, LayoutRect { x: 16, y: 16, w: 712, h: 417 });
        assert_eq!(label, LayoutRect { x: 16, y: 441, w: 712, h: 24 });
        let (list144, label144) = main_layout(1124, 741, 144);
        assert_eq!(list144, LayoutRect { x: 24, y: 24, w: 1076, h: 645 });
        assert_eq!(label144, LayoutRect { x: 24, y: 681, w: 1076, h: 36 });
        assert_eq!(label144.y + label144.h + 24, 741);

        let (tab, page, button) = settings_layout(684, 421, 96);
        assert_eq!(tab, LayoutRect { x: 12, y: 12, w: 660, h: 361 });
        assert_eq!(page, LayoutRect { x: 24, y: 52, w: 636, h: 309 });
        assert_eq!(button, LayoutRect { x: 576, y: 381, w: 96, h: 28 });
        let (tab144, page144, button144) = settings_layout(1034, 651, 144);
        assert_eq!(tab144, LayoutRect { x: 18, y: 18, w: 998, h: 561 });
        assert_eq!(page144, LayoutRect { x: 36, y: 78, w: 962, h: 483 });
        assert_eq!(button144, LayoutRect { x: 872, y: 591, w: 144, h: 42 });

        let (tiny_list, tiny_label) = main_layout(10, 10, 96);
        assert_eq!(tiny_list.w, 0);
        assert_eq!(tiny_list.h, 0);
        assert_eq!(tiny_label.w, 0);
    }

    #[test]
    fn listview_update_touches_only_changed_cells() {
        let base: [(String, String); 9] = std::array::from_fn(|index| {
            (format!("region-{index}"), format!("value-{index}"))
        });
        let first = memory_cell_changes(None, &base);
        assert_eq!(first.len(), 18);
        assert_eq!(first[0], (0, 0));
        assert_eq!(first[17], (8, 1));

        assert!(memory_cell_changes(Some(&base), &base).is_empty());

        let mut next = base.clone();
        next[2].1 = "new value".to_owned();
        next[7].0 = "new region".to_owned();
        next[8].1 = "new free".to_owned();
        assert_eq!(
            memory_cell_changes(Some(&base), &next),
            vec![(2, 1), (7, 0), (8, 1)]
        );
    }
}
