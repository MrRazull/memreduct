//! G2 pure icon/tray model: `IconKey`, UTF-16 tooltip/9-row diffs and the
//! `Shell_NotifyIconW` state machine.
//!
//! Mirrors `reports/g2-ui-design.md` §2 ("HICON и кеши") and acceptance rows
//! M5/M11/M12. This module is pure: no Win32, no GDI, no wall clock and no
//! `unsafe`. The host supplies a [`TraySink`] (real `Shell_NotifyIconW` or a
//! fake) and monotonic milliseconds (`GetTickCount64` or a fake clock).
//!
//! Invariants (each is covered by a unit test):
//! * an icon already accepted by the shell is never destroyed before a later
//!   `NIM_ADD`/`NIM_MODIFY` succeeds; only a pending icon that the shell never
//!   accepted may be released early;
//! * an unavailable or degenerate reading never overwrites the last good
//!   metric, so a failed snapshot cannot make the icon drop to 0 %;
//! * failed shell writes are retried after 1, 2 and 5 s and then every 30 s;
//!   a failed `NIM_MODIFY` schedules a full `NIM_ADD`; `TaskbarCreated` also
//!   forces `NIM_ADD` but clears the retry count;
//! * while registration is confirmed, unchanged [`IconKey`] and tooltip
//!   require no shell write; the 9 list rows are diffed through [`RowDiff`].

use crate::output::format_bytes_size;
use crate::g2_timer::{SnapshotKind, TimerCycle, TimerMode};
use crate::status::{MemoryMetrics, MemoryMonitor, MemorySnapshot, Reading, Sample};
use std::fmt::Write;
use std::sync::OnceLock;

/// `NOTIFYICONDATAW.szTip` is 128 WCHAR including the terminator.
pub const TOOLTIP_MAX_UNITS: usize = 127;

/// Number of value rows in the main window list: 3 metrics x (usage, free,
/// total), in the order used by `src/main.c:987-1035`.
pub const LIST_ROW_COUNT: usize = 9;

/// Retry delays after consecutive failed shell writes, milliseconds.
/// First failure -> 1 s, second -> 2 s, third -> 5 s, then 30 s forever.
pub const RETRY_DELAYS_MS: [u64; 4] = [1_000, 2_000, 5_000, 30_000];

/// `COLORREF` in the Windows byte order `0x00BBGGRR` (the C `RGB()` macro).
pub type ColorRef = u32;

/// Default colours from `src/main.h:36-39`.
pub const TRAY_COLOR_TEXT: ColorRef = 0x00FF_FFFF;
pub const TRAY_COLOR_BG: ColorRef = 0x0040_8000;
pub const TRAY_COLOR_WARNING: ColorRef = 0x0040_80FF;
pub const TRAY_COLOR_DANGER: ColorRef = 0x0024_1CEC;

/// Resolve the two visible inks for both the actual icon and the settings
/// samples. An alert applied to the background forces an opaque icon.
pub(crate) fn tray_colors(
    text: ColorRef, background: ColorRef, alert: Option<ColorRef>, change_background: bool,
    transparent: bool,
) -> (ColorRef, ColorRef, bool) {
    match alert {
        Some(color) if change_background => (text, color, false),
        Some(color) => (color, background, transparent),
        None => (text, background, transparent),
    }
}

/// WCAG contrast of two opaque sRGB COLORREFs. The high (reserved) byte is
/// deliberately ignored. A transparent taskbar has no known background.
#[cfg(any(feature = "gui", test))]
pub(crate) fn contrast_ratio(a: ColorRef, b: ColorRef) -> f64 {
    fn luminance(color: ColorRef) -> f64 {
        let channel = |shift| {
            let c = f64::from((color >> shift) & 0xFFu32) / 255.0;
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
    }
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Delay before the next attempt after the `failed_attempts`-th consecutive
/// failure (1-based): 1 -> 1 s, 2 -> 2 s, 3 -> 5 s, 4+ -> 30 s.
#[must_use]
pub fn retry_delay_ms(failed_attempts: u32) -> u64 {
    match failed_attempts {
        0 | 1 => RETRY_DELAYS_MS[0],
        2 => RETRY_DELAYS_MS[1],
        3 => RETRY_DELAYS_MS[2],
        _ => RETRY_DELAYS_MS[3],
    }
}

// ---------------------------------------------------------------------------
// IconKey: everything that makes a new HICON necessary
// ---------------------------------------------------------------------------

/// Font part of [`IconKey`]. Mirrors the C `LOGFONT` fields used for the tray:
/// face name, `lfHeight` (negative = character height) and `lfWeight`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FontKey {
    pub face: String,
    pub height: i32,
    pub weight: u32,
}

/// Default tray font: C `_app_fontinit`, `Lucida Console` 8 pt, `FW_NORMAL`
/// (`src/main.c:767-783`). The height is `_r_dc_fontsizetoheight(8, dpi)`.
#[must_use]
pub fn tray_font_height(dpi: u32) -> i32 {
    // _r_calc_multipledivide(8, dpi, 72) with rounding to nearest, negated.
    let height = (8 * u64::from(dpi) + 36) / 72;
    -(height as i32)
}

impl FontKey {
    /// C tray font defaults for the given DPI.
    #[must_use]
    pub fn tray_default(dpi: u32) -> Self {
        Self { face: "Lucida Console".to_owned(), height: tray_font_height(dpi), weight: 400 }
    }
}

impl Default for FontKey {
    fn default() -> Self {
        Self::tray_default(96)
    }
}

/// Raw icon/tray settings, named after the C INI keys (without the `Tray`
/// prefix where the meaning is obvious). The settings loader owns reading INI;
/// this struct only carries the resolved snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconSettings {
    /// `TrayColorText` (default `TRAY_COLOR_TEXT`).
    pub text_color: ColorRef,
    /// `TrayColorBg` (default `TRAY_COLOR_BG`).
    pub bg_color: ColorRef,
    /// `TrayColorWarning`.
    pub warning_color: ColorRef,
    /// `TrayColorDanger`.
    pub danger_color: ColorRef,
    /// `TrayLevelWarning`, 0..=100 (C clamps to this range).
    pub warning_threshold: u32,
    /// `TrayLevelDanger`, 0..=100 (C clamps to this range).
    pub danger_threshold: u32,
    /// `TrayChangeBg` (default TRUE).
    pub tray_change_bg: bool,
    /// `TrayUseTransparency` (default FALSE).
    pub tray_use_transparency: bool,
    /// `TrayShowBorder` (default FALSE).
    pub tray_show_border: bool,
    /// `TrayRoundCorners` (default FALSE).
    pub tray_round_corners: bool,
    /// `TrayUseAntialiasing` (default FALSE).
    pub tray_use_antialiasing: bool,
    /// DPI of the taskbar (`Shell_TrayWnd`), not of the hidden window.
    pub dpi: u32,
    /// Dark theme. Deliberately part of the key even though the current C
    /// drawing does not depend on it (design §2 "DPI/тема").
    pub dark: bool,
    /// Tray font snapshot.
    pub font: FontKey,
}

impl Default for IconSettings {
    /// C defaults (`main.h:30-39`, `main.c:767-783`) at 96 DPI, light theme.
    fn default() -> Self {
        Self {
            text_color: TRAY_COLOR_TEXT,
            bg_color: TRAY_COLOR_BG,
            warning_color: TRAY_COLOR_WARNING,
            danger_color: TRAY_COLOR_DANGER,
            warning_threshold: 70,
            danger_threshold: 90,
            tray_change_bg: true,
            tray_use_transparency: false,
            tray_show_border: false,
            tray_round_corners: false,
            tray_use_antialiasing: false,
            dpi: 96,
            dark: false,
            font: FontKey::tray_default(96),
        }
    }
}

impl IconSettings {
    /// Defaults with the DPI-dependent font height recalculated for `dpi`.
    #[must_use]
    pub fn for_dpi(dpi: u32) -> Self {
        let mut settings = Self { dpi, ..Self::default() };
        settings.font = FontKey::tray_default(dpi);
        settings
    }
}

/// Key of one rendered tray icon.
///
/// The key contains the displayed `percent` (the *last good* value, never a
/// substitute zero), the DPI/theme, resolved warning/danger flags, the raw
/// colours and every tray rendering flag, plus the font. If it changes, the
/// host must build a new HICON; if it does not change, no new HICON is needed.
///
/// `warning`/`danger` are computed from the thresholds in [`IconSettings`],
/// but the raw threshold values are not part of the key: changing a threshold
/// without changing a flag does not alter the picture and does not rebuild the
/// icon. The effective colours are resolved by [`IconKey::paint_spec`], which
/// mirrors the C override in `_app_iconcreate` (`src/main.c:852-866`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IconKey {
    /// Last good physical-memory percent (`None` = no valid value seen yet).
    pub percent: Option<u32>,
    /// DPI of the taskbar.
    pub dpi: u32,
    /// Dark theme.
    pub dark: bool,
    /// `percent >= warning_threshold` (also true while in the danger zone).
    pub warning: bool,
    /// `percent >= danger_threshold`.
    pub danger: bool,
    /// Raw `TrayColorText`.
    pub text_color: ColorRef,
    /// Raw `TrayColorBg`.
    pub bg_color: ColorRef,
    /// Raw `TrayColorWarning`.
    pub warning_color: ColorRef,
    /// Raw `TrayColorDanger`.
    pub danger_color: ColorRef,
    /// Raw `TrayChangeBg`.
    pub tray_change_bg: bool,
    /// Raw `TrayUseTransparency`.
    pub tray_use_transparency: bool,
    /// `TrayShowBorder`.
    pub tray_show_border: bool,
    /// `TrayRoundCorners`.
    pub tray_round_corners: bool,
    /// `TrayUseAntialiasing`.
    pub tray_use_antialiasing: bool,
    /// Tray font.
    pub font: FontKey,
}

impl IconKey {
    /// Build a key from the current settings and the last good percent.
    ///
    /// The C thresholds are clamped to `0..=100` (`_app_getwarningvalue`,
    /// `_app_getdangervalue`). `None` is never warning or danger and is not
    /// turned into zero.
    #[must_use]
    pub fn from_settings(settings: &IconSettings, percent: Option<u32>) -> Self {
        let warning_threshold = settings.warning_threshold.min(100);
        let danger_threshold = settings.danger_threshold.min(100);
        let warning = percent.is_some_and(|p| p >= warning_threshold);
        let danger = percent.is_some_and(|p| p >= danger_threshold);
        Self {
            percent,
            dpi: settings.dpi,
            dark: settings.dark,
            warning,
            danger,
            text_color: settings.text_color,
            bg_color: settings.bg_color,
            warning_color: settings.warning_color,
            danger_color: settings.danger_color,
            tray_change_bg: settings.tray_change_bg,
            tray_use_transparency: settings.tray_use_transparency,
            tray_show_border: settings.tray_show_border,
            tray_round_corners: settings.tray_round_corners,
            tray_use_antialiasing: settings.tray_use_antialiasing,
            font: settings.font.clone(),
        }
    }

    /// Effective paint inputs after the warning/danger override
    /// (`src/main.c:852-866`).
    #[must_use]
    pub fn paint_spec(&self) -> IconPaint {
        let alert = if self.danger { Some(self.danger_color) } else { self.warning.then_some(self.warning_color) };
        let (text_color, bg_color, transparent) = tray_colors(
            self.text_color, self.bg_color, alert, self.tray_change_bg, self.tray_use_transparency,
        );
        IconPaint {
            text_color,
            bg_color,
            transparent,
            border: self.tray_show_border,
            round_corners: self.tray_round_corners,
            antialiasing: self.tray_use_antialiasing,
            font: self.font.clone(),
        }
    }
}

/// Effective paint inputs derived from an [`IconKey`]. The GDI layer draws
/// with these; it must not reimplement the warning/danger colour policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconPaint {
    /// Final text colour.
    pub text_color: ColorRef,
    /// Final background colour.
    pub bg_color: ColorRef,
    /// Final transparency flag (forced off when the background turns alert).
    pub transparent: bool,
    /// Draw a border.
    pub border: bool,
    /// Rounded corners.
    pub round_corners: bool,
    /// ClearType/antialiased font quality.
    pub antialiasing: bool,
    /// Font to draw the percent with.
    pub font: FontKey,
}

// ---------------------------------------------------------------------------
// Values, tooltip and the nine list rows
// ---------------------------------------------------------------------------

/// One metric as last successfully displayed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayMetric {
    /// Whole-percent usage from G1 (`MemoryMetrics::usage_percent`).
    pub percent: u32,
    /// Available/free bytes (`MemoryMetrics::available_bytes`).
    pub free_bytes: u64,
    /// Total bytes.
    pub total_bytes: u64,
}

impl TrayMetric {
    /// A reading is usable only when it is `Available` **and** has a percent.
    /// `Unavailable`, `ApiError`, and an `Available` reading with a zero total
    /// are not usable and must not replace the last good value.
    #[must_use]
    pub fn from_reading(reading: &Reading<MemoryMetrics>) -> Option<Self> {
        let metrics = reading.as_ref()?;
        Self::from_value(metrics)
    }

