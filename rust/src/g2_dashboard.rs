//! Native controls for the desktop memory dashboard. The host owns the window,
//! timers and commands. This view consumes the host's existing heavy snapshot.

use std::cell::Cell;

use crate::g2_locale::{Labels, PreviewText, ids};
use crate::g2_win_gui::{self as win, Font, Hwnd, Lparam, Lresult, Rect, TextAlignment, Wparam};
use crate::status::{MemoryMetrics, MemorySnapshot, Reading};
use crate::win::Win32Error;

pub(crate) const DEFAULT_SIZE: (i32, i32) = (536, 480);
pub(crate) const MINIMUM_SIZE: (i32, i32) = (510, 452);

// Child IDs are shared with the desktop smoke and locale probes.
const TITLE_ID: u32 = 1100;
const PERCENT_ID: u32 = 1110;
const DETAIL_ID: u32 = 1120;
const PHYSICAL_AVAILABLE_ID: u32 = 1130;
const COMMIT_TITLE_ID: u32 = 1140;
const COMMIT_VALUE_ID: u32 = 1141;
const BAR_ID: u32 = 1150;
const STATUS_ID: u32 = 1160;

struct Text {
    hwnd: Hwnd,
    last: String,
}

impl Text {
    fn new(parent: Hwnd, id: u32, alignment: TextAlignment) -> Result<Self, Win32Error> {
        Ok(Self { hwnd: win::create_display_text(parent, id, alignment)?, last: String::new() })
    }

    fn set(&mut self, text: &str) {
        if self.last != text && win::set_window_text(self.hwnd, text).is_ok() {
            self.last.clear();
            self.last.push_str(text);
        }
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

    fn show_percent(&mut self, percent: Option<u32>, suffix: &str) {
        let text = percent.map_or_else(|| "—".to_owned(), |value| format!("{value}%{suffix}"));
        self.percent.set(&text);
        let position = percent.unwrap_or(0);
        if self.position != position {
            win::set_memory_bar(self.bar, position);
            self.position = position;
        }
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
    metrics: [Metric; 3],
    physical_available: Text,
    commit_title: Text,
    commit_value: Text,
    status: Text,
    fonts: Option<DashboardFonts>,
    palette: Option<Palette>,
    pressure: Pressure,
    elevated: bool,
    rtl: bool,
}

impl Dashboard {
    pub(crate) fn new(parent: Hwnd, elevated: bool) -> Result<Self, Win32Error> {
        Ok(Self {
            parent,
            metrics: [
                Metric::new(parent, 0, true)?,
                Metric::new(parent, 1, false)?,
                Metric::new(parent, 2, false)?,
            ],
            physical_available: Text::new(parent, PHYSICAL_AVAILABLE_ID, TextAlignment::End)?,
            commit_title: Text::new(parent, COMMIT_TITLE_ID, TextAlignment::Start)?,
            commit_value: Text::new(parent, COMMIT_VALUE_ID, TextAlignment::End)?,
            status: Text::new(parent, STATUS_ID, TextAlignment::Wrapped)?,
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
        win::set_control_font(self.physical_available.hwnd, &fonts.heading);
        win::set_control_font(self.commit_title.hwnd, &fonts.heading);
        win::set_control_font(self.commit_value.hwnd, &fonts.heading);
        win::set_control_font(self.status.hwnd, &fonts.body);
        self.fonts = Some(fonts);
        Ok(())
    }

    pub(crate) fn set_rtl(&mut self, rtl: bool) {
        self.rtl = rtl;
        for metric in &self.metrics {
            for hwnd in [metric.title.hwnd, metric.percent.hwnd, metric.detail.hwnd, metric.bar] {
                win::set_rtl_layout(hwnd, rtl);
            }
        }
        for text in [&self.physical_available, &self.commit_title, &self.commit_value, &self.status] {
            win::set_rtl_layout(text.hwnd, rtl);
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
        let bar = |hwnd, top, h| win::place_memory_bar(hwnd, left, y(top), content_width, px(h));

        // Keep the normal type sizes down to the minimum window. Only shrink
        // text when Windows caps the entire window to a smaller work area.
        let limit = px(304).max(1);
        let font_dpi = if view.body >= limit {
            dpi
        } else {
            (dpi * view.body as u32 / limit as u32 / 12 * 12).max(48)
        };
        self.set_fonts(font_dpi)?;
        let hero_width = px(148).min(content_width / 2);
        let value_width = px(148).min(content_width / 2);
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
                cards: [view.card(12, 144), view.card(154, 344)],
                rules: [view.rule(228), view.rule(300)],
                icon: Rect::new(left, center - px(10), left + px(22), center + px(10)),
                split: self.elevated.then_some(actions),
                pressure: self.pressure,
                percent: physical.percent.hwnd,
                muted: [physical.detail.hwnd, pagefile.detail.hwnd, cache.detail.hwnd],
                status: self.status.hwnd,
                settings,
                elevate: (!self.elevated).then_some(primary),
                dpi,
            }));
        });

        let icon_space = px(32).min(content_width);
        place(physical.title.hwnd, left + icon_space, 20, content_width - icon_space, 26)?;
        place(physical.percent.hwnd, left, 46, hero_width, 71)?;
        place(physical.detail.hwnd, left + hero_width, 54, content_width - hero_width, 22)?;
        place(self.physical_available.hwnd, left + hero_width, 78, content_width - hero_width, 24)?;
        bar(physical.bar, 120, 8)?;

        for (metric, top) in [(pagefile, 162), (cache, 234)] {
            place(metric.title.hwnd, left, top, content_width - value_width, 23)?;
            place(metric.percent.hwnd, right - value_width, top, value_width, 23)?;
            place(metric.detail.hwnd, left, top + 23, content_width, 22)?;
            bar(metric.bar, top + 49, 5)?;
        }
        let half = content_width / 2;
        place(self.commit_title.hwnd, left, 310, half, 24)?;
        place(self.commit_value.hwnd, left + half, 310, content_width - half, 24)?;

        win::place_child(self.status.hwnd, left, status_y, content_width, button_y - status_y)?;
        win::place_child(settings, left - px(2), button_y, settings_width, px(40))?;
        let gap = if self.elevated { px(3) } else { px(2) };
        let x = if self.elevated { actions.left + gap } else { actions.left };
        let end = if self.elevated { right - gap } else { right + gap };
        let inset = if self.elevated { gap } else { 0 };
        win::place_child(primary, x, button_y + inset, (end - x).max(0), px(40) - 2 * inset)?;
        Ok(())
    }

