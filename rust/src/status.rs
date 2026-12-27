//! Memory snapshots, derived metrics, freshness, deltas and automatic-cleanup
//! decisions.
//!
//! This module is pure: it never calls an OS API, reads a clock or touches the
//! file system. Values and timestamps are passed in by the caller (the `win`
//! layer and the host). All timestamps are [`MonoMillis`] — milliseconds of a
//! monotonic clock that keeps advancing while the computer is asleep (for
//! example `GetTickCount64`). Wall-clock time, including user clock changes,
//! must never be fed into these calculations.
//!
//! # Formulas and units
//!
//! * Byte counts are exact `u64` bytes. No unit conversion happens implicitly.
//! * `used_bytes = total_bytes.saturating_sub(available_bytes)`. If an API
//!   reports `available_bytes > total_bytes`, `used_bytes` is 0 and the raw
//!   available value is preserved; arithmetic never underflows.
//! * `usage_percent` is **whole percent, rounded down (truncated)**, derived
//!   from the same pair: `floor(min(used, total) * 100 / total)`, computed in
//!   `u128` so `used * 100` cannot overflow. It is `None` only when
//!   `total_bytes == 0`; `Some(0)` and `Some(100)` are valid values.
//! * Both CLI implementations display `GlobalMemoryStatusEx::dwMemoryLoad`.
//!   Windows desktop snapshots use the C window formula
//!   `(ULONG)((double)used / total * 100.0)` for display and the threshold.
//! * [`bytes_to_mib_rounded`] is an optional display helper: nearest whole
//!   MiB, halves rounded up: `floor((bytes + 512 KiB) / 1 MiB)`. It is not
//!   part of the `--status` JSON or text contract (C prints raw bytes there).
//! * `pagefile` and `commit` are different readings and separate types:
//!   pagefile sums the paging files (`TotalSize`/`TotalInUse` from
//!   `SystemPageFileInformation`, as `_r_sys_getmemoryinfo` does), while
//!   commit is the system commit limit/charge (`CommitLimit`/`CommittedPages`
//!   times page size, or an equivalent API). Neither may substitute the other.
//! * Missing data is never represented as zero: every optional reading is a
//!   [`Reading`] (`Available`, `Unavailable` or `ApiError`), and percentage on
//!   a zero-sized reading is `Option::None`.
//!
//! # Automatic cleanup policy (deliberate differences from C)
//!
//! C (`_app_timercallback`, `src/main.c:907`) evaluates both triggers against
//! `StatisticLastReduct`. It records the end of a cleanup attempt there even
//! on total failure. The threshold trigger uses the 30 s `AUTOREDUCT_COOLDOWN`,
//! and the interval trigger uses the configured interval.
//!
//! Rust keeps that observable intent but separates state and selects:
//!
//! * [`AutoScheduler`] records the last **attempt** (start/finish time,
//!   outcome, triggers) separately from the last **success**.
//! * Interval trigger: enabled and either no success is known (C treats an
//!   unset `StatisticLastReduct` as due at once) or the interval since the
//!   last success has elapsed. Changing the interval/threshold affects only
//!   the next decision; it does not start a cleanup by itself.
//! * Threshold trigger: enabled, fresh `Sample` (age ≤ `max_snapshot_age_ms`,
//!   timestamp not in the future), valid `usage_percent`, value ≥ threshold.
//!   Stale, unavailable and failed readings never trigger a cleanup.
//! * After **any** completed attempt the next start waits at least
//!   `min_pause_ms` (default 30 s, C's cooldown) measured from completion.
//!   A manual/hotkey/tray attempt reported with
//!   [`AutoScheduler::note_external_attempt`] contributes a fresh
//!   `min_pause_ms` window of its own; a failed manual attempt never grows
//!   the automatic failure backoff (see "Manual / external attempts" below).
//! * After a failure the pause grows: with `n ≥ 1` consecutive failures,
//!   `min_pause_ms * 2^(n-1)` (shift capped at 31, saturating), bounded above
//!   by `max_backoff_ms` (default 15 min) and never below `min_pause_ms`.
//!   A success resets `n` to 0 and therefore releases the backoff to just the
//!   minimum pause.
//! * Both triggers are evaluated in one `decide` call. If both hold, one
//!   `Start { triggers: { interval: true, threshold: true } }` is returned.
//!   While an attempt is in flight, further calls return `InFlight`; no second
//!   cleanup can start. After a sleep jump one overdue interval attempt is
//!   started, not several catch-up attempts.
//! * Because `last_success_ms` is `None` until the first success, the
//!   interval trigger is immediately due when enabled (C-compatible). A
//!   successful threshold cleanup also sets `last_success_ms`, starting the
//!   interval from that moment, as C's `StatisticLastReduct` write does.
//!
//! `AttemptOutcome::from_region_counts` applies C's success rule
//! (`completed && failed_count == 0 && succeeded_count > 0`). A partial success
//! is a failure for scheduling/backoff. `statsUpdated` is deliberately not an
//! input: writing a statistic is bookkeeping, never proof of success, and a
//! partial cleanup that sets `statsUpdated` must not be reported as success.
//!
//! # Manual / external attempts and persisted history (GAP G2-2)
//!
//! Manual, hotkey and tray cleanups are not selected by
//! [`AutoScheduler::decide`]. The host reports their real completed outcome
//! with [`AutoScheduler::note_external_attempt`] and the monotonic completion
//! time. Such an attempt creates no [`AttemptRecord`] and never changes
//! `last_attempt`; its effect on the state is:
//!
//! * **Success** sets `last_success_ms` to the completion time and resets
//!   `consecutive_failures` to 0, releasing automatic failure backoff.
//! * **Failure** leaves `last_success_ms` and `consecutive_failures` as they
//!   are. It never increases the automatic backoff.
//! * **Either outcome** starts a fresh `min_pause_ms` window from the external
//!   completion time. This pause is shared by interval and threshold triggers.
//!   `decide` waits for the longer of the automatic pause/backoff (from the
//!   last automatic completion) and the manual pause (from the last external
//!   completion). After `min_pause_ms` without another external attempt the
//!   manual pause has expired, so it cannot block a start forever.
//! * **While an automatic attempt is in flight** the call returns
//!   [`ExternalAttemptError::InFlight`] and changes nothing: an external
//!   caller must neither reset nor complete somebody else's running job.
//!
//! The persisted `StatisticLastReduct` is in Unix seconds and is only needed
//! at startup. [`seed_last_success_from_unix_secs`] converts a plausible legacy
//! statistic to a monotonic seed. The Rust preview also stores the latest
//! strict success at millisecond precision alongside cooldown anchors and the
//! recent automatic failure streak. Its age may predate the current monotonic
//! origin, and a future date yields zero elapsed time after clock rollback.
//! All runtime decisions use monotonic time.
//!
//! # Integration contract (statistics ownership)
//!
//! The scheduler is pure and never persists anything. G1 is read-only per
//! `DESIGN.md`: the host must report `statsUpdated = false` unless it really
//! wrote a statistic. If G1 does write `StatisticLastReduct`, the **single
//! owner** must be the CLI host (`main.rs`), not `plan`, `status`, `win` or
//! `output`. For G2 the recommended owner is the long-lived GUI process; the
//! CLI then must not write the same key. In both cases exactly one component
//! per stage may write it, and the written value must record the actual
//! outcome (last attempt/success), not be inferred from `statsUpdated`.

/// Monotonic milliseconds, e.g. `GetTickCount64`. Must advance across sleep.
pub type MonoMillis = u64;

/// Default `AutoreductValue` (`src/main.h`), clamped to 0..=100.
pub const DEFAULT_THRESHOLD_PERCENT: u32 = 90;
/// Default `AutoreductIntervalValue` (`src/main.h`), in minutes.
pub const DEFAULT_INTERVAL_MINUTES: u64 = 30;
/// C `_app_getintervalvalue` lower clamp, minutes.
pub const MIN_INTERVAL_MINUTES: u64 = 1;
/// C `_app_getintervalvalue` upper clamp, minutes.
pub const MAX_INTERVAL_MINUTES: u64 = 1440;
/// C `AUTOREDUCT_COOLDOWN`, seconds.
pub const DEFAULT_MIN_PAUSE_MS: u64 = 30_000;
/// Proposed freshness window for a threshold sample, milliseconds.
pub const DEFAULT_MAX_SNAPSHOT_AGE_MS: u64 = 5_000;
/// Proposed upper bound of the failure backoff, milliseconds.
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 900_000;

/// Bytes in one MiB.
pub const BYTES_PER_MIB: u64 = 1024 * 1024;
/// Bytes in 512 KiB, used for nearest-MiB rounding.
const HALF_MIB: u64 = BYTES_PER_MIB / 2;

/// Saturating elapsed time; a timestamp going backwards yields 0.
pub fn elapsed_ms(now_ms: MonoMillis, since_ms: MonoMillis) -> u64 {
    now_ms.saturating_sub(since_ms)
}

/// Whole-percent usage: `floor(min(used, total) * 100 / total)`.
///
/// `None` means the denominator is zero and the percentage is unavailable.
/// `Some(0)` is a real measurement, not "missing". Arithmetic is done in
/// `u128`; the result is always in `0..=100`.
pub fn usage_percent(used_bytes: u64, total_bytes: u64) -> Option<u32> {
    if total_bytes == 0 {
        return None;
    }
    let used = used_bytes.min(total_bytes);
    Some(((u128::from(used) * 100) / u128::from(total_bytes)) as u32)
}

/// Nearest whole MiB, halves rounded up: `floor((bytes + 512 KiB) / 1 MiB)`.
///
/// Calculated without overflow: `bytes / MiB + (bytes % MiB >= MiB / 2)`.
/// Used only by optional display formatting; C's `--status` prints raw bytes.
pub fn bytes_to_mib_rounded(bytes: u64) -> u64 {
    let mib = bytes / BYTES_PER_MIB;
    let remainder = bytes % BYTES_PER_MIB;
    mib + u64::from(remainder >= HALF_MIB)
}

/// A captured value or an explicit reason why it is missing.
///
/// `ApiError::api` names the failing call, and `code` is its raw code:
/// an NTSTATUS for `NtQuerySystemInformation`, a Win32 error for Win32 calls.
/// `Unavailable` means "not provided / not supported" without an API failure.
/// Never convert any of these variants to a zero value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading<T> {
    /// The API returned this value.
    Available(T),
    /// No value is known and no API call is reported as failed.
    Unavailable,
    /// The capture API failed; `code` is its raw status code.
    ApiError { api: &'static str, code: u32 },
}

impl<T> Default for Reading<T> {
    fn default() -> Self {
        Self::Unavailable
    }
}

impl<T> Reading<T> {
    /// Consume the reading and return the value only if it is available.
    pub fn available(self) -> Option<T> {
        match self {
            Self::Available(value) => Some(value),
            Self::Unavailable | Self::ApiError { .. } => None,
        }
    }

    /// Borrow the value only if it is available.
    pub fn as_ref(&self) -> Option<&T> {
        match self {
            Self::Available(value) => Some(value),
            Self::Unavailable | Self::ApiError { .. } => None,
        }
    }

    /// True only for [`Reading::Available`].
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }
}

/// Physical, pagefile or cache usage derived from one raw reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryMetrics {
    /// Total bytes reported by the source.
    pub total_bytes: u64,
    /// Available/free bytes as reported; may exceed `total_bytes` on bad input.
    pub available_bytes: u64,
    /// `total_bytes.saturating_sub(available_bytes)` (or the clamped used value).
    pub used_bytes: u64,
    /// `floor(used / total * 100)`; `None` when `total_bytes == 0`.
    pub usage_percent: Option<u32>,
}

impl MemoryMetrics {
    /// Build from an API that reports total and available bytes
    /// (`GlobalMemoryStatusEx`, `AvailablePages`, cache `PeakSize - CurrentSize`).
    ///
    /// `used_bytes` saturates at 0 when `available_bytes > total_bytes`; the
    /// raw available value is preserved and `usage_percent` becomes `Some(0)`.
    pub fn from_total_available(total_bytes: u64, available_bytes: u64) -> Self {
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        Self {
            total_bytes,
            available_bytes,
            used_bytes,
            usage_percent: usage_percent(used_bytes, total_bytes),
        }
    }

    /// Build from an API that reports total and used bytes (pagefile, cache).
    ///
    /// `used_bytes` is clamped to `total_bytes`; `available_bytes` is then
    /// `total_bytes - used_bytes`. The percentage is derived from the clamped
    /// used value and is `None` when total is zero.
    pub fn from_total_used(total_bytes: u64, used_bytes: u64) -> Self {
        let used_bytes = used_bytes.min(total_bytes);
        Self {
            total_bytes,
            available_bytes: total_bytes - used_bytes,
            used_bytes,
            usage_percent: usage_percent(used_bytes, total_bytes),
        }
    }

