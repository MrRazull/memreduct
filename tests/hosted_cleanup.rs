//! Single-use console probe for a disposable GitHub-hosted Windows job.
//! Build separately with rustc --extern memreduct_core=... . No CLI switches,
//! no profile loading, no retry and no independent call to a flush API.
//! The workflow must also select hosted runners. Environment labels alone
//! cannot authenticate a machine. Never distribute this probe with the app.

#[cfg(not(all(windows, target_env = "msvc", any(target_arch = "x86_64", target_arch = "aarch64"))))]
compile_error!("requires Windows MSVC x64 or ARM64");

use memreduct_core::backend::{self, WindowsCleanupError};
use memreduct_core::mask::Region;
use memreduct_core::plan::{CleanReport, CleanupRequest, CleanupSource};
use memreduct_core::{g2_lock, win};
use std::ffi::c_void;
use std::io::{self, Write};
use std::process::ExitCode;
use std::ptr;

const MASK: u32 = 0x80;
#[cfg(target_arch = "x86_64")]
const NATIVE: (&str, u16) = ("X64", 0x8664);
#[cfg(target_arch = "aarch64")]
const NATIVE: (&str, u16) = ("ARM64", 0xAA64);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> win::Handle;
    fn IsWow64Process2(process: win::Handle, process_machine: *mut u16, native: *mut u16) -> i32;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: win::Handle) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: win::Handle, access: u32, token: *mut win::Handle) -> i32;
    fn GetTokenInformation(
        token: win::Handle,
        class: u32,
        buffer: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

fn permitted() -> bool {
    let required = [
        ("GITHUB_ACTIONS", "true"),
        ("MR_HOST_TYPE", "github-hosted"),
        ("RUNNER_OS", "Windows"),
        ("RUNNER_ARCH", NATIVE.0),
        ("GITHUB_REPOSITORY", "MrRazull/memreduct"),
        ("GITHUB_REF", "refs/heads/codex/rust-windows-preview"),
        ("GITHUB_EVENT_NAME", "push"),
        ("GITHUB_RUN_ATTEMPT", "1"),
        ("MR_PUSH_BASE", "51fd2f26582f39ac965803e590d7d76f161a5ee3"),
        ("MEMREDUCT_DISPOSABLE_PROBE", "volume-80"),
    ];
    if std::env::args_os().len() != 1
        || !required.iter().all(|&(key, expected)| {
            std::env::var_os(key).as_deref() == Some(std::ffi::OsStr::new(expected))
        })
    {
        return false;
    }
    let (mut emulated, mut native) = (u16::MAX, 0u16);
    // SAFETY: the current-process pseudo handle is valid, both output words are live.
    let queried = unsafe { IsWow64Process2(GetCurrentProcess(), &mut emulated, &mut native) };
    queried != 0 && emulated == 0 && native == NATIVE.1 && matches!(win::try_is_elevated(), Ok(true))
}

// None inside the array means the privilege is absent. None instead of the
// array means the snapshot failed and must never compare as "restored".
type State = [Option<bool>; 2];

struct Token(win::Handle);

impl Token {
    fn open() -> Option<Self> {
        let mut token = ptr::null_mut();
        // SAFETY: the out-pointer is valid. The observer requests query access only.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), win::TOKEN_QUERY, &mut token) };
        if ok == 0 || token.is_null() { None } else { Some(Self(token)) }
    }

    fn snapshot(&self) -> Option<State> {
        let mut bytes = 0;
        // SAFETY: documented size query. No token contents are logged.
        let ok = unsafe {
            GetTokenInformation(self.0, win::TOKEN_PRIVILEGES_CLASS, ptr::null_mut(), 0, &mut bytes)
        };
        // SAFETY: GetLastError is read immediately on API failure.
        if ok != 0 || unsafe { GetLastError() } != win::ERROR_INSUFFICIENT_BUFFER
            || !(4..=1_048_576).contains(&bytes) || bytes % 4 != 0
        {
            return None;
        }
        let mut words = vec![0u32; (bytes / 4) as usize];
        let mut actual = 0;
        // SAFETY: TOKEN_PRIVILEGES has DWORD alignment and fits this buffer.
        let ok = unsafe {
            GetTokenInformation(
                self.0, win::TOKEN_PRIVILEGES_CLASS, words.as_mut_ptr().cast(), bytes, &mut actual,
            )
        };
        if ok == 0 || actual != bytes || u64::from(actual) != 4 + 12 * u64::from(words[0]) {
            return None;
        }
        let mut states = [None; 2];
        for entry in words[1..].chunks_exact(3) {
            for (slot, luid) in win::CLEANUP_PRIVILEGES.iter().enumerate() {
                if (entry[0], entry[1] as i32) == (luid.low_part, luid.high_part) {
                    if states[slot].is_some() || entry[2] & win::SE_PRIVILEGE_REMOVED != 0 {
                        return None;
                    }
                    states[slot] = Some(entry[2] & win::SE_PRIVILEGE_ENABLED != 0);
                }
            }
        }
        Some(states)
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: this is the query handle from OpenProcessToken, owned only here.
        unsafe { CloseHandle(self.0) };
    }
}

fn state_json(snapshot: Option<State>) -> String {
    fn value(state: Option<bool>) -> &'static str {
        match state {
            None => "absent",
            Some(false) => "disabled",
            Some(true) => "enabled",
        }
    }
    match snapshot {
        None => "null".to_owned(),
        Some([profile, quota]) => format!(
            r#"{{"SeProfileSingleProcessPrivilege":"{}","SeIncreaseQuotaPrivilege":"{}"}}"#,
            value(profile), value(quota)
        ),
    }
}

