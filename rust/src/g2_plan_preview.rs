//! Read-only desktop view of the same ordered plan used for CLI dry runs.
//! The caller supplies both the plan and an OS snapshot. A version check can
//! predict a skip, but only execution can report the actual outcome.

use crate::g2_host::region_label_id;
use crate::g2_locale::{Labels, PreviewText};
use crate::mask::{self, MaskSource, Region, WindowsMinimum};
use crate::plan::CleanupPlan;
use crate::win::WindowsVersion;

pub(crate) fn title(labels: &Labels) -> &'static str {
    if labels.language() == "Русский" { "План очистки" } else { "Cleanup plan" }
}

/// Shared with the region menus. This is only the OS gate, independent of
/// the rights of the process displaying the plan.
pub(crate) fn region_available(region: Region, version: Option<WindowsVersion>) -> bool {
    match region.minimum_windows() {
        WindowsMinimum::Vista => true,
        WindowsMinimum::Windows81 => version.is_some_and(WindowsVersion::is_windows_8_1_or_newer),
        WindowsMinimum::Windows10 => version.is_some_and(WindowsVersion::is_windows_10_or_newer),
    }
}

/// A malformed catalog label must not truncate the Win32 dialog and hide
/// the remaining operations, warnings or confirmation question.
pub(crate) fn region_name(labels: &Labels, region: Region) -> &str {
    let name = labels.text(region_label_id(region)).trim();
    // Unicode line/paragraph separators and explicit bidi overrides are not
    // char::is_control(). They can split a numbered row or reverse the status
    // or warning that follows it. Keep ordinary RTL text and direction marks.
    if name.is_empty() || name.chars().any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}')) {
        region.name()
    } else {
        name
    }
}

fn summary(plan: &CleanupPlan, russian: bool) -> String {
    let profile = plan.request.configured_mask;
    let requested = plan.requested_mask();
    let mut source = match plan.mask_source {
        // An absent key and an explicitly saved default are indistinguishable
        // at this layer. Neither is the planner's zero-mask fallback.
        MaskSource::Configured if profile == mask::DEFAULT => {
            if russian { format!("Набор по умолчанию 0x{profile:02X}") }
            else { format!("Default areas 0x{profile:02X}") }
        }
        MaskSource::Configured => {
            if russian { format!("Профиль 0x{profile:02X}") }
            else { format!("Profile 0x{profile:02X}") }
        }
        MaskSource::Requested => {
            if russian { format!("Выбрано 0x{requested:02X} (профиль 0x{profile:02X})") }
            else { format!("Selected 0x{requested:02X} (profile 0x{profile:02X})") }
        }
    };
    if plan.unknown_bits != 0 || plan.defaulted || plan.auto_filtered {
        let label = if russian { "план" } else { "plan" };
        source.push_str(&format!(" → {label} 0x{:02X}", plan.effective_mask));
    }
    let count = plan.regions.len();
    let noun = match (russian, count) {
        (true, 1) => "операция",
        (true, 2..=4) => "операции",
        (true, _) => "операций",
        (false, 1) => "operation",
        (false, _) => "operations",
    };
    format!("{source} · {count} {noun}")
}

