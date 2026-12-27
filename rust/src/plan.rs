//! Cleanup planning and the side-effect-free fake backend. Converts a request
//! and an effective mask into an ordered plan, records per-region outcomes,
//! and lets tests exercise success, partial failure and skipping without
//! touching the system. Real execution belongs behind a backend trait that
//! the `win` layer implements; planning itself never changes system state.
//!
//! Semantics fixed by PLAN.md, "Маски и результат" (and its C reference,
//! `_app_memoryclean` / `_app_recordcleanup` / `_app_cleanup_succeeded`):
//!
//! * Regions run best-effort in the plan order. A failed region never stops
//!   the independent regions that follow it; the first failed raw NTSTATUS is
//!   kept in [`CleanReport::first_error`] and the rest are still recorded.
//! * A skipped region (`attempted == false`) is neither a success nor an
//!   error: it increments only `skipped_count`, contributes no `first_error`
//!   and has `duration_ms == 0` in the report.
//! * Success is strictly `completed && failed_count == 0 && succeeded_count > 0`.
//!   An empty plan, all-skipped plan and any failed region are not success.
//! * `privileges_status` is diagnostic and recorded raw. As in C, a failed
//!   privilege-enable call does not veto a region whose call succeeds; the
//!   `elevation_required` gate is separate (no backend call is made then).
//! * G1 does not write statistics or config: [`CleanReport::stats_updated`]
//!   stays `false`. (Open point for the integrator; C wrote it on partial
//!   success.)
//! * `bytes_released = bytes_before - bytes_after` only when `after < before`,
//!   otherwise zero (C semantics). These are used bytes. A signed change in
//!   available RAM instead requires the original physical memory readings.

use crate::mask::{self, Region};

/// `STATUS_SUCCESS`.
pub const STATUS_SUCCESS: u32 = 0x0000_0000;
/// `STATUS_UNSUCCESSFUL` — a generic error for a failed scenario.
pub const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;
/// `STATUS_ACCESS_DENIED` — e.g. the volume-cache flush failed to open a volume.
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
/// `STATUS_PRIVILEGE_NOT_HELD` — a required privilege is not held/enabled.
pub const STATUS_PRIVILEGE_NOT_HELD: u32 = 0xC000_0061;
/// `STATUS_NOT_SUPPORTED` — used by C for a region skipped on this OS.
pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;

/// C `NT_SUCCESS(status)`: `((NTSTATUS)(status)) >= 0`. Informational
/// statuses (`0x40000000`) are success; warning (`0x80000000`) and error
/// (`0xC0000000`) severities are not, exactly like the C macro.
pub const fn nt_success(status: u32) -> bool {
    (status as i32) >= 0
}

/// Cleanup source from C `CLEANUP_SOURCE_ENUM` (`src/main.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanupSource {
    Auto,
    Manual,
    Hotkey,
    Cmdline,
    Cli,
}

impl CleanupSource {
    /// Only `SOURCE_AUTO` applies the standby/modified list auto filter.
    pub const fn is_auto(self) -> bool {
        matches!(self, CleanupSource::Auto)
    }
}

/// A cleanup request: the caller's explicit mask (0 = use the configured
/// `ReductMask2` value), the configured value itself, the source and the
/// `IsAllowStandbyListCleanup` flag. Nothing is read from the config or OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupRequest {
    /// Requested mask. `0` means "use `configured_mask`", as in C.
    pub mask: u32,
    /// Raw `ReductMask2` value (C default is `mask::DEFAULT`). Only consulted
    /// when `mask == 0`.
    pub configured_mask: u32,
    /// Cleanup source; `Auto` enables the `0x18` exclusion.
    pub source: CleanupSource,
    /// `IsAllowStandbyListCleanup`; consulted only for `source == Auto`.
    pub allow_standby: bool,
}

impl CleanupRequest {
    /// Convenience constructor: configured mask = C default, auto-mode
    /// standby permission = false. Callers wanting other values set the
    /// public fields explicitly.
    pub const fn new(mask: u32, source: CleanupSource) -> Self {
        Self {
            mask,
            configured_mask: mask::DEFAULT,
            source,
            allow_standby: false,
        }
    }

    /// Resolve the mask and produce the ordered plan.
    pub fn plan(&self) -> CleanupPlan {
        plan_cleanup(self)
    }
}

/// Ordered cleanup plan. `request` carries the original request (including
/// the original requested mask, `0` if it meant "use configured");
/// `effective_mask` is what is actually applied after narrowing, defaulting
/// and the auto filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupPlan {
    pub request: CleanupRequest,
    /// Applied mask after [`mask::effective_mask`]; always within `0xFF`.
    pub effective_mask: u32,
    /// Regions of `effective_mask` in the fixed C order.
    pub regions: Vec<Region>,
    /// Whether the requested mask or the configured value was the input.
    pub mask_source: mask::MaskSource,
    /// Bits above `0xFF` of the selected input; ignored for execution, reported
    /// so the CLI/output layer does not drop them silently.
    pub unknown_bits: u32,
    /// True when C's zero fallback to `mask::DEFAULT` was applied.
    pub defaulted: bool,
    /// True when auto mode removed at least one of the `0x18` freeze bits.
    pub auto_filtered: bool,
    /// True when the plan is empty specifically because the auto filter
    /// cleared the last selected bits. Never silently replaced by DEFAULT.
    pub empty_after_auto_filter: bool,
}