    fn from_value(metrics: &MemoryMetrics) -> Option<Self> {
        let percent = metrics.usage_percent?;
        Some(Self { percent, free_bytes: metrics.available_bytes, total_bytes: metrics.total_bytes })
    }
}

/// Last good display values for the three metrics shown in the tray.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrayValues {
    /// Physical memory.
    pub physical: Option<TrayMetric>,
    /// Pagefile.
    pub pagefile: Option<TrayMetric>,
    /// System working set (cache).
    pub system_cache: Option<TrayMetric>,
}

fn merge_metric(slot: &mut Option<TrayMetric>, next: Option<TrayMetric>) -> bool {
    match next {
        Some(next) if *slot != Some(next) => {
            *slot = Some(next);
            true
        }
        _ => false,
    }
}

impl TrayValues {
    /// Merge a snapshot into the last good values.
    ///
    /// Each metric is updated only from a usable reading; an invalid snapshot
    /// leaves the previous value untouched (it never becomes `0`). A real
    /// `Some(0)` is accepted. Returns `true` if any displayed value changed.
    pub fn observe(&mut self, snapshot: &MemorySnapshot) -> bool {
        let mut changed = false;
        changed |= merge_metric(&mut self.physical, TrayMetric::from_reading(&snapshot.physical));
        changed |= merge_metric(&mut self.pagefile, TrayMetric::from_reading(&snapshot.pagefile));
        changed |= merge_metric(&mut self.system_cache, TrayMetric::from_reading(&snapshot.system_cache));
        changed
    }

    /// Last good physical percent, if any.
    #[must_use]
    pub fn physical_percent(&self) -> Option<u32> {
        self.physical.map(|metric| metric.percent)
    }
}

/// Localised tooltip labels: C `IDS_GROUP_1..3` ("Physical memory",
/// "Pagefile", "System working set" in the English resource).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TooltipLabels {
    pub physical: String,
    pub pagefile: String,
    pub system_cache: String,
    /// Text used instead of a value when no good value is known yet, e.g.
    /// "n/a". The locale loader may localise it.
    pub unknown: String,
    /// Preview-only fields use Russian for that catalog and English otherwise.
    pub russian: bool,
}

impl Default for TooltipLabels {
    fn default() -> Self {
        Self {
            physical: "Physical memory".to_owned(),
            pagefile: "Pagefile".to_owned(),
            system_cache: "System working set".to_owned(),
            unknown: "n/a".to_owned(),
            russian: false,
        }
    }
}

/// Prefix `text`'s UTF-16 encoding to at most `max_units` code units without
/// splitting a surrogate pair. The result is always valid UTF-16.
#[must_use]
pub fn utf16_prefix(text: &str, max_units: usize) -> Vec<u16> {
    let mut units: Vec<u16> = text.encode_utf16().take(max_units).collect();
    if let Some(&last) = units.last() {
        // A valid UTF-16 prefix may end in a high surrogate only when the
        // limit cut a pair in half. Drop that half rather than break it.
        if (0xD800..=0xDBFF).contains(&last) {
            units.pop();
        }
    }
    units
}

// Compare exactly the inputs used by the four-line tooltip. The monitor
// still records every sample (including byte counts and timestamps).
#[derive(PartialEq, Eq)]
struct TooltipReadings {
    percents: [Option<u32>; 3],
    empty_pagefile: bool,
    headroom: Option<u64>,
    stale_ms: [Option<u64>; 4],
}

impl TooltipReadings {
    fn read(monitor: &MemoryMonitor) -> Option<Self> {
        // Until the first attempt we show the legacy three-line placeholder.
        monitor.physical.latest()?;
        let now = monitor.now_ms;
        let channels = [&monitor.physical, &monitor.pagefile, &monitor.system_cache];
        Some(Self {
            percents: channels.map(|m| m.value().and_then(|v| v.usage_percent)),
            empty_pagefile: monitor.pagefile.value().is_some_and(|m| m.total_bytes == 0),
            headroom: monitor.commit.value().map(|m| m.available_bytes),
            stale_ms: [
                monitor.physical.stale_age_ms(now),
                monitor.pagefile.stale_age_ms(now),
                monitor.system_cache.stale_age_ms(now),
                monitor.commit.stale_age_ms(now),
            ],
        })
    }
}

/// Tray tooltip payload: UTF-16 code units without a terminating NUL, at most
/// [`TOOLTIP_MAX_UNITS`] units. The host copies them into `szTip` and appends
/// NUL.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tooltip {
    units: Vec<u16>,
}

impl Tooltip {
    /// Truncate arbitrary text to a safe `szTip` payload.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        Self { units: utf16_prefix(text, TOOLTIP_MAX_UNITS) }
    }

    /// Build the C tooltip shape `"%s: N%\r\n%s: N%\r\n%s: N%"` from the last
    /// good values. A missing value is replaced by `labels.unknown`, not 0.
    #[must_use]
    pub fn from_values(labels: &TooltipLabels, values: &TrayValues) -> Self {
        let text = format!(
            "{}: {}\r\n{}: {}\r\n{}: {}",
            labels.physical,
            format_percent(values.physical.map(|metric| metric.percent), &labels.unknown),
            labels.pagefile,
            format_percent(values.pagefile.map(|metric| metric.percent), &labels.unknown),
            labels.system_cache,
            format_percent(values.system_cache.map(|metric| metric.percent), &labels.unknown),
        );
        Self::from_text(&text)
    }

    /// Do not let a long translation push a stale marker or the fourth
    /// measurement past the shell's 127-unit limit. Compact labels preserve
    /// all four values, including an explicit successful empty pagefile.
    fn set_readings(&mut self, labels: &TooltipLabels, readings: &TooltipReadings) {
        let ru = labels.russian;
        let missing = if ru { "н/д" } else { "n/a" };
        let long = [&*labels.physical, &*labels.pagefile, &*labels.system_cache,
            if ru { "Запас до лимита" } else { "Commit headroom" }];
        let short = if ru { ["ОЗУ", "Подкачка", "Кэш", "Запас"] }
            else { ["RAM", "Pagefile", "Cache", "Headroom"] };
        let mut text = String::with_capacity(192);
        let mut render = |names: [&str; 4]| {
            text.clear();
            for (i, name) in names.into_iter().enumerate() {
                if i > 0 { text.push_str("\r\n"); }
                text.push_str(name);
                text.push_str(": ");
                if i == 3 {
                    match readings.headroom {
                        Some(bytes) => text.push_str(&memory_amount(bytes, ru)),
                        None => text.push_str(missing),
                    }
                } else if i == 1 && readings.empty_pagefile {
                    text.push_str(if ru { "нет" } else { "none" });
                } else if let Some(percent) = readings.percents[i] {
                    let _ = write!(text, "{percent}%");
                    if i == 2 { text.push_str(if ru { " от пика" } else { " of peak" }); }
                } else {
                    text.push_str(missing);
                }
                if let Some(age) = readings.stale_ms[i] {
                    text.push_str(" · ");
                    text.push_str(&stale_text(age, ru));
                }
            }
            self.units.clear();
            self.units.extend(text.encode_utf16().take(TOOLTIP_MAX_UNITS + 1));
            self.units.len() <= TOOLTIP_MAX_UNITS
        };
        // One UTF-16 unit maps to at most three UTF-8 bytes. Avoid copying
        // arbitrary-length catalog entries that cannot possibly fit.
        if long.iter().all(|name| name.len() <= 3 * TOOLTIP_MAX_UNITS) && render(long) {
            return;
        }
        if !render(short) {
            self.units.truncate(TOOLTIP_MAX_UNITS);
            if matches!(self.units.last().copied(), Some(0xD800..=0xDBFF)) {
                self.units.pop();
            }
        }
    }

    /// UTF-16 code units without a terminator.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        &self.units
    }

    /// Number of UTF-16 code units.
    #[must_use]
    pub fn len(&self) -> usize {
        self.units.len()
    }

    /// True for an empty tooltip.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Lossy Rust string (for diagnostics and tests only; the shell payload is
    /// compared as UTF-16 code units).
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf16_lossy(&self.units)
    }
}

impl std::fmt::Display for Tooltip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text())
    }
}

fn format_percent(value: Option<u32>, unknown: &str) -> String {
    match value {
        Some(percent) => format!("{percent}%"),
        None => unknown.to_owned(),
    }
}

/// Shared IEC units. A positive sub-MiB headroom must not round to zero.
pub(crate) fn memory_amount(bytes: u64, russian: bool) -> String {
    let units = if russian { ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ", "ПиБ", "ЭиБ"] }
        else { ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] };
    let mut value = bytes as f64;
    let mut index = 0;
    while value >= 1024.0 && index + 1 < units.len() {
        value /= 1024.0;
        index += 1;
    }
    let digits = match index { 0 => 0, 1 | 2 => 1, _ => 2 };
    let amount = format!("{value:.digits$} {}", units[index]);
    if russian { amount.replace('.', ",") } else { amount }
}

pub(crate) fn stale_text(age: u64, russian: bool) -> String {
    let (value, en, ru) = match age / 1000 {
        s @ 0..=59 => (s, "s", "с"),
        s @ 60..=3599 => (s / 60, "m", "м"),
        s @ 3600..=86_399 => (s / 3600, "h", "ч"),
        s => (s / 86_400, "d", "д"),
    };
    let value = if value > 99 { "99+".to_owned() } else { value.to_string() };
    if russian { format!("устар. {value}{ru}") } else { format!("stale {value}{en}") }
}

/// One value row of the 9-row list. The static row label and the group header
/// are owned by the host; this is the part that changes every tick.
///
/// Equality of `text` is exact and therefore equivalent to equality of its
/// UTF-16 encoding. `percent` is the C `lParam` used for warning/danger text
/// colouring; it is `None` when no good value is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    /// Text of the value column.
    pub text: String,
    /// Percent attached to the row for colouring.
    pub percent: Option<u32>,
}

/// The nine value rows in C order:
/// `physical [usage, available, total]`, `pagefile [...]`, `cache [...]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRows {
    rows: [ListRow; LIST_ROW_COUNT],
}

impl ListRows {
    /// Build all nine rows from the last good values. Missing metrics render
    /// `labels.unknown` and have no percent instead of a fabricated zero.
    #[must_use]
    pub fn from_values(labels: &TooltipLabels, values: &TrayValues) -> Self {
        let rows = std::array::from_fn(|index| {
            let metric = match index / 3 {
                0 => values.physical,
                1 => values.pagefile,
                _ => values.system_cache,
            };
            match metric {
                Some(metric) => {
                    let text = match index % 3 {
                        0 => format!("{}%", metric.percent),
                        1 => format_bytes_size(metric.free_bytes),
                        _ => format_bytes_size(metric.total_bytes),
                    };
                    ListRow { text, percent: Some(metric.percent) }
                }
                None => ListRow { text: labels.unknown.clone(), percent: None },
            }
        });
        Self { rows }
    }

    /// Borrow the fixed-size row array.
    #[must_use]
    pub fn as_array(&self) -> &[ListRow; LIST_ROW_COUNT] {
        &self.rows
    }

    /// Iterate rows in C order.
    pub fn iter(&self) -> std::slice::Iter<'_, ListRow> {
        self.rows.iter()
    }

    /// Rows whose text or colour percent differ between `self` and `newer`.
    #[must_use]
    pub fn diff(&self, newer: &Self) -> RowDiff {
        RowDiff::between(self, newer)
    }
}

impl<'a> IntoIterator for &'a ListRows {
    type Item = &'a ListRow;
    type IntoIter = std::slice::Iter<'a, ListRow>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

/// Bitmask of changed rows (bit `i` = row `i`). A host sends only these rows
/// to the list view; an empty diff needs no UI work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RowDiff {
    bits: u16,
}

impl RowDiff {
    /// No changed rows (const-friendly for tests and static defaults).
    pub const EMPTY: Self = Self { bits: 0 };

    /// Compare two row sets field by field (text + colour percent).
    #[must_use]
    pub fn between(old: &ListRows, new: &ListRows) -> Self {
        let mut bits = 0u16;
        for (index, (old_row, new_row)) in old.rows.iter().zip(new.rows.iter()).enumerate() {
            if old_row != new_row {
                bits |= 1 << index;
            }
        }
        Self { bits }
    }

    /// True when no row changed.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// True when row `index` (0..9) changed; out-of-range is always false.
    #[must_use]
    pub fn contains(self, index: usize) -> bool {
        index < LIST_ROW_COUNT && (self.bits & (1 << index)) != 0
    }

    /// Raw bitmask (bit `i` = row `i`).
    #[must_use]
    pub fn bits(self) -> u16 {
        self.bits
    }

    /// Number of changed rows.
    #[must_use]
    pub fn len(self) -> u32 {
        self.bits.count_ones()
    }

    /// Iterate changed row indices in ascending order.
    pub fn iter(self) -> impl Iterator<Item = usize> {
        (0..LIST_ROW_COUNT).filter(move |&index| self.contains(index))
    }

    /// All nine rows changed (first fill of the list).
    #[must_use]
    pub fn all() -> Self {
        Self { bits: (1 << LIST_ROW_COUNT) - 1 }
    }
}

// ---------------------------------------------------------------------------
// Shell notification state machine
// ---------------------------------------------------------------------------

