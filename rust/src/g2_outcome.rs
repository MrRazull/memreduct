//! Presentation only. The worker, CLI and scheduler keep their existing
//! success predicate and saturating `bytes_released` value.

use std::borrow::Cow;

use crate::g2_dashboard::memory_amount;
use crate::g2_locale::{Labels, PreviewText};
use crate::g2_plan_preview::region_name;
use crate::plan::{CleanReport, PhysicalMemory};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CleanupOutcome {
    pub(crate) warning: bool,
    pub(crate) save_failed: bool,
    /// Two lines for the dashboard and the tray's 255 UTF-16 code units.
    pub(crate) summary: String,
    pub(crate) details: String,
}

impl CleanupOutcome {
    /// Keep save failures visible without wrapping the two-line dashboard
    /// status or exposing OS errors and profile paths in a notification.
    pub(crate) fn details_label(&self, labels: &Labels) -> &'static str {
        let label = if self.save_failed { PreviewText::ResultSaveFailed } else { PreviewText::Details };
        label.get(labels)
    }

    pub(crate) fn notification_text(&self, labels: &Labels) -> Cow<'_, str> {
        if self.save_failed {
            Cow::Owned(format!("{} · {}", self.summary, self.details_label(labels)))
        } else {
            Cow::Borrowed(&self.summary)
        }
    }
}

fn counts(report: &CleanReport, russian: bool, show_zeros: bool) -> String {
    let (done, total) = (report.succeeded_count, report.region_count);
    let (skipped, failed) = (report.skipped_count, report.failed_count);
    let mut line = if russian {
        format!("Выполнено {done} из {total}")
    } else {
        format!("Completed {done} of {total}")
    };
    if show_zeros || skipped > 0 {
        line += &if russian {
            format!(" · пропущено {skipped}")
        } else {
            format!(" · {skipped} skipped")
        };
    }
    if show_zeros || failed > 0 {
        line += &if russian {
            format!(" · ошибок {failed}")
        } else {
            format!(" · {failed} failed")
        };
    }
    line
}

// Keep small, nonzero changes distinct from a measured zero, including when
// the before and after readings round to the same number of GiB.
fn amount(bytes: u64, russian: bool) -> String {
    match bytes {
        1..=1023 => format!("{bytes} {}", if russian { "Б" } else { "B" }),
        1024..=1_048_575 => {
            let kib = bytes as f64 / 1024.0;
            if russian {
                format!("{kib:.1} КиБ").replace('.', ",")
            } else {
                format!("{kib:.1} KiB")
            }
        }
        _ => memory_amount(bytes, russian),
    }
}

fn available_change(report: &CleanReport, russian: bool) -> String {
    let Some(delta) = report.available_delta() else {
        return if russian {
            "Изменение доступной RAM неизвестно"
        } else {
            "Available RAM change unavailable"
        }.to_owned();
    };
    let sign = match delta.cmp(&0) {
        std::cmp::Ordering::Greater => "+",
        std::cmp::Ordering::Less => "−",
        std::cmp::Ordering::Equal => return if russian {
            "Доступная RAM без изменений"
        } else {
            "Available RAM unchanged"
        }.to_owned(),
    };
    let label = if russian { "Доступная RAM" } else { "Available RAM" };
    // The difference between two u64 samples has magnitude at most u64::MAX.
    format!("{label} {sign}{}", amount(delta.unsigned_abs() as u64, russian))
}