/// Resolve [`CleanupRequest`] into an ordered [`CleanupPlan`] without side effects.
pub fn plan_cleanup(request: &CleanupRequest) -> CleanupPlan {
    let effective = mask::effective_mask(
        request.mask,
        request.configured_mask,
        request.source.is_auto(),
        request.allow_standby,
    );

    CleanupPlan {
        request: *request,
        effective_mask: effective.mask,
        regions: effective.regions(),
        mask_source: effective.source,
        unknown_bits: effective.unknown_bits,
        defaulted: effective.defaulted,
        auto_filtered: effective.auto_filtered,
        empty_after_auto_filter: effective.mask == 0 && effective.auto_filtered,
    }
}

impl CleanupPlan {
    /// The original requested mask (`0` when it meant "use configured").
    pub const fn requested_mask(&self) -> u32 {
        self.request.mask
    }

    /// No regions to execute (in particular a mask emptied by the auto filter).
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }
}

/// One region's raw outcome, as returned by a backend. `attempted == false`
/// means the region was skipped (e.g. unsupported on this OS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionOutcome {
    pub attempted: bool,
    /// Raw NTSTATUS (u32), never translated/prettified here.
    pub status: u32,
    /// Elapsed milliseconds measured by the backend; forced to zero for a skip.
    pub duration_ms: u64,
}

impl RegionOutcome {
    /// The call was made and returned `STATUS_SUCCESS`.
    pub const fn success(duration_ms: u64) -> Self {
        Self {
            attempted: true,
            status: STATUS_SUCCESS,
            duration_ms,
        }
    }

    /// The call was made and failed with the raw NTSTATUS `status`.
    pub const fn failure(status: u32, duration_ms: u64) -> Self {
        Self {
            attempted: true,
            status,
            duration_ms,
        }
    }

    /// The region was not attempted (unsupported on this OS); this is not an error.
    pub const fn skipped() -> Self {
        Self {
            attempted: false,
            status: STATUS_NOT_SUPPORTED,
            duration_ms: 0,
        }
    }

    /// NT success requires both an actual attempt and a non-error status.
    pub const fn succeeded(&self) -> bool {
        self.attempted && nt_success(self.status)
    }
}

/// The one seam a real Windows backend implements. `plan` never calls it on
/// its own; tests pass [`FakeBackend`].
pub trait CleanBackend {
    /// Perform (or simulate) one region and return its raw outcome. A failure
    /// must be returned, not panic or abort the remaining regions.
    fn clean_region(&mut self, region: Region) -> RegionOutcome;
}

/// Facts around execution that come from outside the pure plan: elevation and
/// privilege acquisition, plus memory snapshots. Defaults mean "elevated,
/// privileges fine, no snapshot".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecutionContext {
    /// True when the process is not elevated. Mirrors C's early return: no
    /// backend call, `completed = false`, zero counts, success false.
    pub elevation_required: bool,
    /// Raw NTSTATUS from enabling the two cleanup privileges
    /// (`SE_PROF_SINGLE_PROCESS_PRIVILEGE`, `SE_INCREASE_QUOTA_PRIVILEGE`).
    /// `0` means success or "not attempted". Diagnostic, does not veto regions.
    pub privileges_status: u32,
    /// Valid measurement of memory used before the first region.
    pub bytes_before: Option<u64>,
    /// Valid measurement of memory used after the last region.
    pub bytes_after: Option<u64>,
}

/// Result of one planned region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionResult {
    pub region: Region,
    pub attempted: bool,
    pub succeeded: bool,
    /// Raw NTSTATUS from the backend (for a skip C stores `STATUS_NOT_SUPPORTED`).
    pub status: u32,
    /// Milliseconds; zero for a skipped region (C `_app_recordcleanup`).
    pub duration_ms: u64,
}

impl RegionResult {
    /// JSON key from `_app_getregionkey`.
    pub const fn key(&self) -> &'static str {
        self.region.key()
    }

    /// The C `REDUCT_*` bit.
    pub const fn mask_bit(&self) -> u32 {
        self.region.bit()
    }

    /// True when the region was not attempted (neither success nor error).
    pub const fn skipped(&self) -> bool {
        !self.attempted
    }
}

/// One physical memory reading in bytes. Keep the two raw values together
/// even for an inconsistent sample, so diagnostics can distinguish it from
/// a failed read. Only a checked reading may contribute to a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalMemory {
    pub total: u64,
    pub available: u64,
}

impl PhysicalMemory {
    pub fn checked(self) -> Option<Self> {
        (self.total != 0 && self.available <= self.total).then_some(self)
    }

    fn used(self) -> Option<u64> {
        self.checked().map(|sample| sample.total - sample.available)
    }
}