    /// True when a percentage can be computed (total is non-zero).
    pub fn has_usage_percent(&self) -> bool {
        self.usage_percent.is_some()
    }
}

/// System commit limit/charge. Deliberately distinct from [`MemoryMetrics`]
/// used for paging-file occupancy; the two are not interchangeable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitMetrics {
    /// Commit limit in bytes (`CommitLimit * PageSize` or equivalent).
    pub limit_bytes: u64,
    /// Committed bytes (`CommittedPages * PageSize` or equivalent).
    pub committed_bytes: u64,
    /// `limit_bytes.saturating_sub(committed_bytes)`.
    pub available_bytes: u64,
    /// `floor(committed / limit * 100)`; `None` when `limit_bytes == 0`.
    pub usage_percent: Option<u32>,
    /// System-wide maximum since boot. It may exceed a subsequently lowered
    /// limit. A missing or inconsistent peak never invalidates the headroom.
    pub peak_bytes: Option<u64>,
}

impl CommitMetrics {
    /// Build commit metrics from a raw limit and committed charge.
    pub fn new(limit_bytes: u64, committed_bytes: u64) -> Self {
        Self {
            limit_bytes,
            committed_bytes,
            available_bytes: limit_bytes.saturating_sub(committed_bytes),
            usage_percent: usage_percent(committed_bytes, limit_bytes),
            peak_bytes: None,
        }
    }

    /// Convert one GetPerformanceInfo result. Never clamp an impossible
    /// charge to a plausible "no headroom", or combine fields from two calls.
    pub fn from_system_pages(total: u64, limit: u64, peak: u64, page_size: u64) -> Option<Self> {
        if limit == 0 || !Self::valid_page_size(page_size) {
            return None;
        }
        let available_bytes = limit.checked_sub(total)?.checked_mul(page_size)?;
        let limit_bytes = limit.checked_mul(page_size)?;
        let committed_bytes = total.checked_mul(page_size)?;
        Some(Self {
            limit_bytes,
            committed_bytes,
            available_bytes,
            usage_percent: usage_percent(committed_bytes, limit_bytes),
            peak_bytes: peak.checked_mul(page_size).filter(|bytes| *bytes >= committed_bytes),
        })
    }

    /// Base pages on the supported Windows architectures, in bytes.
    pub(crate) fn valid_page_size(bytes: u64) -> bool {
        (4096..=65_536).contains(&bytes) && bytes.is_power_of_two()
    }
}

/// One capture of all memory readings with its monotonic timestamp.
///
/// Fields are explicit readings: an unavailable pagefile/commit/cache is not
/// replaced by a zero-filled value. Physical memory is what the CLI
/// `--status` command and the threshold use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Monotonic capture time.
    pub observed_at_ms: MonoMillis,
    /// Physical memory (`GlobalMemoryStatusEx` total/available or NtQuery).
    pub physical: Reading<MemoryMetrics>,
    /// Paging-file occupancy (`SystemPageFileInformation` sums in C).
    pub pagefile: Reading<MemoryMetrics>,
    /// System commit limit/charge — separate from `pagefile`.
    pub commit: Reading<CommitMetrics>,
    /// System cache (`SystemFileCacheInformation`: `PeakSize`/`CurrentSize` in C).
    pub system_cache: Reading<MemoryMetrics>,
}

impl MemorySnapshot {
    /// Borrow physical metrics when the reading is available.
    pub fn physical_metrics(&self) -> Option<&MemoryMetrics> {
        self.physical.as_ref()
    }

    /// The physical-memory sample used by threshold and delta logic.
    pub fn sample(&self) -> Sample {
        Sample {
            observed_at_ms: self.observed_at_ms,
            physical: self.physical,
        }
    }
}

/// One display channel. A failed read and a skipped read have distinct
/// effects. Only a successful sample can move the age anchor or lift a
/// stale marker. The previous good value is never fed to the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MetricHistory<T> {
    latest: Option<Reading<T>>,
    last_good: Option<(T, MonoMillis)>,
    fresh_until_ms: Option<MonoMillis>,
}

impl<T: Copy> MetricHistory<T> {
    fn record(&mut self, reading: Reading<T>, at_ms: MonoMillis, validity_ms: u64) {
        self.latest = Some(reading);
        self.fresh_until_ms = None;
        if let Reading::Available(value) = reading {
            self.last_good = Some((value, at_ms));
            self.fresh_until_ms = Some(at_ms.saturating_add(validity_ms));
        }
    }

    pub fn latest(&self) -> Option<&Reading<T>> {
        self.latest.as_ref()
    }

    pub fn value(&self) -> Option<&T> {
        self.last_good.as_ref().map(|(value, _)| value)
    }

    pub fn last_success_ms(&self) -> Option<MonoMillis> {
        self.last_good.map(|(_, at)| at)
    }

    /// An immediate error may mark a zero-age value stale. No previous
    /// measurement means there is no number or age to display.
    pub fn stale_age_ms(&self, now: MonoMillis) -> Option<u64> {
        let at = self.last_success_ms()?;
        if at <= now && self.fresh_until_ms.is_some_and(|until| now <= until) {
            return None;
        }
        Some(now.saturating_sub(at))
    }
}

/// Read-only display history shared by the dashboard and tray. Physical
/// samples are stamped before the heavy queries, so a slow query cannot
/// make the earlier physical result appear younger.
#[derive(Debug, Clone, Default)]
pub struct MemoryMonitor {
    pub physical: MetricHistory<MemoryMetrics>,
    pub pagefile: MetricHistory<MemoryMetrics>,
    pub system_cache: MetricHistory<MemoryMetrics>,
    pub commit: MetricHistory<CommitMetrics>,
    pub now_ms: MonoMillis,
    previous_peak: Option<(MonoMillis, u64, u64)>,
    between_peak_bytes: Option<u64>,
}

impl MemoryMonitor {
    /// A short, newly recorded system peak visible between two consecutive,
    /// trustworthy full snapshots. Other spikes cannot be inferred here.
    pub fn between_peak_bytes(&self) -> Option<u64> {
        self.between_peak_bytes
    }

    fn break_chain(&mut self) {
        self.previous_peak = None;
        self.between_peak_bytes = None;
    }

    /// Before Explorer re-registration and on each monitoring tick, age
    /// previous values without fabricating a failed query or advancing time
    /// of last success. A missed full reading ends a peak comparison.
    pub fn refresh_age(&mut self, now: MonoMillis) {
        if now < self.now_ms || self.commit.stale_age_ms(now).is_some() {
            self.break_chain();
        }
        self.now_ms = now;
    }

    /// A short suspend may fit inside an ordinary sampling interval. Treat
    /// the pre-sleep data as stale even if the monotonic clock hardly moved.
    pub fn note_resume(&mut self, now: MonoMillis) {
        self.now_ms = now;
        self.physical.fresh_until_ms = None;
        self.pagefile.fresh_until_ms = None;
        self.system_cache.fresh_until_ms = None;
        self.commit.fresh_until_ms = None;
        self.break_chain();
    }

    /// Record a base tick or a physical reading already made by an automatic
    /// deadline or a worker completion. The other three channels are skipped.
    pub fn observe_light(&mut self, sample: Sample, now: MonoMillis, validity_ms: u64) {
        self.refresh_age(now);
        let reading = match sample.physical {
            Reading::Available(_) if !sample.is_valid() => Reading::Unavailable,
            other => other,
        };
        self.physical.record(reading, sample.observed_at_ms, validity_ms);
        if !reading.is_available() || self.physical.stale_age_ms(now).is_some() {
            self.break_chain();
        }
    }

    /// No API calls. The host supplies the freshness allowances for its
    /// current base and full cadence, including timer scheduling tolerance.
    pub fn observe_full(
        &mut self, snapshot: &MemorySnapshot, now: MonoMillis, base_ms: u64, full_ms: u64,
    ) {
        self.observe_light(snapshot.sample(), now, base_ms);
        let at = snapshot.observed_at_ms;
        self.pagefile.record(snapshot.pagefile, at, full_ms);
        self.system_cache.record(snapshot.system_cache, at, full_ms);
        let commit = match snapshot.commit {
            Reading::Available(value) if value.limit_bytes == 0
                || value.committed_bytes > value.limit_bytes => Reading::Unavailable,
            other => other,
        };
        self.commit.record(commit, at, full_ms);
        let previous = self.previous_peak;
        self.break_chain();
        if !snapshot.sample().is_valid() || !snapshot.pagefile.is_available()
            || !snapshot.system_cache.is_available() || self.physical.stale_age_ms(now).is_some()
            || self.commit.stale_age_ms(now).is_some()
        {
            return;
        }
        let Some(value) = commit.available() else { return; };
        let Some(peak) = value.peak_bytes.filter(|bytes| *bytes >= value.committed_bytes) else {
            return;
        };
        if let Some((prev_at, prev_peak, prev_total)) = previous
            && prev_at < at && at - prev_at <= full_ms
            && peak > prev_peak && peak > prev_total && peak > value.committed_bytes
        {
            self.between_peak_bytes = Some(peak);
        }
        self.previous_peak = Some((at, peak, value.committed_bytes));
    }
}

/// A timestamped physical-memory reading with explicit validity.
///
/// A sample is valid for threshold/delta logic only when its `physical` reading
/// is `Reading::Available` **and** `usage_percent` is `Some` (total non-zero).
/// Freshness is evaluated separately against a caller-supplied `now` and
/// maximum age; a sample with a timestamp in the future is not fresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Monotonic capture time.
    pub observed_at_ms: MonoMillis,
    /// Physical memory reading or the explicit reason it is missing.
    pub physical: Reading<MemoryMetrics>,
}

impl Sample {
    /// A sample with an available physical reading.
    pub fn available(observed_at_ms: MonoMillis, metrics: MemoryMetrics) -> Self {
        Self {
            observed_at_ms,
            physical: Reading::Available(metrics),
        }
    }

    /// A sample whose physical reading is explicitly unavailable.
    pub fn unavailable(observed_at_ms: MonoMillis) -> Self {
        Self {
            observed_at_ms,
            physical: Reading::Unavailable,
        }
    }

    /// A sample whose physical reading failed with a raw API code.
    pub fn api_error(observed_at_ms: MonoMillis, api: &'static str, code: u32) -> Self {
        Self {
            observed_at_ms,
            physical: Reading::ApiError { api, code },
        }
    }

    /// Borrow physical metrics only for a consistent RAM pair. The generic
    /// metrics constructor retains malformed raw values for diagnostics.
    pub fn metrics(&self) -> Option<&MemoryMetrics> {
        self.physical.as_ref().filter(|value| {
            value.total_bytes > 0 && value.available_bytes <= value.total_bytes
        })
    }

    /// Usage percent if the reading is available and the total is non-zero.
    pub fn usage_percent(&self) -> Option<u32> {
        self.metrics().and_then(|metrics| metrics.usage_percent)
    }

    /// Valid for threshold/delta logic: available reading with a percentage.
    pub fn is_valid(&self) -> bool {
        self.usage_percent().is_some()
    }

    /// Age at `now_ms`; `None` when the timestamp lies in the future.
    pub fn age_at(&self, now_ms: MonoMillis) -> Option<u64> {
        now_ms.checked_sub(self.observed_at_ms)
    }

    /// Fresh when `observed_at_ms <= now_ms` and age ≤ `max_age_ms`.
    pub fn is_fresh(&self, now_ms: MonoMillis, max_age_ms: u64) -> bool {
        self.age_at(now_ms)
            .is_some_and(|age| age <= max_age_ms)
    }

    /// Usage percent only for a fresh **and** valid sample.
    pub fn fresh_usage_percent(&self, now_ms: MonoMillis, max_age_ms: u64) -> Option<u32> {
        if self.is_fresh(now_ms, max_age_ms) {
            self.usage_percent()
        } else {
            None
        }
    }
}

/// Difference between two valid physical-memory samples.
///
/// Byte deltas are signed `i128` so even extreme `u64` values cannot overflow.
/// `usage_percent_delta` is positive when usage grew. "Trend" is the sign of
/// this value. Delta is only computed by [`delta_between`] /
/// [`DeltaTracker`] from two valid samples; never from unavailable readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryDelta {
    /// Timestamp of the earlier valid sample.
    pub previous_at_ms: MonoMillis,
    /// Timestamp of the later valid sample.
    pub current_at_ms: MonoMillis,
    /// `current_at_ms - previous_at_ms`, saturating at 0.
    pub elapsed_ms: u64,
    /// `current.used_bytes - previous.used_bytes`.
    pub used_bytes_delta: i128,
    /// `current.available_bytes - previous.available_bytes`.
    pub available_bytes_delta: i128,
    /// `current.usage_percent - previous.usage_percent`.
    pub usage_percent_delta: i32,
}

