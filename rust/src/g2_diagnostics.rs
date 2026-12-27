//! Opt-in desktop diagnostics. The host gates these calls on the separate
//! diagnostics setting. No timer, worker, profile contents or UI text here.
//! Each event is a single UTF-8 JSON line. Times other than unix_ms are
//! monotonic milliseconds relative to this process's origin.

use std::fmt::Write as _;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::g2_coordinator::{AcceptedCompletion, StartFailure};
use crate::output::json_string;
use crate::plan::CleanReport;
use crate::status::AttemptOutcome;

const LIMIT: u64 = 1024 * 1024;
const HEADER: &str = r#"{"schema":2,"event":""#;

/// Schema 1 readers require their own prefix. Never append to, truncate
/// or migrate their file, even when it is full or inaccessible.
pub(crate) fn path(profile: &Path) -> PathBuf {
    profile.with_extension("diagnostics.v2.jsonl")
}

pub(crate) fn append_enabled(profile: &Path) -> io::Result<()> {
    append(profile, header("diagnostic_enabled"))
}

/// An explicit write check is neither a settings change nor a cleanup.
pub(crate) fn append_check(profile: &Path) -> io::Result<()> {
    append(profile, header("diagnostic_check"))
}

pub(crate) fn append_start_failure(
    profile: &Path,
    is_auto: bool,
    reason: StartFailure,
    history_saved: Option<bool>,
) -> io::Result<()> {
    let attempt = (!reason.is_busy()).then_some(AttemptOutcome::Failure);
    append(profile, result_header(
        "cleanup_start_failure", is_auto, attempt, Some(reason), history_saved,
    ))
}

pub(crate) fn append_completion(
    profile: &Path,
    completion: &AcceptedCompletion,
    finished_ms: u64,
    history_saved: Option<bool>,
) -> io::Result<()> {
    let job = completion.job;
    let mut line = result_header(
        "cleanup_completion", job.is_auto(), completion.attempt_outcome,
        completion.not_started, history_saved,
    );
    let _ = write!(
        line,
        r#","job_id":{},"generation":{},"started_ms":{},"finished_ms":{finished_ms},"duration_ms":{},"triggers":{{"interval":{},"threshold":{}}},"report":"#,
        job.id, job.generation, job.started_ms, nullable(finished_ms.checked_sub(job.started_ms)),
        job.triggers.interval, job.triggers.threshold,
    );
    if let Some(report) = &completion.report {
        write_report(&mut line, report);
    } else {
        line.push_str("null");
    }
    append(profile, line)
}

fn header(event: &'static str) -> String {
    let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    format!(r#"{HEADER}{event}","unix_ms":{unix_ms},"version":{}"#, json_string(crate::VERSION))
}

fn result_header(
    event: &'static str,
    is_auto: bool,
    attempt: Option<AttemptOutcome>,
    not_started: Option<StartFailure>,
    history_saved: Option<bool>,
) -> String {
    let source = if is_auto { "auto" } else { "manual" };
    let outcome = match attempt {
        Some(AttemptOutcome::Success) => r#""success""#,
        Some(AttemptOutcome::Failure) => r#""failure""#,
        None => "null",
    };
    let reason = match not_started {
        Some(StartFailure::ThreadStart) => r#""thread_start""#,
        Some(StartFailure::NotElevated) => r#""not_elevated""#,
        Some(StartFailure::LockBusy) => r#""lock_busy""#,
        Some(StartFailure::Other) => r#""other""#,
        None => "null",
    };
    format!(
        r#"{},"source":"{source}","attempt":{outcome},"not_started":{reason},"history_saved":{}"#,
        header(event), nullable(history_saved),
    )
}

// Missing samples and unavailable statuses must not look like measured zeroes.
fn nullable(value: Option<impl std::fmt::Display>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| v.to_string())
}