/// Full result of a cleanup plan attempt.
///
/// `requested_mask` and `effective_mask` preserve the original and applied
/// masks. `first_error` is the raw NTSTATUS of the first attempted-and-failed
/// region or, if all regions succeeded or were skipped, the restore error.
/// `privileges_status` is
/// copied from [`ExecutionContext`]. G1 never writes statistics, so
/// `stats_updated` is always `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanReport {
    /// Original requested mask from the plan (`0` if config was requested).
    pub requested_mask: u32,
    /// Applied mask from the plan.
    pub effective_mask: u32,
    /// One entry per planned region, in plan order (empty for an empty plan
    /// or an elevation gate).
    pub regions: Vec<RegionResult>,
    pub region_count: u32,
    pub succeeded_count: u32,
    pub failed_count: u32,
    pub skipped_count: u32,
    /// Original readings, if collected. Total physical RAM can change during
    /// a job. Never infer these values from the legacy used-byte counters.
    pub memory_before: Option<PhysicalMemory>,
    pub memory_after: Option<PhysicalMemory>,
    /// Used physical bytes and their saturating decrease (CLI contract).
    pub bytes_before: Option<u64>,
    pub bytes_after: Option<u64>,
    pub bytes_released: Option<u64>,
    pub privileges_status: u32,
    /// Raw restore NTSTATUS if a privilege guard was acquired.
    pub privileges_restore_status: Option<u32>,
    /// Windows volume enumeration/open/flush details when 0x80 was executed.
    pub volume_flush: Option<crate::win::VolumeFlushReport>,
    pub first_error: u32,
    pub elevation_required: bool,
    pub completed: bool,
    pub stats_updated: bool,
}

impl CleanReport {
    /// Accept legacy used-byte samples only. Invalidate any previous raw
    /// readings so a later report cannot display a stale available delta.
    pub fn set_memory_bounds(&mut self, before: Option<u64>, after: Option<u64>) {
        self.memory_before = None;
        self.memory_after = None;
        self.bytes_before = before;
        self.bytes_after = after;
        self.bytes_released = before.zip(after).map(|(before, after)| before.saturating_sub(after));
    }

    /// Derive the CLI and desktop results from the very same two reads.
    pub fn set_memory_samples(&mut self, before: Option<PhysicalMemory>, after: Option<PhysicalMemory>) {
        self.set_memory_bounds(before.and_then(PhysicalMemory::used), after.and_then(PhysicalMemory::used));
        self.memory_before = before;
        self.memory_after = after;
    }

    /// Signed bytes. The entire difference of two u64 readings fits in i128.
    pub fn available_delta(&self) -> Option<i128> {
        let before = self.memory_before?.checked()?;
        let after = self.memory_after?.checked()?;
        Some(i128::from(after.available) - i128::from(before.available))
    }

    /// Simulate a fixed-size machine for desktop fixtures expressed in used bytes.
    #[cfg(all(test, feature = "gui"))]
    pub(crate) fn set_test_used_memory(&mut self, before: Option<u64>, after: Option<u64>) {
        let total = before.max(after).unwrap_or(0).max(1);
        let sample = |used| PhysicalMemory { total, available: total - used };
        self.set_memory_samples(before.map(sample), after.map(sample));
    }

    pub fn record_privilege_restore(&mut self, status: u32) {
        self.privileges_restore_status = Some(status);
        if self.first_error == 0 {
            self.first_error = status;
        }
    }

    pub const fn privilege_restore_failed(&self) -> bool {
        matches!(self.privileges_restore_status, Some(status) if status != 0)
    }

    /// PLAN.md contract: at least one successfully completed region and zero
    /// errors. Skipped regions are neither; an empty/all-skipped plan fails.
    pub const fn is_success(&self) -> bool {
        self.completed && self.failed_count == 0 && self.succeeded_count > 0
            && !self.privilege_restore_failed()
    }
}

/// Execute a plan with default context (elevated, privileges fine, no
/// memory snapshots). Same as [`execute_with`] with [`ExecutionContext::default`].
pub fn execute<B: CleanBackend + ?Sized>(plan: &CleanupPlan, backend: &mut B) -> CleanReport {
    execute_with(plan, &ExecutionContext::default(), backend)
}

/// Execute every region in plan order, best-effort. A failure is recorded and
/// execution continues with the next region; skipped regions are recorded
/// separately and are not errors. With `context.elevation_required`, no
/// backend call is made (C's early return) and `completed` stays false.
pub fn execute_with<B: CleanBackend + ?Sized>(
    plan: &CleanupPlan,
    context: &ExecutionContext,
    backend: &mut B,
) -> CleanReport {
    execute_with_progress(plan, context, backend, |_, _, _| {})
}

