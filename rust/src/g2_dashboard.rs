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
}

impl Dashboard {
    pub(crate) fn new(parent: Hwnd) -> Result<Self, Win32Error> {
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
        })
    }

    fn set_fonts(&mut self, dpi: u32) -> Result<(), Win32Error> {
        if self.fonts.as_ref().is_some_and(|fonts| fonts.dpi == dpi) {
            return Ok(());
        }
        let font = |size, weight| Font::create("Segoe UI", -win::scale_for_dpi(size, dpi), weight, false);
        let fonts = DashboardFonts { dpi, body: font(14, 400)?, heading: font(15, 600)?, hero: font(48, 600)? };
        for (index, metric) in self.metrics.iter().enumerate() {
            let percent_font = if index == 0 { &fonts.hero } else { &fonts.heading };
            win::set_control_font(metric.title.hwnd, &fonts.heading);
            win::set_control_font(metric.percent.hwnd, percent_font);
            win::set_control_font(metric.detail.hwnd, &fonts.body);
        }
        for hwnd in [self.physical_available.hwnd, self.commit_title.hwnd, self.commit_value.hwnd, self.status.hwnd] {
            win::set_control_font(hwnd, &fonts.body);
        }
        self.fonts = Some(fonts);
        Ok(())
    }

    pub(crate) fn set_rtl(&self, rtl: bool) {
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
        for metric in &self.metrics {
            win::color_memory_bar(metric.bar, palette.accent, palette.track);
        }
        win::repaint_controls(self.parent);
    }

    pub(crate) fn layout(
        &mut self, width: i32, height: i32, dpi: u32, settings: Hwnd, primary: Hwnd,
    ) -> Result<(), Win32Error> {
        let px = |value| win::scale_for_dpi(value, dpi);
        let margin = px(21);
        let content_width = (width - 2 * margin).clamp(0, px(536));
        let left = (width - content_width) / 2;
        let right = left + content_width;
        let normal_content = px(331).max(1);
        let footer_height = (height - normal_content).clamp(px(77), px(91));
        let compact = footer_height < px(84);
        let footer = (height - footer_height).max(0);
        let content_height = footer.min(normal_content);
        let y = |value| px(value) * content_height / normal_content;
        let place = |hwnd, x, top, w, h| win::move_window(hwnd, x, top, w, h);
        let place_content = |hwnd, x, top, w, h| place(hwnd, x, y(top), w, y(top + h) - y(top));
        let font_dpi = if content_height == normal_content {
            dpi
        } else {
            // Quantize compact sizes so a one-pixel resize does not replace fonts.
            (dpi * content_height as u32 / normal_content as u32 / 12 * 12).max(48)
        };
        self.set_fonts(font_dpi)?;
        let hero_width = px(151).min(content_width / 2);
        let hero_copy_x = left + hero_width;
        let hero_copy_width = right - hero_copy_x;
        let value_width = px(148).min(content_width / 2);
        let value_x = right - value_width;

        let [physical, pagefile, cache] = &self.metrics;
        PAINT.with(|state| {
            state.set(Some(Paint {
                parent: self.parent,
                palette: self.palette.unwrap_or(Palette::LIGHT),
                footer,
                left,
                right,
                rules: [y(141), y(217), y(293)],
                muted: [physical.detail.hwnd, pagefile.detail.hwnd, cache.detail.hwnd,
                    self.physical_available.hwnd, self.commit_title.hwnd, self.commit_value.hwnd],
                status: self.status.hwnd,
            }));
        });

        place_content(physical.title.hwnd, left, 18, content_width, 23)?;
        place_content(physical.percent.hwnd, left, 43, hero_width, 64)?;
        place_content(physical.detail.hwnd, hero_copy_x, 50, hero_copy_width, 22)?;
        place_content(self.physical_available.hwnd, hero_copy_x, 73, hero_copy_width, 22)?;
        place_content(physical.bar, left, 115, content_width, 12)?;

        for (metric, top) in [(pagefile, 150), (cache, 226)] {
            place_content(metric.title.hwnd, left, top, content_width - value_width, 22)?;
            place_content(metric.percent.hwnd, value_x, top, value_width, 22)?;
            place_content(metric.detail.hwnd, left, top + 23, content_width, 20)?;
            place_content(metric.bar, left, top + 47, content_width, 7)?;
        }
        place_content(self.commit_title.hwnd, left, 301, content_width / 2, 24)?;
        place_content(self.commit_value.hwnd, left + content_width / 2, 301, content_width - content_width / 2, 24)?;

        let button_y = (height - px(if compact { 42 } else { 47 })).max(0);
        let status_y = footer + px(if compact { 5 } else { 8 });
        place(self.status.hwnd, left, status_y, content_width, (button_y - status_y - px(2)).max(0))?;
        let primary_width = (content_width * 3 / 5).min(px(248));
        let settings_width = (content_width - primary_width - px(12)).clamp(0, px(146));
        place(settings, left, button_y, settings_width, px(34))?;
        place(primary, right - primary_width, button_y, primary_width, px(34))?;
        win::repaint_controls(self.parent);
        Ok(())
    }

    pub(crate) fn show_readings(&mut self, snapshot: Option<&MemorySnapshot>, labels: &Labels) {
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
        let available = |bytes| format!("{} {}", labels.text(ids::IDS_ITEM_2), amount(bytes));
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
            }
        });
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Palette {
    background: u32,
    footer: u32,
    text: u32,
    muted: u32,
    border: u32,
    accent: u32,
    track: u32,
}

