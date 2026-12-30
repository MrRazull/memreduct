//! G2 adaptive single-timer policy: pure scheduling for one one-shot
//! `TIMER_SCHED` (see `reports/g2-ui-design.md`, section 3).
//!
//! This module has no Win32 calls, never reads a clock, never touches the file
//! system and never starts cleanup. The host passes [`MonoMillis`] (for example
//! `GetTickCount64`) and owns `SetTimer`/`KillTimer`, the `WM_TIMER` id check,
//! snapshots, the G1 scheduler and every side effect. Everything here is
//! deterministic arithmetic on monotonic deadlines.
//!
//! # Mode table
//!
//! | Mode | Base period | Heavy snapshot | Auto decision |
//! |------|-------------|----------------|---------------|
//! | [`TimerMode::WindowVisible`] | 1000 ms | every 2nd tick (2 s) | every tick |
//! | [`TimerMode::TrayAutoOn`] | 1000 ms | every 5th tick (5 s) | every tick |
//! | [`TimerMode::TrayAutoOff`] | 2000 ms | every 2nd tick (4 s) | never |
//!
//! Every periodic tick asks for exactly one snapshot. A [`SnapshotKind::Heavy`]
//! cycle already includes the physical (light) reading: the host must not make
//! a second physical request on the same tick. [`SnapshotKind::Light`] is the
//! physical reading only.
//!
//! # Ticks, deadlines and coalescing
//!
//! A **tick** here is a base-period monitoring cycle. `next_base_due_ms` is an
//! absolute monotonic deadline; early wakeups for an auto or Shell deadline do
//! not move it, so they neither postpone nor multiply base ticks. A late tick
//! (sleep, a blocked UI thread, a stale `WM_TIMER`) is coalesced: the next
//! schedule is anchored at `now + base_period`, never at `previous_due + period`,
//! so missed ticks are not replayed and `on_timer` at the same timestamp cannot
//! yield a second cycle. If the host arms a wakeup with [`AdaptiveTimer::next_delay_ms`],
//! the result is always in `[MIN_TIMER_DELAY_MS, MAX_TIMER_DELAY_MS]`
//! (50 ms .. `0x7FFF_FFFF`, Win32 `USER_TIMER_MAXIMUM`); an overdue deadline
//! yields 50 ms, never 0 ms. The upper bound is `USER_TIMER_MAXIMUM`, not
//! `UINT_MAX`: `SetTimer` interprets values above `0x7FFF_FFFF` as 1 ms, so
//! the policy must never hand one to Win32. The host must handle due work
//! before computing the next delay and drop deadlines that have already been
//! handled; otherwise a stale deadline causes polling every 50 ms (still not a
//! zero-delay spin).
//!
//! `on_timer` returning `None` means "this wakeup is not a periodic tick": it
//! was an early auto/backoff/Shell deadline or a stale message. The host still
//! evaluates due work (auto decision, Shell retry) according to its own state,
//! but takes no monitoring snapshot and does not change the tick counters.
//!
//! # Out-of-band full cycles (`on_start`, `on_window_shown`, `on_resume`, `on_taskbar_created`)
//!
//! Start, a shown window and resume need one out-of-band **light+heavy** cycle
//! immediately, without waiting for the base period and without replaying
//! missed ticks. These methods only queue that cycle; the next
//! [`AdaptiveTimer::on_timer`] call delivers it with [`SnapshotKind::Heavy`],
//! regardless of whether the base deadline has been reached. Repeated requests
//! before delivery coalesce into one cycle. The cycle re-anchors the base
//! deadline at `now + base_period` and does not increment the periodic tick
//! counters.
//!
//! `on_taskbar_created` is special per the design: it requests the same heavy
//! snapshot (and resets no G1 state) but **must not** run an auto decision, and
//! it does not reset or re-anchor the periodic cadence while the base deadline
//! is still in the future. An overdue base tick that is absorbed by any forced
//! cycle is coalesced and not replayed. If a `TaskbarCreated` refresh coalesces
//! with a resume/show/start request, the auto-capable reason wins and the one
//! delivered cycle may run a single auto decision.
//!
//! # Auto deadlines
//!
//! [`TimerDeadlines`] carries absolute monotonic deadlines supplied by the host:
//! the next interval deadline, the min-pause/backoff expiry derived from the G1
//! [`AutoPolicy`]/[`AutoStatus`], and the next failed-Shell-notification retry.
//! [`TimerDeadlines::from_auto_status`] (or [`TimerDeadlines::from_scheduler`])
//! computes the first two from G1 state; the Shell retry deadline belongs to the
//! host because the retry schedule is not part of the G1 scheduler. Deadlines
//! already at or before `now` are omitted by that helper (the current/next base
//! cycle evaluates already-due work).
//!
//! # Host contract (summary)
//!
//! 1. Construct with [`AdaptiveTimer::new`] and call [`AdaptiveTimer::on_start`]
//!    once. Call `on_window_shown`/`on_resume` on the corresponding events,
//!    `on_taskbar_created` from the `TaskbarCreated` message, and
//!    [`AdaptiveTimer::set_mode`] when visibility or the auto toggle changes.
//! 2. On `TIMER_SCHED` (after the FFI layer has checked the timer id), call
//!    [`AdaptiveTimer::on_timer(now)`](AdaptiveTimer::on_timer). On `Some(cycle)`
//!    take the requested snapshot. If auto is armed (elevated, triggers enabled,
//!    no active job), call the G1 `decide` on every timer wake — but not for a
//!    cycle whose `auto_decision` is `false` (in particular `TaskbarCreated`,
//!    or any cycle in [`TimerMode::TrayAutoOff`]). The flag is a permission, not
//!    a command: the host still checks elevation, triggers, an active job and
//!    the fresh sample.
//! 3. Recompute [`TimerDeadlines`] from current state and arm one one-shot timer
//!    with [`AdaptiveTimer::next_delay_ms`] passed straight to `SetTimer`.
//!    A `SetTimer` failure is logged once and is not retried in a loop; the
//!    next external event reschedules (FFI/host responsibility).
//! 4. `KillTimer` on window destruction/exit is likewise outside this module.

use crate::status::{AutoPolicy, AutoScheduler, AutoStatus, MonoMillis};

/// Lower bound of the value passed to `SetTimer`, milliseconds.
///
/// It prevents a zero-delay spin when a deadline is already overdue.
pub const MIN_TIMER_DELAY_MS: u32 = 50;
/// Upper bound of the value passed to `SetTimer`, milliseconds
/// (`USER_TIMER_MAXIMUM`, `0x7FFF_FFFF`).
///
/// This is deliberately not `u32::MAX`: Win32 `SetTimer` treats values above
/// `USER_TIMER_MAXIMUM` as 1 ms, which would turn a long delay into a busy
/// timer. QA O-1.
pub const MAX_TIMER_DELAY_MS: u32 = 0x7FFF_FFFF;

/// Base `WM_TIMER` period while the window is visible, milliseconds.
pub const WINDOW_VISIBLE_BASE_PERIOD_MS: u32 = 1_000;
/// Base `WM_TIMER` period in the tray with at least one auto trigger enabled.
pub const TRAY_AUTO_ON_BASE_PERIOD_MS: u32 = 1_000;
/// Base `WM_TIMER` period in the tray with auto disabled.
pub const TRAY_AUTO_OFF_BASE_PERIOD_MS: u32 = 2_000;

/// Heavy snapshot frequency while the window is visible: every 2nd tick (2 s).
pub const WINDOW_VISIBLE_HEAVY_EVERY_TICKS: u32 = 2;
/// Heavy snapshot frequency in the tray with auto enabled: every 5th tick (5 s).
pub const TRAY_AUTO_ON_HEAVY_EVERY_TICKS: u32 = 5;
/// Heavy snapshot frequency in the tray with auto disabled: every 2nd tick (4 s).
pub const TRAY_AUTO_OFF_HEAVY_EVERY_TICKS: u32 = 2;