/// Handle of an HICON created by the host. Pure data: the host maps it to the
/// real `HICON`. Token identity is what lets tests assert lifetime ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IconToken(pub u64);

/// Desired shell operation. `NONE` is the absence of any write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayChange {
    /// The shell already has the desired icon and tooltip (or the tray is
    /// hidden and already removed).
    None,
    /// `NIM_ADD` with the current icon and full tooltip.
    Add,
    /// `NIM_MODIFY` with the current icon and full tooltip. Even if only the
    /// tooltip changed, the full payload is sent.
    Modify,
    /// `NIM_DELETE` (tray hidden / exit).
    Delete,
}

impl TrayChange {
    /// Pure decision table for the four operations.
    ///
    /// * no icon in the shell, tray wanted -> `ADD`;
    /// * icon in the shell, tray not wanted -> `DELETE`;
    /// * icon in the shell, tray wanted, key and/or tooltip changed -> `MODIFY`;
    /// * otherwise -> `NONE`.
    ///
    /// `TaskbarCreated` is not a changed flag: the presenter clears its cache,
    /// so the next decision is `ADD` (full resend) even when nothing else
    /// changed.
    #[must_use]
    pub fn decide(shell_has_icon: bool, want_visible: bool, icon_changed: bool, tooltip_changed: bool) -> Self {
        match (shell_has_icon, want_visible) {
            (false, true) => Self::Add,
            (true, false) => Self::Delete,
            (true, true) if icon_changed || tooltip_changed => Self::Modify,
            _ => Self::None,
        }
    }

    /// True for [`TrayChange::None`].
    #[must_use]
    pub fn is_none(self) -> bool {
        self == Self::None
    }
}

/// Operations the host provides to the state machine. The real implementation
/// lives in `win::gui` and calls `CreateIconIndirect`, `Shell_NotifyIconW` and
/// `DestroyIcon`; tests use a fake sink that records the call order.
pub trait TraySink {
    /// Build an HICON for `key` and return its token, or `None` when rendering
    /// failed. A failed render must not be cached: the presenter retries it
    /// with the same failure backoff as a failed shell write.
    fn create_icon(&mut self, key: &IconKey) -> Option<IconToken>;

    /// Perform `NIM_ADD`/`NIM_MODIFY`/`NIM_DELETE`.
    ///
    /// For `Add`/`Modify`, `icon` is the token whose HICON must be registered
    /// and `tooltip` is the full UTF-16 `szTip` payload (no NUL, at most
    /// [`TOOLTIP_MAX_UNITS`] units). For `Delete`, `icon` is `None` and
    /// `tooltip` is empty. Returns `true` iff the shell call succeeded.
    fn send(&mut self, change: TrayChange, icon: Option<IconToken>, tooltip: &[u16]) -> bool;

    /// Destroy an icon that is no longer referenced by the shell or pending.
    /// The presenter never calls this for an icon the shell still uses.
    fn destroy_icon(&mut self, token: IconToken);
}

/// Result of one [`TrayPresenter::flush`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushOutcome {
    /// Nothing needed to be sent (or a previously failed update is no longer
    /// needed). Obsolete icons may have been released.
    Unchanged,
    /// The shell accepted `Add`/`Modify`/`Delete`.
    Applied(TrayChange),
    /// The shell call failed. The previous icon was kept; retry is scheduled.
    Failed {
        change: TrayChange,
        /// Consecutive failures (1 after the first retryable failure).
        failures: u32,
        /// Monotonic time of the next attempt.
        retry_at_ms: u64,
    },
    /// A retry is scheduled for the future; no shell write was made.
    Waiting {
        /// Monotonic time of the scheduled attempt.
        retry_at_ms: u64,
    },
}

/// A failed MODIFY may mean Explorer lost the registration without sending
/// TaskbarCreated. Until ADD succeeds, keep the old HICON and still try DELETE
/// on exit in case the registration survived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Registration {
    Confirmed,
    Uncertain,
    Lost,
}

/// What the shell last accepted, together with its HICON token.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstalledIcon {
    key: IconKey,
    token: IconToken,
    tooltip: Tooltip,
    registration: Registration,
}

/// Pure icon/tray presenter. Owns the displayed values, the desired
/// [`IconKey`]/[`Tooltip`], the last accepted shell state and the retry state.
///
/// The desktop uses [`TrayPresenter::observe_cycle`] and renders the shared
/// monitor directly. Only list-view clients need the nine formatted rows or
/// the [`RowDiff`] returned by [`TrayPresenter::observe`].
#[derive(Clone, Debug)]
pub struct TrayPresenter {
    settings: IconSettings,
    labels: TooltipLabels,
    monitor: MemoryMonitor,
    values: TrayValues,
    key: IconKey,
    tooltip: Tooltip,
    rows: OnceLock<ListRows>,
    visible: bool,
    accepted: Option<InstalledIcon>,
    /// An HICON the shell has not accepted yet (retry or TaskbarCreated
    /// resend). It may be reused while the key matches and may be destroyed
    /// immediately when it becomes obsolete because the shell never saw it.
    pending_icon: Option<(IconKey, IconToken)>,
    failures: u32,
    next_attempt_ms: Option<u64>,
}

impl Default for TrayPresenter {
    fn default() -> Self {
        Self::new(IconSettings::default(), TooltipLabels::default())
    }
}

impl TrayPresenter {
    /// Create the presenter with all metrics unknown (`percent = None`).
    #[must_use]
    pub fn new(settings: IconSettings, labels: TooltipLabels) -> Self {
        let values = TrayValues::default();
        let key = IconKey::from_settings(&settings, values.physical_percent());
        let tooltip = Tooltip::from_values(&labels, &values);
        Self {
            settings,
            labels,
            monitor: MemoryMonitor::default(),
            values,
            key,
            tooltip,
            rows: OnceLock::new(),
            visible: true,
            accepted: None,
            pending_icon: None,
            failures: 0,
            next_attempt_ms: None,
        }
    }

    /// Current icon settings.
    #[must_use]
    pub fn settings(&self) -> &IconSettings {
        &self.settings
    }

    /// Current localised labels.
    #[must_use]
    pub fn labels(&self) -> &TooltipLabels {
        &self.labels
    }

    /// Last good values (no invalid reading is stored here).
    #[must_use]
    pub fn values(&self) -> TrayValues {
        self.values
    }

    /// Desired icon key, recomputed after `observe`/`set_settings`.
    #[must_use]
    pub fn key(&self) -> &IconKey {
        &self.key
    }

    /// Desired tooltip, recomputed after `observe`/`set_labels`.
    #[must_use]
    pub fn tooltip(&self) -> &Tooltip {
        &self.tooltip
    }

    /// Current list rows, formatted only on demand.
    #[must_use]
    pub fn rows(&self) -> &ListRows {
        self.rows.get_or_init(|| ListRows::from_values(&self.labels, &self.values))
    }

    fn take_rows(&mut self) -> ListRows {
        self.rows.take().unwrap_or_else(|| ListRows::from_values(&self.labels, &self.values))
    }

    /// Whether the tray icon is wanted. Initially true; set false for a hidden
    /// tray or for exit.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Consecutive failed shell writes since the last success/resync.
    #[must_use]
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Monotonic time of the scheduled retry, if a failure is pending.
    #[must_use]
    pub fn next_attempt_at_ms(&self) -> Option<u64> {
        self.next_attempt_ms
    }

    /// The shell operation that the next [`TrayPresenter::flush`] would issue
    /// once any retry deadline has passed.
    #[must_use]
    pub fn pending_change(&self) -> TrayChange {
        if !self.visible {
            if self.accepted.as_ref().is_some_and(|icon| icon.registration != Registration::Lost) {
                return TrayChange::Delete;
            }
            return TrayChange::None;
        }
        match &self.accepted {
            None => TrayChange::Add,
            Some(installed) if installed.registration != Registration::Confirmed => TrayChange::Add,
            Some(installed) if installed.key == self.key && installed.tooltip == self.tooltip => TrayChange::None,
            Some(_) => TrayChange::Modify,
        }
    }

    /// Replace the icon settings (DPI/theme/colours/thresholds/font).
    ///
    /// Returns `true` if the [`IconKey`] changed, i.e. a new HICON is needed.
    #[must_use]
    pub fn set_settings(&mut self, settings: IconSettings) -> bool {
        let next = IconKey::from_settings(&settings, self.icon_percent());
        let changed = self.key != next;
        self.settings = settings;
        self.key = next;
        changed
    }

    /// Replace the localised labels. Returns which of the nine rows changed
    /// (only unavailable rows depend on the `unknown` placeholder).
    #[must_use]
    pub fn set_labels(&mut self, labels: TooltipLabels) -> RowDiff {
        let old = (self.labels.unknown != labels.unknown).then(|| self.take_rows());
        self.labels = labels;
        self.update_tooltip();
        old.map_or(RowDiff::EMPTY, |rows| rows.diff(self.rows()))
    }

    /// Show or hide the tray icon. On exit call `set_visible(false)` and
    /// `flush` once to send `NIM_DELETE` and let the last icon be destroyed.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// Merge a fresh snapshot. Invalid readings keep the last good values, so
    /// the key/tooltip never regress to a fabricated zero. Returns the rows
    /// whose text or colour percent changed since the previous call.
    #[must_use]
    pub fn observe(&mut self, snapshot: &MemorySnapshot) -> RowDiff {
        let mut next = self.values;
        if !next.observe(snapshot) {
            return RowDiff::EMPTY;
        }
        let old = self.take_rows();
        self.values = next;
        self.recompute_key();
        self.update_tooltip();
        old.diff(self.rows())
    }

    /// Shared, read-only view. Rendering a window or tooltip never performs
    /// a system read and cannot refresh a timestamp.
    pub fn monitor(&self) -> &MemoryMonitor {
        &self.monitor
    }

    /// Allow half a base period of timer jitter before marking a skipped
    /// reading out of date. Failure and resume take effect immediately.
    fn validity(mode: TimerMode) -> (u64, u64) {
        let base = u64::from(mode.base_period_ms());
        let full = base * u64::from(mode.heavy_every_ticks());
        (base + base / 2, full + base / 2)
    }

    pub fn observe_cycle(&mut self, snapshot: &MemorySnapshot, cycle: TimerCycle, now: u64) {
        let (base, full) = Self::validity(cycle.mode);
        self.update_monitor(|monitor| match cycle.snapshot {
            SnapshotKind::Light => monitor.observe_light(snapshot.sample(), now, base),
            SnapshotKind::Heavy => monitor.observe_full(snapshot, now, base, full),
        });
    }

    pub fn observe_light(&mut self, sample: Sample, mode: TimerMode, now: u64) {
        self.update_monitor(|monitor| monitor.observe_light(sample, now, Self::validity(mode).0));
    }

    pub fn refresh_age(&mut self, now: u64) {
        self.update_monitor(|monitor| monitor.refresh_age(now));
    }

    pub fn note_resume(&mut self, now: u64) {
        self.update_monitor(|monitor| monitor.note_resume(now));
    }

    fn update_monitor(&mut self, update: impl FnOnce(&mut MemoryMonitor)) {
        let previous = TooltipReadings::read(&self.monitor);
        update(&mut self.monitor);
        let Some(readings) = TooltipReadings::read(&self.monitor) else { return; };
        // A successful empty pagefile replaces any prior percentage. A
        // failed read keeps the last value with its own stale indication.
        let next = TrayValues {
            physical: self.monitor.physical.value().and_then(TrayMetric::from_value),
            pagefile: self.monitor.pagefile.value().and_then(TrayMetric::from_value),
            system_cache: self.monitor.system_cache.value().and_then(TrayMetric::from_value),
        };
        if self.values != next {
            self.rows.take();
            self.values = next;
        }
        self.recompute_key();
        if previous.as_ref() != Some(&readings) {
            self.tooltip.set_readings(&self.labels, &readings);
        }
    }

    fn update_tooltip(&mut self) {
        if let Some(readings) = TooltipReadings::read(&self.monitor) {
            self.tooltip.set_readings(&self.labels, &readings);
        } else {
            self.tooltip = Tooltip::from_values(&self.labels, &self.values);
        }
    }

    /// Explorer was (re)started: it forgot the icon. Clear the retry count and
    /// force the next write to be a full `NIM_ADD` with the current icon and
    /// tooltip. Does not alter values, rows, last success or the desired key.
    pub fn taskbar_created(&mut self) {
        self.reset_retry();
        if let Some(installed) = &mut self.accepted {
            installed.registration = Registration::Lost;
        }
    }