/// Difference between two valid samples, or `None` if either is invalid.
pub fn delta_between(previous: &Sample, current: &Sample) -> Option<MemoryDelta> {
    let previous_metrics = previous.metrics()?;
    let current_metrics = current.metrics()?;
    let previous_percent = previous_metrics.usage_percent?;
    let current_percent = current_metrics.usage_percent?;
    Some(MemoryDelta {
        previous_at_ms: previous.observed_at_ms,
        current_at_ms: current.observed_at_ms,
        elapsed_ms: elapsed_ms(current.observed_at_ms, previous.observed_at_ms),
        used_bytes_delta: i128::from(current_metrics.used_bytes)
            - i128::from(previous_metrics.used_bytes),
        available_bytes_delta: i128::from(current_metrics.available_bytes)
            - i128::from(previous_metrics.available_bytes),
        usage_percent_delta: current_percent as i32 - previous_percent as i32,
    })
}

/// Keeps the last valid sample and reports a delta for each new valid sample.
///
/// Invalid samples (unavailable reading, API error, zero total) are skipped:
/// they return `None`, do not replace the baseline, and the next valid sample
/// is compared with the last valid one (including the longer elapsed time).
/// Age/freshness is a separate decision; this tracker is for displayed deltas.
#[derive(Debug, Clone, Default)]
pub struct DeltaTracker {
    last_valid: Option<Sample>,
}

impl DeltaTracker {
    /// Empty tracker (no baseline yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// The baseline used for the next delta, if any valid sample was seen.
    pub fn last_valid(&self) -> Option<&Sample> {
        self.last_valid.as_ref()
    }

    /// Observe a sample; returns a delta only when a previous valid sample
    /// exists. An invalid sample is ignored and leaves the baseline intact.
    pub fn observe(&mut self, sample: Sample) -> Option<MemoryDelta> {
        if !sample.is_valid() {
            return None;
        }
        let delta = self
            .last_valid
            .as_ref()
            .and_then(|previous| delta_between(previous, &sample));
        self.last_valid = Some(sample);
        delta
    }

    /// Forget the baseline.
    pub fn reset(&mut self) {
        self.last_valid = None;
    }
}

/// Automatic-cleanup policy (C config values plus Rust-only timing policy).
///
/// Build from C configuration with [`AutoPolicy::from_config`], which applies
/// C's clamps. A struct literal is accepted for tests/future hosts as-is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoPolicy {
    /// C `AutoreductEnable`: threshold trigger enabled.
    pub threshold_enabled: bool,
    /// C `AutoreductValue`, clamped to 0..=100 (90 default).
    pub threshold_percent: u32,
    /// C `AutoreductIntervalEnable`: interval trigger enabled.
    pub interval_enabled: bool,
    /// C `AutoreductIntervalValue` in milliseconds (30 min default).
    pub interval_ms: u64,
    /// A threshold sample older than this is ignored (5 s default).
    pub max_snapshot_age_ms: u64,
    /// Minimum pause after any completed attempt; C's cooldown (30 s default).
    pub min_pause_ms: u64,
    /// Upper bound of the exponential failure backoff (15 min default).
    pub max_backoff_ms: u64,
}

impl Default for AutoPolicy {
    fn default() -> Self {
        Self {
            threshold_enabled: false,
            threshold_percent: DEFAULT_THRESHOLD_PERCENT,
            interval_enabled: false,
            interval_ms: DEFAULT_INTERVAL_MINUTES * 60_000,
            max_snapshot_age_ms: DEFAULT_MAX_SNAPSHOT_AGE_MS,
            min_pause_ms: DEFAULT_MIN_PAUSE_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
        }
    }
}

impl AutoPolicy {
    /// Apply C `_app_getlimitvalue`/`_app_getintervalvalue` clamps:
    /// threshold 0..=100, interval 1..=1440 minutes. C's defaults remain
    /// disabled triggers, 90% and 30 minutes.
    pub fn from_config(
        threshold_enabled: bool,
        threshold_value: u64,
        interval_enabled: bool,
        interval_minutes: u64,
    ) -> Self {
        let threshold_percent = threshold_value.min(100) as u32;
        let interval_ms =
            interval_minutes.clamp(MIN_INTERVAL_MINUTES, MAX_INTERVAL_MINUTES) * 60_000;
        Self {
            threshold_enabled,
            threshold_percent,
            interval_enabled,
            interval_ms,
            ..Self::default()
        }
    }

    /// Interval trigger: no success yet means due (C's unset statistic),
    /// otherwise due when `interval_ms` has elapsed since the last success.
    pub fn interval_due(&self, now_ms: MonoMillis, last_success_ms: Option<MonoMillis>) -> bool {
        if !self.interval_enabled {
            return false;
        }
        match last_success_ms {
            Some(last_success) => elapsed_ms(now_ms, last_success) >= self.interval_ms,
            None => true,
        }
    }

    /// Threshold trigger: enabled, fresh valid sample at or above threshold.
    pub fn threshold_due(&self, now_ms: MonoMillis, sample: Option<&Sample>) -> bool {
        if !self.threshold_enabled {
            return false;
        }
        let Some(sample) = sample else {
            return false;
        };
        sample.is_fresh(now_ms, self.max_snapshot_age_ms)
            && sample
                .usage_percent()
                .is_some_and(|percent| percent >= self.threshold_percent)
    }

    /// Required wait before the next start after `consecutive_failures`
    /// failures since the last success.
    ///
    /// `failures == 0` → `min_pause_ms`. For `n >= 1`:
    /// `min(min_pause_ms * 2^(n-1), max_backoff_ms).max(min_pause_ms)`.
    /// The shift is capped at 31 and multiplication saturates, so absurd
    /// failure counts cannot overflow. A success resets `n` to 0.
    pub fn retry_delay_ms(&self, consecutive_failures: u32) -> u64 {
        if consecutive_failures == 0 {
            return self.min_pause_ms;
        }
        let shift = (consecutive_failures - 1).min(31);
        let exponential = self.min_pause_ms.saturating_mul(1u64 << shift);
        exponential.min(self.max_backoff_ms).max(self.min_pause_ms)
    }
}

/// Which condition(s) requested a cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Triggers {
    /// Interval since the last success (or no success yet) is due.
    pub interval: bool,
    /// Fresh valid sample is at or above the threshold.
    pub threshold: bool,
}

impl Triggers {
    /// True when at least one trigger holds.
    pub fn any(self) -> bool {
        self.interval || self.threshold
    }
}

/// Outcome of a cleanup attempt as seen by the automatic scheduler.
///
/// `Success` is reserved for a completed cleanup with at least one successful
/// region and zero failed regions (C `_app_cleanup_succeeded`). Partial
/// success is `Failure` here: it must not silence the threshold/backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Completed, no failed regions, at least one successful region.
    Success,
    /// Total failure, partial failure, cancelled or not completed.
    Failure,
}

impl AttemptOutcome {
    /// C success rule (`src/main.c:403`):
    /// `completed && failed_count == 0 && succeeded_count > 0`.
    ///
    /// `statsUpdated` is intentionally not an argument: a statistics write
    /// (C also does it for partial success) never makes an attempt successful.
    pub fn from_region_counts(completed: bool, succeeded_count: u32, failed_count: u32) -> Self {
        if completed && failed_count == 0 && succeeded_count > 0 {
            Self::Success
        } else {
            Self::Failure
        }
    }
}

/// Record of one cleanup attempt, including an attempt still in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    /// Monotonic time the attempt was started.
    pub started_at_ms: MonoMillis,
    /// Monotonic completion time; `None` while in flight.
    pub finished_at_ms: Option<MonoMillis>,
    /// Outcome; `None` while in flight.
    pub outcome: Option<AttemptOutcome>,
    /// Triggers that caused this attempt.
    pub triggers: Triggers,
}

/// Snapshot of scheduler state for explicit status display.
///
/// `last_attempt` and `last_success_ms` are separate; either may be `None`
/// ("no attempt yet" / "no success yet"). `last_attempt` is the most recent
/// automatic attempt: manual/external attempts are reported through
/// [`AutoScheduler::note_external_attempt`] and do not create a record.
/// `consecutive_failures` is the automatic backoff exponent and is reset only
/// by success (automatic or external).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoStatus {
    /// Most recent attempt, in flight or completed.
    pub last_attempt: Option<AttemptRecord>,
    /// Completion time of the last successful cleanup, if any.
    pub last_success_ms: Option<MonoMillis>,
    /// Failures since the last success (success resets to 0).
    pub consecutive_failures: u32,
    /// True while an attempt has been started and not yet completed.
    pub in_flight: bool,
}

impl AutoStatus {
    /// True only when a last successful cleanup is known.
    pub fn has_success(&self) -> bool {
        self.last_success_ms.is_some()
    }
}

/// Result of one scheduler decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoDecision {
    /// Start exactly one cleanup now. `triggers` explains why (both may hold).
    Start {
        /// The conditions that requested this start.
        triggers: Triggers,
    },
    /// At least one trigger holds, but the pause/backoff has not elapsed.
    Throttled {
        /// The conditions that hold now.
        triggers: Triggers,
        /// Milliseconds until starting is allowed again.
        wait_remaining_ms: u64,
    },
    /// No trigger currently holds.
    Idle,
    /// A cleanup attempt is already in flight; do not start another.
    InFlight,
}

/// Error returned by [`AutoScheduler::complete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteError {
    /// No attempt was started by this scheduler.
    NotInFlight,
    /// The completion timestamp is earlier than the attempt's start.
    TimeBeforeStart,
}

/// Error returned by [`AutoScheduler::note_external_attempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAttemptError {
    /// An automatic attempt is in flight and must be finished with
    /// [`AutoScheduler::complete`]. The scheduler state was not changed.
    InFlight,
}

/// Rust preview cleanup history. Unix milliseconds are used only when
/// writing a completed attempt and when starting a new process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PersistedAutoHistory {
    pub(crate) auto_finished_unix_ms: Option<u64>,
    pub(crate) external_finished_unix_ms: Option<u64>,
    pub(crate) consecutive_failures: u32,
    pub(crate) strict_success_unix_ms: Option<u64>,
    pub(crate) clock_epoch: u64,
}

/// Failures known to have expired when this process read the shared profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoHistoryExpiry {
    pub(crate) clock_epoch: u64,
    pub(crate) through_unix_ms: u64,
}

/// Cooldown anchors in the monotonic clock's coordinate system. Restoring
/// an attempt from before the current boot can yield a negative anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoHistory {
    auto_finished_ms: Option<i128>,
    external_finished_ms: Option<i128>,
    history_expiry: Option<AutoHistoryExpiry>,
}

impl AutoHistory {
    pub(crate) fn finish_unix_ms(
        self,
        is_auto: bool,
        now_mono_ms: MonoMillis,
        now_wall_ms: u64,
    ) -> Option<u64> {
        let finished_ms = if is_auto {
            self.auto_finished_ms
        } else {
            self.external_finished_ms
        };
        let age_ms = (i128::from(now_mono_ms) - finished_ms?).max(0);
        u64::try_from(i128::from(now_wall_ms) - age_ms)
            .ok()
            .filter(|&timestamp| timestamp > 0)
    }

    pub(crate) fn history_expiry(self) -> Option<AutoHistoryExpiry> {
        self.history_expiry
    }
}

/// Pure automatic-cleanup scheduler.
///
/// Call [`AutoScheduler::decide`] on each evaluation tick with the current
/// monotonic time and the latest physical-memory sample. On `Start`, perform
/// exactly one cleanup, call [`AutoScheduler::complete`] with its real outcome
/// and the monotonic completion time, and only then allow further starts.
/// This object never performs cleanup, I/O or clock reads.
#[derive(Debug, Clone)]
pub struct AutoScheduler {
    policy: AutoPolicy,
    last_attempt: Option<AttemptRecord>,
    // Rust history can restore a success from before the monotonic origin.
    last_success_ms: Option<i128>,
    consecutive_failures: u32,
    in_flight: bool,
    /// Completion time of an automatic attempt restored at startup. Live
    /// attempts use their own record and replace this anchor on completion.
    restored_auto_finished_ms: Option<i128>,
    /// Old saved failures discarded at startup. A new accepted auto failure
    /// can retire precisely these older records from the shared profile.
    history_expiry: Option<AutoHistoryExpiry>,
    /// Completion time of the most recent manual/external attempt. Anchors a
    /// `min_pause_ms` window only; it never enters the failure backoff.
    last_external_attempt_ms: Option<i128>,
}