/// The three monitoring states from the design table.
///
/// The mode is supplied by the host; this module never derives it from
/// visibility or `AutoPolicy` flags. When auto triggers are configured but no
/// trigger is enabled, the host should use [`TimerMode::TrayAutoOff`] (no auto
/// decision is due), not [`TimerMode::TrayAutoOn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerMode {
    /// The main window is visible (1000 ms base period, heavy every 2nd tick).
    WindowVisible,
    /// Window hidden in the tray and at least one auto trigger is enabled
    /// (1000 ms base period, heavy every 5th tick).
    TrayAutoOn,
    /// Window hidden in the tray and auto is disabled (2000 ms base period,
    /// heavy every 2nd tick, no auto decision).
    TrayAutoOff,
}

impl TimerMode {
    /// All modes, for table-driven tests and diagnostics.
    pub const ALL: [TimerMode; 3] = [
        TimerMode::WindowVisible,
        TimerMode::TrayAutoOn,
        TimerMode::TrayAutoOff,
    ];

    /// Base period between periodic ticks, milliseconds.
    pub const fn base_period_ms(self) -> u32 {
        match self {
            TimerMode::WindowVisible => WINDOW_VISIBLE_BASE_PERIOD_MS,
            TimerMode::TrayAutoOn => TRAY_AUTO_ON_BASE_PERIOD_MS,
            TimerMode::TrayAutoOff => TRAY_AUTO_OFF_BASE_PERIOD_MS,
        }
    }

    /// Number of periodic ticks in the heavy-snapshot cycle (2, 5 or 2).
    pub const fn heavy_every_ticks(self) -> u32 {
        match self {
            TimerMode::WindowVisible => WINDOW_VISIBLE_HEAVY_EVERY_TICKS,
            TimerMode::TrayAutoOn => TRAY_AUTO_ON_HEAVY_EVERY_TICKS,
            TimerMode::TrayAutoOff => TRAY_AUTO_OFF_HEAVY_EVERY_TICKS,
        }
    }

    /// Whether the mode permits evaluating the G1 auto scheduler on a tick.
    ///
    /// `true` only means "eligible by mode"; elevation, enabled triggers, a
    /// fresh valid sample and no active job are checked by the host.
    pub const fn allows_auto_decision(self) -> bool {
        !matches!(self, TimerMode::TrayAutoOff)
    }
}

/// Snapshot requested by one timer cycle.
///
/// `Heavy` is a superset of `Light`: it already contains the physical reading
/// plus pagefile and system cache. There is no separate `Light` request on a
/// heavy cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotKind {
    /// Physical memory only.
    Light,
    /// Physical memory + pagefile + system cache (one combined snapshot).
    Heavy,
}

/// Out-of-band event that requests one full (light+heavy) refresh cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshReason {
    /// Process start: the first full snapshot, if auto is eligible.
    Start,
    /// The main window was shown.
    WindowShown,
    /// `PBT_APMRESUMEAUTOMATIC`: coalesce missed ticks into one full cycle.
    Resume,
    /// Explorer's `TaskbarCreated`: refresh tray icon/tooltip data without an
    /// auto decision and without resetting or re-anchoring periodic cadence.
    TaskbarCreated,
}

impl RefreshReason {
    /// Start/show/resume may evaluate auto; `TaskbarCreated` must not.
    pub const fn allows_auto_decision(self) -> bool {
        !matches!(self, RefreshReason::TaskbarCreated)
    }

    /// Whether the delivered cycle starts a new base-period countdown from its
    /// delivery time. `TaskbarCreated` keeps the future base deadline (and its
    /// tick counters) intact.
    pub const fn reanchors_base_period(self) -> bool {
        !matches!(self, RefreshReason::TaskbarCreated)
    }
}

/// What produced a delivered timer cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleKind {
    /// A base-period monitoring tick, numbered from 1 since construction or the
    /// last mode change.
    Periodic {
        /// 1-based periodic tick number.
        tick: u64,
    },
    /// An out-of-band full cycle, delivered once per coalesced request set.
    Refresh {
        /// Dominant coalesced reason: the first auto-capable request, or
        /// `TaskbarCreated` if only TaskbarCreated requests were queued.
        reason: RefreshReason,
    },
}

/// One cycle delivered by [`AdaptiveTimer::on_timer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerCycle {
    /// Monotonic time supplied to `on_timer` when the cycle was delivered.
    pub at_ms: MonoMillis,
    /// Mode that was active for this cycle.
    pub mode: TimerMode,
    /// Periodic tick or out-of-band refresh.
    pub kind: CycleKind,
    /// Snapshot to take for this cycle (exactly one; `Heavy` includes light).
    pub snapshot: SnapshotKind,
    /// Whether this cycle permits an auto decision. `false` for every cycle in
    /// [`TimerMode::TrayAutoOff`] and for `TaskbarCreated`. The host still
    /// checks elevation, triggers, an active job and sample freshness.
    pub auto_decision: bool,
}

/// Absolute monotonic deadlines that may wake the timer earlier than its base
/// period. `None` means "no such deadline". All values use the same
/// [`MonoMillis`] clock as the timer.
///
/// Deadlines at or before `now` are not filtered by
/// [`AdaptiveTimer::next_delay_ms`] (they clamp to the 50 ms lower bound); the
/// host must handle them and clear/advance them before arming the next wakeup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimerDeadlines {
    /// Absolute time when the interval trigger becomes due (G1
    /// `last_success + interval_ms`), if it is in the future and enabled.
    pub next_interval_deadline_ms: Option<MonoMillis>,
    /// Absolute time when the post-attempt min-pause/failure backoff expires
    /// (G1 `finished_at + retry_delay_ms(consecutive_failures)`), if future.
    pub next_backoff_expiry_ms: Option<MonoMillis>,
    /// Absolute time of the next failed `Shell_NotifyIconW` retry (1/2/5 s,
    /// then every 30 s). Owned by the Shell/icon layer, not by G1.
    pub next_shell_retry_ms: Option<MonoMillis>,
}

impl TimerDeadlines {
    /// Derive auto deadlines from G1 scheduler state.
    ///
    /// Only future deadlines (`> now_ms`) are returned. An interval that is
    /// already due, or a pause/backoff that has already expired, needs no
    /// earlier wakeup: the current/next base cycle or an immediate `decide`
    /// handles it. Nothing is returned while an attempt is in flight or when
    /// both auto triggers are disabled.
    ///
    /// This helper does not check elevation, an active application job or
    /// sample freshness: those are host conditions for calling `decide`.
    /// `next_shell_retry_ms` is always `None` here; the host merges it in.
    pub fn from_auto_status(
        now_ms: MonoMillis,
        policy: &AutoPolicy,
        status: &AutoStatus,
    ) -> Self {
        let mut deadlines = Self::default();
        if status.in_flight || !(policy.interval_enabled || policy.threshold_enabled) {
            return deadlines;
        }

        if policy.interval_enabled {
            if let Some(last_success_ms) = status.last_success_ms {
                let due_ms = last_success_ms.saturating_add(policy.interval_ms);
                if due_ms > now_ms {
                    deadlines.next_interval_deadline_ms = Some(due_ms);
                }
            }
        }

        if let Some(attempt) = &status.last_attempt {
            if let Some(finished_at_ms) = attempt.finished_at_ms {
                let expiry_ms = finished_at_ms
                    .saturating_add(policy.retry_delay_ms(status.consecutive_failures));
                if expiry_ms > now_ms {
                    deadlines.next_backoff_expiry_ms = Some(expiry_ms);
                }
            }
        }

        deadlines
    }