    /// Reconcile the shell with the desired state, performing at most one
    /// [`TraySink::send`] call. `now_ms` is monotonic (fake in tests).
    ///
    /// * With no change, releases an obsolete pending icon and resets retries.
    /// * While a retry deadline is in the future, releases obsolete pending
    ///   icons and returns `Waiting` without rendering or writing to the shell.
    /// * On success, releases the previously accepted icon (if different) and
    ///   resets failures.
    /// * On failure, keeps the old icon alive and schedules the next attempt
    ///   at 1/2/5 s then 30 s after the first/second/third/fourth+ failure.
    pub fn flush(&mut self, now_ms: u64, sink: &mut dyn TraySink) -> FlushOutcome {
        let change = self.pending_change();
        if change == TrayChange::None {
            // Nothing left to reconcile (the desired state reverted or the
            // tray is hidden and already absent). An icon that never reached
            // the shell can be released; after TaskbarCreated a hidden tray's
            // last icon is also unreferenced by the shell.
            self.release_pending(sink);
            if !self.visible {
                self.release_accepted(sink);
            }
            self.reset_retry();
            return FlushOutcome::Unchanged;
        }

        // Hiding the tray must never wait for a failed ADD/MODIFY retry:
        // otherwise the icon outlives the requested exit for up to 30 s.
        // `NIM_DELETE` is always safe to attempt and is not rate-limited.
        if change != TrayChange::Delete
            && let Some(retry_at_ms) = self.next_attempt_ms
        {
            if now_ms < retry_at_ms {
                if self.pending_icon.as_ref().is_some_and(|(key, _)| *key != self.key) {
                    self.release_pending(sink);
                }
                return FlushOutcome::Waiting { retry_at_ms };
            }
        }

        match change {
            TrayChange::Delete => {
                self.release_pending(sink);
                if sink.send(TrayChange::Delete, None, &[]) {
                    self.release_accepted(sink);
                    self.reset_retry();
                    FlushOutcome::Applied(TrayChange::Delete)
                } else {
                    self.record_failure(now_ms);
                    FlushOutcome::Failed {
                        change,
                        failures: self.failures,
                        retry_at_ms: self.next_attempt_ms.unwrap_or(now_ms),
                    }
                }
            }
            TrayChange::Add | TrayChange::Modify => {
                let Some(token) = self.icon_for_desired(sink) else {
                    self.record_failure(now_ms);
                    return FlushOutcome::Failed {
                        change,
                        failures: self.failures,
                        retry_at_ms: self.next_attempt_ms.unwrap_or(now_ms),
                    };
                };
                if sink.send(change, Some(token), self.tooltip.units()) {
                    // Only mutate the installed state after acknowledgement.
                    // A tooltip-only update keeps both the font and the buffer.
                    if let Some(installed) = &mut self.accepted {
                        if let Some((key, _)) = self.pending_icon.take() {
                            installed.key = key;
                        }
                        installed.tooltip.units.clone_from(&self.tooltip.units);
                        installed.registration = Registration::Confirmed;
                        if installed.token != token {
                            sink.destroy_icon(installed.token);
                            installed.token = token;
                        }
                    } else {
                        let (key, _) = self.pending_icon.take().expect("first icon was created above");
                        self.accepted = Some(InstalledIcon {
                            key, token, tooltip: self.tooltip.clone(), registration: Registration::Confirmed,
                        });
                    }
                    self.reset_retry();
                    FlushOutcome::Applied(change)
                } else {
                    if change == TrayChange::Modify && let Some(installed) = &mut self.accepted {
                        installed.registration = Registration::Uncertain;
                    }
                    self.record_failure(now_ms);
                    FlushOutcome::Failed {
                        change,
                        failures: self.failures,
                        retry_at_ms: self.next_attempt_ms.unwrap_or(now_ms),
                    }
                }
            }
            TrayChange::None => unreachable!("handled above"),
        }
    }

    fn icon_percent(&self) -> Option<u32> {
        let fresh = self.monitor.physical.stale_age_ms(self.monitor.now_ms).is_none();
        self.values.physical_percent().filter(|_| fresh)
    }

    fn recompute_key(&mut self) {
        let percent = self.icon_percent();
        if self.key.percent != percent {
            self.key = IconKey::from_settings(&self.settings, percent);
        }
    }

    fn reset_retry(&mut self) {
        self.failures = 0;
        self.next_attempt_ms = None;
    }

    fn record_failure(&mut self, now_ms: u64) {
        self.failures = self.failures.saturating_add(1);
        let delay = retry_delay_ms(self.failures);
        self.next_attempt_ms = Some(now_ms.saturating_add(delay));
    }

    /// Token to register with the shell for the desired key.
    ///
    /// Prefers an icon the shell already accepted for this key (tooltip-only
    /// change or TaskbarCreated resend), then an unaccepted pending icon for
    /// the same key (retry), and builds a new one only when neither exists.
    /// Replacing an obsolete pending icon is safe: the shell never accepted it.
    fn icon_for_desired(&mut self, sink: &mut dyn TraySink) -> Option<IconToken> {
        if let Some(installed) = &self.accepted {
            if installed.key == self.key {
                let token = installed.token;
                self.release_pending(sink);
                return Some(token);
            }
        }
        if let Some((pending_key, token)) = &self.pending_icon {
            if *pending_key == self.key {
                return Some(*token);
            }
        }
        self.release_pending(sink);
        let token = sink.create_icon(&self.key)?;
        self.pending_icon = Some((self.key.clone(), token));
        Some(token)
    }

    /// Release an icon the shell never accepted. Safe to destroy at any time.
    fn release_pending(&mut self, sink: &mut dyn TraySink) {
        if let Some((_, token)) = self.pending_icon.take() {
            sink.destroy_icon(token);
        }
    }

