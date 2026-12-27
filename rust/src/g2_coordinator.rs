//! G2 single-job coordinator: the pure state machine behind "one cleanup at a
//! time" for the GUI.
//!
//! The module is pure: it never calls the OS, reads a clock, starts a thread,
//! joins a worker or executes a cleanup. The host (the G2 UI thread) supplies
//! monotonic timestamps and frozen [`Sample`] values, owns the worker thread,
//! the result slot, Win32 handles, statistics and rendering, and receives
//! every launch through a caller-provided closure. This is the logic part of
//! "Job/Generation", "Один активный пакет" and "Нет повторного пакета" from
//! `reports/g2-ui-design.md` §2, plus the manual-attempt rules of §3.
//!
//! # Ownership and invariants
//!
//! The coordinator owns:
//!
//! * the [`AutoScheduler`] (read-only accessors [`Coordinator::scheduler`] /
//!   [`Coordinator::auto_status`] let the UI display it);
//! * `generation` (starts at `0`; the UI calls
//!   [`Coordinator::advance_generation`] on every main-window creation and
//!   destruction) and `closing` ([`Coordinator::begin_close`]);
//! * at most one [`ActiveJob`] — the logical part of the UI's `ActiveJob`
//!   (id, source, triggers, start time, generation). The Win32 handle, the
//!   `Arc<Mutex<Option<JobOutcome>>>` slot and the worker `JoinHandle` stay
//!   with the host, keyed by [`JobId`].
//!
//! Invariants maintained by every method:
//!
//! * `active` is `Some` for at most one job. A second request is refused, not
//!   queued ([`ManualRequestResult::Busy`] / [`AutoEvaluation::Deferred`]).
//! * [`JobId`] values are allocated only here, are monotonically increasing
//!   from `1`, and are never reused. The host must not invent ids.
//! * `scheduler.in_flight()` is `true` exactly while the active job is an
//!   auto job that has not yet settled (see [`Coordinator::settle`]). A
//!   manual/hotkey/tray job is reported through
//!   [`AutoScheduler::note_external_attempt`] and never goes through
//!   `decide`.
//! * No method calls a launcher with a job other than the one it has just
//!   made active. A job is launched at most once; a failed or rejected
//!   cleanup is never retried by the coordinator.
//! * A [`JobOutcome`] is applied at most once. After acceptance the active
//!   job is cleared, so a duplicate is [`StaleReason::NoActiveJob`].
//!
//! # Launch seam
//!
//! Methods that may start a job take
//! `launch: &mut dyn FnMut(&ActiveJob) -> Result<(), StartFailure>`. The
//! host's closure attaches the frozen `CleanupPlan`, spawns the worker (or
//! hands the job to its one-shot worker in the bench build) and stores the
//! handle/slot. Returning `Ok(())` means the job was accepted and the host
//! will later deliver exactly one [`JobOutcome`] with the same id. Returning
//! `Err(reason)` means the worker never started; the coordinator has already
//! rolled its bookkeeping back and the host must not deliver an outcome for
//! that job. The closure is not called again for that job.
//!
//! # Starting, busy, re-evaluation
//!
//! * [`Coordinator::request_manual`] serves manual, hotkey and tray-cleaning
//!   requests. It bypasses auto triggers; the active job gets
//!   `source = Manual` and all-false [`Triggers`]. If a job is active the
//!   answer is [`ManualRequestResult::Busy`] — no queue, no state change, and
//!   the scheduler is not touched (a rejected request is not an attempt).
//! * [`Coordinator::evaluate_auto`] is the only place that calls
//!   [`AutoScheduler::decide`]. While a job is active it does **not** call
//!   `decide`: it sets one boolean, `auto_reeval`, and returns
//!   [`AutoEvaluation::Deferred`]. Any number of busy evaluations collapse
//!   into that one flag. Opening the active slot after an accepted executed
//!   attempt then performs exactly one `decide` with the fresh sample passed
//!   to [`Coordinator::complete`] (returned in
//!   [`AcceptedCompletion::auto`]). A job that was not started (busy lock or
//!   launch error) consumes the flag without an immediate retry; the next
//!   ordinary auto tick decides again.
//! * Closing rejects all starts ([`ManualRequestResult::Closing`] /
//!   [`AutoEvaluation::Closing`]) and clears `auto_reeval`.
//!
//! # Scheduler settlement
//!
//! A `JobOutcome` is either a real [`CleanReport`] or an explicit
//! [`JobResult::NotStarted`] reason. For an accepted executed job
//! `AttemptOutcome::from_region_counts(report.completed,
//! report.succeeded_count, report.failed_count)` is the only outcome used —
//! partial success, an empty plan and a total failure are all `Failure`;
//! `stats_updated` is never consulted. Settlement:
//!
//! | job source | executed report | `NotStarted(LockBusy)` | `NotStarted(other)` |
//! |---|---|---|---|
//! | auto | `scheduler.complete(finish, outcome)` | rollback, not an attempt | `scheduler.complete(finish, Failure)` |
//! | manual | `scheduler.note_external_attempt(finish, outcome)` | no scheduler call | `note_external_attempt(finish, Failure)` |
//!
//! "Rollback" restores the scheduler snapshot taken immediately before the
//! `decide` that returned `Start`: the attempt leaves no trace, `in_flight`
//! is cleared and the backoff does not grow. A busy lock is therefore not a
//! cleanup failure. A thread-start or other launch error is a completed
//! unsuccessful attempt with an explicit reason; for an auto job it grows
//! the backoff, for a manual job it only starts the shared `min_pause`
//! window (manual failures never grow auto backoff).
//!
//! The scheduler completion time is the worker's `finished_ms`, clamped up to
//! the job's `started_ms` defensively (a clock that went backwards must not
//! leave the scheduler in flight). The re-evaluation timestamp is the host's
//! `now_ms`, clamped the same way. The pure scheduler still enforces
//! `min_pause` (30 s default) after every genuinely completed attempt and
//! `min_pause * 2^(n-1)` capped at `max_backoff` (15 min default) after
//! consecutive automatic failures.
//!
//! # Stale results, closing and generation
//!
//! [`Coordinator::complete`] accepts an outcome only when an active job
//! exists, `outcome.id` is its id, `closing` is false and
//! `active.generation == current generation`. The job's generation lives in
//! [`ActiveJob`] (the worker does not need to know it). Otherwise:
//!
//! * no active job → `Stale(NoActiveJob)`; nothing changes (late/duplicate
//!   result, including a result after an earlier stale one already released
//!   the job);
//! * a different id → `Stale(JobIdMismatch)`; the active job is untouched;
//! * the active job's own result while `closing` →
//!   `Stale(Closing)`;
//! * the active job's own result after a generation change →
//!   `Stale(GenerationMismatch { job, current })`.
//!
//! In the last two cases the active slot is released (the worker has
//! finished; the host joins it), `auto_reeval` is dropped and no
//! re-evaluation is performed. The UI/statistics result is rejected, but a
//! worker that actually ran is still a real scheduling attempt: an already
//! executed `Report` or `NotStarted(other)` settles `last_success` / failure
//! backoff through the same scheduler path as an accepted result (auto:
//! `AutoScheduler::complete`, manual: `note_external_attempt`). That history
//! survives a generation change or closing. Only `NotStarted(LockBusy)` is
//! not an attempt and restores the pre-decide snapshot. No stale result is
//! counted as a success, written to statistics or followed by a fresh
//! `evaluate_auto`; [`StaleCompletion::released`] tells the host which job
//! ended. The host joins the worker and frees the slot in every case; this
//! pure module never sees either.
//!
//! [`Coordinator::advance_generation`] clears pending `auto_reeval`; the
//! active job (if any) keeps its old generation and continues to occupy the
//! single active slot until its outcome arrives — a second package still
//! cannot start. [`Coordinator::begin_close`] is final and idempotent; it
//! keeps the active job until the worker reports, so the host can join it.
//!
//! # What is deliberately left to the host
//!
//! Thread creation/join, the interprocess mutex, `PostMessageW`/watchdog,
//! the one-shot worker pool, result slots, UI rendering, INI writes,
//! `StatisticLastReduct` persistence and privileges/UAC are host concerns.
//! That is also why M8/M9's timing/blocking half (a truly stuck backend, the
//! 5 s exit grace, "window responds in ≤100 ms") cannot be proven here: this
//! module supplies the logical guarantees those tests rely on (single active
//! slot, no second job, stale-after-close, no leaked `in_flight`).

use crate::plan::{CleanReport, CleanupSource};
use crate::status::{
    AttemptOutcome, AutoDecision, AutoHistory, AutoPolicy, AutoScheduler, AutoStatus, MonoMillis,
    PersistedAutoHistory, Sample, Triggers,
};

/// Identifier of one cleanup job. Allocated only by [`Coordinator`]; `u64`
/// because the UI passes it through `PostMessageW`/the worker slot.
pub type JobId = u64;

/// Main-window generation: incremented by the UI on window creation and
/// destruction. A result from another generation is stale.
pub type Generation = u64;

/// Logical source of a job. Hotkey and tray-cleaning are `Manual` here: they
/// share the "not selected by auto triggers" path. `CleanupSource::from...`
/// conversion is provided for the host that starts from [`CleanupSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobSource {
    /// Manual, hotkey or tray request.
    Manual,
    /// Selected by [`AutoScheduler::decide`].
    Auto,
}

impl JobSource {
    /// Map a plan [`CleanupSource`] to the coordinator's two sources. Only
    /// `CleanupSource::Auto` is automatic; manual, hotkey, cmdline and CLI
    /// are external attempts. (The GUI host only uses the first three.)
    pub const fn from_cleanup_source(source: CleanupSource) -> Self {
        if source.is_auto() {
            Self::Auto
        } else {
            Self::Manual
        }
    }

    /// True for the automatic source.
    pub const fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }

    /// True for the external (manual/hotkey/tray) source.
    pub const fn is_manual(self) -> bool {
        matches!(self, Self::Manual)
    }
}

/// The logical part of the UI's single active job.
///
/// The host keeps the matching thread handle and `Arc<Mutex<Option<JobOutcome>>>`
/// separately, keyed by [`ActiveJob::id`]. `triggers` is all-false for a
/// manual job and the `Start { triggers }` result for an auto job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveJob {
    /// Coordinator-issued, never reused.
    pub id: JobId,
    /// Manual/hotkey/tray or automatic.
    pub source: JobSource,
    /// Conditions that caused this job (both may be true); none for manual.
    pub triggers: Triggers,
    /// Monotonic start time supplied to the request/evaluation.
    pub started_ms: MonoMillis,
    /// Window generation at the time the job started.
    pub generation: Generation,
}

