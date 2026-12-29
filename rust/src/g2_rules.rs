//! A read-only view of the profile: never calls decide(), reserves a job or writes history.
//! The live scheduler may have its rules disabled by the process launch policy.
use crate::g2_config;
use crate::g2_locale::{G2Settings, Labels};
use crate::g2_plan_preview::region_name;
use crate::g2_store::HistoryProblem;
use crate::plan::{CleanupPlan, CleanupRequest, CleanupSource};
use crate::status::{AutoScheduler, Sample};
use crate::mask;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum RuleMode {
    #[default]
    Normal,
    Observe,
    Paused,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Access {
    pub elevated: bool,
    pub opted_in: bool,
    pub available: bool,
    pub history_problem: Option<HistoryProblem>,
    pub busy: bool,
    pub modal: bool,
    pub mode: RuleMode,
}

impl Access {
    pub(crate) fn suspends_auto(self) -> bool {
        self.mode != RuleMode::Normal || self.history_problem.is_some()
    }

    pub(crate) fn blocked(self, ru: bool) -> Option<&'static str> {
        let text = |r, e| if ru { r } else { e };
        if let Some(problem) = self.history_problem { Some(history_warning(problem, ru)) }
        else if !self.available { Some(text("очистка недоступна", "cleanup unavailable")) }
        else if !self.opted_in { Some(text("нет --enable-preview-auto", "requires --enable-preview-auto")) }
        else if !self.elevated { Some(text("нужны права администратора", "administrator required")) }
        else if self.busy { Some(text("выполняется задание", "job in progress")) }
        else if self.modal { Some(text("открыт диалог", "dialog open")) }
        else if self.mode == RuleMode::Paused { Some(text("возобновить в меню значка", "resume from the tray menu")) }
        else { None }
    }
}

pub(crate) fn history_warning(problem: HistoryProblem, ru: bool) -> &'static str {
    match (problem, ru) {
        (HistoryProblem::Unreadable, true) => "Проверьте доступ к истории и перезапустите программу.",
        (HistoryProblem::Unreadable, false) => "Check access to the cleanup history and restart.",
        (HistoryProblem::InvalidStatistic, true) => "Исправьте StatisticLastReduct и перезапустите программу.",
        (HistoryProblem::InvalidStatistic, false) => "Fix StatisticLastReduct and restart.",
        (HistoryProblem::InvalidAutoHistory, true) => "Исправьте RustPreviewAutoHistory и перезапустите.",
        (HistoryProblem::InvalidAutoHistory, false) => "Fix RustPreviewAutoHistory and restart.",
    }
}

pub(crate) fn plans(s: &G2Settings) -> (CleanupPlan, CleanupPlan) {
    let request = |source| CleanupRequest {
        mask: 0, configured_mask: s.reduct_mask, source, allow_standby: s.allow_standby_list_cleanup,
    }.plan();
    (request(CleanupSource::Manual), request(CleanupSource::Auto))
}

/// Apply the same exclusions as an automatic plan without allocating its region list.
pub(crate) fn has_automatic_actions(settings: &G2Settings) -> bool {
    mask::effective_mask(0, settings.reduct_mask, true, settings.allow_standby_list_cleanup).mask != 0
}

/// A point observation only. Never feed this signal to AutoScheduler.
/// A late or missing sample cannot establish that Low stayed on or off.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LowSample {
    pub at_ms: u64,
    pub mode: crate::g2_timer::TimerMode,
    pub value: Result<bool, crate::win::Win32Error>,
}

pub(crate) fn observation_notes(
    s: &G2Settings, low: Option<LowSample>, now: u64, ru: bool, state: &mut String, detail: &mut String,
) {
    let text = |r, e| if ru { r } else { e };
    let excluded = if s.allow_standby_list_cleanup { 0 }
        else { mask::effective_mask(0, s.reduct_mask, false, false).mask & mask::AUTO_EXCLUDED };
    if excluded != 0 {
        state.push_str(&format!(" · {} 0x{excluded:02X}", text("без", "excluding")));
    }
    let value = low.filter(|m| now.checked_sub(m.at_ms).is_some_and(|age|
        age <= u64::from(m.mode.base_period_ms()) * 2));
    detail.push_str(match value.map(|m| m.value) {
        Some(Ok(true)) => text(" · Low да", " · Low on"),
        Some(Ok(false)) => text(" · Low нет", " · Low off"),
        Some(Err(_)) => text(" · Low ошибка", " · Low error"),
        None => " · Low —",
    });
}