impl AutoScheduler {
    /// Create a scheduler with no history: no attempt, no success, no backoff.
    pub fn new(policy: AutoPolicy) -> Self {
        Self::with_last_success(policy, None)
    }

    /// Create a scheduler with a restored last-success timestamp.
    ///
    /// Use this for G2 when `StatisticLastReduct` is read from config: the
    /// host converts the saved wall-clock age into a monotonic timestamp
    /// (`now_mono - elapsed_since_success`) and passes it here. `None` behaves
    /// exactly like [`AutoScheduler::new`] (no success yet). A restored
    /// timestamp creates no attempt record. For compatibility it anchors the
    /// shared minimum pause as well as the interval.
    pub fn with_last_success(
        policy: AutoPolicy,
        last_success_ms: Option<MonoMillis>,
    ) -> Self {
        Self {
            policy,
            last_attempt: None,
            last_success_ms: last_success_ms.map(i128::from),
            consecutive_failures: 0,
            in_flight: false,
            restored_auto_finished_ms: None,
            history_expiry: None,
            last_external_attempt_ms: None,
        }
    }

    /// Create a scheduler from persisted `StatisticLastReduct` (Unix seconds).
    ///
    /// `now_mono_ms` and `now_wall_secs` must be read for the same instant.
    /// Delegates to [`seed_last_success_from_unix_secs`]: only a plausible,
    /// non-expired saved success becomes `last_success_ms`; otherwise the
    /// result is identical to [`AutoScheduler::with_last_success`] with
    /// `None` (no history, interval due once). No attempt record is created.
    /// After startup scheduling uses only the monotonic clock.
    pub fn with_last_success_from_unix_secs(
        policy: AutoPolicy,
        now_mono_ms: MonoMillis,
        now_wall_secs: u64,
        saved_unix_secs: Option<u64>,
    ) -> Self {
        Self::with_last_success(
            policy,
            seed_last_success_from_unix_secs(&policy, now_mono_ms, now_wall_secs, saved_unix_secs),
        )
    }

    /// Restore the Rust preview's strict success and cooldown history once.
    /// Future Rust timestamps grant no elapsed time. The legacy statistic
    /// supplies the compatibility seed when the Rust success is missing.
    pub fn with_persisted_history(
        policy: AutoPolicy,
        now_mono_ms: MonoMillis,
        now_wall_ms: u64,
        statistic_seed: Option<u64>,
        history: Option<PersistedAutoHistory>,
    ) -> Self {
        let mut scheduler = Self::with_last_success_from_unix_secs(
            policy,
            now_mono_ms,
            now_wall_ms / 1_000,
            statistic_seed,
        );
        if let Some(history) = history {
            if let Some(success) = history.strict_success_unix_ms {
                let age_ms = now_wall_ms.saturating_sub(success);
                scheduler.last_success_ms = Some(i128::from(now_mono_ms) - i128::from(age_ms));
            }
            let restore = |saved: Option<u64>, max_age_ms: u64| {
                let age_ms = now_wall_ms.saturating_sub(saved?);
                (age_ms <= max_age_ms).then(|| i128::from(now_mono_ms) - i128::from(age_ms))
            };
            scheduler.restored_auto_finished_ms = restore(
                history.auto_finished_unix_ms,
                policy.max_backoff_ms.max(policy.min_pause_ms),
            );
            if scheduler.restored_auto_finished_ms.is_some() {
                scheduler.consecutive_failures = history.consecutive_failures;
            } else if history.consecutive_failures > 0 {
                scheduler.history_expiry = history.auto_finished_unix_ms.map(|through_unix_ms| {
                    AutoHistoryExpiry { clock_epoch: history.clock_epoch, through_unix_ms }
                });
            }
            scheduler.last_external_attempt_ms =
                restore(history.external_finished_unix_ms, policy.min_pause_ms);
        }
        scheduler
    }

    /// The policy used by this scheduler.
    pub fn policy(&self) -> AutoPolicy {
        self.policy
    }

    /// Apply changes without clearing the active attempt or its history.
    pub fn set_policy(&mut self, policy: AutoPolicy) {
        self.policy = policy;
    }

    /// Current state for display; absent data is explicit `None`.
    pub fn status(&self) -> AutoStatus {
        AutoStatus {
            last_attempt: self.last_attempt.clone(),
            last_success_ms: self.last_success_ms(),
            consecutive_failures: self.consecutive_failures,
            in_flight: self.in_flight,
        }
    }

    /// Last attempt (in flight or completed), if any.
    pub fn last_attempt(&self) -> Option<&AttemptRecord> {
        self.last_attempt.as_ref()
    }

    /// Completion time of the last successful cleanup if it is representable
    /// on the current monotonic clock. Older successes still affect decisions.
    pub fn last_success_ms(&self) -> Option<MonoMillis> {
        self.last_success_ms.and_then(|time| u64::try_from(time).ok())
    }

    /// Milliseconds until the interval is due, when its trigger is enabled.
    pub(crate) fn interval_remaining_ms(&self, now_ms: MonoMillis) -> Option<u64> {
        self.policy.interval_enabled.then(|| {
            if self.policy.interval_ms == 0 {
                return 0;
            }
            self.last_success_ms.map_or(0, |time| {
                let due = time + i128::from(self.policy.interval_ms);
                u64::try_from((due - i128::from(now_ms)).max(0)).unwrap_or(u64::MAX)
            })
        })
    }

    /// Number of failures since the last success.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// True while a started attempt has not been completed.
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Completion time of the most recent manual/external attempt, if any.
    /// This is the anchor of the shared `min_pause_ms` window; it is not an
    /// automatic attempt and does not by itself affect `consecutive_failures`.
    /// A time from before the current boot is not representable here but is
    /// still taken into account by [`AutoScheduler::pause_remaining_ms`].
    pub fn last_external_attempt_ms(&self) -> Option<MonoMillis> {
        self.last_external_attempt_ms.and_then(|time| u64::try_from(time).ok())
    }

    fn auto_finished_ms(&self) -> Option<i128> {
        self.last_attempt
            .as_ref()
            .and_then(|attempt| attempt.finished_at_ms)
            .map(i128::from)
            .or(self.restored_auto_finished_ms)
    }

    pub(crate) fn completion_history(&self) -> AutoHistory {
        AutoHistory {
            auto_finished_ms: self.auto_finished_ms(),
            external_finished_ms: self.last_external_attempt_ms,
            history_expiry: self.history_expiry,
        }
    }

    /// Milliseconds until both the automatic pause/backoff (measured from the
    /// last automatic completion) and the shared minimum pause (external or
    /// compatibility anchor) have elapsed. `0` means no pause is active.
    pub fn pause_remaining_ms(&self, now_ms: MonoMillis) -> u64 {
        let remaining = |finished_at_ms: Option<i128>, required_ms: u64| {
            finished_at_ms.map_or(0, |time| {
                let elapsed = (i128::from(now_ms) - time).max(0);
                required_ms.saturating_sub(u64::try_from(elapsed).unwrap_or(u64::MAX))
            })
        };
        let since_auto = remaining(
            self.auto_finished_ms(),
            self.policy.retry_delay_ms(self.consecutive_failures),
        );
        since_auto.max(remaining(
            self.last_external_attempt_ms.max(self.last_success_ms),
            self.policy.min_pause_ms,
        ))
    }

    /// Evaluate triggers and pause/backoff. Returns `Start` at most once until
    /// the corresponding attempt is completed; on `Start` the attempt is
    /// recorded as in flight immediately.
    pub fn decide(&mut self, now_ms: MonoMillis, sample: Option<&Sample>) -> AutoDecision {
        if self.in_flight {
            return AutoDecision::InFlight;
        }

        let triggers = Triggers {
            interval: self.interval_remaining_ms(now_ms) == Some(0),
            threshold: self.policy.threshold_due(now_ms, sample),
        };
        if !triggers.any() {
            return AutoDecision::Idle;
        }

        if self
            .last_attempt
            .as_ref()
            .is_some_and(|attempt| attempt.finished_at_ms.is_none())
        {
            return AutoDecision::InFlight;
        }

        let wait_remaining_ms = self.pause_remaining_ms(now_ms);
        if wait_remaining_ms > 0 {
            return AutoDecision::Throttled {
                triggers,
                wait_remaining_ms,
            };
        }

        self.in_flight = true;
        self.last_attempt = Some(AttemptRecord {
            started_at_ms: now_ms,
            finished_at_ms: None,
            outcome: None,
            triggers,
        });
        AutoDecision::Start { triggers }
    }

