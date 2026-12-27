//! Real Windows backend for the G1 cleanup plan.
//!
//! This module contains no `unsafe` and no Win32 declarations. It maps each
//! [`Region`] of the ordered plan to the already-reviewed safe wrappers in
//! [`crate::win`] and mirrors the OS gates of `_app_memoryclean` in
//! `src/main.c`: the registry region requires Windows 8.1+, combining memory
//! lists requires Windows 10+.
//!
//! Calling [`CleanBackend::clean_region`] on this backend performs a real
//! system operation. Unit tests use `plan::FakeBackend`; this module is only
//! exercised by the explicitly elevated, isolated cleanup stand.

use std::time::Instant;

use crate::g2_lock::{self, AcquireOutcome};
use crate::mask::Region;
use crate::plan::{self, CleanBackend, CleanReport, CleanupRequest, PhysicalMemory, RegionOutcome};
use crate::win;

/// A cleanup that could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsCleanupError {
    ElevationRequired,
    TokenUnavailable,
    Busy,
    LockUnavailable,
    ProfileUnavailable,
}

/// Run a production cleanup on the calling thread under the Global lock.
///
/// The request is built only after the elevation and lock gates. Privilege
/// adjustment is best-effort, as are individual regions, and the previous
/// privilege state is restored before the lock is released.
pub fn run_windows_cleanup(
    request: impl FnOnce() -> Result<CleanupRequest, WindowsCleanupError>,
) -> Result<CleanReport, WindowsCleanupError> {
    run_windows_cleanup_with_progress(request, |_, _, _| {})
}

/// Like [`run_windows_cleanup`], with a notification immediately before each
/// region (one-based index, count, region). This runs on the worker under
/// the cleanup lock and privilege guard. Do not block or wait for the UI.
pub fn run_windows_cleanup_with_progress(
    request: impl FnOnce() -> Result<CleanupRequest, WindowsCleanupError>,
    on_region: impl FnMut(usize, usize, Region),
) -> Result<CleanReport, WindowsCleanupError> {
    run_cleanup(&mut WindowsBackend::new(), request, on_region)
}

// Keep the real entry point and the side-effect-free tests on the same path.
// The lock and privilege guards own their resources independently of the
// backend, so the former remains alive even during a failed restore.
trait CleanupSession: CleanBackend {
    type Lock;
    type Privileges;
    fn elevated(&self) -> Result<bool, win::Win32Error>;
    fn acquire(&self) -> Result<Self::Lock, WindowsCleanupError>;
    fn physical_memory(&self) -> Option<PhysicalMemory>;
    fn enable(&self) -> Result<(Self::Privileges, u32), u32>;
    fn restore(&self, privileges: Self::Privileges) -> u32;
    fn volume_report(&self) -> Option<win::VolumeFlushReport>;
}

fn run_cleanup<B: CleanupSession>(
    backend: &mut B,
    request: impl FnOnce() -> Result<CleanupRequest, WindowsCleanupError>,
    on_region: impl FnMut(usize, usize, Region),
) -> Result<CleanReport, WindowsCleanupError> {
    match backend.elevated() {
        Ok(true) => {}
        Ok(false) => return Err(WindowsCleanupError::ElevationRequired),
        Err(_) => return Err(WindowsCleanupError::TokenUnavailable),
    }

    let _cleanup_lock = backend.acquire()?;
    let ordered = request()?.plan();
    if ordered.is_empty() {
        return Ok(plan::execute(&ordered, backend));
    }
    let before = backend.physical_memory();
    let privileges = backend.enable();
    let mut report = plan::execute_with_progress(&ordered, &plan::ExecutionContext::default(), backend, on_region);
    report.set_memory_samples(before, backend.physical_memory());
    report.volume_flush = backend.volume_report();
    match privileges {
        Ok((guard, status)) => {
            report.privileges_status = status;
            report.record_privilege_restore(backend.restore(guard));
        }
        Err(status) => report.privileges_status = status,
    }
    Ok(report)
}

impl CleanupSession for WindowsBackend {
    type Lock = g2_lock::CleanupLock;
    type Privileges = win::PrivilegeGuard;