impl ActiveJob {
    /// True for an automatic job (the one that uses `scheduler.complete`).
    pub const fn is_auto(&self) -> bool {
        self.source.is_auto()
    }
}

/// Why a job ended without executing the cleanup plan.
///
/// The host maps its own OS errors to these pure reasons; the coordinator
/// never sees a Win32 error code. `LockBusy` is special: it is not a cleanup
/// failure (no attempt is recorded), while the others are a completed
/// unsuccessful attempt with this explicit reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StartFailure {
    /// The worker thread could not be created.
    ThreadStart,
    /// The interprocess cleanup mutex is held by another process/thread.
    LockBusy,
    /// The process/worker is not elevated or lacks cleanup privileges.
    NotElevated,
    /// Any other launch precondition failed.
    Other,
}

impl StartFailure {
    /// True only for [`StartFailure::LockBusy`]: the job is not an attempt and
    /// must not grow the automatic failure backoff.
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::LockBusy)
    }
}

/// Result carried by a [`JobOutcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    /// `plan::execute` ran and returned this report (complete, partial or
    /// total failure, including elevation-required with no backend calls).
    Report(CleanReport),
    /// The worker never reached `execute`; the reason is explicit.
    NotStarted(StartFailure),
}

fn report_attempt(report: &CleanReport) -> AttemptOutcome {
    if report.is_success() {
        AttemptOutcome::Success
    } else {
        AttemptOutcome::Failure
    }
}

/// What the worker (or the host on the worker's behalf) delivers when a job
/// ends. No generation: it lives in the active job, and the current
/// generation is compared when the result is offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutcome {
    /// Must equal the active job's id to be considered at all.
    pub id: JobId,
    /// Monotonic worker completion time (seconds are not used anywhere).
    pub finished_ms: MonoMillis,
    /// A real report or an explicit "never started" reason.
    pub result: JobResult,
}

impl JobOutcome {
    /// Outcome of an executed plan.
    pub fn from_report(id: JobId, report: CleanReport, finished_ms: MonoMillis) -> Self {
        Self {
            id,
            finished_ms,
            result: JobResult::Report(report),
        }
    }

    /// Outcome for a job that did not reach `execute` (for example the
    /// worker found the interprocess lock busy).
    pub const fn not_started(id: JobId, reason: StartFailure, finished_ms: MonoMillis) -> Self {
        Self {
            id,
            finished_ms,
            result: JobResult::NotStarted(reason),
        }
    }

    /// The cleanup report, when the job executed.
    pub fn report(&self) -> Option<&CleanReport> {
        match &self.result {
            JobResult::Report(report) => Some(report),
            JobResult::NotStarted(_) => None,
        }
    }
}

/// Why an offered outcome was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// There is no active job: a late or duplicate result.
    NoActiveJob,
    /// The id does not match the active job; the active job was not touched.
    JobIdMismatch,
    /// The process is closing; the active job was released.
    Closing,
    /// The active job belongs to an older window generation; it was released.
    GenerationMismatch {
        /// Generation stored in the active job.
        job: Generation,
        /// Current coordinator generation.
        current: Generation,
    },
}

/// Result of a manual/hotkey/tray request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualRequestResult {
    /// The worker was started for this job; it is now the single active job.
    Started {
        /// The newly active job.
        job: ActiveJob,
    },
    /// Another job is active: refused without a queue or any state change.
    Busy {
        /// The job that currently occupies the slot.
        active_id: JobId,
        /// Its source (useful for a message such as "auto cleanup is running").
        active_source: JobSource,
    },
    /// The process is closing; nothing was started.
    Closing,
    /// The launcher failed synchronously; no job is active. For `LockBusy`
    /// the scheduler was not touched; for any other reason it was recorded
    /// as a completed failed external attempt (`note_external_attempt`).
    StartFailed {
        /// Explicit reason the job did not start.
        reason: StartFailure,
    },
}

/// Result of an automatic evaluation ([`Coordinator::evaluate_auto`]) and of
/// the single follow-up evaluation performed by [`Coordinator::complete`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoEvaluation {
    /// `decide` found no trigger.
    Idle,
    /// A trigger holds but the shared pause/backoff has not elapsed.
    Throttled {
        /// Conditions that hold now.
        triggers: Triggers,
        /// Milliseconds until starting is allowed again.
        wait_remaining_ms: u64,
    },
    /// Exactly one auto job was started and is now active.
    Started {
        /// The newly active job.
        job: ActiveJob,
    },
    /// A job is active; `decide` was NOT called and `auto_reeval` was set.
    Deferred {
        /// The job occupying the slot.
        active_id: JobId,
    },
    /// `decide` asked to start, but the launcher failed synchronously. No job
    /// is active. `LockBusy` was rolled back (not an attempt); any other
    /// reason was recorded as a completed failed attempt.
    StartFailed {
        /// Triggers that requested the start.
        triggers: Triggers,
        /// Explicit reason the job did not start.
        reason: StartFailure,
    },
    /// Closing: no decision was made and nothing was started.
    Closing,
    /// The scheduler reported `InFlight` although no job is active. This is
    /// an internal invariant violation; the coordinator will not start
    /// anything until the scheduler is settled.
    Inconsistent,
}

/// A job outcome that was accepted and applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedCompletion {
    /// The job that just ended (its id, source, triggers, start and
    /// generation).
    pub job: ActiveJob,
    /// The real report when `execute` ran.
    pub report: Option<CleanReport>,
    /// The explicit start-failure reason when the job never executed.
    pub not_started: Option<StartFailure>,
    /// Scheduler outcome that was applied. `None` only when the job never
    /// executed because the interprocess lock was busy (not an attempt).
    pub attempt_outcome: Option<AttemptOutcome>,
    /// The one automatic re-evaluation that ran after this acceptance, if
    /// `auto_reeval` was pending. `None` when no auto evaluation was waiting
    /// or the attempt could not safely trigger a follow-up.
    pub auto: Option<AutoEvaluation>,
    /// Scheduling state after applying the attempt, before any follow-up
    /// evaluation can replace it. LockBusy has no attempt to persist.
    pub(crate) auto_history: Option<AutoHistory>,
}

/// An outcome that was rejected as stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleCompletion {
    /// Why it was rejected.
    pub reason: StaleReason,
    /// The active job that was finalized because its own result can no longer
    /// be accepted (closing or generation change). `None` for a foreign id or
    /// when there was no active job.
    pub released: Option<ActiveJob>,
}

/// Result of offering a [`JobOutcome`] to [`Coordinator::complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionResult {
    /// The outcome belonged to the active job and was applied.
    Accepted(AcceptedCompletion),
    /// The outcome was ignored (no success, no failure, no UI update).
    Stale(StaleCompletion),
}

impl CompletionResult {
    /// The accepted completion, if any.
    pub fn accepted(&self) -> Option<&AcceptedCompletion> {
        match self {
            Self::Accepted(completion) => Some(completion),
            Self::Stale(_) => None,
        }
    }

    /// The real cleanup report, if the outcome was accepted and executed.
    pub fn report(&self) -> Option<&CleanReport> {
        self.accepted().and_then(|completion| completion.report.as_ref())
    }
}

/// Pure single-cleanup coordinator for the G2 GUI. See the module docs.
#[derive(Debug, Clone)]
pub struct Coordinator {
    scheduler: AutoScheduler,
    /// AutoScheduler immediately before the `decide` that started the active
    /// auto job. Restored if that job turns out not to be an attempt (busy
    /// lock) or its result is stale. `Some` exactly while an auto job is
    /// active.
    scheduler_before_auto: Option<AutoScheduler>,
    active: Option<ActiveJob>,
    next_id: JobId,
    generation: Generation,
    closing: bool,
    /// Set when auto is evaluated while a job is active; consumed by one
    /// `decide` after an accepted, executed job.
    auto_reeval: bool,
    // Session-local interlock. It must precede both deferral and decide(),
    // otherwise a read-only observation could reserve a real attempt.
    auto_suspended: bool,
}

impl Coordinator {
    /// Create a coordinator with a scheduler that has no history.
    pub fn new(policy: AutoPolicy) -> Self {
        Self::with_last_success(policy, None)
    }

    /// Create a coordinator with a scheduler that has a restored last-success
    /// timestamp (monotonic milliseconds). `None` behaves like
    /// [`Coordinator::new`]. No attempt record is created.
    pub fn with_last_success(policy: AutoPolicy, last_success_ms: Option<MonoMillis>) -> Self {
        Self::from_scheduler(AutoScheduler::with_last_success(policy, last_success_ms))
    }

    fn from_scheduler(scheduler: AutoScheduler) -> Self {
        Self {
            scheduler,
            scheduler_before_auto: None,
            active: None,
            next_id: 1,
            generation: 0,
            closing: false,
            auto_reeval: false,
            auto_suspended: false,
        }
    }

    /// Create a coordinator whose scheduler seeds `last_success` from the
    /// persisted `StatisticLastReduct` (Unix seconds); see
    /// [`AutoScheduler::with_last_success_from_unix_secs`]. `now_mono_ms` and
    /// `now_wall_secs` must be read for the same instant. After startup the
    /// wall clock is never used again.
    pub fn with_last_success_from_unix_secs(
        policy: AutoPolicy,
        now_mono_ms: MonoMillis,
        now_wall_secs: u64,
        saved_unix_secs: Option<u64>,
    ) -> Self {
        Self::from_scheduler(AutoScheduler::with_last_success_from_unix_secs(
            policy,
            now_mono_ms,
            now_wall_secs,
            saved_unix_secs,
        ))
    }

    /// Restore the strict success interval, automatic backoff and shared
    /// pause from Rust preview history. Older profiles use the legacy seed.
    pub fn with_persisted_history(
        policy: AutoPolicy,
        now_mono_ms: MonoMillis,
        now_wall_ms: u64,
        statistic_seed: Option<u64>,
        history: Option<PersistedAutoHistory>,
    ) -> Self {
        Self::from_scheduler(AutoScheduler::with_persisted_history(
            policy,
            now_mono_ms,
            now_wall_ms,
            statistic_seed,
            history,
        ))
    }