    /// Complete the in-flight attempt and apply its outcome.
    ///
    /// `now_ms` is the monotonic completion time (not the start). A success
    /// sets `last_success_ms` to it and resets the failure count; a failure
    /// leaves `last_success_ms` untouched and grows the backoff. The next
    /// pause is always measured from this completion time.
    pub fn complete(
        &mut self,
        now_ms: MonoMillis,
        outcome: AttemptOutcome,
    ) -> Result<(), CompleteError> {
        if !self.in_flight {
            return Err(CompleteError::NotInFlight);
        }
        let Some(attempt) = self.last_attempt.as_mut() else {
            return Err(CompleteError::NotInFlight);
        };
        if now_ms < attempt.started_at_ms {
            return Err(CompleteError::TimeBeforeStart);
        }
        attempt.finished_at_ms = Some(now_ms);
        attempt.outcome = Some(outcome);
        self.in_flight = false;
        self.restored_auto_finished_ms = None;

        match outcome {
            AttemptOutcome::Success => self.record_success(now_ms),
            AttemptOutcome::Failure => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Record the result of a manual/hotkey/tray (non-automatic) cleanup.
    ///
    /// `now_ms` is the monotonic completion time. This call does not create or
    /// modify [`AutoScheduler::last_attempt`] and does not run automatic
    /// triggers. A success updates `last_success_ms` and resets the failure
    /// streak, releasing automatic backoff; a failure leaves both unchanged
    /// and never grows the automatic backoff. Either outcome starts a fresh
    /// `min_pause_ms` window shared by both triggers: `decide` waits for the
    /// longer of this pause and the automatic pause/backoff.
    ///
    /// Returns [`ExternalAttemptError::InFlight`] while an automatic attempt
    /// is in flight and changes nothing in that case. Call this only after
    /// the external cleanup has really completed; a rejected or busy request
    /// is not an attempt and must not be reported here.
    pub fn note_external_attempt(
        &mut self,
        now_ms: MonoMillis,
        outcome: AttemptOutcome,
    ) -> Result<(), ExternalAttemptError> {
        if self.in_flight
            || self
                .last_attempt
                .as_ref()
                .is_some_and(|attempt| attempt.finished_at_ms.is_none())
        {
            return Err(ExternalAttemptError::InFlight);
        }

        self.last_external_attempt_ms = Some(i128::from(now_ms));
        match outcome {
            AttemptOutcome::Success => self.record_success(now_ms),
            AttemptOutcome::Failure => {}
        }
        Ok(())
    }

    /// State transition shared by automatic and external success.
    fn record_success(&mut self, at_ms: MonoMillis) {
        self.last_success_ms = Some(i128::from(at_ms));
        self.consecutive_failures = 0;
    }
}

/// Seed `last_success` from persisted `StatisticLastReduct` (Unix seconds).
///
/// `now_mono_ms` and `now_wall_secs` must describe the same instant. Let
/// `delta = now_wall_secs − saved_unix_secs`. The saved success is accepted
/// only when `0 <= delta <= policy.interval_ms`; the returned monotonic seed
/// is then `now_mono_ms − delta * 1000`. Otherwise `None` is returned:
///
/// * `saved_unix_secs == None` — no persisted statistic;
/// * `delta < 0` — the statistic lies in the future, i.e. the wall clock was
///   moved back or the value is garbage;
/// * `delta > policy.interval_ms` — the saved success is older than the
///   configured interval, so there is no usable history (even when
///   `interval_enabled` is false, the window is `policy.interval_ms`);
/// * `delta * 1000 > now_mono_ms` — the age cannot be represented on this
///   monotonic clock (for example right after a reboot).
///
/// `None` means "no history": the interval trigger is due once at the next
/// decision, exactly as for [`AutoScheduler::new`]. This helper is pure and
/// reads no clock; the host passes real or fake clocks explicitly. The wall
/// clock is consulted only here, at startup.
pub fn seed_last_success_from_unix_secs(
    policy: &AutoPolicy,
    now_mono_ms: MonoMillis,
    now_wall_secs: u64,
    saved_unix_secs: Option<u64>,
) -> Option<MonoMillis> {
    let saved_unix_secs = saved_unix_secs?;
    let delta_secs = i128::from(now_wall_secs) - i128::from(saved_unix_secs);
    if delta_secs < 0 {
        return None;
    }
    let delta_ms = delta_secs.checked_mul(1_000)?;
    if delta_ms > i128::from(policy.interval_ms) {
        return None;
    }
    let delta_ms = u64::try_from(delta_ms).ok()?;
    now_mono_ms.checked_sub(delta_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pct(at_ms: MonoMillis, percent: u32) -> Sample {
        let total = 1_000u64;
        let available = total - u64::from(percent) * (total / 100);
        Sample::available(at_ms, MemoryMetrics::from_total_available(total, available))
    }

    fn threshold_policy(threshold_percent: u32) -> AutoPolicy {
        AutoPolicy {
            threshold_enabled: true,
            threshold_percent,
            ..AutoPolicy::default()
        }
    }

    #[test]
    fn percent_zero_and_hundred_are_real_values() {
        let idle = MemoryMetrics::from_total_available(1_000, 1_000);
        assert_eq!(idle.used_bytes, 0);
        assert_eq!(idle.usage_percent, Some(0));
        assert!(idle.has_usage_percent());

        let full = MemoryMetrics::from_total_available(1_000, 0);
        assert_eq!(full.used_bytes, 1_000);
        assert_eq!(full.usage_percent, Some(100));

        let half = MemoryMetrics::from_total_available(1_000, 500);
        assert_eq!(half.usage_percent, Some(50));

        // Truncation, not rounding: 2 of 3 bytes is 66%, 999 of 1000 is 99%.
        assert_eq!(MemoryMetrics::from_total_available(3, 1).usage_percent, Some(66));
        assert_eq!(MemoryMetrics::from_total_available(1_000, 1).usage_percent, Some(99));

        // When the API reports more available than total, used saturates at 0.
        let over = MemoryMetrics::from_total_available(1_000, 5_000);
        assert_eq!(over.used_bytes, 0);
        assert_eq!(over.usage_percent, Some(0));
        assert_eq!(over.available_bytes, 5_000);
    }

    #[test]
    fn mib_rounding_is_nearest_whole_mib_with_halves_up() {
        let mib = BYTES_PER_MIB;
        assert_eq!(bytes_to_mib_rounded(0), 0);
        assert_eq!(bytes_to_mib_rounded(1), 0);
        assert_eq!(bytes_to_mib_rounded(mib / 2 - 1), 0);
        assert_eq!(bytes_to_mib_rounded(mib / 2), 1, "exactly 0.5 MiB rounds up");
        assert_eq!(bytes_to_mib_rounded(mib - 1), 1);
        assert_eq!(bytes_to_mib_rounded(mib), 1);
        assert_eq!(bytes_to_mib_rounded(mib + mib / 2), 2);
        assert_eq!(bytes_to_mib_rounded(10 * mib + mib / 2 - 1), 10);
        assert_eq!(bytes_to_mib_rounded(10 * mib + mib / 2), 11);
        // No intermediate `bytes + 512 KiB` addition, so u64::MAX cannot overflow.
        assert_eq!(
            bytes_to_mib_rounded(u64::MAX),
            1 << 44,
            "u64::MAX is just under 2^44 MiB and rounds up to it"
        );
    }

    #[test]
    fn zero_total_makes_percent_unavailable_not_zero() {
        assert_eq!(usage_percent(0, 0), None);
        assert_eq!(usage_percent(5, 0), None);

        let zero = MemoryMetrics::from_total_available(0, 0);
        assert_eq!(zero.usage_percent, None);
        assert_eq!(zero.used_bytes, 0);
        assert!(!zero.has_usage_percent());

        let zero_used_form = MemoryMetrics::from_total_used(0, 0);
        assert_eq!(zero_used_form.usage_percent, None);
        assert_eq!(CommitMetrics::new(0, 0).usage_percent, None);

        let sample = Sample::available(10, zero);
        assert!(!sample.is_valid());
        assert_eq!(sample.usage_percent(), None);
        assert_eq!(sample.fresh_usage_percent(10, 5_000), None);
    }

    #[test]
    fn saturation_and_extreme_values_do_not_overflow() {
        let max = u64::MAX;
        assert_eq!(usage_percent(max, max), Some(100));
        let half = MemoryMetrics::from_total_available(max, max / 2);
        assert_eq!(half.used_bytes, max - max / 2);
        assert_eq!(half.usage_percent, Some(50));

        let full = MemoryMetrics::from_total_available(max, 0);
        assert_eq!(full.used_bytes, max);
        assert_eq!(full.usage_percent, Some(100));

        let one_byte_used = MemoryMetrics::from_total_available(max, max - 1);
        assert_eq!(one_byte_used.used_bytes, 1);
        assert_eq!(one_byte_used.usage_percent, Some(0));

        // used > total on total+used inputs is clamped, not wrapped.
        let clamped = MemoryMetrics::from_total_used(100, 150);
        assert_eq!(clamped.used_bytes, 100);
        assert_eq!(clamped.available_bytes, 0);
        assert_eq!(clamped.usage_percent, Some(100));

        let commit = CommitMetrics::new(100, 150);
        assert_eq!(commit.committed_bytes, 150);
        assert_eq!(commit.available_bytes, 0);
        assert_eq!(commit.usage_percent, Some(100));

        // u64 multiplication by 100 would overflow here; u128 keeps it exact.
        assert_eq!(usage_percent(max, max / 2), Some(100));
        assert_eq!(usage_percent(max / 100 * 99, max / 100), Some(100));
    }

    #[test]
    fn system_commit_bounds_and_peak_are_checked_before_display() {
        let from = CommitMetrics::from_system_pages;
        const PAGE: u64 = 4096;
        for size in [0, 1, 2048, 4095, 6000, 131_072, u64::MAX] {
            assert!(from(1, 2, 1, size).is_none());
        }
        assert!(from(0, 0, 0, PAGE).is_none());
        assert!(from(3, 2, 3, PAGE).is_none());
        assert!(from(0, u64::MAX, 1, PAGE).is_none());
        assert!(from(u64::MAX, u64::MAX, u64::MAX, PAGE).is_none());
        let full = from(5, 5, 9, PAGE).unwrap();
        assert_eq!(full.usage_percent, Some(100));
        assert_eq!(full.available_bytes, 0);
        assert_eq!(full.peak_bytes, Some(9 * PAGE), "limit may have fallen since the peak");
        for peak in [0, 3, u64::MAX] {
            let valid = from(4, 6, peak, PAGE).unwrap();
            assert_eq!(valid.available_bytes, 2 * PAGE);
            assert_eq!(valid.peak_bytes, None);
        }
        for size in [PAGE, 8192, 16_384, 65_536] {
            let empty = from(0, 5, 0, size).unwrap();
            assert_eq!(empty.available_bytes, 5 * size);
            assert_eq!(empty.usage_percent, Some(0));
        }
    }

    fn full_reading(at: u64, total: u64, peak: u64) -> MemorySnapshot {
        MemorySnapshot {
            observed_at_ms: at,
            physical: Reading::Available(MemoryMetrics::from_total_available(100, 25)),
            pagefile: Reading::Available(MemoryMetrics::from_total_used(100, 100)),
            system_cache: Reading::Available(MemoryMetrics::from_total_used(100, 50)),
            commit: Reading::Available(CommitMetrics::from_system_pages(total, 500, peak, 4096).unwrap()),
        }
    }

    #[test]
    fn system_limit_is_independent_of_ram_pagefile_and_process_limit() {
        let mut monitor = MemoryMonitor::default();
        let mut snapshot = full_reading(0, 100, 110);
        for limit in [500, 300, 100] {
            snapshot.commit = Reading::Available(
                CommitMetrics::from_system_pages(100, limit, 110, 4096).unwrap());
            snapshot.observed_at_ms += 2000;
            monitor.observe_full(&snapshot, snapshot.observed_at_ms, 1500, 2500);
            assert_eq!(monitor.physical.value().unwrap().available_bytes, 25);
            assert_eq!(monitor.pagefile.value().unwrap().usage_percent, Some(100));
            let headroom = monitor.commit.value().unwrap().available_bytes;
            assert_eq!(headroom, (limit - 100) * 4096);
        }
    }

    #[test]
    fn monitor_keeps_errors_independent_and_skips_do_not_refresh_heavy_fields() {
        let mut monitor = MemoryMonitor::default();
        let failure = Reading::ApiError { api: "physical", code: 5 };
        let mut snapshot = full_reading(0, 100, 120);
        snapshot.physical = failure;
        monitor.observe_full(&snapshot, 0, 1500, 2500);
        assert_eq!(monitor.physical.latest(), Some(&failure));
        assert_eq!(monitor.physical.last_success_ms(), None);
        assert_eq!(monitor.physical.stale_age_ms(0), None);
        assert!(monitor.physical.value().is_none());

        monitor.observe_light(sample_pct(1000, 75), 1000, 1500);
        assert_eq!(monitor.physical.last_success_ms(), Some(1000));
        assert_eq!(monitor.pagefile.last_success_ms(), Some(0));
        assert_eq!(monitor.commit.last_success_ms(), Some(0));
        assert_eq!(monitor.system_cache.last_success_ms(), Some(0));
        let malformed = Sample::available(1200, MemoryMetrics::from_total_available(100, 101));
        assert!(!malformed.is_valid());
        assert_eq!(malformed.fresh_usage_percent(1200, 5000), None);
        assert_eq!(delta_between(&sample_pct(1000, 75), &malformed), None);
        monitor.observe_light(malformed, 1200, 1500);
        assert_eq!(monitor.physical.value().unwrap().usage_percent, Some(75));
        assert_eq!(monitor.physical.stale_age_ms(1200), Some(200));
        assert_eq!(monitor.pagefile.stale_age_ms(1200), None);

        monitor.observe_light(sample_pct(2000, 75), 2000, 1500);
        assert_eq!(monitor.physical.stale_age_ms(2000), None);
        monitor.refresh_age(2501);
        assert_eq!(monitor.physical.stale_age_ms(2501), None);
        assert_eq!(monitor.system_cache.stale_age_ms(2501), Some(2501));
        let mut next = full_reading(2600, 100, 120);
        next.system_cache = Reading::Unavailable;
        next.pagefile = Reading::Available(MemoryMetrics::default());
        monitor.observe_full(&next, 2600, 1500, 2500);
        assert_eq!(monitor.pagefile.last_success_ms(), Some(2600));
        assert_eq!(monitor.pagefile.value().unwrap().total_bytes, 0);
        assert_eq!(monitor.system_cache.last_success_ms(), Some(0));
        assert_eq!(monitor.system_cache.latest(), Some(&Reading::Unavailable));
        assert_eq!(monitor.system_cache.stale_age_ms(2600), Some(2600));
        assert_eq!(monitor.commit.stale_age_ms(2600), None);
    }

    #[test]
    fn only_a_new_record_strictly_above_both_adjacent_totals_is_a_between_peak() {
        for (total, peak, expected) in [(99, 130, Some(130)), (99, 120, None),
            (99, 119, None), (130, 130, None), (140, 130, None)]
        {
            let mut monitor = MemoryMonitor::default();
            monitor.observe_full(&full_reading(0, 110, 120), 0, 1500, 2500);
            assert_eq!(monitor.between_peak_bytes(), None);
            monitor.observe_light(sample_pct(1000, 75), 1000, 1500);
            monitor.observe_full(&full_reading(2000, total, peak), 2000, 1500, 2500);
            assert_eq!(monitor.between_peak_bytes(), expected.map(|n| n * 4096));
            monitor.observe_light(sample_pct(3000, 75), 3000, 1500);
            assert_eq!(monitor.between_peak_bytes(), expected.map(|n| n * 4096));
            monitor.observe_full(&full_reading(4000, total, peak), 4000, 1500, 2500);
            assert_eq!(monitor.between_peak_bytes(), None);
        }
    }

    #[test]
    fn suspend_gap_malformed_peak_or_failed_queries_break_peak_continuity() {
        for interruption in 0..7 {
            let mut monitor = MemoryMonitor::default();
            monitor.observe_full(&full_reading(0, 110, 120), 0, 1500, 2500);
            match interruption {
                0 => {
                    monitor.note_resume(1000);
                    assert_eq!(monitor.physical.stale_age_ms(1000), Some(1000));
                    assert_eq!(monitor.commit.stale_age_ms(1000), Some(1000));
                }
                1 => monitor.observe_light(Sample::unavailable(1000), 1000, 1500),
                2 => monitor.observe_full(&full_reading(1000, 150, 100), 1000, 1500, 2500),
                3 | 4 => {
                    let mut failed = full_reading(1000, 110, 120);
                    if interruption == 3 {
                        failed.commit = Reading::ApiError { api: "GetPerformanceInfo", code: 5 };
                    } else {
                        failed.system_cache = Reading::Unavailable;
                    }
                    monitor.observe_full(&failed, 1000, 1500, 2500);
                }
                _ => {}
            }
            let at = match interruption { 5 => 2600, 6 => 0, _ => 2000 };
            monitor.observe_full(&full_reading(at, 100, 130), at, 1500, 2500);
            assert_eq!(monitor.between_peak_bytes(), None, "case {interruption}");
            monitor.observe_full(&full_reading(at + 2000, 100, 140), at + 2000, 1500, 2500);
            assert_eq!(monitor.between_peak_bytes(), Some(140 * 4096));
        }
    }

    #[test]
    fn reading_variants_preserve_unavailable_and_api_errors() {
        let ok = Reading::Available(7u32);
        assert_eq!(ok.available(), Some(7));
        assert_eq!(ok.as_ref(), Some(&7));
        assert!(ok.is_available());

        let missing: Reading<u32> = Reading::Unavailable;
        assert_eq!(missing.available(), None);
        assert!(!missing.is_available());
        assert_eq!(Reading::<u32>::default(), Reading::Unavailable);

        let failed: Reading<u32> = Reading::ApiError {
            api: "NtQuerySystemInformation",
            code: 0xC000_0001,
        };
        assert_eq!(failed.available(), None);
        assert!(!failed.is_available());
        assert_eq!(
            failed,
            Reading::ApiError {
                api: "NtQuerySystemInformation",
                code: 0xC000_0001
            }
        );

        let snapshot = MemorySnapshot {
            observed_at_ms: 500,
            physical: Reading::Available(MemoryMetrics::from_total_available(2_000, 1_000)),
            pagefile: Reading::Unavailable,
            commit: Reading::ApiError {
                api: "GetPerformanceInfo",
                code: 5,
            },
            system_cache: Reading::Unavailable,
        };
        assert_eq!(snapshot.physical_metrics().unwrap().usage_percent, Some(50));
        assert!(snapshot.pagefile.as_ref().is_none());
        assert!(!snapshot.pagefile.is_available());
        assert_eq!(
            snapshot.commit,
            Reading::ApiError {
                api: "GetPerformanceInfo",
                code: 5
            }
        );
        assert_eq!(snapshot.sample().physical, snapshot.physical);
        assert!(snapshot.sample().is_valid());
    }

    #[test]
    fn sample_validity_and_freshness_boundaries() {
        let sample = Sample::available(1_000, MemoryMetrics::from_total_available(1_000, 500));
        assert_eq!(sample.usage_percent(), Some(50));
        assert!(sample.is_valid());
        assert_eq!(sample.age_at(1_000), Some(0));
        assert_eq!(sample.age_at(6_000), Some(5_000));
        assert_eq!(sample.age_at(6_001), Some(5_001));
        assert_eq!(sample.age_at(999), None, "future timestamp has no age");

        assert!(sample.is_fresh(1_000, 5_000));
        assert!(sample.is_fresh(6_000, 5_000), "age == max_age is fresh");
        assert!(!sample.is_fresh(6_001, 5_000));
        assert!(!sample.is_fresh(999, 5_000), "future timestamp is not fresh");
        assert_eq!(sample.fresh_usage_percent(6_000, 5_000), Some(50));
        assert_eq!(sample.fresh_usage_percent(6_001, 5_000), None);
        assert_eq!(sample.usage_percent(), Some(50), "old data is still valid data");

        let missing = Sample::unavailable(1_000);
        assert!(!missing.is_valid());
        assert_eq!(missing.metrics(), None);
        assert!(missing.is_fresh(1_000, 5_000));

        let failed = Sample::api_error(1_000, "NtQuerySystemInformation", 0xC000_0001);
        assert!(!failed.is_valid());
        assert_eq!(failed.fresh_usage_percent(1_000, 5_000), None);
        assert_eq!(
            failed.physical,
            Reading::ApiError {
                api: "NtQuerySystemInformation",
                code: 0xC000_0001
            }
        );
    }

    #[test]
    fn stale_or_failed_samples_never_trigger_a_cleanup() {
        let mut scheduler = AutoScheduler::new(threshold_policy(90));
        let high = sample_pct(0, 99);

        // Threshold-only policy: no interval fallback can start a cleanup.
        assert_eq!(scheduler.decide(5_001, Some(&high)), AutoDecision::Idle);
        assert_eq!(scheduler.last_attempt(), None);
        assert_eq!(scheduler.last_success_ms(), None);

        assert_eq!(
            scheduler.decide(
                10_000,
                Some(&Sample::api_error(10_000, "NtQuerySystemInformation", 0xC000_0001))
            ),
            AutoDecision::Idle
        );
        assert_eq!(
            scheduler.decide(10_000, Some(&Sample::unavailable(10_000))),
            AutoDecision::Idle
        );
        assert_eq!(
            scheduler.decide(10_001, Some(&sample_pct(10_001, 0))),
            AutoDecision::Idle
        );
        assert_eq!(
            scheduler.decide(10_001, Some(&sample_pct(10_001, 89))),
            AutoDecision::Idle
        );
        assert_eq!(scheduler.decide(10_002, None), AutoDecision::Idle);

        // At exactly max_age the same high sample is fresh and triggers once.
        assert!(matches!(
            scheduler.decide(5_000, Some(&high)),
            AutoDecision::Start { triggers } if triggers.threshold && !triggers.interval
        ));
        assert_eq!(scheduler.last_attempt().unwrap().outcome, None);
    }

    #[test]
    fn threshold_boundaries_include_zero_percent_when_threshold_is_zero() {
        fn starts(threshold: u32, percent: u32) -> bool {
            let mut scheduler = AutoScheduler::new(threshold_policy(threshold));
            matches!(
                scheduler.decide(0, Some(&sample_pct(0, percent))),
                AutoDecision::Start { triggers } if triggers.threshold
            )
        }

        assert!(!starts(90, 89));
        assert!(starts(90, 90));
        assert!(starts(90, 100));
        assert!(starts(0, 0));
        assert!(!starts(1, 0));
        assert!(starts(1, 1));

        // Zero percent is valid for a zero-threshold policy; no data is not.
        let mut scheduler = AutoScheduler::new(threshold_policy(0));
        assert_eq!(scheduler.decide(0, None), AutoDecision::Idle);
        assert_eq!(
            scheduler.decide(0, Some(&Sample::unavailable(0))),
            AutoDecision::Idle
        );
        assert!(matches!(
            scheduler.decide(0, Some(&sample_pct(0, 0))),
            AutoDecision::Start { .. }
        ));
    }

    #[test]
    fn interval_trigger_uses_last_success_and_then_waits_for_interval() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 10_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);

        // No success yet == C's unset StatisticLastReduct: interval is due.
        assert_eq!(
            scheduler.decide(0, None),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                }
            }
        );
        scheduler.complete(0, AttemptOutcome::Success).unwrap();
        assert_eq!(scheduler.last_success_ms(), Some(0));