/// Format the content common to the preview and the existing confirmation.
/// Buttons, elevation and consent belong to the host.
pub(crate) fn format_plan(
    labels: &Labels,
    plan: &CleanupPlan,
    version: Option<WindowsVersion>,
) -> String {
    let russian = labels.language() == "Русский";
    let mut lines = vec![summary(plan, russian)];
    let unknown = plan.unknown_bits;
    if unknown != 0 {
        lines.push(if russian {
            format!("Неизвестные биты 0x{unknown:X} исключены.")
        } else {
            format!("Unknown bits 0x{unknown:X} were ignored.")
        });
    }
    if plan.defaulted {
        lines.push(if russian {
            "Нет известных областей. Подставлен набор по умолчанию."
        } else {
            "No known areas selected. The default set was substituted."
        }.to_owned());
    }
    if plan.auto_filtered {
        lines.push(if russian {
            "Автоочистка исключила области, которые могут вызвать паузу."
        } else {
            "Automatic cleanup excluded areas that may cause a pause."
        }.to_owned());
    }
    if plan.is_empty() {
        return lines.join("\n");
    }

    lines.push(String::new());
    for (index, &region) in plan.regions.iter().enumerate() {
        let name = region_name(labels, region);
        let mut row = format!("{}. {name}", index + 1);
        if region.bit() & mask::FREEZES != 0 {
            row.push_str(" *");
        }
        if !region_available(region, version) {
            let minimum = match region.minimum_windows() {
                WindowsMinimum::Vista => "Vista",
                WindowsMinimum::Windows81 => "8.1",
                WindowsMinimum::Windows10 => "10",
            };
            let note = match (russian, version.is_some()) {
                (true, true) => "пропуск",
                (true, false) => "возможен пропуск",
                (false, true) => "will be skipped",
                (false, false) => "may be skipped",
            };
            let needs = if russian { "нужна" } else { "requires" };
            row.push_str(&format!(" — {note} ({needs} Windows {minimum}+)"));
        }
        lines.push(row);
    }
    if plan.effective_mask & (mask::MODIFIED_FILE_CACHE | mask::FREEZES) != 0 {
        lines.push(String::new());
    }
    if let Some(position) = plan.regions.iter().position(|region| region.bit() == mask::MODIFIED_FILE_CACHE) {
        let warning = if russian {
            "Сброс буферов томов может временно увеличить нагрузку на диск."
        } else {
            "Flushing volume buffers may temporarily increase disk activity."
        };
        let step = if russian { "Шаг" } else { "Step" };
        lines.push(format!("{step} {} · {warning}", position + 1));
    }
    if plan.effective_mask & mask::FREEZES != 0 {
        lines.push(format!("* {}", PreviewText::CleanupPause.get(labels)));
        if !plan.request.source.is_auto() && !plan.request.allow_standby {
            lines.push(if russian {
                "Ограничение автоочистки при ручном запуске не действует."
            } else {
                "The automatic cleanup restriction does not apply to manual runs."
            }.to_owned());
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g2_locale::{G2Settings, LocaleCatalog};
    use crate::output::cleanup_plan_output;
    use crate::plan::{CleanupRequest, CleanupSource};

    fn russian() -> Labels {
        LocaleCatalog::parse("[Русский]\n").select(Some("ru"))
    }

    fn version(major: u32, minor: u32) -> Option<WindowsVersion> {
        Some(WindowsVersion { major, minor, build: 0 })
    }

    #[test]
    fn nine_saved_dry_runs_match_the_desktop_plan_in_both_languages() {
        // reports/evidence/2026-12-26/sol-plan-dry-run.json. Reproduce the
        // profiles in memory, without a profile path, worker, lock or backend.
        let defaults: &[u32] = &[1, 2, 128, 4, 64, 32];
        let all: &[u32] = &[1, 2, 128, 16, 8, 4, 64, 32];
        let cases = [
            // Profile text, explicit mask, parsed mask, plan, ignored, fallback, ordered bits.
            (None,          0,    0xE7,  0xE7, 0,     false, defaults),
            (Some("0"),     0,    0,     0xE7, 0,     true,  defaults),
            (Some(""),      0,    0xE7,  0xE7, 0,     false, defaults),
            (Some("bad"),   0,    0,     0xE7, 0,     true,  defaults),
            (Some("0x100"), 0,    0x100, 0xE7, 0x100, true,  defaults),
            (Some("0x101"), 0,    0x101, 0x01, 0x100, false, &[1]),
            (Some("0x08"),  0,    0x08,  0x08, 0,     false, &[8]),
            (Some("0x80"),  0,    0x80,  0x80, 0,     false, &[128]),
            (Some("0x01"),  0xFF, 0x01,  0xFF, 0,     false, all),
        ];
        let languages = [Labels::english(), russian()];
        for (value, mask, configured, effective, unknown, fallback, bits) in cases {
            let settings = G2Settings::from_pairs(value.map(|s| ("ReductMask2", s)));
            let request = CleanupRequest {
                mask,
                configured_mask: settings.reduct_mask,
                source: CleanupSource::Manual,
                allow_standby: settings.allow_standby_list_cleanup,
            };
            let plan = request.plan();
            assert_eq!(settings.reduct_mask, configured, "{value:?}");
            assert_eq!(plan.effective_mask, effective, "{value:?}");
            assert_eq!(plan.unknown_bits, unknown, "{value:?}");
            assert_eq!(plan.defaulted, fallback, "{value:?}");
            assert_eq!(plan.regions.iter().map(|r| r.bit()).collect::<Vec<_>>(), bits);
            let cli = CleanupRequest { source: CleanupSource::Cli, ..request }.plan();
            assert_eq!(cleanup_plan_output(&plan, true), cleanup_plan_output(&cli, true));

            for labels in &languages {
                let text = format_plan(labels, &plan, version(10, 0));
                let ru = labels.language() == "Русский";
                let has = |en, ru_text| text.contains(if ru { ru_text } else { en });
                assert!(text.contains(&format!("0x{effective:02X}")), "{text}");
                assert!(text.contains(&format!("0x{configured:02X}")), "{text}");
                assert_eq!(has("Selected 0x", "Выбрано 0x"), mask != 0, "{text}");
                assert_eq!(has("Default areas", "Набор по умолчанию"), configured == 0xE7, "{text}");
                assert_eq!(has("substituted", "Подставлен"), fallback, "{text}");
                assert_eq!(has("Unknown bits 0x100", "Неизвестные биты 0x100"), unknown != 0, "{text}");
                assert_eq!(has("disk activity", "нагрузку на диск"), bits.contains(&128), "{text}");
                let pause = bits.contains(&8) || bits.contains(&16);
                assert_eq!(text.contains(PreviewText::CleanupPause.get(labels)), pause, "{text}");
                assert_eq!(has("automatic cleanup restriction", "Ограничение автоочистки"), pause, "{text}");
                let rows = text.split("\n\n").nth(1).unwrap();
                assert_eq!(rows.lines().count(), bits.len());
                for (i, (&region, row)) in plan.regions.iter().zip(rows.lines()).enumerate() {
                    let name = if ru { labels.text(region_label_id(region)) } else { region.name() };
                    assert!(row.starts_with(&format!("{}. {name}", i + 1)), "{text}");
                }
            }
        }
    }

    #[test]
    fn only_os_gated_rows_warn_about_skips_and_all_rows_stay_in_order() {
        let plan = CleanupRequest::new(0xFF, CleanupSource::Manual).plan();
        let original = plan.clone();
        for (os, skips) in [
            (version(6, 2), 2), (version(6, 3), 1), (version(6, 4), 0),
            (version(10, 0), 0), (None, 2),
        ] {
            let text = format_plan(&Labels::english(), &plan, os);
            assert_eq!(text.matches("skipped").count(), skips, "{text}");
            assert_eq!(text.matches("may be skipped").count(), if os.is_none() { 2 } else { 0 });
            assert_eq!(text.contains("(requires Windows 8.1+)"), skips == 2);
            assert_eq!(text.contains("(requires Windows 10+)"), skips > 0);
            let ru = format_plan(&russian(), &plan, os);
            assert_eq!(ru.matches("пропуск").count(), skips, "{ru}");
            assert_eq!(ru.contains("возможен пропуск"), os.is_none());
            assert!(ru.contains("7. Кэш реестра") && ru.contains("8. Объединение страниц памяти"));
            assert_eq!(plan, original);
        }
    }

    #[test]
    fn single_area_overrides_the_profile_and_keeps_the_pause_warning() {
        let request = CleanupRequest {
            configured_mask: 0x100, allow_standby: true,
            ..CleanupRequest::new(0x10, CleanupSource::Cmdline)
        };
        let labels = russian();
        let text = format_plan(&labels, &request.plan(), None);
        assert_eq!(title(&labels), "План очистки");
        assert!(text.contains("Выбрано 0x10 (профиль 0x100) · 1 операция"));
        assert!(text.contains("1. Изменённые страницы *"));
        assert!(text.contains(PreviewText::CleanupPause.get(&labels)));
        assert!(!text.contains("автоочистки"));
        assert!(!text.contains("Неизвестные") && !text.contains("Подставлен"));
    }

    #[test]
    fn empty_filtered_plan_is_not_resubmitted_as_a_zero_request() {
        let plan = CleanupRequest::new(0x18, CleanupSource::Auto).plan();
        let labels = Labels::english();
        let text = format_plan(&labels, &plan, None);
        assert_eq!(title(&labels), "Cleanup plan");
        assert!(text.contains("plan 0x00 · 0 operations"));
        assert!(text.contains("Automatic cleanup excluded"));
        assert!(!text.contains("substituted") && !text.contains("1. "));
        assert!(!text.contains(PreviewText::CleanupPause.get(&labels)));
    }

    #[test]
    fn region_labels_keep_native_rtl_text_but_cannot_split_or_reverse_a_warning() {
        let plan = CleanupRequest::new(0x03, CleanupSource::Manual).plan();
        let catalog = LocaleCatalog::parse("[العربية]\n091=الذاكرة\n092=Name\u{202e}error\n");
        let text = format_plan(&catalog.select(Some("ar")), &plan, version(10, 0));
        assert!(text.contains("1. الذاكرة\n2. System file cache"));
        for separator in ['\u{2028}', '\u{2029}'] {
            let catalog = LocaleCatalog::parse(&format!("[Română]\n091=One{separator}Two\n"));
            let labels = catalog.select(Some("ro"));
            assert_eq!(region_name(&labels, Region::WorkingSet), Region::WorkingSet.name());
        }
    }

    #[test]
    fn catalog_labels_cannot_hide_following_operations_and_warnings() {
        let labels = LocaleCatalog::parse("[Русский]\n091=Тест\n092=\0bad\n").select(Some("ru"));
        let plan = CleanupRequest::new(0x83, CleanupSource::Manual).plan();
        let text = format_plan(&labels, &plan, None);
        assert!(text.contains("1. Тест"));
        assert!(!text.contains('\0'));
        assert!(text.contains("2. System file cache"));
        assert!(text.contains("3. Кэш изменённых файлов"));
        assert!(text.contains("нагрузку на диск"));
    }
}
