//! Native controls for the desktop memory dashboard. The host owns the window,
//! timers and commands. This view consumes the same history as the tray.

use std::cell::Cell;

use crate::g2_locale::{Labels, PreviewText, ids};
pub(crate) use crate::g2_icon::memory_amount;
use crate::g2_icon::stale_text;
use crate::g2_win_gui::{self as win, Font, Hwnd, Lparam, Lresult, Rect, TextAlignment, Wparam};
use crate::status::{CommitMetrics, MemoryMetrics, MemoryMonitor, MetricHistory, Reading};
use crate::win::Win32Error;

pub(crate) const DEFAULT_SIZE: (i32, i32) = (548, 558);
pub(crate) const MINIMUM_SIZE: (i32, i32) = (510, 452);
const BODY_UNITS: i32 = 418;

// Child IDs are shared with the desktop smoke and locale probes.
const TITLE_ID: u32 = 1100;
const PERCENT_ID: u32 = 1110;
const DETAIL_ID: u32 = 1120;
const PHYSICAL_AVAILABLE_ID: u32 = 1130;
const COMMIT_TITLE_ID: u32 = 1140;
const COMMIT_VALUE_ID: u32 = 1141;
const HEADROOM_ID: u32 = 1142;
const COMMIT_PEAK_ID: u32 = 1143;
const BAR_ID: u32 = 1150;
const STATUS_ID: u32 = 1160;
pub(crate) const DETAILS_COMMAND: u32 = 1161;
const RULE_ID: u32 = 1170;
const LEVEL_ID: u32 = 1172;

struct Text {
    hwnd: Hwnd,
    last: String,
}

impl Text {
    fn new(parent: Hwnd, id: u32, alignment: TextAlignment) -> Result<Self, Win32Error> {
        Ok(Self { hwnd: win::create_display_text(parent, id, alignment)?, last: String::new() })
    }

    fn set(&mut self, text: &str) -> bool {
        if self.last == text { return true; }
        if win::set_window_text(self.hwnd, text).is_err() { return false; }
        self.last.clear();
        self.last.push_str(text);
        true
    }

    fn set_marked(&mut self, text: &str, age: Option<u64>, ru: bool) -> bool {
        if age.is_none() { self.set(text) } else { self.set(&marked(text, age, ru)) }
    }
}

// Keep only the numeric inputs of successfully displayed, fresh readings.
// Errors, missed deadlines and resume always go through normal formatting;
// this also makes the first successful recovery repaint identical numbers.
#[derive(Default)]
struct DisplayedReadings {
    memory: [Option<MemoryMetrics>; 3],
    commit: Option<(CommitMetrics, bool)>,
    level: Option<(Pressure, u8, bool)>,
}

impl DisplayedReadings {
    fn show_level(
        &mut self, percent: Option<u32>, levels: [u32; 2], russian: bool,
        set: impl FnOnce(&str) -> bool,
    ) -> Pressure {
        let pressure = Pressure::from_percent(percent, levels);
        // The text depends on the active threshold, not the exact RAM usage.
        // Keep paint independent of a failed text update and retry next time.
        let next = percent.map(|_| (pressure, pressure.threshold(levels), russian));
        if next.is_none() || self.level != next {
            self.level = if set(&pressure.caption(percent, levels, russian)) { next } else { None };
        }
        pressure
    }

    fn changes(&mut self, monitor: &MemoryMonitor) -> ([bool; 3], bool) {
        fn fresh<T: Copy>(history: &MetricHistory<T>, now: u64) -> Option<T> {
            history.value().copied().filter(|_| history.stale_age_ms(now).is_none())
        }
        fn changed<T: Copy + Eq>(last: &mut Option<T>, next: Option<T>) -> bool {
            let refresh = next.is_none() || *last != next;
            *last = next;
            refresh
        }
        let now = monitor.now_ms;
        let readings = [&monitor.physical, &monitor.pagefile, &monitor.system_cache];
        let memory = std::array::from_fn(|i| changed(&mut self.memory[i], fresh(readings[i], now)));
        let commit = fresh(&monitor.commit, now).map(|value| (value, monitor.between_peak_bytes().is_some()));
        (memory, changed(&mut self.commit, commit))
    }
}

struct Metric {
    title: Text,
    percent: Text,
    detail: Text,
    bar: Hwnd,
    position: u32,
}

impl Metric {
    fn new(parent: Hwnd, index: u32, physical: bool) -> Result<Self, Win32Error> {
        let percent = if physical { TextAlignment::Start } else { TextAlignment::End };
        let detail = if physical { TextAlignment::End } else { TextAlignment::Start };
        Ok(Self {
            title: Text::new(parent, TITLE_ID + index, TextAlignment::Start)?,
            percent: Text::new(parent, PERCENT_ID + index, percent)?,
            detail: Text::new(parent, DETAIL_ID + index, detail)?,
            bar: win::create_memory_bar(parent, BAR_ID + index)?,
            position: 0,
        })
    }

    fn show_percent(&mut self, percent: Option<u32>, suffix: Option<&str>) -> bool {
        let applied = match (percent, suffix) {
            (None, _) => self.percent.set("—"),
            (Some(value), Some(suffix)) => self.percent.set(&format!("{value}% {suffix}")),
            (Some(value), None) => self.percent.set(&format!("{value}%")),
        };
        let position = percent.unwrap_or(0);
        if self.position != position {
            win::set_memory_bar(self.bar, position);
            self.position = position;
        }
        applied
    }
}

struct DashboardFonts {
    dpi: u32,
    body: Font,
    heading: Font,
    title: Font,
    hero: Font,
}

pub(crate) struct Dashboard {
    parent: Hwnd,
    displayed: DisplayedReadings,
    metrics: [Metric; 3],
    level: Text,
    physical_available: Text,
    headroom: Text,
    commit_title: Text,
    commit_value: Text,
    commit_peak: Text,
    rules: [Text; 2],
    status: Text,
    details: Option<Hwnd>,
    showing_details: bool,
    fonts: Option<DashboardFonts>,
    palette: Option<Palette>,
    pressure: Pressure,
    elevated: bool,
    rtl: bool,
}