    pub(crate) fn show_readings(
        &mut self, snapshot: Option<&MemorySnapshot>, labels: &Labels, levels: [u32; 2],
    ) {
        let percent = snapshot.and_then(MemorySnapshot::physical_metrics).and_then(|m| m.usage_percent);
        let pressure = Pressure::from_percent(percent, levels);
        if pressure != self.pressure {
            self.pressure = pressure;
            PAINT.with(|state| {
                if let Some(mut paint) = state.get() {
                    paint.pressure = pressure;
                    state.set(Some(paint));
                    win::repaint_decoration(self.parent, &paint.icon);
                }
            });
            if let Some(palette) = self.palette {
                win::color_memory_bar(self.metrics[0].bar, palette.usage(pressure), palette.track);
                win::repaint_controls(self.metrics[0].percent.hwnd);
            }
        }
        let cache_title = match labels.language() {
            "English" => "System cache",
            "Русский" => "Системный кэш",
            _ => labels.text(ids::IDS_GROUP_3),
        };
        let physical_title = if labels.language() == "Русский" { "Оперативная память" }
            else { labels.text(ids::IDS_GROUP_1) };
        self.metrics[0].title.set(physical_title);
        self.metrics[1].title.set(labels.text(ids::IDS_GROUP_2));
        self.metrics[2].title.set(cache_title);
        self.commit_title.set(PreviewText::Commit.get(labels));

        let amount = |bytes| memory_amount(bytes, labels.language() == "Русский");
        let available = |bytes| available_text(labels.text(ids::IDS_ITEM_2), &amount(bytes), self.rtl);
        let of = PreviewText::Of.get(labels);
        let current = PreviewText::Current.get(labels);
        let peak = PreviewText::Peak.get(labels);
        let pending = PreviewText::ReadingMemory.get(labels);
        let unavailable = PreviewText::Unavailable.get(labels);

        let readings = snapshot.map(|snapshot| [&snapshot.physical, &snapshot.pagefile, &snapshot.system_cache]);
        let suffix = format!(" {}", PreviewText::OfPeak.get(labels));
        for (index, metric) in self.metrics.iter_mut().enumerate() {
            let reading = readings.map(|readings| readings[index]);
            let value = reading.and_then(Reading::as_ref);
            metric.show_percent(value.and_then(|m| m.usage_percent), if index == 2 { &suffix } else { "" });
            let detail = reading_text(reading, pending, unavailable, |m: &MemoryMetrics| {
                let (used, total) = (amount(m.used_bytes), amount(m.total_bytes));
                match index {
                    0 => format!("{} {used} {of} {total}", PreviewText::Used.get(labels)),
                    1 if m.total_bytes == 0 => PreviewText::NoPagefile.get(labels).to_owned(),
                    1 => format!("{used} / {total}  ·  {}", available(m.available_bytes)),
                    _ => format!("{current} {used}  ·  {peak} {total}"),
                }
            });
            metric.detail.set(&detail);
        }
        let free = snapshot.and_then(MemorySnapshot::physical_metrics)
            .map_or_else(String::new, |m| available(m.available_bytes));
        self.physical_available.set(&free);
        let commit = reading_text(snapshot.map(|snapshot| &snapshot.commit), pending, unavailable,
            |m| format!("{} {of} {}", amount(m.committed_bytes), amount(m.limit_bytes)));
        self.commit_value.set(&commit);
    }