    /// Read-only access to the owned scheduler for display/diagnostics. The
    /// host must not call `decide`/`complete` on it directly: the scheduler
    /// state must stay in sync with `active`.
    pub fn scheduler(&self) -> &AutoScheduler {
        &self.scheduler
    }

    /// Apply live settings without releasing an active cleanup or resetting backoff.
    pub fn set_policy(&mut self, policy: AutoPolicy) {
        self.scheduler.set_policy(policy);
        if let Some(snapshot) = self.scheduler_before_auto.as_mut() {
            snapshot.set_policy(policy);
        }
    }

    pub fn skip_pending_auto_reevaluation(&mut self) {
        self.auto_reeval = false;
    }

    pub fn suspend_auto(&mut self, suspended: bool) {
        self.auto_suspended = suspended;
        if suspended {
            self.skip_pending_auto_reevaluation();
        }
    }

    pub fn auto_suspended(&self) -> bool {
        self.auto_suspended
    }

    /// Snapshot of scheduler state for display.
    pub fn auto_status(&self) -> AutoStatus {
        self.scheduler.status()
    }

    /// The single active job, if any.
    pub fn active(&self) -> Option<&ActiveJob> {
        self.active.as_ref()
    }

    /// Id of the active job, if any.
    pub fn active_id(&self) -> Option<JobId> {
        self.active.map(|job| job.id)
    }

    /// True while a job occupies the single slot.
    pub fn is_busy(&self) -> bool {
        self.active.is_some()
    }

    /// True after [`Coordinator::begin_close`].
    pub fn is_closing(&self) -> bool {
        self.closing
    }

    /// Current window generation (starts at `0`).
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// True when auto was evaluated while busy and one post-completion
    /// `decide` is pending.
    pub fn auto_reeval_pending(&self) -> bool {
        self.auto_reeval
    }

    /// UI hook for main-window creation and destruction: increment the
    /// generation and drop a pending `auto_reeval`. The active job (if any)
    /// keeps its old generation, still blocks new starts, and its eventual
    /// outcome will be rejected as [`StaleReason::GenerationMismatch`].
    ///
    /// Returns the new generation.
    pub fn advance_generation(&mut self) -> Generation {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("window generation space exhausted");
        self.auto_reeval = false;
        self.generation
    }

    /// Final exit path: refuse all new starts and drop a pending
    /// `auto_reeval`. Idempotent. The active job stays until its outcome (or
    /// host-side join timeout), so the host can join the worker; that outcome
    /// will be rejected as [`StaleReason::Closing`].
    pub fn begin_close(&mut self) {
        self.closing = true;
        self.auto_reeval = false;
    }

    /// Allocate the next id. Only the coordinator issues ids; they never
    /// repeat. `u64` exhaustion is not reachable in practice and is a hard
    /// error rather than a silent wrap that could alias an old job.
    fn allocate_id(&mut self) -> JobId {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("JobId space exhausted");
        id
    }

    /// Request a manual/hotkey/tray cleanup.
    ///
    /// While another job is active the request is refused (`Busy`) without a
    /// queue and without touching the scheduler; a rejected request is not an
    /// attempt. When free, the job is made active before the launcher is
    /// called, so a re-entrant call cannot start a second one. If the
    /// launcher fails, the slot is cleared: `LockBusy` leaves the scheduler
    /// untouched, any other reason is recorded as a completed failed manual
    /// attempt.
    #[must_use]
    pub fn request_manual(
        &mut self,
        now_ms: MonoMillis,
        launch: &mut dyn FnMut(&ActiveJob) -> Result<(), StartFailure>,
    ) -> ManualRequestResult {
        if self.closing {
            return ManualRequestResult::Closing;
        }
        if let Some(active) = self.active {
            return ManualRequestResult::Busy {
                active_id: active.id,
                active_source: active.source,
            };
        }

        let job = ActiveJob {
            id: self.allocate_id(),
            source: JobSource::Manual,
            triggers: Triggers::default(),
            started_ms: now_ms,
            generation: self.generation,
        };
        self.active = Some(job);
        match launch(&job) {
            Ok(()) => ManualRequestResult::Started { job },
            Err(reason) => {
                self.active = None;
                if !reason.is_busy() {
                    // Start == finish == now_ms: the failed launch is the
                    // completed attempt. A manual failure only starts the
                    // shared min_pause; it never grows auto backoff.
                    self.note_manual_attempt(now_ms, AttemptOutcome::Failure);
                }
                ManualRequestResult::StartFailed { reason }
            }
        }
    }

    /// Evaluate automatic triggers. The only caller of
    /// [`AutoScheduler::decide`].
    ///
    /// * closing → `Closing` (no decision);
    /// * a job is active → `Deferred` and `auto_reeval = true`, **without**
    ///   calling `decide`;
    /// * free → one `decide(now_ms, sample)`. On `Start` exactly one job is
    ///   made active and the launcher is called. If the launcher fails,
    ///   `LockBusy` restores the pre-`decide` scheduler snapshot (not an
    ///   attempt); any other reason is recorded as a completed failed attempt.
    ///
    /// No retry happens here: an immediate `StartFailed` is reported and the
    /// next ordinary auto tick decides again.
    #[must_use]
    pub fn evaluate_auto(
        &mut self,
        now_ms: MonoMillis,
        sample: Option<&Sample>,
        launch: &mut dyn FnMut(&ActiveJob) -> Result<(), StartFailure>,
    ) -> AutoEvaluation {
        if self.closing {
            return AutoEvaluation::Closing;
        }
        if self.auto_suspended {
            return AutoEvaluation::Idle;
        }
        if let Some(active) = self.active {
            self.auto_reeval = true;
            return AutoEvaluation::Deferred {
                active_id: active.id,
            };
        }

        let snapshot = self.scheduler.clone();
        match self.scheduler.decide(now_ms, sample) {
            AutoDecision::Idle => AutoEvaluation::Idle,
            AutoDecision::Throttled {
                triggers,
                wait_remaining_ms,
            } => AutoEvaluation::Throttled {
                triggers,
                wait_remaining_ms,
            },
            AutoDecision::InFlight => AutoEvaluation::Inconsistent,
            AutoDecision::Start { triggers } => {
                let job = ActiveJob {
                    id: self.allocate_id(),
                    source: JobSource::Auto,
                    triggers,
                    started_ms: now_ms,
                    generation: self.generation,
                };
                self.active = Some(job);
                self.scheduler_before_auto = Some(snapshot);
                match launch(&job) {
                    Ok(()) => AutoEvaluation::Started { job },
                    Err(reason) => {
                        self.active = None;
                        let before = self.scheduler_before_auto.take();
                        if reason.is_busy() {
                            // Busy is not an attempt: clear in_flight and
                            // every other change made by `decide` by restoring
                            // the pre-decide snapshot. No backoff growth.
                            if let Some(snapshot) = before {
                                self.scheduler = snapshot;
                            }
                        } else {
                            // A real launch error is a completed failed
                            // attempt; the snapshot is discarded.
                            self.complete_auto_attempt(now_ms, AttemptOutcome::Failure);
                        }
                        self.auto_reeval = false;
                        AutoEvaluation::StartFailed { triggers, reason }
                    }
                }
            }
        }
    }