impl Dashboard {
    pub(crate) fn new(parent: Hwnd, elevated: bool) -> Result<Self, Win32Error> {
        let details = if elevated {
            let button = win::create_button(parent, DETAILS_COMMAND, "Details", 0, 0, 0, 0)?;
            win::set_control_visible(button, false);
            Some(button)
        } else { None };
        Ok(Self {
            parent,
            displayed: DisplayedReadings::default(),
            metrics: [
                Metric::new(parent, 0, true)?,
                Metric::new(parent, 1, false)?,
                Metric::new(parent, 2, false)?,
            ],
            level: Text::new(parent, LEVEL_ID, TextAlignment::Start)?,
            physical_available: Text::new(parent, PHYSICAL_AVAILABLE_ID, TextAlignment::End)?,
            headroom: Text::new(parent, HEADROOM_ID, TextAlignment::End)?,
            commit_title: Text::new(parent, COMMIT_TITLE_ID, TextAlignment::Start)?,
            commit_value: Text::new(parent, COMMIT_VALUE_ID, TextAlignment::End)?,
            commit_peak: Text::new(parent, COMMIT_PEAK_ID, TextAlignment::Start)?,
            rules: [
                Text::new(parent, RULE_ID, TextAlignment::Start)?,
                Text::new(parent, RULE_ID + 1, TextAlignment::Start)?,
            ],
            status: Text::new(parent, STATUS_ID, TextAlignment::Wrapped)?,
            details,
            showing_details: false,
            fonts: None,
            palette: None,
            pressure: Pressure::Normal,
            elevated,
            rtl: false,
        })
    }

    fn set_fonts(&mut self, dpi: u32) -> Result<(), Win32Error> {
        if self.fonts.as_ref().is_some_and(|fonts| fonts.dpi == dpi) {
            return Ok(());
        }
        let font = |size, weight| Font::create("Segoe UI", -win::scale_for_dpi(size, dpi), weight, false);
        let fonts = DashboardFonts {
            dpi, body: font(14, 400)?, heading: font(15, 600)?,
            title: font(18, 600)?, hero: font(48, 600)?,
        };
        for (index, metric) in self.metrics.iter().enumerate() {
            let percent_font = if index == 0 { &fonts.hero } else { &fonts.heading };
            win::set_control_font(metric.title.hwnd, if index == 0 { &fonts.title } else { &fonts.heading });
            win::set_control_font(metric.percent.hwnd, percent_font);
            win::set_control_font(metric.detail.hwnd, &fonts.body);
        }
        win::set_control_font(self.level.hwnd, &fonts.body);
        win::set_control_font(self.physical_available.hwnd, &fonts.heading);
        win::set_control_font(self.headroom.hwnd, &fonts.body);
        win::set_control_font(self.commit_title.hwnd, &fonts.heading);
        win::set_control_font(self.commit_value.hwnd, &fonts.heading);
        win::set_control_font(self.commit_peak.hwnd, &fonts.body);
        for rule in &self.rules {
            win::set_control_font(rule.hwnd, &fonts.body);
        }
        win::set_control_font(self.status.hwnd, &fonts.body);
        if let Some(details) = self.details {
            win::set_control_font(details, &fonts.body);
        }
        self.fonts = Some(fonts);
        Ok(())
    }

    pub(crate) fn invalidate_readings(&mut self) {
        self.displayed = DisplayedReadings::default();
    }

    pub(crate) fn set_rtl(&mut self, rtl: bool) {
        if self.rtl != rtl { self.invalidate_readings(); }
        self.rtl = rtl;
        for metric in &self.metrics {
            for hwnd in [metric.title.hwnd, metric.percent.hwnd, metric.detail.hwnd, metric.bar] {
                win::set_rtl_layout(hwnd, rtl);
            }
        }
        for text in [&self.level, &self.physical_available, &self.headroom, &self.commit_title, &self.commit_value,
            &self.commit_peak, &self.rules[0], &self.rules[1], &self.status] {
            win::set_rtl_layout(text.hwnd, rtl);
        }
        if let Some(details) = self.details {
            win::set_rtl_layout(details, rtl);
        }
    }

    pub(crate) fn set_palette(&mut self, palette: Palette) {
        if self.palette == Some(palette) {
            return;
        }
        self.palette = Some(palette);
        PAINT.with(|state| {
            if let Some(mut paint) = state.get() {
                paint.palette = palette;
                state.set(Some(paint));
            }
        });
        for (index, metric) in self.metrics.iter().enumerate() {
            let fill = if index == 0 { palette.usage(self.pressure) } else { palette.secondary };
            win::color_memory_bar(metric.bar, fill, palette.track);
        }
        win::repaint_controls(self.parent);
        if let Some(settings) = SETTINGS_PAINT.with(Cell::get) {
            win::repaint_controls(settings.parent);
        }
    }