/// Notify the worker immediately before dispatching each planned region.
/// Indices start at 1. The backend still decides whether to skip a region.
pub fn execute_with_progress<B: CleanBackend + ?Sized>(
    plan: &CleanupPlan,
    context: &ExecutionContext,
    backend: &mut B,
    mut on_region: impl FnMut(usize, usize, Region),
) -> CleanReport {
    if context.elevation_required {
        return CleanReport {
            requested_mask: plan.requested_mask(),
            effective_mask: plan.effective_mask,
            regions: Vec::new(),
            region_count: 0,
            succeeded_count: 0,
            failed_count: 0,
            skipped_count: 0,
            memory_before: None,
            memory_after: None,
            bytes_before: None,
            bytes_after: None,
            bytes_released: None,
            privileges_status: context.privileges_status,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0,
            elevation_required: true,
            completed: false,
            stats_updated: false,
        };
    }

    let mut regions = Vec::with_capacity(plan.regions.len());
    let mut succeeded_count = 0u32;
    let mut failed_count = 0u32;
    let mut skipped_count = 0u32;
    let mut first_error = 0u32;

    for (index, &region) in plan.regions.iter().enumerate() {
        on_region(index + 1, plan.regions.len(), region);
        let outcome = backend.clean_region(region);
        let attempted = outcome.attempted;
        let succeeded = outcome.succeeded();
        let duration_ms = if attempted { outcome.duration_ms } else { 0 };

        regions.push(RegionResult {
            region,
            attempted,
            succeeded,
            status: outcome.status,
            duration_ms,
        });

        if !attempted {
            skipped_count = skipped_count.saturating_add(1);
        } else if succeeded {
            succeeded_count = succeeded_count.saturating_add(1);
        } else {
            if failed_count == 0 {
                first_error = outcome.status;
            }
            failed_count = failed_count.saturating_add(1);
        }
    }

    let mut report = CleanReport {
        requested_mask: plan.requested_mask(),
        effective_mask: plan.effective_mask,
        region_count: regions.len() as u32,
        regions,
        succeeded_count,
        failed_count,
        skipped_count,
        memory_before: None,
        memory_after: None,
        bytes_before: None,
        bytes_after: None,
        bytes_released: None,
        privileges_status: context.privileges_status,
        privileges_restore_status: None,
        volume_flush: None,
        first_error,
        elevation_required: false,
        completed: true,
        stats_updated: false,
    };
    report.set_memory_bounds(context.bytes_before, context.bytes_after);
    report
}

/// Deterministic scripted outcome for one region in [`FakeBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeBehavior {
    Success { duration_ms: u64 },
    Failure { status: u32, duration_ms: u64 },
    Skip,
}

impl FakeBehavior {
    const fn outcome(self) -> RegionOutcome {
        match self {
            FakeBehavior::Success { duration_ms } => RegionOutcome::success(duration_ms),
            FakeBehavior::Failure { status, duration_ms } => RegionOutcome::failure(status, duration_ms),
            FakeBehavior::Skip => RegionOutcome::skipped(),
        }
    }
}

/// Deterministic, OS-free backend for tests. It records every call in plan
/// order so tests can assert best-effort continuation and empty plans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeBackend {
    behaviors: [FakeBehavior; 8],
    calls: Vec<Region>,
}

impl FakeBackend {
    /// Script all eight regions explicitly (indexed by [`Region::index`]).
    pub fn with_behaviors(behaviors: [FakeBehavior; 8]) -> Self {
        Self {
            behaviors,
            calls: Vec::new(),
        }
    }

    /// All eight regions succeed; durations are 1..=8 ms in plan order.
    pub fn all_success() -> Self {
        Self::with_behaviors(core::array::from_fn(|index| FakeBehavior::Success {
            duration_ms: index as u64 + 1,
        }))
    }

    /// All eight regions are attempted and fail with `status`; durations 1..=8 ms.
    pub fn all_fail(status: u32) -> Self {
        Self::with_behaviors(core::array::from_fn(|index| FakeBehavior::Failure {
            status,
            duration_ms: index as u64 + 1,
        }))
    }

    /// All eight regions are skipped (unsupported).
    pub fn all_skip() -> Self {
        Self::with_behaviors([FakeBehavior::Skip; 8])
    }

    /// Fixed mixed scenario used by the partial-failure / skip tests and
    /// smoke output:
    ///
    /// * WorkingSet: success, 10 ms
    /// * SystemFileCache: success, 20 ms
    /// * ModifiedFileCache: `STATUS_ACCESS_DENIED`, 30 ms
    /// * ModifiedPageList: skip
    /// * StandbyList: success, 50 ms
    /// * StandbyPriority0List: success, 60 ms
    /// * RegistryCache: `STATUS_PRIVILEGE_NOT_HELD`, 70 ms
    /// * CombineMemoryLists: skip
    pub fn mixed() -> Self {
        Self::with_behaviors([
            FakeBehavior::Success { duration_ms: 10 },
            FakeBehavior::Success { duration_ms: 20 },
            FakeBehavior::Failure { status: STATUS_ACCESS_DENIED, duration_ms: 30 },
            FakeBehavior::Skip,
            FakeBehavior::Success { duration_ms: 50 },
            FakeBehavior::Success { duration_ms: 60 },
            FakeBehavior::Failure { status: STATUS_PRIVILEGE_NOT_HELD, duration_ms: 70 },
            FakeBehavior::Skip,
        ])
    }

    /// Script one region's behavior.
    pub fn set(&mut self, region: Region, behavior: FakeBehavior) -> &mut Self {
        self.behaviors[region.index()] = behavior;
        self
    }

    /// Every region the backend was asked to clean, in call order.
    pub fn calls(&self) -> &[Region] {
        &self.calls
    }
}