    /// Read interval and cooldown deadlines from the scheduler, including
    /// external attempts and history restored before the first live attempt.
    pub fn from_scheduler(now_ms: MonoMillis, scheduler: &AutoScheduler) -> Self {
        let policy = scheduler.policy();
        if scheduler.in_flight() || !(policy.interval_enabled || policy.threshold_enabled) {
            return Self::default();
        }

        let future = |remaining| {
            let deadline = now_ms.saturating_add(remaining);
            (deadline > now_ms).then_some(deadline)
        };
        Self {
            next_interval_deadline_ms: scheduler.interval_remaining_ms(now_ms).and_then(future),
            next_backoff_expiry_ms: future(scheduler.pause_remaining_ms(now_ms)),
            next_shell_retry_ms: None,
        }
    }
}

/// Clamp a raw millisecond delay to the legal `SetTimer` interval.
///
/// `raw_ms < 50` (including 0 and overdue deadlines) becomes 50;
/// `raw_ms > 0x7FFF_FFFF` becomes `0x7FFF_FFFF` (`USER_TIMER_MAXIMUM`);
/// values in between are unchanged. The upper bound is stricter than
/// `UINT_MAX` because `SetTimer` treats values above `USER_TIMER_MAXIMUM`
/// as 1 ms.
pub fn clamp_set_timer_delay_ms(raw_ms: u64) -> u32 {
    if raw_ms < u64::from(MIN_TIMER_DELAY_MS) {
        MIN_TIMER_DELAY_MS
    } else if raw_ms > u64::from(MAX_TIMER_DELAY_MS) {
        MAX_TIMER_DELAY_MS
    } else {
        raw_ms as u32
    }
}

/// Choose the dominant coalesced refresh reason.
fn merge_refresh_reason(previous: Option<RefreshReason>, next: RefreshReason) -> RefreshReason {
    match previous {
        // Keep the first auto-capable reason; it also dominates TaskbarCreated.
        Some(previous) if previous.allows_auto_decision() => previous,
        Some(previous) if !next.allows_auto_decision() => previous,
        _ => next,
    }
}

/// Pure state machine for the single adaptive `TIMER_SCHED` timer.
///
/// The host feeds monotonic timestamps and performs the returned work. See the
/// module documentation for the contract and the mode table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveTimer {
    mode: TimerMode,
    /// Number of periodic ticks since construction or the last mode change.
    /// Out-of-band refresh cycles do not increment it. Saturates at `u64::MAX`.
    periodic_ticks: u64,
    /// Position in the heavy-snapshot cycle: 0 right after a heavy cycle,
    /// 1..every-1 after the following light ticks. Bounded by `every` (2 or 5),
    /// so it never overflows.
    heavy_phase: u32,
    /// Absolute monotonic deadline of the next periodic tick.
    next_base_due_ms: MonoMillis,
    /// Coalesced out-of-band refresh not yet delivered to the host.
    pending_refresh: Option<RefreshReason>,
}

impl AdaptiveTimer {
    /// Create a timer whose first periodic tick is due at `now_ms + base period`.
    ///
    /// This does not queue an out-of-band snapshot. Call [`AdaptiveTimer::on_start`]
    /// once at process start to get the initial full light+heavy cycle; the
    /// first base-period tick still happens at `now_ms + base period`.
    pub fn new(mode: TimerMode, now_ms: MonoMillis) -> Self {
        Self {
            mode,
            periodic_ticks: 0,
            heavy_phase: 0,
            next_base_due_ms: now_ms.saturating_add(u64::from(mode.base_period_ms())),
            pending_refresh: None,
        }
    }

    /// The active mode.
    pub fn mode(&self) -> TimerMode {
        self.mode
    }

    /// Number of periodic ticks since construction or the last mode change.
    pub fn periodic_ticks(&self) -> u64 {
        self.periodic_ticks
    }

    /// Absolute monotonic deadline of the next periodic tick.
    pub fn next_base_due_ms(&self) -> MonoMillis {
        self.next_base_due_ms
    }

    /// The queued (not yet delivered) refresh reason, if any.
    pub fn pending_refresh(&self) -> Option<RefreshReason> {
        self.pending_refresh
    }