    pub(crate) fn layout(
        &mut self, width: i32, height: i32, dpi: u32, settings: Hwnd, primary: Hwnd,
    ) -> Result<(), Win32Error> {
        let view = Layout::new(width, height, dpi);
        let px = |value| win::scale_for_dpi(value, dpi);
        let y = |value| view.y(value);
        let left = view.left;
        let right = view.right;
        let content_width = right - left;
        let place = |hwnd, x, top, w, h| win::place_child(hwnd, x, y(top), w, y(top + h) - y(top));
        let bar = |hwnd, top, h| {
            let thickness = px(h).min(y(top + h) - y(top)).max(1);
            win::place_memory_bar(hwnd, left, y(top), content_width, thickness)
        };
        // The action footer is reserved first, even on a short work area.
        // Scale the readings to their actual space, including high DPI.
        let font_dpi = view.font_dpi(dpi);
        let glyph = |value| win::scale_for_dpi(value, font_dpi);
        self.set_fonts(font_dpi)?;
        let columns = view.reading_widths(dpi, self.rtl);
        let status_y = view.end - px(90);
        let button_y = view.end - px(50);
        let primary_width = (content_width * 3 / 5).min(px(272));
        let settings_width = (content_width - primary_width - px(8)).clamp(0, px(152));
        let actions = Rect::new(right - primary_width, button_y, right, button_y + px(40));
        let [physical, pagefile, cache] = &self.metrics;
        let center = (y(20) + y(46)) / 2;
        PAINT.with(|state| {
            state.set(Some(Paint {
                parent: self.parent,
                palette: self.palette.unwrap_or(Palette::LIGHT),
                hero: view.card(12, 148),
                readings: view.card(158, 359),
                automation: view.card(364, BODY_UNITS),
                rail: view.rail(),
                dividers: [view.rule(234), view.rule(306)],
                icon: Rect::new(left, center - glyph(10), left + glyph(22), center + glyph(10)),
                split: self.elevated.then_some(actions),
                pressure: self.pressure,
                hero_labels: [physical.title.hwnd, physical.percent.hwnd, physical.detail.hwnd,
                    self.level.hwnd, self.physical_available.hwnd, self.headroom.hwnd],
                rule_labels: [self.rules[0].hwnd, self.rules[1].hwnd],
                accented: [physical.percent.hwnd, self.level.hwnd],
                muted: [physical.detail.hwnd, self.headroom.hwnd, pagefile.detail.hwnd,
                    cache.detail.hwnd, self.commit_peak.hwnd, self.rules[1].hwnd],
                status: self.status.hwnd,
                settings,
                primary_button: (!self.elevated).then_some(primary),
                details: self.details,
                dpi: font_dpi,
            }));
        });

        let icon_space = glyph(32).min(content_width);
        place(physical.title.hwnd, left + icon_space, 20, content_width - icon_space, 26)?;
        // Keep the entire first row for long titles and stale markers.
        // The small line explains the color using the user's tray thresholds.
        place(physical.percent.hwnd, left, 46, columns.percent, 56)?;
        place(self.level.hwnd, left, 102, columns.percent, 21)?;
        place(physical.detail.hwnd, right - columns.text, 46, columns.text, 23)?;
        place(self.physical_available.hwnd, right - columns.text, 69, columns.text, 24)?;
        place(self.headroom.hwnd, right - columns.text, 93, columns.text, 25)?;
        bar(physical.bar, 127, 8)?;

        for (metric, top) in [(pagefile, 168), (cache, 240)] {
            place(metric.title.hwnd, left, top, columns.text, 23)?;
            place(metric.percent.hwnd, right - columns.percent, top, columns.percent, 23)?;
            place(metric.detail.hwnd, left, top + 23, content_width, 22)?;
            bar(metric.bar, top + 49, 5)?;
        }
        place(self.commit_title.hwnd, left, 309, columns.commit_title, 23)?;
        place(self.commit_value.hwnd, right - columns.commit_value, 309, columns.commit_value, 23)?;
        place(self.commit_peak.hwnd, left, 332, content_width, 22)?;
        place(self.rules[0].hwnd, left, 368, content_width, 22)?;
        place(self.rules[1].hwnd, left, 390, content_width, 22)?;

        let mut status_width = content_width;
        if let Some(details) = self.details && self.showing_details {
            let width = px(92).min(content_width / 4);
            win::place_child(details, right - width, status_y + px(1), width, px(34))?;
            status_width = (content_width - width - px(6)).max(0);
        }
        win::place_child(self.status.hwnd, left, status_y, status_width, button_y - status_y)?;
        win::place_child(settings, left - px(2), button_y, settings_width, px(40))?;
        let gap = if self.elevated { px(3) } else { px(2) };
        let x = if self.elevated { actions.left + gap } else { actions.left };
        let end = if self.elevated { right - gap } else { right + gap };
        let inset = if self.elevated { gap } else { 0 };
        win::place_child(primary, x, button_y + inset, (end - x).max(0), px(40) - 2 * inset)?;
        Ok(())
    }

    pub(crate) fn show_readings(
        &mut self, monitor: &MemoryMonitor, labels: &Labels, levels: [u32; 2],
    ) {
        let now = monitor.now_ms;
        let ru = labels.language() == "Русский";
        let percent = monitor.physical.value().and_then(|m| m.usage_percent)
            .filter(|_| monitor.physical.stale_age_ms(now).is_none());
        let pressure = self.displayed.show_level(percent, levels, ru, |text| self.level.set(text));
        if pressure != self.pressure {
            self.pressure = pressure;
            PAINT.with(|state| {
                if let Some(mut paint) = state.get() {
                    paint.pressure = pressure;
                    state.set(Some(paint));
                    win::repaint_decoration(self.parent, &paint.hero);
                    for child in paint.hero_labels {
                        win::repaint_controls(child);
                    }
                }
            });
            if let Some(palette) = self.palette {
                win::color_memory_bar(self.metrics[0].bar, palette.usage(pressure), palette.track);
            }
        }
        let (changed, commit_changed) = self.displayed.changes(monitor);
        if !commit_changed && !changed.contains(&true) { return; }

        let amount = |bytes| memory_amount(bytes, ru);
        let available = |bytes| available_text(labels.text(ids::IDS_ITEM_2), &amount(bytes), self.rtl);
        let of = PreviewText::Of.get(labels);
        let pending = PreviewText::ReadingMemory.get(labels);
        let unavailable = PreviewText::Unavailable.get(labels);

        for (index, metric) in self.metrics.iter_mut().enumerate() {
            if !changed[index] { continue; }
            let (title, reading) = match index {
                0 => (if ru { "Оперативная память" } else { labels.text(ids::IDS_GROUP_1) }, &monitor.physical),
                1 => (labels.pagefile_title(), &monitor.pagefile),
                _ => (labels.cache_title(), &monitor.system_cache),
            };
            let mut applied = metric.title.set_marked(title, reading.stale_age_ms(now), ru);
            let value = reading.value();
            let suffix = (index == 2).then(|| PreviewText::OfPeak.get(labels));
            applied &= metric.show_percent(value.and_then(|m| m.usage_percent), suffix);
            let detail = reading_text(reading, pending, unavailable, |m: &MemoryMetrics| {
                if index == 1 && m.total_bytes == 0 { return PreviewText::NoPagefile.get(labels).to_owned(); }
                let (used, total) = (amount(m.used_bytes), amount(m.total_bytes));
                match index {
                    0 => format!("{} {used} {of} {total}", PreviewText::Used.get(labels)),
                    1 => format!("{used} / {total}  ·  {}", available(m.available_bytes)),
                    _ => format!("{} {used}  ·  {} {total}", PreviewText::Current.get(labels), PreviewText::Peak.get(labels)),
                }
            });
            applied &= metric.detail.set(&detail);
            if index == 0 {
                let free = value.map_or_else(String::new, |m| available(m.available_bytes));
                applied &= self.physical_available.set(&free);
            }
            if !applied { self.displayed.memory[index] = None; }
        }
        if !commit_changed { return; }
        let age = monitor.commit.stale_age_ms(now);
        let headroom_label = match (ru, age.is_some()) {
            (true, false) => "Запас до лимита выделения",
            (true, true) => "Запас",
            (false, false) => "Commit headroom",
            (false, true) => "Headroom",
        };
        let headroom = monitor.commit.value().map_or_else(
            || if monitor.commit.latest().is_some() { unavailable } else { "—" }.to_owned(),
            |m| amount(m.available_bytes),
        );
        let mut applied = self.headroom.set_marked(&available_text(headroom_label, &headroom, self.rtl), age, ru);
        let title = if age.is_some() {
            if ru { "Выделено" } else { "Commit" }
        } else { PreviewText::Commit.get(labels) };
        applied &= self.commit_title.set_marked(title, age, ru);
        let commit = reading_text(&monitor.commit, pending, unavailable,
            |m| format!("{} {of} {}", amount(m.committed_bytes), amount(m.limit_bytes)));
        applied &= self.commit_value.set(&commit);
        let peak = monitor.commit.value().and_then(|value| value.peak_bytes);
        let title = match (ru, monitor.between_peak_bytes().is_some()) {
            (true, true) => "Новый пик выделения между опросами",
            (false, true) => "New commit peak between readings",
            (true, false) => "Пик выделения с запуска Windows",
            (false, false) => "Commit peak since startup",
        };
        let peak = peak.map_or_else(|| "—".to_owned(), amount);
        applied &= self.commit_peak.set_marked(&format!("{title} · {peak}"), age, ru);
        if !applied { self.displayed.commit = None; }
    }