fn status(value: Option<u32>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| format!(r#""0x{v:08X}""#))
}

fn write_report(line: &mut String, report: &CleanReport) {
    let _ = write!(
        line,
        r#"{{"requested_mask":{},"effective_mask":{},"completed":{},"elevation_required":{},"region_count":{},"succeeded_count":{},"failed_count":{},"skipped_count":{}"#,
        report.requested_mask, report.effective_mask, report.completed, report.elevation_required,
        report.region_count, report.succeeded_count, report.failed_count, report.skipped_count,
    );
    let _ = write!(
        line,
        r#","bytes_before":{},"bytes_after":{},"bytes_released":{}"#,
        nullable(report.bytes_before), nullable(report.bytes_after), nullable(report.bytes_released),
    );
    // Keep raw pairs even if the driver returned inconsistent numbers. The
    // corresponding used value and the signed delta are then unavailable.
    let _ = write!(
        line,
        r#","total_before":{},"available_before":{},"total_after":{},"available_after":{},"available_delta":{}"#,
        nullable(report.memory_before.map(|m| m.total)), nullable(report.memory_before.map(|m| m.available)),
        nullable(report.memory_after.map(|m| m.total)), nullable(report.memory_after.map(|m| m.available)),
        nullable(report.available_delta()),
    );
    let _ = write!(
        line,
        r#","privileges_status":"0x{:08X}","privileges_restore_status":{},"first_error":"0x{:08X}","regions":["#,
        report.privileges_status, status(report.privileges_restore_status), report.first_error,
    );
    for (index, region) in report.regions.iter().enumerate() {
        if index != 0 {
            line.push(',');
        }
        let _ = write!(
            line,
            r#"{{"key":{},"attempted":{},"succeeded":{},"status":"0x{:08X}","duration_ms":{}}}"#,
            json_string(region.key()), region.attempted, region.succeeded, region.status,
            region.duration_ms,
        );
    }
    line.push_str(r#"],"volume_flush":"#);
    if let Some(volume) = report.volume_flush {
        let _ = write!(
            line,
            r#"{{"seen":{},"opened":{},"flushed":{},"open_failures":{},"flush_failures":{},"first_error":{},"enumeration_error":{}}}"#,
            volume.volumes_seen, volume.volumes_opened, volume.volumes_flushed, volume.open_failures,
            volume.flush_failures, status(volume.first_error.map(|code| code as u32)),
            nullable(volume.enumeration_error.map(|error| error.code())),
        );
    } else {
        line.push_str("null");
    }
    line.push('}');
}

fn append(profile: &Path, mut line: String) -> io::Result<()> {
    line.push_str("}\n");
    let mut file = destination::open(profile)?;
    let len = file.metadata()?.len();
    if len.saturating_add(line.len() as u64) > LIMIT {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "Diagnostics limit reached (1 MiB)."));
    }
    // Avoid mixing our entries with an unrelated file or an interrupted
    // write. Read only the signature and the final byte via the same handle.
    if len != 0 {
        let mut signature = [0; HEADER.len()];
        let mut last = [0];
        file.rewind()?;
        file.read_exact(&mut signature)?;
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if signature != HEADER.as_bytes() || last != [b'\n'] {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Unknown or incomplete diagnostics file."));
        }
    }
    file.write_all(line.as_bytes())
}

// The GUI can run elevated. Check the actual handle before writing; never
// truncate, rename or delete anything at a path supplied by the environment.
#[allow(unsafe_code)]
mod destination {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use std::path::{Component, Path, Prefix};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_STANDARD_INFO_CLASS: i32 = 1;

