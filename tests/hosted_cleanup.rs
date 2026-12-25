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
use memreduct_core::{config, g2_lock, win};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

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
    fn FindFirstVolumeW(name: *mut u16, len: u32) -> win::Handle;
    fn FindNextVolumeW(search: win::Handle, name: *mut u16, len: u32) -> i32;
    fn FindVolumeClose(search: win::Handle) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumePathNamesForVolumeNameW(
        name: *const u16, paths: *mut u16, capacity: u32, length: *mut u32,
    ) -> i32;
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
        ("MR_PUSH_BASE", "7c00095f2f95394225682a85825195b908947176"),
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

// Pin the wire format independently of the production output renderer.
const BUSY_JSON: &str = concat!(
    r#"{"command":"clean","success":false,"exitCode":1,"error":"cleanup_busy","#,
    r#""message":"Cleanup skipped: another cleanup owns the global cleanup lock or its state could not be checked.","regions":[]}"#
);
const BINARIES: [&str; 2] = ["memreduct-rs.exe", "memreduct-rs-gui.exe"];

fn exact_busy(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> bool {
    code == Some(1) && stderr.is_empty() && stdout.strip_suffix(b"\r\n") == Some(BUSY_JSON.as_bytes())
}

fn busy_child(dir: &Path, binary: &str) -> Option<String> {
    if g2_lock::cleanup_busy_state() != g2_lock::BusyState::Busy
        || !matches!(win::try_is_elevated(), Ok(true))
    {
        return None;
    }
    // Both Windows-subsystem binaries route these arguments directly to
    // cli_host. No shell, other credentials, elevation prompt or GUI request.
    let mut child = Command::new(dir.join(binary))
        .args(["--clean", "--json"])
        .current_dir(dir)
        .env_remove("MEMREDUCT_DISPOSABLE_PROBE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                // Keep both guards until the child has exited, even on timeout.
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    if !exact_busy(output.status.code(), &output.stdout, &output.stderr)
        || g2_lock::cleanup_busy_state() != g2_lock::BusyState::Busy
    {
        return None;
    }
    // Only the exact checked response can be included in the exported JSON.
    Some(format!(
        r#"{{"binary":"{binary}","exitCode":1,"stderrEmpty":true,"eventAfter":"busy","result":{BUSY_JSON}}}"#
    ))
}

fn busy_check(token: &Token, before: State) -> Option<String> {
    use g2_lock::{AcquireOutcome, BusyState, CleanupLock, cleanup_busy_state};
    let dir = PathBuf::from(std::env::var_os("RUNNER_TEMP")?)
        .join("memreduct-hosted-once").canonicalize().ok()?;
    if std::env::current_exe().ok()?.canonicalize().ok()? != dir.join("hosted_cleanup.exe")
        || std::env::current_dir().ok()?.canonicalize().ok()? != dir
        || cleanup_busy_state() != BusyState::NotPresent
    {
        return None;
    }
    // The launcher already verified both image hashes. Keep the portable
    // marker readable and immutable. Deny reads of this fixture's profile
    // during the two refusals: even a broken lock gate must then hit the
    // preview profile I/O error before executing any region.
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut marker = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
        .open(dir.join(config::PORTABLE_MARKER)).ok()?;
    let mut tag = Vec::new();
    marker.read_to_end(&mut tag).ok()?;
    if tag != b"MemReduct.RustPreview.Profile.v1" { return None; }
    let ini = dir.join(config::PREVIEW_PROFILE_NAME);
    let _profile = OpenOptions::new().read(true).share_mode(0).open(&ini).ok()?;
    if File::open(ini).err()?.raw_os_error() != Some(ERROR_SHARING_VIOLATION) {
        return None;
    }
    let AcquireOutcome::Acquired(mut lock) = CleanupLock::try_acquire().ok()? else { return None };
    let cli = busy_child(&dir, BINARIES[0])?;
    let gui = busy_child(&dir, BINARIES[1])?;
    lock.release().ok()?;
    if cleanup_busy_state() != BusyState::NotBusy { return None; }
    drop(lock);
    if cleanup_busy_state() != BusyState::NotPresent || g2_lock::drop_release_failures() != 0
        || token.snapshot()? != before || !matches!(win::try_is_elevated(), Ok(true))
    {
        return None;
    }
    Some(format!(
        concat!(
            r#"{{"scope":"sameSession","eventBefore":"notPresent","eventHeld":"busy","#,
            r#""eventAfterRelease":"notBusy","eventAfterDrop":"notPresent","#,
            r#""profileBlocked":true,"privilegesUnchanged":true,"cases":[{},{}]}}"#
        ),
        cli, gui
    ))
}

// Inventory is read-only. Keep identifiers and mount paths in memory only,
// so the two snapshots can be compared even if enumeration order changes.
const DRIVE_TYPES: [&str; 7] = [
    "unknown", "noRoot", "removable", "fixed", "remote", "cdrom", "ramdisk",
];

#[derive(PartialEq, Eq)]
struct Volume {
    kind: usize,
    mounts: Vec<Vec<u16>>,
}

type Inventory = BTreeMap<Vec<u16>, Volume>;

impl Volume {
    fn has_letter(&self) -> bool {
        self.mounts.iter().any(|path| matches!(path.as_slice(),
            [65..=90 | 97..=122, 58, 92] // X:\ only, never X:\folder\
        ))
    }
}

fn parse_mounts(mut paths: &[u16]) -> Option<Vec<Vec<u16>>> {
    let mut mounts = Vec::new();
    loop {
        let end = paths.iter().position(|&ch| ch == 0)?;
        if end == 0 {
            mounts.sort_unstable();
            return Some(mounts);
        }
        mounts.push(paths[..end].to_vec());
        paths = &paths[end + 1..];
    }
}

fn volume_mounts(name: &[u16]) -> Option<Vec<Vec<u16>>> {
    const ERROR_MORE_DATA: u32 = 234;
    if name.last() != Some(&0) { return None; }
    let mut paths = vec![u16::MAX; win::MAX_PATH];
    loop {
        let mut length = 0;
        // SAFETY: name is NUL-terminated, paths is writable for its stated
        // length in WCHARs and length is a valid DWORD output.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                name.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut length,
            )
        };
        if ok != 0 { return parse_mounts(&paths); }
        // SAFETY: read the error immediately after the failed query.
        if unsafe { GetLastError() } != ERROR_MORE_DATA
            || length as usize <= paths.len() || length > 1_048_576
        {
            return None;
        }
        paths = vec![u16::MAX; length as usize];
    }
}