pub(crate) fn describe(
    s: &G2Settings, scheduler: &AutoScheduler, sample: Option<&Sample>, now: u64,
    access: Access, ru: bool,
) -> (String, String) {
    let text = |r: &'static str, e: &'static str| if ru { r } else { e };
    let policy = g2_config::auto_policy(s);
    let watch = access.mode == RuleMode::Observe;
    let title = if watch { text("Наблюдение", "Observe only") }
        else if access.mode == RuleMode::Paused { text("Автоочистка на паузе", "Auto cleanup paused") }
        else { text("Автоочистка", "Auto cleanup") };
    if let Some(problem) = access.history_problem {
        return (text("Автоочистка заблокирована", "Auto cleanup blocked").to_owned(),
                history_warning(problem, ru).to_owned());
    }
    let rules_off = !policy.threshold_enabled && !policy.interval_enabled;
    if rules_off || !has_automatic_actions(s) {
        let reason = if rules_off { text("правила выключены", "rules off") }
            else { text("нет доступных операций", "no available operations") };
        return (format!("{title} · {reason}"),
            text("Настройки → Очистка памяти", "Settings → Memory cleaning").to_owned());
    }
    // Preserve signed timestamps for successes older than the process clock origin.
    let mut view = scheduler.clone();
    view.set_policy(policy);
    let interval = view.interval_remaining_ms(now);
    let threshold = policy.threshold_due(now, sample);
    let triggered = interval == Some(0) || threshold;
    let wait = view.pause_remaining_ms(now);
    let fresh = sample.and_then(|m| m.fresh_usage_percent(now, policy.max_snapshot_age_ms));
    let verdict = if access.busy { text("задание выполняется", "job in progress").to_owned() }
        else if access.modal { text("открыт диалог", "dialog open").to_owned() }
        else if wait > 0 {
            let cause = if scheduler.consecutive_failures() > 0 {
                text("после ошибки", "retry")
            } else { text("пауза", "cooldown") };
            format!("{cause} {} {}", wait.div_ceil(1000), text("с", "s"))
        } else if triggered { text("условие выполнено", "condition met").to_owned() }
        else if policy.threshold_enabled && fresh.is_none() { text("ждём RAM", "waiting for RAM").to_owned() }
        else { text("ожидание", "waiting").to_owned() };
    let mut conditions = Vec::with_capacity(3);
    if policy.threshold_enabled {
        let level = policy.threshold_percent;
        let relation = if threshold { "≥" } else { "<" };
        conditions.push(match fresh {
            Some(percent) => format!("RAM {percent}% {relation} {level}%"),
            None => format!("RAM ? / {level}%"),
        });
    }
    if let Some(left) = interval {
        conditions.push(if left == 0 { text("срок наступил", "interval due").to_owned() }
            else { format!("{} {} {}", text("через", "in"), left.div_ceil(1000), text("с", "s")) });
    }
    if watch && let Some(age) = sample.filter(|m| m.is_valid()).and_then(|m| m.age_at(now)) {
        if age > policy.max_snapshot_age_ms {
            conditions.push(text("замер устарел", "stale sample").to_owned());
        } else {
            conditions.push(format!("{} {} {}", text("замер", "age"), age / 1000, text("с", "s")));
        }
    }
    let note = if watch {
        // The title already reports the execution interlock. Show what would be due.
        verdict
    } else {
        access.blocked(ru).map(str::to_owned).unwrap_or(verdict)
    };
    (format!("{title} · {note}"), conditions.join(" · "))
}