pub(crate) fn cleanup_outcome(labels: &Labels, report: &CleanReport) -> CleanupOutcome {
    let russian = labels.language() == "Русский";
    let text = |en: &'static str, ru: &'static str| if russian { ru } else { en };
    let change = available_change(report, russian);
    let reason = if report.elevation_required {
        Some(text("Administrator rights required.", "Нужны права администратора."))
    } else if !report.completed {
        Some(text("Cleanup did not finish", "Очистка не завершена"))
    } else if report.region_count == 0 {
        Some(text("No operations in the plan", "В плане нет операций"))
    } else {
        None
    };
    let mut lines = Vec::new();
    let summary = if let Some(status) = report.privileges_restore_status.filter(|&s| s != 0) {
        // The dashboard has only two lines. Keep the required action visible
        // even on a mixed report, with all counts and both errors in details.
        let error = text("Privileges not restored", "Права не восстановлены");
        let action = text("Restart Mem Reduct.", "Перезапустите утилиту.");
        lines.push(format!("{error} (NTSTATUS 0x{status:08X})."));
        lines.push(PreviewText::RestartCleanup.get(labels).to_owned());
        format!("{error}. {action}\r\n{}/{} · {change}", report.succeeded_count, report.region_count)
    } else if let Some(reason) = reason {
        lines.push(reason.to_owned());
        format!("{reason}\r\n{change}")
    } else {
        format!("{}\r\n{change}", counts(report, russian, false))
    };

    lines.push(counts(report, russian, true));
    lines.push(change);
    let reading = |bytes: Option<u64>| bytes.map_or_else(
        || PreviewText::Unavailable.get(labels).to_owned(), |value| amount(value, russian),
    );
    let before = report.memory_before.and_then(PhysicalMemory::checked);
    let after = report.memory_after.and_then(PhysicalMemory::checked);
    lines.push(format!("{} {} → {}",
        text("RAM available before and after", "Доступно RAM до и после"),
        reading(before.map(|m| m.available)), reading(after.map(|m| m.available))));
    if let Some((before, after)) = before.zip(after).filter(|(a, b)| a.total != b.total) {
        lines.push(format!("{} {} → {}",
            text("Total RAM before and after", "Всего RAM до и после"),
            amount(before.total, russian), amount(after.total, russian)));
    }
    lines.push(format!("{} {} → {}",
        text("RAM used before and after", "Занято RAM до и после"),
        reading(report.bytes_before), reading(report.bytes_after)));
    if report.failed_count > 0 && report.first_error != 0 {
        lines.push(format!("{} — NTSTATUS 0x{:08X}",
            text("First operation error", "Первая ошибка операции"), report.first_error));
    }
    if report.privileges_status != 0 {
        lines.push(format!("{} — NTSTATUS 0x{:08X}",
            text("Privilege request", "Запрос прав"), report.privileges_status));
    }
    for region in &report.regions {
        let name = region_name(labels, region.region);
        let result = if region.skipped() {
            text("skipped", "пропущено")
        } else if region.succeeded {
            text("completed", "выполнено")
        } else {
            text("failed", "ошибка")
        };
        let mut line = format!("0x{:02X} {name} — {result}", region.mask_bit());
        if region.status != 0 {
            line += &format!(" (NTSTATUS 0x{:08X})", region.status);
        }
        lines.push(line);
    }
    if let Some(volumes) = report.volume_flush {
        let (seen, flushed) = (volumes.volumes_seen, volumes.volumes_flushed);
        let (open, flush) = (volumes.open_failures, volumes.flush_failures);
        lines.push(if russian {
            format!("Сброшены буферы томов {flushed} из {seen} · ошибок открытия {open} · ошибок записи {flush}")
        } else {
            format!("Volumes flushed {flushed} of {seen} · open failures {open} · flush failures {flush}")
        });
        if let Some(error) = volumes.enumeration_error {
            lines.push(format!("{} — Win32 0x{:08X}",
                text("Volume enumeration error", "Ошибка перечисления томов"), error.code()));
        }
    }

    CleanupOutcome {
        warning: !report.is_success() || report.skipped_count > 0 || reason.is_some(),
        save_failed: false,
        summary,
        details: lines.join("\r\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g2_coordinator::{
        ActiveJob, AutoEvaluation, Coordinator, JobOutcome, ManualRequestResult,
    };
    use crate::g2_locale::LocaleCatalog;
    use crate::mask::{self, Region};
    use crate::plan::{
        self, CleanupRequest, CleanupSource, ExecutionContext, FakeBackend, FakeBehavior,
        STATUS_ACCESS_DENIED, STATUS_PRIVILEGE_NOT_HELD,
    };
    use crate::status::{AttemptOutcome, AutoPolicy};
    use crate::win::{STATUS_NOT_ALL_ASSIGNED, VolumeFlushReport, Win32Error};

    fn manual(mask: u32, mut backend: FakeBackend) -> CleanReport {
        plan::execute(&CleanupRequest::new(mask, CleanupSource::Manual).plan(), &mut backend)
    }

    fn russian() -> Labels {
        LocaleCatalog::parse("[Русский]\n017=Очистка\n").select(Some("ru"))
    }

    #[test]
    fn signed_availability_and_cli_release_are_independent() {
        let labels = Labels::english();
        let mut report = manual(mask::WORKING_SET, FakeBackend::all_success());
        for (before, after, change) in [
            (9 << 30, 7 << 30, "+2.00 GiB"),
            (0, 12 << 20, "−12.0 MiB"),
            (18, 18, "unchanged"),
            (1 << 30, (1 << 30) + 4096, "−4.0 KiB"),
            (u64::MAX, u64::MAX - 1, "+1 B"),
            (0, u64::MAX, "−16.00 EiB"),
            (u64::MAX, 0, "+16.00 EiB"),
        ] {
            report.set_test_used_memory(Some(before), Some(after));
            let result = cleanup_outcome(&labels, &report);
            assert!(!result.warning);
            assert_eq!(result.summary, format!("Completed 1 of 1\r\nAvailable RAM {change}"));
            assert!(result.details.contains(&format!("Available RAM {change}")));
            assert_eq!(report.bytes_released, Some(before.saturating_sub(after)));
            assert!(!result.details.contains("released"));
        }
    }

    #[test]
    fn changing_total_can_reverse_or_remove_the_used_byte_signal_in_both_ui_surfaces() {
        let mut report = manual(mask::WORKING_SET, FakeBackend::all_success());
        let labels = russian();
        let before = PhysicalMemory { total: 8 << 30, available: 2 << 30 };
        for (total, available, change, released) in [
            (10_u64, 3_u64, "+1,00 ГиБ", 0_u64),
            (6, 1, "−1,00 ГиБ", 1),
            (6, 2, "без изменений", 2),
        ] {
            report.set_memory_samples(Some(before), Some(PhysicalMemory {
                total: total << 30, available: available << 30,
            }));
            let result = cleanup_outcome(&labels, &report);
            assert!(!result.warning);
            assert_eq!(report.bytes_released, Some(released << 30));
            let expected = format!("Выполнено 1 из 1\r\nДоступная RAM {change}");
            assert_eq!(result.summary, expected);
            assert_eq!(result.notification_text(&labels), expected);
            assert!(result.details.contains(&format!("Доступно RAM до и после 2,00 ГиБ → {available},00 ГиБ")));
            assert!(result.details.contains(&format!("Всего RAM до и после 8,00 ГиБ → {total},00 ГиБ")));
        }
    }

    #[test]
    fn bad_or_absent_raw_readings_never_fall_back_to_the_change_in_used_ram() {
        let labels = Labels::english();
        let mut report = manual(mask::WORKING_SET, FakeBackend::all_success());
        let valid = Some(PhysicalMemory { total: 4096, available: 1024 });
        for invalid in [None, Some(PhysicalMemory { total: 0, available: 0 }),
                        Some(PhysicalMemory { total: 1, available: 2 })] {
            for (before, after) in [(valid, invalid), (invalid, valid)] {
                report.set_memory_samples(before, after);
                let result = cleanup_outcome(&labels, &report);
                assert!(result.summary.ends_with("Available RAM change unavailable"));
                assert!(result.details.contains("1.0 KiB"));
                assert!(result.details.contains(PreviewText::Unavailable.get(&labels)));
                assert!(!result.details.contains("Total RAM before and after"));
            }
        }
        report.set_memory_bounds(Some(10), Some(5));
        assert!(cleanup_outcome(&labels, &report).summary.ends_with("Available RAM change unavailable"));
    }

    #[test]
    fn a_missing_sample_never_turns_into_zero_or_erases_the_other_sample() {
        let labels = russian();
        let mut report = manual(mask::WORKING_SET, FakeBackend::all_success());
        for (before, after, expected) in [
            (None, None, "Нет данных → Нет данных"),
            (None, Some(1 << 30), "Нет данных → 1,00 ГиБ"),
            (Some(1 << 20), None, "1,0 МиБ → Нет данных"),
        ] {
            report.set_memory_bounds(before, after);
            let result = cleanup_outcome(&labels, &report);
            assert!(!result.warning);
            assert_eq!(result.summary, "Выполнено 1 из 1\r\nИзменение доступной RAM неизвестно");
            assert!(result.details.contains(expected), "{}", result.details);
            assert_eq!(report.bytes_released, None);
        }
        report.set_test_used_memory(Some(0), Some(0));
        let result = cleanup_outcome(&labels, &report);
        assert_eq!(result.summary, "Выполнено 1 из 1\r\nДоступная RAM без изменений");
    }

    #[test]
    fn a_skip_warns_in_the_gui_but_keeps_manual_and_auto_scheduler_success() {
        for source in [CleanupSource::Manual, CleanupSource::Auto] {
            let mut coordinator = Coordinator::new(AutoPolicy {
                interval_enabled: true, ..AutoPolicy::default()
            });
            let mut launch = |_: &ActiveJob| Ok(());
            let job = if source.is_auto() {
                let AutoEvaluation::Started { job } = coordinator.evaluate_auto(100, None, &mut launch)
                    else { panic!("expected an automatic job") };
                job
            } else {
                let ManualRequestResult::Started { job } = coordinator.request_manual(100, &mut launch)
                    else { panic!("expected a manual job") };
                job
            };
            let mut backend = FakeBackend::all_success();
            backend.set(Region::CombineMemoryLists, FakeBehavior::Skip);
            let plan = CleanupRequest::new(mask::DEFAULT, source).plan();
            let mut report = plan::execute(&plan, &mut backend);
            report.set_test_used_memory(Some(12 << 20), Some(0));
            assert!(report.is_success());
            let completion = coordinator.complete(
                JobOutcome::from_report(job.id, report, 200), 200, None, &mut launch,
            );
            assert_eq!(completion.accepted().unwrap().attempt_outcome, Some(AttemptOutcome::Success));
            let result = cleanup_outcome(&russian(), completion.report().unwrap());
            assert!(result.warning);
            assert_eq!(result.summary, "Выполнено 5 из 6 · пропущено 1\r\nДоступная RAM +12,0 МиБ");
            assert!(result.details.contains("пропущено 1 · ошибок 0"));
            assert!(result.details.contains("0x20 Объединение страниц памяти — пропущено (NTSTATUS 0xC00000BB)"));
            assert!(!result.details.contains("Первая ошибка"));
            assert_eq!(coordinator.auto_status().last_success_ms, Some(200));
            assert_eq!(coordinator.auto_status().consecutive_failures, 0);
        }
    }

    #[test]
    fn mixed_report_preserves_the_execution_order_and_all_errors_even_when_ram_falls() {
        let mut report = manual(mask::FULL, FakeBackend::mixed());
        report.set_test_used_memory(Some(1 << 30), Some(2 << 30));
        report.volume_flush = Some(VolumeFlushReport {
            volumes_seen: 5, volumes_opened: 4, volumes_flushed: 2,
            open_failures: 1, flush_failures: 2, first_error: Some(STATUS_ACCESS_DENIED as i32),
            enumeration_error: Some(Win32Error(5)),
        });
        let result = cleanup_outcome(&Labels::english(), &report);
        assert!(result.warning);
        assert_eq!(result.summary, "Completed 4 of 8 · 2 skipped · 2 failed\r\nAvailable RAM −1.00 GiB");
        assert!(result.details.contains("RAM used before and after 1.00 GiB → 2.00 GiB"));
        assert!(result.details.contains("First operation error — NTSTATUS 0xC0000022"));
        assert!(result.details.contains("Registry cache — failed (NTSTATUS 0xC0000061)"));
        assert!(result.details.contains("Volumes flushed 2 of 5 · open failures 1 · flush failures 2"));
        assert!(result.details.contains("Volume enumeration error — Win32 0x00000005"));
        let rows: Vec<_> = result.details.lines().filter(|line| line.starts_with("0x")).collect();
        assert_eq!(rows.len(), 8);
        for (row, region) in rows.iter().zip(Region::ORDER) {
            assert!(row.starts_with(&format!("0x{:02X} {} — ", region.bit(), region.name())), "{row}");
        }
    }

    #[test]
    fn empty_elevation_skipped_and_failed_reports_have_distinct_results() {
        let mut backend = FakeBackend::all_success();
        let empty = plan::execute(&CleanupRequest::new(mask::FREEZES, CleanupSource::Auto).plan(), &mut backend);
        let denied = plan::execute_with(
            &CleanupRequest::new(mask::DEFAULT, CleanupSource::Manual).plan(),
            &ExecutionContext { elevation_required: true, ..ExecutionContext::default() }, &mut backend,
        );
        assert!(backend.calls().is_empty());
        let skipped = manual(mask::WORKING_SET, FakeBackend::all_skip());
        let failed = manual(mask::WORKING_SET, FakeBackend::all_fail(STATUS_ACCESS_DENIED));
        for (report, first_line) in [
            (empty, "No operations in the plan"),
            (denied, "Administrator rights required."),
            (skipped, "Completed 0 of 1 · 1 skipped"),
            (failed, "Completed 0 of 1 · 1 failed"),
        ] {
            let result = cleanup_outcome(&Labels::english(), &report);
            assert!(result.warning);
            assert_eq!(result.summary, format!("{first_line}\r\nAvailable RAM change unavailable"));
            assert!(!result.details.contains("NTSTATUS 0x00000000"));
        }
    }

    #[test]
    fn privilege_diagnostic_and_restore_failure_do_not_change_region_counts() {
        let mut report = manual(mask::WORKING_SET, FakeBackend::all_success());
        report.privileges_status = STATUS_NOT_ALL_ASSIGNED as u32;
        report.set_test_used_memory(Some(0), Some(4096));
        let labels = russian();
        let result = cleanup_outcome(&labels, &report);
        assert!(!result.warning);
        assert!(result.details.contains("Запрос прав — NTSTATUS 0x00000107"));
        report.record_privilege_restore(STATUS_ACCESS_DENIED);
        let result = cleanup_outcome(&labels, &report);
        assert!(result.warning);
        assert_eq!(result.summary, "Права не восстановлены. Перезапустите утилиту.\r\n1/1 · Доступная RAM −4,0 КиБ");
        assert!(result.details.contains("Перезапустите Mem Reduct"));
        assert!(result.details.contains("Права не восстановлены (NTSTATUS 0xC0000022)"));
        assert!(result.details.contains("Выполнено 1 из 1 · пропущено 0 · ошибок 0"));
        assert!(!result.details.contains("Первая ошибка операции"));

        let mut mixed = manual(mask::FULL, FakeBackend::mixed());
        mixed.record_privilege_restore(STATUS_PRIVILEGE_NOT_HELD);
        let result = cleanup_outcome(&Labels::english(), &mixed);
        assert!(result.warning && result.summary.contains("Restart Mem Reduct"));
        assert!(result.details.contains("Privileges not restored (NTSTATUS 0xC0000061)"));
        assert!(result.details.contains("First operation error — NTSTATUS 0xC0000022"));
        assert!(result.details.contains("Completed 4 of 8 · 2 skipped · 2 failed"));
    }

    #[test]
    fn compact_summary_fits_the_tray_and_uses_preview_copy_in_every_shipped_language() {
        let catalog = LocaleCatalog::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bin/memreduct.lng")).unwrap();
        let mut report = manual(mask::FULL, FakeBackend::mixed());
        report.set_test_used_memory(Some(u64::MAX), Some(0));
        for language in catalog.language_names().chain(["English", "missing"]) {
            let labels = catalog.select(Some(language));
            let normal = cleanup_outcome(&labels, &report);
            assert!(normal.summary.starts_with(if labels.language() == "Русский" {
                "Выполнено 4 из 8"
            } else {
                "Completed 4 of 8"
            }));
            let mut blocked = report.clone();
            blocked.record_privilege_restore(STATUS_ACCESS_DENIED);
            for result in [normal, cleanup_outcome(&labels, &blocked)] {
                assert_eq!(result.summary.lines().count(), 2);
                assert!(result.summary.encode_utf16().count() < 256);
                assert!(!result.summary.contains('\0'));
                assert!(!result.details.contains('\0'));
            }
        }
    }
}