    pub(crate) fn show_rules(&mut self, threshold: &str, interval: &str) {
        self.rules[0].set(threshold);
        self.rules[1].set(interval);
    }

    /// Only a change in the space reserved for the button needs a relayout.
    pub(crate) fn show_status(&mut self, status: &str, action: Option<&str>) -> bool {
        self.status.set(status);
        let Some(details) = self.details else { return false; };
        if let Some(text) = action {
            let _ = win::set_window_text(details, text);
        }
        if self.showing_details == action.is_some() { return false; }
        self.showing_details = action.is_some();
        win::set_control_visible(details, self.showing_details);
        true
    }

    pub(crate) fn is_details_button(&self, control: Lparam) -> bool {
        self.showing_details && self.details.is_some_and(|button| button.as_raw() as Lparam == control)
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        PAINT.with(|state| {
            if state.get().is_some_and(|paint| paint.parent == self.parent) {
                state.set(None);
                SETTINGS_PAINT.with(|settings| settings.set(None));
            }
        });
    }
}

fn available_text(label: &str, amount: &str, rtl: bool) -> String {
    // Keep an RTL label from splitting a Latin unit from its leading number.
    let mark = if rtl { "\u{200E}" } else { "" };
    format!("{label} {mark}{amount}")
}

fn marked(text: &str, age_ms: Option<u64>, russian: bool) -> String {
    match age_ms {
        Some(age) => format!("{text} · {}", stale_text(age, russian)),
        None => text.to_owned(),
    }
}

fn reading_text<T: Copy>(
    reading: &MetricHistory<T>, pending: &str, unavailable: &str, display: impl FnOnce(&T) -> String,
) -> String {
    if let Some(value) = reading.value() {
        return display(value);
    }
    match reading.latest() {
        Some(Reading::ApiError { code, .. }) => format!("{unavailable} (0x{code:08X})"),
        Some(_) => unavailable.to_owned(),
        None => pending.to_owned(),
    }
}

struct ReadingWidths {
    percent: i32,
    text: i32,
    commit_title: i32,
    commit_value: i32,
}

// Keep related figures together when maximized. Distribute moderate amounts
// of extra height between rows, then center the whole reading column.
#[derive(Clone, Copy)]
struct Layout {
    left: i32,
    right: i32,
    inset: i32,
    top: i32,
    body: i32,
    end: i32,
}

impl Layout {
    fn new(width: i32, height: i32, dpi: u32) -> Self {
        let px = |value| win::scale_for_dpi(value, dpi);
        let stage = width.min(px(768));
        let height_used = height.min(px(624));
        let top = (height - height_used) / 2;
        let inset = px(16).min(stage / 4);
        let margin = px(12).min(stage / 4);
        let left = (width - stage) / 2 + margin + inset;
        Self {
            left, right: width - left, inset, top,
            body: (height_used - px(96)).max(0), end: top + height_used,
        }
    }

    fn font_dpi(self, dpi: u32) -> u32 {
        let width = self.right - self.left;
        let by_height = (self.body * 96 / 368).max(48) as u32;
        let by_width = (width * 96 / 432).max(48) as u32;
        // A 15 px Segoe UI Semibold heading with the longest Russian
        // headroom value measures 318 px. Keep a little rounding margin on
        // tall, narrow windows where the height alone permits full-size type.
        let column = self.reading_widths(dpi, false).text;
        let by_headroom = (column * 96 / 324).max(48) as u32;
        dpi.min(by_height).min(by_width).min(by_headroom)
    }

    fn reading_widths(self, dpi: u32, rtl: bool) -> ReadingWidths {
        let width = self.right - self.left;
        // Windows mirrors the child positions. Reserve a real gutter between
        // RTL controls even when both captions fill their rectangles.
        let gap = if rtl { win::scale_for_dpi(12, dpi).min(width / 4) } else { 0 };
        let percent = win::scale_for_dpi(148, dpi).min(width / 2);
        ReadingWidths {
            percent,
            text: width - percent - gap,
            commit_title: width / 2 - gap,
            commit_value: width - width / 2,
        }
    }

    fn y(self, unit: i32) -> i32 {
        self.top + (unit * self.body + BODY_UNITS / 2) / BODY_UNITS
    }

    fn card(self, start: i32, end: i32) -> Rect {
        Rect::new(self.left - self.inset, self.y(start), self.right + self.inset, self.y(end))
    }

    fn rule(self, top: i32) -> Rect {
        Rect::new(self.left, self.y(top), self.right, self.y(top) + 1)
    }