    /// Release the accepted icon after the shell has dropped it (successful
    /// `NIM_DELETE`, or TaskbarCreated while the tray is hidden).
    fn release_accepted(&mut self, sink: &mut dyn TraySink) {
        if let Some(installed) = self.accepted.take() {
            sink.destroy_icon(installed.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::format_bytes_size;
    use crate::status::{MemoryMetrics, MemorySnapshot, Reading};
    use std::collections::HashSet;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Create { token: IconToken, key: IconKey },
        Send { change: TrayChange, icon: Option<IconToken>, tooltip: Vec<u16> },
        Destroy(IconToken),
    }

    /// Recording sink for the pure state machine. It enforces the payload
    /// contract (valid UTF-16, bounded tooltip, no writes after Destroy) so
    /// every test exercises it, and tracks live HICON tokens to catch leaks.
    struct FakeSink {
        next_token: u64,
        calls: Vec<Call>,
        live: HashSet<IconToken>,
        registered: bool,
        fail_remaining: usize,
        fail_create_remaining: usize,
    }

    impl FakeSink {
        fn new() -> Self {
            Self {
                next_token: 1,
                calls: Vec::new(),
                live: HashSet::new(),
                registered: false,
                fail_remaining: 0,
                fail_create_remaining: 0,
            }
        }

        fn fail_next(&mut self, count: usize) {
            self.fail_remaining = count;
        }

        fn succeed_all(&mut self) {
            self.fail_remaining = 0;
            self.fail_create_remaining = 0;
        }

        fn fail_next_create(&mut self, count: usize) {
            self.fail_create_remaining = count;
        }

        fn sends(&self) -> Vec<(TrayChange, Option<IconToken>, Vec<u16>)> {
            self.calls
                .iter()
                .filter_map(|call| match call {
                    Call::Send { change, icon, tooltip } => Some((*change, *icon, tooltip.clone())),
                    _ => None,
                })
                .collect()
        }

        fn changes(&self) -> Vec<TrayChange> {
            self.sends().into_iter().map(|(change, _, _)| change).collect()
        }

        fn creates(&self) -> Vec<(IconToken, IconKey)> {
            self.calls
                .iter()
                .filter_map(|call| match call {
                    Call::Create { token, key } => Some((*token, key.clone())),
                    _ => None,
                })
                .collect()
        }

        fn destroys(&self) -> Vec<IconToken> {
            self.calls
                .iter()
                .filter_map(|call| match call {
                    Call::Destroy(token) => Some(*token),
                    _ => None,
                })
                .collect()
        }

        fn position_of_send(&self, change: TrayChange, token: IconToken) -> Option<usize> {
            self.calls.iter().position(|call| {
                matches!(call, Call::Send { change: c, icon: Some(t), .. } if *c == change && *t == token)
            })
        }

        fn position_of_destroy(&self, token: IconToken) -> Option<usize> {
            self.calls.iter().position(|call| matches!(call, Call::Destroy(t) if *t == token))
        }
    }

    impl TraySink for FakeSink {
        fn create_icon(&mut self, key: &IconKey) -> Option<IconToken> {
            if self.fail_create_remaining > 0 {
                self.fail_create_remaining -= 1;
                return None;
            }
            let token = IconToken(self.next_token);
            self.next_token += 1;
            assert!(self.live.insert(token), "duplicate icon token");
            self.calls.push(Call::Create { token, key: key.clone() });
            Some(token)
        }

        fn send(&mut self, change: TrayChange, icon: Option<IconToken>, tooltip: &[u16]) -> bool {
            match change {
                TrayChange::Add | TrayChange::Modify => {
                    assert!(icon.is_some(), "ADD/MODIFY must carry an icon");
                    assert!(tooltip.len() <= TOOLTIP_MAX_UNITS, "tooltip exceeds szTip");
                    assert!(String::from_utf16(tooltip).is_ok(), "tooltip must be valid UTF-16");
                }
                TrayChange::Delete => {
                    assert!(icon.is_none(), "DELETE must not carry an icon");
                    assert!(tooltip.is_empty(), "DELETE must not carry a tooltip");
                }
                TrayChange::None => panic!("NONE must never reach the shell"),
            }
            if let Some(token) = icon {
                assert!(self.live.contains(&token), "send references a destroyed icon");
            }
            self.calls.push(Call::Send { change, icon, tooltip: tooltip.to_vec() });
            if self.fail_remaining > 0 {
                self.fail_remaining -= 1;
                return false;
            }
            match change {
                TrayChange::Add => self.registered = true,
                TrayChange::Modify => return self.registered,
                TrayChange::Delete => self.registered = false,
                TrayChange::None => unreachable!(),
            }
            true
        }

        fn destroy_icon(&mut self, token: IconToken) {
            assert!(self.live.remove(&token), "destroy of an unknown or already destroyed icon");
            self.calls.push(Call::Destroy(token));
        }
    }

    fn metric(percent: u32, free_bytes: u64, total_bytes: u64) -> Reading<MemoryMetrics> {
        Reading::Available(MemoryMetrics {
            total_bytes,
            available_bytes: free_bytes,
            used_bytes: total_bytes.saturating_sub(free_bytes),
            usage_percent: Some(percent),
        })
    }

    /// `Available` but with zero total: no percent, so not usable for display.
    fn degenerate() -> Reading<MemoryMetrics> {
        Reading::Available(MemoryMetrics {
            total_bytes: 0,
            available_bytes: 0,
            used_bytes: 0,
            usage_percent: None,
        })
    }

    fn snap(
        physical: Reading<MemoryMetrics>,
        pagefile: Reading<MemoryMetrics>,
        system_cache: Reading<MemoryMetrics>,
    ) -> MemorySnapshot {
        MemorySnapshot { observed_at_ms: 0, physical, pagefile, commit: Reading::Unavailable, system_cache }
    }

    /// A consistent snapshot: physical free 3/8 GiB, pagefile 1/2 GiB, cache 1/4 GiB.
    fn full(physical_percent: u32) -> MemorySnapshot {
        snap(
            metric(physical_percent, 3 * GIB, 8 * GIB),
            metric(10, GIB, 2 * GIB),
            metric(5, GIB, 4 * GIB),
        )
    }

    // -----------------------------------------------------------------------
    // IconKey / IconSettings / IconPaint
    // -----------------------------------------------------------------------

    #[test]
    fn icon_key_defaults_match_c_settings() {
        let key = IconKey::from_settings(&IconSettings::default(), Some(42));
        assert_eq!(key.percent, Some(42));
        assert_eq!(key.dpi, 96);
        assert!(!key.dark);
        assert!(!key.warning);
        assert!(!key.danger);
        assert_eq!(key.text_color, TRAY_COLOR_TEXT);
        assert_eq!(key.bg_color, TRAY_COLOR_BG);
        assert_eq!(key.warning_color, TRAY_COLOR_WARNING);
        assert_eq!(key.danger_color, TRAY_COLOR_DANGER);
        assert!(key.tray_change_bg);
        assert!(!key.tray_use_transparency);
        assert!(!key.tray_show_border);
        assert!(!key.tray_round_corners);
        assert!(!key.tray_use_antialiasing);
        assert_eq!(key.font.face, "Lucida Console");
        assert_eq!(key.font.height, -11);
        assert_eq!(key.font.weight, 400);
        assert_eq!(TRAY_COLOR_TEXT, 0x00FF_FFFF, "COLORREF is 0x00BBGGRR");
        assert_eq!(TRAY_COLOR_BG, 0x0040_8000);
        assert_eq!(TRAY_COLOR_WARNING, 0x0040_80FF);
        assert_eq!(TRAY_COLOR_DANGER, 0x0024_1CEC);
    }

    #[test]
    fn icon_key_warning_and_danger_boundaries() {
        let settings = IconSettings { warning_threshold: 70, danger_threshold: 90, ..Default::default() };
        let key = |percent| IconKey::from_settings(&settings, Some(percent));
        assert!(!key(69).warning && !key(69).danger);
        assert!(key(70).warning && !key(70).danger);
        assert!(key(89).warning && !key(89).danger);
        assert!(key(90).warning && key(90).danger);
        assert!(key(100).warning && key(100).danger);
        let none = IconKey::from_settings(&settings, None);
        assert!(!none.warning && !none.danger);

        // The C accessors clamp thresholds to 0..=100.
        let high = IconSettings { warning_threshold: 250, danger_threshold: 250, ..Default::default() };
        let key = IconKey::from_settings(&high, Some(100));
        assert!(key.warning && key.danger);
    }

    #[test]
    fn icon_key_changes_for_each_render_input() {
        let base_settings = IconSettings::default();
        let base = IconKey::from_settings(&base_settings, Some(50));
        let changed = |name: &str, settings: &IconSettings, percent: Option<u32>| {
            assert_ne!(IconKey::from_settings(settings, percent), base, "{name} must change IconKey");
        };

        changed("percent", &base_settings, Some(51));
        changed("no percent", &base_settings, None);

        let mut s = base_settings.clone();
        s.dpi = 120;
        changed("dpi", &s, Some(50));
        let mut s = base_settings.clone();
        s.dark = true;
        changed("dark", &s, Some(50));
        let mut s = base_settings.clone();
        s.text_color = 0x0011_2233;
        changed("text_color", &s, Some(50));
        let mut s = base_settings.clone();
        s.bg_color = 0x0011_2233;
        changed("bg_color", &s, Some(50));
        let mut s = base_settings.clone();
        s.warning_color = 0x0011_2233;
        changed("warning_color", &s, Some(50));
        let mut s = base_settings.clone();
        s.danger_color = 0x0011_2233;
        changed("danger_color", &s, Some(50));
        let mut s = base_settings.clone();
        s.tray_change_bg = false;
        changed("TrayChangeBg", &s, Some(50));
        let mut s = base_settings.clone();
        s.tray_use_transparency = true;
        changed("TrayUseTransparency", &s, Some(50));
        let mut s = base_settings.clone();
        s.tray_show_border = true;
        changed("TrayShowBorder", &s, Some(50));
        let mut s = base_settings.clone();
        s.tray_round_corners = true;
        changed("TrayRoundCorners", &s, Some(50));
        let mut s = base_settings.clone();
        s.tray_use_antialiasing = true;
        changed("TrayUseAntialiasing", &s, Some(50));
        let mut s = base_settings.clone();
        s.font.face = "Consolas".to_owned();
        changed("font face", &s, Some(50));
        let mut s = base_settings.clone();
        s.font.height = -12;
        changed("font height", &s, Some(50));
        let mut s = base_settings.clone();
        s.font.weight = 700;
        changed("font weight", &s, Some(50));

        let mut s = base_settings.clone();
        s.warning_threshold = 50;
        changed("warning flag", &s, Some(50));
        let mut s = base_settings.clone();
        s.danger_threshold = 50;
        changed("danger flag", &s, Some(50));
    }

    #[test]
    fn icon_key_ignores_threshold_changes_that_do_not_change_flags() {
        let settings = IconSettings::default();
        let base = IconKey::from_settings(&settings, Some(50));
        let moved = IconSettings { warning_threshold: 60, danger_threshold: 80, ..settings.clone() };
        let same = IconKey::from_settings(&moved, Some(50));
        assert_eq!(base, same, "thresholds are inputs, the flags are the key");
        let flagged = IconSettings { warning_threshold: 50, ..settings };
        let key = IconKey::from_settings(&flagged, Some(50));
        assert!(key.warning);
        assert_ne!(base, key);
    }

    #[test]
    fn contrast_uses_srgb_in_windows_byte_order_without_replacing_custom_colors() {
        assert_eq!(contrast_ratio(0, 0xFF00_0000), 1.0);
        assert_eq!(contrast_ratio(0, 0x00FF_FFFF), 21.0);
        assert!((contrast_ratio(0x0000_00FF, 0) - 5.252).abs() < 0.001);
        assert!((contrast_ratio(0x00FF_0000, 0) - 2.444).abs() < 0.001);
        let configured = IconSettings { text_color: 123, bg_color: 123, ..Default::default() };
        let icon = IconKey::from_settings(&configured, Some(1)).paint_spec();
        assert_eq!((icon.text_color, icon.bg_color), (123, 123));
    }

    #[test]
    fn icon_paint_applies_c_warning_override() {
        let settings = IconSettings { tray_use_transparency: true, ..Default::default() };

        let normal = IconKey::from_settings(&settings, Some(10)).paint_spec();
        assert_eq!(normal.text_color, TRAY_COLOR_TEXT);
        assert_eq!(normal.bg_color, TRAY_COLOR_BG);
        assert!(normal.transparent);

        // TrayChangeBg = TRUE: background takes the alert colour and the icon
        // becomes opaque even though TrayUseTransparency is set; text stays.
        let warning = IconKey::from_settings(&settings, Some(75)).paint_spec();
        assert_eq!(warning.text_color, TRAY_COLOR_TEXT);
        assert_eq!(warning.bg_color, TRAY_COLOR_WARNING);
        assert!(!warning.transparent);
        let danger = IconKey::from_settings(&settings, Some(95)).paint_spec();
        assert_eq!(danger.text_color, TRAY_COLOR_TEXT);
        assert_eq!(danger.bg_color, TRAY_COLOR_DANGER);
        assert!(!danger.transparent);

        // TrayChangeBg = FALSE: text takes the alert colour; background and
        // transparency are unchanged. Danger wins over warning.
        let settings = IconSettings { tray_change_bg: false, ..settings };
        let warning = IconKey::from_settings(&settings, Some(75)).paint_spec();
        assert_eq!(warning.text_color, TRAY_COLOR_WARNING);
        assert_eq!(warning.bg_color, TRAY_COLOR_BG);
        assert!(warning.transparent);
        let danger = IconKey::from_settings(&settings, Some(95)).paint_spec();
        assert_eq!(danger.text_color, TRAY_COLOR_DANGER);
        assert_eq!(danger.bg_color, TRAY_COLOR_BG);
        assert!(danger.transparent);

        let border = IconSettings {
            tray_show_border: true,
            tray_round_corners: true,
            tray_use_antialiasing: true,
            ..settings
        };
        let paint = IconKey::from_settings(&border, Some(10)).paint_spec();
        assert!(paint.border);
        assert!(paint.round_corners);
        assert!(paint.antialiasing);
        assert_eq!(paint.font.face, "Lucida Console");
    }

    #[test]
    fn tray_font_height_matches_c_formula() {
        assert_eq!(tray_font_height(96), -11);
        assert_eq!(tray_font_height(120), -13);
        assert_eq!(tray_font_height(144), -16);
        assert_eq!(tray_font_height(192), -21);
        assert_eq!(IconSettings::for_dpi(120).font.height, -13);
        assert_eq!(IconSettings::for_dpi(120).dpi, 120);
    }

    // -----------------------------------------------------------------------
    // Values, tooltip, nine rows
    // -----------------------------------------------------------------------

    #[test]
    fn initial_presenter_has_unknown_values_and_no_zero() {
        let presenter = TrayPresenter::default();
        assert_eq!(presenter.key().percent, None);
        assert!(!presenter.key().warning);
        assert!(!presenter.key().danger);
        assert_eq!(
            presenter.tooltip().text(),
            "Physical memory: n/a\r\nPagefile: n/a\r\nSystem working set: n/a"
        );
        let rows = presenter.rows().as_array();
        assert_eq!(rows.len(), LIST_ROW_COUNT);
        assert!(rows.iter().all(|row| row.percent.is_none()));
        assert!(rows.iter().all(|row| row.text == "n/a"));
        assert_eq!(presenter.pending_change(), TrayChange::Add);
        assert_eq!(presenter.failures(), 0);
    }

    #[test]
    fn tray_values_observe_merges_per_metric() {
        let mut values = TrayValues::default();
        assert!(values.observe(&snap(Reading::Unavailable, metric(10, 1, 2), Reading::Unavailable)));
        assert!(values.physical.is_none());
        assert_eq!(values.pagefile, Some(TrayMetric { percent: 10, free_bytes: 1, total_bytes: 2 }));
        assert!(values.system_cache.is_none());
        assert!(!values.observe(&snap(Reading::Unavailable, metric(10, 1, 2), Reading::Unavailable)));
        assert!(values.observe(&snap(metric(42, 1, 2), metric(10, 1, 2), Reading::Unavailable)));
        assert_eq!(values.physical_percent(), Some(42));
        let before = values;
        assert!(!values.observe(&snap(Reading::Unavailable, Reading::Unavailable, Reading::Unavailable)));
        assert_eq!(values, before);
    }

    #[test]
    fn monitor_keeps_rows_lazy_and_list_clients_get_exact_diffs() {
        let mut p = TrayPresenter::default();
        let mode = TimerMode::WindowVisible;
        p.observe_light(full(42).sample(), mode, 0);
        assert!(p.rows.get().is_none());
        let old = p.rows().clone();
        let mut next = full(42);
        next.physical = metric(42, 4 * GIB, 8 * GIB);
        next.observed_at_ms = 250;
        p.observe_light(next.sample(), mode, 250);
        assert_eq!(p.key().percent, Some(42));
        assert!(p.rows.get().is_none());
        assert_eq!(old.diff(p.rows()).bits(), 1 << 1);
        p.observe_light(full(42).sample(), mode, 300);
        assert!(p.rows.get().is_none());
        let diff = p.set_labels(TooltipLabels { unknown: "—".into(), ..Default::default() });
        assert_eq!(diff.bits(), 0b111_111_000);
        assert_eq!(p.rows().as_array()[3].text, "—");
        let old = p.rows().clone();
        let diff = p.observe(&next);
        assert_eq!(diff, old.diff(p.rows()));
        assert_eq!(diff.bits(), 0b111_111_010);
        assert_eq!(p.observe(&next), RowDiff::EMPTY);
        assert_eq!(p.rows(), &ListRows::from_values(p.labels(), &p.values()));
        assert!(p.set_settings(IconSettings::for_dpi(192)));
        assert_eq!(p.key().dpi, 192);
        assert!(!p.set_settings(IconSettings::for_dpi(192)));
    }

    #[test]
    fn resume_and_recovery_only_change_freshness_for_equal_samples() {
        let mut p = TrayPresenter::default();
        let mode = TimerMode::WindowVisible;
        let mut data = full(42);
        p.observe_light(data.sample(), mode, 0);
        let rows = p.rows().clone();
        let fresh = p.tooltip().clone();
        p.note_resume(10);
        assert_eq!(p.key().percent, None);
        assert_ne!(p.tooltip(), &fresh);
        assert_eq!(p.rows.get(), Some(&rows));
        data.observed_at_ms = 100;
        p.observe_light(data.sample(), mode, 100);
        assert_eq!(p.key().percent, Some(42));
        assert_eq!(p.tooltip(), &fresh);
        assert_eq!(p.rows.get(), Some(&rows));
    }

    #[test]
    fn tooltip_inputs_track_bytes_only_where_the_display_uses_them() {
        let mut p = TrayPresenter::default();
        let cycle = TimerCycle {
            at_ms: 0, mode: TimerMode::WindowVisible,
            kind: crate::g2_timer::CycleKind::Periodic { tick: 0 },
            snapshot: SnapshotKind::Heavy, auto_decision: false,
        };
        let mut data = full(42);
        data.pagefile = Reading::Unavailable;
        p.observe_cycle(&data, cycle, 0);
        let before = TooltipReadings::read(p.monitor());
        let shown = p.tooltip().clone();
        assert!(shown.text().contains("Pagefile: n/a"));
        data.physical = metric(42, 4 * GIB, 8 * GIB);
        data.observed_at_ms = 25;
        p.observe_cycle(&data, cycle, 25);
        assert!(TooltipReadings::read(p.monitor()) == before);
        assert_eq!(p.tooltip(), &shown);
        assert_eq!(p.values().physical.unwrap().free_bytes, 4 * GIB);
        assert_eq!(p.monitor().physical.last_success_ms(), Some(25));

        data.pagefile = degenerate();
        p.observe_cycle(&data, cycle, 25);
        assert!(p.tooltip().text().contains("Pagefile: none"));
        for free in [1, 2, 0] {
            data.commit = Reading::Available(crate::status::CommitMetrics::new(8 * GIB, 8 * GIB - free));
            p.observe_cycle(&data, cycle, 25);
            assert!(p.tooltip().text().contains(&format!("headroom: {free} B")));
        }
        let _ = p.set_labels(TooltipLabels {
            physical: "🚀".repeat(4096), russian: true, ..Default::default()
        });
        let ru = p.tooltip().text();
        assert!(ru.starts_with("ОЗУ: 42%"));
        assert!(ru.contains("Подкачка: нет"));
        assert!(ru.ends_with("Запас: 0 Б"));
        p.observe_cycle(&data, cycle, 50);
        assert_eq!(p.tooltip().text(), ru);
        p.note_resume(60);
        let aged = p.tooltip().text();
        assert_eq!(aged.matches("устар. 0с").count(), 4);
        p.refresh_age(1_100);
        assert_eq!(p.tooltip().text().matches("устар. 1с").count(), 4);
        assert!(String::from_utf16(p.tooltip().units()).is_ok());
    }

    #[test]
    fn tooltip_only_update_keeps_the_acknowledged_copy_until_success() {
        let mut p = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = p.observe(&full(42));
        assert_eq!(p.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = p.accepted.as_ref().unwrap().clone();
        let _ = p.set_labels(TooltipLabels { physical: "RAM".into(), ..Default::default() });
        sink.fail_next(1);
        assert!(matches!(p.flush(1, &mut sink), FlushOutcome::Failed { .. }));
        assert_eq!(p.accepted.as_ref().unwrap().tooltip, old.tooltip);
        assert_ne!(p.tooltip(), &old.tooltip);
        assert_eq!(p.flush(1_001, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let installed = p.accepted.as_ref().unwrap();
        assert_eq!(installed.token, old.token);
        assert_eq!(&installed.tooltip, p.tooltip());
        assert_eq!(p.pending_change(), TrayChange::None);
        assert_eq!(sink.live.len(), 1);
    }

    #[test]
    fn cycle_marks_each_failed_channel_and_recovers_at_the_same_percent() {
        let mut presenter = TrayPresenter::default();
        let cycle = crate::g2_timer::TimerCycle {
            at_ms: 0,
            mode: crate::g2_timer::TimerMode::WindowVisible,
            kind: crate::g2_timer::CycleKind::Periodic { tick: 2 },
            snapshot: crate::g2_timer::SnapshotKind::Heavy,
            auto_decision: false,
        };
        let mut reading = full(42);
        reading.commit = Reading::Available(crate::status::CommitMetrics::new(8 * GIB, 6 * GIB));
        presenter.observe_cycle(&reading, cycle, 0);
        let first = presenter.tooltip().text();
        assert!(first.contains("Commit headroom: 2.00 GiB"), "{first}");
        assert!(first.contains("% of peak"), "{first}");
        assert_eq!(presenter.key().percent, Some(42));
        let failed = Reading::ApiError { api: "physical", code: 5 };
        let light = crate::g2_timer::TimerCycle {
            snapshot: crate::g2_timer::SnapshotKind::Light,
            at_ms: 1000, ..cycle
        };
        let mut bad = snap(failed, Reading::Unavailable, Reading::Unavailable);
        bad.observed_at_ms = 1000;
        presenter.observe_cycle(&bad, light, 1000);
        assert_eq!(presenter.key().percent, None);
        let old = presenter.tooltip().text();
        assert!(old.contains("42% · stale 1s"), "{old}");
        assert_eq!(old.matches("stale").count(), 1);
        assert_eq!(presenter.values().physical_percent(), Some(42));
        assert_eq!(presenter.monitor().pagefile.last_success_ms(), Some(0));
        presenter.taskbar_created();
        let _ = presenter.set_settings(IconSettings::for_dpi(192));
        assert_eq!(presenter.key().percent, None);
        assert_eq!(presenter.tooltip().text(), old);

        reading.observed_at_ms = 2000;
        presenter.observe_cycle(&reading, cycle, 2000);
        assert_eq!(presenter.key().percent, Some(42));
        assert_eq!(presenter.tooltip().text(), first);
        let mut failed_commit = reading.clone();
        failed_commit.observed_at_ms = 2200;
        failed_commit.commit = Reading::ApiError { api: "GetPerformanceInfo", code: 5 };
        failed_commit.system_cache = Reading::Unavailable;
        presenter.observe_cycle(&failed_commit, cycle, 2200);
        let text = presenter.tooltip().text();
        assert_eq!(text.matches("stale").count(), 2, "{text}");
        assert!(text.contains("2.00 GiB · stale 0s"), "{text}");
        assert_eq!(presenter.key().percent, Some(42));
        reading.observed_at_ms = 2300;
        presenter.observe_cycle(&reading, cycle, 2300);
        assert_eq!(presenter.tooltip().text(), first);

        reading.observed_at_ms = 2500;
        reading.pagefile = Reading::Available(MemoryMetrics::default());
        presenter.observe_cycle(&reading, cycle, 2500);
        assert_eq!(presenter.values().pagefile, None);
        assert!(presenter.tooltip().text().contains("Pagefile: none"));
    }

    #[test]
    fn monitor_tray_handles_first_error_missing_ticks_and_short_resume() {
        for mode in crate::g2_timer::TimerMode::ALL {
            let mut presenter = TrayPresenter::default();
            let cycle = crate::g2_timer::TimerCycle {
                at_ms: 0, mode,
                kind: crate::g2_timer::CycleKind::Periodic { tick: 0 },
                snapshot: crate::g2_timer::SnapshotKind::Heavy,
                auto_decision: false,
            };
            let missing = snap(Reading::Unavailable, Reading::Unavailable, Reading::Unavailable);
            presenter.observe_cycle(&missing, cycle, 0);
            assert!(!presenter.tooltip().text().contains("0%"));
            assert!(!presenter.tooltip().text().contains("stale"));
            let mut good = full(0);
            good.commit = Reading::Available(crate::status::CommitMetrics::new(8 * GIB, 8 * GIB));
            presenter.observe_cycle(&good, cycle, 0);
            assert_eq!(presenter.key().percent, Some(0));
            let fresh = presenter.tooltip().text();
            assert!(fresh.contains("headroom: 0 B"));
            for tick in 1..mode.heavy_every_ticks() {
                let at = u64::from(tick * mode.base_period_ms());
                good.observed_at_ms = at;
                presenter.observe_light(good.sample(), mode, at);
                assert_eq!(presenter.tooltip().text(), fresh, "{mode:?} tick {tick}");
            }
            presenter.refresh_age(10_000);
            presenter.taskbar_created();
            assert_eq!(presenter.key().percent, None);
            assert_eq!(presenter.tooltip().text().matches("stale").count(), 4);
            good.observed_at_ms = 10_010;
            presenter.observe_cycle(&good, cycle, 10_010);
            assert_eq!(presenter.tooltip().text(), fresh);
            presenter.note_resume(10_011);
            assert_eq!(presenter.tooltip().text().matches("stale").count(), 4);
            assert_eq!(presenter.key().percent, None);
            let _ = presenter.set_labels(TooltipLabels {
                physical: "界".repeat(90), pagefile: "🚀".repeat(80),
                system_cache: "Ф".repeat(90), unknown: "—".into(), russian: true,
            });
            presenter.refresh_age(u64::MAX);
            let short = presenter.tooltip().text();
            assert_eq!(short.matches("устар. 99+д").count(), 4, "{short}");
            assert!(short.contains("% от пика"), "{short}");
            assert!(short.contains("Запас: 0 Б"), "{short}");
            assert!(presenter.tooltip().len() <= TOOLTIP_MAX_UNITS);
        }
    }

    #[test]
    fn tiny_positive_headroom_is_not_displayed_as_zero() {
        assert_eq!(super::memory_amount(0, false), "0 B");
        assert_eq!(super::memory_amount(4096, false), "4.0 KiB");
        assert_eq!(super::memory_amount(4096, true), "4,0 КиБ");
        assert_eq!(super::memory_amount(GIB, true), "1,00 ГиБ");
    }

    #[test]
    fn tooltip_matches_c_three_line_format() {
        let values = TrayValues {
            physical: Some(TrayMetric { percent: 42, free_bytes: 0, total_bytes: 0 }),
            pagefile: Some(TrayMetric { percent: 10, free_bytes: 0, total_bytes: 0 }),
            system_cache: Some(TrayMetric { percent: 0, free_bytes: 0, total_bytes: 0 }),
        };
        let tooltip = Tooltip::from_values(&TooltipLabels::default(), &values);
        let expected = "Physical memory: 42%\r\nPagefile: 10%\r\nSystem working set: 0%";
        assert_eq!(tooltip.text(), expected);
        let units: Vec<u16> = expected.encode_utf16().collect();
        assert_eq!(tooltip.units(), units.as_slice());
        assert_eq!(tooltip.len(), units.len());
        assert_eq!(tooltip.to_string(), expected);
        assert!(!tooltip.is_empty());
        assert!(Tooltip::default().is_empty());
    }

    #[test]
    fn tooltip_uses_unknown_placeholder_for_missing_values() {
        let labels = TooltipLabels { unknown: "нет данных".to_owned(), ..Default::default() };
        let values = TrayValues {
            physical: Some(TrayMetric { percent: 0, free_bytes: 0, total_bytes: 0 }),
            pagefile: None,
            system_cache: None,
        };
        let tooltip = Tooltip::from_values(&labels, &values);
        assert_eq!(
            tooltip.text(),
            "Physical memory: 0%\r\nPagefile: нет данных\r\nSystem working set: нет данных"
        );
    }

    #[test]
    fn tooltip_truncation_keeps_valid_utf16_without_splitting_surrogate() {
        // 126 ASCII units + a surrogate pair = 128 units, one over the limit:
        // the half pair must be dropped, not cut.
        let cut = format!("{}😀", "a".repeat(126));
        let units = utf16_prefix(&cut, TOOLTIP_MAX_UNITS);
        assert_eq!(units.len(), 126);
        assert!(String::from_utf16(&units).is_ok());

        // Exactly 127 units: the emoji fully fits.
        let fits = format!("{}😀", "a".repeat(125));
        let units = utf16_prefix(&fits, TOOLTIP_MAX_UNITS);
        assert_eq!(units.len(), 127);
        assert_eq!(String::from_utf16(&units).unwrap(), fits);

        let tooltip = Tooltip::from_text(&format!("{}😀", "x".repeat(126)));
        assert_eq!(tooltip.len(), 126);
        assert!(String::from_utf16(tooltip.units()).is_ok());
    }

    #[test]
    fn tooltip_long_localised_labels_fit_sz_tip() {
        let labels = TooltipLabels {
            physical: "Ф".repeat(80),
            pagefile: "P".repeat(80),
            system_cache: "S".repeat(80),
            unknown: "n/a".to_owned(),
            russian: true,
        };
        let tooltip = Tooltip::from_values(&labels, &TrayValues::default());
        assert!(tooltip.len() <= TOOLTIP_MAX_UNITS);
        assert!(tooltip.len() > 100);
        assert!(String::from_utf16(tooltip.units()).is_ok());
    }

    #[test]
    fn m5_tooltip_diff_is_exact_utf16() {
        let a = Tooltip::from_text("Physical memory: 42%\r\nPagefile: 10%\r\nSystem working set: 5%");
        let b = Tooltip::from_text("Physical memory: 42%\r\nPagefile: 11%\r\nSystem working set: 5%");
        assert_ne!(a, b);
        assert_ne!(a.units(), b.units());
        assert_eq!(a, Tooltip::from_text(&a.text()));
        assert_ne!(Tooltip::from_text("é"), Tooltip::from_text("e\u{301}"));
    }

    #[test]
    fn nine_rows_use_c_order_and_value_format() {
        let labels = TooltipLabels::default();
        let values = TrayValues {
            physical: Some(TrayMetric { percent: 42, free_bytes: 1536, total_bytes: 1024 * 1024 }),
            pagefile: None,
            system_cache: Some(TrayMetric { percent: 100, free_bytes: 0, total_bytes: 2048 }),
        };
        let rows = ListRows::from_values(&labels, &values);
        assert_eq!(rows.as_array().len(), 9);
        let rows = rows.as_array();
        assert_eq!(rows[0], ListRow { text: "42%".to_owned(), percent: Some(42) });
        assert_eq!(rows[1].text, format_bytes_size(1536));
        assert_eq!(rows[1].text, "1.50 KB");
        assert_eq!(rows[1].percent, Some(42));
        assert_eq!(rows[2].text, "1.00 MB");
        assert_eq!(rows[2].percent, Some(42));
        for row in &rows[3..6] {
            assert_eq!(row.text, "n/a");
            assert_eq!(row.percent, None);
        }
        assert_eq!(rows[6].text, "100%");
        assert_eq!(rows[6].percent, Some(100));
        assert_eq!(rows[7].text, "0 bytes");
        assert_eq!(rows[8].text, "2.00 KB");
        assert_eq!(rows[8].percent, Some(100));
        assert_eq!(rows.iter().count(), 9);
    }

    #[test]
    fn row_diff_reports_text_and_percent_changes() {
        let labels = TooltipLabels::default();
        let values = TrayValues {
            physical: Some(TrayMetric { percent: 42, free_bytes: 1024, total_bytes: 2048 }),
            pagefile: Some(TrayMetric { percent: 10, free_bytes: 2048, total_bytes: 4096 }),
            system_cache: Some(TrayMetric { percent: 5, free_bytes: 1024, total_bytes: 2048 }),
        };
        let base = ListRows::from_values(&labels, &values);
        assert!(base.diff(&base.clone()).is_empty());
        assert_eq!(RowDiff::EMPTY.bits(), 0);
        assert_eq!(RowDiff::all().bits(), 0x1ff);
        assert_eq!(RowDiff::all().len(), 9);

        let mut values = values;
        values.pagefile = None;
        let changed = base.diff(&ListRows::from_values(&labels, &values));
        assert_eq!(changed.bits(), 0b111_000);
        assert_eq!(changed.len(), 3);
        assert_eq!(changed.iter().collect::<Vec<_>>(), vec![3, 4, 5]);
        assert!(changed.contains(5));
        assert!(!changed.contains(6));
        assert!(!changed.contains(9));

        // A percent-only change alters the colour lParam of all three rows of
        // that metric even when the bytes text is identical.
        let values2 = TrayValues {
            physical: Some(TrayMetric { percent: 43, free_bytes: 1024, total_bytes: 2048 }),
            pagefile: Some(TrayMetric { percent: 10, free_bytes: 2048, total_bytes: 4096 }),
            system_cache: Some(TrayMetric { percent: 5, free_bytes: 1024, total_bytes: 2048 }),
        };
        let changed = base.diff(&ListRows::from_values(&labels, &values2));
        assert_eq!(changed.iter().collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn observe_reports_only_changed_rows() {
        let mut presenter = TrayPresenter::default();
        assert_eq!(presenter.observe(&full(42)).len(), 9);
        assert!(presenter.observe(&full(42)).is_empty());

        let pagefile_changed = snap(
            metric(42, 3 * GIB, 8 * GIB),
            metric(11, GIB, 2 * GIB),
            metric(5, GIB, 4 * GIB),
        );
        let diff = presenter.observe(&pagefile_changed);
        assert_eq!(diff.iter().collect::<Vec<_>>(), vec![3, 4, 5]);

        let physical_changed = snap(
            metric(43, 3 * GIB, 8 * GIB),
            metric(11, GIB, 2 * GIB),
            metric(5, GIB, 4 * GIB),
        );
        let diff = presenter.observe(&physical_changed);
        assert_eq!(diff.iter().collect::<Vec<_>>(), vec![0, 1, 2]);
        assert!(presenter.observe(&physical_changed).is_empty());
    }

    #[test]
    fn labels_change_updates_tooltip_and_only_unknown_rows() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        presenter.flush(0, &mut sink);

        assert_eq!(presenter.observe(&full(42)).len(), 9);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        let token = sink.creates().last().unwrap().0;
        let icons_built = sink.creates().len();

        let no_diff = presenter.set_labels(TooltipLabels {
            physical: "Физпамять".to_owned(),
            pagefile: "Файл подкачки".to_owned(),
            system_cache: "Кэш".to_owned(),
            unknown: "н/д".to_owned(),
            russian: true,
        });
        assert!(no_diff.is_empty(), "all-available rows do not depend on label text");
        assert_eq!(presenter.tooltip().text(), "Физпамять: 42%\r\nФайл подкачки: 10%\r\nКэш: 5%");
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        let last = sink.sends().last().unwrap().clone();
        assert_eq!(last.0, TrayChange::Modify);
        assert_eq!(last.1, Some(token));
        assert_eq!(last.2, presenter.tooltip().units());
        assert_eq!(sink.creates().len(), icons_built, "label text does not rebuild the icon");
    }

    // -----------------------------------------------------------------------
    // Change decision, retry schedule
    // -----------------------------------------------------------------------

    #[test]
    fn tray_change_decision_table() {
        for &has in &[false, true] {
            for &want in &[false, true] {
                for &icon in &[false, true] {
                    for &tip in &[false, true] {
                        let expected = if !has && want {
                            TrayChange::Add
                        } else if has && !want {
                            TrayChange::Delete
                        } else if has && want && (icon || tip) {
                            TrayChange::Modify
                        } else {
                            TrayChange::None
                        };
                        assert_eq!(
                            TrayChange::decide(has, want, icon, tip),
                            expected,
                            "has={has} want={want} icon={icon} tip={tip}"
                        );
                    }
                }
            }
        }
        assert!(TrayChange::None.is_none());
        assert!(!TrayChange::Add.is_none());
    }

    #[test]
    fn retry_delay_schedule_is_1_2_5_then_30_seconds() {
        assert_eq!(retry_delay_ms(1), 1_000);
        assert_eq!(retry_delay_ms(2), 2_000);
        assert_eq!(retry_delay_ms(3), 5_000);
        assert_eq!(retry_delay_ms(4), 30_000);
        assert_eq!(retry_delay_ms(5), 30_000);
        assert_eq!(retry_delay_ms(1_000), 30_000);
        assert_eq!(RETRY_DELAYS_MS, [1_000, 2_000, 5_000, 30_000]);
    }

    // -----------------------------------------------------------------------
    // M5 — shell only on change
    // -----------------------------------------------------------------------

    #[test]
    fn m5_first_flush_adds_once_then_is_silent() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        assert_eq!(presenter.observe(&full(42)).len(), 9);
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.creates().len(), 1);
        let token = sink.creates()[0].0;
        let sends = sink.sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].0, TrayChange::Add);
        assert_eq!(sends[0].1, Some(token));
        assert_eq!(sends[0].2, presenter.tooltip().units());
        assert_eq!(presenter.tooltip().text(), "Physical memory: 42%\r\nPagefile: 10%\r\nSystem working set: 5%");

        let calls_before = sink.calls.len();
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.calls.len(), calls_before, "no NIM_MODIFY when nothing changed");
        assert_eq!(presenter.pending_change(), TrayChange::None);
        assert_eq!(sink.live.len(), 1);
        assert!(sink.live.contains(&token));
    }

    #[test]
    fn m5_tooltip_only_change_modifies_without_rebuilding_icon() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let token = sink.creates()[0].0;

        let pagefile_changed = snap(
            metric(42, 3 * GIB, 8 * GIB),
            metric(11, GIB, 2 * GIB),
            metric(5, GIB, 4 * GIB),
        );
        let diff = presenter.observe(&pagefile_changed);
        assert_eq!(diff.iter().collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));