    pub(crate) fn show_status(&mut self, status: &str) {
        self.status.set(status);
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

fn reading_text<T>(
    reading: Option<&Reading<T>>, pending: &str, unavailable: &str, display: impl FnOnce(&T) -> String,
) -> String {
    match reading {
        Some(Reading::Available(value)) => display(value),
        Some(Reading::ApiError { code, .. }) => format!("{unavailable} (0x{code:08X})"),
        Some(Reading::Unavailable) => unavailable.to_owned(),
        None => pending.to_owned(),
    }
}

pub(crate) fn memory_amount(bytes: u64, russian: bool) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    let amount = if mib >= 1024.0 {
        let unit = if russian { "ГиБ" } else { "GiB" };
        format!("{:.2} {unit}", mib / 1024.0)
    } else {
        let unit = if russian { "МиБ" } else { "MiB" };
        format!("{mib:.1} {unit}")
    };
    if russian { amount.replace('.', ",") } else { amount }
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
        let height_used = height.min(px(552));
        let top = (height - height_used) / 2;
        let inset = px(16).min(stage / 4);
        let margin = px(12).min(stage / 4);
        let left = (width - stage) / 2 + margin + inset;
        Self {
            left, right: width - left, inset, top,
            body: (height_used - px(96)).max(0), end: top + height_used,
        }
    }

    fn y(self, unit: i32) -> i32 {
        self.top + (unit * self.body + 172) / 344
    }

    fn card(self, start: i32, end: i32) -> Rect {
        Rect::new(self.left - self.inset, self.y(start), self.right + self.inset, self.y(end))
    }