    fn elevated(&self) -> Result<bool, win::Win32Error> {
        win::try_is_elevated()
    }

    fn acquire(&self) -> Result<Self::Lock, WindowsCleanupError> {
        match g2_lock::try_acquire_cleanup() {
            Ok(AcquireOutcome::Acquired(lock) | AcquireOutcome::Abandoned(lock)) => Ok(lock),
            Ok(AcquireOutcome::Busy | AcquireOutcome::BusyOrUnknown) => Err(WindowsCleanupError::Busy),
            Ok(AcquireOutcome::NotPresent) | Err(_) => Err(WindowsCleanupError::LockUnavailable),
        }
    }

    fn physical_memory(&self) -> Option<PhysicalMemory> {
        let memory = win::global_memory_status().ok()?;
        Some(PhysicalMemory { total: memory.total_phys, available: memory.avail_phys })
    }

    fn enable(&self) -> Result<(Self::Privileges, u32), u32> {
        let guard = win::enable_cleanup_privileges().map_err(|status| status as u32)?;
        let status = guard.status() as u32;
        Ok((guard, status))
    }

    fn restore(&self, privileges: Self::Privileges) -> u32 {
        privileges.restore() as u32
    }

    fn volume_report(&self) -> Option<win::VolumeFlushReport> {
        self.volume_flush
    }
}

/// Adapter from the pure cleanup plan to the Windows API wrappers.
///
/// The caller must hold the cleanup privileges (`win::enable_cleanup_privileges`)
/// when available, the Global lock and an elevated token before calling it.
/// See [`run_windows_cleanup`] for the production entry point.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsBackend {
    volume_flush: Option<win::VolumeFlushReport>,
}

impl WindowsBackend {
    /// Create the Windows backend without touching the system.
    pub const fn new() -> Self {
        Self { volume_flush: None }
    }
}

fn region_supported(region: Region, windows_81: impl FnOnce() -> bool, windows_10: impl FnOnce() -> bool) -> bool {
    match region {
        Region::RegistryCache => windows_81(),
        Region::CombineMemoryLists => windows_10(),
        _ => true,
    }
}