    /// Offer the worker's outcome. See the module docs for the exact
    /// acceptance rules.
    ///
    /// `now_ms` is the UI time of this acceptance; `sample` is a fresh
    /// physical-memory sample captured with it. They are used only for the
    /// single post-acceptance auto re-evaluation. The scheduler itself is
    /// completed at the outcome's `finished_ms` (clamped to the job's
    /// `started_ms`), not at `now_ms`.
    ///
    /// An accepted job always releases the active slot first. If it actually
    /// executed (`JobResult::Report` or a non-busy `NotStarted`), the
    /// scheduler is settled, then — if auto was evaluated while the job was
    /// busy — exactly one `evaluate_auto(now, sample, launch)` runs and is
    /// returned in `AcceptedCompletion::auto`. `LockBusy` is not an attempt:
    /// it is rolled back and consumes the pending flag without an immediate
    /// retry.
    ///
    /// A stale outcome never becomes an accepted result or triggers a fresh
    /// `evaluate_auto`. For the active job's own stale result (closing or
    /// generation change) the slot is released; a `Report` or
    /// `NotStarted(other)` still settles the scheduler attempt (success /
    /// failure / backoff), while `NotStarted(LockBusy)` restores the
    /// pre-attempt snapshot. A foreign id or no active job changes nothing.
    #[must_use]
    pub fn complete(
        &mut self,
        outcome: JobOutcome,
        now_ms: MonoMillis,
        sample: Option<&Sample>,
        launch: &mut dyn FnMut(&ActiveJob) -> Result<(), StartFailure>,
    ) -> CompletionResult {
        let Some(active) = self.active else {
            return CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::NoActiveJob,
                released: None,
            });
        };
        if outcome.id != active.id {
            return CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::JobIdMismatch,
                released: None,
            });
        }

        // The outcome belongs to the active job from here on: the slot is
        // released in every branch below.
        let stale_reason = if self.closing {
            Some(StaleReason::Closing)
        } else if active.generation != self.generation {
            Some(StaleReason::GenerationMismatch {
                job: active.generation,
                current: self.generation,
            })
        } else {
            None
        };
        if let Some(reason) = stale_reason {
            self.active = None;
            let snapshot = self.scheduler_before_auto.take();
            let finish_ms = outcome.finished_ms.max(active.started_ms);
            // Stale means the UI/statistics result must not be applied. A
            // worker that already ran is still a real attempt for scheduling:
            // account it here (without any post-completion re-evaluation), so
            // a generation change or closing cannot erase last_success or the
            // failure backoff. Only a busy lock is not an attempt and rolls the
            // pre-decide snapshot back.
            let stale_attempt = match &outcome.result {
                JobResult::Report(report) => Some(report_attempt(report)),
                JobResult::NotStarted(reason) if reason.is_busy() => None,
                JobResult::NotStarted(_) => Some(AttemptOutcome::Failure),
            };
            if let Some(attempt) = stale_attempt {
                match active.source {
                    JobSource::Auto => {
                        debug_assert!(
                            snapshot.is_some(),
                            "an active auto job always has a pre-attempt snapshot"
                        );
                        self.complete_auto_attempt(finish_ms, attempt);
                    }
                    JobSource::Manual => {
                        debug_assert!(
                            snapshot.is_none(),
                            "a manual job never owns a pre-attempt snapshot"
                        );
                        self.note_manual_attempt(finish_ms, attempt);
                    }
                }
            } else if active.source.is_auto() {
                debug_assert!(
                    snapshot.is_some(),
                    "an active auto job always has a pre-attempt snapshot"
                );
                if let Some(snapshot) = snapshot {
                    self.scheduler = snapshot;
                }
            } else {
                debug_assert!(
                    snapshot.is_none(),
                    "a manual job never owns a pre-attempt snapshot"
                );
            }
            self.auto_reeval = false;
            return CompletionResult::Stale(StaleCompletion {
                reason,
                released: Some(active),
            });
        }

        // Accepted. Release the slot before any follow-up launch so a
        // re-entrant request/decision cannot see the finished job as active.
        self.active = None;
        let snapshot = self.scheduler_before_auto.take();

        let finish_ms = outcome.finished_ms.max(active.started_ms);
        let (report, not_started, attempt_outcome) = match outcome.result {
            JobResult::Report(report) => {
                let attempt = report_attempt(&report);
                (Some(report), None, Some(attempt))
            }
            JobResult::NotStarted(reason) => {
                if reason.is_busy() {
                    // Not an attempt: roll back an auto decision; a manual
                    // job never touched the scheduler.
                    if active.source.is_auto() {
                        debug_assert!(
                            snapshot.is_some(),
                            "an active auto job always has a pre-attempt snapshot"
                        );
                        if let Some(snapshot) = snapshot {
                            self.scheduler = snapshot;
                        }
                    }
                    (None, Some(reason), None)
                } else {
                    // A completed unsuccessful attempt with an explicit
                    // reason. For an auto job `complete` consumes in_flight;
                    // for a manual job `note_external_attempt` does not grow
                    // the automatic backoff.
                    if active.source.is_auto() {
                        debug_assert!(
                            snapshot.is_some(),
                            "an active auto job always has a pre-attempt snapshot"
                        );
                    }
                    (None, Some(reason), Some(AttemptOutcome::Failure))
                }
            }
        };

        if let Some(attempt) = attempt_outcome {
            match active.source {
                JobSource::Auto => self.complete_auto_attempt(finish_ms, attempt),
                JobSource::Manual => self.note_manual_attempt(finish_ms, attempt),
            }
        }

        let auto_history = attempt_outcome.map(|_| self.scheduler.completion_history());
        let auto = if !self.auto_suspended && attempt_outcome.is_some() && self.auto_reeval
            && !report.as_ref().is_some_and(CleanReport::privilege_restore_failed)
        {
            self.auto_reeval = false;
            Some(self.evaluate_auto(now_ms.max(finish_ms), sample, launch))
        } else {
            // A busy lock or unsafe privilege state cannot trigger an
            // immediate retry here.
            self.auto_reeval = false;
            None
        };

        CompletionResult::Accepted(AcceptedCompletion {
            job: active,
            report,
            not_started,
            attempt_outcome,
            auto,
            auto_history,
        })
    }

    /// Settle the in-flight automatic attempt. The coordinator's invariants
    /// guarantee `in_flight`; a violation must not be hidden, but release
    /// builds still clear the active slot rather than panic.
    fn complete_auto_attempt(&mut self, at_ms: MonoMillis, outcome: AttemptOutcome) {
        let settlement = self.scheduler.complete(at_ms, outcome);
        debug_assert!(
            settlement.is_ok(),
            "automatic attempt was expected in flight: {settlement:?}"
        );
    }

    /// Record a completed manual/hotkey/tray attempt. The `in_flight` error
    /// is unreachable while at most one job is active and only auto jobs use
    /// `decide`; it is asserted in tests.
    fn note_manual_attempt(&mut self, at_ms: MonoMillis, outcome: AttemptOutcome) {
        let settlement = self.scheduler.note_external_attempt(at_ms, outcome);
        debug_assert!(
            settlement.is_ok(),
            "manual attempt must not overlap an in-flight automatic one: {settlement:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;
    use crate::mask;
    use crate::plan::{
        execute, CleanReport, CleanupRequest, CleanupSource, FakeBackend, STATUS_UNSUCCESSFUL,
    };
    use crate::status::MemoryMetrics;

    /// Threshold + interval policy with short pauses for readable timestamps.
    fn policy() -> AutoPolicy {
        AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 80,
            interval_enabled: true,
            interval_ms: 10_000,
            max_snapshot_age_ms: 5_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 8_000,
            ..AutoPolicy::default()
        }
    }

    /// Threshold-only variant; no interval can accidentally add a trigger.
    fn threshold_policy() -> AutoPolicy {
        AutoPolicy {
            interval_enabled: false,
            ..policy()
        }
    }

    fn sample_pct(at_ms: MonoMillis, percent: u32) -> Sample {
        Sample::available(
            at_ms,
            MemoryMetrics::from_total_available(1_000, 1_000 - u64::from(percent) * 10),
        )
    }

    fn run(backend: &mut FakeBackend) -> CleanReport {
        let plan = CleanupRequest::new(mask::DEFAULT, CleanupSource::Auto).plan();
        execute(&plan, backend)
    }

    fn success_report() -> CleanReport {
        run(&mut FakeBackend::all_success())
    }

    fn partial_report() -> CleanReport {
        run(&mut FakeBackend::mixed())
    }

    fn failure_report() -> CleanReport {
        run(&mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL))
    }

    /// Records every launch through a shared handle, so tests can inspect the
    /// calls while the closure is still usable. `fail` can be switched
    /// between calls.
    struct LaunchLog {
        seen: Rc<RefCell<Vec<ActiveJob>>>,
        fail: Rc<Cell<Option<StartFailure>>>,
    }

    impl LaunchLog {
        fn new() -> Self {
            Self {
                seen: Rc::new(RefCell::new(Vec::new())),
                fail: Rc::new(Cell::new(None)),
            }
        }

        fn failing(reason: StartFailure) -> Self {
            let log = Self::new();
            log.fail.set(Some(reason));
            log
        }

        fn set_failure(&self, reason: Option<StartFailure>) {
            self.fail.set(reason);
        }

        fn closure(&self) -> impl FnMut(&ActiveJob) -> Result<(), StartFailure> + '_ {
            let seen = Rc::clone(&self.seen);
            let fail = Rc::clone(&self.fail);
            move |job| {
                seen.borrow_mut().push(*job);
                match fail.get() {
                    Some(reason) => Err(reason),
                    None => Ok(()),
                }
            }
        }

        fn count(&self) -> usize {
            self.seen.borrow().len()
        }

        fn ids(&self) -> Vec<JobId> {
            self.seen.borrow().iter().map(|job| job.id).collect()
        }
    }

    fn started(result: ManualRequestResult) -> ActiveJob {
        match result {
            ManualRequestResult::Started { job } => job,
            other => panic!("expected a started manual job, got {other:?}"),
        }
    }

    fn started_auto(result: AutoEvaluation) -> ActiveJob {
        match result {
            AutoEvaluation::Started { job } => job,
            other => panic!("expected a started auto job, got {other:?}"),
        }
    }

    #[test]
    fn busy_rollback_preserves_settings_applied_while_the_worker_was_pending() {
        let mut coordinator = Coordinator::new(threshold_policy());
        let sample = sample_pct(100, 99);
        let mut launch = |_: &ActiveJob| Ok(());
        let job = started_auto(coordinator.evaluate_auto(100, Some(&sample), &mut launch));
        coordinator.set_policy(AutoPolicy::default());
        let completion = coordinator.complete(
            JobOutcome::not_started(job.id, StartFailure::LockBusy, 200),
            200, Some(&sample), &mut launch,
        );
        assert_eq!(completion.accepted().unwrap().not_started, Some(StartFailure::LockBusy));
        assert_eq!(
            coordinator.evaluate_auto(205, Some(&sample), &mut launch),
            AutoEvaluation::Idle,
        );
    }

    #[test]
    fn a_late_restore_failure_cannot_start_deferred_automatic_cleanup() {
        let mut coordinator = Coordinator::new(threshold_policy());
        let first = sample_pct(100, 99);
        let mut launch = |_: &ActiveJob| Ok(());
        let job = started_auto(coordinator.evaluate_auto(100, Some(&first), &mut launch));
        assert!(matches!(coordinator.evaluate_auto(150, Some(&first), &mut launch),
            AutoEvaluation::Deferred { .. }));
        let mut report = success_report();
        report.record_privilege_restore(0xC000_0022);
        let late = sample_pct(60_000, 99);
        let mut unexpected_launch = |_: &ActiveJob| panic!("retry after a privilege restore error");
        let completion = coordinator.complete(
            JobOutcome::from_report(job.id, report, 200),
            60_000, Some(&late), &mut unexpected_launch,
        );
        let completion = completion.accepted().unwrap();
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Failure));
        assert_eq!(completion.auto, None);
        assert!(!coordinator.is_busy());
    }

    #[test]
    fn job_source_mapping_and_ids_do_not_repeat_after_busy() {
        assert_eq!(
            JobSource::from_cleanup_source(CleanupSource::Auto),
            JobSource::Auto
        );
        for source in [
            CleanupSource::Manual,
            CleanupSource::Hotkey,
            CleanupSource::Cmdline,
            CleanupSource::Cli,
        ] {
            assert_eq!(
                JobSource::from_cleanup_source(source),
                JobSource::Manual,
                "{source:?} is an external attempt"
            );
        }
        assert!(JobSource::Auto.is_auto() && !JobSource::Auto.is_manual());
        assert!(JobSource::Manual.is_manual() && !JobSource::Manual.is_auto());

        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();

        let job1 = started(c.request_manual(100, &mut launch));
        assert_eq!(job1.id, 1, "first id is 1");
        assert_eq!(job1.source, JobSource::Manual);
        assert_eq!(job1.triggers, Triggers::default());
        assert_eq!(job1.started_ms, 100);
        assert_eq!(job1.generation, 0, "generation starts at zero");
        assert!(c.is_busy());
        assert_eq!(c.active(), Some(&job1));
        assert_eq!(c.active_id(), Some(1));

        // Busy: no queue, no launch, no scheduler change, no auto_reeval.
        let before = c.auto_status();
        assert_eq!(
            c.request_manual(200, &mut launch),
            ManualRequestResult::Busy {
                active_id: 1,
                active_source: JobSource::Manual
            }
        );
        assert_eq!(log.count(), 1);
        assert_eq!(c.active_id(), Some(1));
        assert_eq!(c.auto_status(), before);
        assert!(!c.auto_reeval_pending());

        let accepted = c.complete(
            JobOutcome::from_report(1, success_report(), 300),
            300,
            None,
            &mut launch,
        );
        let accepted = accepted.accepted().expect("own outcome is accepted");
        assert_eq!(accepted.job, job1);
        assert!(accepted.report.as_ref().is_some_and(CleanReport::is_success));
        assert!(accepted.not_started.is_none());
        assert!(!c.is_busy());

        // Id 1 is never reused.
        let job2 = started(c.request_manual(400, &mut launch));
        assert_eq!(job2.id, 2);
        assert_eq!(log.ids(), vec![1, 2]);
    }

    #[test]
    fn m6_both_triggers_start_one_job_success_resets_and_one_reeval_runs() {
        let mut c = Coordinator::new(policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let both = Triggers {
            interval: false,
            threshold: true,
        };

        // No success yet == interval due; a fresh high sample adds threshold.
        let first = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        assert_eq!(first.id, 1);
        assert_eq!(first.source, JobSource::Auto);
        assert_eq!(
            first.triggers,
            Triggers {
                interval: true,
                threshold: true
            },
            "both triggers produce ONE job carrying both flags"
        );
        assert_eq!(first.started_ms, 0);
        assert!(c.scheduler().in_flight());

        // A busy evaluation sets one flag and never calls decide.
        let busy_status = c.auto_status();
        assert_eq!(
            c.evaluate_auto(1, Some(&sample_pct(100, 90)), &mut launch),
            AutoEvaluation::Deferred { active_id: 1 }
        );
        assert!(c.auto_reeval_pending());
        assert_eq!(c.auto_status(), busy_status);
        assert_eq!(log.count(), 1, "no second job while one is active");

        // Success resets both triggers: last_success = finish, failures = 0.
        let completion = c
            .complete(
                JobOutcome::from_report(1, success_report(), 500),
                500,
                Some(&sample_pct(500, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Success));
        assert_eq!(c.scheduler().last_success_ms(), Some(500));
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert!(!c.scheduler().in_flight());
        assert!(!c.is_busy());
        assert!(!c.auto_reeval_pending());

        // Exactly one post-acceptance decide: interval is not due after the
        // success, threshold is, but the 1 s min_pause from 500 still holds.
        assert_eq!(
            completion.auto,
            Some(AutoEvaluation::Throttled {
                triggers: both,
                wait_remaining_ms: 1_000
            })
        );
        assert_eq!(
            c.evaluate_auto(1_499, Some(&sample_pct(1_499, 90)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: both,
                wait_remaining_ms: 1
            }
        );
        let second = started_auto(c.evaluate_auto(1_500, Some(&sample_pct(1_500, 90)), &mut launch));
        assert_eq!(second.id, 2);
        assert_eq!(second.triggers, both, "interval was reset by the success");

        // Second success with no pending auto_reeval: no follow-up decide.
        let no_reeval = c
            .complete(
                JobOutcome::from_report(2, success_report(), 1_500),
                1_500,
                Some(&sample_pct(1_500, 50)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(no_reeval.auto, None);
        assert_eq!(c.scheduler().last_success_ms(), Some(1_500));
        assert_eq!(log.count(), 2);

        // With a low sample the interval is the only trigger, and it runs
        // from the completion (success) time 1_500.
        assert_eq!(
            c.evaluate_auto(10_499, Some(&sample_pct(10_499, 50)), &mut launch),
            AutoEvaluation::Idle
        );
        let third = started_auto(c.evaluate_auto(11_500, Some(&sample_pct(11_500, 50)), &mut launch));
        assert_eq!(third.id, 3);
        assert_eq!(
            third.triggers,
            Triggers {
                interval: true,
                threshold: false
            }
        );
    }

    #[test]
    fn m6_partial_is_failure_and_default_backoff_doubles_to_fifteen_minutes() {
        // Defaults: min_pause 30 s, max_backoff 15 min, threshold 90.
        let policy = AutoPolicy {
            threshold_enabled: true,
            threshold_percent: 80,
            max_snapshot_age_ms: 60_000,
            ..AutoPolicy::default()
        };
        assert_eq!(policy.min_pause_ms, 30_000);
        assert_eq!(policy.max_backoff_ms, 900_000);
        let mut c = Coordinator::new(policy);
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let high = |at: MonoMillis| sample_pct(at, 90);
        let threshold_only = Triggers {
            interval: false,
            threshold: true,
        };

        // Attempt 1 at t=0: a partial report with successful and failed
        // regions is Failure for scheduling (never success).
        let first = started_auto(c.evaluate_auto(0, Some(&high(0)), &mut launch));
        assert_eq!(first.id, 1);
        let partial = partial_report();
        assert!(partial.completed && partial.succeeded_count > 0 && partial.failed_count > 0);
        let completion = c
            .complete(JobOutcome::from_report(1, partial, 0), 0, None, &mut launch)
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Failure));
        assert_eq!(completion.auto, None, "no busy auto eval was pending");
        assert_eq!(c.scheduler().consecutive_failures(), 1);
        assert_eq!(c.scheduler().last_success_ms(), None);
        assert_eq!(
            c.evaluate_auto(29_999, Some(&high(29_999)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 1
            }
        );
        assert_eq!(log.count(), 1);

        // n=1 → 30 s; after failure at 30 s n=2 → 60 s; then 120, 240, 480,
        // and finally the capped 900 s (the uncapped value would be 960 s).
        // The attempt started at 1_830_000 succeeds; earlier ones fail.
        let starts = [30_000u64, 90_000, 210_000, 450_000, 930_000, 1_830_000];
        for (index, start_at) in starts.iter().enumerate() {
            let expected_id = index as JobId + 2;
            let expected_failures = index as u32 + 2;
            let is_last = index + 1 == starts.len();
            // Just before the deadline the scheduler throttles by 1 ms.
            assert_eq!(
                c.evaluate_auto(start_at - 1, Some(&high(start_at - 1)), &mut launch),
                AutoEvaluation::Throttled {
                    triggers: threshold_only,
                    wait_remaining_ms: 1
                },
                "wait before start #{expected_id}"
            );
            let job = started_auto(c.evaluate_auto(*start_at, Some(&high(*start_at)), &mut launch));
            assert_eq!(job.id, expected_id);
            let report = if is_last {
                success_report()
            } else {
                failure_report()
            };
            c.complete(
                JobOutcome::from_report(job.id, report, *start_at),
                *start_at,
                None,
                &mut launch,
            )
            .accepted()
            .expect("own outcome");
            if is_last {
                assert_eq!(c.scheduler().consecutive_failures(), 0);
                assert_eq!(c.scheduler().last_success_ms(), Some(*start_at));
            } else {
                assert_eq!(c.scheduler().consecutive_failures(), expected_failures);
                assert_eq!(c.scheduler().last_success_ms(), None);
            }
        }
        assert_eq!(
            c.scheduler()
                .status()
                .last_attempt
                .as_ref()
                .and_then(|attempt| attempt.outcome),
            Some(AttemptOutcome::Success)
        );
        assert_eq!(log.ids(), (1..=7).collect::<Vec<JobId>>());

        // Success at 1_830_000 resets the failure streak and caps the next
        // pause at the 30 s minimum (not 900 s).
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_eq!(c.scheduler().last_success_ms(), Some(1_830_000));
        assert_eq!(
            c.evaluate_auto(1_859_999, Some(&high(1_859_999)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 1
            }
        );
        let eighth = started_auto(c.evaluate_auto(1_860_000, Some(&high(1_860_000)), &mut launch));
        assert_eq!(eighth.id, 8);
        assert_eq!(log.count(), 8);
    }

    #[test]
    fn m6_manual_success_resets_auto_backoff_and_sets_shared_min_pause() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let high = |at: MonoMillis| sample_pct(at, 90);
        let threshold_only = Triggers {
            interval: false,
            threshold: true,
        };

        // Two automatic failures: n=2, backoff 2 s from completion 1_000.
        let a1 = started_auto(c.evaluate_auto(0, Some(&high(0)), &mut launch));
        c.complete(JobOutcome::from_report(a1.id, failure_report(), 0), 0, None, &mut launch)
            .accepted()
            .unwrap();
        let a2 = started_auto(c.evaluate_auto(1_000, Some(&high(1_000)), &mut launch));
        c.complete(
            JobOutcome::from_report(a2.id, failure_report(), 1_000),
            1_000,
            None,
            &mut launch,
        )
        .accepted()
        .unwrap();
        assert_eq!(c.scheduler().consecutive_failures(), 2);

        // A manual success at 1_600 resets failures and last_success, and
        // starts its own min_pause from the completion time.
        let manual = started(c.request_manual(1_500, &mut launch));
        assert_eq!(manual.source, JobSource::Manual);
        let completion = c
            .complete(
                JobOutcome::from_report(manual.id, success_report(), 1_600),
                1_600,
                None,
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Success));
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_eq!(c.scheduler().last_success_ms(), Some(1_600));
        assert_eq!(c.scheduler().last_external_attempt_ms(), Some(1_600));
        assert_eq!(
            c.scheduler().last_attempt().unwrap().finished_at_ms,
            Some(1_000),
            "a manual attempt does not create/replace an auto attempt record"
        );

        // At 1_700 the automatic pause would have 300 ms left (backoff is
        // reset to the 1 s minimum from 1_000), but the manual pause has
        // 900 ms left. The larger remaining window wins.
        assert_eq!(
            c.evaluate_auto(1_700, Some(&high(1_700)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 900
            }
        );
        assert_eq!(
            c.evaluate_auto(2_500, Some(&high(2_500)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 100
            }
        );
        let next = started_auto(c.evaluate_auto(2_600, Some(&high(2_600)), &mut launch));
        assert_eq!(next.id, manual.id + 1);
    }

    #[test]
    fn m6_manual_failure_does_not_grow_auto_backoff_but_starts_pause() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let high = |at: MonoMillis| sample_pct(at, 90);
        let threshold_only = Triggers {
            interval: false,
            threshold: true,
        };

        // One automatic failure → failures=1, next auto start not before 1_000.
        let a1 = started_auto(c.evaluate_auto(0, Some(&high(0)), &mut launch));
        c.complete(JobOutcome::from_report(a1.id, failure_report(), 0), 0, None, &mut launch)
            .accepted()
            .unwrap();
        assert_eq!(c.scheduler().consecutive_failures(), 1);

        // A failed manual attempt at 600 must not increment the auto streak,
        // but it sets the shared 1 s pause until 1_600.
        let m = started(c.request_manual(500, &mut launch));
        c.complete(
            JobOutcome::from_report(m.id, failure_report(), 600),
            600,
            None,
            &mut launch,
        )
        .accepted()
        .unwrap();
        assert_eq!(c.scheduler().consecutive_failures(), 1);
        assert_eq!(c.scheduler().last_success_ms(), None);
        assert_eq!(c.scheduler().last_external_attempt_ms(), Some(600));

        assert_eq!(
            c.evaluate_auto(1_000, Some(&high(1_000)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 600
            }
        );
        assert_eq!(
            c.evaluate_auto(1_200, Some(&high(1_200)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 400
            }
        );
        let a2 = started_auto(c.evaluate_auto(1_600, Some(&high(1_600)), &mut launch));
        c.complete(
            JobOutcome::from_report(a2.id, failure_report(), 1_600),
            1_600,
            None,
            &mut launch,
        )
        .accepted()
        .unwrap();
        // The manual failure did not grow the auto backoff: the auto streak
        // was 1 and the next auto failure makes it 2 (2 s from 1_600).
        assert_eq!(c.scheduler().consecutive_failures(), 2);
        assert_eq!(
            c.evaluate_auto(3_599, Some(&high(3_599)), &mut launch),
            AutoEvaluation::Throttled {
                triggers: threshold_only,
                wait_remaining_ms: 1
            }
        );
        let a3 = started_auto(c.evaluate_auto(3_600, Some(&high(3_600)), &mut launch));
        assert_eq!(a3.id, a2.id + 1);
    }

    #[test]
    fn m6_manual_request_while_auto_active_is_busy_and_sets_no_reeval() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();

        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        let busy_status = c.auto_status();

        assert_eq!(
            c.request_manual(10, &mut launch),
            ManualRequestResult::Busy {
                active_id: auto.id,
                active_source: JobSource::Auto
            }
        );
        assert_eq!(log.count(), 1);
        assert_eq!(c.auto_status(), busy_status);
        assert!(!c.auto_reeval_pending(), "manual busy is not an auto eval");

        // Only an auto evaluation while busy sets the flag; further manual
        // refusals neither clear nor duplicate it.
        assert_eq!(
            c.evaluate_auto(20, Some(&sample_pct(20, 90)), &mut launch),
            AutoEvaluation::Deferred { active_id: auto.id }
        );
        assert!(c.auto_reeval_pending());
        assert_eq!(
            c.request_manual(30, &mut launch),
            ManualRequestResult::Busy {
                active_id: auto.id,
                active_source: JobSource::Auto
            }
        );
        assert!(c.auto_reeval_pending());
        assert_eq!(c.auto_status(), busy_status);
        assert_eq!(log.count(), 1);

        // Acceptance runs exactly one decide: success at 40, high sample at
        // 40, 1 s pause still ahead → one Throttled.
        let completion = c
            .complete(
                JobOutcome::from_report(auto.id, success_report(), 40),
                40,
                Some(&sample_pct(40, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(
            completion.auto,
            Some(AutoEvaluation::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1_000
            })
        );
        assert!(!c.auto_reeval_pending());
        assert!(!c.is_busy());
        assert_eq!(log.count(), 1);
    }

    #[test]
    fn m6_busy_auto_evaluations_coalesce_into_one_post_acceptance_decide() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();

        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        let in_flight = c.auto_status();
        assert!(in_flight.in_flight);

        // Several auto ticks during a long cleanup: one active job, no
        // decide, exactly one boolean.
        for at in [10, 20, 30] {
            assert_eq!(
                c.evaluate_auto(at, Some(&sample_pct(at, 90)), &mut launch),
                AutoEvaluation::Deferred { active_id: auto.id }
            );
            assert!(c.auto_reeval_pending());
            assert_eq!(log.count(), 1);
            assert_eq!(c.auto_status(), in_flight);
        }

        // Accepted at UI time 2_000, but the worker finished at 0. Success
        // resets last_success to the report finish (0); the 1 s pause has
        // long elapsed at 2_000, so the one re-evaluation starts id 2.
        let completion = c
            .complete(
                JobOutcome::from_report(auto.id, success_report(), 0),
                2_000,
                Some(&sample_pct(2_000, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(c.scheduler().last_success_ms(), Some(0));
        let next = match completion.auto {
            Some(AutoEvaluation::Started { job }) => job,
            other => panic!("expected one started auto job, got {other:?}"),
        };
        assert_eq!(next.id, auto.id + 1);
        assert_eq!(next.source, JobSource::Auto);
        assert_eq!(next.started_ms, 2_000, "the re-evaluation uses UI time");
        assert_eq!(log.ids(), vec![auto.id, next.id]);
        assert_eq!(c.active_id(), Some(next.id));
        assert!(!c.auto_reeval_pending(), "the flag was consumed exactly once");

        // Completing the follow-up with no pending flag does not decide
        // again and starts nothing.
        let done = c
            .complete(
                JobOutcome::from_report(next.id, success_report(), 2_000),
                2_000,
                Some(&sample_pct(2_000, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(done.auto, None);
        assert!(!c.is_busy());
        assert_eq!(log.count(), 2);
    }

    #[test]
    fn m10_wrong_id_is_stale_and_duplicates_are_not_applied_twice() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();

        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        let before = c.auto_status();

        // A foreign id is stale and leaves the active job and scheduler as-is.
        let stale = c.complete(
            JobOutcome::from_report(auto.id + 41, success_report(), 10),
            10,
            None,
            &mut launch,
        );
        assert_eq!(
            stale,
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::JobIdMismatch,
                released: None
            })
        );
        assert_eq!(c.active_id(), Some(auto.id));
        assert_eq!(c.auto_status(), before);
        assert!(c.scheduler().in_flight());
        assert!(!c.auto_reeval_pending());
        assert_eq!(log.count(), 1);

        // The real outcome is accepted once.
        let accepted = c.complete(
            JobOutcome::from_report(auto.id, success_report(), 20),
            20,
            None,
            &mut launch,
        );
        assert!(accepted.accepted().is_some());
        assert!(!c.is_busy());
        let after_success = c.auto_status();

        // A duplicate (same id, same report) is stale: no second success, no
        // state change.
        assert_eq!(
            c.complete(
                JobOutcome::from_report(auto.id, success_report(), 20),
                20,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::NoActiveJob,
                released: None
            })
        );
        assert_eq!(c.auto_status(), after_success);

        // While a new manual job is active, an old id is ignored, not queued.
        let manual = started(c.request_manual(30, &mut launch));
        assert_ne!(manual.id, auto.id);
        assert_eq!(
            c.complete(
                JobOutcome::from_report(auto.id, success_report(), 40),
                40,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::JobIdMismatch,
                released: None
            })
        );
        assert_eq!(c.active_id(), Some(manual.id));
        assert!(!c.auto_reeval_pending());
        // And the manual outcome still completes normally afterwards.
        assert!(c
            .complete(
                JobOutcome::from_report(manual.id, success_report(), 50),
                50,
                None,
                &mut launch,
            )
            .accepted()
            .is_some());
        assert_eq!(log.count(), 2);
    }

    #[test]
    fn m9_m10_closing_releases_own_active_job_as_stale_without_scheduler_effect() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let initial = c.auto_status();

        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        // Pending auto re-eval must be dropped by closing.
        assert_eq!(
            c.evaluate_auto(10, Some(&sample_pct(10, 90)), &mut launch),
            AutoEvaluation::Deferred { active_id: auto.id }
        );
        assert!(c.auto_reeval_pending());

        c.begin_close();
        c.begin_close(); // idempotent
        assert!(c.is_closing());
        assert!(!c.auto_reeval_pending());
        assert_eq!(c.active_id(), Some(auto.id), "active is kept for the join");
        assert_eq!(log.count(), 1);

        // Closing refuses every new start and makes no decision.
        assert_eq!(c.request_manual(20, &mut launch), ManualRequestResult::Closing);
        assert_eq!(
            c.evaluate_auto(20, Some(&sample_pct(20, 90)), &mut launch),
            AutoEvaluation::Closing
        );
        assert_eq!(log.count(), 1);
        assert_eq!(c.active_id(), Some(auto.id));

        // The worker's successful report is stale as a result: released, no
        // re-eval and no auto launch. The already executed attempt is still
        // settled in the scheduler (last_success=100, in_flight cleared).
        let stale = c.complete(
            JobOutcome::from_report(auto.id, success_report(), 100),
            100,
            Some(&sample_pct(100, 90)),
            &mut launch,
        );
        assert_eq!(
            stale,
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::Closing,
                released: Some(auto)
            })
        );
        assert!(!c.is_busy());
        assert!(!c.scheduler().in_flight());
        assert_eq!(c.scheduler().last_success_ms(), Some(100));
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_ne!(c.auto_status(), initial);
        assert!(!c.auto_reeval_pending());
        assert_eq!(log.count(), 1, "no post-close re-evaluation/launch");

        // Nothing left to accept.
        assert_eq!(
            c.complete(
                JobOutcome::from_report(auto.id, success_report(), 101),
                101,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::NoActiveJob,
                released: None
            })
        );
        assert_eq!(c.request_manual(102, &mut launch), ManualRequestResult::Closing);
    }

    #[test]
    fn m10_closing_before_any_job_only_refuses_starts() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let initial = c.auto_status();

        c.begin_close();
        assert_eq!(c.request_manual(0, &mut launch), ManualRequestResult::Closing);
        assert_eq!(
            c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch),
            AutoEvaluation::Closing
        );
        assert_eq!(
            c.complete(
                JobOutcome::from_report(1, success_report(), 5),
                5,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::NoActiveJob,
                released: None
            })
        );
        assert_eq!(log.count(), 0);
        assert_eq!(c.auto_status(), initial);
        assert!(!c.is_busy());
    }

    #[test]
    fn m10_generation_change_releases_active_and_the_next_generation_starts_fresh() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        assert_eq!(c.generation(), 0);
        assert_eq!(c.advance_generation(), 1);
        let initial = c.auto_status();

        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        assert_eq!(auto.generation, 1);
        // Pending re-eval is cleared by the generation bump.
        assert_eq!(
            c.evaluate_auto(10, Some(&sample_pct(10, 90)), &mut launch),
            AutoEvaluation::Deferred { active_id: auto.id }
        );
        assert!(c.auto_reeval_pending());
        assert_eq!(
            c.request_manual(15, &mut launch),
            ManualRequestResult::Busy {
                active_id: auto.id,
                active_source: JobSource::Auto
            }
        );

        assert_eq!(c.advance_generation(), 2);
        assert!(!c.auto_reeval_pending());
        assert_eq!(
            c.active_id(),
            Some(auto.id),
            "the old job still occupies the single slot until its result"
        );
        assert_eq!(c.active().unwrap().generation, 1);

        let stale = c.complete(
            JobOutcome::from_report(auto.id, success_report(), 100),
            100,
            Some(&sample_pct(100, 90)),
            &mut launch,
        );
        assert_eq!(
            stale,
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::GenerationMismatch {
                    job: 1,
                    current: 2
                },
                released: Some(auto)
            })
        );
        assert!(!c.is_busy());
        assert_eq!(
            c.scheduler().last_success_ms(),
            Some(100),
            "the executed stale auto attempt still settles last_success"
        );
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert!(!c.scheduler().in_flight());
        assert_ne!(c.auto_status(), initial);
        assert_eq!(log.count(), 1, "no re-evaluation for the stale job");

        // The executed success is subject to min_pause (1 s), so a new
        // generation cannot immediately bypass the cooldown.
        assert!(matches!(
            c.evaluate_auto(200, Some(&sample_pct(200, 90)), &mut launch),
            AutoEvaluation::Throttled { .. }
        ));
        assert_eq!(log.count(), 1, "throttled, no launch");

        // After the pause, the next generation can start a fresh job.
        let fresh =
            started_auto(c.evaluate_auto(1_100, Some(&sample_pct(1_100, 90)), &mut launch));
        assert_eq!(fresh.id, auto.id + 1);
        assert_eq!(fresh.generation, 2);
        assert_eq!(fresh.started_ms, 1_100);
        let done = c
            .complete(
                JobOutcome::from_report(fresh.id, success_report(), 1_100),
                1_100,
                None,
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(done.job.generation, 2);
        assert_eq!(c.scheduler().last_success_ms(), Some(1_100));
        assert_eq!(log.count(), 2);
    }

    #[test]
    fn stale_auto_failure_grows_backoff_and_busy_lock_still_rolls_back() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        c.advance_generation();
        assert!(matches!(
            c.complete(
                JobOutcome::from_report(auto.id, failure_report(), 100),
                100,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::GenerationMismatch { .. },
                released: Some(_)
            })
        ));
        assert_eq!(c.scheduler().consecutive_failures(), 1);
        assert_eq!(c.scheduler().last_success_ms(), None);
        assert!(!c.scheduler().in_flight());
        assert!(matches!(
            c.evaluate_auto(200, Some(&sample_pct(200, 90)), &mut launch),
            AutoEvaluation::Throttled { .. }
        ));
        assert_eq!(log.count(), 1, "no stale-triggered launch");

        // A busy lock was not an attempt: even a stale result restores the
        // pre-decide snapshot and grows neither failures nor the busy flag.
        let mut c = Coordinator::new(threshold_policy());
        let before = c.auto_status();
        let auto = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        c.advance_generation();
        assert!(matches!(
            c.complete(
                JobOutcome::not_started(auto.id, StartFailure::LockBusy, 50),
                50,
                None,
                &mut launch,
            ),
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::GenerationMismatch { .. },
                released: Some(_)
            })
        ));
        assert_eq!(c.auto_status(), before);
        assert!(!c.scheduler().in_flight());
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_eq!(c.scheduler().last_success_ms(), None);
    }

    #[test]
    fn m10_generation_change_stales_a_manual_job_without_counting_it() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        c.advance_generation();
        let before = c.auto_status();
        let manual = started(c.request_manual(0, &mut launch));
        assert_eq!(manual.generation, 1);

        c.advance_generation();
        let stale = c.complete(
            JobOutcome::from_report(manual.id, success_report(), 100),
            100,
            None,
            &mut launch,
        );
        assert_eq!(
            stale,
            CompletionResult::Stale(StaleCompletion {
                reason: StaleReason::GenerationMismatch {
                    job: 1,
                    current: 2
                },
                released: Some(manual)
            })
        );
        assert!(!c.is_busy());
        assert_ne!(c.auto_status(), before);
        assert_eq!(c.scheduler().last_success_ms(), Some(100));
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_eq!(
            c.scheduler().last_external_attempt_ms(),
            Some(100),
            "a stale manual result still starts the shared pause for an executed attempt"
        );
        assert_eq!(log.count(), 1);
    }

    #[test]
    fn m8_lock_busy_is_not_an_attempt_and_rolls_the_scheduler_back() {
        assert!(StartFailure::LockBusy.is_busy());
        for reason in [
            StartFailure::ThreadStart,
            StartFailure::NotElevated,
            StartFailure::Other,
        ] {
            assert!(!reason.is_busy(), "{reason:?} is a completed failed attempt");
        }

        // Synchronous auto launch failure: pre-decide state restored, no
        // failure_count growth, next tick may decide again (ids advance).
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::failing(StartFailure::LockBusy);
        let mut launch = log.closure();
        let before = c.auto_status();
        let triggers = Triggers {
            interval: false,
            threshold: true,
        };
        assert_eq!(
            c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch),
            AutoEvaluation::StartFailed {
                triggers,
                reason: StartFailure::LockBusy
            }
        );
        assert!(!c.is_busy());
        assert!(!c.scheduler().in_flight());
        assert_eq!(c.auto_status(), before);
        assert_eq!(c.scheduler().consecutive_failures(), 0);

        // No backoff of 1 s was added: the very next tick decides again.
        assert_eq!(
            c.evaluate_auto(100, Some(&sample_pct(100, 90)), &mut launch),
            AutoEvaluation::StartFailed {
                triggers,
                reason: StartFailure::LockBusy
            }
        );
        assert_eq!(log.ids(), vec![1, 2]);

        // Same for a synchronous manual launch: no shared pause is set.
        let mut cm = Coordinator::new(threshold_policy());
        let logm = LaunchLog::failing(StartFailure::LockBusy);
        let mut launchm = logm.closure();
        assert_eq!(
            cm.request_manual(0, &mut launchm),
            ManualRequestResult::StartFailed {
                reason: StartFailure::LockBusy
            }
        );
        assert!(!cm.is_busy());
        assert_eq!(cm.scheduler().last_external_attempt_ms(), None);
        assert_eq!(cm.scheduler().last_success_ms(), None);
        assert_eq!(cm.scheduler().consecutive_failures(), 0);
        assert_eq!(cm.auto_status().last_attempt, None);
        // At t=0 auto still tries (would be Throttled if a pause was set).
        assert!(matches!(
            cm.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launchm),
            AutoEvaluation::StartFailed {
                reason: StartFailure::LockBusy,
                ..
            }
        ));

        // Asynchronous busy: the worker acquired the task but found the
        // interprocess lock held. The result is accepted (the active slot is
        // released) but is not an attempt: rollback, no backoff, no
        // immediate re-decide even though auto was evaluated while busy.
        let mut ca = Coordinator::new(threshold_policy());
        let loga = LaunchLog::new();
        let mut launcha = loga.closure();
        let before_async = ca.auto_status();
        let job = started_auto(ca.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launcha));
        assert_eq!(
            ca.evaluate_auto(10, Some(&sample_pct(10, 90)), &mut launcha),
            AutoEvaluation::Deferred { active_id: job.id }
        );
        assert!(ca.auto_reeval_pending());
        let completion = ca
            .complete(
                JobOutcome::not_started(job.id, StartFailure::LockBusy, 100),
                100,
                Some(&sample_pct(100, 90)),
                &mut launcha,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert!(completion.report.is_none());
        assert_eq!(completion.not_started, Some(StartFailure::LockBusy));
        assert_eq!(completion.attempt_outcome, None);
        assert_eq!(completion.auto, None);
        assert!(!ca.is_busy());
        assert!(!ca.auto_reeval_pending());
        assert_eq!(
            ca.auto_status(),
            before_async,
            "in_flight is cleared and no last_success/failure was recorded"
        );
        assert_eq!(loga.count(), 1, "no immediate re-decide after the busy outcome");
        let next = started_auto(ca.evaluate_auto(200, Some(&sample_pct(200, 90)), &mut launcha));
        assert_eq!(next.id, job.id + 1);
        assert_eq!(loga.count(), 2);
    }

    #[test]
    fn m8_thread_start_failure_is_a_completed_failed_attempt_for_auto_and_manual() {
        // Auto: decide Start, launcher returns ThreadStart. The attempt is
        // completed as Failure at the request time: in_flight is gone and the
        // backoff applies from t=0.
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::failing(StartFailure::ThreadStart);
        let mut launch = log.closure();
        let triggers = Triggers {
            interval: false,
            threshold: true,
        };
        assert_eq!(
            c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch),
            AutoEvaluation::StartFailed {
                triggers,
                reason: StartFailure::ThreadStart
            }
        );
        assert!(!c.is_busy());
        let status = c.auto_status();
        assert!(!status.in_flight);
        assert_eq!(status.consecutive_failures, 1);
        let attempt = status.last_attempt.expect("a completed attempt exists");
        assert_eq!(attempt.started_at_ms, 0);
        assert_eq!(attempt.finished_at_ms, Some(0));
        assert_eq!(attempt.outcome, Some(AttemptOutcome::Failure));
        assert_eq!(attempt.triggers, triggers);
        assert_eq!(c.scheduler().last_success_ms(), None);
        assert!(!c.auto_reeval_pending());

        // 1 s min_pause after the failed attempt.
        assert_eq!(
            c.evaluate_auto(999, Some(&sample_pct(999, 90)), &mut launch),
            AutoEvaluation::Throttled {
                triggers,
                wait_remaining_ms: 1
            }
        );
        // The launcher works next time: one new id, normal success.
        log.set_failure(None);
        let next = started_auto(c.evaluate_auto(1_000, Some(&sample_pct(1_000, 90)), &mut launch));
        assert_eq!(next.id, 2);
        c.complete(
            JobOutcome::from_report(next.id, success_report(), 1_000),
            1_000,
            None,
            &mut launch,
        )
        .accepted()
        .expect("own outcome");
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        assert_eq!(c.scheduler().last_success_ms(), Some(1_000));

        // Manual: the same reason only starts the shared min_pause; it is not
        // an automatic attempt record and does not grow auto backoff.
        let mut cm = Coordinator::new(threshold_policy());
        let logm = LaunchLog::failing(StartFailure::ThreadStart);
        let mut launchm = logm.closure();
        assert_eq!(
            cm.request_manual(0, &mut launchm),
            ManualRequestResult::StartFailed {
                reason: StartFailure::ThreadStart
            }
        );
        assert!(!cm.is_busy());
        let status = cm.auto_status();
        assert_eq!(status.last_attempt, None);
        assert_eq!(status.consecutive_failures, 0);
        assert_eq!(status.last_success_ms, None);
        assert!(!status.in_flight);
        assert_eq!(cm.scheduler().last_external_attempt_ms(), Some(0));
        assert_eq!(
            cm.evaluate_auto(500, Some(&sample_pct(500, 90)), &mut launchm),
            AutoEvaluation::Throttled {
                triggers,
                wait_remaining_ms: 500
            }
        );

        // NotElevated and Other take the same non-busy branch.
        for reason in [StartFailure::NotElevated, StartFailure::Other] {
            let mut cr = Coordinator::new(threshold_policy());
            let logr = LaunchLog::failing(reason);
            let mut launchr = logr.closure();
            assert_eq!(
                cr.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launchr),
                AutoEvaluation::StartFailed { triggers, reason }
            );
            assert_eq!(cr.auto_status().consecutive_failures, 1);
            assert!(!cr.is_busy());
            assert!(!cr.scheduler().in_flight());
        }
    }

    #[test]
    fn m8_worker_not_started_with_other_reason_is_a_failed_attempt() {
        // Auto: job was active, the worker reports that it never executed
        // (e.g. a start error). A pending auto_reeval runs exactly one
        // decision, which is throttled by the fresh failure backoff.
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let job = started_auto(c.evaluate_auto(0, Some(&sample_pct(0, 90)), &mut launch));
        assert_eq!(
            c.evaluate_auto(10, Some(&sample_pct(10, 90)), &mut launch),
            AutoEvaluation::Deferred { active_id: job.id }
        );
        let completion = c
            .complete(
                JobOutcome::not_started(job.id, StartFailure::ThreadStart, 100),
                100,
                Some(&sample_pct(100, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert!(completion.report.is_none());
        assert_eq!(completion.not_started, Some(StartFailure::ThreadStart));
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Failure));
        assert_eq!(
            completion.auto,
            Some(AutoEvaluation::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1_000
            })
        );
        assert!(!c.is_busy());
        let status = c.auto_status();
        assert_eq!(status.consecutive_failures, 1);
        let attempt = status.last_attempt.as_ref().expect("completed attempt");
        assert_eq!(attempt.outcome, Some(AttemptOutcome::Failure));
        assert_eq!(attempt.finished_at_ms, Some(100));
        assert_eq!(log.count(), 1, "the failed job is not relaunched");
        let next = started_auto(c.evaluate_auto(1_100, Some(&sample_pct(1_100, 90)), &mut launch));
        assert_eq!(next.id, job.id + 1);

        // Manual: a non-busy not-started reason is a completed failed manual
        // attempt: min_pause is set, but no automatic attempt record/backoff.
        let mut cm = Coordinator::new(threshold_policy());
        let logm = LaunchLog::new();
        let mut launchm = logm.closure();
        let manual = started(cm.request_manual(0, &mut launchm));
        let completionm = cm
            .complete(
                JobOutcome::not_started(manual.id, StartFailure::NotElevated, 50),
                50,
                None,
                &mut launchm,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert!(completionm.report.is_none());
        assert_eq!(completionm.not_started, Some(StartFailure::NotElevated));
        assert_eq!(completionm.attempt_outcome, Some(AttemptOutcome::Failure));
        assert_eq!(completionm.auto, None);
        assert!(!cm.is_busy());
        let status = cm.auto_status();
        assert_eq!(status.last_attempt, None);
        assert_eq!(status.consecutive_failures, 0);
        assert_eq!(status.last_success_ms, None);
        assert_eq!(cm.scheduler().last_external_attempt_ms(), Some(50));
        assert_eq!(
            cm.evaluate_auto(1_049, Some(&sample_pct(1_049, 90)), &mut launchm),
            AutoEvaluation::Throttled {
                triggers: Triggers {
                    interval: false,
                    threshold: true
                },
                wait_remaining_ms: 1
            }
        );
    }

    #[test]
    fn observation_blocks_timer_and_deferred_starts_before_any_reservation() {
        let mut c = Coordinator::new(threshold_policy());
        let mut manual_only = |job: &ActiveJob| {
            assert!(job.source.is_manual(), "observation leaked a cleanup");
            Ok(())
        };
        let high = sample_pct(10, 95);
        let manual = started(c.request_manual(0, &mut manual_only));
        assert!(matches!(c.evaluate_auto(10, Some(&high), &mut manual_only), AutoEvaluation::Deferred { .. }));
        c.suspend_auto(true);
        assert!(!c.auto_reeval_pending());
        let before = c.auto_status();
        for at in [11, 12, 14] {
            assert_eq!(c.evaluate_auto(at, Some(&high), &mut manual_only), AutoEvaluation::Idle);
            assert!(!c.auto_reeval_pending());
            assert_eq!(c.auto_status(), before);
        }
        let result = c.complete(JobOutcome::from_report(manual.id, success_report(), 20),
            2_000, Some(&high), &mut manual_only);
        assert!(result.accepted().unwrap().auto.is_none());
        // The real manual completion is preserved. No automatic history was fabricated.
        let after = c.auto_status();
        assert_eq!(c.scheduler().last_success_ms(), Some(20));
        assert!(c.scheduler().last_attempt().is_none());
        assert_eq!(c.evaluate_auto(2_000, Some(&high), &mut manual_only), AutoEvaluation::Idle);
        assert_eq!(c.auto_status(), after);
        c.suspend_auto(false);
        assert_eq!(c.auto_status(), after);
        assert_eq!(c.evaluate_auto(8_000, Some(&high), &mut manual_only), AutoEvaluation::Idle);
        assert!(matches!(c.evaluate_auto(8_001, Some(&sample_pct(8_001, 95)), &mut |_| Ok(())),
            AutoEvaluation::Started { .. }));
    }

    #[test]
    fn session_interlock_survives_policy_edits_and_an_empty_interval_history() {
        let mut c = Coordinator::new(AutoPolicy::default());
        c.suspend_auto(true);
        c.set_policy(policy());
        let before = c.auto_status();
        for at in [0, 60_000, 10_000_000] {
            let result = c.evaluate_auto(at, None, &mut |_| panic!("unexpected launch"));
            assert_eq!(result, AutoEvaluation::Idle);
            assert_eq!(c.auto_status(), before);
        }
        assert!(!c.is_busy() && !c.auto_reeval_pending());
        assert!(matches!(c.request_manual(10_000_001, &mut |_| Ok(())), ManualRequestResult::Started { .. }));
    }

    #[test]
    fn m6_manual_acceptance_with_pending_reeval_runs_one_decide() {
        let mut c = Coordinator::new(threshold_policy());
        let log = LaunchLog::new();
        let mut launch = log.closure();
        let manual = started(c.request_manual(0, &mut launch));
        assert_eq!(
            c.evaluate_auto(10, Some(&sample_pct(10, 90)), &mut launch),
            AutoEvaluation::Deferred {
                active_id: manual.id
            }
        );
        assert!(c.auto_reeval_pending());

        // Manual success finish 0, accepted at UI time 2_000 with a fresh high
        // sample: last_success=0, the 1 s manual pause has elapsed by 2_000,
        // threshold holds → the single follow-up decide starts an auto job.
        let completion = c
            .complete(
                JobOutcome::from_report(manual.id, success_report(), 0),
                2_000,
                Some(&sample_pct(2_000, 90)),
                &mut launch,
            )
            .accepted()
            .expect("own outcome")
            .clone();
        assert_eq!(completion.attempt_outcome, Some(AttemptOutcome::Success));
        assert_eq!(c.scheduler().last_success_ms(), Some(0));
        assert_eq!(c.scheduler().consecutive_failures(), 0);
        let auto = match completion.auto {
            Some(AutoEvaluation::Started { job }) => job,
            other => panic!("expected one started auto job, got {other:?}"),
        };
        assert_eq!(auto.id, manual.id + 1);
        assert_eq!(auto.source, JobSource::Auto);
        assert_eq!(auto.started_ms, 2_000);
        assert_eq!(
            auto.triggers,
            Triggers {
                interval: false,
                threshold: true
            }
        );
        assert_eq!(c.active_id(), Some(auto.id));
        assert_eq!(log.ids(), vec![manual.id, auto.id]);
        assert!(!c.auto_reeval_pending());
    }

    #[test]
    fn seeded_coordinator_restores_last_success_for_the_interval_trigger() {
        // Same instant: 100_000 monotonic ms, wall 1_000_000 s, saved 999_995 s
        // → saved success 5 s ago → monotonic seed 95_000.
        let mut c = Coordinator::with_last_success_from_unix_secs(
            policy(),
            100_000,
            1_000_000,
            Some(999_995),
        );
        assert_eq!(c.scheduler().last_success_ms(), Some(95_000));
        assert_eq!(c.auto_status().last_attempt, None);

        let log = LaunchLog::new();
        let mut launch = log.closure();
        // interval 10 s from 95_000 → due at 105_000; a low sample adds no
        // threshold. min_pause is irrelevant: there was no previous attempt.
        assert_eq!(
            c.evaluate_auto(104_999, Some(&sample_pct(104_999, 50)), &mut launch),
            AutoEvaluation::Idle
        );
        let job = started_auto(c.evaluate_auto(105_000, Some(&sample_pct(105_000, 50)), &mut launch));
        assert_eq!(
            job.triggers,
            Triggers {
                interval: true,
                threshold: false
            }
        );

        // A future/garbage statistic yields no history (interval due at once).
        let fresh = Coordinator::with_last_success_from_unix_secs(
            policy(),
            100_000,
            1_000_000,
            Some(1_000_001),
        );
        assert_eq!(fresh.scheduler().last_success_ms(), None);
    }
}