impl CleanBackend for FakeBackend {
    fn clean_region(&mut self, region: Region) -> RegionOutcome {
        self.calls.push(region);
        self.behaviors[region.index()].outcome()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mask::{DEFAULT, FULL, Region};

    fn request(mask: u32, source: CleanupSource) -> CleanupRequest {
        CleanupRequest::new(mask, source)
    }

    fn full_plan(source: CleanupSource) -> CleanupPlan {
        request(FULL, source).plan()
    }

    fn region_bits(report: &CleanReport) -> Vec<u32> {
        report.regions.iter().map(|result| result.mask_bit()).collect()
    }

    #[test]
    fn plan_full_mask_keeps_the_exact_c_order() {
        let plan = full_plan(CleanupSource::Manual);
        assert_eq!(plan.effective_mask, FULL);
        assert_eq!(plan.regions, Region::ORDER.to_vec());
        assert_eq!(plan.mask_source, mask::MaskSource::Requested);
        assert_eq!(plan.unknown_bits, 0);
        assert!(!plan.defaulted);
        assert!(!plan.auto_filtered);
        assert!(!plan.empty_after_auto_filter);
        assert_eq!(plan.requested_mask(), FULL);
        assert!(!plan.is_empty());
        assert_eq!(
            region_bits(&execute(&plan, &mut FakeBackend::all_success())),
            vec![0x01, 0x02, 0x80, 0x10, 0x08, 0x04, 0x40, 0x20]
        );
    }

    #[test]
    fn plan_zero_mask_uses_configured_value_and_default_only_after_zero() {
        let configured = CleanupRequest {
            mask: 0,
            configured_mask: 0x2A,
            source: CleanupSource::Manual,
            allow_standby: false,
        };
        let plan = configured.plan();
        assert_eq!(plan.effective_mask, 0x2A);
        assert_eq!(plan.requested_mask(), 0);
        assert_eq!(plan.mask_source, mask::MaskSource::Configured);
        assert!(!plan.defaulted);
        assert_eq!(plan.regions, mask::selected_regions(0x2A));

        let empty_config = CleanupRequest {
            mask: 0,
            configured_mask: 0,
            source: CleanupSource::Manual,
            allow_standby: false,
        }
        .plan();
        assert_eq!(empty_config.effective_mask, DEFAULT);
        assert!(empty_config.defaulted);
        assert_eq!(empty_config.mask_source, mask::MaskSource::Configured);
    }

    #[test]
    fn plan_auto_mode_removes_standby_and_modified_lists() {
        let denied = request(FULL, CleanupSource::Auto).plan();
        assert_eq!(denied.effective_mask, 0xE7);
        assert!(denied.auto_filtered);
        assert!(!denied.defaulted);
        assert_eq!(denied.regions, mask::selected_regions(0xE7));
        assert!(denied.regions.iter().all(|region| region.bit() & mask::FREEZES == 0));

        let allowed = CleanupRequest {
            mask: FULL,
            configured_mask: DEFAULT,
            source: CleanupSource::Auto,
            allow_standby: true,
        }
        .plan();
        assert_eq!(allowed.effective_mask, FULL);
        assert!(!allowed.auto_filtered);
        assert_eq!(allowed.regions.len(), 8);

        // The filter is auto-only: a manual request with the same bits stays intact.
        let manual = request(FULL, CleanupSource::Manual).plan();
        assert_eq!(manual.effective_mask, FULL);
        assert!(!manual.auto_filtered);
    }

    #[test]
    fn plan_auto_filter_to_empty_is_an_empty_plan_not_default() {
        let plan = request(0x18, CleanupSource::Auto).plan();
        assert_eq!(plan.effective_mask, 0);
        assert!(plan.regions.is_empty());
        assert!(plan.is_empty());
        assert!(plan.auto_filtered);
        assert!(!plan.defaulted);
        assert!(plan.empty_after_auto_filter);

        let mut backend = FakeBackend::all_success();
        let report = execute(&plan, &mut backend);
        assert!(backend.calls().is_empty());
        assert_eq!(report.region_count, 0);
        assert_eq!(report.succeeded_count, 0);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.skipped_count, 0);
        assert_eq!(report.first_error, 0);
        assert!(report.completed);
        assert!(!report.is_success());
        assert!(!report.elevation_required);
        assert!(!report.stats_updated);
        assert_eq!(report.requested_mask, 0x18);
        assert_eq!(report.effective_mask, 0);
    }

    #[test]
    fn plan_reports_unknown_bits_and_never_executes_them() {
        let with_high = request(0x1E7, CleanupSource::Manual).plan();
        assert_eq!(with_high.effective_mask, DEFAULT);
        assert_eq!(with_high.unknown_bits, 0x100);
        assert!(!with_high.defaulted);
        assert_eq!(with_high.regions.len(), 6);

        let only_high = request(0x100, CleanupSource::Manual).plan();
        assert_eq!(only_high.effective_mask, DEFAULT);
        assert_eq!(only_high.unknown_bits, 0x100);
        assert!(only_high.defaulted);

        let mut backend = FakeBackend::all_success();
        let report = execute(&with_high, &mut backend);
        assert_eq!(backend.calls(), &with_high.regions[..]);
        assert_eq!(report.region_count, 6);
        assert!(report.is_success());

        let configured = CleanupRequest {
            mask: 0,
            configured_mask: 0xF01,
            source: CleanupSource::Manual,
            allow_standby: false,
        }
        .plan();
        assert_eq!(configured.effective_mask, 0x01);
        assert_eq!(configured.unknown_bits, 0xF00);
    }