struct VolumeSearch(win::Handle);
impl Drop for VolumeSearch {
    fn drop(&mut self) {
        // SAFETY: this is the unique search handle returned by FindFirstVolumeW.
        unsafe { FindVolumeClose(self.0) };
    }
}

fn inventory() -> Option<Inventory> {
    let mut entries = Inventory::new();
    let mut name = [0u16; win::MAX_PATH];
    // SAFETY: name has the supplied capacity in WCHARs.
    let raw = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if raw == win::INVALID_HANDLE_VALUE || raw.is_null() { return None; }
    let search = VolumeSearch(raw);
    loop {
        let end = name.iter().position(|&ch| ch == 0)?;
        if end == 0 || name[end - 1] != u16::from(b'\\') { return None; }
        // SAFETY: the volume GUID root ends with a backslash and a NUL.
        let kind = unsafe { GetDriveTypeW(name.as_ptr()) } as usize;
        if kind >= DRIVE_TYPES.len() { return None; }
        let volume = Volume { kind, mounts: volume_mounts(&name[..=end])? };
        if entries.insert(name[..end].to_vec(), volume).is_some() { return None; }
        // SAFETY: search is live and name has the supplied capacity in WCHARs.
        if unsafe { FindNextVolumeW(search.0, name.as_mut_ptr(), name.len() as u32) } == 0 {
            // SAFETY: distinguish normal completion from an incomplete snapshot.
            return (unsafe { GetLastError() } == win::ERROR_NO_MORE_FILES).then_some(entries);
        }
    }
}