    fn rule(self, top: i32) -> Rect {
        Rect::new(self.left, self.y(top), self.right, self.y(top) + 1)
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

    fn settings(self) -> Self {
        // The native edit, checkbox and combo controls use light surfaces.
        if self.contrast { self } else { Self::LIGHT }
    }

    fn button(self, primary: bool, shield: bool) -> Option<win::ButtonStyle> {
        if self.contrast {
            return None;
        }
        let dark = self == Self::DARK;
        let (normal, hot, pressed, edge, text) = match (primary, dark) {
            (true, false) => (self.accent, rgb(0x005DA9), rgb(0x004C8E), self.accent, rgb(0xFFFFFF)),
            (true, true) => (self.accent, rgb(0x96CEFF), rgb(0x5EADF1), self.accent, rgb(0x0C2033)),
            (false, false) => (self.panel, rgb(0xF9FCFF), rgb(0xE6EFF7), rgb(0xBEC9D5), self.text),
            (false, true) => (self.panel, rgb(0x333C46), rgb(0x21272E), rgb(0x536172), self.text),
        };
        Some(win::ButtonStyle {
            surface: self.background, normal, hot, pressed, edge, text, focus: self.text, shield,
        })
    }
}

// WM_CTLCOLORSTATIC can arrive synchronously while the host is updating a
// child. Keep only the paint inputs here so it does not borrow the host again.
#[derive(Clone, Copy)]
struct Paint {
    parent: Hwnd,
    palette: Palette,
    cards: [Rect; 2],
    rules: [Rect; 2],
    icon: Rect,
    split: Option<Rect>,
    pressure: Pressure,
    percent: Hwnd,
    muted: [Hwnd; 3],
    status: Hwnd,
    settings: Hwnd,
    elevate: Option<Hwnd>,
    dpi: u32,
}

#[derive(Clone, Copy)]
struct SettingsPaint {
    parent: Hwnd,
    apply: Hwnd,
    close: Hwnd,
    autostart: Hwnd,
}

thread_local! {
    static PAINT: Cell<Option<Paint>> = const { Cell::new(None) };
    static SETTINGS_PAINT: Cell<Option<SettingsPaint>> = const { Cell::new(None) };
}

pub(crate) fn attach_settings(parent: Hwnd, apply: Hwnd, close: Hwnd, autostart: Hwnd) {
    SETTINGS_PAINT.with(|state| state.set(Some(SettingsPaint { parent, apply, close, autostart })));
}

pub(crate) fn button_style(parent: Hwnd, button: Hwnd) -> Option<win::ButtonStyle> {
    let paint = PAINT.with(Cell::get)?;
    if paint.parent == parent {
        let shield = Some(button) == paint.elevate;
        if shield || paint.settings == button {
            return paint.palette.button(shield, shield);
        }
    }
    let settings = SETTINGS_PAINT.with(Cell::get)?;
    if settings.parent != parent || ![settings.apply, settings.close, settings.autostart].contains(&button) {
        return None;
    }
    paint.palette.settings().button(button == settings.apply, false)
}

// Compact DIMM outline. Use the same stock objects as the panel background,
// so the icon does not need a symbol font or a bitmap at each monitor DPI.
fn memory_icon(dc: win::Hdc, paint: &Paint) {
    let px = |value| win::scale_for_dpi(value, paint.dpi);
    let icon = paint.icon;
    let x = icon.left;
    let palette = paint.palette;
    let color = if palette.contrast { palette.text } else { palette.usage(paint.pressure) };
    // Different silhouettes also work when all foregrounds use COLOR_WINDOWTEXT.
    // An outlined warning and a solid critical symbol share a visible '!'.
    if paint.pressure != Pressure::Normal {
        let danger = paint.pressure == Pressure::Danger;
        let fill = if danger { color } else { palette.panel };
        let ink = if danger { palette.panel } else { color };
        let bounds = Rect { left: x + px(1), right: x + px(21), ..icon };
        win::round_panel(dc, &bounds, px(if danger { 10 } else { 4 }), fill, color);
        for (start, end) in [(4, 12), (14, 16)] {
            let r = Rect::new(x + px(10), icon.top + px(start), x + px(12), icon.top + px(end));
            win::fill_color(dc, &r, ink);
        }
        return;
    }
    let y = icon.top + px(3);
    win::round_panel(dc, &Rect { top: y, bottom: y + px(12), ..icon }, px(2), palette.panel, color);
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
        let (text, background) = if control == paint.status {
            (palette.muted, palette.background)
        } else if control == paint.percent && !palette.contrast {
            (palette.usage(paint.pressure), palette.panel)
        } else if paint.muted.contains(&control) {
            (palette.muted, palette.panel)
        } else {
            (palette.text, palette.panel)
        };
        return Some(win::static_colors(dc, text, background));
    }
    let px = |value| win::scale_for_dpi(value, paint.dpi);
    win::fill_color(dc, &win::get_client_rect(hwnd).ok()?, palette.background);
    for card in paint.cards {
        win::round_panel(dc, &card, px(8), palette.panel, palette.border);
    }
    for rule in paint.rules {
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
    fn groups_and_actions_stay_together_from_minimum_to_maximized() {
        for dpi in [96, 120, 144, 168, 192, 240, 288] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for (w, h) in [(494, 413), (520, 441), (800, 590), (1920, 1040)] {
                let view = Layout::new(px(w), px(h), dpi);
                let top = view.card(12, 144);
                let lower = view.card(154, 344);
                assert!(top.top > 0 && top.bottom < lower.top);
                assert_eq!(top.left, lower.left);
                assert_eq!(top.right, lower.right);
                assert!(view.left >= top.left + px(16));
                assert!(view.right <= lower.right - px(16));
                assert!(view.right - view.left >= px(436));
                assert!(view.right - view.left <= px(714));
                assert!(view.y(120) + px(8) < top.bottom);
                assert!(view.y(211) + px(5) < view.rule(228).top);
                assert!(view.y(283) + px(5) < view.rule(300).top);
                assert!(view.y(334) < lower.bottom);
                assert!(lower.bottom + px(6) <= view.end - px(90) + 1);
                assert!(view.end <= px(h));
                assert!(((px(h) - view.end) - view.top).abs() <= 1);
            }
        }
    }

    #[test]
    fn rtl_available_label_marks_the_number_and_unit_as_one_ltr_run() {
        assert_eq!(available_text("متاح", "1.15 GiB", true), "متاح \u{200E}1.15 GiB");
        assert_eq!(available_text("Доступно", "1,15 ГиБ", false), "Доступно 1,15 ГиБ");
    }

    fn contrast(a: u32, b: u32) -> f64 {
        fn luminance(color: u32) -> f64 {
            let channel = |shift| {
                let c = f64::from((color >> shift) & 0xFFu32) / 255.0;
                if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
        }
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn both_palettes_keep_text_and_indicator_contrast() {
        for p in [Palette::LIGHT, Palette::DARK] {
            for color in [p.text, p.muted, p.accent, p.warning, p.danger] {
                assert!(contrast(p.panel, color) >= 4.5);
            }
            assert!(contrast(p.background, p.muted) >= 4.5);
            for fill in [p.accent, p.secondary, p.warning, p.danger] {
                assert!(contrast(p.track, fill) >= 3.0);
            }
            for primary in [false, true] {
                let b = p.button(primary, false).unwrap();
                for fill in [b.normal, b.hot, b.pressed] {
                    assert!(contrast(fill, b.text) >= 4.5);
                }
                assert!(contrast(b.focus, b.surface) >= 3.0);
            }
        }
    }
}