impl CleanBackend for WindowsBackend {
    fn clean_region(&mut self, region: Region) -> RegionOutcome {
        // Match C: older systems skip these two regions (not an error), and
        // the caller records STATUS_NOT_SUPPORTED with zero duration.
        if !region_supported(region, win::is_windows_8_1_or_newer, win::is_windows_10_or_newer) {
            return RegionOutcome::skipped();
        }

        let started = Instant::now();
        let status = match region {
            Region::WorkingSet => win::empty_working_sets(),
            Region::SystemFileCache => win::flush_system_file_cache(),
            Region::ModifiedFileCache => {
                let report = win::flush_volume_caches();
                self.volume_flush = Some(report);
                report.status()
            }
            Region::ModifiedPageList => win::flush_modified_page_list(),
            Region::StandbyList => win::purge_standby_list(),
            Region::StandbyPriority0List => win::purge_low_priority_standby_list(),
            Region::RegistryCache => win::reconcile_registry_cache(),
            Region::CombineMemoryLists => win::combine_physical_memory_lists(),
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        // C keeps the raw NTSTATUS in a ULONG; preserve its 32-bit pattern
        // regardless of the signed i32 used by the local FFI declaration.
        RegionOutcome {
            attempted: true,
            status: status as u32,
            duration_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mask, plan::CleanupSource};
    use std::{cell::RefCell, rc::Rc};

    type Trace = Rc<RefCell<Vec<&'static str>>>;
    struct TestLock(Trace);
    impl Drop for TestLock {
        fn drop(&mut self) {
            self.0.borrow_mut().push("unlock");
        }
    }

    struct TestSession {
        trace: Trace,
        elevated: Result<bool, win::Win32Error>,
        lock: Result<(), WindowsCleanupError>,
        enable: Result<u32, u32>,
        restore: u32,
        backend: plan::FakeBackend,
        before: Option<PhysicalMemory>,
        after: Option<PhysicalMemory>,
    }

    impl Default for TestSession {
        fn default() -> Self {
            Self {
                trace: Trace::default(),
                elevated: Ok(true),
                lock: Ok(()),
                enable: Ok(0),
                restore: 0,
                backend: plan::FakeBackend::all_success(),
                before: Some(PhysicalMemory { total: 1000, available: 500 }),
                after: Some(PhysicalMemory { total: 1000, available: 650 }),
            }
        }
    }

    impl CleanBackend for TestSession {
        fn clean_region(&mut self, region: Region) -> RegionOutcome {
            self.trace.borrow_mut().push("region");
            self.backend.clean_region(region)
        }
    }

    impl CleanupSession for TestSession {
        type Lock = TestLock;
        type Privileges = ();
        fn elevated(&self) -> Result<bool, win::Win32Error> {
            self.trace.borrow_mut().push("elevation");
            self.elevated
        }
        fn acquire(&self) -> Result<TestLock, WindowsCleanupError> {
            self.trace.borrow_mut().push("lock");
            self.lock.map(|()| TestLock(self.trace.clone()))
        }
        fn physical_memory(&self) -> Option<PhysicalMemory> {
            self.trace.borrow_mut().push("snapshot");
            if self.backend.calls().is_empty() { self.before } else { self.after }
        }
        fn enable(&self) -> Result<((), u32), u32> {
            self.trace.borrow_mut().push("enable");
            self.enable.map(|status| ((), status))
        }
        fn restore(&self, _: ()) -> u32 {
            self.trace.borrow_mut().push("restore");
            self.restore
        }
        fn volume_report(&self) -> Option<win::VolumeFlushReport> {
            self.trace.borrow_mut().push("volumes");
            None
        }
    }

    #[test]
    fn token_and_lock_failures_stop_before_profile_or_privileges() {
        use WindowsCleanupError::*;
        for (elevated, lock, expected) in [
            (Ok(false), Ok(()), ElevationRequired),
            (Err(win::Win32Error(5)), Ok(()), TokenUnavailable),
            (Ok(true), Err(Busy), Busy),
            (Ok(true), Err(LockUnavailable), LockUnavailable),
        ] {
            let mut session = TestSession { elevated, lock, ..TestSession::default() };
            assert_eq!(run_cleanup(&mut session, || panic!("profile read"), |_, _, _| panic!("progress")), Err(expected));
            let expected_trace = if elevated == Ok(true) { &["elevation", "lock"][..] } else { &["elevation"][..] };
            assert_eq!(*session.trace.borrow(), expected_trace);
        }
    }

    #[test]
    fn profile_error_and_filtered_plan_unlock_without_system_operations() {
        let mut session = TestSession::default();
        let error = WindowsCleanupError::ProfileUnavailable;
        assert_eq!(run_cleanup(&mut session, || Err(error), |_, _, _| panic!("progress")), Err(error));
        assert_eq!(*session.trace.borrow(), ["elevation", "lock", "unlock"]);
        session.trace.borrow_mut().clear();
        let report = run_cleanup(&mut session, || {
            Ok(CleanupRequest::new(mask::FREEZES, CleanupSource::Auto))
        }, |_, _, _| panic!("progress")).unwrap();
        assert!(report.regions.is_empty() && !report.is_success());
        assert_eq!(*session.trace.borrow(), ["elevation", "lock", "unlock"]);
    }

    #[test]
    fn progress_precedes_dispatch_and_does_not_add_memory_reads_or_change_the_result() {
        let mut session = TestSession {
            before: Some(PhysicalMemory { total: 8 << 30, available: 2 << 30 }),
            after: Some(PhysicalMemory { total: 10 << 30, available: 3 << 30 }),
            backend: plan::FakeBackend::mixed(),
            ..TestSession::default()
        };
        let trace = session.trace.clone();
        let mut notices = Vec::new();
        let request = || Ok(CleanupRequest::new(mask::FULL, CleanupSource::Manual));
        let report = run_cleanup(&mut session, request, |index, count, region| {
            notices.push((index, count, region));
            trace.borrow_mut().push("progress");
        }).unwrap();
        let expected: Vec<_> = Region::ORDER.iter().enumerate()
            .map(|(i, &region)| (i + 1, Region::ORDER.len(), region)).collect();
        assert_eq!(notices, expected);
        assert_eq!(&trace.borrow()[..4], &["elevation", "lock", "snapshot", "enable"]);
        assert_eq!(&trace.borrow()[4..20], ["progress", "region"].repeat(8));
        assert_eq!(&trace.borrow()[20..], &["snapshot", "volumes", "restore", "unlock"]);
        assert_eq!(report.memory_before, session.before);
        assert_eq!(report.memory_after, session.after);
        assert_eq!(report.available_delta(), Some(1 << 30));
        assert_eq!(report.bytes_released, Some(0));
        assert_eq!((report.succeeded_count, report.failed_count, report.skipped_count), (4, 2, 2));
    }

    #[test]
    fn partial_privileges_restore_under_lock_and_preserve_first_failure() {
        for failed_region in [false, true] {
            let mut session = TestSession {
                enable: Ok(win::STATUS_NOT_ALL_ASSIGNED as u32),
                restore: plan::STATUS_PRIVILEGE_NOT_HELD,
                ..TestSession::default()
            };
            if failed_region {
                session.backend.set(Region::WorkingSet, plan::FakeBehavior::Failure {
                    status: plan::STATUS_ACCESS_DENIED, duration_ms: 1,
                });
            }
            let trace = session.trace.clone();
            let report = run_cleanup(&mut session, || {
                trace.borrow_mut().push("profile");
                Ok(CleanupRequest::new(mask::WORKING_SET | mask::SYSTEM_FILE_CACHE, CleanupSource::Cli))
            }, |_, _, _| {}).unwrap();
            assert_eq!(*trace.borrow(), [
                "elevation", "lock", "profile", "snapshot", "enable", "region", "region",
                "snapshot", "volumes", "restore", "unlock",
            ]);
            assert_eq!(report.bytes_released, Some(150));
            assert_eq!(report.privileges_status, win::STATUS_NOT_ALL_ASSIGNED as u32);
            assert_eq!(report.first_error, if failed_region {
                plan::STATUS_ACCESS_DENIED
            } else {
                plan::STATUS_PRIVILEGE_NOT_HELD
            });
            assert!(report.privilege_restore_failed() && !report.is_success());
        }
    }

    #[test]
    fn unsuccessful_adjustment_is_diagnostic_and_has_no_guard_to_restore() {
        let mut session = TestSession { enable: Err(plan::STATUS_ACCESS_DENIED), ..TestSession::default() };
        let report = run_cleanup(&mut session, || {
            Ok(CleanupRequest::new(mask::WORKING_SET, CleanupSource::Manual))
        }, |_, _, _| {}).unwrap();
        assert_eq!(report.privileges_status, plan::STATUS_ACCESS_DENIED);
        assert_eq!(report.privileges_restore_status, None);
        assert!(report.is_success());
        assert_eq!(*session.trace.borrow(), [
            "elevation", "lock", "snapshot", "enable", "region", "snapshot", "volumes", "unlock",
        ]);
    }

    #[test]
    fn version_checks_only_exclude_registry_and_combining() {
        for (windows_81, windows_10, expected) in [(false, false, 6), (true, false, 7), (true, true, 8)] {
            let supported = |region| region_supported(region, || windows_81, || windows_10);
            assert_eq!(Region::ORDER.iter().filter(|&&region| supported(region)).count(), expected);
            assert_eq!(supported(Region::RegistryCache), windows_81);
            assert_eq!(supported(Region::CombineMemoryLists), windows_10);
        }
    }

    #[test]
    fn backend_is_constructible_without_side_effects() {
        assert_eq!(WindowsBackend::new().volume_flush, None);
    }

    #[test]
    fn region_order_matches_the_backend_dispatch_coverage() {
        // A compile-time exhaustive match above plus this list guards against
        // silently losing a region when the enum gains a variant.
        let bits = Region::ORDER.iter().fold(0u32, |mask, region| mask | region.bit());
        assert_eq!(bits, crate::mask::FULL);
        assert_eq!(Region::ORDER.len(), 8);
    }
}