fn status_json(status: Option<u32>) -> String {
    status.map_or_else(|| "null".to_owned(), |s| format!(r#""0x{s:08X}""#))
}

fn volume_json(v: win::VolumeFlushReport) -> String {
    format!(
        concat!(
            r#"{{"seen":{},"opened":{},"flushed":{},"openFailures":{},"flushFailures":{},"#,
            r#""firstError":{},"enumerationError":{},"status":{}}}"#
        ),
        v.volumes_seen, v.volumes_opened, v.volumes_flushed, v.open_failures, v.flush_failures,
        status_json(Some(v.first_error.unwrap_or(0) as u32)),
        v.enumeration_error.map_or(0, win::Win32Error::code),
        status_json(Some(v.status() as u32))
    )
}

fn valid_contract(report: &CleanReport) -> bool {
    let [region] = report.regions.as_slice() else { return false };
    let Some(v) = report.volume_flush else { return false };
    let volume_failures = v.open_failures != 0 || v.flush_failures != 0;
    let status = v.first_error.or_else(|| {
        v.enumeration_error.map(|e| win::ntstatus_from_win32(e.code()))
    }).unwrap_or(win::STATUS_SUCCESS);
    let ok = win::nt_success(status);
    let expected_error = if ok { report.privileges_restore_status.unwrap_or(0) } else { status as u32 };
    let guard_expected = matches!(
        report.privileges_status as i32, win::STATUS_SUCCESS | win::STATUS_NOT_ALL_ASSIGNED
    );
    report.requested_mask == MASK && report.effective_mask == MASK
        && report.completed && !report.elevation_required && !report.stats_updated
        && report.region_count == 1 && report.skipped_count == 0
        && region.region == Region::ModifiedFileCache && region.attempted
        && region.status == status as u32 && region.succeeded == ok
        && report.succeeded_count == u32::from(ok) && report.failed_count == u32::from(!ok)
        && report.first_error == expected_error
        && report.privileges_restore_status.is_some() == guard_expected
        && report.bytes_released == report.bytes_before.zip(report.bytes_after)
            .map(|(before, after)| before.saturating_sub(after))
        && v.volumes_opened.checked_add(v.open_failures) == Some(v.volumes_seen)
        && v.volumes_flushed.checked_add(v.flush_failures) == Some(v.volumes_opened)
        && v.first_error.is_some() == volume_failures
        && v.first_error.is_none_or(|error| !win::nt_success(error))
        && v.enumeration_error.is_none_or(|error| error.code() != 0)
        && v.status() == status
}

fn result(before: State, after: Option<State>, report: CleanReport) -> (u8, String) {
    let contract = valid_contract(&report);
    let unchanged = after == Some(before);
    let restored = unchanged && report.privileges_restore_status == Some(0);
    let lock_ok = g2_lock::drop_release_failures() == 0;
    let complete = report.volume_flush.is_some_and(|v| {
        v.volumes_seen > 0 && v.volumes_flushed == v.volumes_seen
            && v.open_failures == 0 && v.flush_failures == 0
            && v.enumeration_error.is_none() && v.first_error.is_none()
    });
    let success = contract && complete && report.is_success() && report.first_error == 0
        && restored && lock_ok && report.privileges_status == 0
        && before.iter().all(Option::is_some) && report.bytes_released.is_some();
    let code = if !contract || after.is_none() { 2 } else if success { 0 } else { 1 };
    let regions = report.regions.iter().map(|r| {
        format!(
            r#"{{"key":"{}","attempted":{},"succeeded":{},"status":{},"durationMs":{}}}"#,
            r.key(), r.attempted, r.succeeded, status_json(Some(r.status)), r.duration_ms
        )
    }).collect::<Vec<_>>().join(",");
    let json = format!(
        concat!(
            r#"{{"mask":128,"arch":"{}","exitCode":{},"success":{},"restored":{},"#,
            r#""contractValid":{},"lockReleased":{},"before":{},"after":{},"privilegesStatus":{},"#,
            r#""privilegesRestoreStatus":{},"firstError":{},"memoryReadingsAvailable":{},"#,
            r#""regionCount":{},"succeededCount":{},"failedCount":{},"skippedCount":{},"#,
            r#""regions":[{}],"volumeFlush":{}}}"#
        ),
        NATIVE.0, code, success, restored, contract, lock_ok,
        state_json(Some(before)), state_json(after), status_json(Some(report.privileges_status)),
        status_json(report.privileges_restore_status), status_json(Some(report.first_error)),
        report.bytes_released.is_some(), report.region_count, report.succeeded_count,
        report.failed_count, report.skipped_count, regions,
        report.volume_flush.map_or_else(|| "null".to_owned(), volume_json)
    );
    (code, json)
}

fn refused(reason: &'static str) -> (u8, String) {
    (2, format!(
        r#"{{"mask":128,"success":false,"restored":false,"exitCode":2,"error":"{reason}","regionCount":0,"regions":[],"volumeFlush":null}}"#
    ))
}

fn run() -> (u8, String) {
    if !permitted() { return refused("environment"); }
    let request = CleanupRequest::new(MASK, CleanupSource::Cli);
    let plan = request.plan();
    if plan.effective_mask != MASK || plan.regions != [Region::ModifiedFileCache]
        || plan.unknown_bits != 0 || plan.defaulted || plan.auto_filtered
    {
        return refused("unexpected_plan");
    }
    let Some(token) = Token::open() else { return refused("token_open") };
    let Some(before) = token.snapshot() else { return refused("token_before") };
    if before.iter().any(Option::is_none) { return refused("missing_privilege"); }

    // The only effectful call. The production backend owns the lock, adjusts
    // privileges, flushes volumes, restores privileges and releases the lock.
    let outcome = backend::run_windows_cleanup(|| Ok(request));
    let after = token.snapshot();
    match outcome {
        Ok(report) => result(before, after, report),
        Err(error) => refused(match error {
            WindowsCleanupError::Busy => "busy",
            WindowsCleanupError::LockUnavailable => "lock_unavailable",
            WindowsCleanupError::ElevationRequired => "elevation_required",
            WindowsCleanupError::TokenUnavailable => "token_unavailable",
            WindowsCleanupError::ProfileUnavailable => "profile_unavailable",
        }),
    }
}

fn main() -> ExitCode {
    let (code, json) = run();
    if writeln!(io::stdout().lock(), "{json}").is_err() {
        return ExitCode::from(2);
    }
    ExitCode::from(code)
}