    /// Change mode. Returns `true` when the mode actually changed.
    ///
    /// A real change resets the periodic tick counter/heavy phase and anchors
    /// the next base tick at `now_ms + new base period`; the old cadence must
    /// not leak into the new mode. A queued refresh is kept and delivered under
    /// the new mode (so its `auto_decision` follows the new mode). Changing to
    /// the same mode is a no-op and does not move the deadline or counters.
    ///
    /// Showing the window should be paired with [`AdaptiveTimer::on_window_shown`]
    /// to schedule the immediate full snapshot; toggling auto in the tray does
    /// not require it (the next base tick follows within 1 s or 2 s).
    #[must_use]
    pub fn set_mode(&mut self, mode: TimerMode, now_ms: MonoMillis) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.periodic_ticks = 0;
        self.heavy_phase = 0;
        self.next_base_due_ms = now_ms.saturating_add(u64::from(mode.base_period_ms()));
        true
    }

    /// Queue one out-of-band refresh cycle. Multiple requests before delivery
    /// coalesce into one cycle; see [`RefreshReason`] for the merge rules.
    ///
    /// Delivery happens on the next [`AdaptiveTimer::on_timer`] call, which
    /// returns a `Refresh` cycle regardless of the base deadline. An already
    /// pending refresh means [`AdaptiveTimer::next_delay_ms`] returns 50 ms
    /// (the lower clamp) so the host wakes promptly.
    pub fn request_refresh(&mut self, reason: RefreshReason) {
        self.pending_refresh = Some(merge_refresh_reason(self.pending_refresh, reason));
    }

    /// Queue the initial full light+heavy cycle (process start).
    pub fn on_start(&mut self) {
        self.request_refresh(RefreshReason::Start);
    }

    /// Queue one full light+heavy cycle after the main window is shown.
    pub fn on_window_shown(&mut self) {
        self.request_refresh(RefreshReason::WindowShown);
    }

    /// Queue one full light+heavy cycle after resume from sleep.
    ///
    /// Pending resume requests coalesce into one out-of-band cycle. Ticks
    /// missed during sleep are not replayed.
    pub fn on_resume(&mut self) {
        self.request_refresh(RefreshReason::Resume);
    }

    /// Queue one forced heavy snapshot for Explorer's `TaskbarCreated`.
    ///
    /// Does not request an auto decision and does not reset/re-anchor the base
    /// cadence. Coalesces with other pending refresh requests.
    pub fn on_taskbar_created(&mut self) {
        self.request_refresh(RefreshReason::TaskbarCreated);
    }

    /// Showing the window because the tray is unavailable is part of tray
    /// recovery. Keep the visible cadence without adding a WindowShown auto
    /// decision, even if the failed ADD came from the refresh itself.
    pub fn on_tray_fallback_shown(&mut self, now_ms: MonoMillis) {
        if self.set_mode(TimerMode::WindowVisible, now_ms) {
            self.on_taskbar_created();
        }
    }

    /// Deliver the next due cycle at `now_ms`, or `None` if nothing is due yet.
    ///
    /// * A pending refresh is delivered first as [`SnapshotKind::Heavy`] with
    ///   [`CycleKind::Refresh`], even before the base deadline. It does not
    ///   increment [`AdaptiveTimer::periodic_ticks`]. A refresh that re-anchors
    ///   the base period (or any forced cycle whose base deadline is already
    ///   overdue) sets the next base deadline to `now_ms + base period`; a
    ///   `TaskbarCreated` refresh with a future base deadline leaves it intact.
    /// * Otherwise, if `now_ms >= next_base_due_ms`, one periodic tick is
    ///   delivered: the tick counters advance, the snapshot is Heavy on every
    ///   2nd/5th/2nd tick, and the next base deadline is re-anchored at
    ///   `now_ms + base period` (coalescing all overdue ticks into this one).
    /// * Otherwise `None`.
    ///
    /// Calling this twice at the same `now_ms` yields at most one periodic
    /// cycle; a delivered refresh is likewise cleared. Early/deadline wakeups
    /// (`None`) do not advance tick counters or move the base deadline.
    #[must_use]
    pub fn on_timer(&mut self, now_ms: MonoMillis) -> Option<TimerCycle> {
        let base_period_ms = u64::from(self.mode.base_period_ms());

        if let Some(reason) = self.pending_refresh.take() {
            if reason.reanchors_base_period() || now_ms >= self.next_base_due_ms {
                self.next_base_due_ms = now_ms.saturating_add(base_period_ms);
            }
            return Some(TimerCycle {
                at_ms: now_ms,
                mode: self.mode,
                kind: CycleKind::Refresh { reason },
                snapshot: SnapshotKind::Heavy,
                auto_decision: reason.allows_auto_decision() && self.mode.allows_auto_decision(),
            });
        }

        if now_ms < self.next_base_due_ms {
            return None;
        }

        self.periodic_ticks = self.periodic_ticks.saturating_add(1);
        self.next_base_due_ms = now_ms.saturating_add(base_period_ms);

        let every = self.mode.heavy_every_ticks();
        self.heavy_phase = self.heavy_phase.saturating_add(1);
        let heavy = self.heavy_phase >= every;
        if heavy {
            self.heavy_phase = 0;
        }

        Some(TimerCycle {
            at_ms: now_ms,
            mode: self.mode,
            kind: CycleKind::Periodic {
                tick: self.periodic_ticks,
            },
            snapshot: if heavy {
                SnapshotKind::Heavy
            } else {
                SnapshotKind::Light
            },
            auto_decision: self.mode.allows_auto_decision(),
        })
    }

    /// Milliseconds until the next event for `SetTimer`, clamped to
    /// `[MIN_TIMER_DELAY_MS, MAX_TIMER_DELAY_MS]`.
    ///
    /// The candidates are the remaining time to the next periodic tick (the
    /// absolute `next_base_due_ms`, not a fresh full period, so early deadline
    /// wakeups do not postpone the base cadence), every `Some` deadline in
    /// `deadlines`, and an immediate wakeup (0, then clamped to 50 ms) while a
    /// refresh is pending. Already overdue candidates yield the 50 ms floor,
    /// never 0 ms.
    ///
    /// The caller must handle due work (and drop handled deadlines) before
    /// calling this; see the module contract.
    #[must_use]
    pub fn next_delay_ms(&self, now_ms: MonoMillis, deadlines: TimerDeadlines) -> u32 {
        let mut remaining_ms = if self.pending_refresh.is_some() {
            0
        } else {
            self.next_base_due_ms.saturating_sub(now_ms)
        };

        for deadline_ms in [
            deadlines.next_interval_deadline_ms,
            deadlines.next_backoff_expiry_ms,
            deadlines.next_shell_retry_ms,
        ]
        .into_iter()
        .flatten()
        {
            remaining_ms = remaining_ms.min(deadline_ms.saturating_sub(now_ms));
        }

        clamp_set_timer_delay_ms(remaining_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{AttemptOutcome, AttemptRecord, AutoDecision, Triggers};

    fn assert_periodic(
        cycle: TimerCycle,
        at_ms: MonoMillis,
        mode: TimerMode,
        tick: u64,
        heavy: bool,
    ) {
        assert_eq!(cycle.at_ms, at_ms);
        assert_eq!(cycle.mode, mode);
        assert_eq!(cycle.kind, CycleKind::Periodic { tick });
        assert_eq!(
            cycle.snapshot,
            if heavy {
                SnapshotKind::Heavy
            } else {
                SnapshotKind::Light
            }
        );
        assert_eq!(cycle.auto_decision, mode.allows_auto_decision());
    }

    fn assert_refresh(
        cycle: TimerCycle,
        at_ms: MonoMillis,
        mode: TimerMode,
        reason: RefreshReason,
        auto_decision: bool,
    ) {
        assert_eq!(cycle.at_ms, at_ms);
        assert_eq!(cycle.mode, mode);
        assert_eq!(cycle.kind, CycleKind::Refresh { reason });
        assert_eq!(cycle.snapshot, SnapshotKind::Heavy);
        assert_eq!(cycle.auto_decision, auto_decision);
    }

    #[test]
    fn mode_table_matches_design() {
        assert_eq!(MIN_TIMER_DELAY_MS, 50);
        assert_eq!(MAX_TIMER_DELAY_MS, 0x7FFF_FFFF);
        assert!(MAX_TIMER_DELAY_MS < u32::MAX);

        assert_eq!(TimerMode::WindowVisible.base_period_ms(), 1_000);
        assert_eq!(TimerMode::TrayAutoOn.base_period_ms(), 1_000);
        assert_eq!(TimerMode::TrayAutoOff.base_period_ms(), 2_000);

        assert_eq!(TimerMode::WindowVisible.heavy_every_ticks(), 2);
        assert_eq!(TimerMode::TrayAutoOn.heavy_every_ticks(), 5);
        assert_eq!(TimerMode::TrayAutoOff.heavy_every_ticks(), 2);

        assert!(TimerMode::WindowVisible.allows_auto_decision());
        assert!(TimerMode::TrayAutoOn.allows_auto_decision());
        assert!(!TimerMode::TrayAutoOff.allows_auto_decision());

        // Effective heavy period in the table: 2 s / 5 s / 4 s.
        assert_eq!(
            WINDOW_VISIBLE_BASE_PERIOD_MS * WINDOW_VISIBLE_HEAVY_EVERY_TICKS,
            2_000
        );
        assert_eq!(
            TRAY_AUTO_ON_BASE_PERIOD_MS * TRAY_AUTO_ON_HEAVY_EVERY_TICKS,
            5_000
        );
        assert_eq!(
            TRAY_AUTO_OFF_BASE_PERIOD_MS * TRAY_AUTO_OFF_HEAVY_EVERY_TICKS,
            4_000
        );

        assert_eq!(TimerMode::ALL.len(), 3);
        assert_ne!(TimerMode::ALL[0], TimerMode::ALL[1]);
        assert_ne!(TimerMode::ALL[1], TimerMode::ALL[2]);
        assert_ne!(TimerMode::ALL[0], TimerMode::ALL[2]);
    }

    #[test]
    fn visible_window_cadence_is_heavy_every_second_tick() {
        let mode = TimerMode::WindowVisible;
        let mut timer = AdaptiveTimer::new(mode, 0);

        for tick in 1..=10u64 {
            let at_ms = tick * 1_000;
            let cycle = timer.on_timer(at_ms).expect("periodic tick is due");
            assert_periodic(cycle, at_ms, mode, tick, tick % 2 == 0);
            assert_eq!(timer.periodic_ticks(), tick);
            assert_eq!(timer.next_base_due_ms(), at_ms + 1_000);
            assert_eq!(
                timer.next_delay_ms(at_ms, TimerDeadlines::default()),
                1_000
            );
        }
        assert_eq!(timer.on_timer(10_000), None);
    }

    #[test]
    fn tray_auto_on_cadence_is_heavy_every_fifth_tick() {
        let mode = TimerMode::TrayAutoOn;
        let mut timer = AdaptiveTimer::new(mode, 0);
        let mut heavy_ticks = Vec::new();

        for tick in 1..=10u64 {
            let at_ms = tick * 1_000;
            let cycle = timer.on_timer(at_ms).expect("periodic tick is due");
            assert_periodic(cycle, at_ms, mode, tick, tick % 5 == 0);
            if cycle.snapshot == SnapshotKind::Heavy {
                heavy_ticks.push(tick);
            }
            assert!(cycle.auto_decision);
            assert_eq!(timer.next_base_due_ms(), at_ms + 1_000);
        }

        assert_eq!(heavy_ticks, vec![5, 10]);
        assert_eq!(timer.periodic_ticks(), 10);
    }

    #[test]
    fn tray_auto_off_cadence_is_heavy_every_second_tick_and_never_decides() {
        let mode = TimerMode::TrayAutoOff;
        let mut timer = AdaptiveTimer::new(mode, 0);

        for tick in 1..=8u64 {
            let at_ms = tick * 2_000;
            let cycle = timer.on_timer(at_ms).expect("periodic tick is due");
            assert_periodic(cycle, at_ms, mode, tick, tick % 2 == 0);
            assert!(!cycle.auto_decision);
            assert_eq!(timer.next_base_due_ms(), at_ms + 2_000);
            assert_eq!(
                timer.next_delay_ms(at_ms, TimerDeadlines::default()),
                2_000
            );
        }
        assert_eq!(timer.periodic_ticks(), 8);
    }

    #[test]
    fn periodic_ticks_are_one_shot_and_overdue_time_is_coalesced() {
        let mut timer = AdaptiveTimer::new(TimerMode::WindowVisible, 0);

        assert_eq!(timer.on_timer(0), None, "not due before the base period");
        assert_eq!(timer.on_timer(999), None);

        let first = timer.on_timer(1_000).expect("first tick");
        assert_periodic(first, 1_000, TimerMode::WindowVisible, 1, false);
        assert_eq!(
            timer.on_timer(1_000),
            None,
            "the same timestamp cannot yield a second periodic cycle"
        );
        assert_eq!(timer.on_timer(1_500), None);
        assert_eq!(timer.on_timer(1_999), None);

        let second = timer.on_timer(2_000).expect("second tick");
        assert_periodic(second, 2_000, TimerMode::WindowVisible, 2, true);
        assert_eq!(timer.on_timer(2_000), None);

        // An hour-long sleep is one coalesced tick, not 3600 catch-up ticks.
        let late_ms = 3_600_000;
        let late = timer.on_timer(late_ms).expect("one coalesced tick");
        assert_periodic(late, late_ms, TimerMode::WindowVisible, 3, false);
        assert_eq!(timer.periodic_ticks(), 3);
        assert_eq!(timer.next_base_due_ms(), late_ms + 1_000);
        assert_eq!(
            timer.next_delay_ms(late_ms, TimerDeadlines::default()),
            1_000
        );
        assert_eq!(
            timer.next_delay_ms(late_ms + 999, TimerDeadlines::default()),
            MIN_TIMER_DELAY_MS,
            "1 ms remaining is raised to the SetTimer floor, not 0"
        );
        assert_eq!(timer.on_timer(late_ms), None);
    }

    #[test]
    fn resume_requests_coalesce_into_one_extra_full_cycle() {
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);

        timer.on_resume();
        timer.on_resume();
        timer.on_resume();
        assert_eq!(timer.pending_refresh(), Some(RefreshReason::Resume));
        assert_eq!(
            timer.next_delay_ms(60_000, TimerDeadlines::default()),
            MIN_TIMER_DELAY_MS,
            "a pending refresh wakes promptly at the lower clamp"
        );

        let cycle = timer.on_timer(60_000).expect("one out-of-band cycle");
        assert_refresh(
            cycle,
            60_000,
            TimerMode::TrayAutoOn,
            RefreshReason::Resume,
            true,
        );
        assert_eq!(timer.pending_refresh(), None);
        assert_eq!(
            timer.periodic_ticks(),
            0,
            "a resume refresh is not a periodic tick"
        );
        assert_eq!(
            timer.next_base_due_ms(),
            61_000,
            "base countdown is re-anchored when the cycle is delivered"
        );
        assert_eq!(timer.on_timer(60_000), None, "one request set, one cycle");
        assert_eq!(
            timer.next_delay_ms(60_000, TimerDeadlines::default()),
            1_000
        );

        // Sleep-missed ticks are not replayed: the next periodic tick is tick 1.
        let first = timer.on_timer(61_000).expect("first tick after resume");
        assert_periodic(first, 61_000, TimerMode::TrayAutoOn, 1, false);

        // A resume after the first cycle was delivered is a new cycle.
        timer.on_resume();
        let second = timer.on_timer(61_500).expect("new resume cycle");
        assert_refresh(
            second,
            61_500,
            TimerMode::TrayAutoOn,
            RefreshReason::Resume,
            true,
        );
        assert_eq!(timer.periodic_ticks(), 1);
        assert_eq!(timer.next_base_due_ms(), 62_500);
    }

    #[test]
    fn taskbar_fallback_shows_fresh_data_without_an_extra_auto_decision() {
        for mode in [TimerMode::TrayAutoOn, TimerMode::TrayAutoOff] {
            let mut timer = AdaptiveTimer::new(mode, 0);
            timer.on_taskbar_created();
            timer.on_tray_fallback_shown(100);
            timer.on_tray_fallback_shown(110);
            let refresh = timer.on_timer(150).unwrap();
            assert_eq!(refresh.mode, TimerMode::WindowVisible);
            assert_eq!(refresh.snapshot, SnapshotKind::Heavy);
            assert!(!refresh.auto_decision);
            timer.on_tray_fallback_shown(150);
            assert!(timer.on_timer(200).is_none());
            assert_eq!(timer.next_base_due_ms(), 1_100);
            assert!(timer.on_timer(1_100).unwrap().auto_decision);
        }
    }

    #[test]
    fn taskbar_fallback_does_not_cancel_or_replay_a_pending_resume() {
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
        timer.on_resume();
        timer.on_taskbar_created();
        timer.on_tray_fallback_shown(500);
        assert_eq!(timer.pending_refresh(), Some(RefreshReason::Resume));
        assert!(timer.on_timer(550).unwrap().auto_decision);
        assert!(timer.on_timer(550).is_none());
    }

    #[test]
    fn taskbar_created_refreshes_without_auto_or_cadence_reset() {
        let mode = TimerMode::TrayAutoOn;
        let mut timer = AdaptiveTimer::new(mode, 0);

        let first = timer.on_timer(1_000).expect("tick 1");
        assert_eq!(first.kind, CycleKind::Periodic { tick: 1 });
        let second = timer.on_timer(2_000).expect("tick 2");
        assert_eq!(second.kind, CycleKind::Periodic { tick: 2 });
        assert_eq!(second.snapshot, SnapshotKind::Light);
        assert_eq!(timer.next_base_due_ms(), 3_000);

        timer.on_taskbar_created();
        timer.on_taskbar_created();
        assert_eq!(
            timer.pending_refresh(),
            Some(RefreshReason::TaskbarCreated)
        );
        assert_eq!(
            timer.next_delay_ms(2_500, TimerDeadlines::default()),
            50
        );

        let refresh = timer.on_timer(2_500).expect("forced heavy refresh");
        assert_refresh(
            refresh,
            2_500,
            mode,
            RefreshReason::TaskbarCreated,
            false,
        );
        assert_eq!(timer.periodic_ticks(), 2, "tick counters are untouched");
        assert_eq!(
            timer.next_base_due_ms(),
            3_000,
            "a future base deadline is not moved"
        );
        assert_eq!(
            timer.next_delay_ms(2_500, TimerDeadlines::default()),
            500
        );

        let third = timer.on_timer(3_000).expect("cadence continues");
        assert_periodic(third, 3_000, mode, 3, false);
        let fourth = timer.on_timer(4_000).expect("tick 4");
        assert_eq!(fourth.kind, CycleKind::Periodic { tick: 4 });
        let fifth = timer.on_timer(5_000).expect("tick 5");
        assert_eq!(fifth.kind, CycleKind::Periodic { tick: 5 });
        assert_eq!(
            fifth.snapshot,
            SnapshotKind::Heavy,
            "TaskbarCreated must not shift the 5th-tick heavy cadence"
        );

        // If the base tick is already overdue, the forced cycle absorbs it (one
        // cycle, no catch-up) without counting it as a periodic tick.
        let mut overdue = AdaptiveTimer::new(TimerMode::TrayAutoOff, 0);
        overdue.on_taskbar_created();
        let refresh = overdue.on_timer(10_000).expect("forced refresh");
        assert_refresh(
            refresh,
            10_000,
            TimerMode::TrayAutoOff,
            RefreshReason::TaskbarCreated,
            false,
        );
        assert_eq!(overdue.periodic_ticks(), 0);
        assert_eq!(overdue.next_base_due_ms(), 12_000);
        assert_eq!(
            overdue.next_delay_ms(10_000, TimerDeadlines::default()),
            2_000
        );
    }

    #[test]
    fn refresh_reasons_coalesce_and_respect_mode() {
        // TaskbarCreated then Resume: one resume cycle with one auto decision.
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
        timer.on_taskbar_created();
        timer.on_resume();
        assert_eq!(timer.pending_refresh(), Some(RefreshReason::Resume));
        let cycle = timer.on_timer(100).expect("coalesced refresh");
        assert_refresh(
            cycle,
            100,
            TimerMode::TrayAutoOn,
            RefreshReason::Resume,
            true,
        );
        assert_eq!(timer.on_timer(100), None);
        assert_eq!(timer.next_base_due_ms(), 1_100);

        // Resume then TaskbarCreated keeps the auto-capable reason.
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
        timer.on_resume();
        timer.on_taskbar_created();
        assert_eq!(timer.pending_refresh(), Some(RefreshReason::Resume));
        let cycle = timer.on_timer(0).expect("coalesced refresh");
        assert_refresh(
            cycle,
            0,
            TimerMode::TrayAutoOn,
            RefreshReason::Resume,
            true,
        );

        // TaskbarCreated twice stays a TaskbarCreated-only cycle.
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
        timer.on_taskbar_created();
        timer.on_taskbar_created();
        let cycle = timer.on_timer(0).expect("coalesced refresh");
        assert_refresh(
            cycle,
            0,
            TimerMode::TrayAutoOn,
            RefreshReason::TaskbarCreated,
            false,
        );

        for reason in [
            RefreshReason::Start,
            RefreshReason::WindowShown,
            RefreshReason::Resume,
        ] {
            assert!(reason.allows_auto_decision());
            assert!(reason.reanchors_base_period());

            let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
            timer.request_refresh(reason);
            let cycle = timer.on_timer(0).expect("refresh");
            assert_refresh(cycle, 0, TimerMode::TrayAutoOn, reason, true);
        }

        // In TrayAutoOff a refresh still takes the full heavy snapshot, but it
        // never permits an auto decision, whatever its reason.
        for reason in [
            RefreshReason::Start,
            RefreshReason::WindowShown,
            RefreshReason::Resume,
        ] {
            let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOff, 0);
            timer.request_refresh(reason);
            let cycle = timer.on_timer(0).expect("refresh");
            assert_refresh(cycle, 0, TimerMode::TrayAutoOff, reason, false);
            assert_eq!(timer.next_base_due_ms(), 2_000);
        }

        // TaskbarCreated never permits an auto decision in any mode.
        for mode in TimerMode::ALL {
            let mut timer = AdaptiveTimer::new(mode, 0);
            timer.on_taskbar_created();
            let cycle = timer.on_timer(0).expect("refresh");
            assert_eq!(cycle.kind, CycleKind::Refresh {
                reason: RefreshReason::TaskbarCreated
            });
            assert_eq!(cycle.snapshot, SnapshotKind::Heavy);
            assert!(!cycle.auto_decision, "TaskbarCreated must not auto-decide");
        }
    }

    #[test]
    fn mode_change_resets_cadence_and_base_period() {
        let mut timer = AdaptiveTimer::new(TimerMode::WindowVisible, 0);
        let first = timer.on_timer(1_000).expect("visible tick 1");
        assert_eq!(first.kind, CycleKind::Periodic { tick: 1 });
        let second = timer.on_timer(2_000).expect("visible tick 2");
        assert_eq!(second.kind, CycleKind::Periodic { tick: 2 });
        assert_eq!(second.snapshot, SnapshotKind::Heavy);

        assert!(timer.set_mode(TimerMode::TrayAutoOn, 2_500));
        assert_eq!(timer.mode(), TimerMode::TrayAutoOn);
        assert_eq!(timer.periodic_ticks(), 0);
        assert_eq!(timer.next_base_due_ms(), 3_500);
        assert_eq!(
            timer.on_timer(3_000),
            None,
            "a stale wakeup from the old cadence is ignored"
        );
        assert_eq!(
            timer.next_delay_ms(3_000, TimerDeadlines::default()),
            500
        );

        for tick in 1..=5u64 {
            let at_ms = 3_500 + (tick - 1) * 1_000;
            let cycle = timer.on_timer(at_ms).expect("tray-auto-on tick");
            assert_periodic(cycle, at_ms, TimerMode::TrayAutoOn, tick, tick == 5);
        }

        // Hiding to the tray with auto off switches to 2 s and no auto decision.
        assert!(timer.set_mode(TimerMode::TrayAutoOff, 8_000));
        assert_eq!(timer.periodic_ticks(), 0);
        assert_eq!(timer.next_base_due_ms(), 10_000);
        assert_eq!(timer.on_timer(8_000), None);

        let first = timer.on_timer(10_000).expect("tray-auto-off tick 1");
        assert_periodic(first, 10_000, TimerMode::TrayAutoOff, 1, false);
        let second = timer.on_timer(12_000).expect("tray-auto-off tick 2");
        assert_periodic(second, 12_000, TimerMode::TrayAutoOff, 2, true);
        assert!(!second.auto_decision);

        // Setting the same mode is a no-op: counters and deadline stay put.
        assert!(!timer.set_mode(TimerMode::TrayAutoOff, 12_500));
        assert_eq!(timer.periodic_ticks(), 2);
        assert_eq!(timer.next_base_due_ms(), 14_000);

        // A pending refresh follows the current mode at delivery time.
        let mut timer = AdaptiveTimer::new(TimerMode::TrayAutoOn, 0);
        timer.on_resume();
        assert!(timer.set_mode(TimerMode::TrayAutoOff, 0));
        let cycle = timer.on_timer(0).expect("delivered refresh");
        assert_refresh(
            cycle,
            0,
            TimerMode::TrayAutoOff,
            RefreshReason::Resume,
            false,
        );
        assert_eq!(timer.next_base_due_ms(), 2_000);
    }

    #[test]
    fn delay_is_min_of_base_due_and_all_deadlines() {
        let mut timer = AdaptiveTimer::new(TimerMode::WindowVisible, 0);

        assert_eq!(
            timer.next_delay_ms(0, TimerDeadlines::default()),
            1_000
        );
        assert_eq!(
            timer.next_delay_ms(250, TimerDeadlines::default()),
            750
        );

        // Deadlines beyond the base tick do not postpone it.
        let beyond_base = TimerDeadlines {
            next_interval_deadline_ms: Some(5_000),
            next_backoff_expiry_ms: Some(6_000),
            next_shell_retry_ms: Some(7_000),
        };
        assert_eq!(timer.next_delay_ms(0, beyond_base), 1_000);

        // Each deadline kind can win when it is nearer than the base due.
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_shell_retry_ms: Some(400),
                    ..TimerDeadlines::default()
                }
            ),
            400
        );
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_backoff_expiry_ms: Some(300),
                    ..TimerDeadlines::default()
                }
            ),
            300
        );
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_interval_deadline_ms: Some(200),
                    ..TimerDeadlines::default()
                }
            ),
            200
        );

        // The nearest of several deadlines wins, with the base due as the cap.
        let all_near = TimerDeadlines {
            next_interval_deadline_ms: Some(900),
            next_backoff_expiry_ms: Some(700),
            next_shell_retry_ms: Some(400),
        };
        assert_eq!(timer.next_delay_ms(0, all_near), 400);

        // An early deadline wakeup is not a tick and does not postpone the base
        // tick that was scheduled at 1_000.
        assert_eq!(timer.on_timer(400), None);
        assert_eq!(timer.periodic_ticks(), 0);
        assert_eq!(timer.next_base_due_ms(), 1_000);
        assert_eq!(
            timer.next_delay_ms(
                400,
                TimerDeadlines {
                    next_interval_deadline_ms: Some(1_700),
                    next_backoff_expiry_ms: Some(1_800),
                    next_shell_retry_ms: Some(1_900),
                }
            ),
            600
        );
        let tick = timer.on_timer(1_000).expect("base tick is still at 1_000");
        assert_eq!(tick.kind, CycleKind::Periodic { tick: 1 });
        assert_eq!(timer.next_base_due_ms(), 2_000);
        assert_eq!(
            timer.next_delay_ms(
                1_000,
                TimerDeadlines {
                    next_interval_deadline_ms: Some(1_700),
                    next_backoff_expiry_ms: Some(1_800),
                    next_shell_retry_ms: Some(1_900),
                }
            ),
            700,
            "after the tick the base deadline is 2_000; interval 1_700 wins by 700 ms"
        );
    }

    #[test]
    fn delay_is_clamped_to_set_timer_range_and_never_zero() {
        assert_eq!(clamp_set_timer_delay_ms(0), 50);
        assert_eq!(clamp_set_timer_delay_ms(1), 50);
        assert_eq!(clamp_set_timer_delay_ms(49), 50);
        assert_eq!(clamp_set_timer_delay_ms(50), 50);
        assert_eq!(clamp_set_timer_delay_ms(51), 51);
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(MAX_TIMER_DELAY_MS) - 1),
            MAX_TIMER_DELAY_MS - 1
        );
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(MAX_TIMER_DELAY_MS)),
            MAX_TIMER_DELAY_MS
        );
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(MAX_TIMER_DELAY_MS) + 1),
            MAX_TIMER_DELAY_MS
        );
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(u32::MAX)),
            MAX_TIMER_DELAY_MS,
            "UINT_MAX itself must not reach SetTimer"
        );
        assert_eq!(clamp_set_timer_delay_ms(u64::MAX), MAX_TIMER_DELAY_MS);

        let mut timer = AdaptiveTimer::new(TimerMode::WindowVisible, 0);
        let overdue = TimerDeadlines {
            next_interval_deadline_ms: Some(0),
            next_backoff_expiry_ms: Some(0),
            next_shell_retry_ms: Some(0),
        };
        assert_eq!(
            timer.next_delay_ms(0, overdue),
            50,
            "an overdue deadline must never produce SetTimer(0)"
        );
        assert_eq!(
            timer.next_delay_ms(5_000, TimerDeadlines::default()),
            50,
            "an overdue, unconsumed base tick must never produce SetTimer(0)"
        );
        assert_eq!(timer.next_delay_ms(5_000, overdue), 50);

        // Exact clamp boundaries: 49 -> 50, 50 -> 50, 51 -> 51.
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_shell_retry_ms: Some(49),
                    ..TimerDeadlines::default()
                }
            ),
            50
        );
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_shell_retry_ms: Some(50),
                    ..TimerDeadlines::default()
                }
            ),
            50
        );
        assert_eq!(
            timer.next_delay_ms(
                0,
                TimerDeadlines {
                    next_shell_retry_ms: Some(51),
                    ..TimerDeadlines::default()
                }
            ),
            51
        );

        // A pending refresh is an immediate (50 ms) wakeup.
        timer.on_resume();
        assert_eq!(
            timer.next_delay_ms(0, TimerDeadlines::default()),
            50
        );
        let _ = timer.on_timer(0).expect("refresh");
        assert_eq!(
            timer.next_delay_ms(0, TimerDeadlines::default()),
            1_000,
            "after the one cycle is consumed the full base period remains"
        );
        assert_eq!(timer.on_timer(0), None, "no zero-delay spin after a cycle");
    }

    #[test]
    fn set_timer_max_is_user_timer_maximum_not_uint_max() {
        // QA O-1: SetTimer treats > USER_TIMER_MAXIMUM as 1 ms.
        assert_eq!(MAX_TIMER_DELAY_MS, 0x7FFF_FFFF);
        assert_eq!(MAX_TIMER_DELAY_MS, 2_147_483_647);
        assert!(MAX_TIMER_DELAY_MS < u32::MAX);
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(u32::MAX)),
            MAX_TIMER_DELAY_MS
        );
        assert_eq!(
            clamp_set_timer_delay_ms(u64::from(MAX_TIMER_DELAY_MS) + 1),
            MAX_TIMER_DELAY_MS
        );
    }

    #[test]
    fn timer_arithmetic_saturates_at_u64_max() {
        let near_max = u64::MAX - 10;
        let mut timer = AdaptiveTimer::new(TimerMode::WindowVisible, near_max);
        assert_eq!(
            timer.next_base_due_ms(),
            u64::MAX,
            "now + period saturates instead of wrapping"
        );
        assert_eq!(
            timer.next_delay_ms(near_max, TimerDeadlines::default()),
            50,
            "10 ms remaining is raised to the 50 ms lower clamp"
        );
        assert_eq!(
            timer.next_delay_ms(u64::MAX, TimerDeadlines::default()),
            50
        );

        let cycle = timer
            .on_timer(u64::MAX)
            .expect("the saturated deadline is due at u64::MAX");
        assert_eq!(cycle.kind, CycleKind::Periodic { tick: 1 });
        assert_eq!(cycle.snapshot, SnapshotKind::Light);
        assert_eq!(
            timer.next_base_due_ms(),
            u64::MAX,
            "saturating_add must not wrap to an earlier deadline"
        );
        assert_eq!(
            timer.next_delay_ms(u64::MAX, TimerDeadlines::default()),
            50
        );

        // A saturated far deadline is still bounded by the 50 ms floor.
        let far = TimerDeadlines {
            next_interval_deadline_ms: Some(u64::MAX),
            ..TimerDeadlines::default()
        };
        assert_eq!(timer.next_delay_ms(u64::MAX - 5, far), 50);

        // A raw delay larger than USER_TIMER_MAXIMUM clamps to 0x7FFF_FFFF.
        // This synthetic case calls next_delay with a now earlier than the
        // scheduling instant; real GetTickCount64 callers only move forward, so
        // it only proves the upper clamp (the base-period term normally caps
        // the delay anyway).
        let at_max = AdaptiveTimer::new(TimerMode::WindowVisible, u64::MAX);
        assert_eq!(at_max.next_base_due_ms(), u64::MAX);
        assert_eq!(
            at_max.next_delay_ms(0, TimerDeadlines::default()),
            0x7FFF_FFFF
        );
    }

    #[test]
    fn auto_deadlines_follow_g1_interval_and_backoff() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 10_000,
            min_pause_ms: 1_000,
            max_backoff_ms: 8_000,
            ..AutoPolicy::default()
        };
        let mut scheduler = AutoScheduler::with_last_success(policy, Some(1_000));

        let deadlines =
            TimerDeadlines::from_auto_status(5_000, &scheduler.policy(), &scheduler.status());
        assert_eq!(deadlines.next_interval_deadline_ms, Some(11_000));
        assert_eq!(deadlines.next_backoff_expiry_ms, None);
        assert_eq!(deadlines.next_shell_retry_ms, None);
        assert_eq!(
            deadlines,
            TimerDeadlines::from_scheduler(5_000, &scheduler),
            "the scheduler convenience wrapper must agree with from_auto_status"
        );

        // Once the interval is already due, there is no future deadline for it.
        let deadlines =
            TimerDeadlines::from_auto_status(11_000, &scheduler.policy(), &scheduler.status());
        assert_eq!(deadlines.next_interval_deadline_ms, None);

        // Start at 11_000, complete with failure at 12_000: min_pause 1 s.
        assert!(matches!(
            scheduler.decide(11_000, None),
            AutoDecision::Start { triggers } if triggers.interval && !triggers.threshold
        ));
        assert_eq!(
            TimerDeadlines::from_scheduler(11_500, &scheduler),
            TimerDeadlines::default(),
            "an in-flight cleanup has no timer deadline"
        );
        scheduler
            .complete(12_000, AttemptOutcome::Failure)
            .unwrap();
        let deadlines =
            TimerDeadlines::from_auto_status(12_500, &scheduler.policy(), &scheduler.status());
        assert_eq!(
            deadlines.next_interval_deadline_ms, None,
            "the interval is still due and has no future deadline"
        );
        assert_eq!(
            deadlines.next_backoff_expiry_ms,
            Some(13_000),
            "min_pause after the first failure"
        );

        // Failure 2: min_pause * 2^(2-1) = 2 s, measured from completion.
        assert!(matches!(
            scheduler.decide(13_000, None),
            AutoDecision::Start { .. }
        ));
        scheduler
            .complete(13_000, AttemptOutcome::Failure)
            .unwrap();
        let deadlines = TimerDeadlines::from_scheduler(13_500, &scheduler);
        assert_eq!(deadlines.next_backoff_expiry_ms, Some(15_000));
        assert_eq!(scheduler.consecutive_failures(), 2);

        // Success resets failures: interval starts at completion, and only the
        // 1 s minimum pause remains as the backoff-like deadline.
        assert!(matches!(
            scheduler.decide(15_000, None),
            AutoDecision::Start { .. }
        ));
        scheduler
            .complete(15_500, AttemptOutcome::Success)
            .unwrap();
        let deadlines = TimerDeadlines::from_scheduler(15_500, &scheduler);
        assert_eq!(deadlines.next_interval_deadline_ms, Some(25_500));
        assert_eq!(deadlines.next_backoff_expiry_ms, Some(16_500));
        assert_eq!(scheduler.consecutive_failures(), 0);
    }

    #[test]
    fn scheduler_deadlines_keep_pre_boot_history_and_external_pause() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 2_000,
            min_pause_ms: 1_000,
            ..AutoPolicy::default()
        };
        let history = crate::status::PersistedAutoHistory {
            strict_success_unix_ms: Some(49_000),
            auto_finished_unix_ms: Some(49_500),
            consecutive_failures: 3,
            ..Default::default()
        };
        // Both anchors predate the monotonic origin. The interval ends at
        // -900 + 2,000, and the third failure's backoff ends at -400 + 4,000.
        let mut scheduler = AutoScheduler::with_persisted_history(
            policy, 100, 50_000, None, Some(history),
        );
        for (now, interval, pause) in [
            (100, Some(1_100), Some(3_600)),
            (1_100, None, Some(3_600)),
            (3_500, None, Some(3_600)),
        ] {
            assert_eq!(TimerDeadlines::from_scheduler(now, &scheduler), TimerDeadlines {
                next_interval_deadline_ms: interval,
                next_backoff_expiry_ms: pause,
                next_shell_retry_ms: None,
            });
        }

        // The interval remains overdue while a later manual failure extends the pause.
        scheduler.note_external_attempt(3_500, AttemptOutcome::Failure).unwrap();
        let pause_only = TimerDeadlines {
            next_backoff_expiry_ms: Some(4_500),
            ..TimerDeadlines::default()
        };
        assert_eq!(TimerDeadlines::from_scheduler(3_600, &scheduler), pause_only);
        scheduler.set_policy(AutoPolicy {
            threshold_enabled: true,
            interval_enabled: false,
            ..policy
        });
        assert_eq!(TimerDeadlines::from_scheduler(3_600, &scheduler), pause_only);
        assert_eq!(TimerDeadlines::from_scheduler(4_500, &scheduler), TimerDeadlines::default());
    }

    #[test]
    fn scheduler_deadlines_handle_reversed_and_saturated_clocks() {
        let policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 1_000,
            min_pause_ms: 100,
            ..AutoPolicy::default()
        };
        // A synthetic time before the success gives zero elapsed pause.
        let scheduler = AutoScheduler::with_last_success(policy, Some(100));
        assert_eq!(TimerDeadlines::from_scheduler(50, &scheduler), TimerDeadlines {
            next_interval_deadline_ms: Some(1_100),
            next_backoff_expiry_ms: Some(150),
            next_shell_retry_ms: None,
        });
        let scheduler = AutoScheduler::with_last_success(policy, Some(u64::MAX - 5));
        assert_eq!(TimerDeadlines::from_scheduler(u64::MAX - 1, &scheduler), TimerDeadlines {
            next_interval_deadline_ms: Some(u64::MAX),
            next_backoff_expiry_ms: Some(u64::MAX),
            next_shell_retry_ms: None,
        });
        assert_eq!(TimerDeadlines::from_scheduler(u64::MAX, &scheduler), TimerDeadlines::default());
    }

    #[test]
    fn auto_deadlines_are_empty_when_triggers_are_disabled() {
        let policy = AutoPolicy::default();
        assert!(!policy.interval_enabled);
        assert!(!policy.threshold_enabled);

        let scheduler = AutoScheduler::with_last_success(policy, Some(1_000));
        assert_eq!(
            TimerDeadlines::from_scheduler(5_000, &scheduler),
            TimerDeadlines::default()
        );

        // Even with recorded attempt state, disabled triggers mean no wakeup.
        let status = AutoStatus {
            last_attempt: Some(AttemptRecord {
                started_at_ms: 0,
                finished_at_ms: Some(5_000),
                outcome: Some(AttemptOutcome::Failure),
                triggers: Triggers::default(),
            }),
            last_success_ms: Some(1_000),
            consecutive_failures: 1,
            in_flight: false,
        };
        assert_eq!(
            TimerDeadlines::from_auto_status(5_500, &policy, &status),
            TimerDeadlines::default()
        );
    }

    #[test]
    fn auto_deadline_arithmetic_saturates() {
        // last_success + interval_ms saturates at u64::MAX, not wraps.
        let interval_policy = AutoPolicy {
            interval_enabled: true,
            interval_ms: 60_000,
            ..AutoPolicy::default()
        };
        let interval_status = AutoStatus {
            last_attempt: None,
            last_success_ms: Some(u64::MAX - 5),
            consecutive_failures: 0,
            in_flight: false,
        };
        let deadlines = TimerDeadlines::from_auto_status(
            u64::MAX - 10,
            &interval_policy,
            &interval_status,
        );
        assert_eq!(deadlines.next_interval_deadline_ms, Some(u64::MAX));
        assert_eq!(deadlines.next_backoff_expiry_ms, None);
        assert_eq!(
            TimerDeadlines::from_auto_status(u64::MAX, &interval_policy, &interval_status),
            TimerDeadlines::default(),
            "a deadline equal to now is already due, not future"
        );

        // finished_at + retry_delay_ms saturates at u64::MAX, not wraps.
        let backoff_policy = AutoPolicy {
            threshold_enabled: true,
            min_pause_ms: u64::MAX,
            max_backoff_ms: u64::MAX,
            ..AutoPolicy::default()
        };
        let backoff_status = AutoStatus {
            last_attempt: Some(AttemptRecord {
                started_at_ms: u64::MAX - 20,
                finished_at_ms: Some(u64::MAX - 1),
                outcome: Some(AttemptOutcome::Failure),
                triggers: Triggers::default(),
            }),
            last_success_ms: None,
            consecutive_failures: 1,
            in_flight: false,
        };
        assert_eq!(
            backoff_policy.retry_delay_ms(1),
            u64::MAX,
            "the delay itself is saturated"
        );
        let deadlines = TimerDeadlines::from_auto_status(
            u64::MAX - 10,
            &backoff_policy,
            &backoff_status,
        );
        assert_eq!(deadlines.next_backoff_expiry_ms, Some(u64::MAX));
        assert_eq!(deadlines.next_interval_deadline_ms, None);
        assert_eq!(
            TimerDeadlines::from_auto_status(u64::MAX, &backoff_policy, &backoff_status),
            TimerDeadlines::default()
        );
    }
}