    #[test]
    fn all_256_masks_plan_and_execute_successfully_through_the_fake() {
        for mask in 0u32..=255 {
            let mut req = request(mask, CleanupSource::Manual);
            req.configured_mask = DEFAULT;
            let plan = req.plan();
            let expected = if mask == 0 { DEFAULT } else { mask };
            assert_eq!(plan.effective_mask, expected, "mask {mask:#04x}");
            assert_eq!(plan.regions.len() as u32, expected.count_ones());
            assert_eq!(plan.unknown_bits, 0);

            let mut backend = FakeBackend::all_success();
            let report = execute(&plan, &mut backend);
            assert_eq!(backend.calls(), &plan.regions[..], "calls for {mask:#04x}");
            assert_eq!(report.region_count, expected.count_ones());
            assert_eq!(report.succeeded_count, expected.count_ones());
            assert_eq!(report.failed_count, 0);
            assert_eq!(report.skipped_count, 0);
            assert_eq!(report.is_success(), expected != 0, "success for {mask:#04x}");
            assert_eq!(region_bits(&report), plan.regions.iter().map(|r| r.bit()).collect::<Vec<_>>());
            assert!(report.completed);
            assert!(!report.stats_updated);
        }
    }

    #[test]
    fn all_success_records_raw_outcomes_and_durations_in_order() {
        let plan = full_plan(CleanupSource::Manual);
        let mut backend = FakeBackend::all_success();
        let context = ExecutionContext {
            elevation_required: false,
            privileges_status: STATUS_SUCCESS,
            bytes_before: Some(1000),
            bytes_after: Some(400),
        };
        let report = execute_with(&plan, &context, &mut backend);

        assert_eq!(backend.calls(), &Region::ORDER[..]);
        assert_eq!(report.region_count, 8);
        assert_eq!(report.succeeded_count, 8);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.skipped_count, 0);
        assert_eq!(report.first_error, 0);
        assert_eq!(report.privileges_status, STATUS_SUCCESS);
        assert_eq!(report.bytes_before, Some(1000));
        assert_eq!(report.bytes_after, Some(400));
        assert_eq!(report.bytes_released, Some(600));
        assert!(!report.elevation_required);
        assert!(report.completed);
        assert!(report.is_success());
        assert!(!report.stats_updated);
        for (index, result) in report.regions.iter().enumerate() {
            assert_eq!(result.region, Region::ORDER[index]);
            assert!(result.attempted);
            assert!(result.succeeded);
            assert!(!result.skipped());
            assert_eq!(result.status, STATUS_SUCCESS);
            assert_eq!(result.duration_ms, index as u64 + 1);
            assert_eq!(result.mask_bit(), result.region.bit());
            assert_eq!(result.key(), result.region.key());
        }
    }

    #[test]
    fn partial_failure_continues_all_independent_regions_and_keeps_first_error() {
        let plan = full_plan(CleanupSource::Manual);
        let mut backend = FakeBackend::mixed();
        let report = execute(&plan, &mut backend);

        assert_eq!(backend.calls(), &Region::ORDER[..]);
        assert_eq!(report.region_count, 8);
        assert_eq!(report.succeeded_count, 4);
        assert_eq!(report.failed_count, 2);
        assert_eq!(report.skipped_count, 2);
        assert_eq!(report.first_error, STATUS_ACCESS_DENIED);
        assert!(report.completed);
        assert!(!report.is_success(), "a partial success with errors is not success");
        assert_eq!(report.bytes_released, None);

        let by_region = |region: Region| -> RegionResult {
            *report.regions.iter().find(|result| result.region == region).unwrap()
        };
        assert!(by_region(Region::WorkingSet).succeeded);
        assert_eq!(by_region(Region::WorkingSet).duration_ms, 10);
        assert!(by_region(Region::SystemFileCache).succeeded);
        let modified_file_cache = by_region(Region::ModifiedFileCache);
        assert!(modified_file_cache.attempted);
        assert!(!modified_file_cache.succeeded);
        assert_eq!(modified_file_cache.status, STATUS_ACCESS_DENIED);
        assert_eq!(modified_file_cache.duration_ms, 30);
        assert!(by_region(Region::ModifiedPageList).skipped());
        assert!(!by_region(Region::ModifiedPageList).attempted);
        assert_eq!(by_region(Region::ModifiedPageList).status, STATUS_NOT_SUPPORTED);
        assert_eq!(by_region(Region::ModifiedPageList).duration_ms, 0);
        assert!(by_region(Region::StandbyList).succeeded);
        assert!(by_region(Region::StandbyPriority0List).succeeded);
        let registry = by_region(Region::RegistryCache);
        assert!(registry.attempted);
        assert!(!registry.succeeded);
        assert_eq!(registry.status, STATUS_PRIVILEGE_NOT_HELD);
        assert_eq!(registry.duration_ms, 70);
        assert!(by_region(Region::CombineMemoryLists).skipped());
    }

    #[test]
    fn full_failure_records_every_status_but_first_error_only() {
        let plan = full_plan(CleanupSource::Manual);
        let mut backend = FakeBackend::all_fail(STATUS_UNSUCCESSFUL);
        let report = execute(&plan, &mut backend);

        assert_eq!(backend.calls(), &Region::ORDER[..]);
        assert_eq!(report.succeeded_count, 0);
        assert_eq!(report.failed_count, 8);
        assert_eq!(report.skipped_count, 0);
        assert_eq!(report.first_error, STATUS_UNSUCCESSFUL);
        assert!(report.completed);
        assert!(!report.is_success());
        assert!(report.regions.iter().all(|result| result.attempted && !result.succeeded));
        assert!(report.regions.iter().all(|result| result.status == STATUS_UNSUCCESSFUL));
        assert!(report.regions.iter().all(|result| result.duration_ms >= 1));
    }

    #[test]
    fn all_skipped_is_neither_success_nor_error() {
        let plan = full_plan(CleanupSource::Manual);
        let mut backend = FakeBackend::all_skip();
        let report = execute(&plan, &mut backend);

        assert_eq!(backend.calls(), &Region::ORDER[..]);
        assert_eq!(report.region_count, 8);
        assert_eq!(report.succeeded_count, 0);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.skipped_count, 8);
        assert_eq!(report.first_error, 0);
        assert!(report.completed);
        assert!(!report.is_success());
        for result in &report.regions {
            assert!(result.skipped());
            assert!(!result.attempted);
            assert!(!result.succeeded);
            assert_eq!(result.status, STATUS_NOT_SUPPORTED);
            assert_eq!(result.duration_ms, 0);
        }
    }

    #[test]
    fn elevation_required_makes_no_backend_call() {
        let plan = full_plan(CleanupSource::Cli);
        let mut backend = FakeBackend::all_success();
        let context = ExecutionContext {
            elevation_required: true,
            privileges_status: 0,
            bytes_before: Some(1000),
            bytes_after: Some(400),
        };
        let report = execute_with(&plan, &context, &mut backend);

        assert!(backend.calls().is_empty());
        assert!(report.regions.is_empty());
        assert_eq!(report.region_count, 0);
        assert_eq!(report.succeeded_count, 0);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.skipped_count, 0);
        assert_eq!(report.first_error, 0);
        assert_eq!(report.bytes_released, None);
        assert_eq!(report.requested_mask, FULL);
        assert_eq!(report.effective_mask, FULL);
        assert!(report.elevation_required);
        assert!(!report.completed);
        assert!(!report.is_success());
    }

    #[test]
    fn failed_privilege_status_is_reported_but_does_not_veto_region_success() {
        let plan = request(mask::WORKING_SET | mask::SYSTEM_FILE_CACHE, CleanupSource::Cli).plan();
        let mut backend = FakeBackend::all_success();
        let context = ExecutionContext {
            elevation_required: false,
            privileges_status: STATUS_PRIVILEGE_NOT_HELD,
            bytes_before: None,
            bytes_after: None,
        };
        let report = execute_with(&plan, &context, &mut backend);

        assert_eq!(backend.calls(), &[Region::WorkingSet, Region::SystemFileCache]);
        assert_eq!(report.privileges_status, STATUS_PRIVILEGE_NOT_HELD);
        assert_eq!(report.succeeded_count, 2);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.first_error, 0);
        assert!(report.is_success(), "as in C, region outcomes decide success");
        assert_eq!(report.bytes_before, None);
        assert_eq!(report.bytes_after, None);
        assert_eq!(report.bytes_released, None);
    }

    #[test]
    fn available_delta_checks_both_raw_readings_and_never_uses_stale_samples() {
        let mut report = execute(&full_plan(CleanupSource::Manual), &mut FakeBackend::all_success());
        let min = Some(PhysicalMemory { total: 1, available: 0 });
        let max = Some(PhysicalMemory { total: u64::MAX, available: u64::MAX });
        for (before, after, change) in [
            (min, max, i128::from(u64::MAX)), (max, min, -i128::from(u64::MAX)), (min, min, 0),
        ] {
            report.set_memory_samples(before, after);
            assert_eq!(report.available_delta(), Some(change));
        }
        report.set_memory_bounds(Some(100), Some(30));
        assert_eq!(report.available_delta(), None);
        assert_eq!(report.bytes_released, Some(70));
        for bad in [None, Some(PhysicalMemory { total: 0, available: 0 }),
                     Some(PhysicalMemory { total: 2, available: 3 })] {
            for (before, after) in [(bad, min), (min, bad)] {
                report.set_memory_samples(before, after);
                assert_eq!(report.available_delta(), None);
                assert_eq!(report.bytes_released, None);
                assert_eq!(report.bytes_before, (before == min).then_some(1));
                assert_eq!(report.bytes_after, (after == min).then_some(1));
                assert!(report.is_success() && !report.stats_updated);
            }
        }
    }

    #[test]
    fn bytes_released_never_underflows_when_memory_grows_or_is_unknown() {
        let plan = request(mask::WORKING_SET, CleanupSource::Manual).plan();

        let grown = ExecutionContext {
            bytes_before: Some(100),
            bytes_after: Some(200),
            ..ExecutionContext::default()
        };
        let report = execute_with(&plan, &grown, &mut FakeBackend::all_success());
        assert_eq!(report.bytes_before, Some(100));
        assert_eq!(report.bytes_after, Some(200));
        assert_eq!(report.bytes_released, Some(0));

        let equal = ExecutionContext {
            bytes_before: Some(100),
            bytes_after: Some(100),
            ..ExecutionContext::default()
        };
        assert_eq!(execute_with(&plan, &equal, &mut FakeBackend::all_success()).bytes_released, Some(0));

        let unknown = ExecutionContext {
            bytes_before: None,
            bytes_after: Some(200),
            ..ExecutionContext::default()
        };
        let report = execute_with(&plan, &unknown, &mut FakeBackend::all_success());
        assert_eq!(report.bytes_before, None);
        assert_eq!(report.bytes_after, Some(200));
        assert_eq!(report.bytes_released, None);
    }

    #[test]
    fn nt_success_matches_the_c_macro() {
        assert!(nt_success(0x0000_0000));
        assert!(nt_success(0x0000_0001));
        assert!(nt_success(0x4000_0000));
        assert!(!nt_success(0x8000_0005));
        assert!(!nt_success(0x8000_0000));
        assert!(!nt_success(0x8007_0005));
        assert!(!nt_success(0xC000_0001));
        assert!(!nt_success(0xC000_0022));
        assert!(!nt_success(0xC000_0061));
        assert!(!nt_success(0xC000_00BB));
        assert!(!nt_success(0xFFFF_FFFF));
        assert!(RegionOutcome::success(1).succeeded());
        assert!(!RegionOutcome::failure(STATUS_ACCESS_DENIED, 1).succeeded());
        assert!(!RegionOutcome::skipped().succeeded());
        assert!(nt_success(STATUS_SUCCESS));
    }

    #[test]
    fn skipped_flag_wins_even_if_a_backend_returns_a_success_status() {
        struct SillySkipBackend;
        impl CleanBackend for SillySkipBackend {
            fn clean_region(&mut self, _region: Region) -> RegionOutcome {
                RegionOutcome {
                    attempted: false,
                    status: STATUS_SUCCESS,
                    duration_ms: 7,
                }
            }
        }

        let plan = request(mask::WORKING_SET, CleanupSource::Manual).plan();
        let mut backend = SillySkipBackend;
        let report = execute(&plan, &mut backend);
        assert_eq!(report.skipped_count, 1);
        assert_eq!(report.succeeded_count, 0);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.first_error, 0);
        assert!(!report.is_success());
        let result = report.regions[0];
        assert!(result.skipped());
        assert!(!result.attempted);
        assert!(!result.succeeded);
        assert_eq!(result.status, STATUS_SUCCESS, "raw status is preserved, even for a skip");
        assert_eq!(result.duration_ms, 0, "C forces skipped duration to zero");
    }

    #[test]
    fn fake_backend_scenarios_are_deterministic_and_repeatable() {
        let plan = full_plan(CleanupSource::Manual);
        let mut first = FakeBackend::mixed();
        let mut second = FakeBackend::mixed();
        let report_a = execute(&plan, &mut first);
        let report_b = execute(&plan, &mut second);
        assert_eq!(report_a, report_b);
        assert_eq!(first.calls(), second.calls());

        let mut scripted = FakeBackend::all_success();
        scripted.set(Region::RegistryCache, FakeBehavior::Failure {
            status: STATUS_ACCESS_DENIED,
            duration_ms: 42,
        });
        let report = execute(&plan, &mut scripted);
        assert_eq!(report.failed_count, 1);
        assert_eq!(report.succeeded_count, 7);
        assert_eq!(report.first_error, STATUS_ACCESS_DENIED);
        assert!(!report.is_success());
        assert_eq!(report.regions[6].duration_ms, 42);
        assert_eq!(report.regions[6].status, STATUS_ACCESS_DENIED);
    }

    #[test]
    fn structured_special_regions_keep_full_default_and_partial_success_contracts() {
        // DEFAULT contains registryCache/combineMemoryLists and skip can hit either.
        let plan = request(DEFAULT, CleanupSource::Manual).plan();
        let mut backend = FakeBackend::all_success();
        backend.set(Region::RegistryCache, FakeBehavior::Skip);
        let report = execute(&plan, &mut backend);
        assert_eq!(report.skipped_count, 1);
        assert_eq!(report.succeeded_count, 5);
        assert_eq!(report.failed_count, 0);
        assert_eq!(report.first_error, 0);
        assert!(report.is_success(), "skip neither succeeds nor fails; remaining successes count");
        assert_eq!(report.regions[4].region, Region::RegistryCache);
        assert!(report.regions[4].skipped());
    }

    #[test]
    fn request_and_plan_helpers_agree() {
        let req = CleanupRequest::new(mask::WORKING_SET, CleanupSource::Cli);
        let plan = req.plan();
        assert_eq!(plan, plan_cleanup(&req));
        assert_eq!(plan.request, req);
        assert_eq!(plan.requested_mask(), mask::WORKING_SET);
        assert_eq!(plan.effective_mask, mask::WORKING_SET);
        assert_eq!(req.configured_mask, DEFAULT);
        assert!(!req.allow_standby);
        assert!(CleanupSource::Auto.is_auto());
        for source in [CleanupSource::Manual, CleanupSource::Hotkey, CleanupSource::Cmdline, CleanupSource::Cli] {
            assert!(!source.is_auto());
        }
    }
}