    #[repr(C)]
    #[derive(Default)]
    struct FileStandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        number_of_links: u32,
        delete_pending: u8,
        directory: u8,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn GetFileInformationByHandleEx(
            file: RawHandle, class: i32, info: *mut FileStandardInfo, size: u32,
        ) -> i32;
    }

    fn invalid() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, "Expected a regular local diagnostics file without links.")
    }

    pub(super) fn open(profile: &Path) -> io::Result<File> {
        let mut parts = profile.components();
        let Some(Component::Prefix(prefix)) = parts.next() else { return Err(invalid()); };
        let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
            return Err(invalid());
        };
        if parts.next() != Some(Component::RootDir)
            || profile.extension() != Some(std::ffi::OsStr::new("ini"))
            || !parts.all(|part| matches!(
                part, Component::Normal(s) if !s.as_encoded_bytes().contains(&b':')
                    && !s.as_encoded_bytes().ends_with(b".") && !s.as_encoded_bytes().ends_with(b" ")
            ))
        {
            return Err(invalid());
        }
        let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: root is a NUL-terminated drive root, live for this call.
        let drive = unsafe { GetDriveTypeW(root.as_ptr()) };
        if !matches!(drive, 2 | 3 | 6) { // removable, fixed or RAM disk
            return Err(invalid());
        }

        // Keep ancestors open without delete sharing until the file handle
        // is acquired. Check each component before opening the next one.
        let mut parents = Vec::new();
        let ancestors: Vec<_> = profile.ancestors().skip(1).collect();
        for dir in ancestors.into_iter().rev().skip(1) {
            let handle = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(dir)?;
            let metadata = handle.metadata()?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(invalid());
            }
            parents.push(handle);
        }
        let file = OpenOptions::new().read(true).append(true).create(true)
            .share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(super::path(profile))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid());
        }
        let mut info = FileStandardInfo::default();
        // SAFETY: file owns the live handle and info is the complete writable
        // FILE_STANDARD_INFO buffer for this synchronous query.
        let ok = unsafe {
            GetFileInformationByHandleEx(file.as_raw_handle(), FILE_STANDARD_INFO_CLASS,
                &mut info, std::mem::size_of::<FileStandardInfo>() as u32)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.number_of_links != 1 || info.delete_pending != 0 {
            return Err(invalid());
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g2_coordinator::{ActiveJob, JobSource};
    use crate::plan::{self, CleanupRequest, CleanupSource, FakeBackend, PhysicalMemory};
    use crate::status::Triggers;
    use crate::{mask, win};
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::{OpenOptionsExt, symlink_dir};
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch {
        dir: PathBuf,
        profile: PathBuf,
        log: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "memreduct-diagnostics-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            let profile = dir.join("private-name.ini");
            let log = dir.join("private-name.diagnostics.v2.jsonl");
            Self { dir, profile, log }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.profile);
            let _ = fs::remove_file(self.profile.with_extension("diagnostics.jsonl"));
            let _ = fs::remove_file(&self.log);
            let _ = fs::remove_dir(self.dir.join("link"));
            let _ = fs::remove_dir(&self.dir);
        }
    }

    fn accepted() -> AcceptedCompletion {
        let plan = CleanupRequest::new(mask::WORKING_SET, CleanupSource::Manual).plan();
        let mut report = plan::execute(&plan, &mut FakeBackend::all_success());
        report.set_memory_bounds(Some(0), None);
        AcceptedCompletion {
            job: ActiveJob {
                id: 8, generation: 3, source: JobSource::Manual,
                triggers: Triggers::default(), started_ms: 100,
            },
            report: Some(report),
            not_started: None,
            attempt_outcome: Some(AttemptOutcome::Success),
            auto: None,
            auto_history: None,
        }
    }

    #[test]
    fn private_profile_and_legacy_log_are_separate_from_one_json_line_per_event() {
        let temp = Scratch::new();
        fs::write(&temp.profile, b"private-contents").unwrap();
        append_enabled(&temp.profile).unwrap();
        append_completion(&temp.profile, &accepted(), 123, Some(true)).unwrap();
        append_start_failure(&temp.profile, true, StartFailure::ThreadStart, Some(false)).unwrap();

        assert_eq!(fs::read(&temp.profile).unwrap(), b"private-contents");
        assert!(!temp.profile.with_extension("cleanup.log").exists());
        let text = fs::read_to_string(&temp.log).unwrap();
        assert!(!text.contains("private") && !text.contains("memreduct-diagnostics-"));
        assert!(text.ends_with("}\n"));
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        for (line, event) in lines.iter().zip(["diagnostic_enabled", "cleanup_completion", "cleanup_start_failure"]) {
            let prefix = format!("{HEADER}{event}\",\"unix_ms\":");
            let (time, rest) = line.strip_prefix(&prefix).unwrap().split_once(',').unwrap();
            assert!(time.parse::<u64>().unwrap() > 0);
            assert!(rest.starts_with(&format!(r#""version":"{}""#, crate::VERSION)));
        }
        assert!(lines[1].ends_with(concat!(
            r#","source":"manual","attempt":"success","not_started":null,"history_saved":true,"job_id":8,"generation":3,"started_ms":100,"finished_ms":123,"duration_ms":23,"triggers":{"interval":false,"threshold":false},"report":{"requested_mask":1,"effective_mask":1,"completed":true,"elevation_required":false,"region_count":1,"succeeded_count":1,"failed_count":0,"skipped_count":0,"#,
            r#""bytes_before":0,"bytes_after":null,"bytes_released":null,"total_before":null,"available_before":null,"total_after":null,"available_after":null,"available_delta":null,"#,
            r#""privileges_status":"0x00000000","privileges_restore_status":null,"first_error":"0x00000000","regions":[{"key":"workingSet","attempted":true,"succeeded":true,"status":"0x00000000","duration_ms":1}],"volume_flush":null}}"#,
        )));
        assert!(lines[2].ends_with(
            r#","source":"auto","attempt":"failure","not_started":"thread_start","history_saved":false}"#
        ));
    }

    #[test]
    fn upgrade_reopen_and_rollback_keep_each_schema_in_its_own_file() {
        let temp = Scratch::new();
        let v1_path = temp.profile.with_extension("diagnostics.jsonl");
        let v1_line = "{\"schema\":1,\"event\":\"diagnostic_enabled\"}\n";
        assert_eq!(path(&temp.profile), temp.log);
        assert_ne!(v1_path, temp.log);
        fs::write(&v1_path, v1_line).unwrap();
        append_check(&temp.profile).unwrap();
        let v2 = fs::read_to_string(&temp.log).unwrap();
        assert!(v2.starts_with(r#"{"schema":2,"event":"diagnostic_check","unix_ms":"#));
        assert!(v2.ends_with(&format!(",\"version\":\"{}\"}}\n", crate::VERSION)));
        assert_eq!(v2.lines().count(), 1);
        assert!(!v2.contains("job_id") && !v2.contains("attempt") && !v2.contains("report"));
        assert_eq!(fs::read_to_string(&v1_path).unwrap(), v1_line);

        // Simulate the old writer after rollback, then reopen the updated
        // writer. No old record can change the new file or block its use.
        OpenOptions::new().append(true).open(&v1_path).unwrap().write_all(v1_line.as_bytes()).unwrap();
        assert_eq!(fs::read_to_string(&temp.log).unwrap(), v2);
        append_enabled(&temp.profile).unwrap();
        let reopened = fs::read_to_string(&temp.log).unwrap();
        assert!(reopened.starts_with(&v2));
        assert!(reopened[v2.len()..].starts_with(r#"{"schema":2,"event":"diagnostic_enabled""#));
        assert_eq!(fs::read_to_string(&v1_path).unwrap(), v1_line.repeat(2));
    }

    #[test]
    fn full_unavailable_or_misplaced_v1_never_gets_a_v2_record() {
        let temp = Scratch::new();
        let v1_path = temp.profile.with_extension("diagnostics.jsonl");
        let v1 = "{\"schema\":1,\"event\":\"diagnostic_enabled\"}\n";
        let full = format!("{}{}\n", v1.trim_end(), " ".repeat(LIMIT as usize - v1.len()));
        assert_eq!(full.len() as u64, LIMIT);
        fs::write(&v1_path, &full).unwrap();
        {
            let _lock = OpenOptions::new().read(true).share_mode(0).open(&v1_path).unwrap();
            append_check(&temp.profile).unwrap();
        }
        assert_eq!(fs::read_to_string(&v1_path).unwrap(), full);
        fs::write(&temp.log, v1).unwrap();
        assert_eq!(append_check(&temp.profile).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&temp.log).unwrap(), v1);
    }

    #[test]
    fn v2_records_raw_physical_bytes_and_unclipped_signed_changes() {
        let mut report = accepted().report.unwrap();
        let pair = |total, available| Some(PhysicalMemory { total, available });
        for (before, after, expected) in [
            (pair(8, 2), pair(10, 3), r#""bytes_before":6,"bytes_after":7,"bytes_released":0,"total_before":8,"available_before":2,"total_after":10,"available_after":3,"available_delta":1,"#),
            (pair(10, 3), pair(8, 2), r#""bytes_before":7,"bytes_after":6,"bytes_released":1,"total_before":10,"available_before":3,"total_after":8,"available_after":2,"available_delta":-1,"#),
            (pair(1, 0), pair(2, 0), r#""bytes_before":1,"bytes_after":2,"bytes_released":0,"total_before":1,"available_before":0,"total_after":2,"available_after":0,"available_delta":0,"#),
            (None, pair(2, 0), r#""bytes_before":null,"bytes_after":2,"bytes_released":null,"total_before":null,"available_before":null,"total_after":2,"available_after":0,"available_delta":null,"#),
            (pair(2, 0), pair(1, 2), r#""bytes_before":2,"bytes_after":null,"bytes_released":null,"total_before":2,"available_before":0,"total_after":1,"available_after":2,"available_delta":null,"#),
            (pair(0, 0), pair(1, 1), r#""bytes_before":null,"bytes_after":0,"bytes_released":null,"total_before":0,"available_before":0,"total_after":1,"available_after":1,"available_delta":null,"#),
            (pair(u64::MAX, u64::MAX), pair(1, 0), r#""available_delta":-18446744073709551615,"#),
        ] {
            report.set_memory_samples(before, after);
            let mut json = String::new();
            write_report(&mut json, &report);
            assert!(json.contains(expected), "{json}");
        }
    }

    #[test]
    fn busy_auto_job_has_no_attempt_history_or_fabricated_measurements() {
        let temp = Scratch::new();
        let mut completion = accepted();
        completion.job.source = JobSource::Auto;
        completion.job.triggers = Triggers { interval: true, threshold: true };
        completion.attempt_outcome = None;
        completion.not_started = Some(StartFailure::LockBusy);
        completion.report = None;
        append_completion(&temp.profile, &completion, 100, None).unwrap();
        let text = fs::read_to_string(&temp.log).unwrap();
        assert!(text.contains(r#""source":"auto","attempt":null,"not_started":"lock_busy","history_saved":null"#));
        assert!(text.trim_end().ends_with(r#""duration_ms":0,"triggers":{"interval":true,"threshold":true},"report":null}"#));
    }

    #[test]
    fn mixed_report_preserves_skips_privilege_and_volume_errors_and_memory_growth() {
        let plan = CleanupRequest::new(mask::FULL, CleanupSource::Manual).plan();
        let mut report = plan::execute(&plan, &mut FakeBackend::mixed());
        report.set_memory_bounds(Some(0), Some(4096));
        report.privileges_status = 0x106;
        report.record_privilege_restore(0xC000_0001);
        report.volume_flush = Some(win::VolumeFlushReport {
            volumes_seen: 3, volumes_opened: 2, volumes_flushed: 1, open_failures: 1, flush_failures: 1,
            first_error: Some(0xC000_0022u32 as i32), enumeration_error: Some(win::Win32Error(5)),
        });
        let mut json = String::new();
        write_report(&mut json, &report);
        assert!(json.contains(r#""succeeded_count":4,"failed_count":2,"skipped_count":2"#));
        assert!(json.contains(r#""bytes_before":0,"bytes_after":4096,"bytes_released":0"#));
        assert!(json.contains(r#""privileges_status":"0x00000106","privileges_restore_status":"0xC0000001","first_error":"0xC0000022""#));
        assert_eq!(json.matches(r#""key":"#).count(), 8);
        assert!(json.contains(r#""key":"modifiedPageList","attempted":false,"succeeded":false,"status":"0xC00000BB","duration_ms":0"#));
        assert!(json.ends_with(r#""volume_flush":{"seen":3,"opened":2,"flushed":1,"open_failures":1,"flush_failures":1,"first_error":"0xC0000022","enumeration_error":5}}"#));
    }

    #[test]
    fn exact_limit_fits_and_the_next_record_cannot_truncate_or_overflow_it() {
        let temp = Scratch::new();
        let line = header("diagnostic_enabled");
        let mut existing = line.clone();
        existing.push_str(&" ".repeat(LIMIT as usize - 2 * (line.len() + 2)));
        existing.push_str("}\n");
        fs::write(&temp.log, existing.as_bytes()).unwrap();
        append(&temp.profile, line.clone()).unwrap();
        existing.push_str(&line);
        existing.push_str("}\n");
        assert_eq!(existing.len() as u64, LIMIT);
        assert_eq!(append_enabled(&temp.profile).unwrap_err().kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(fs::read_to_string(&temp.log).unwrap(), existing);
    }

    #[test]
    fn rejects_non_local_names_foreign_files_incomplete_tails_and_competing_writers() {
        let temp = Scratch::new();
        for name in [r"relative.ini", r"\\server\share\file.ini", r"C:\folder\..\file.ini", r"C:\file:stream.ini"] {
            assert_eq!(append_enabled(Path::new(name)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        let missing = temp.dir.join("missing");
        assert!(append_enabled(&missing.join("profile.ini")).is_err());
        assert!(!missing.exists());
        for data in ["unrelated contents that end in a newline\n", HEADER] {
            fs::write(&temp.log, data).unwrap();
            assert!(append_enabled(&temp.profile).is_err());
            assert_eq!(fs::read_to_string(&temp.log).unwrap(), data);
        }
        fs::write(&temp.log, b"").unwrap();
        let _owner = OpenOptions::new().write(true).share_mode(0).open(&temp.log).unwrap();
        assert!(append_enabled(&temp.profile).is_err());
    }

    #[test]
    fn hard_link_to_an_empty_file_is_rejected_before_the_first_write() {
        let temp = Scratch::new();
        fs::write(&temp.profile, b"").unwrap();
        fs::hard_link(&temp.profile, &temp.log).unwrap();
        assert_eq!(append_enabled(&temp.profile).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::metadata(&temp.profile).unwrap().len(), 0);
    }

    #[test]
    fn rejects_a_redirected_parent_when_the_host_permits_test_symlinks() {
        let temp = Scratch::new();
        let target = Scratch::new();
        let link = temp.dir.join("link");
        match symlink_dir(&target.dir, &link) {
            Err(error) if error.raw_os_error() == Some(1314) => return, // ERROR_PRIVILEGE_NOT_HELD
            result => result.unwrap(),
        }
        assert!(append_enabled(&link.join("private-name.ini")).is_err());
        assert!(!target.log.exists());
    }
}