// COLORREF stores RGB with the red byte first in little-endian memory.
const fn rgb(value: u32) -> u32 {
    value.swap_bytes() >> 8
}

impl Palette {
    const LIGHT: Self = Self {
        background: rgb(0xFFFFFF), footer: rgb(0xF4F7FA), text: rgb(0x17212D),
        muted: rgb(0x526273), border: rgb(0xE2E7ED), accent: rgb(0x086BC1), track: rgb(0xE4ECF4),
    };
    const DARK: Self = Self {
        background: rgb(0x202327), footer: rgb(0x282D33), text: rgb(0xF2F5FA),
        muted: rgb(0xB2BFCE), border: rgb(0x39434E), accent: rgb(0x77BEFF), track: rgb(0x394653),
    };

    pub(crate) fn system(dark: bool, high_contrast: bool) -> Self {
        if high_contrast {
            let background = win::system_color(5); // COLOR_WINDOW
            let text = win::system_color(8); // COLOR_WINDOWTEXT
            let accent = win::system_color(13); // COLOR_HIGHLIGHT
            return Self { background, footer: background, text, muted: text, border: text, accent, track: background };
        }
        if dark { Self::DARK } else { Self::LIGHT }
    }
}

// WM_CTLCOLORSTATIC can arrive synchronously while the host is updating a
// child. Keep only the paint inputs here so it does not borrow the host again.
#[derive(Clone, Copy)]
struct Paint {
    parent: Hwnd,
    palette: Palette,
    footer: i32,
    left: i32,
    right: i32,
    rules: [i32; 3],
    muted: [Hwnd; 6],
    status: Hwnd,
}

thread_local! {
    static PAINT: Cell<Option<Paint>> = const { Cell::new(None) };
}

pub(crate) fn handle_paint(hwnd: Hwnd, message: u32, wparam: Wparam, lparam: Lparam) -> Option<Lresult> {
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_CTLCOLORSTATIC: u32 = 0x0138;
    if !matches!(message, WM_ERASEBKGND | WM_CTLCOLORSTATIC) {
        return None;
    }
    let paint = PAINT.with(Cell::get).filter(|paint| paint.parent == hwnd)?;
    let dc = wparam as win::Hdc;
    if message == WM_CTLCOLORSTATIC {
        let control = Hwnd::from_raw(lparam as win::HwndRaw);
        let palette = paint.palette;
        let (text, background) = if control == paint.status {
            (palette.muted, palette.footer)
        } else if paint.muted.contains(&control) {
            (palette.muted, palette.background)
        } else {
            (palette.text, palette.background)
        };
        return Some(win::static_colors(dc, text, background));
    }
    let client = win::get_client_rect(hwnd).ok()?;
    let palette = paint.palette;
    win::fill_color(dc, &client, palette.background);
    win::fill_color(dc, &Rect { top: paint.footer, ..client }, palette.footer);
    win::fill_color(dc, &Rect { top: paint.footer, bottom: paint.footer + 1, ..client }, palette.border);
    for top in paint.rules {
        win::fill_color(dc, &Rect { left: paint.left, right: paint.right, top, bottom: top + 1 }, palette.border);
    }
    Some(1)
}