    fn rail(self) -> Rect {
        // Mirrored by the window DC in RTL. Stay inside the card's padding
        // so the two potentially long rule summaries retain their full width.
        let x = self.left - self.inset * 2 / 3;
        Rect::new(x, self.y(373), x + self.inset / 4, self.y(409))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pressure {
    Normal,
    Warning,
    Danger,
}

impl Pressure {
    // Match the tray's >= comparisons on the same configured levels.
    // Use this view's own heavy snapshot, including missing readings.
    fn from_percent(percent: Option<u32>, [warning, danger]: [u32; 2]) -> Self {
        match percent {
            Some(p) if p >= danger.min(100) => Self::Danger,
            Some(p) if p >= warning.min(100) => Self::Warning,
            _ => Self::Normal,
        }
    }

    fn threshold(self, [warning, danger]: [u32; 2]) -> u8 {
        let threshold = match self {
            Self::Normal => warning.min(danger),
            Self::Warning => warning,
            Self::Danger => danger,
        };
        threshold.min(100) as u8
    }

    fn caption(self, percent: Option<u32>, levels: [u32; 2], russian: bool) -> String {
        if percent.is_none() { return String::new(); }
        // Automatic cleanup has an independent trigger in the rules card.
        let label = match (russian, self) {
            (true, Self::Normal) => "Цвет значка до",
            (true, _) => "Цвет значка от",
            (false, Self::Normal) => "Icon color below",
            (false, _) => "Icon color from",
        };
        format!("{label} {}%", self.threshold(levels))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Palette {
    background: u32,
    panel: u32,
    text: u32,
    muted: u32,
    border: u32,
    accent: u32,
    secondary: u32,
    warning: u32,
    danger: u32,
    track: u32,
    contrast: bool,
}

// COLORREF stores RGB with the red byte first in little-endian memory.
const fn rgb(value: u32) -> u32 {
    value.swap_bytes() >> 8
}

impl Palette {
    const LIGHT: Self = Self {
        background: rgb(0xF3F5F8), panel: rgb(0xFFFFFF), text: rgb(0x182536),
        muted: rgb(0x4B5E73), border: rgb(0xDFE4EA), accent: rgb(0x0067B9),
        secondary: rgb(0x45749A), warning: rgb(0x965300), danger: rgb(0xB72B36),
        track: rgb(0xE2E9F0), contrast: false,
    };
    const DARK: Self = Self {
        background: rgb(0x1B1F25), panel: rgb(0x272D35), text: rgb(0xF2F5FA),
        muted: rgb(0xB8C6D7), border: rgb(0x3D4652), accent: rgb(0x77BEFF),
        secondary: rgb(0x99BCDB), warning: rgb(0xFFD08C), danger: rgb(0xFF9A9F),
        track: rgb(0x424F5E), contrast: false,
    };

    pub(crate) fn system(dark: bool, high_contrast: bool) -> Self {
        if high_contrast {
            let background = win::system_color(5); // COLOR_WINDOW
            let text = win::system_color(8); // COLOR_WINDOWTEXT
            let accent = win::system_color(13); // COLOR_HIGHLIGHT
            return Self {
                background, panel: background, text, muted: text, border: text, accent,
                secondary: accent, warning: accent, danger: accent, track: background, contrast: true,
            };
        }
        if dark { Self::DARK } else { Self::LIGHT }
    }

    fn usage(self, pressure: Pressure) -> u32 {
        match pressure {
            Pressure::Normal => self.accent,
            Pressure::Warning => self.warning,
            Pressure::Danger => self.danger,
        }
    }

    fn hero(self, pressure: Pressure) -> u32 {
        if self.contrast { return self.panel; }
        match (self == Self::DARK, pressure) {
            (false, Pressure::Normal) => rgb(0xF1F7FE),
            (false, Pressure::Warning) => rgb(0xFFF8EC),
            (false, Pressure::Danger) => rgb(0xFFF4F4),
            (true, Pressure::Normal) => rgb(0x203248),
            (true, Pressure::Warning) => rgb(0x382F24),
            (true, Pressure::Danger) => rgb(0x3C2830),
        }
    }

    fn automation(self) -> u32 {
        if self.contrast { self.panel }
        else if self == Self::DARK { rgb(0x203349) }
        else { rgb(0xE9F1FA) }
    }

    fn settings(self) -> Self {
        // The native edit, checkbox and combo controls use light surfaces.
        if self.contrast { self } else { Self::LIGHT }
    }

    fn button(self, primary: bool) -> Option<win::ButtonStyle> {
        if self.contrast {
            return None;
        }
        let dark = self == Self::DARK;
        let (normal, hot, pressed, edge, text) = match (primary, dark) {
            (true, false) => (self.accent, rgb(0x005DA9), rgb(0x004C8E), self.accent, rgb(0xFFFFFF)),
            (true, true) => (self.accent, rgb(0x96CEFF), rgb(0x5EADF1), self.accent, rgb(0x0C2033)),
            // Secondary buttons need a visible edge even without keyboard
            // focus. Their fill alone is close to the window background.
            (false, false) => (self.panel, rgb(0xF9FCFF), rgb(0xE6EFF7), rgb(0x798797), self.text),
            (false, true) => (self.panel, rgb(0x333C46), rgb(0x21272E), rgb(0x8295AA), self.text),
        };
        Some(win::ButtonStyle {
            surface: self.background, normal, hot, pressed, edge, text, focus: self.text,
        })
    }
}

// WM_CTLCOLORSTATIC can arrive synchronously while the host is updating a
// child. Keep only the paint inputs here so it does not borrow the host again.
#[derive(Clone, Copy)]
struct Paint {
    parent: Hwnd,
    palette: Palette,
    hero: Rect,
    readings: Rect,
    automation: Rect,
    rail: Rect,
    dividers: [Rect; 2],
    icon: Rect,
    split: Option<Rect>,
    pressure: Pressure,
    hero_labels: [Hwnd; 6],
    rule_labels: [Hwnd; 2],
    accented: [Hwnd; 2],
    muted: [Hwnd; 6],
    status: Hwnd,
    settings: Hwnd,
    primary_button: Option<Hwnd>,
    details: Option<Hwnd>,
    dpi: u32,
}

#[derive(Clone, Copy)]
struct SettingsPaint {
    parent: Hwnd,
    apply: Hwnd,
    close: Hwnd,
    autostart: Hwnd,
    tool: Hwnd,
}

thread_local! {
    static PAINT: Cell<Option<Paint>> = const { Cell::new(None) };
    static SETTINGS_PAINT: Cell<Option<SettingsPaint>> = const { Cell::new(None) };
}

pub(crate) fn attach_settings(parent: Hwnd, apply: Hwnd, close: Hwnd, autostart: Hwnd, tool: Hwnd) {
    SETTINGS_PAINT.with(|state| state.set(Some(SettingsPaint { parent, apply, close, autostart, tool })));
}

pub(crate) fn button_style(parent: Hwnd, button: Hwnd) -> Option<win::ButtonStyle> {
    let paint = PAINT.with(Cell::get)?;
    if paint.parent == parent {
        let primary = Some(button) == paint.primary_button;
        if primary || paint.settings == button || Some(button) == paint.details {
            return paint.palette.button(primary);
        }
    }
    let settings = SETTINGS_PAINT.with(Cell::get)?;
    if settings.parent != parent
        || ![settings.apply, settings.close, settings.autostart, settings.tool].contains(&button)
    {
        return None;
    }
    paint.palette.settings().button(button == settings.apply)
}

// Compact DIMM outline. Use the same stock objects as the panel background,
// so the icon does not need a symbol font or a bitmap at each monitor DPI.
fn memory_icon(dc: win::Hdc, paint: &Paint) {
    let px = |value| win::scale_for_dpi(value, paint.dpi);
    let icon = paint.icon;
    let x = icon.left;
    let palette = paint.palette;
    let color = if palette.contrast { palette.text } else { palette.usage(paint.pressure) };
    let surface = palette.hero(paint.pressure);
    // Different silhouettes also work when all foregrounds use COLOR_WINDOWTEXT.
    // An outlined warning and a solid critical symbol share a visible '!'.
    if paint.pressure != Pressure::Normal {
        let danger = paint.pressure == Pressure::Danger;
        let fill = if danger { color } else { surface };
        let ink = if danger { surface } else { color };
        let bounds = Rect { left: x + px(1), right: x + px(21), ..icon };
        win::round_panel(dc, &bounds, px(if danger { 10 } else { 4 }), fill, color);
        for (start, end) in [(4, 12), (14, 16)] {
            let r = Rect::new(x + px(10), icon.top + px(start), x + px(12), icon.top + px(end));
            win::fill_color(dc, &r, ink);
        }
        return;
    }
    let y = icon.top + px(3);
    win::round_panel(dc, &Rect { top: y, bottom: y + px(12), ..icon }, px(2), surface, color);
    for start in [3, 9, 15] {
        let r = Rect::new(x + px(start), y + px(3), x + px(start + 4), y + px(9));
        win::fill_color(dc, &r, color);
    }
    for start in [2, 5, 8, 12, 15, 18] {
        let r = Rect::new(x + px(start), y + px(12), x + px(start + 2), y + px(14));
        win::fill_color(dc, &r, color);
    }
}

pub(crate) fn handle_paint(hwnd: Hwnd, message: u32, wparam: Wparam, lparam: Lparam) -> Option<Lresult> {
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_CTLCOLORSTATIC: u32 = 0x0138;
    if !matches!(message, WM_ERASEBKGND | WM_CTLCOLORSTATIC) {
        return None;
    }
    let paint = PAINT.with(Cell::get)?;
    let dc = wparam as win::Hdc;
    if SETTINGS_PAINT.with(Cell::get).is_some_and(|settings| settings.parent == hwnd) {
        let palette = paint.palette.settings();
        if message == WM_CTLCOLORSTATIC {
            return Some(win::static_colors(dc, palette.muted, palette.background));
        }
        win::fill_color(dc, &win::get_client_rect(hwnd).ok()?, palette.background);
        return Some(1);
    }
    if paint.parent != hwnd {
        return None;
    }
    let palette = paint.palette;
    if message == WM_CTLCOLORSTATIC {
        let control = Hwnd::from_raw(lparam as win::HwndRaw);
        let background = if control == paint.status {
            palette.background
        } else if paint.hero_labels.contains(&control) {
            palette.hero(paint.pressure)
        } else if paint.rule_labels.contains(&control) {
            palette.automation()
        } else {
            palette.panel
        };
        let text = if !palette.contrast && paint.accented.contains(&control) {
            palette.usage(paint.pressure)
        } else if control == paint.status || paint.muted.contains(&control) {
            palette.muted
        } else {
            palette.text
        };
        return Some(win::static_colors(dc, text, background));
    }
    let px = |value| win::scale_for_dpi(value, paint.dpi);
    win::fill_color(dc, &win::get_client_rect(hwnd).ok()?, palette.background);
    win::round_panel(dc, &paint.hero, px(8), palette.hero(paint.pressure), palette.border);
    win::round_panel(dc, &paint.readings, px(8), palette.panel, palette.border);
    win::round_panel(dc, &paint.automation, px(8), palette.automation(), palette.border);
    let rail = if palette.contrast { palette.text } else { palette.accent };
    win::round_panel(dc, &paint.rail, px(2), rail, rail);
    for rule in paint.dividers {
        win::fill_color(dc, &rule, palette.border);
    }
    memory_icon(dc, &paint);
    if let Some(frame) = paint.split.filter(|_| !palette.contrast) {
        win::round_panel(dc, &frame, px(6), palette.background, palette.accent);
    }
    Some(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_matches_inclusive_profile_levels_and_absent_readings() {
        let levels = [62, 88];
        assert_eq!(Pressure::from_percent(Some(61), levels), Pressure::Normal);
        assert_eq!(Pressure::from_percent(Some(62), levels), Pressure::Warning);
        assert_eq!(Pressure::from_percent(Some(87), levels), Pressure::Warning);
        assert_eq!(Pressure::from_percent(Some(88), levels), Pressure::Danger);
        assert_eq!(Pressure::from_percent(Some(0), [0, 0]), Pressure::Danger);
        assert_eq!(Pressure::from_percent(None, [0, 0]), Pressure::Normal);
        assert_eq!(Pressure::from_percent(Some(100), [120, 110]), Pressure::Danger);
    }

    #[test]
    fn threshold_line_explains_the_active_color_without_guessing_a_missing_reading() {
        let line = |p, levels, ru| Pressure::from_percent(p, levels).caption(p, levels, ru);
        assert_eq!(line(None, [0, 0], true), "");
        assert_eq!(line(Some(61), [62, 88], true), "Цвет значка до 62%");
        assert_eq!(line(Some(62), [62, 88], true), "Цвет значка от 62%");
        assert_eq!(line(Some(88), [62, 88], false), "Icon color from 88%");
        assert_eq!(line(Some(20), [80, 60], false), "Icon color below 60%");
        assert_eq!(line(Some(60), [80, 60], false), "Icon color from 60%");
        assert_eq!(line(Some(100), [101, 105], true), "Цвет значка от 100%");
    }

    #[test]
    fn level_reuses_only_successful_fresh_captions_and_always_reports_the_color() {
        let mut shown = DisplayedReadings::default();
        let levels = [62, 88];
        let mut formats = 0;
        for i in 0..120 {
            let pressure = shown.show_level(Some(70 + i % 2), levels, false, |text| {
                formats += 1;
                assert_eq!(text, "Icon color from 62%");
                true
            });
            assert_eq!(pressure, Pressure::Warning);
        }
        assert_eq!(formats, 1);
        for (percent, levels, ru, expected, ok, color) in [
            (Some(70), [65, 88], false, "Icon color from 65%", true, Pressure::Warning),
            (Some(70), [65, 88], true, "Цвет значка от 65%", true, Pressure::Warning),
            (Some(88), levels, true, "Цвет значка от 88%", false, Pressure::Danger),
            (Some(88), levels, true, "Цвет значка от 88%", true, Pressure::Danger),
            (None, levels, true, "", false, Pressure::Normal),
            (None, levels, true, "", true, Pressure::Normal),
            (Some(88), levels, true, "Цвет значка от 88%", true, Pressure::Danger),
        ] {
            let mut called = false;
            let pressure = shown.show_level(percent, levels, ru, |text| {
                called = true;
                assert_eq!(text, expected);
                ok
            });
            assert!(called);
            assert_eq!(pressure, color);
        }
    }

    #[test]
    fn groups_and_actions_stay_together_from_minimum_to_maximized() {
        for dpi in [96, 120, 144, 168, 192, 240, 288] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for (w, h) in [(494, 413), (520, 441), (800, 590), (1920, 1040)] {
                let view = Layout::new(px(w), px(h), dpi);
                let top = view.card(12, 148);
                let lower = view.card(158, 359);
                let automation = view.card(364, BODY_UNITS);
                assert!(top.top > 0 && top.bottom < lower.top);
                assert_eq!(top.left, lower.left);
                assert_eq!(top.right, lower.right);
                assert!(view.left >= top.left + px(16));
                assert!(view.right <= lower.right - px(16));
                assert!(view.right - view.left >= px(436));
                assert!(view.right - view.left <= px(714));
                assert!(view.y(127) + px(8) < top.bottom);
                assert!(view.y(217) + px(5) < view.rule(234).top);
                assert!(view.y(289) + px(5) < view.rule(306).top);
                assert!(view.y(354) < lower.bottom && lower.bottom < automation.top);
                assert!(automation.top < view.y(368) && view.y(412) < automation.bottom);
                assert!(automation.bottom + px(6) <= view.end - px(90) + 1);
                let rail = view.rail();
                assert!(automation.left < rail.left && rail.left < rail.right && rail.right < view.left);
                assert!(automation.top < rail.top && rail.top < rail.bottom && rail.bottom < automation.bottom);
                assert!(view.end <= px(h));
                assert!(((px(h) - view.end) - view.top).abs() <= 1);
            }
        }
    }

    #[test]
    fn work_area_caps_keep_both_rules_and_action_footer_visible() {
        for dpi in [96, 120, 144, 168, 192] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for (screen_w, screen_h) in [(1024, 768), (1280, 720), (1366, 768), (1920, 1080)] {
                for (outer_w, outer_h) in [MINIMUM_SIZE, DEFAULT_SIZE] {
                    // Bound the client by the monitor, a taskbar, the sizing
                    // frame and title bar. All dimensions below are pixels.
                    let width = px(outer_w).min(screen_w) - px(16);
                    let height = px(outer_h).min(screen_h - px(48)) - px(39);
                    let view = Layout::new(width, height, dpi);
                    let action_top = view.end - px(50);
                    let status_top = view.end - px(90);
                    assert!(view.y(412) < view.y(BODY_UNITS));
                    assert!(view.y(BODY_UNITS) <= status_top);
                    assert!(status_top < action_top);
                    assert!(action_top + px(40) <= height);
                    let font_dpi = view.font_dpi(dpi);
                    assert!(font_dpi <= dpi && font_dpi >= 48);
                    let text_height = win::scale_for_dpi(14, font_dpi);
                    assert!(view.y(102) - view.y(46) >= win::scale_for_dpi(48, font_dpi));
                    assert!(view.y(123) - view.y(102) >= text_height);
                    assert!(view.y(123) < view.y(127));
                    // Longest string is "Icon color below 100%" (141 DIP).
                    assert!(view.reading_widths(dpi, true).percent >= win::scale_for_dpi(144, font_dpi));
                    assert!(view.y(390) - view.y(368) >= text_height);
                    assert!(view.y(412) - view.y(390) >= text_height);
                    assert!(view.y(118) - view.y(93) >= win::scale_for_dpi(15, font_dpi));
                    assert!(view.reading_widths(dpi, true).text >= win::scale_for_dpi(260, font_dpi));
                }
            }
        }
    }

    #[test]
    fn headroom_and_two_line_privilege_warning_fit_a_tall_narrow_window() {
        // GDI GetTextExtentPoint32W, Segoe UI normal 14 DIP / semibold 15.
        // Account for the 4 DIP inset on each side of the details button.
        for (dpi, save_failed, restart) in [
            (96, 80, 313), (120, 102, 404), (144, 121, 479),
            (168, 146, 568), (192, 160, 634),
        ] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for width in [494, 532, 600] {
                let view = Layout::new(px(width), px(624), dpi);
                let font_dpi = view.font_dpi(dpi);
                let column = view.reading_widths(dpi, false).text;
                assert!(column >= win::scale_for_dpi(318, font_dpi));
                let content = view.right - view.left;
                let button = px(92).min(content / 4);
                assert!(button - 2 * px(4) >= save_failed);
                assert!(content - button - px(6) >= restart);
            }
        }
    }

    #[test]
    fn fresh_channel_formatting_follows_visible_sampling_without_losing_byte_changes() {
        use crate::status::MemorySnapshot;
        // The visible window samples RAM once a second and the other channels
        // every other second. Never use an equal integer percent as a shortcut.
        for changing in [false, true] {
            let mut monitor = MemoryMonitor::default();
            let mut shown = DisplayedReadings::default();
            let mut passes = [0; 4];
            for tick in 0..120u64 {
                let at = tick * 1_000;
                let used = 1_000_000_000 + if changing { tick * 4_096 } else { 0 };
                let metric = Reading::Available(MemoryMetrics::from_total_used(2_000_000_000, used));
                let snapshot = MemorySnapshot {
                    observed_at_ms: at, physical: metric, pagefile: metric, system_cache: metric,
                    commit: Reading::Available(CommitMetrics { peak_bytes: Some(1_500_000_000),
                        ..CommitMetrics::new(2_000_000_000, used) }),
                };
                if tick % 2 == 0 {
                    monitor.observe_full(&snapshot, at, 1_500, 2_500);
                } else {
                    monitor.observe_light(snapshot.sample(), at, 1_500);
                }
                assert_eq!(snapshot.sample().usage_percent(), Some(50));
                let ([ram, page, cache], commit) = shown.changes(&monitor);
                for (count, change) in passes.iter_mut().zip([ram, page, cache, commit]) {
                    *count += u32::from(change);
                }
            }
            assert_eq!(passes, if changing { [120, 60, 60, 60] } else { [1; 4] });
            println!("120 ticks, changing={changing}, formats per channel={passes:?}, fixed bytes={}",
                     std::mem::size_of::<DisplayedReadings>());
        }
    }

    #[test]
    fn unchanged_bytes_never_hide_errors_staleness_resume_or_a_new_peak_caption() {
        use crate::status::MemorySnapshot;
        let mut monitor = MemoryMonitor::default();
        let mut shown = DisplayedReadings::default();
        let all = ([true; 3], true);
        let none = ([false; 3], false);
        assert_eq!(shown.changes(&monitor), all);
        let metric = Reading::Available(MemoryMetrics::from_total_used(100, 50));
        let mut snapshot = MemorySnapshot {
            observed_at_ms: 0, physical: metric, pagefile: metric, system_cache: metric,
            commit: Reading::Available(CommitMetrics { peak_bytes: Some(60), ..CommitMetrics::new(100, 50) }),
        };
        monitor.observe_full(&snapshot, 0, 1_500, 2_500);
        assert_eq!(shown.changes(&monitor), all);
        assert_eq!(shown.changes(&monitor), none);
        snapshot.observed_at_ms = 1_000;
        snapshot.commit = Reading::Available(CommitMetrics { peak_bytes: Some(70), ..CommitMetrics::new(100, 50) });
        monitor.observe_full(&snapshot, 1_000, 1_500, 2_500);
        assert_eq!(monitor.between_peak_bytes(), Some(70));
        assert_eq!(shown.changes(&monitor), ([false; 3], true));
        snapshot.observed_at_ms = 2_000;
        monitor.observe_full(&snapshot, 2_000, 1_500, 2_500);
        assert_eq!(monitor.between_peak_bytes(), None);
        assert_eq!(shown.changes(&monitor), ([false; 3], true));
        monitor.refresh_age(3_501);
        assert_eq!(shown.changes(&monitor), ([true, false, false], false));
        monitor.note_resume(3_502);
        assert_eq!(shown.changes(&monitor), all);
        snapshot.observed_at_ms = 4_000;
        monitor.observe_full(&snapshot, 4_000, 1_500, 2_500);
        assert_eq!(shown.changes(&monitor), all);
        snapshot.observed_at_ms = 5_000;
        snapshot.pagefile = Reading::ApiError { api: "fixture", code: 5 };
        monitor.observe_full(&snapshot, 5_000, 1_500, 2_500);
        for at in [5_000, 6_000] {
            monitor.refresh_age(at);
            assert_eq!(shown.changes(&monitor), ([false, true, false], false));
        }
        snapshot.observed_at_ms = 6_001;
        snapshot.pagefile = metric;
        monitor.observe_full(&snapshot, 6_001, 1_500, 2_500);
        assert_eq!(shown.changes(&monitor), ([false, true, false], false));
        assert_eq!(shown.changes(&monitor), none);
    }

    #[test]
    fn first_failure_kept_value_and_recovery_have_distinct_captions() {
        use crate::status::Sample;
        let mut monitor = MemoryMonitor::default();
        let detail = |m: &MemoryMonitor| reading_text(&m.physical, "pending", "no data",
            |value| format!("{}%", value.usage_percent.unwrap()));
        assert_eq!(detail(&monitor), "pending");
        monitor.observe_light(Sample::api_error(0, "test", 5), 0, 1500);
        assert_eq!(detail(&monitor), "no data (0x00000005)");
        monitor.observe_light(Sample::available(100, MemoryMetrics::from_total_used(100, 0)), 100, 1500);
        assert_eq!(detail(&monitor), "0%");
        monitor.observe_light(Sample::unavailable(1100), 1100, 1500);
        assert_eq!(detail(&monitor), "0%");
        let age = monitor.physical.stale_age_ms(monitor.now_ms);
        assert_eq!(marked("RAM", age, false), "RAM · stale 1s");
        assert_eq!(marked("ОЗУ", age, true), "ОЗУ · устар. 1с");
        monitor.observe_light(Sample::available(1200, MemoryMetrics::from_total_used(100, 0)), 1200, 1500);
        assert_eq!(marked("RAM", monitor.physical.stale_age_ms(1200), false), "RAM");
    }

    #[test]
    fn rtl_readings_leave_a_scaled_gap_without_shrinking_numbers_or_changing_ltr() {
        for dpi in [96, 120, 144, 168, 192, 240, 288] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for width in [px(494), px(520), px(520) + 1, px(1920)] {
                let view = Layout::new(width, px(441), dpi);
                let content = view.right - view.left;
                let ltr = view.reading_widths(dpi, false);
                assert_eq!(ltr.percent, px(148));
                assert_eq!(ltr.text, content - px(148));
                assert_eq!(ltr.commit_title, content / 2);
                assert_eq!(ltr.commit_value, content - content / 2);

                let rtl = view.reading_widths(dpi, true);
                assert_eq!(rtl.percent, ltr.percent);
                assert_eq!(rtl.commit_value, ltr.commit_value);
                // Physical memory puts the percentage first. Pagefile and cache
                // put it last. The commit row uses a wider numeric column.
                for (first, last) in [(rtl.percent, rtl.text), (rtl.text, rtl.percent),
                    (rtl.commit_title, rtl.commit_value)]
                {
                    assert_eq!((view.right - last) - (view.left + first), px(12));
                }
            }
        }
    }

    #[test]
    fn rtl_readings_keep_nonnegative_widths_on_a_clipped_work_area() {
        for width in 0..=96 {
            let view = Layout::new(width, 300, 192);
            let columns = view.reading_widths(192, true);
            let content = view.right - view.left;
            assert!(columns.text >= 0 && columns.commit_title >= 0);
            assert!(columns.text + columns.percent <= content);
            assert!(columns.commit_title + columns.commit_value <= content);
        }
    }

    #[test]
    fn rtl_available_label_marks_the_number_and_unit_as_one_ltr_run() {
        assert_eq!(available_text("متاح", "1.15 GiB", true), "متاح \u{200E}1.15 GiB");
        assert_eq!(available_text("Доступно", "1,15 ГиБ", false), "Доступно 1,15 ГиБ");
    }

    #[test]
    fn both_palettes_keep_text_and_indicator_contrast() {
        use crate::g2_icon::contrast_ratio as contrast;
        for p in [Palette::LIGHT, Palette::DARK] {
            for color in [p.text, p.muted, p.accent, p.warning, p.danger] {
                assert!(contrast(p.panel, color) >= 4.5);
            }
            assert!(contrast(p.background, p.muted) >= 4.5);
            for pressure in [Pressure::Normal, Pressure::Warning, Pressure::Danger] {
                for ink in [p.text, p.muted, p.usage(pressure)] {
                    assert!(contrast(p.hero(pressure), ink) >= 4.5);
                }
            }
            for ink in [p.text, p.muted, p.accent] {
                assert!(contrast(p.automation(), ink) >= 4.5);
            }
            for fill in [p.accent, p.secondary, p.warning, p.danger] {
                assert!(contrast(p.track, fill) >= 3.0);
            }
            for primary in [false, true] {
                let b = p.button(primary).unwrap();
                for fill in [b.normal, b.hot, b.pressed] {
                    assert!(contrast(fill, b.text) >= 4.5);
                    if !primary { assert!(contrast(fill, b.edge) >= 3.0); }
                }
                assert!(contrast(b.edge, b.surface) >= 3.0);
                assert!(contrast(b.focus, b.surface) >= 3.0);
            }
        }
    }

    #[test]
    fn system_high_contrast_keeps_native_surfaces_and_action_buttons() {
        let p = Palette { panel: 0x0012_3456, contrast: true, ..Palette::LIGHT };
        assert_eq!(p.settings().panel, p.panel);
        assert_eq!(p.automation(), p.panel);
        for pressure in [Pressure::Normal, Pressure::Warning, Pressure::Danger] {
            assert_eq!(p.hero(pressure), p.panel);
        }
        assert!(p.button(false).is_none());
        assert!(p.button(true).is_none());
    }
}