        assert_eq!(sink.creates().len(), 1, "tooltip change reuses the existing HICON");
        let sends = sink.sends();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[1].0, TrayChange::Modify);
        assert_eq!(sends[1].1, Some(token));
        assert_ne!(sends[1].2, sends[0].2);
        assert_eq!(sends[1].2, presenter.tooltip().units());
        assert!(sink.destroys().is_empty());
        assert_eq!(sink.live.len(), 1);

        // A tooltip-only MODIFY can also discover a missing registration.
        sink.registered = false;
        let _ = presenter.observe(&full(42));
        assert_eq!(
            presenter.flush(2_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 3_000 }
        );
        assert_eq!(presenter.flush(3_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.sends().last(), sends.first());
        assert_eq!(sink.creates().len(), 1);
        assert!(sink.destroys().is_empty());
    }

    #[test]
    fn m5_row_only_change_does_not_touch_the_shell() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let calls_before = sink.calls.len();

        // Same percent and total, different available bytes: only row 1
        // ("Available") changes while the tooltip shows only percentages.
        let bytes_changed = snap(
            metric(42, 2 * GIB, 8 * GIB),
            metric(10, GIB, 2 * GIB),
            metric(5, GIB, 4 * GIB),
        );
        let diff = presenter.observe(&bytes_changed);
        assert_eq!(diff.iter().collect::<Vec<_>>(), vec![1]);
        assert_eq!(
            presenter.tooltip().text(),
            "Physical memory: 42%\r\nPagefile: 10%\r\nSystem working set: 5%"
        );
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.calls.len(), calls_before, "a list-only change must not send NIM_MODIFY");
        assert_eq!(sink.creates().len(), 1);
    }

    // -----------------------------------------------------------------------
    // M11 — HICON lifetime, retries, TaskbarCreated, invalid snapshot
    // -----------------------------------------------------------------------

    #[test]
    fn m11_icon_change_builds_new_icon_and_destroys_old_after_success() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        let creates = sink.creates();
        assert_eq!(creates.len(), 2);
        let new = creates[1].0;
        assert_ne!(old, new);
        assert_eq!(creates[1].1.percent, Some(41));

        let send_pos = sink.position_of_send(TrayChange::Modify, new).unwrap();
        let destroy_pos = sink.position_of_destroy(old).unwrap();
        assert!(destroy_pos > send_pos, "old HICON must survive until NIM_MODIFY succeeds");
        assert_eq!(sink.live.len(), 1);
        assert!(sink.live.contains(&new));
        assert_eq!(sink.changes(), vec![TrayChange::Add, TrayChange::Modify]);
    }

    #[test]
    fn m11_lost_registration_without_taskbar_created_readds_pending_icon() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        sink.registered = false; // Explorer forgot this icon without a broadcast.
        let _ = presenter.observe(&full(41));
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        let pending = sink.creates()[1].0;
        assert_eq!(presenter.pending_change(), TrayChange::Add);
        assert_eq!(presenter.flush(1_999, &mut sink), FlushOutcome::Waiting { retry_at_ms: 2_000 });
        assert_eq!(sink.live.len(), 2);
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert!(sink.registered);
        assert_eq!(sink.changes(), vec![TrayChange::Add, TrayChange::Modify, TrayChange::Add]);
        assert_eq!(sink.sends()[2], (TrayChange::Add, Some(pending), presenter.tooltip().units().to_vec()));
        assert_eq!(sink.creates().len(), 2);
        assert_eq!(sink.destroys(), vec![old]);
        assert_eq!(sink.live.len(), 1);
        assert_eq!(presenter.next_attempt_at_ms(), None);
        assert_eq!(presenter.flush(2_001, &mut sink), FlushOutcome::Unchanged);
    }

    #[test]
    fn m11_failed_modify_keeps_old_icon_and_retries_1_2_5_then_30() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        sink.fail_next(5);

        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        assert!(sink.live.contains(&old), "old HICON stays alive after a failed MODIFY");
        assert!(sink.destroys().is_empty(), "nothing may be destroyed before success");
        assert_eq!(
            presenter.flush(1_999, &mut sink),
            FlushOutcome::Waiting { retry_at_ms: 2_000 }
        );
        assert_eq!(
            presenter.flush(2_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 2, retry_at_ms: 4_000 }
        );
        assert_eq!(
            presenter.flush(2_500, &mut sink),
            FlushOutcome::Waiting { retry_at_ms: 4_000 }
        );
        assert_eq!(
            presenter.flush(4_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 3, retry_at_ms: 9_000 }
        );
        assert_eq!(
            presenter.flush(8_999, &mut sink),
            FlushOutcome::Waiting { retry_at_ms: 9_000 }
        );
        assert_eq!(
            presenter.flush(9_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 4, retry_at_ms: 39_000 }
        );
        assert_eq!(
            presenter.flush(39_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 5, retry_at_ms: 69_000 }
        );
        assert_eq!(
            presenter.flush(68_999, &mut sink),
            FlushOutcome::Waiting { retry_at_ms: 69_000 }
        );
        assert!(sink.destroys().is_empty(), "still no DestroyIcon before the first success");

        assert_eq!(presenter.flush(69_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.creates().len(), 2, "the pending HICON is built once and reused for every retry");
        let new = sink.creates()[1].0;
        let changes = sink.changes();
        assert_eq!(&changes[..2], &[TrayChange::Add, TrayChange::Modify]);
        assert_eq!(&changes[2..], &[TrayChange::Add; 5]);
        assert_eq!(sink.destroys(), vec![old]);
        assert_eq!(sink.live.len(), 1);
        assert!(sink.live.contains(&new));
        let last_send = sink.calls.iter().rposition(|call| matches!(call, Call::Send { .. })).unwrap();
        let destroy_pos = sink.position_of_destroy(old).unwrap();
        assert!(destroy_pos > last_send, "old HICON dies only after the successful ADD");
        assert_eq!(presenter.failures(), 0);
        assert_eq!(presenter.next_attempt_at_ms(), None);
    }

    #[test]
    fn m11_render_failure_before_modify_preserves_registration() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        sink.fail_next_create(1);
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        assert_eq!(presenter.pending_change(), TrayChange::Modify);
        assert_eq!(sink.changes(), vec![TrayChange::Add]);
        assert!(sink.live.contains(&old));
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        assert_eq!(sink.destroys(), vec![old]);
    }

    #[test]
    fn m11_taskbar_created_resets_attempts_and_uses_pending_icon_for_add() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        presenter.flush(0, &mut sink);
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        sink.fail_next(2);
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        assert_eq!(
            presenter.flush(2_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 2, retry_at_ms: 4_000 }
        );
        let pending = sink.creates()[1].0;
        assert_eq!(sink.live.len(), 2, "old accepted + one pending icon");
        assert_eq!(presenter.next_attempt_at_ms(), Some(4_000));

        presenter.taskbar_created();
        assert_eq!(presenter.failures(), 0);
        assert_eq!(presenter.next_attempt_at_ms(), None);
        assert_eq!(presenter.pending_change(), TrayChange::Add);

        sink.succeed_all();
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.creates().len(), 2, "the pending icon is reused for the ADD");
        let sends = sink.sends();
        let last = sends.last().unwrap();
        assert_eq!(last.0, TrayChange::Add);
        assert_eq!(last.1, Some(pending));
        assert_eq!(last.2, presenter.tooltip().units());
        assert_eq!(sink.destroys(), vec![old]);
        assert_eq!(sink.live.len(), 1);
        assert!(sink.live.contains(&pending));
        assert_eq!(presenter.pending_change(), TrayChange::None);

        let sends_after = sink.sends().len();
        assert_eq!(presenter.flush(3_000, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.sends().len(), sends_after);
    }

    #[test]
    fn m11_invalid_snapshot_keeps_last_good_and_does_not_modify() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        assert_eq!(presenter.observe(&full(42)).len(), 9);
        assert_eq!(presenter.key().percent, Some(42));
        let tooltip = presenter.tooltip().clone();
        let rows = presenter.rows().clone();
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let calls_before = sink.calls.len();

        // Unavailable physical, API-error pagefile, degenerate cache: no change.
        let bad = snap(
            Reading::Unavailable,
            Reading::ApiError { api: "NtQuerySystemInformation", code: 0xC000_0001 },
            degenerate(),
        );
        assert!(presenter.observe(&bad).is_empty());
        assert_eq!(presenter.key().percent, Some(42), "last good percent must survive");
        assert!(!presenter.key().warning && !presenter.key().danger);
        assert_eq!(presenter.tooltip(), &tooltip);
        assert_eq!(presenter.rows(), &rows);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.calls.len(), calls_before, "invalid snapshot must not send NIM_MODIFY");

        // An `Available` reading with zero total and no percent is also not a value.
        let all_degenerate = snap(degenerate(), degenerate(), degenerate());
        assert!(presenter.observe(&all_degenerate).is_empty());
        assert_eq!(presenter.key().percent, Some(42));
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Unchanged);
    }

    #[test]
    fn valid_zero_percent_replaces_last_good() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let diff = presenter.observe(&full(0));
        assert!(diff.contains(0));
        assert_eq!(presenter.key().percent, Some(0), "a real zero is data, not a missing value");
        assert!(!presenter.key().warning);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        assert_eq!(sink.changes(), vec![TrayChange::Add, TrayChange::Modify]);
    }

    #[test]
    fn m11_revert_releases_pending_icon_but_still_restores_lost_registration() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        presenter.flush(0, &mut sink);
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        sink.registered = false;
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        let pending = sink.creates()[1].0;
        assert_eq!(sink.live.len(), 2);

        // Back to the accepted state before the retry deadline.
        assert!(!presenter.observe(&full(40)).is_empty());
        assert_eq!(presenter.pending_change(), TrayChange::Add);
        let sends_before = sink.sends().len();
        assert_eq!(presenter.flush(1_500, &mut sink), FlushOutcome::Waiting { retry_at_ms: 2_000 });
        assert_eq!(sink.sends().len(), sends_before);
        assert_eq!(sink.destroys(), vec![pending], "an unaccepted pending icon may be released early");
        assert_eq!(sink.live.len(), 1);
        assert!(sink.live.contains(&old));
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert!(sink.registered);
        assert_eq!(sink.sends().last().unwrap().1, Some(old));
        assert_eq!(sink.creates().len(), 2, "reuse the last accepted HICON on revert");
        assert_eq!(sink.destroys(), vec![pending]);
        assert_eq!(presenter.failures(), 0);
        assert_eq!(presenter.next_attempt_at_ms(), None);

        // The backoff was cleared: the next change is attempted immediately.
        let _ = presenter.observe(&full(44));
        assert_eq!(presenter.flush(2_001, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        assert_eq!(sink.creates().len(), 3);
        assert_eq!(sink.live.len(), 1);
    }

    #[test]
    fn m11_delete_destroys_icon_only_after_success_and_can_readd() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let token = sink.creates()[0].0;

        presenter.set_visible(false);
        assert_eq!(presenter.pending_change(), TrayChange::Delete);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Delete));
        let last = sink.sends().last().unwrap().clone();
        assert_eq!(last, (TrayChange::Delete, None, Vec::new()));
        assert_eq!(sink.destroys(), vec![token]);
        assert!(sink.live.is_empty());
        assert_eq!(presenter.pending_change(), TrayChange::None);
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Unchanged);

        presenter.set_visible(true);
        assert_eq!(presenter.pending_change(), TrayChange::Add);
        assert_eq!(presenter.flush(3_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.creates().len(), 2, "the destroyed icon is rebuilt for the new ADD");
        assert_eq!(sink.live.len(), 1);
        assert_eq!(presenter.pending_change(), TrayChange::None);
    }

    #[test]
    fn m11_failed_delete_keeps_icon_and_retries() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let token = sink.creates()[0].0;

        presenter.set_visible(false);
        sink.fail_next(1);
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Delete, failures: 1, retry_at_ms: 2_000 }
        );
        assert!(sink.live.contains(&token), "failed NIM_DELETE keeps the icon alive");
        assert!(sink.destroys().is_empty());
        assert_eq!(presenter.pending_change(), TrayChange::Delete);
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Delete));
        assert_eq!(sink.destroys(), vec![token]);
        assert!(sink.live.is_empty());
        assert_eq!(presenter.pending_change(), TrayChange::None);
    }

    #[test]
    fn m11_hide_bypasses_modify_retry_and_deletes_immediately() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(40));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        let _ = presenter.observe(&full(41));
        sink.fail_next(1);
        assert_eq!(
            presenter.flush(1_000, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Modify, failures: 1, retry_at_ms: 2_000 }
        );
        let pending = sink.creates()[1].0;

        // Exit during the 1 s retry window: the old rule returned Waiting and
        // left a ghost icon in the shell.
        presenter.set_visible(false);
        assert_eq!(presenter.pending_change(), TrayChange::Delete);
        assert_eq!(presenter.flush(1_001, &mut sink), FlushOutcome::Applied(TrayChange::Delete));
        assert_eq!(sink.sends().last().unwrap().0, TrayChange::Delete);
        assert!(sink.destroys().contains(&pending), "pending HICON is released on hide");
        assert!(sink.destroys().contains(&old), "accepted HICON is released after NIM_DELETE");
        assert!(sink.live.is_empty());
        assert_eq!(presenter.pending_change(), TrayChange::None);
        assert_eq!(presenter.next_attempt_at_ms(), None);
        assert_eq!(presenter.failures(), 0);
    }

    #[test]
    fn m11_settings_change_rebuilds_icon_on_next_modify() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(50));
        presenter.flush(0, &mut sink);
        let old = sink.creates()[0].0;

        let mut settings = presenter.settings().clone();
        settings.warning_threshold = 60; // 50 is still below: flag and key unchanged
        assert!(!presenter.set_settings(settings.clone()));
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Unchanged);

        settings.warning_threshold = 50; // now warning = true
        assert!(presenter.set_settings(settings.clone()));
        assert!(presenter.key().warning);
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        assert_eq!(sink.creates().len(), 2);
        assert!(sink.creates()[1].1.warning);
        assert_eq!(sink.destroys(), vec![old]);
        let new = sink.creates()[1].0;
        assert!(sink.live.contains(&new));
        assert_eq!(sink.live.len(), 1);

        // DPI/theme/font change also changes the key and rebuilds the icon.
        let mut settings = presenter.settings().clone();
        settings.dark = true;
        settings.dpi = 120;
        settings.font = FontKey::tray_default(120);
        assert!(presenter.set_settings(settings));
        assert_eq!(presenter.flush(2_000, &mut sink), FlushOutcome::Applied(TrayChange::Modify));
        assert_eq!(sink.creates().len(), 3);
        let latest = sink.creates()[2].0;
        let key = &sink.creates()[2].1;
        assert!(key.dark);
        assert_eq!(key.dpi, 120);
        assert_eq!(key.font.height, -13);
        assert_eq!(sink.destroys(), vec![old, new]);
        assert!(sink.live.contains(&latest));
        assert_eq!(sink.live.len(), 1);
    }

    #[test]
    fn taskbar_created_while_hidden_drops_icon_without_delete() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let token = sink.creates()[0].0;
        presenter.set_visible(false);

        presenter.taskbar_created();
        assert_eq!(presenter.pending_change(), TrayChange::None, "Explorer already forgot the icon");
        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.destroys(), vec![token]);
        assert!(sink.live.is_empty());
        assert_eq!(sink.sends().len(), 1, "no NIM_DELETE is sent for an icon Explorer has already lost");
        assert_eq!(presenter.failures(), 0);
        assert_eq!(presenter.next_attempt_at_ms(), None);
    }

    // -----------------------------------------------------------------------
    // M12 — repeated TaskbarCreated recovery
    // -----------------------------------------------------------------------

    #[test]
    fn taskbar_cached_add_failures_keep_backoff_across_snapshot_refreshes() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        assert_eq!(presenter.flush(0, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        let old = sink.creates()[0].0;

        sink.registered = false;
        presenter.taskbar_created();
        sink.fail_next(5);
        let mut now = 100;
        for (index, delay) in [1_000, 2_000, 5_000, 30_000, 30_000].into_iter().enumerate() {
            let retry_at_ms = now + delay;
            assert_eq!(presenter.flush(now, &mut sink), FlushOutcome::Failed {
                change: TrayChange::Add, failures: index as u32 + 1, retry_at_ms,
            });
            // The first attempt used the cached icon. The separately queued
            // heavy snapshot can change the desired key, but cannot retry early.
            let _ = presenter.observe(&full(43));
            for early in [now + 50, retry_at_ms - 1] {
                assert_eq!(presenter.flush(early, &mut sink), FlushOutcome::Waiting { retry_at_ms });
            }
            assert_eq!(sink.sends().len(), index + 2);
            assert!(sink.live.contains(&old));
            now = retry_at_ms;
        }
        assert_eq!(sink.sends()[1].1, Some(old));
        assert_eq!(presenter.flush(now, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(presenter.flush(now + 50, &mut sink), FlushOutcome::Unchanged);
        assert_eq!(sink.creates().len(), 2);
        assert_eq!(sink.destroys(), vec![old]);
        assert_eq!(sink.live.len(), 1);
        assert_eq!(presenter.next_attempt_at_ms(), None);
    }

    #[test]
    fn m12_twenty_taskbar_cycles_readd_without_rebuild_or_destroy() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(42));
        presenter.flush(0, &mut sink);
        let token = sink.creates()[0].0;

        for cycle in 0..20u64 {
            let now = 1_000 + cycle * 100;
            presenter.taskbar_created();
            assert_eq!(presenter.pending_change(), TrayChange::Add);
            assert_eq!(presenter.flush(now, &mut sink), FlushOutcome::Applied(TrayChange::Add));
            assert_eq!(sink.creates().len(), 1, "cycle {cycle}: icon must not be rebuilt");
            assert!(sink.destroys().is_empty(), "cycle {cycle}: no DestroyIcon");
            assert_eq!(sink.live.len(), 1, "cycle {cycle}: exactly one live HICON");
            assert!(sink.live.contains(&token));
            let last = sink.sends().last().unwrap().clone();
            assert_eq!(last.0, TrayChange::Add);
            assert_eq!(last.1, Some(token));
            assert_eq!(last.2, presenter.tooltip().units(), "cycle {cycle}: full tooltip resend");
        }
        assert_eq!(sink.changes().iter().filter(|c| **c == TrayChange::Add).count(), 21);
        assert_eq!(presenter.pending_change(), TrayChange::None);
        assert_eq!(sink.live.len(), 1);
    }

    #[test]
    fn m12_twenty_taskbar_cycles_with_changing_icon_keep_one_live_icon() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(30));
        presenter.flush(0, &mut sink);

        for cycle in 1..=20u32 {
            let _ = presenter.observe(&full(30 + cycle));
            presenter.taskbar_created();
            let now = 1_000 + u64::from(cycle) * 100;
            assert_eq!(presenter.flush(now, &mut sink), FlushOutcome::Applied(TrayChange::Add));
            assert_eq!(sink.live.len(), 1, "cycle {cycle}: exactly one live HICON");
            let last = sink.sends().last().unwrap().clone();
            assert_eq!(last.0, TrayChange::Add);
            assert_eq!(last.2, presenter.tooltip().units(), "cycle {cycle}: full tooltip resend");
        }

        assert_eq!(sink.creates().len(), 21);
        assert_eq!(sink.destroys().len(), 20);
        assert_eq!(sink.changes().iter().filter(|c| **c == TrayChange::Add).count(), 21);
        assert_eq!(sink.live.len(), 1);
        let accepted = sink.creates()[20].0;
        assert!(sink.live.contains(&accepted));
        assert_eq!(presenter.pending_change(), TrayChange::None);
    }

    #[test]
    fn failed_icon_render_is_not_cached_and_retries_render_with_backoff() {
        let mut presenter = TrayPresenter::default();
        let mut sink = FakeSink::new();
        let _ = presenter.observe(&full(50));

        sink.fail_next_create(1);
        assert_eq!(
            presenter.flush(0, &mut sink),
            FlushOutcome::Failed { change: TrayChange::Add, failures: 1, retry_at_ms: 1_000 }
        );
        assert!(sink.creates().is_empty(), "failed render must not produce a cached HICON token");
        assert!(sink.sends().is_empty(), "no NIM_ADD without a rendered icon");
        assert_eq!(presenter.pending_change(), TrayChange::Add);
        assert_eq!(
            presenter.flush(999, &mut sink),
            FlushOutcome::Waiting { retry_at_ms: 1_000 }
        );

        assert_eq!(presenter.flush(1_000, &mut sink), FlushOutcome::Applied(TrayChange::Add));
        assert_eq!(sink.creates().len(), 1, "the retry renders a fresh icon");
        assert_eq!(sink.sends().len(), 1);
        assert_eq!(presenter.failures(), 0);
    }
}