pub(crate) fn compare(
    labels: &Labels, s: &G2Settings, access: Access, without_dialog: bool,
) -> String {
    let ru = labels.language() == "Русский";
    let t = |r: &'static str, e: &'static str| if ru { r } else { e };
    let (manual, auto) = plans(s);
    let mut lines = vec![t("Черновик · без сохранения и запуска", "Draft · no changes or cleanup").to_owned()];
    let manual_state = if !access.available { t("очистка недоступна", "cleanup unavailable") }
        else if access.busy { t("занято", "busy") }
        else if !access.elevated && without_dialog { t("запрос Windows → очистка", "Windows permission → cleanup") }
        else if !access.elevated { t("подтверждение → запрос Windows", "confirmation → Windows permission") }
        else if without_dialog { t("сразу", "immediately") }
        else { t("с подтверждением", "confirmation required") };
    let key_state = if !s.hotkey_clean_enable { t("выключена", "disabled") }
        else { manual_state };
    lines.push(format!("{} · 0x{:02X} · {manual_state}", t("Кнопка", "Button"), manual.effective_mask));
    lines.push(format!("{} · 0x{:02X} · {key_state}", t("Горячая клавиша", "Hotkey"), manual.effective_mask));
    let enabled = s.autoreduct_enable || s.autoreduct_interval_enable;
    let state = if !enabled { t("правила выключены", "rules off") }
        else if access.history_problem.is_some() { t("заблокировано", "blocked") }
        else if auto.is_empty() { t("нет операций", "empty plan") }
        else if access.mode == RuleMode::Observe { t("только наблюдение", "observe only") }
        else if access.mode == RuleMode::Paused { t("на паузе", "paused") }
        else { access.blocked(ru).unwrap_or(t("по правилу без подтверждения", "on trigger without confirmation")) };
    lines.push(format!("{} · 0x{:02X} · {state}", t("Автоочистка", "Automatic"), auto.effective_mask));
    if let Some(problem) = access.history_problem {
        let warning = crate::g2_locale::PreviewText::CleanupHistoryReadFailed.get(labels);
        lines.push(format!("{warning}. {}", history_warning(problem, ru)));
    }
    if auto.is_empty() {
        lines.push(t("В автоочистке не осталось операций.", "No automatic operations remain.").to_owned());
    }
    if manual.unknown_bits != 0 {
        lines.push(format!("{} 0x{:X}", t("Исключены неизвестные биты", "Unknown bits ignored"), manual.unknown_bits));
    }
    if manual.defaulted {
        lines.push(t("Подставлен набор по умолчанию.", "Default areas substituted.").to_owned());
    }
    lines.push(String::new());
    lines.push(t("Кнопка и горячая клавиша · порядок операций", "Button and hotkey · operation order").to_owned());
    for (i, &region) in manual.regions.iter().enumerate() {
        let marker = if !auto.regions.contains(&region) {
            t("  —  исключено из автоочистки", "  —  excluded from automatic cleanup")
        } else { "" };
        lines.push(format!("{}. {}{marker}", i + 1, region_name(labels, region)));
    }
    lines.push(String::new());
    lines.push(t("Доступность зависит от версии Windows и прав.", "Availability depends on Windows version and privileges.").to_owned());
    lines.join("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{AutoPolicy, MemoryMetrics};

    fn access() -> Access {
        Access { elevated: true, opted_in: true, available: true, history_problem: None,
            busy: false, modal: false, mode: RuleMode::Normal }
    }

    #[test]
    fn damaged_history_cannot_be_resumed_by_a_mode_switch_or_hide_manual_cleanup() {
        use crate::g2_coordinator::{AutoEvaluation, Coordinator, ManualRequestResult};
        let settings = G2Settings { autoreduct_interval_enable: true, ..G2Settings::default() };
        let enabled = g2_config::auto_policy(&settings);
        for problem in [HistoryProblem::Unreadable, HistoryProblem::InvalidStatistic,
                        HistoryProblem::InvalidAutoHistory] {
            let mut coordinator = Coordinator::new(enabled);
            let snapshot = coordinator.auto_status();
            for mode in [RuleMode::Normal, RuleMode::Observe, RuleMode::Normal,
                         RuleMode::Paused, RuleMode::Normal] {
                let access = Access { history_problem: Some(problem), mode, ..access() };
                coordinator.suspend_auto(access.suspends_auto());
                coordinator.set_policy(enabled);
                assert_eq!(coordinator.evaluate_auto(10, None, &mut |_| panic!("unexpected auto launch")),
                    AutoEvaluation::Idle);
                assert_eq!(coordinator.auto_status(), snapshot);
                let (title, detail) = describe(&settings, coordinator.scheduler(), None, 10, access, false);
                assert_eq!(title, "Auto cleanup blocked");
                assert_eq!(detail, history_warning(problem, false));
                let comparison = compare(&Labels::english(), &settings, access, true);
                assert!(comparison.contains("immediately") && comparison.contains(&detail));
                assert!(!comparison.contains("on trigger without confirmation"));
            }
            assert!(matches!(coordinator.request_manual(11, &mut |_| Ok(())), ManualRequestResult::Started { .. }));
        }
    }

    #[test]
    fn pause_shows_other_blockers_before_suggesting_resume() {
        let s = G2Settings { autoreduct_interval_enable: true, ..G2Settings::default() };
        let scheduler = AutoScheduler::new(g2_config::auto_policy(&s));
        let paused = Access { mode: RuleMode::Paused, ..access() };
        let title = |a| describe(&s, &scheduler, None, 10, a, false).0;
        assert_eq!(title(paused), "Auto cleanup paused · resume from the tray menu");
        assert_eq!(title(Access { opted_in: false, ..paused }),
            "Auto cleanup paused · requires --enable-preview-auto");
        assert_eq!(title(Access { elevated: false, ..paused }),
            "Auto cleanup paused · administrator required");
        let damaged = Access { elevated: false, opted_in: false,
            history_problem: Some(HistoryProblem::InvalidAutoHistory), ..paused };
        for ru in [true, false] {
            let (_, detail) = describe(&s, &scheduler, None, 10, damaged, ru);
            assert_eq!(detail, history_warning(HistoryProblem::InvalidAutoHistory, ru));
            assert_eq!(damaged.blocked(ru), Some(detail.as_str()));
        }
        assert!(compare(&Labels::english(), &s, paused, false).contains(" · paused"));
    }

    #[test]
    fn empty_plan_precedes_access_hints_but_not_disabled_rules_or_broken_history() {
        let mut s = G2Settings { reduct_mask: mask::FREEZES, allow_standby_list_cleanup: false,
            autoreduct_interval_enable: true, ..G2Settings::default() };
        let scheduler = AutoScheduler::new(g2_config::auto_policy(&s));
        let denied = Access { opted_in: false, elevated: false, ..access() };
        for mode in [RuleMode::Normal, RuleMode::Observe, RuleMode::Paused] {
            let a = Access { mode, ..denied };
            for ru in [true, false] {
                let (title, detail) = describe(&s, &scheduler, None, 10, a, ru);
                assert!(title.ends_with(if ru { "нет доступных операций" } else { "no available operations" }));
                assert_eq!(detail, if ru { "Настройки → Очистка памяти" } else { "Settings → Memory cleaning" });
            }
        }
        s.autoreduct_interval_enable = false;
        assert!(describe(&s, &scheduler, None, 10, denied, false).0.ends_with("rules off"));
        let damaged = Access { history_problem: Some(HistoryProblem::InvalidStatistic), ..denied };
        assert_eq!(describe(&s, &scheduler, None, 10, damaged, false).0, "Auto cleanup blocked");
    }

    #[test]
    fn every_draft_uses_live_masks_and_never_expands_an_empty_auto_plan() {
        for allow in [true, false] {
            for raw in 0..=255 {
                let s = G2Settings { reduct_mask: raw, allow_standby_list_cleanup: allow,
                    autoreduct_enable: true, ..G2Settings::default() };
                let (m, a) = plans(&s);
                let standard = if raw == 0 { mask::DEFAULT } else { raw };
                assert_eq!(m.effective_mask, standard);
                assert_eq!(a.effective_mask, if allow {standard} else {standard & !mask::FREEZES});
                assert_eq!(a.is_empty(), !allow && matches!(raw, 8 | 16 | 24));
                assert_eq!(has_automatic_actions(&s), !a.is_empty());
                let dialog = compare(&Labels::english(), &s, access(), false);
                assert_eq!(dialog.contains("No automatic operations"), a.is_empty());
                assert_eq!(dialog.contains("on trigger without confirmation"), !a.is_empty());
                assert_eq!(s.reduct_mask, raw);
            }
        }
        let s = G2Settings { reduct_mask: 0x100, ..G2Settings::default() };
        assert!(has_automatic_actions(&s));
        assert!(!has_automatic_actions(&G2Settings { reduct_mask: 0x118, ..G2Settings::default() }));
        let text = compare(&Labels::english(), &s, access(), false);
        assert!(text.contains("0x100") && text.contains("Default areas substituted"));
    }

    #[test]
    fn observation_retains_only_recent_low_points_and_exact_exclusions() {
        use crate::g2_timer::TimerMode;
        let s = G2Settings { reduct_mask: 0x18, ..G2Settings::default() };
        for mode in TimerMode::ALL {
            for (value, label) in [(Ok(true), "Low on"), (Ok(false), "Low off"),
                    (Err(crate::win::Win32Error(5)), "Low error")] {
                let point = LowSample { at_ms: 10, value, mode };
                let end = 10 + u64::from(mode.base_period_ms()) * 2;
                for (now, suffix) in [(9, "Low —"), (10, label), (end, label), (end + 1, "Low —")] {
                    let (mut top, mut detail) = (String::new(), String::new());
                    observation_notes(&s, Some(point), now, false, &mut top, &mut detail);
                    assert!(top.ends_with("excluding 0x18"));
                    assert!(detail.ends_with(suffix));
                }
            }
        }
    }

    #[test]
    fn observation_never_labels_an_invalid_read_as_a_recent_ram_measurement() {
        let s = G2Settings { autoreduct_enable: true, autoreduct_value: 80, ..G2Settings::default() };
        let scheduler = AutoScheduler::new(g2_config::auto_policy(&s));
        let watch = Access { mode: RuleMode::Observe, ..access() };
        let high = Sample::available(10, MemoryMetrics::from_total_available(100, 10));
        let view = |sample: &Sample, now| describe(&s, &scheduler, Some(sample), now, watch, false);
        for invalid in [Sample::api_error(10, "test", 5), Sample::unavailable(10),
            Sample::available(10, MemoryMetrics::from_total_available(0, 0))] {
            let (title, detail) = view(&invalid, 10);
            assert!(title.contains("waiting for RAM"));
            assert_eq!(detail, "RAM ? / 80%");
        }
        assert_eq!(view(&high, 9).1, "RAM ? / 80%");
        assert!(view(&high, 5_010).0.contains("condition met"));
        let (title, detail) = view(&high, 5_011);
        assert!(title.contains("waiting for RAM"));
        assert_eq!(detail, "RAM ? / 80% · stale sample");
    }

    #[test]
    fn comparison_matches_button_and_hotkey_with_at_most_one_app_question() {
        let settings = G2Settings { hotkey_clean_enable: true, ..G2Settings::default() };
        for (elevated, direct, expected) in [
            (true, true, "immediately"),
            (true, false, "confirmation required"),
            (false, true, "Windows permission → cleanup"),
            (false, false, "confirmation → Windows permission"),
        ] {
            let view = compare(&Labels::english(), &settings, Access { elevated, ..access() }, direct);
            assert!(view.lines().nth(1).unwrap().ends_with(expected), "{view}");
            assert!(view.lines().nth(2).unwrap().ends_with(expected), "{view}");
        }
    }

    #[test]
    fn observe_is_read_only_even_when_interval_and_ram_are_due() {
        let s = G2Settings { autoreduct_enable: true, autoreduct_value: 80,
            autoreduct_interval_enable: true, ..G2Settings::default() };
        let scheduler = AutoScheduler::new(AutoPolicy::default());
        let sample = Sample::available(10, MemoryMetrics::from_total_available(100, 10));
        let before = scheduler.status();
        let mut a = access();
        a.mode = RuleMode::Observe;
        a.elevated = false;
        a.opted_in = false;
        for now in [10, 5_010, 5_011] {
            let (top, sub) = describe(&s, &scheduler, Some(&sample), now, a, false);
            assert!(top.contains("condition met") && sub.contains("interval due"));
            assert_eq!(sub.contains("RAM ?"), now > 5010);
        }
        assert_eq!(before, scheduler.status());
        assert_eq!(scheduler.policy(), AutoPolicy::default());
        assert!(scheduler.last_attempt().is_none());
        let (top, _) = describe(&s, &scheduler, None, 25, Access {mode: RuleMode::Normal, ..a}, false);
        assert!(top.contains("--enable-preview-auto"));
    }
}