fn inventory_json(
    before: &Inventory, after: Option<&Inventory>, backend: Option<win::VolumeFlushReport>,
) -> String {
    let stable = !before.is_empty() && after == Some(before);
    // Production reports aggregate counters, not per-volume events. Infer
    // coverage only for a complete success bracketed by identical snapshots.
    let matched = stable && backend.is_some_and(|v| {
        v.volumes_seen as usize == before.len() && v.volumes_opened == v.volumes_seen
            && v.volumes_flushed == v.volumes_seen && v.open_failures == 0 && v.flush_failures == 0
            && v.enumeration_error.is_none() && v.first_error.is_none()
    });
    let mut counts = [[0usize; 2]; DRIVE_TYPES.len()];
    for volume in before.values() {
        counts[volume.kind][usize::from(volume.has_letter())] += 1;
    }
    let types = counts.iter().enumerate().filter(|(_, row)| **row != [0, 0])
        .map(|(i, row)| format!(
            r#"{{"type":"{}","withLetter":{},"withoutLetter":{}}}"#, DRIVE_TYPES[i], row[1], row[0],
        )).collect::<Vec<_>>().join(",");
    let group = |column: usize| {
        let volumes = counts.iter().map(|row| row[column]).sum::<usize>();
        let kinds = counts.iter().filter(|row| row[column] > 0).count();
        let covered = if matched && volumes > 0 { volumes.to_string() } else { "null".to_owned() };
        format!(
            r#"{{"count":{volumes},"driveTypes":{kinds},"inferredOpened":{covered},"inferredFlushed":{covered}}}"#
        )
    };
    format!(
        concat!(
            r#"{{"beforeCount":{},"afterCount":{},"stable":{},"matchedBackend":{},"#,
            r#""withLetter":{},"withoutLetter":{},"byType":[{}]}}"#
        ),
        before.len(), after.map_or_else(|| "null".to_owned(), |v| v.len().to_string()),
        stable, matched, group(1), group(0), types,
    )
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

fn result(
    before: State, after: Option<State>, report: CleanReport,
    volumes_before: &Inventory, volumes_after: Option<&Inventory>, busy: &str,
) -> (u8, String) {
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
            r#""regions":[{}],"volumeFlush":{},"volumeInventory":{},"busyCheck":{}}}"#
        ),
        NATIVE.0, code, success, restored, contract, lock_ok,
        state_json(Some(before)), state_json(after), status_json(Some(report.privileges_status)),
        status_json(report.privileges_restore_status), status_json(Some(report.first_error)),
        report.bytes_released.is_some(), report.region_count, report.succeeded_count,
        report.failed_count, report.skipped_count, regions,
        report.volume_flush.map_or_else(|| "null".to_owned(), volume_json),
        inventory_json(volumes_before, volumes_after, report.volume_flush.filter(|_| contract)),
        busy,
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
    let Some(busy) = busy_check(&token, before) else { return refused("busy_check") };
    let Some(volumes_before) = inventory() else { return refused("volume_inventory_before") };

    // The only intended cleanup. The production backend owns the lock, adjusts
    // privileges, flushes volumes, restores privileges and releases the lock.
    let outcome = backend::run_windows_cleanup(|| Ok(request));
    let after = token.snapshot();
    match outcome {
        Ok(report) => result(before, after, report, &volumes_before, inventory().as_ref(), &busy),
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

#[cfg(test)]
mod tests {
    use super::*;
    use memreduct_core::plan::{self, FakeBackend};

    #[test]
    fn busy_output_matches_production_and_rejects_other_failures() {
        use memreduct_core::output::{self, CleanupLockProblem, OutputStyle};
        let render = |problem| output::clean_lock_problem_output(problem, OutputStyle::new(false, true));
        let busy = render(CleanupLockProblem::Busy);
        assert_eq!(busy.stream, Some(output::Stream::Stdout));
        let text = busy.text.as_bytes();
        assert!(exact_busy(Some(u8::from(busy.exit).into()), text, b""));
        for code in [None, Some(0), Some(2), Some(3)] {
            assert!(!exact_busy(code, text, b""));
        }
        assert!(!exact_busy(Some(1), text, b"warning"));
        assert!(!exact_busy(Some(1), BUSY_JSON.as_bytes(), b""));
        assert!(!exact_busy(Some(1), render(CleanupLockProblem::Unavailable).text.as_bytes(), b""));
        assert!(!exact_busy(Some(1), busy.text.replace("[]", "[{}]").as_bytes(), b""));
        assert!(!exact_busy(Some(1), busy.text.replace("false", "true").as_bytes(), b""));
    }

    fn sample() -> Inventory {
        BTreeMap::from([
            (vec![1], Volume { kind: 3, mounts: vec![r"X:\".encode_utf16().collect()] }),
            (vec![2], Volume { kind: 3, mounts: vec![r"X:\private\".encode_utf16().collect()] }),
            (vec![3], Volume { kind: 2, mounts: vec![] }),
        ])
    }

    fn complete() -> win::VolumeFlushReport {
        win::VolumeFlushReport {
            volumes_seen: 3, volumes_opened: 3, volumes_flushed: 3, ..Default::default()
        }
    }

    #[test]
    fn only_a_drive_root_is_a_letter_and_malformed_mount_lists_fail() {
        for (paths, expected) in [
            ("\0", false), ("X:\\mount\\\0\0", false),
            ("X:\\mount\\\0b:\\\0\0", true), ("2:\\\0\0", false),
        ] {
            let mounts = parse_mounts(&paths.encode_utf16().collect::<Vec<_>>()).unwrap();
            assert_eq!(Volume { kind: 3, mounts }.has_letter(), expected);
        }
        assert!(parse_mounts(&[]).is_none());
        assert!(parse_mounts(&[65, 58, 92, 0]).is_none());
    }

    #[test]
    fn coverage_requires_stable_identity_and_complete_counts_without_leaking_paths() {
        let before = sample();
        let json = inventory_json(&before, Some(&before), Some(complete()));
        assert!(json.contains(r#""matchedBackend":true"#));
        assert!(json.contains(r#""withLetter":{"count":1,"driveTypes":1,"inferredOpened":1,"inferredFlushed":1}"#));
        assert!(json.contains(r#""withoutLetter":{"count":2,"driveTypes":2,"inferredOpened":2,"inferredFlushed":2}"#));
        assert!(!json.contains("private") && !json.contains("X:") && !json.contains('\\'));

        let mut changed = sample();
        let old = changed.remove(&vec![1]).unwrap();
        changed.insert(vec![4], old);
        let smaller = win::VolumeFlushReport {
            volumes_seen: 2, volumes_opened: 2, volumes_flushed: 2, ..Default::default()
        };
        for (after, backend) in [
            (Some(&changed), Some(complete())), (None, Some(complete())),
            (Some(&before), Some(smaller)), (Some(&before), None),
        ] {
            let json = inventory_json(&before, after, backend);
            assert!(json.contains(r#""matchedBackend":false"#));
            assert_eq!(json.matches(r#""inferredFlushed":null"#).count(), 2);
        }
    }

    #[test]
    fn missing_drive_class_is_not_positive_evidence() {
        let mut before = sample();
        before.get_mut(&vec![1]).unwrap().mounts.clear();
        let json = inventory_json(&before, Some(&before), Some(complete()));
        assert!(json.contains(r#""withLetter":{"count":0,"driveTypes":0,"inferredOpened":null,"inferredFlushed":null}"#));
    }

    #[test]
    fn simulated_enumeration_open_and_flush_failures_do_not_identify_a_class() {
        let before = sample();
        let denied = win::ntstatus_from_win32(win::ERROR_ACCESS_DENIED);
        let interrupted = Some(win::Win32Error(win::ERROR_INVALID_HANDLE));
        for volumes in [
            win::VolumeFlushReport { enumeration_error: interrupted, ..complete() },
            win::VolumeFlushReport {
                volumes_opened: 2, volumes_flushed: 2, open_failures: 1,
                first_error: Some(denied), ..complete()
            },
            win::VolumeFlushReport {
                volumes_flushed: 2, flush_failures: 1,
                first_error: Some(win::STATUS_UNSUCCESSFUL), ..complete()
            },
            win::VolumeFlushReport {
                volumes_opened: 2, volumes_flushed: 1, open_failures: 1, flush_failures: 1,
                first_error: Some(denied), enumeration_error: interrupted, ..complete()
            },
        ] {
            let plan = CleanupRequest::new(MASK, CleanupSource::Cli).plan();
            let mut simulated = FakeBackend::all_fail(volumes.status() as u32);
            let mut report = plan::execute(&plan, &mut simulated);
            report.record_privilege_restore(0);
            report.volume_flush = Some(volumes);
            assert_eq!(simulated.calls(), &[Region::ModifiedFileCache]);
            assert!(valid_contract(&report));
            assert_eq!(report.first_error, volumes.status() as u32);
            let json = inventory_json(&before, Some(&before), report.volume_flush);
            assert!(json.contains(r#""matchedBackend":false"#));
            assert_eq!(json.matches(r#""inferredOpened":null"#).count(), 2);
            assert_eq!(json.matches(r#""inferredFlushed":null"#).count(), 2);
            report.first_error = 0;
            assert!(!valid_contract(&report));
        }
    }
}