        assert_eq!(scheduler.decide(500, None), AutoDecision::Idle);
        assert_eq!(scheduler.decide(9_999, None), AutoDecision::Idle);
        assert!(matches!(
            scheduler.decide(10_000, None),
            AutoDecision::Start { triggers } if triggers.interval
        ));
        scheduler.complete(10_500, AttemptOutcome::Success).unwrap();

        // The next interval runs from the completion (success) time.
        assert_eq!(scheduler.decide(10_999, None), AutoDecision::Idle);
        assert_eq!(scheduler.decide(20_499, None), AutoDecision::Idle);
        assert!(matches!(
            scheduler.decide(20_500, None),
            AutoDecision::Start { .. }
        ));
    }

    #[test]
    fn failed_interval_attempt_stays_due_but_is_throttled() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 10_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);
        assert!(matches!(scheduler.decide(0, None), AutoDecision::Start { .. }));
        scheduler.complete(1_000, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.last_success_ms(), None, "failure is not a success");

        assert_eq!(
            scheduler.decide(1_100, None),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                },
                wait_remaining_ms: 900
            }
        );
        assert!(matches!(
            scheduler.decide(2_000, None),
            AutoDecision::Start { triggers } if triggers.interval
        ));
    }

    #[test]
    fn both_triggers_share_one_start_and_never_double_launch() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 80,
            interval_enabled: true,
            interval_ms: 10_000,
            max_snapshot_age_ms: 5_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 60_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);
        let both = Triggers {
            interval: true,
            threshold: true,
        };

        assert_eq!(
            scheduler.decide(0, Some(&sample_pct(0, 90))),
            AutoDecision::Start { triggers: both }
        );
        assert_eq!(
            scheduler.decide(0, Some(&sample_pct(0, 90))),
            AutoDecision::InFlight
        );
        assert_eq!(
            scheduler.decide(100, Some(&sample_pct(100, 90))),
            AutoDecision::InFlight
        );

        // A failure does not clear the triggers, but the pause applies.
        scheduler.complete(500, AttemptOutcome::Failure).unwrap();
        assert_eq!(
            scheduler.decide(600, Some(&sample_pct(600, 90))),
            AutoDecision::Throttled {
                triggers: both,
                wait_remaining_ms: 900
            }
        );
        assert_eq!(
            scheduler.decide(1_500, Some(&sample_pct(1_500, 90))),
            AutoDecision::Start { triggers: both }
        );
        scheduler.complete(1_500, AttemptOutcome::Success).unwrap();

        // After success the interval restarts from completion; only threshold
        // is due, and the 1 s minimum pause still applies.
        let threshold_only = Triggers {
            interval: false,
            threshold: true,
        };
        assert_eq!(
            scheduler.decide(1_600, Some(&sample_pct(1_600, 90))),
            AutoDecision::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 900
            }
        );
        assert_eq!(
            scheduler.decide(2_500, Some(&sample_pct(2_500, 90))),
            AutoDecision::Start {
                triggers: threshold_only
            }
        );
    }

    #[test]
    fn backoff_grows_is_capped_and_success_releases_it() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 50,
            max_snapshot_age_ms: 1_000_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 8_000,
            ..AutoPolicy::default()
        };
        // Pure delay formula: 1s, 1s, 2s, 4s, 8s (cap), then stays capped.
        assert_eq!(policy.retry_delay_ms(0), 1_000);
        assert_eq!(policy.retry_delay_ms(1), 1_000);
        assert_eq!(policy.retry_delay_ms(2), 2_000);
        assert_eq!(policy.retry_delay_ms(3), 4_000);
        assert_eq!(policy.retry_delay_ms(4), 8_000);
        assert_eq!(policy.retry_delay_ms(u32::MAX), 8_000);

        let mut scheduler = AutoScheduler::new(policy);
        let start = |scheduler: &mut AutoScheduler, at: u64| {
            assert!(matches!(
                scheduler.decide(at, Some(&sample_pct(at, 90))),
                AutoDecision::Start { .. }
            ));
        };

        start(&mut scheduler, 0);
        scheduler.complete(0, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 1);
        assert_eq!(
            scheduler.decide(999, Some(&sample_pct(999, 90))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1
            }
        );
        start(&mut scheduler, 1_000);
        scheduler.complete(1_000, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 2);
        assert!(matches!(
            scheduler.decide(2_999, Some(&sample_pct(2_999, 90))),
            AutoDecision::Throttled {
                wait_remaining_ms: 1,
                ..
            }
        ));
        start(&mut scheduler, 3_000);
        scheduler.complete(3_000, AttemptOutcome::Failure).unwrap();

        // Four seconds from the third failure.
        assert!(matches!(
            scheduler.decide(6_999, Some(&sample_pct(6_999, 90))),
            AutoDecision::Throttled { .. }
        ));
        start(&mut scheduler, 7_000);
        scheduler.complete(7_500, AttemptOutcome::Success).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert_eq!(scheduler.last_success_ms(), Some(7_500));
        assert_eq!(scheduler.policy().retry_delay_ms(0), 1_000);

        // Success released the backoff: only the 1 s minimum pause, measured
        // from completion (7_500), remains.
        assert_eq!(
            scheduler.decide(8_000, Some(&sample_pct(8_000, 90))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 500
            }
        );
        start(&mut scheduler, 8_500);
        let record = scheduler.last_attempt().unwrap();
        assert_eq!(record.started_at_ms, 8_500);
        assert_eq!(record.finished_at_ms, None);
        assert_eq!(record.outcome, None);
        assert_eq!(
            record.triggers,
            Triggers {
                interval: false,
                threshold: true
            }
        );
    }

    #[test]
    fn seeded_last_success_anchors_interval_trigger() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 10_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        // Host converted the saved statistic into monotonic time.
        let mut scheduler = AutoScheduler::with_last_success(policy, Some(5_000));
        assert_eq!(scheduler.last_success_ms(), Some(5_000));
        assert_eq!(scheduler.status().last_attempt, None);
        assert_eq!(scheduler.decide(14_999, None), AutoDecision::Idle);
        assert!(matches!(
            scheduler.decide(15_000, None),
            AutoDecision::Start { triggers } if triggers.interval && !triggers.threshold
        ));

        let mut fresh = AutoScheduler::with_last_success(policy, None);
        assert!(matches!(
            fresh.decide(0, None),
            AutoDecision::Start { triggers } if triggers.interval
        ));
    }

    #[test]
    fn sleep_jump_starts_one_overdue_attempt_and_stale_sample_is_ignored() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 90,
            interval_enabled: true,
            interval_ms: 60_000,
            max_snapshot_age_ms: 5_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);
        scheduler.decide(0, None);
        scheduler.complete(0, AttemptOutcome::Success).unwrap();
        scheduler.decide(60_000, None);
        scheduler.complete(60_000, AttemptOutcome::Success).unwrap();

        // Wake after a long sleep: monotonic time jumped far ahead. A sample
        // captured before sleep is stale and must not add the threshold reason.
        let stale_high = sample_pct(60_000, 99);
        let wake = 1_000_000_000u64;
        assert_eq!(
            scheduler.decide(wake, Some(&stale_high)),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                }
            }
        );
        assert_eq!(
            scheduler.decide(wake, Some(&stale_high)),
            AutoDecision::InFlight,
            "no catch-up or duplicate start"
        );
        scheduler.complete(wake, AttemptOutcome::Success).unwrap();
        assert_eq!(scheduler.decide(wake, None), AutoDecision::Idle);
        assert_eq!(scheduler.decide(wake + 59_999, None), AutoDecision::Idle);
        assert!(matches!(
            scheduler.decide(wake + 60_000, None),
            AutoDecision::Start { .. }
        ));

        // Monotonic time is the only time input: saturation, no panic.
        assert_eq!(elapsed_ms(5, 10), 0);
    }

    #[test]
    fn delta_requires_two_valid_samples_and_skips_invalid_ones() {
        assert_eq!(
            delta_between(&sample_pct(0, 50), &sample_pct(1_000, 75)),
            Some(MemoryDelta {
                previous_at_ms: 0,
                current_at_ms: 1_000,
                elapsed_ms: 1_000,
                used_bytes_delta: 250,
                available_bytes_delta: -250,
                usage_percent_delta: 25
            })
        );
        assert_eq!(
            delta_between(
                &sample_pct(0, 50),
                &Sample::api_error(1_000, "NtQuerySystemInformation", 0xC000_0001)
            ),
            None
        );
        assert_eq!(
            delta_between(
                &Sample::unavailable(0),
                &Sample::available(1_000, MemoryMetrics::from_total_available(0, 0))
            ),
            None
        );

        let mut tracker = DeltaTracker::new();
        let s1 = sample_pct(1_000, 50);
        let s2 = sample_pct(3_000, 80);
        let s3 = sample_pct(5_000, 80);
        assert_eq!(tracker.observe(s1), None);
        assert_eq!(tracker.last_valid(), Some(&s1));

        // An API error and a zero-total sample are skipped, not compared.
        assert_eq!(
            tracker.observe(Sample::api_error(2_000, "NtQuerySystemInformation", 0xC000_0001)),
            None
        );
        assert_eq!(
            tracker.observe(Sample::available(
                2_500,
                MemoryMetrics::from_total_available(0, 0)
            )),
            None
        );
        assert_eq!(tracker.last_valid(), Some(&s1));

        let delta = tracker.observe(s2).unwrap();
        assert_eq!(delta.previous_at_ms, 1_000);
        assert_eq!(delta.current_at_ms, 3_000);
        assert_eq!(delta.elapsed_ms, 2_000, "elapsed spans the skipped sample");
        assert_eq!(delta.used_bytes_delta, 300);
        assert_eq!(delta.available_bytes_delta, -300);
        assert_eq!(delta.usage_percent_delta, 30);
        assert_eq!(tracker.last_valid(), Some(&s2));

        // A separate tracker proves "first sample invalid, then valid" yields
        // no delta until a second valid sample arrives.
        let mut fresh = DeltaTracker::new();
        assert_eq!(fresh.observe(Sample::unavailable(0)), None);
        assert_eq!(fresh.observe(s1), None);
        assert!(fresh.observe(s3).is_some());
        assert_eq!(fresh.observe(s3).unwrap().usage_percent_delta, 0);

        let mut reset = DeltaTracker::new();
        reset.observe(s1);
        reset.reset();
        assert_eq!(reset.observe(s2), None);
    }

    #[test]
    fn policy_from_config_applies_c_clamps_and_defaults() {
        let default = AutoPolicy::default();
        assert!(!default.threshold_enabled);
        assert!(!default.interval_enabled);
        assert_eq!(default.threshold_percent, 90);
        assert_eq!(default.interval_ms, 30 * 60_000);
        assert_eq!(default.min_pause_ms, 30_000);
        assert_eq!(default.max_backoff_ms, 900_000);
        assert_eq!(default.max_snapshot_age_ms, 5_000);
        assert_eq!(default.retry_delay_ms(2), 60_000);
        assert_eq!(default.retry_delay_ms(10), 900_000);

        let high = AutoPolicy::from_config(true, 150, true, 0);
        assert!(high.threshold_enabled && high.interval_enabled);
        assert_eq!(high.threshold_percent, 100);
        assert_eq!(high.interval_ms, 60_000);

        let low = AutoPolicy::from_config(false, 0, false, 99_999);
        assert!(!low.threshold_enabled && !low.interval_enabled);
        assert_eq!(low.threshold_percent, 0);
        assert_eq!(low.interval_ms, 1_440 * 60_000);

        let middle = AutoPolicy::from_config(true, 90, true, 30);
        assert_eq!(middle.threshold_percent, 90);
        assert_eq!(middle.interval_ms, 30 * 60_000);

        // min_pause / max_backoff sanitising: max never shrinks below min.
        let odd = AutoPolicy {
            min_pause_ms: 5_000,
            max_backoff_ms: 1_000,
            ..AutoPolicy::default()
        };
        assert_eq!(odd.retry_delay_ms(0), 5_000);
        assert_eq!(odd.retry_delay_ms(1), 5_000);
        assert_eq!(odd.retry_delay_ms(10), 5_000);
    }

    #[test]
    fn success_rule_never_uses_stats_updated_and_partial_is_failure() {
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 1, 0),
            AttemptOutcome::Success
        );
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 8, 0),
            AttemptOutcome::Success
        );
        // Partial success: C sets stats_updated here, but it is not success.
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 1, 1),
            AttemptOutcome::Failure
        );
        assert_eq!(
            AttemptOutcome::from_region_counts(true, 0, 0),
            AttemptOutcome::Failure
        );
        assert_eq!(
            AttemptOutcome::from_region_counts(false, 1, 0),
            AttemptOutcome::Failure
        );
        assert_eq!(
            AttemptOutcome::from_region_counts(false, 0, 5),
            AttemptOutcome::Failure
        );
    }

    #[test]
    fn complete_validates_state_and_time() {
        let mut scheduler = AutoScheduler::new(threshold_policy(90));
        assert_eq!(
            scheduler.complete(0, AttemptOutcome::Success),
            Err(CompleteError::NotInFlight)
        );
        assert!(matches!(
            scheduler.decide(100, Some(&sample_pct(100, 90))),
            AutoDecision::Start { .. }
        ));
        assert_eq!(
            scheduler.complete(99, AttemptOutcome::Success),
            Err(CompleteError::TimeBeforeStart)
        );
        assert!(scheduler.in_flight(), "a rejected completion keeps state");
        assert_eq!(scheduler.last_success_ms(), None);

        scheduler.complete(100, AttemptOutcome::Success).unwrap();
        assert!(!scheduler.in_flight());
        assert_eq!(scheduler.last_success_ms(), Some(100));
        let status = scheduler.status();
        assert_eq!(status.last_attempt.as_ref().unwrap().outcome, Some(AttemptOutcome::Success));
        assert_eq!(status.last_attempt.as_ref().unwrap().finished_at_ms, Some(100));
        assert!(status.has_success());
        assert_eq!(
            scheduler.complete(101, AttemptOutcome::Success),
            Err(CompleteError::NotInFlight)
        );

        let empty = AutoScheduler::new(AutoPolicy::default()).status();
        assert_eq!(empty.last_attempt, None);
        assert_eq!(empty.last_success_ms, None);
        assert!(!empty.has_success());
        assert!(!empty.in_flight);
        assert_eq!(empty.consecutive_failures, 0);
    }

    #[test]
    fn integral_threshold_interval_backoff_scenario() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 85,
            interval_enabled: true,
            interval_ms: 300_000,
            max_snapshot_age_ms: 5_000,
            min_pause_ms: 30_000,
            max_backoff_ms: 120_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);

        // First tick: interval due because no success is known yet (C).
        assert_eq!(
            scheduler.decide(0, None),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                }
            }
        );
        scheduler.complete(0, AttemptOutcome::Success).unwrap();

        // Low usage: neither trigger.
        assert_eq!(
            scheduler.decide(1_000, Some(&sample_pct(1_000, 50))),
            AutoDecision::Idle
        );
        // High usage 2 s after success: threshold only, but the 30 s minimum
        // pause after any outcome still holds.
        assert_eq!(
            scheduler.decide(2_000, Some(&sample_pct(2_000, 90))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 28_000
            }
        );
        assert_eq!(
            scheduler.decide(30_000, Some(&sample_pct(30_000, 90))),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                }
            }
        );
        // Partial cleanup (one failed region) is not a success.
        scheduler
            .complete(30_000, AttemptOutcome::from_region_counts(true, 1, 1))
            .unwrap();
        assert_eq!(scheduler.consecutive_failures(), 1);
        assert_eq!(scheduler.last_success_ms(), Some(0));
        assert_eq!(
            scheduler.decide(30_100, Some(&sample_pct(30_100, 93))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 29_900
            }
        );
        // Exactly 30 s after the failure start is allowed.
        assert_eq!(
            scheduler.decide(60_000, Some(&sample_pct(60_000, 93))),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                }
            }
        );
        scheduler.complete(60_000, AttemptOutcome::Success).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert_eq!(scheduler.last_success_ms(), Some(60_000));

        // High usage again; 30 s after the successful completion.
        assert_eq!(
            scheduler.decide(90_000, Some(&sample_pct(90_000, 93))),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                }
            }
        );
        scheduler.complete(90_000, AttemptOutcome::Success).unwrap();

        // Ordinary usage and interval not due yet: neither trigger.
        assert_eq!(
            scheduler.decide(300_000, Some(&sample_pct(300_000, 50))),
            AutoDecision::Idle
        );
        // Old high sample: stale, so no threshold; interval not due yet.
        let stale_high = sample_pct(90_000, 99);
        assert_eq!(
            scheduler.decide(389_999, Some(&stale_high)),
            AutoDecision::Idle
        );
        // Interval due exactly 300 s after the last success; the stale high
        // sample must not add the threshold reason.
        assert_eq!(
            scheduler.decide(390_000, Some(&stale_high)),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                }
            }
        );
        scheduler.complete(390_000, AttemptOutcome::Success).unwrap();
        let status = scheduler.status();
        assert_eq!(status.last_success_ms, Some(390_000));
        assert_eq!(status.last_attempt.as_ref().unwrap().triggers.interval, true);
        assert_eq!(
            status.last_attempt.as_ref().unwrap().outcome,
            Some(AttemptOutcome::Success)
        );
        assert_eq!(status.consecutive_failures, 0);
        assert!(!status.in_flight);
    }

    #[test]
    fn manual_success_updates_history_resets_backoff_and_starts_min_pause() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 50,
            max_snapshot_age_ms: 1_000_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 8_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::new(policy);
        let high = |at: u64| sample_pct(at, 90);

        assert!(matches!(
            scheduler.decide(0, Some(&high(0))),
            AutoDecision::Start { .. }
        ));
        scheduler.complete(0, AttemptOutcome::Failure).unwrap();
        assert!(matches!(
            scheduler.decide(1_000, Some(&high(1_000))),
            AutoDecision::Start { .. }
        ));
        scheduler.complete(1_000, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 2);
        assert_eq!(
            scheduler.decide(2_500, Some(&high(2_500))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 500
            },
            "two automatic failures give a 2 s backoff from 1_000"
        );

        scheduler
            .note_external_attempt(2_500, AttemptOutcome::Success)
            .unwrap();
        assert_eq!(scheduler.last_success_ms(), Some(2_500));
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert_eq!(scheduler.last_external_attempt_ms(), Some(2_500));
        assert_eq!(
            scheduler.last_attempt().unwrap().started_at_ms,
            1_000,
            "manual success is not an automatic attempt record"
        );
        assert_eq!(
            scheduler.last_attempt().unwrap().outcome,
            Some(AttemptOutcome::Failure)
        );

        // Manual success released the 2 s failure backoff, but its own
        // 1 s min_pause still runs from 2_500.
        assert_eq!(
            scheduler.decide(3_000, Some(&high(3_000))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 500
            }
        );
        assert_eq!(
            scheduler.decide(3_499, Some(&high(3_499))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1
            }
        );
        assert!(matches!(
            scheduler.decide(3_500, Some(&high(3_500))),
            AutoDecision::Start { triggers } if triggers.threshold && !triggers.interval
        ));
    }

    #[test]
    fn manual_failure_never_grows_auto_backoff_but_starts_min_pause() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 50,
            max_snapshot_age_ms: 1_000_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 8_000,
            ..AutoPolicy::default()
        };
        let high = |at: u64| sample_pct(at, 90);

        // A manual failure with no automatic history: no failure count, no success.
        let mut fresh = AutoScheduler::new(policy);
        fresh
            .note_external_attempt(0, AttemptOutcome::Failure)
            .unwrap();
        assert_eq!(fresh.last_success_ms(), None);
        assert_eq!(fresh.consecutive_failures(), 0);
        assert_eq!(fresh.last_attempt(), None);
        assert_eq!(fresh.last_external_attempt_ms(), Some(0));

        let mut scheduler = AutoScheduler::new(policy);
        assert!(matches!(
            scheduler.decide(0, Some(&high(0))),
            AutoDecision::Start { .. }
        ));
        scheduler.complete(0, AttemptOutcome::Failure).unwrap();
        assert!(matches!(
            scheduler.decide(1_000, Some(&high(1_000))),
            AutoDecision::Start { .. }
        ));
        scheduler.complete(1_000, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 2);

        // Automatic backoff (2 s from 1_000) ends at 3_000. A manual failure at
        // 2_500 adds only its own 1 s min_pause (until 3_500).
        scheduler
            .note_external_attempt(2_500, AttemptOutcome::Failure)
            .unwrap();
        assert_eq!(scheduler.last_success_ms(), None);
        assert_eq!(scheduler.consecutive_failures(), 2);
        assert_eq!(
            scheduler.decide(3_100, Some(&high(3_100))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 400
            },
            "3_500 (manual pause) is later than 3_000 (automatic backoff)"
        );
        assert!(matches!(
            scheduler.decide(3_500, Some(&high(3_500))),
            AutoDecision::Start { .. }
        ));
        assert_eq!(
            scheduler.consecutive_failures(),
            2,
            "the manual failure did not increment the automatic counter"
        );

        // Only the next real automatic failure grows the counter.
        scheduler.complete(3_500, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 3);
        assert_eq!(scheduler.last_success_ms(), None);
    }

    #[test]
    fn manual_pause_is_shared_by_both_triggers_and_expires() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 50,
            interval_enabled: true,
            interval_ms: 10_000,
            max_snapshot_age_ms: 1_000_000,
            min_pause_ms: 2_000,
            max_backoff_ms: 60_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::with_last_success(policy, Some(0));

        // Threshold-only due at 9 s: automatic failure, then a manual success.
        assert_eq!(
            scheduler.decide(9_000, Some(&sample_pct(9_000, 90))),
            AutoDecision::Start {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                }
            }
        );
        scheduler.complete(9_000, AttemptOutcome::Failure).unwrap();
        scheduler
            .note_external_attempt(9_500, AttemptOutcome::Success)
            .unwrap();
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert_eq!(scheduler.last_success_ms(), Some(9_500));

        // At 10 s only the threshold is due. The manual pause runs until 11_500
        // and is longer than the (reset) automatic 2 s pause from 9_000.
        assert_eq!(
            scheduler.decide(10_000, Some(&sample_pct(10_000, 90))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1_500
            }
        );
        assert_eq!(
            scheduler.decide(11_499, Some(&sample_pct(11_499, 90))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1
            }
        );
        assert!(matches!(
            scheduler.decide(11_500, Some(&sample_pct(11_500, 90))),
            AutoDecision::Start { triggers } if triggers.threshold && !triggers.interval
        ));
        scheduler.complete(11_500, AttemptOutcome::Success).unwrap();
        assert_eq!(scheduler.last_success_ms(), Some(11_500));

        // Interval becomes due at 21_500. A manual failure at that instant
        // leaves last_success untouched and starts a 2 s shared pause.
        scheduler
            .note_external_attempt(21_500, AttemptOutcome::Failure)
            .unwrap();
        assert_eq!(scheduler.last_success_ms(), Some(11_500));
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert_eq!(
            scheduler.decide(21_500, Some(&sample_pct(21_500, 0))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                },
                wait_remaining_ms: 2_000
            }
        );
        assert_eq!(
            scheduler.decide(22_000, Some(&sample_pct(22_000, 0))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: true,
                    threshold: false
                },
                wait_remaining_ms: 1_500
            }
        );
        // The pause expires and the auto decision is not blocked forever.
        assert!(matches!(
            scheduler.decide(23_500, Some(&sample_pct(23_500, 0))),
            AutoDecision::Start { triggers } if triggers.interval && !triggers.threshold
        ));
    }

    #[test]
    fn external_attempt_is_rejected_while_an_attempt_is_in_flight() {
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 50,
            max_snapshot_age_ms: 1_000_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let high = |at: u64| sample_pct(at, 90);
        let mut scheduler = AutoScheduler::new(policy);
        assert!(matches!(
            scheduler.decide(0, Some(&high(0))),
            AutoDecision::Start { .. }
        ));
        let before = scheduler.status();
        assert_eq!(
            scheduler.note_external_attempt(500, AttemptOutcome::Success),
            Err(ExternalAttemptError::InFlight)
        );
        assert_eq!(scheduler.status(), before);
        assert_eq!(scheduler.last_external_attempt_ms(), None);
        assert_eq!(
            scheduler.note_external_attempt(600, AttemptOutcome::Failure),
            Err(ExternalAttemptError::InFlight)
        );
        assert_eq!(scheduler.status(), before);
        assert_eq!(
            scheduler.consecutive_failures(),
            0,
            "rejected failure is not counted"
        );
        assert_eq!(
            scheduler.last_success_ms(),
            None,
            "rejected success is not recorded"
        );
        assert!(scheduler.in_flight());
        assert_eq!(scheduler.last_attempt().unwrap().finished_at_ms, None);

        // The genuine automatic completion still works and sets the pause.
        scheduler.complete(1_000, AttemptOutcome::Failure).unwrap();
        assert_eq!(scheduler.consecutive_failures(), 1);
        assert_eq!(
            scheduler.decide(1_500, Some(&high(1_500))),
            AutoDecision::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 500
            }
        );
        // Once nothing is in flight, an external attempt is accepted.
        assert_eq!(
            scheduler.note_external_attempt(1_500, AttemptOutcome::Success),
            Ok(())
        );
        assert_eq!(scheduler.last_success_ms(), Some(1_500));
        assert_eq!(scheduler.consecutive_failures(), 0);
    }

    #[test]
    fn unix_seed_accepts_only_plausible_recent_history() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 60_000,
            ..AutoPolicy::default()
        };
        let now_mono = 1_000_000u64;
        let now_wall = 2_000_000_000u64;
        let seed = |saved: Option<u64>| {
            seed_last_success_from_unix_secs(&policy, now_mono, now_wall, saved)
        };

        assert_eq!(seed(None), None, "no persisted statistic");
        assert_eq!(seed(Some(now_wall)), Some(now_mono), "delta == 0");
        assert_eq!(
            seed(Some(now_wall - 30)),
            Some(now_mono - 30_000),
            "seed = now_mono - delta"
        );
        assert_eq!(
            seed(Some(now_wall - 60)),
            Some(now_mono - 60_000),
            "delta == interval is still usable history"
        );
        assert_eq!(
            seed(Some(now_wall - 61)),
            None,
            "delta > interval is expired"
        );
        assert_eq!(
            seed(Some(now_wall + 1)),
            None,
            "future stat: wall clock moved back or garbage"
        );
        assert_eq!(seed(Some(0)), None, "an old/zero stat is expired");
        assert_eq!(
            seed_last_success_from_unix_secs(&policy, 30_000, now_wall, Some(now_wall - 31)),
            None,
            "the age is larger than the monotonic clock"
        );
        assert_eq!(
            seed_last_success_from_unix_secs(&policy, now_mono, u64::MAX, Some(0)),
            None,
            "huge positive delta saturates to no history, no overflow"
        );
        assert_eq!(
            seed_last_success_from_unix_secs(&policy, now_mono, 0, Some(u64::MAX)),
            None,
            "huge negative delta is no history, no overflow"
        );
    }

    #[test]
    fn seeded_scheduler_uses_monotonic_time_and_rollback_means_no_history() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 60_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let now_mono = 1_000_000u64;
        let now_wall = 2_000_000_000u64;

        // Saved success 30 s ago → interval due in 30 s, not immediately.
        let mut scheduler = AutoScheduler::with_last_success_from_unix_secs(
            policy,
            now_mono,
            now_wall,
            Some(now_wall - 30),
        );
        assert_eq!(scheduler.last_success_ms(), Some(now_mono - 30_000));
        assert_eq!(scheduler.status().last_attempt, None);
        assert_eq!(scheduler.consecutive_failures(), 0);
        assert!(!scheduler.in_flight());
        assert_eq!(scheduler.last_external_attempt_ms(), None);
        assert_eq!(scheduler.decide(now_mono + 29_999, None), AutoDecision::Idle);
        assert!(matches!(
            scheduler.decide(now_mono + 30_000, None),
            AutoDecision::Start { triggers } if triggers.interval && !triggers.threshold
        ));

        // Clock moved back (saved statistic in the future): ignored. There is
        // no history, so the interval trigger is due once.
        let mut backwards = AutoScheduler::with_last_success_from_unix_secs(
            policy,
            now_mono,
            now_wall,
            Some(now_wall + 1),
        );
        assert_eq!(backwards.last_success_ms(), None);
        assert!(matches!(
            backwards.decide(now_mono, None),
            AutoDecision::Start { triggers } if triggers.interval
        ));
        // After success only monotonic completion time matters; the wall clock
        // is not consulted again.
        backwards.complete(now_mono + 500, AttemptOutcome::Success).unwrap();
        assert_eq!(backwards.last_success_ms(), Some(now_mono + 500));
        assert_eq!(backwards.decide(now_mono + 60_499, None), AutoDecision::Idle);
        assert!(matches!(
            backwards.decide(now_mono + 60_500, None),
            AutoDecision::Start { .. }
        ));

        // An expired stat (> interval) also means no history: interval due once.
        let mut expired = AutoScheduler::with_last_success_from_unix_secs(
            policy,
            now_mono,
            now_wall,
            Some(now_wall - 61),
        );
        assert_eq!(expired.last_success_ms(), None);
        assert!(matches!(
            expired.decide(now_mono, None),
            AutoDecision::Start { triggers } if triggers.interval
        ));
    }

    #[test]
    fn recently_saved_success_throttles_the_threshold_after_restart() {
        let policy = AutoPolicy::from_config(true, 90, false, 30);
        let mut scheduler = AutoScheduler::with_last_success_from_unix_secs(
            policy, 100_000, 1_000, Some(995),
        );
        let high = MemoryMetrics::from_total_available(100, 5);
        assert!(matches!(
            scheduler.decide(100_000, Some(&Sample::available(100_000, high))),
            AutoDecision::Throttled { wait_remaining_ms: 25_000, .. }
        ));
        assert!(matches!(
            scheduler.decide(125_000, Some(&Sample::available(125_000, high))),
            AutoDecision::Start { .. }
        ));
    }
}
