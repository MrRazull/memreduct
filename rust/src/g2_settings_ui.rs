//! Native controls for the five settings pages. The host owns the settings
//! window and the Apply transaction. Every HWND here belongs to that window.

use crate::config::{KEY_ALLOW_STANDBY_LIST_CLEANUP, KEY_REDUCT_MASK2};
use crate::g2_locale::{
    ENGLISH, G2Settings, KEY_DIAGNOSTIC_LOGGING, LANGUAGE_ALIASES, Labels, PreviewText,
    TrayAction, TrayFont, ids,
};
use crate::g2_win_gui::{self as win, Font, Hwnd, Rect};
use crate::mask;
use std::marker::PhantomData;
use std::rc::Rc;

pub(crate) use native::style_navigation;

/// Ask the owning settings window to re-read the diagnostic draft on the UI
/// thread. No borrowed pointers or checkbox values cross the message queue.
pub(crate) const DIAGNOSTIC_DRAFT_CHANGED: u32 = win::WM_APP + 5;
const DIAGNOSTIC_CHECK_ID: usize = 2336;

pub fn page_titles(labels: &Labels) -> [&str; 5] {
    [
        labels.text(ids::IDS_SETTINGS_GENERAL),
        labels.text(ids::IDS_SETTINGS_MEMORY),
        labels.text(ids::IDS_SETTINGS_APPEARANCE),
        labels.text(ids::IDS_SETTINGS_TRAY),
        labels.text(ids::IDS_TITLE_ADVANCED),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    AlwaysOnTop,
    StartMinimized,
    Confirm,
    Language,
    Region(u32),
    AutoThresholdEnabled,
    AutoThreshold,
    AutoIntervalEnabled,
    AutoInterval,
    HotkeyEnabled,
    Hotkey,
    Transparency,
    Border,
    RoundCorners,
    ChangeBackground,
    Antialias,
    Font,
    TextColor,
    BackgroundColor,
    WarningColor,
    DangerColor,
    WarningLevel,
    DangerLevel,
    LeftClick,
    MiddleClick,
    NotificationSound,
    NotificationResult,
    AllowFreeze,
    LogResults,
    DiagnosticLogging,
    DiagnosticPath,
}

#[derive(Clone, Copy)]
enum Kind {
    Check,
    Value,
    Language,
    Action,
    Hotkey,
    ReadOnlyPath,
}

#[derive(Clone, Copy)]
struct Description {
    field: Field,
    kind: Kind,
    label: u16,
}

impl Description {
    // Both the automatic rule and tray alerts fire at equality. Keep visible
    // captions, UIA names and validation in sync without touching custom labels.
    fn label_text(self, labels: &Labels) -> &str {
        let text = labels.text(self.label);
        match (self.field, labels.language(), text) {
            // These switches affect the app's prompt and notification only.
            // Windows can still request elevation, and the dashboard keeps the result.
            (Field::Confirm, _, "Confirm memory cleaning start") => "Confirm manual cleanup in Mem Reduct",
            (Field::Confirm, "Русский", "Требовать подтверждение запуска очистки") =>
                "Подтверждать ручную очистку в Mem Reduct",
            (Field::NotificationResult, _, "Show memory cleaning results") =>
                "Show a notification after cleanup",
            (Field::NotificationResult, "Русский", "Показывать результат очистки памяти") =>
                "Показывать уведомление о результате очистки",
            (Field::AutoThresholdEnabled, _, _) => labels.threshold_label(self.label),
            (Field::WarningLevel, ENGLISH, "\"Warning level\" started at: (%)") => "Warning at or above: (%)",
            (Field::DangerLevel, ENGLISH, "\"Danger level\" started at: (%)") => "Critical at or above: (%)",
            (Field::WarningLevel, "Русский", "Порог \"опасного уровня\": (%)") => "Предупреждение от: (%)",
            (Field::DangerLevel, "Русский", "Порог \"критического уровня\": (%)") => "Критический уровень от: (%)",
            (Field::WarningColor, ENGLISH, "\"Warning level\" color") => "Warning color",
            (Field::DangerColor, ENGLISH, "\"Danger level\" color") => "Critical color",
            (Field::WarningColor, "Русский", "Цвет \"опасного уровня\"") => "Цвет предупреждения",
            (Field::DangerColor, "Русский", "Цвет \"критического уровня\"") => "Цвет критического уровня",
            (Field::LeftClick, _, "Single click:") => "Left click",
            (Field::MiddleClick, _, "Middle click:") => "Middle click",
            (Field::LeftClick, "Русский", "Клик одиночной кнопкой:") => "Щелчок левой кнопкой",
            (Field::MiddleClick, "Русский", "Клик средней кнопкой:") => "Щелчок средней кнопкой",
            _ => text,
        }
    }

    // Keep format hints in UIA names. Visually the colour format is shared
    // by the four fields and an empty font field shows an example.
    fn text(self, labels: &Labels) -> String {
        let text = self.label_text(labels);
        match self.field {
            Field::DiagnosticLogging => PreviewText::DiagnosticLogging.get(labels).to_owned(),
            Field::DiagnosticPath => PreviewText::DiagnosticPath.get(labels).to_owned(),
            Field::TextColor | Field::BackgroundColor | Field::WarningColor | Field::DangerColor => {
                format!("{text} (#RRGGBB)")
            }
            Field::Font if labels.language() == "Русский" => format!("{text} имя;размер;вес"),
            Field::Font => format!("{text} name;pt;weight"),
            _ => text.to_owned(),
        }
    }

    fn caption(self, labels: &Labels) -> String {
        let text = self.label_text(labels);
        match (self.field, labels.language(), text) {
            (Field::AutoThresholdEnabled | Field::AutoIntervalEnabled
                | Field::WarningLevel | Field::DangerLevel, _, _) => {
                split_unit(text, self.field == Field::AutoIntervalEnabled).0.to_owned()
            }
            // Correct only the shipped wording. Respect a customized catalog.
            (Field::HotkeyEnabled, "Русский", "Очистка памяти:") => "Очистка по горячей клавише".to_owned(),
            (Field::HotkeyEnabled, ENGLISH, "Clean memory:") => "Clean memory with a hotkey".to_owned(),
            (Field::ChangeBackground, ENGLISH, "Change background color (instead text and border)") =>
                "Change the background color instead of the text and border".to_owned(),
            (Field::ChangeBackground, "Română",
                "Schimba culoarea background-ului (inclusiv text-ul si marginile)") =>
                "Schimbă culoarea fundalului în locul textului și al conturului".to_owned(),
            (Field::NotificationSound, _, "Enable notifications sound") =>
                "Play notification sounds".to_owned(),
            (Field::AllowFreeze, "Русский",
                "Разрешить очищать \"Standby lists\" и \"Modified page list\" при автоочистке") =>
                "Разрешить автоочистку списка ожидания и изменённых страниц".to_owned(),
            (Field::AllowFreeze, _,
                "Allow \"Standby lists\" and \"Modified page list\" cleanup on autoreduct") =>
                "Allow automatic cleanup of standby and modified pages".to_owned(),
            (Field::LogResults, _, "Log cleaning results into a debug log") =>
                "Save results to the cleanup log".to_owned(),
            (Field::LogResults, "Русский", "Записывать в лог каждую очистку памяти") =>
                "Записывать результаты в журнал очистки".to_owned(),
            (Field::Font | Field::DiagnosticLogging | Field::DiagnosticPath, _, _) => self.text(labels),
            _ => text.to_owned(),
        }
    }

    fn unit_source(self) -> Option<u16> {
        match self.field {
            Field::AutoThreshold => Some(ids::IDS_AUTOREDUCTENABLE_CHK),
            Field::AutoInterval => Some(ids::IDS_AUTOREDUCTINTERVALENABLE_CHK),
            Field::WarningLevel | Field::DangerLevel => Some(self.label),
            _ => None,
        }
    }

    fn swatch_index(self) -> Option<usize> {
        match self.field {
            Field::TextColor => Some(0),
            Field::BackgroundColor => Some(1),
            Field::WarningColor => Some(2),
            Field::DangerColor => Some(3),
            _ => None,
        }
    }
}

// Relocate only a trailing unit. Keep other grammar (e.g. Hebrew's leading
// percent or Turkish's embedded minutes) and all original UIA labels intact.
fn split_unit(caption: &str, interval: bool) -> (&str, &str) {
    let trimmed = caption.trim_end();
    let parts = trimmed.strip_suffix(')').and_then(|s| s.rsplit_once('('))
        .or_else(|| trimmed.strip_suffix('）').and_then(|s| s.rsplit_once('（')));
    if let Some((label, unit)) = parts {
        let label = label.trim_end().trim_end_matches([':', '：']).trim_end();
        let unit = unit.trim();
        let recognized = if interval {
            !unit.is_empty() && unit.chars().count() <= 8 && unit.chars().all(|c| c.is_alphabetic() || c == '.')
        } else {
            matches!(unit, "%" | "٪" | "％")
        };
        if !label.is_empty() && recognized {
            return (label, unit);
        }
    }
    (caption, "")
}

const fn check(field: Field, label: u16) -> Description {
    Description { field, label, kind: Kind::Check }
}

const fn value(field: Field, label: u16) -> Description {
    Description { field, label, kind: Kind::Value }
}

// Each row either fills the page or splits into two columns.
const PAGES: [&[&[Description]]; 5] = [
    &[
        &[check(Field::AlwaysOnTop, ids::IDS_ALWAYSONTOP_CHK)],
        &[check(Field::StartMinimized, ids::IDS_STARTMINIMIZED_CHK)],
        &[check(Field::Confirm, ids::IDS_REDUCTCONFIRMATION_CHK)],
        &[Description { field: Field::Language, kind: Kind::Language, label: ids::IDS_LANGUAGE_HINT }],
    ],
    &[
        &[
            check(Field::Region(mask::WORKING_SET), ids::IDS_MEMREGION_WORKINGSET),
            check(Field::Region(mask::SYSTEM_FILE_CACHE), ids::IDS_MEMREGION_SYSTEMFILECACHE),
        ],
        &[
            check(Field::Region(mask::MODIFIED_FILE_CACHE), ids::IDS_MEMREGION_MODIFIEDFILECACHE),
            check(Field::Region(mask::MODIFIED_LIST), ids::IDS_MEMREGION_MODIFIEDLIST),
        ],
        &[
            check(Field::Region(mask::STANDBY_LIST), ids::IDS_MEMREGION_STANDBYLIST),
            check(Field::Region(mask::STANDBY_PRIORITY0_LIST), ids::IDS_MEMREGION_STANDBYLISTPRIORITY0),
        ],
        &[
            check(Field::Region(mask::REGISTRY_CACHE), ids::IDS_MEMREGION_REGISTRYCACHE),
            check(Field::Region(mask::COMBINE_MEMORY_LISTS), ids::IDS_MEMREGION_COMBINEMEMORYLISTS),
        ],
        &[check(Field::AutoThresholdEnabled, ids::IDS_AUTOREDUCTENABLE_CHK), value(Field::AutoThreshold, 0)],
        &[check(Field::AutoIntervalEnabled, ids::IDS_AUTOREDUCTINTERVALENABLE_CHK), value(Field::AutoInterval, 0)],
        &[
            check(Field::HotkeyEnabled, ids::IDS_HOTKEY_CLEAN_CHK),
            Description { field: Field::Hotkey, kind: Kind::Hotkey, label: 0 },
        ],
    ],
    &[
        &[
            check(Field::Transparency, ids::IDS_TRAYUSETRANSPARENCY_CHK),
            check(Field::Border, ids::IDS_TRAYSHOWBORDER_CHK),
        ],
        &[
            check(Field::RoundCorners, ids::IDS_TRAYROUNDCORNERS_CHK),
            check(Field::Antialias, ids::IDS_TRAYUSEANTIALIASING_CHK),
        ],
        &[check(Field::ChangeBackground, ids::IDS_TRAYCHANGEBG_CHK)],
        &[value(Field::TextColor, ids::IDS_COLOR_TEXT_HINT)],
        &[value(Field::BackgroundColor, ids::IDS_COLOR_BACKGROUND_HINT)],
        &[value(Field::WarningColor, ids::IDS_COLOR_WARNING_HINT)],
        &[value(Field::DangerColor, ids::IDS_COLOR_DANGER_HINT)],
        &[value(Field::Font, ids::IDS_FONT_HINT)],
    ],
    &[
        &[value(Field::WarningLevel, ids::IDS_TRAYLEVELWARNING_HINT)],
        &[value(Field::DangerLevel, ids::IDS_TRAYLEVELDANGER_HINT)],
        &[Description { field: Field::LeftClick, kind: Kind::Action, label: ids::IDS_TRAYACTIONSC_HINT }],
        &[Description { field: Field::MiddleClick, kind: Kind::Action, label: ids::IDS_TRAYACTIONMC_HINT }],
        &[check(Field::NotificationSound, ids::IDS_NOTIFICATIONSOUND_CHK)],
        &[check(Field::NotificationResult, ids::IDS_SHOW_CLEAN_RESULT_CHK)],
    ],
    &[
        &[check(Field::AllowFreeze, ids::IDS_ALLOWSTANDBYLISTCLEANUP_CHK)],
        &[check(Field::LogResults, ids::IDS_LOGRESULTS_CHK)],
        &[check(Field::DiagnosticLogging, 0)],
        &[Description { field: Field::DiagnosticPath, kind: Kind::ReadOnlyPath, label: 0 }],
    ],
];

const ACTIONS: [TrayAction; 3] = [TrayAction::ShowHide, TrayAction::Clean, TrayAction::TaskManager];
const DEFAULT_LANGUAGE: &str = "Default (English)";

// First row and title of each visual group. Headings are ordinary STATICs,
// never tab stops. The order and IDs of every interactive control stay fixed.
const GROUPS: [&[(usize, u16)]; 5] = [
    &[(0, ids::IDS_TITLE_1), (3, ids::IDS_TITLE_2)],
    &[(0, ids::IDS_TITLE_3), (4, ids::IDS_TITLE_4)],
    &[(0, ids::IDS_TITLE_6), (3, ids::IDS_TITLE_7)],
    &[(0, ids::IDS_TITLE_7), (2, ids::IDS_TITLE_8), (4, ids::IDS_TITLE_9)],
    &[(0, ids::IDS_TITLE_4), (1, 0)],
];

fn group_title(page: usize, title: u16, labels: &Labels) -> String {
    match (page, title) {
        (1, id) if matches!(labels.language(), ENGLISH | "Русский") => {
            let heading = if id == ids::IDS_TITLE_3 { PreviewText::MemoryAreas } else { PreviewText::CleanupRules };
            heading.get(labels).to_owned()
        }
        (2 | 3, ids::IDS_TITLE_7) => match (page, labels.language(), labels.text(title)) {
            (2, "Русский", "Цветовая индикация") => "Цвета значка".to_owned(),
            (2, ENGLISH, "Color indication") => "Tray icon colors".to_owned(),
            (3, "Русский", "Цветовая индикация") => "Когда значок меняет цвет".to_owned(),
            (3, ENGLISH, "Color indication") => "When the tray icon changes color".to_owned(),
            (_, _, text) => text.to_owned(),
        },
        (3, ids::IDS_TITLE_9) if labels.language() == "Русский" && labels.text(title) == "Всплывающие подсказки" =>
            "Уведомления".to_owned(),
        (3, ids::IDS_TITLE_9) if labels.language() == ENGLISH => "Notifications".to_owned(),
        (4, 0) => PreviewText::Logs.get(labels).to_owned(),
        _ => labels.text(title).to_owned(),
    }
}

struct Control {
    description: Description,
    hwnd: Hwnd,
    label: Option<Hwnd>,
    unit: Option<Hwnd>,
}

struct Page {
    hwnd: Hwnd,
    headings: Vec<Hwnd>,
    hint: Option<Hwnd>,
    rows: Vec<Vec<Control>>,
}

#[derive(Clone, Copy, Default)]
struct PagePaint {
    panels: [Rect; 3],
    swatches: [Option<(Hwnd, Rect)>; 4],
    appearance: Option<AppearanceControls>,
    diagnostic_check: Option<Hwnd>,
    hint: Option<Hwnd>,
    radius: i32,
}

#[derive(Clone, Copy)]
struct AppearanceControls {
    change_background: Hwnd,
    transparent: Hwnd,
    border: Hwnd,
    rounded: Hwnd,
    levels: [Hwnd; 2],
    russian: bool,
    full_hint: bool,
    right: i32,
    dpi: u32,
}

#[derive(Clone, Copy)]
struct ColorSample {
    text: u32,
    background: u32,
    contrast: f64,
}

const MIN_ICON_CONTRAST: f64 = 4.5;

impl ColorSample {
    fn ratio_text(self, russian: bool) -> String {
        let warning = if self.contrast < MIN_ICON_CONTRAST { "! " } else { "" };
        // A 4.49:1 pair still fails. Never round a low ratio up to the target.
        let text = if (MIN_ICON_CONTRAST - 0.05..MIN_ICON_CONTRAST).contains(&self.contrast) {
            format!("! <{MIN_ICON_CONTRAST:.1}:1")
        } else {
            format!("{warning}{:.1}:1", self.contrast)
        };
        if russian { text.replace('.', ",") } else { text }
    }
}

// Show example percentages that really select these colors. A danger
// threshold at or below warning takes precedence in the tray. Don't invent
// an example for an unreachable state or for a half-edited threshold.
fn example_levels(levels: [Option<u8>; 2]) -> [Option<u8>; 3] {
    let [Some(warning), Some(danger)] = levels else { return [None; 3] };
    if warning > 100 || danger > 100 { return [None; 3]; }
    let normal = warning.min(danger).checked_sub(1).map(|p| p.min(50));
    [normal, (warning < danger).then_some(warning), Some(danger)]
}

// EDIT messages use UTF-16 offsets, independent of the UI direction. Keep
// the last separator out of the filename, including on UNC and mixed paths.
fn diagnostic_path_offsets(path: &str) -> (usize, usize) {
    let start = path.rsplit_once(['\\', '/']).map_or(0, |(directory, _)| directory.encode_utf16().count() + 1);
    (start, path.encode_utf16().count())
}

fn filename_clipped(position: isize, client: Rect) -> bool {
    // EM_GETFIRSTVISIBLELINE can report zero even with the filename
    // clipped on the left. EM_POSFROMCHAR returns a signed x in LOWORD.
    let x = i32::from(position as i16);
    x < client.left || x >= client.right
}

// Each state owns one color. The other is shared by all three states and
// must stay fixed so a repair can never lower another state's contrast.
fn improve_colors(colors: [u32; 4], change_background: bool, transparent: bool) -> [u32; 4] {
    let mut result = colors;
    let shared = colors[usize::from(!change_background)];
    let normal = usize::from(change_background);
    let pairs = color_samples(colors.map(Some), change_background, transparent);
    for (index, pair) in [normal, 2, 3].into_iter().zip(pairs) {
        if pair.is_some_and(|s| s.contrast < MIN_ICON_CONTRAST) {
            result[index] = nearest_readable_tint(colors[index], shared);
        }
    }
    result
}

// Find the smallest mix toward black or white that passes at full sRGB
// precision. At least one of the two extremes always exceeds 4.5:1.
fn nearest_readable_tint(color: u32, shared: u32) -> u32 {
    let [r, g, b, _] = color.to_le_bytes();
    for step in 1..=255u32 {
        for end in [0, 255] {
            let mix = |v: u8| ((u32::from(v) * (255 - step) + end * step + 127) / 255) as u8;
            let tint = u32::from_le_bytes([mix(r), mix(g), mix(b), 0]);
            if crate::g2_icon::contrast_ratio(tint, shared) >= MIN_ICON_CONTRAST {
                return tint;
            }
        }
    }
    color
}

// Each pair uses the same policy as the real tray icon. Never invent a
// backdrop for a transparent icon or overwrite an explicitly chosen colour.
fn color_samples(
    colors: [Option<u32>; 4], change_background: bool, transparent: bool,
) -> [Option<ColorSample>; 3] {
    let [Some(text), Some(background), warning, danger] = colors else { return [None; 3] };
    std::array::from_fn(|i| {
        let alert = match i { 0 => None, 1 => Some(warning?), _ => Some(danger?) };
        let (text, background, clear) =
            crate::g2_icon::tray_colors(text, background, alert, change_background, transparent);
        (!clear).then(|| ColorSample {
            text, background, contrast: crate::g2_icon::contrast_ratio(text, background),
        })
    })
}

fn contrast_hint(samples: &[Option<ColorSample>; 3], russian: bool, full: bool) -> &'static str {
    if !full { return "#RRGGBB"; }
    if samples.iter().flatten().any(|sample| sample.contrast < MIN_ICON_CONTRAST) {
        if russian { "#RRGGBB · Низкий контраст" } else { "#RRGGBB · Low contrast" }
    } else if samples.iter().all(Option::is_some) {
        if russian { "#RRGGBB · Контраст ≥ 4,5:1" } else { "#RRGGBB · Contrast ≥ 4.5:1" }
    } else {
        "#RRGGBB"
    }
}

impl PagePaint {
    fn diagnostic_click(self, command: usize, source: isize) -> bool {
        // BN_CLICKED is zero in the high word. Reject menu and synthetic
        // edit notifications that happen to carry the same command ID.
        command == DIAGNOSTIC_CHECK_ID && source != 0
            && self.diagnostic_check.is_some_and(|check| check.as_raw() as isize == source)
    }
}

struct Grid {
    top: i32,
    gap: i32,
    pad: i32,
    heading: i32,
    row: i32,
    hint: i32,
    left: i32,
    right: i32,
    split: i32,
    field: i32,
}

impl Grid {
    fn color_field_width(space: i32, dpi: u32) -> i32 {
        // Leave room for "100" and a non-color warning even in the
        // narrowest one-row tab layout.
        let px = |n| win::scale_for_dpi(n, dpi);
        (space - px(122)).clamp(px(100), px(124))
    }

    fn for_page(index: usize, width: i32, height: i32, dpi: u32) -> Self {
        let px = |n| win::scale_for_dpi(n, dpi);
        let groups = GROUPS[index].len() as i32;
        let rows = PAGES[index].len() as i32;
        let compact = height < px(300);
        let top = px(if compact { 4 } else { 8 });
        let gap = px(if compact { 5 } else { 8 });
        let pad = px(if compact { 3 } else { 6 });
        let hint = if index == 4 { px(42).min(height / 4) } else { 0 };
        let available = (height - top - (groups - 1) * gap - 2 * pad * groups - hint).max(0);
        // On very short pages (including multiline tabs), preserve edit
        // space before decorative headings. Checkboxes keep their full row.
        let mut heading = px(if compact { 22 } else { 24 });
        if available < rows * px(25) + groups * heading {
            heading = 0;
        }
        let row = ((available - groups * heading) / rows).min(px(if index == 4 { 40 } else { 44 }));
        let left = px(if width < px(520) { 12 } else { 16 }).min(width / 2);
        let right = width - left;
        // Priority-zero is the longest region name. Give it more room on a
        // narrow page without shrinking rule labels or the adjacent inputs.
        let split = if index == 1 && width < px(564) {
            (width / 2 - px(14)).max(left).min(right)
        } else {
            (width / 2 + px(6)).min(right)
        };
        let field = (width / 2 + px(14)).max(right - px(252)).min(right);
        Self { top, gap, pad, heading, row, hint, left, right, split, field }
    }
}

pub struct SettingsControls {
    pages: Vec<Page>,
    labels: Labels,
    heading_font: Option<Font>,
    // The parent and all of its children are used on the UI thread.
    _ui_thread: PhantomData<Rc<()>>,
}

impl SettingsControls {
    pub fn create(parent: Hwnd, labels: &Labels) -> Result<Self, String> {
        native::init_hotkey_class()?;
        let mut pages = Vec::with_capacity(PAGES.len());
        let mut next_id = 2300;
        for (page_index, rows) in PAGES.into_iter().enumerate() {
            let page = native::create_page(parent)?;
            let mut controls = Vec::with_capacity(rows.len());
            let mut headings = Vec::new();
            let mut hint = None;
            for (row_index, row) in rows.iter().enumerate() {
                if GROUPS[page_index].iter().any(|&(first, _)| first == row_index) {
                    headings.push(native::create_label(page, "")?);
                    if headings.len() == 2 && matches!(page_index, 1 | 2) {
                        hint = Some(native::create_label(page, "")?);
                    }
                }
                let mut columns = Vec::with_capacity(row.len());
                for &description in *row {
                    let text = description.caption(labels);
                    let (hwnd, label) = match description.kind {
                        Kind::Check => (native::create_check(page, next_id, &text)?, None),
                        kind => {
                            let label = if description.label == 0 {
                                None
                            } else {
                                Some(native::create_label(page, &text)?)
                            };
                            let hwnd = native::create_input(page, next_id, kind)?;
                            if description.field == Field::Font {
                                native::set_font_example(hwnd);
                            }
                            (hwnd, label)
                        }
                    };
                    if description.field == Field::AllowFreeze {
                        hint = Some(native::create_hint(page)?);
                    }
                    let unit = description.unit_source().map(|_| native::create_label(page, "")).transpose()?;
                    next_id += 1;
                    columns.push(Control { description, hwnd, label, unit });
                }
                controls.push(columns);
            }
            pages.push(Page { hwnd: page, headings, hint, rows: controls });
        }
        let mut controls = Self { pages, labels: labels.clone(), heading_font: None, _ui_thread: PhantomData };
        controls.set_languages(LANGUAGE_ALIASES.iter().map(|alias| alias.native))?;
        controls.set_labels(labels)?;
        controls.set_page(0);
        Ok(controls)
    }

    pub(crate) fn diagnostics_checked(&self) -> bool {
        native::checked(self.field(Field::DiagnosticLogging))
    }

    /// Modify only the appearance draft, never the active icon or profile.
    /// Validate every color before the first edit. Unknown taskbar colors
    /// have no measurable contrast and are never guessed.
    pub(crate) fn improve_contrast(&self) -> Result<bool, String> {
        let change_background = native::checked(self.field(Field::ChangeBackground));
        let transparent = native::checked(self.field(Field::Transparency));
        let fields = [Field::TextColor, Field::BackgroundColor, Field::WarningColor, Field::DangerColor];
        let mut colors = [0; 4];
        for (color, field) in colors.iter_mut().zip(fields) {
            *color = self.color(field, 0)?;
        }
        let improved = improve_colors(colors, change_background, transparent);
        for ((field, old), new) in fields.into_iter().zip(colors).zip(improved) {
            if new != old {
                win::set_window_text(self.field(field), &rgb_text(new)).map_err(|error| error.to_string())?;
            }
        }
        Ok(improved != colors)
    }

    /// Display the host's destination without touching the file. The editor
    /// never reads the path back as input to a settings transaction.
    pub fn set_diagnostic_path(&self, path: &std::path::Path) -> Result<(), String> {
        let edit = self.field(Field::DiagnosticPath);
        win::set_window_text(edit, &path.to_string_lossy()).map_err(|error| error.to_string())?;
        native::reveal_path_name(edit);
        Ok(())
    }

    pub fn set_languages<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), String> {
        let combo = self.field(Field::Language);
        let text = native::text(combo)?;
        native::combo_reset(combo);
        for name in [DEFAULT_LANGUAGE, ENGLISH].into_iter()
            .chain(names.into_iter().filter(|name| !name.eq_ignore_ascii_case(ENGLISH)))
        {
            native::combo_add(combo, name)?;
        }
        win::set_window_text(combo, &text).map_err(|error| error.to_string())
    }

    pub fn set_labels(&mut self, labels: &Labels) -> Result<(), String> {
        for (page_index, page) in self.pages.iter().enumerate() {
            for (&heading, &(_, title)) in page.headings.iter().zip(GROUPS[page_index]) {
                win::set_window_text(heading, &group_title(page_index, title, labels)).map_err(|error| error.to_string())?;
            }
            if let Some(hint) = page.hint {
                let message = match (page_index, labels.language()) {
                    (1, "Русский") => "Отметьте нужные правила",
                    (1, ENGLISH) => "Select the rules to enable",
                    (2, _) => "#RRGGBB",
                    (4, _) => PreviewText::CleanupPause.get(labels),
                    _ => "",
                };
                win::set_window_text(hint, message).map_err(|error| error.to_string())?;
            }
            for row in &page.rows {
                for (index, control) in row.iter().enumerate() {
                    let description = control.description;
                    if let Some(label) = control.label {
                        win::set_window_text(label, &description.caption(labels))
                            .map_err(|error| error.to_string())?;
                    }
                    if let (Some(unit), Some(id)) = (control.unit, description.unit_source()) {
                        let title = if description.field == Field::AutoThreshold {
                            labels.threshold_label(id)
                        } else {
                            labels.text(id)
                        };
                        let suffix = split_unit(title, description.field == Field::AutoInterval).1;
                        win::set_window_text(unit, suffix).map_err(|error| error.to_string())?;
                        win::set_control_visible(unit, !suffix.is_empty());
                    }
                    if matches!(description.kind, Kind::Check) {
                        win::set_window_text(control.hwnd, &description.caption(labels))
                            .map_err(|error| error.to_string())?;
                    } else if matches!(description.kind, Kind::ReadOnlyPath) {
                        native::set_accessible_name(control.hwnd, &description.text(labels))?;
                    } else {
                        // Native edit/combo/hotkey controls otherwise publish
                        // their current value as their accessible name. Their
                        // own label, or the preceding checkbox caption for
                        // the inline numeric/hotkey fields, names the purpose.
                        let accessible_name = control
                            .label
                            .map(|_| description.text(labels))
                            .or_else(|| {
                                index
                                    .checked_sub(1)
                                    .and_then(|previous| row.get(previous))
                                    .filter(|previous| {
                                        matches!(previous.description.kind, Kind::Check)
                                    })
                                    .map(|previous| previous.description.text(labels))
                            });
                        if let Some(name) = accessible_name.filter(|name| !name.is_empty()) {
                            native::set_accessible_name(control.hwnd, &name)?;
                        }
                    }
                    if matches!(description.kind, Kind::Action) {
                        let selection = native::combo_selected(control.hwnd).unwrap_or(0);
                        native::combo_reset(control.hwnd);
                        for action in ACTIONS {
                            native::combo_add(control.hwnd, labels.text(action.label_id()))?;
                        }
                        native::combo_select(control.hwnd, selection);
                    }
                }
            }
        }
        self.labels = labels.clone();
        Ok(())
    }

    pub fn set_page(&mut self, index: usize) {
        if index < self.pages.len() {
            for (page_index, page) in self.pages.iter().enumerate() {
                win::set_control_visible(page.hwnd, page_index == index);
            }
            // The initial path is supplied before the first layout, when
            // the edit has no display area in which to scroll.
            if index == 4 { native::reveal_path_name(self.field(Field::DiagnosticPath)); }
        }
    }

    pub fn visible_pages(&self) -> Vec<usize> {
        self.pages
            .iter()
            .enumerate()
            .filter_map(|(index, page)| win::is_window_visible(page.hwnd).then_some(index))
            .collect()
    }

    pub fn set_font(&mut self, font: &Font, dpi: u32) {
        let heading = Font::create("Segoe UI", -win::scale_for_dpi(15, dpi), 600, false).ok();
        for page in &self.pages {
            for &hwnd in &page.headings {
                win::set_control_font(hwnd, heading.as_ref().unwrap_or(font));
            }
            if let Some(hint) = page.hint {
                win::set_control_font(hint, font);
            }
        }
        for control in self.controls() {
            win::set_control_font(control.hwnd, font);
            if matches!(control.description.kind, Kind::Check) {
                native::check_margin(control.hwnd, win::scale_for_dpi(5, dpi));
            }
            for label in control.label.into_iter().chain(control.unit) {
                win::set_control_font(label, font);
            }
        }
        self.heading_font = heading;
    }

    pub fn set_rtl(&self, rtl: bool) {
        for page in &self.pages {
            win::set_rtl_layout(page.hwnd, rtl);
            for heading in page.headings.iter().copied().chain(page.hint) {
                win::set_rtl_layout(heading, rtl);
            }
        }
        for control in self.controls() {
            // Mirror each row via the page, but keep technical values in
            // logical order. With RTL reading, "#FFFFFF" becomes "FFFFFF#".
            let technical = matches!(control.description.kind, Kind::Value | Kind::Hotkey | Kind::ReadOnlyPath);
            win::set_rtl_layout(control.hwnd, rtl && !technical);
            for label in control.label.into_iter().chain(control.unit) {
                win::set_rtl_layout(label, rtl);
            }
        }
    }

    pub fn layout(&self, x: i32, y: i32, width: i32, height: i32, dpi: u32) -> Result<(), String> {
        let px = |n| win::scale_for_dpi(n, dpi);
        let page_width = width.min(px(736));
        let page_x = x + (width - page_width) / 2;
        for (page_index, page) in self.pages.iter().enumerate() {
            move_control(page.hwnd, page_x, y, page_width, height)?;
            let grid = Grid::for_page(page_index, page_width, height, dpi);
            let mut paint = PagePaint { hint: page.hint, radius: px(6), ..PagePaint::default() };
            if page_index == 2 {
                paint.appearance = Some(AppearanceControls {
                    change_background: self.field(Field::ChangeBackground),
                    transparent: self.field(Field::Transparency),
                    border: self.field(Field::Border),
                    rounded: self.field(Field::RoundCorners),
                    levels: [self.field(Field::WarningLevel), self.field(Field::DangerLevel)],
                    russian: self.labels.language() == "Русский",
                    full_hint: grid.heading != 0 && grid.right - grid.field >= px(214),
                    right: grid.right, dpi,
                });
            }
            let mut top = grid.top;
            for (group, &(first, _)) in GROUPS[page_index].iter().enumerate() {
                let end = GROUPS[page_index].get(group + 1).map_or(page.rows.len(), |&(next, _)| next);
                let panel_top = top;
                top += grid.pad;
                let title = page.headings[group];
                win::set_control_visible(title, grid.heading != 0);
                let mut title_end = grid.right;
                if group == 1 && matches!(page_index, 1 | 2) && let Some(hint) = page.hint {
                    if grid.heading == 0 && page_index == 2 {
                        // Keep the format next to the first swatch even when
                        // a second tab row leaves no room for section titles.
                        let left = grid.field + px(158);
                        move_control(hint, left, top, grid.right - left, grid.row)?;
                    } else {
                        move_control(hint, grid.field, top, grid.right - grid.field, grid.heading)?;
                    }
                    title_end = grid.field - px(8);
                }
                move_control(title, grid.left, top, title_end - grid.left, grid.heading)?;
                top += grid.heading;
                for row in &page.rows[first..end] {
                    let paired_checks = row.len() == 2 && matches!(row[1].description.kind, Kind::Check);
                    for (column, control) in row.iter().enumerate() {
                        let description = control.description;
                        if matches!(description.kind, Kind::Check) {
                            if description.field == Field::DiagnosticLogging {
                                paint.diagnostic_check = Some(control.hwnd);
                            }
                            let (left, right) = if column != 0 {
                                (grid.split, grid.right)
                            } else if paired_checks {
                                (grid.left, grid.split - px(12))
                            } else if row.len() == 2 {
                                (grid.left, grid.field - px(12))
                            } else {
                                (grid.left, grid.right)
                            };
                            move_control(control.hwnd, left, top, right - left, grid.row)?;
                            continue;
                        }
                        if let Some(label) = control.label {
                            move_control(label, grid.left, top, grid.field - grid.left - px(12), grid.row)?;
                        }
                        // Align the full-width path with the checkbox text above it.
                        let input_x = if matches!(description.kind, Kind::ReadOnlyPath) {
                            grid.left + px(22)
                        } else {
                            grid.field
                        };
                        let space = grid.right - input_x;
                        let max_width = match description.field {
                            Field::AutoThreshold | Field::AutoInterval | Field::WarningLevel | Field::DangerLevel => px(92),
                            Field::Hotkey => px(188),
                            _ if description.swatch_index().is_some() => Grid::color_field_width(space, dpi),
                            _ => space,
                        };
                        let input_width = space.min(max_width);
                        let input_height = px(30).min((grid.row - px(3)).max(0));
                        let input_y = top + (grid.row - input_height) / 2;
                        let control_height = if matches!(description.kind, Kind::Language | Kind::Action) {
                            native::combo_field_height(control.hwnd, input_height);
                            px(180) // Win32 includes the collapsed list's drop-down area.
                        } else {
                            if matches!(description.kind, Kind::Value | Kind::ReadOnlyPath) {
                                native::edit_margins(control.hwnd, px(6));
                            }
                            input_height
                        };
                        move_control(control.hwnd, input_x, input_y, input_width, control_height)?;
                        if matches!(description.kind, Kind::ReadOnlyPath) {
                            native::reveal_path_name(control.hwnd);
                        }
                        if let Some(unit) = control.unit {
                            let left = grid.field + input_width + px(8);
                            move_control(unit, left, top, grid.right - left, grid.row)?;
                        }
                        if let Some(index) = description.swatch_index() {
                            let side = px(20).min(input_height);
                            let left = grid.field + input_width + px(10);
                            let y = top + (grid.row - side) / 2;
                            if side > 0 && left + side <= grid.right {
                                paint.swatches[index] = Some((control.hwnd, Rect::new(left, y, left + side, y + side)));
                            }
                        }
                    }
                    top += grid.row;
                    if let Some(hint) = page.hint
                        && row[0].description.field == Field::AllowFreeze
                    {
                        let left = grid.left + px(22);
                        move_control(hint, left, top, grid.right - left, grid.hint)?;
                        top += grid.hint;
                    }
                }
                top += grid.pad;
                paint.panels[group] = Rect::new(0, panel_top, page_width, top);
                top += grid.gap;
            }
            native::set_page_paint(page.hwnd, paint);
        }
        Ok(())
    }

    pub fn load(&mut self, settings: &G2Settings) {
        let selected = displayed_mask(settings.reduct_mask);
        for region in mask::Region::ORDER {
            native::set_checked(self.field(Field::Region(region.bit())), selected & region.bit() != 0);
        }
        for (field, checked) in [
            (Field::AlwaysOnTop, settings.always_on_top),
            (Field::StartMinimized, settings.is_start_minimized),
            (Field::Confirm, settings.is_show_reduct_confirmation),
            (Field::AutoThresholdEnabled, settings.autoreduct_enable),
            (Field::AutoIntervalEnabled, settings.autoreduct_interval_enable),
            (Field::HotkeyEnabled, settings.hotkey_clean_enable),
            (Field::Transparency, settings.tray_use_transparency),
            (Field::Border, settings.tray_show_border),
            (Field::RoundCorners, settings.tray_round_corners),
            (Field::ChangeBackground, settings.tray_change_bg),
            (Field::Antialias, settings.tray_use_antialiasing),
            (Field::NotificationSound, settings.is_notifications_sound),
            (Field::NotificationResult, settings.balloon_clean_results),
            (Field::AllowFreeze, settings.allow_standby_list_cleanup),
            (Field::LogResults, settings.log_clean_results),
            (Field::DiagnosticLogging, settings.diagnostic_logging),
        ] {
            native::set_checked(self.field(field), checked);
        }
        let font = settings.tray_font.as_ref().map(TrayFont::profile_value);
        for (field, text) in [
            (Field::Language, settings.language.as_deref().unwrap_or(DEFAULT_LANGUAGE).to_owned()),
            (Field::AutoThreshold, settings.autoreduct_value.to_string()),
            (Field::AutoInterval, settings.autoreduct_interval_value.to_string()),
            (Field::WarningLevel, settings.tray_level_warning.to_string()),
            (Field::DangerLevel, settings.tray_level_danger.to_string()),
            (Field::TextColor, rgb_text(settings.tray_color_text)),
            (Field::BackgroundColor, rgb_text(settings.tray_color_bg)),
            (Field::WarningColor, rgb_text(settings.tray_color_warning)),
            (Field::DangerColor, rgb_text(settings.tray_color_danger)),
            (Field::Font, font.unwrap_or_default()),
        ] {
            let _ = win::set_window_text(self.field(field), &text);
        }
        native::combo_select(self.field(Field::LeftClick), settings.tray_action_dc as usize);
        native::combo_select(self.field(Field::MiddleClick), settings.tray_action_mc as usize);
        native::set_hotkey(self.field(Field::Hotkey), settings.hotkey_clean_value);
    }

    pub fn sync_tray_region(&self, bit: u32, settings: &G2Settings) {
        native::set_checked(self.field(Field::Region(bit)), displayed_mask(settings.reduct_mask) & bit != 0);
    }

    pub fn sync_tray_auto_threshold(&self, settings: &G2Settings, update_value: bool) {
        native::set_checked(self.field(Field::AutoThresholdEnabled), settings.autoreduct_enable);
        if update_value {
            let _ = win::set_window_text(self.field(Field::AutoThreshold), &settings.autoreduct_value.to_string());
        }
    }

    pub fn sync_tray_auto_interval(&self, settings: &G2Settings, update_value: bool) {
        native::set_checked(self.field(Field::AutoIntervalEnabled), settings.autoreduct_interval_enable);
        if update_value {
            let _ = win::set_window_text(self.field(Field::AutoInterval), &settings.autoreduct_interval_value.to_string());
        }
    }

    pub fn read(&self, base: &G2Settings) -> Result<G2Settings, String> {
        let checked = |field| native::checked(self.field(field));
        let text = |field| native::text(self.field(field));
        let russian = self.labels.language() == "Русский";
        let mut result = base.clone();
        let selected = mask::Region::ORDER
            .iter()
            .map(|region| region.bit())
            .filter(|&bit| checked(Field::Region(bit)))
            .fold(0, |selected, bit| selected | bit);
        result.reduct_mask = edited_mask(base.reduct_mask, selected).map_err(|error| {
            if russian && selected == 0 { "Выберите хотя бы одну область памяти.".to_owned() } else { error }
        })?;
        result.language = self.language(base.language.as_deref())?;
        result.always_on_top = checked(Field::AlwaysOnTop);
        result.is_start_minimized = checked(Field::StartMinimized);
        result.is_show_reduct_confirmation = checked(Field::Confirm);
        result.autoreduct_enable = checked(Field::AutoThresholdEnabled);
        result.autoreduct_value = self.number(Field::AutoThreshold, ids::IDS_AUTOREDUCTENABLE_CHK, 0, 100)? as u8;
        result.autoreduct_interval_enable = checked(Field::AutoIntervalEnabled);
        result.autoreduct_interval_value = self.number(Field::AutoInterval, ids::IDS_AUTOREDUCTINTERVALENABLE_CHK, 1, 1440)? as u16;
        result.hotkey_clean_enable = checked(Field::HotkeyEnabled);
        result.hotkey_clean_value = native::hotkey(self.field(Field::Hotkey));
        let hotkey_changed = result.hotkey_clean_value != base.hotkey_clean_value;
        if (hotkey_changed && result.hotkey_clean_value != 0
            || result.hotkey_clean_enable && (hotkey_changed || !base.hotkey_clean_enable))
            && !valid_hotkey(result.hotkey_clean_value)
        {
            return Err(if russian {
                "Выберите допустимое сочетание клавиш для очистки памяти.".to_owned()
            } else {
                format!("{} Choose a valid key combination.", self.labels.text(ids::IDS_HOTKEY_CLEAN_CHK))
            });
        }
        result.tray_use_transparency = checked(Field::Transparency);
        result.tray_show_border = checked(Field::Border);
        result.tray_round_corners = checked(Field::RoundCorners);
        result.tray_change_bg = checked(Field::ChangeBackground);
        result.tray_use_antialiasing = checked(Field::Antialias);
        result.tray_color_text = self.color(Field::TextColor, base.tray_color_text)?;
        result.tray_color_bg = self.color(Field::BackgroundColor, base.tray_color_bg)?;
        result.tray_color_warning = self.color(Field::WarningColor, base.tray_color_warning)?;
        result.tray_color_danger = self.color(Field::DangerColor, base.tray_color_danger)?;
        let font = text(Field::Font)?;
        result.tray_font = if font.trim().is_empty() {
            None
        } else {
            Some(TrayFont::from_profile(&font).ok_or_else(|| {
                if russian {
                    "Введите шрифт в формате имя;размер;вес (1–99 пт, вес 0–1000).".to_owned()
                } else {
                    format!("{} Enter name;points;weight (1–99 points, 0–1000 weight).", self.labels.text(ids::IDS_FONT_HINT))
                }
            })?)
        };
        result.tray_level_warning = self.number(Field::WarningLevel, ids::IDS_TRAYLEVELWARNING_HINT, 0, 100)? as u8;
        result.tray_level_danger = self.number(Field::DangerLevel, ids::IDS_TRAYLEVELDANGER_HINT, 0, 100)? as u8;
        result.tray_action_dc = self.action(Field::LeftClick)?;
        result.tray_action_mc = self.action(Field::MiddleClick)?;
        result.is_notifications_sound = checked(Field::NotificationSound);
        result.balloon_clean_results = checked(Field::NotificationResult);
        result.allow_standby_list_cleanup = checked(Field::AllowFreeze);
        result.log_clean_results = checked(Field::LogResults);
        result.diagnostic_logging = checked(Field::DiagnosticLogging);
        Ok(result)
    }

    fn controls(&self) -> impl Iterator<Item = &Control> {
        self.pages.iter().flat_map(|page| page.rows.iter().flatten())
    }

    fn field(&self, field: Field) -> Hwnd {
        self.controls()
            .find(|control| control.description.field == field)
            .expect("all editable fields have a control")
            .hwnd
    }

    fn language(&self, previous: Option<&str>) -> Result<Option<String>, String> {
        let combo = self.field(Field::Language);
        let text = native::text(combo)?;
        let requested = text.trim();
        if previous == Some(requested) {
            return Ok(Some(requested.to_owned()));
        }
        if requested.is_empty() || requested == DEFAULT_LANGUAGE {
            return Ok(None);
        }
        let index = native::combo_find(combo, requested).or_else(|| {
            LANGUAGE_ALIASES
                .iter()
                .find(|alias| alias.english.eq_ignore_ascii_case(requested) || alias.code.eq_ignore_ascii_case(requested))
                .and_then(|alias| native::combo_find(combo, alias.native))
        });
        let index = index.ok_or_else(|| {
            if self.labels.language() == "Русский" {
                "Выберите язык из списка.".to_owned()
            } else {
                format!("{} Choose an available language.", self.labels.text(ids::IDS_LANGUAGE_HINT))
            }
        })?;
        native::combo_item_text(combo, index).map(Some)
    }

    fn number(&self, field: Field, label: u16, min: u16, max: u16) -> Result<u16, String> {
        let text = native::text(self.field(field))?;
        text.trim()
            .parse::<u16>()
            .ok()
            .filter(|number| (min..=max).contains(number))
            .ok_or_else(|| {
                let caption = if field == Field::AutoThreshold {
                    check(Field::AutoThresholdEnabled, label).label_text(&self.labels)
                } else {
                    value(field, label).label_text(&self.labels)
                };
                if self.labels.language() == "Русский" {
                    let (name, unit) = split_unit(caption, label == ids::IDS_AUTOREDUCTINTERVALENABLE_CHK);
                    format!("{name} — введите целое число от {min} до {max} {unit}")
                } else {
                    format!("{caption} Enter a whole number from {min} to {max}.")
                }
            })
    }

    fn color(&self, field: Field, previous: u32) -> Result<u32, String> {
        let control = self.controls().find(|control| control.description.field == field)
            .expect("all editable colors have a control");
        let text = native::text(control.hwnd)?;
        let parsed = parse_rgb(text.trim()).ok_or_else(|| {
            let label = control.description.label_text(&self.labels);
            if self.labels.language() == "Русский" {
                format!("{label} — введите цвет в формате #RRGGBB.")
            } else {
                format!("{label} Enter a color as #RRGGBB.")
            }
        })?;
        Ok(if parsed == previous & 0x00FF_FFFF { previous } else { parsed })
    }

    fn action(&self, field: Field) -> Result<TrayAction, String> {
        native::combo_selected(self.field(field))
            .and_then(|index| ACTIONS.get(index))
            .copied()
            .ok_or_else(|| {
                if self.labels.language() == "Русский" {
                    "Выберите действие для значка в трее.".to_owned()
                } else {
                    "Select a tray action.".to_owned()
                }
            })
    }
}

fn move_control(hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32) -> Result<(), String> {
    win::move_window(hwnd, x, y, width.max(0), height.max(0)).map_err(|error| error.to_string())
}

pub fn displayed_mask(raw: u32) -> u32 {
    mask::effective_mask(0, raw, false, false).mask
}

pub fn edited_mask(previous: u32, selected: u32) -> Result<u32, String> {
    if selected == 0 {
        return Err("Select at least one memory region.".to_owned());
    }
    if selected == displayed_mask(previous) {
        return Ok(previous);
    }
    Ok(previous & !mask::KNOWN | selected)
}

fn valid_hotkey(value: u16) -> bool {
    let [key, modifiers] = value.to_le_bytes();
    !matches!(key, 0 | 0x10..=0x12 | 0x7B | 0xFF) && modifiers & !0x0F == 0
}

fn rgb_text(color: u32) -> String {
    let [red, green, blue, _] = color.to_le_bytes();
    format!("#{red:02X}{green:02X}{blue:02X}")
}

fn parse_rgb(text: &str) -> Option<u32> {
    let hex = text.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let [_, red, green, blue] = value.to_be_bytes();
    Some(u32::from_le_bytes([red, green, blue, 0]))
}

/// Return only semantically changed values, in the C profile's encodings.
pub fn changes(before: &G2Settings, after: &G2Settings) -> Vec<(&'static str, String)> {
    let mut values = Vec::new();
    macro_rules! field {
        ($key:expr, $field:ident, $encode:expr) => {
            if before.$field != after.$field {
                values.push(($key, $encode(&after.$field)));
            }
        };
    }
    let bool_text = |value: &bool| u8::from(*value).to_string();
    let action_text = |value: &TrayAction| (*value as u8).to_string();
    field!("Language", language, |value: &Option<String>| value.clone().unwrap_or_default());
    field!("AlwaysOnTop", always_on_top, bool_text);
    field!("IsStartMinimized", is_start_minimized, bool_text);
    field!("IsShowReductConfirmation", is_show_reduct_confirmation, bool_text);
    field!(KEY_REDUCT_MASK2, reduct_mask, u32::to_string);
    field!(KEY_ALLOW_STANDBY_LIST_CLEANUP, allow_standby_list_cleanup, bool_text);
    field!("AutoreductEnable", autoreduct_enable, bool_text);
    field!("AutoreductValue", autoreduct_value, u8::to_string);
    field!("AutoreductIntervalEnable", autoreduct_interval_enable, bool_text);
    field!("AutoreductIntervalValue", autoreduct_interval_value, u16::to_string);
    field!("HotkeyCleanEnable", hotkey_clean_enable, bool_text);
    field!("HotkeyClean", hotkey_clean_value, u16::to_string);
    field!("TrayUseTransparency", tray_use_transparency, bool_text);
    field!("TrayShowBorder", tray_show_border, bool_text);
    field!("TrayRoundCorners", tray_round_corners, bool_text);
    field!("TrayChangeBg", tray_change_bg, bool_text);
    field!("TrayUseAntialiasing", tray_use_antialiasing, bool_text);
    field!("TrayColorText", tray_color_text, u32::to_string);
    field!("TrayColorBg", tray_color_bg, u32::to_string);
    field!("TrayColorWarning", tray_color_warning, u32::to_string);
    field!("TrayColorDanger", tray_color_danger, u32::to_string);
    field!("TrayFont", tray_font, |value: &Option<TrayFont>| value.as_ref().map(TrayFont::profile_value).unwrap_or_default());
    field!("TrayLevelWarning", tray_level_warning, u8::to_string);
    field!("TrayLevelDanger", tray_level_danger, u8::to_string);
    field!("TrayActionDc", tray_action_dc, action_text);
    field!("TrayActionMc", tray_action_mc, action_text);
    field!("IsNotificationsSound", is_notifications_sound, bool_text);
    field!("BalloonCleanResults", balloon_clean_results, bool_text);
    field!("LogCleanResults", log_clean_results, bool_text);
    field!(KEY_DIAGNOSTIC_LOGGING, diagnostic_logging, bool_text);
    values
}

#[allow(unsafe_code)]
mod native {
    use super::{AppearanceControls, ColorSample, Hwnd, Kind, PagePaint, Rect,
        color_samples, contrast_hint, example_levels, parse_rgb, win};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
    const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
    const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    const WS_TABSTOP: u32 = 0x0001_0000;
    const WS_VSCROLL: u32 = 0x0020_0000;
    const BS_AUTOCHECKBOX: u32 = 3;
    const BS_MULTILINE: u32 = 0x2000;
    const SS_CENTERIMAGE: u32 = 0x0200;
    const ES_AUTOHSCROLL: u32 = 0x0080;
    const ES_READONLY: u32 = 0x0800;
    const GWL_STYLE: i32 = -16;
    const CBS_DROPDOWN: u32 = 2;
    const CBS_DROPDOWNLIST: u32 = 3;
    const CBS_HASSTRINGS: u32 = 0x0200;
    const BM_GETCHECK: u32 = 0x00F0;
    const BM_SETCHECK: u32 = 0x00F1;
    const CB_ADDSTRING: u32 = 0x0143;
    const CB_RESETCONTENT: u32 = 0x014B;
    const CB_GETCURSEL: u32 = 0x0147;
    const CB_GETLBTEXT: u32 = 0x0148;
    const CB_GETLBTEXTLEN: u32 = 0x0149;
    const CB_SETCURSEL: u32 = 0x014E;
    const CB_SETITEMHEIGHT: u32 = 0x0153;
    const CB_FINDSTRINGEXACT: u32 = 0x0158;
    const HKM_SETHOTKEY: u32 = 0x0401;
    const HKM_GETHOTKEY: u32 = 0x0402;
    const ICC_HOTKEY_CLASS: u32 = 0x0000_0040;
    const WM_PAINT: u32 = 0x000f;
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_PRINTCLIENT: u32 = 0x0318;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_COMMAND: u32 = 0x0111;
    const EN_CHANGE: usize = 0x0300;
    const TCM_GETITEMRECT: u32 = 0x130a;

    const fn rgb(value: u32) -> u32 {
        value.swap_bytes() >> 8
    }

    const CANVAS: u32 = rgb(0xF3F5F8);
    const CARD: u32 = rgb(0xFFFFFF);
    const EDGE: u32 = rgb(0xDFE4EA);
    const TEXT: u32 = rgb(0x182536);
    const SECONDARY: u32 = rgb(0x4B5E73);
    const ACCENT: u32 = rgb(0x0067B9);
    const SWATCH_EDGE: u32 = rgb(0x798797);

    #[repr(C)]
    #[derive(Default)]
    struct PaintStruct {
        dc: win::Hdc,
        erase: i32,
        area: Rect,
        restore: i32,
        update: i32,
        reserved: [u8; 32],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn BeginPaint(hwnd: win::HwndRaw, paint: *mut PaintStruct) -> win::Hdc;
        fn EndPaint(hwnd: win::HwndRaw, paint: *const PaintStruct) -> i32;
        fn InvalidateRect(hwnd: win::HwndRaw, rect: *const Rect, erase: i32) -> i32;
        fn GetFocus() -> win::HwndRaw;
        fn DrawTextW(dc: win::Hdc, text: *const u16, count: i32, rect: *mut Rect, format: u32) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn SaveDC(dc: win::Hdc) -> i32;
        fn RestoreDC(dc: win::Hdc, state: i32) -> i32;
        fn SelectObject(dc: win::Hdc, object: win::HgdiObj) -> win::HgdiObj;
        fn SetTextColor(dc: win::Hdc, color: u32) -> u32;
        fn SetBkMode(dc: win::Hdc, mode: i32) -> i32;
        fn ExcludeClipRect(dc: win::Hdc, left: i32, top: i32, right: i32, bottom: i32) -> i32;
    }

    #[link(name = "comctl32")]
    unsafe extern "system" {
        fn InitCommonControlsEx(controls: *const win::InitCommonControlsEx) -> i32;
        fn SetWindowSubclass(window: win::HwndRaw, callback: PageProc, id: usize, data: usize) -> i32;
        fn RemoveWindowSubclass(window: win::HwndRaw, callback: PageProc, id: usize) -> i32;
        fn DefSubclassProc(window: win::HwndRaw, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    type PageProc = extern "system" fn(win::HwndRaw, u32, usize, isize, usize, usize) -> isize;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_IUNKNOWN: Guid = Guid {
        data1: 0x0000_0000,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IRAW_ELEMENT_PROVIDER_SIMPLE: Guid = Guid {
        data1: 0xd6dd_68d1,
        data2: 0x86fd,
        data3: 0x4332,
        data4: [0x86, 0x66, 0x9a, 0xbe, 0xde, 0xa2, 0xd2, 0x4c],
    };
    const IID_IVALUE_PROVIDER: Guid = Guid {
        data1: 0xc793_5180,
        data2: 0x6fb3,
        data3: 0x4201,
        data4: [0xb1, 0x74, 0x7d, 0xf7, 0x3a, 0xdb, 0xf6, 0x4a],
    };
    const WM_DESTROY: u32 = 0x0002;
    const WM_GETOBJECT: u32 = 0x003d;
    const UIA_ROOT_OBJECT_ID: isize = -25;
    const UIA_NAME_PROPERTY_ID: i32 = 30005;
    const UIA_CONTROL_TYPE: i32 = 30003;
    const UIA_KEYBOARD_FOCUSABLE: i32 = 30009;
    const UIA_VALUE_PATTERN_ID: i32 = 10002;
    const UIA_VALUE_VALUE: i32 = 30045;
    const UIA_VALUE_READ_ONLY: i32 = 30046;
    const UIA_COMBO: usize = 50003;
    const UIA_EDIT: usize = 50004;
    const UIA_CUSTOM: usize = 50025;
    const UIA_ELEMENT_NOT_AVAILABLE: i32 = 0x8004_0201u32 as i32;
    const UIA_INVALID_OPERATION: i32 = 0x8013_1509u32 as i32;
    const VT_EMPTY: u16 = 0;
    const VT_I4: u16 = 3;
    const VT_BOOL: u16 = 11;
    const VT_BSTR: u16 = 8;
    const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
    const E_POINTER: i32 = 0x8000_4007_u32 as i32;
    const E_OUTOFMEMORY: i32 = 0x8007_000e_u32 as i32;
    const S_OK: i32 = 0;

    #[link(name = "uiautomationcore")]
    unsafe extern "system" {
        fn UiaReturnRawElementProvider(
            hwnd: win::HwndRaw,
            wparam: usize,
            lparam: isize,
            provider: *mut c_void,
        ) -> isize;
        fn UiaHostProviderFromHwnd(hwnd: win::HwndRaw, provider: *mut *mut c_void) -> i32;
    }

    #[link(name = "oleaut32")]
    unsafe extern "system" {
        fn SysAllocString(psz: *const u16) -> *mut u16;
    }

    #[repr(C)]
    struct Variant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        data: [usize; 2],
    }

    impl Variant {
        fn empty() -> Self {
            Self { vt: VT_EMPTY, reserved1: 0, reserved2: 0, reserved3: 0, data: [0; 2] }
        }
    }

    // A client can retain a provider beyond WM_NCDESTROY. Use a separate
    // identity per live control so HWND reuse never redirects a value edit.
    struct InputLabel {
        identity: Arc<()>,
        name: Vec<u16>,
    }

    fn accessible_names() -> &'static Mutex<HashMap<isize, InputLabel>> {
        static NAMES: OnceLock<Mutex<HashMap<isize, InputLabel>>> = OnceLock::new();
        NAMES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Sets the accessible name independently of the control's text/value.
    ///
    /// Edit, combo and hotkey controls otherwise publish their current value
    /// as the UI Automation Name. The control subclass answers WM_GETOBJECT
    /// with a provider for the localized name, role and keyboard focusability.
    /// Standard edits also expose their text independently via IValueProvider.
    pub fn set_accessible_name(hwnd: Hwnd, name: &str) -> Result<(), String> {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let changed = {
            let mut names = accessible_names()
                .lock()
                .map_err(|_| "Accessible-name registry is poisoned.".to_owned())?;
            let key = hwnd.as_raw() as isize;
            if let Some(label) = names.get_mut(&key) {
                if label.name == wide { return Ok(()); }
                label.name = wide;
                true
            } else {
                names.insert(key, InputLabel { identity: Arc::new(()), name: wide });
                false
            }
        };
        if changed {
            // Notify outside the lock. A client may synchronously read the new label.
            const EVENT_OBJECT_NAMECHANGE: u32 = 0x800c;
            const OBJID_CLIENT: i32 = -4;
            // SAFETY: this input and its subclass are live on the owning UI thread.
            unsafe { NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, hwnd.as_raw(), OBJID_CLIENT, 0) };
        }
        Ok(())
    }

    #[repr(C)]
    struct NameProvider {
        // Each allocation implements exactly one interface plus IUnknown.
        // The three IUnknown slots have identical signatures in both tables.
        vtbl: *const c_void,
        refs: AtomicU32,
        hwnd: win::HwndRaw,
        control_type: usize,
        identity: Arc<()>,
    }

    impl NameProvider {
        fn live_window(&self) -> Option<Hwnd> {
            // UIA can invoke the provider on a worker thread. USER32 sends
            // text operations to the owning thread for same-process controls.
            // Match both the process and this particular control lifetime.
            let mut pid = 0;
            // SAFETY: the OS validates the HWND and writes to a live u32.
            if unsafe { GetWindowThreadProcessId(self.hwnd, &mut pid) } == 0
                || pid != std::process::id()
            {
                return None;
            }
            let names = accessible_names().lock().ok()?;
            let label = names.get(&(self.hwnd as isize))?;
            Arc::ptr_eq(&label.identity, &self.identity).then(|| Hwnd::from_raw(self.hwnd))
        }

        fn label(&self) -> Option<Vec<u16>> {
            let names = accessible_names().lock().ok()?;
            let label = names.get(&(self.hwnd as isize))?;
            Arc::ptr_eq(&label.identity, &self.identity).then(|| label.name.clone())
        }
    }

    #[repr(C)]
    struct NameProviderVtbl {
        query_interface:
            unsafe extern "system" fn(*mut NameProvider, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut NameProvider) -> u32,
        release: unsafe extern "system" fn(*mut NameProvider) -> u32,
        get_provider_options: unsafe extern "system" fn(*mut NameProvider, *mut i32) -> i32,
        get_pattern_provider:
            unsafe extern "system" fn(*mut NameProvider, i32, *mut *mut c_void) -> i32,
        get_property_value:
            unsafe extern "system" fn(*mut NameProvider, i32, *mut Variant) -> i32,
        get_host_raw_element_provider:
            unsafe extern "system" fn(*mut NameProvider, *mut *mut c_void) -> i32,
    }

    unsafe extern "system" fn provider_query_interface(
        this: *mut NameProvider,
        riid: *const Guid,
        out: *mut *mut c_void,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        if riid.is_null() {
            unsafe { *out = ptr::null_mut() };
            return E_NOINTERFACE;
        }
        let iid = unsafe { *riid };
        let implemented = if unsafe { (*this).vtbl } == (&raw const VALUE_PROVIDER_VTBL).cast() {
            IID_IVALUE_PROVIDER
        } else {
            IID_IRAW_ELEMENT_PROVIDER_SIMPLE
        };
        if iid != IID_IUNKNOWN && iid != implemented {
            unsafe { *out = ptr::null_mut() };
            return E_NOINTERFACE;
        }
        unsafe { provider_add_ref(this) };
        unsafe { *out = this as *mut c_void };
        S_OK
    }

    unsafe extern "system" fn provider_add_ref(this: *mut NameProvider) -> u32 {
        unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
    }

    unsafe extern "system" fn provider_release(this: *mut NameProvider) -> u32 {
        let previous = unsafe { (*this).refs.fetch_sub(1, Ordering::Release) };
        if previous == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            unsafe { drop(Box::from_raw(this)) };
            0
        } else {
            previous - 1
        }
    }

    unsafe extern "system" fn provider_options(_this: *mut NameProvider, out: *mut i32) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        // ProviderOptions_ServerSideProvider. Other properties and patterns
        // fall through to the host window provider because GetPropertyValue
        // returns VT_EMPTY.
        unsafe { *out = 0x2 };
        S_OK
    }

    unsafe extern "system" fn provider_pattern(
        this: *mut NameProvider,
        pattern: i32,
        out: *mut *mut c_void,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        // The host provider is only for get_HostRawElementProvider. UIA
        // performs composition when a provider does not supply a pattern.
        unsafe { *out = ptr::null_mut() };
        let provider = unsafe { &*this };
        if provider.live_window().is_none() { return UIA_ELEMENT_NOT_AVAILABLE; }
        if pattern == UIA_VALUE_PATTERN_ID && provider.control_type == UIA_EDIT {
            let value = Box::new(NameProvider {
                vtbl: (&raw const VALUE_PROVIDER_VTBL).cast(),
                refs: AtomicU32::new(1),
                hwnd: provider.hwnd,
                control_type: UIA_EDIT,
                identity: provider.identity.clone(),
            });
            unsafe { *out = Box::into_raw(value).cast() };
        }
        S_OK
    }

    unsafe extern "system" fn provider_property(
        this: *mut NameProvider,
        property: i32,
        out: *mut Variant,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        unsafe { *out = Variant::empty() };
        if unsafe { &*this }.live_window().is_none() { return UIA_ELEMENT_NOT_AVAILABLE; }
        if property == UIA_CONTROL_TYPE {
            unsafe {
                (*out).vt = VT_I4;
                (*out).data[0] = (*this).control_type;
            }
        } else if property == UIA_KEYBOARD_FOCUSABLE {
            // All controls created by create_input have WS_TABSTOP.
            unsafe {
                (*out).vt = VT_BOOL;
                (*out).data[0] = if IsWindowEnabled((*this).hwnd) != 0 { 0xffff } else { 0 };
            }
        } else if property == UIA_VALUE_VALUE && unsafe { (*this).control_type } == UIA_EDIT {
            // AutomationElement.Current queries the value property separately
            // from calls made directly through IValueProvider.
            let mut value = ptr::null_mut();
            let result = unsafe { value_get(this, &mut value) };
            if result != S_OK { return result; }
            unsafe {
                (*out).vt = VT_BSTR;
                (*out).data[0] = value as usize;
            }
        } else if property == UIA_VALUE_READ_ONLY && unsafe { (*this).control_type } == UIA_EDIT {
            let mut read_only = 0;
            let result = unsafe { value_read_only(this, &mut read_only) };
            if result != S_OK { return result; }
            unsafe {
                (*out).vt = VT_BOOL;
                (*out).data[0] = if read_only == 0 { 0 } else { 0xffff };
            }
        } else if property == UIA_NAME_PROPERTY_ID {
            let Some(name) = (unsafe { &*this }).label() else {
                return UIA_ELEMENT_NOT_AVAILABLE;
            };
            // SAFETY: `name` is NUL-terminated and live during SysAllocString.
            let bstr = unsafe { SysAllocString(name.as_ptr()) };
            if bstr.is_null() {
                return E_OUTOFMEMORY;
            }
            unsafe {
                (*out).vt = VT_BSTR;
                (*out).data[0] = bstr as usize;
            }
        }
        S_OK
    }

    unsafe extern "system" fn provider_host(
        this: *mut NameProvider,
        out: *mut *mut c_void,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        unsafe { *out = ptr::null_mut() };
        let Some(hwnd) = (unsafe { &*this }).live_window() else { return UIA_ELEMENT_NOT_AVAILABLE; };
        let hr = unsafe { UiaHostProviderFromHwnd(hwnd.as_raw(), out) };
        if hr < 0 {
            unsafe { *out = ptr::null_mut() };
        }
        hr
    }

    static NAME_PROVIDER_VTBL: NameProviderVtbl = NameProviderVtbl {
        query_interface: provider_query_interface,
        add_ref: provider_add_ref,
        release: provider_release,
        get_provider_options: provider_options,
        get_pattern_provider: provider_pattern,
        get_property_value: provider_property,
        get_host_raw_element_provider: provider_host,
    };

    // IValueProvider (UIAutomationCore.h), for standard EDITs only.
    // No registry lock is held while USER32 can re-enter the host.
    #[repr(C)]
    struct ValueProviderVtbl {
        query_interface: unsafe extern "system" fn(*mut NameProvider, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut NameProvider) -> u32,
        release: unsafe extern "system" fn(*mut NameProvider) -> u32,
        set_value: unsafe extern "system" fn(*mut NameProvider, *const u16) -> i32,
        get_value: unsafe extern "system" fn(*mut NameProvider, *mut *mut u16) -> i32,
        get_is_read_only: unsafe extern "system" fn(*mut NameProvider, *mut i32) -> i32,
    }

    static VALUE_PROVIDER_VTBL: ValueProviderVtbl = ValueProviderVtbl {
        query_interface: provider_query_interface,
        add_ref: provider_add_ref,
        release: provider_release,
        set_value: value_set,
        get_value: value_get,
        get_is_read_only: value_read_only,
    };

    fn edit_read_only(hwnd: Hwnd) -> bool {
        // SAFETY: GWL_STYLE reads the style bits of this live EDIT. Unlike
        // keyboard input, SetWindowTextW would bypass ES_READONLY.
        let style = unsafe { GetWindowLongW(hwnd.as_raw(), GWL_STYLE) } as u32;
        style & ES_READONLY != 0
    }

    unsafe extern "system" fn value_set(this: *mut NameProvider, text: *const u16) -> i32 {
        if text.is_null() { return E_POINTER; }
        let Some(hwnd) = (unsafe { &*this }).live_window() else { return UIA_ELEMENT_NOT_AVAILABLE; };
        // SAFETY: UIA supplies an LPCWSTR valid for the synchronous call.
        if unsafe { IsWindowEnabled(hwnd.as_raw()) } == 0 { return 0x8004_0200u32 as i32; }
        if edit_read_only(hwnd) { return UIA_INVALID_OPERATION; }
        if unsafe { SetWindowTextW(hwnd.as_raw(), text) } == 0 { return 0x8000_4005u32 as i32; }
        S_OK
    }

    unsafe extern "system" fn value_get(this: *mut NameProvider, out: *mut *mut u16) -> i32 {
        if out.is_null() { return E_POINTER; }
        unsafe { *out = ptr::null_mut() };
        let Some(hwnd) = (unsafe { &*this }).live_window() else { return UIA_ELEMENT_NOT_AVAILABLE; };
        let Ok(value) = text(hwnd) else { return 0x8000_4005u32 as i32; };
        let wide: Vec<u16> = value.encode_utf16().chain([0]).collect();
        // SAFETY: the client takes ownership of the allocated BSTR.
        let bstr = unsafe { SysAllocString(wide.as_ptr()) };
        if bstr.is_null() { return E_OUTOFMEMORY; }
        unsafe { *out = bstr };
        S_OK
    }

    unsafe extern "system" fn value_read_only(this: *mut NameProvider, out: *mut i32) -> i32 {
        if out.is_null() { return E_POINTER; }
        let Some(hwnd) = (unsafe { &*this }).live_window() else { return UIA_ELEMENT_NOT_AVAILABLE; };
        unsafe { *out = i32::from(IsWindowEnabled(hwnd.as_raw()) == 0 || edit_read_only(hwnd)) };
        S_OK
    }

    #[test]
    fn name_provider_only_advertises_implemented_interfaces() {
        let mut provider = NameProvider {
            vtbl: (&raw const NAME_PROVIDER_VTBL).cast(),
            refs: AtomicU32::new(1),
            hwnd: ptr::null_mut(),
            control_type: UIA_COMBO,
            identity: Arc::new(()),
        };
        let this = &raw mut provider;
        let mut out = ptr::null_mut();
        // SAFETY: all interface calls use a live instance and valid outputs.
        // The initial reference is retained for the whole stack lifetime.
        unsafe {
            for iid in [IID_IUNKNOWN, IID_IRAW_ELEMENT_PROVIDER_SIMPLE] {
                assert_eq!(provider_query_interface(this, &iid, &mut out), S_OK);
                assert_eq!(out, this.cast());
                assert_eq!(provider_release(this), 1);
            }
            let unsupported = Guid {
                data1: 0x2a2e_176e, data2: 0x9737, data3: 0x4c78,
                data4: [0x89, 0x15, 0xa2, 0x5a, 0x91, 0x78, 0x9b, 0x77],
            };
            assert_eq!(provider_query_interface(this, &unsupported, &mut out), E_NOINTERFACE);
            assert!(out.is_null());
            assert_eq!(provider_query_interface(this, &IID_IUNKNOWN, ptr::null_mut()), E_POINTER);
            out = this.cast();
            assert_eq!(provider_pattern(this, 10002, &mut out), UIA_ELEMENT_NOT_AVAILABLE);
            assert!(out.is_null());
            out = this.cast();
            assert_eq!(provider_host(this, &mut out), UIA_ELEMENT_NOT_AVAILABLE);
            assert!(out.is_null());
            let mut variant = Variant::empty();
            variant.vt = VT_BSTR;
            assert_eq!(provider_property(this, UIA_KEYBOARD_FOCUSABLE, &mut variant), UIA_ELEMENT_NOT_AVAILABLE);
            assert_eq!(variant.vt, VT_EMPTY);
            let value = Box::into_raw(Box::new(NameProvider {
                vtbl: (&raw const VALUE_PROVIDER_VTBL).cast(),
                refs: AtomicU32::new(1),
                hwnd: ptr::null_mut(),
                control_type: UIA_EDIT,
                identity: Arc::new(()),
            }));
            assert_eq!(provider_query_interface(value, &IID_IVALUE_PROVIDER, &mut out), S_OK);
            assert_eq!(provider_release(value), 1);
            assert_eq!(provider_query_interface(value, &IID_IRAW_ELEMENT_PROVIDER_SIMPLE, &mut out), E_NOINTERFACE);
            let mut result = ptr::null_mut();
            assert_eq!(value_get(value, &mut result), UIA_ELEMENT_NOT_AVAILABLE);
            assert_eq!(provider_release(value), 0);
        }
        assert_eq!(provider.refs.load(Ordering::Relaxed), 1);
    }

    fn provide_name_provider(window: win::HwndRaw, wparam: usize, lparam: isize, control_type: usize) -> isize {
        let identity = accessible_names().lock().ok().and_then(|names| {
            names.get(&(window as isize)).map(|label| label.identity.clone())
        });
        let Some(identity) = identity else { return 0; };
        let provider = Box::into_raw(Box::new(NameProvider {
            vtbl: (&raw const NAME_PROVIDER_VTBL).cast(),
            refs: AtomicU32::new(1),
            hwnd: window,
            control_type,
            identity,
        }));
        // SAFETY: the provider lives until UIA releases it; our own reference
        // is released immediately after UIA has taken its reference.
        let result = unsafe { UiaReturnRawElementProvider(window, wparam, lparam, provider as *mut c_void) };
        unsafe { provider_release(provider) };
        result
    }

    extern "system" fn control_proc(
        window: win::HwndRaw,
        message: u32,
        wparam: usize,
        lparam: isize,
        id: usize,
        control_type: usize,
    ) -> isize {
        if message == WM_GETOBJECT && lparam == UIA_ROOT_OBJECT_ID {
            return provide_name_provider(window, wparam, lparam, control_type);
        }
        if message == WM_DESTROY {
            // SAFETY: UIA's documented teardown handshake while the HWND is live.
            unsafe { UiaReturnRawElementProvider(window, 0, 0, ptr::null_mut()) };
        }
        if message == 0x0082 {
            if let Ok(mut names) = accessible_names().lock() {
                names.remove(&(window as isize));
            }
            // SAFETY: live subclassed window during WM_NCDESTROY.
            unsafe { RemoveWindowSubclass(window, control_proc, id) };
        }
        // SAFETY: parameters come from the current subclass message.
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }

    // The paint callbacks can re-enter while a control is moved or its text
    // changes. Copy geometry out before calling USER32, never borrow the host.
    thread_local! {
        static SURFACES: RefCell<HashMap<Hwnd, PagePaint>> = RefCell::new(HashMap::new());
    }

    pub fn set_page_paint(hwnd: Hwnd, paint: PagePaint) {
        SURFACES.with(|surfaces| surfaces.borrow_mut().insert(hwnd, paint));
        refresh_color_hint(paint);
        win::repaint_controls(hwnd);
    }

    fn page_paint(hwnd: Hwnd) -> PagePaint {
        SURFACES.try_with(|surfaces| surfaces.borrow().get(&hwnd).copied()).ok().flatten().unwrap_or_default()
    }

    fn paint_client(hwnd: Hwnd, message: u32, wparam: usize, draw: fn(Hwnd, win::Hdc)) -> isize {
        let mut ps = PaintStruct::default();
        // SAFETY: this is either WM_PAINT with a matching Begin/EndPaint pair,
        // or WM_PRINTCLIENT with a borrowed DC. Never retain either DC.
        unsafe {
            let dc = if message == WM_PAINT { BeginPaint(hwnd.as_raw(), &mut ps) } else { wparam as win::Hdc };
            if !dc.is_null() {
                let saved = SaveDC(dc);
                if saved != 0 {
                    draw(hwnd, dc);
                    RestoreDC(dc, saved);
                }
            }
            if message == WM_PAINT {
                EndPaint(hwnd.as_raw(), &ps);
            }
        }
        0
    }

    fn swatch_colors(paint: PagePaint) -> [Option<u32>; 4] {
        paint.swatches.map(|entry| parse_rgb(text(entry?.0).ok()?.trim()))
    }

    fn refresh_color_hint(paint: PagePaint) {
        let (Some(controls), Some(hint)) = (paint.appearance, paint.hint) else { return; };
        let samples = color_samples(swatch_colors(paint), checked(controls.change_background), checked(controls.transparent));
        let caption = contrast_hint(&samples, controls.russian, controls.full_hint);
        if text(hint).ok().as_deref() != Some(caption) {
            let _ = win::set_window_text(hint, caption);
        }
    }

    fn draw_sample(
        dc: win::Hdc, edit: Hwnd, rect: Rect, controls: AppearanceControls, sample: ColorSample,
        level: Option<u8>, high_contrast: bool,
    ) {
        let px = |n| win::scale_for_dpi(n, controls.dpi);
        let left = rect.right + px(5);
        let mut chip = Rect::new(left, rect.top, left + px(32), rect.bottom);
        let show_chip = !high_contrast && controls.right - chip.right >= px(50);
        let label_start = if show_chip { chip.right + px(2) } else { left };
        if controls.right - label_start < px(46) || rect.bottom - rect.top < px(17) { return; }
        let mut label = Rect::new(label_start, rect.top, controls.right, rect.bottom);
        let ratio: Vec<u16> = sample.ratio_text(controls.russian).encode_utf16().collect();
        let ink = if high_contrast { win::system_color(8) }
            else if sample.contrast < super::MIN_ICON_CONTRAST { rgb(0x965300) }
            else { SECONDARY };
        let digits = level.map_or_else(|| "—".to_owned(), |value| value.to_string());
        let digits: Vec<u16> = digits.encode_utf16().collect();
        if show_chip {
            let edge = if checked(controls.border) { sample.text } else { sample.background };
            let radius = if checked(controls.rounded) { px(5) } else { 0 };
            win::round_panel(dc, &chip, radius, sample.background, edge);
        }
        // SAFETY: this page owns the edit and borrows its current font. The
        // paint_client SaveDC/RestoreDC pair restores all selected objects.
        // DrawTextW uses the supplied lengths and does not modify the buffers.
        unsafe {
            let font = SendMessageW(edit.as_raw(), 0x0031, 0, 0); // WM_GETFONT
            if font != 0 { SelectObject(dc, font as win::Hfont); }
            SetBkMode(dc, 1); // TRANSPARENT
            const CENTER: u32 = 0x0001 | 0x0004 | 0x0020 | 0x0800;
            if show_chip {
                SetTextColor(dc, sample.text);
                DrawTextW(dc, digits.as_ptr(), digits.len() as i32, &mut chip, CENTER);
            }
            SetTextColor(dc, ink);
            DrawTextW(dc, ratio.as_ptr(), ratio.len() as i32, &mut label, CENTER);
        }
    }

    fn draw_page(hwnd: Hwnd, dc: win::Hdc) {
        let Ok(client) = win::get_client_rect(hwnd) else { return; };
        let paint = page_paint(hwnd);
        let high_contrast = win::high_contrast_enabled();
        let (canvas, card, edge, swatch_edge) = if high_contrast {
            let background = win::system_color(5);
            let text = win::system_color(8);
            (background, background, text, text)
        } else {
            (CANVAS, CARD, EDGE, SWATCH_EDGE)
        };
        win::fill_color(dc, &client, canvas);
        for panel in &paint.panels {
            win::round_panel(dc, panel, paint.radius, card, edge);
        }
        // A swatch has no separate HWND or focus stop. It follows the live
        // edit, including paste, UIA and undo. Invalid input has no colour.
        let Some(controls) = paint.appearance else { return; };
        let colors = swatch_colors(paint);
        for (entry, color) in paint.swatches.into_iter().zip(colors) {
            if let (Some((_, rect)), Some(color)) = (entry, color) {
                win::round_panel(dc, &rect, paint.radius / 2, color, swatch_edge);
            }
        }
        let samples = color_samples(colors, checked(controls.change_background), checked(controls.transparent));
        let levels = example_levels(controls.levels.map(|edit| text(edit).ok()?.trim().parse().ok()));
        for ((entry, sample), level) in paint.swatches.into_iter().skip(1).zip(samples).zip(levels) {
            if let (Some((edit, rect)), Some(sample)) = (entry, sample) {
                draw_sample(dc, edit, rect, controls, sample, level, high_contrast);
            }
        }
    }

    fn draw_navigation(hwnd: Hwnd, dc: win::Hdc) {
        let Ok(client) = win::get_client_rect(hwnd) else { return; };
        let dpi = win::get_dpi_for_window(hwnd);
        let px = |n| win::scale_for_dpi(n, dpi);
        let mut page = client;
        // The native tab still owns hit testing, row wrapping and keyboard
        // navigation. Its display rectangle is occupied by a sibling STATIC.
        // SAFETY: all message buffers and the selected font remain live for
        // this synchronous paint. paint_client restores the DC afterwards.
        unsafe {
            SendMessageW(hwnd.as_raw(), 0x1328, 0, (&mut page as *mut Rect) as isize); // TCM_ADJUSTRECT
            let extra = (page.right - page.left - px(736)).max(0) / 2;
            ExcludeClipRect(dc, page.left + extra, page.top, page.right - extra, page.bottom);
            win::fill_color(dc, &client, CANVAS);
            let font = SendMessageW(hwnd.as_raw(), 0x0031, 0, 0); // WM_GETFONT
            if font != 0 {
                SelectObject(dc, font as win::Hfont);
            }
            SetBkMode(dc, 1); // TRANSPARENT
            let selected = win::tab_selected_index(hwnd).ok().flatten();
            let focused = GetFocus() == hwnd.as_raw();
            for index in 0..super::PAGES.len() {
                let mut area = Rect::default();
                let mut title = [0u16; 256];
                if SendMessageW(hwnd.as_raw(), TCM_GETITEMRECT, index, (&mut area as *mut Rect) as isize) == 0
                    || !win::tab_title(hwnd, index, &mut title)
                {
                    continue;
                }
                let active = Some(index as i32) == selected;
                if active {
                    win::round_panel(dc, &area, px(5), CARD, if focused { TEXT } else { EDGE });
                    let middle = (area.left + area.right) / 2;
                    let marker = Rect::new(middle - px(12), area.bottom - px(5), middle + px(12), area.bottom - px(2));
                    win::round_panel(dc, &marker, px(2), ACCENT, ACCENT);
                }
                SetTextColor(dc, if active { ACCENT } else { SECONDARY });
                let length = title.iter().position(|&c| c == 0).unwrap_or(title.len());
                // DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
                DrawTextW(dc, title.as_ptr(), length as i32, &mut area, 0x0825);
            }
        }
    }

    extern "system" fn navigation_proc(
        window: win::HwndRaw, message: u32, wparam: usize, lparam: isize, id: usize, _data: usize,
    ) -> isize {
        match message {
            WM_PAINT | WM_PRINTCLIENT | WM_ERASEBKGND if !win::high_contrast_enabled() => {
                if message == WM_ERASEBKGND { return 1; }
                return paint_client(Hwnd::from_raw(window), message, wparam, draw_navigation);
            }
            WM_NCDESTROY => {
                // SAFETY: the tab is still live during WM_NCDESTROY.
                unsafe { RemoveWindowSubclass(window, navigation_proc, id) };
            }
            _ => {}
        }
        // SAFETY: pass all native interactions through unchanged, including
        // accessibility and keyboard navigation. Refresh the focus outline.
        unsafe {
            let result = DefSubclassProc(window, message, wparam, lparam);
            if matches!(message, 0x0007 | 0x0008 | win::TCM_SETCURSEL) {
                InvalidateRect(window, ptr::null(), 0);
            }
            result
        }
    }

    pub(crate) fn style_navigation(tab: Hwnd) -> Result<(), String> {
        // SAFETY: this native tab is owned by the calling UI thread.
        if unsafe { SetWindowSubclass(tab.as_raw(), navigation_proc, 3, 0) } == 0 {
            return Err(format!("SetWindowSubclass (settings navigation): {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    extern "system" fn page_proc(
        window: win::HwndRaw, message: u32, wparam: usize, lparam: isize, id: usize, parent: usize,
    ) -> isize {
        let hwnd = Hwnd::from_raw(window);
        match message {
            WM_ERASEBKGND => return 1,
            WM_PAINT | WM_PRINTCLIENT => return paint_client(hwnd, message, wparam, draw_page),
            0x0135 | 0x0138 => { // WM_CTLCOLORBTN, WM_CTLCOLORSTATIC
                if win::high_contrast_enabled() {
                    return win::window_static_colors(wparam);
                }
                let secondary = page_paint(hwnd).hint == Some(Hwnd::from_raw(lparam as win::HwndRaw));
                return win::static_colors(wparam as win::Hdc, if secondary { SECONDARY } else { TEXT }, CARD);
            }
            WM_COMMAND if parent != 0 && page_paint(hwnd).diagnostic_click(wparam, lparam) => {
                let owner = Hwnd::from_raw(parent as win::HwndRaw);
                let _ = win::post_message(owner, super::DIAGNOSTIC_DRAFT_CHANGED, 0, 0);
            }
            WM_COMMAND => {
                let paint = page_paint(hwnd);
                let source = Hwnd::from_raw(lparam as win::HwndRaw);
                let changed_color = wparam >> 16 == EN_CHANGE
                    && paint.swatches.iter().flatten().any(|(edit, _)| *edit == source);
                let changed_mode = wparam >> 16 == 0 && paint.appearance.is_some_and(|controls| {
                    [controls.transparent, controls.change_background, controls.border, controls.rounded].contains(&source)
                });
                if changed_color || changed_mode {
                    // The text and normal background affect several samples.
                    refresh_color_hint(paint);
                    // SAFETY: USER32 copies the current page rectangle.
                    unsafe { InvalidateRect(window, &paint.panels[1], 0) };
                }
            }
            WM_NCDESTROY => {
                let _ = SURFACES.try_with(|surfaces| surfaces.borrow_mut().remove(&hwnd));
                // SAFETY: this is the live subclassed window during WM_NCDESTROY.
                unsafe { RemoveWindowSubclass(window, page_proc, id) };
            }
            _ => {}
        }
        // SAFETY: these are the parameters from the current subclass message.
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetLastError(code: u32);
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindowEnabled(hwnd: win::HwndRaw) -> i32;
        fn GetWindowLongW(hwnd: win::HwndRaw, index: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: win::HwndRaw, pid: *mut u32) -> u32;
        fn SetWindowTextW(hwnd: win::HwndRaw, text: *const u16) -> i32;
        fn NotifyWinEvent(event: u32, hwnd: win::HwndRaw, object: i32, child: i32);
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            text: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: win::HwndRaw,
            id: win::Hmenu,
            instance: win::Hinstance,
            parameter: *mut std::ffi::c_void,
        ) -> win::HwndRaw;
        fn SendMessageW(hwnd: win::HwndRaw, message: u32, wparam: usize, lparam: isize) -> isize;
        fn GetWindowTextLengthW(hwnd: win::HwndRaw) -> i32;
        fn GetWindowTextW(hwnd: win::HwndRaw, buffer: *mut u16, count: i32) -> i32;
    }

    pub fn init_hotkey_class() -> Result<(), String> {
        let controls = win::InitCommonControlsEx {
            dw_size: size_of::<win::InitCommonControlsEx>() as u32,
            dw_icc: ICC_HOTKEY_CLASS,
        };
        // SAFETY: the documented struct lives through the synchronous call.
        if unsafe { InitCommonControlsEx(&controls) } == 0 {
            return Err(format!("InitCommonControlsEx (hotkey): {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    pub fn combo_field_height(hwnd: Hwnd, height: i32) {
        // SAFETY: the live combo HWND and integer arguments are used synchronously.
        unsafe { SendMessageW(hwnd.as_raw(), CB_SETITEMHEIGHT, usize::MAX, (height - 6).max(1) as isize) };
    }

    pub fn create_page(parent: Hwnd) -> Result<Hwnd, String> {
        let page = create(parent, 0, "STATIC", "", WS_CLIPCHILDREN, WS_EX_CONTROLPARENT)?;
        // SAFETY: the page and its subclass run on this UI thread. RefData
        // stores the owning HWND by value for the lifetime of the child.
        if unsafe { SetWindowSubclass(page.as_raw(), page_proc, 1, parent.as_raw() as usize) } == 0 {
            return Err(format!("SetWindowSubclass (settings page): {}", io::Error::last_os_error()));
        }
        Ok(page)
    }

    pub fn create_check(parent: Hwnd, id: u32, label: &str) -> Result<Hwnd, String> {
        create(parent, id, "BUTTON", label, win::WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX | BS_MULTILINE, 0)
    }

    pub fn create_label(parent: Hwnd, label: &str) -> Result<Hwnd, String> {
        create(parent, 0, "STATIC", label, win::WS_VISIBLE | SS_CENTERIMAGE, 0)
    }

    pub fn create_hint(parent: Hwnd) -> Result<Hwnd, String> {
        create(parent, 0, "STATIC", "", win::WS_VISIBLE, 0)
    }

    pub fn set_font_example(edit: Hwnd) {
        // EM_SETCUEBANNER never changes the edit's value. This is the tray
        // font used when no custom font is present in the profile.
        let example: Vec<_> = "Lucida Console;8;400".encode_utf16().chain([0]).collect();
        // SAFETY: the edit copies the UTF-16 cue during this call.
        unsafe { SendMessageW(edit.as_raw(), 0x1501, 0, example.as_ptr() as isize) };
    }

    pub fn edit_margins(hwnd: Hwnd, margin: i32) {
        let both = (margin << 16) | margin;
        // SAFETY: EM_SETMARGINS, EC_LEFTMARGIN | EC_RIGHTMARGIN, packed pixels.
        unsafe { SendMessageW(hwnd.as_raw(), 0x00d3, 3, both as isize) };
    }

    pub fn reveal_path_name(edit: Hwnd) {
        // The control is created at 0 × 0. Scrolling it then leaves just the
        // extension at the left edge even after the first real layout.
        if !win::is_window_visible(edit) || win::focused_window() == edit { return; }
        let Ok(client) = win::get_client_rect(edit) else { return; };
        if client.right <= client.left || client.bottom <= client.top { return; }
        let selection = send_scalar(edit, 0x00b0, 0); // EM_GETSEL
        if selection < 0 || selection & 0xFFFF != selection >> 16 { return; }
        let Ok(path) = text(edit) else { return; };
        let (file, end) = super::diagnostic_path_offsets(&path);
        let reveal = |at: usize| {
            // SAFETY: EM_SETSEL takes scalar UTF-16 positions in our live
            // read-only EDIT. No text, keyboard focus or clipboard changes.
            unsafe { SendMessageW(edit.as_raw(), 0x00b1, at, at as isize) };
            send_scalar(edit, 0x00b7, 0); // EM_SCROLLCARET
        };
        // Reset the viewport after each resize. Prefer the whole suffix, but
        // preserve the filename's beginning if it cannot fit on one line.
        reveal(0);
        reveal(end);
        let position = send_scalar(edit, 0x00d6, file); // EM_POSFROMCHAR
        if super::filename_clipped(position, client) { reveal(file); }
    }

    pub fn check_margin(hwnd: Hwnd, margin: i32) {
        let bounds = Rect::new(margin, 0, 0, 0);
        // SAFETY: BCM_SETTEXTMARGIN copies the RECT synchronously. A theme
        // that ignores margins still retains its native glyph and caption.
        unsafe { SendMessageW(hwnd.as_raw(), 0x1604, 0, (&bounds as *const Rect) as isize) };
    }

    pub fn create_input(parent: Hwnd, id: u32, kind: Kind) -> Result<Hwnd, String> {
        let (class, style, ex_style) = match kind {
            Kind::Value => ("EDIT", ES_AUTOHSCROLL, WS_EX_CLIENTEDGE),
            Kind::ReadOnlyPath => ("EDIT", ES_AUTOHSCROLL | ES_READONLY, WS_EX_CLIENTEDGE),
            Kind::Language => ("COMBOBOX", CBS_DROPDOWN | CBS_HASSTRINGS | WS_VSCROLL, 0),
            Kind::Action => ("COMBOBOX", CBS_DROPDOWNLIST | CBS_HASSTRINGS | WS_VSCROLL, 0),
            Kind::Hotkey => ("msctls_hotkey32", 0, WS_EX_CLIENTEDGE),
            Kind::Check => unreachable!("a checkbox is created with its label"),
        };
        let hwnd = create(parent, id, class, "", win::WS_VISIBLE | WS_TABSTOP | style, ex_style)?;
        let control_type = match kind {
            Kind::Language | Kind::Action => UIA_COMBO,
            Kind::Value | Kind::ReadOnlyPath => UIA_EDIT,
            Kind::Hotkey | Kind::Check => UIA_CUSTOM,
        };
        // SAFETY: the control and its subclass live on the settings UI thread.
        if unsafe { SetWindowSubclass(hwnd.as_raw(), control_proc, 2, control_type) } == 0 {
            return Err(format!("SetWindowSubclass (accessible name): {}", io::Error::last_os_error()));
        }
        Ok(hwnd)
    }

    fn create(parent: Hwnd, id: u32, class: &str, text: &str, style: u32, ex_style: u32) -> Result<Hwnd, String> {
        let class_wide: Vec<_> = class.encode_utf16().chain([0]).collect();
        let text_wide: Vec<_> = text.encode_utf16().chain([0]).collect();
        let module = win::module_handle().map_err(|error| error.to_string())?;
        // SAFETY: the NUL-terminated strings live through the synchronous API;
        // `id` occupies the integer child-ID form of HMENU. No pointer is retained.
        let raw = unsafe {
            CreateWindowExW(
                ex_style, class_wide.as_ptr(), text_wide.as_ptr(), style | win::WS_CHILD,
                0, 0, 0, 0, parent.as_raw(), id as usize as win::Hmenu, module, ptr::null_mut(),
            )
        };
        if raw.is_null() {
            return Err(format!("CreateWindowExW ({class}): {}", io::Error::last_os_error()));
        }
        Ok(Hwnd::from_raw(raw))
    }

    pub fn text(hwnd: Hwnd) -> Result<String, String> {
        // SAFETY: USER32 queries the same-process control synchronously. The
        // buffer reports its writable capacity including NUL even if the
        // user types more characters between these two calls.
        let length = unsafe {
            SetLastError(0);
            GetWindowTextLengthW(hwnd.as_raw())
        };
        if length == 0 && let Some(code) = io::Error::last_os_error().raw_os_error().filter(|&code| code != 0) {
            return Err(format!("GetWindowTextLengthW failed ({code})."));
        }
        let count = length.checked_add(1).ok_or("Settings value is too long.")?;
        let mut buffer = vec![0; count as usize];
        let read = unsafe {
            SetLastError(0);
            GetWindowTextW(hwnd.as_raw(), buffer.as_mut_ptr(), count)
        };
        if read == 0 && let Some(code) = io::Error::last_os_error().raw_os_error().filter(|&code| code != 0) {
            return Err(format!("GetWindowTextW failed ({code})."));
        }
        String::from_utf16(&buffer[..read as usize]).map_err(|_| "Invalid UTF-16 in settings.".to_owned())
    }

    pub fn checked(hwnd: Hwnd) -> bool {
        send_scalar(hwnd, BM_GETCHECK, 0) == 1
    }

    pub fn set_checked(hwnd: Hwnd, checked: bool) {
        send_scalar(hwnd, BM_SETCHECK, usize::from(checked));
    }

    pub fn combo_reset(hwnd: Hwnd) {
        send_scalar(hwnd, CB_RESETCONTENT, 0);
    }

    pub fn combo_add(hwnd: Hwnd, text: &str) -> Result<(), String> {
        let text: Vec<_> = text.encode_utf16().chain([0]).collect();
        // SAFETY: the combo uses CBS_HASSTRINGS and copies the live UTF-16 string
        // synchronously, so it does not retain the pointer.
        if unsafe { SendMessageW(hwnd.as_raw(), CB_ADDSTRING, 0, text.as_ptr() as isize) } < 0 {
            return Err("Could not add a settings list entry.".to_owned());
        }
        Ok(())
    }

    pub fn combo_selected(hwnd: Hwnd) -> Option<usize> {
        usize::try_from(send_scalar(hwnd, CB_GETCURSEL, 0)).ok()
    }

    pub fn combo_find(hwnd: Hwnd, name: &str) -> Option<usize> {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        // SAFETY: name is a live NUL-terminated string; -1 starts the documented
        // synchronous search at the beginning of the combo box.
        let index = unsafe { SendMessageW(hwnd.as_raw(), CB_FINDSTRINGEXACT, usize::MAX, name.as_ptr() as isize) };
        usize::try_from(index).ok()
    }

    pub fn combo_item_text(hwnd: Hwnd, index: usize) -> Result<String, String> {
        let error = || "Could not read the selected settings list entry.".to_owned();
        let length = usize::try_from(send_scalar(hwnd, CB_GETLBTEXTLEN, index)).map_err(|_| error())?;
        let mut buffer = vec![0; length + 1];
        // SAFETY: the owning UI thread makes a synchronous copy of the specific
        // item, and the buffer has space for its queried length and NUL.
        let copied = unsafe { SendMessageW(hwnd.as_raw(), CB_GETLBTEXT, index, buffer.as_mut_ptr() as isize) };
        let copied = usize::try_from(copied).map_err(|_| error())?;
        let text = buffer.get(..copied).ok_or_else(error)?;
        String::from_utf16(text).map_err(|_| error())
    }

    pub fn combo_select(hwnd: Hwnd, index: usize) {
        send_scalar(hwnd, CB_SETCURSEL, index);
    }

    pub fn hotkey(hwnd: Hwnd) -> u16 {
        send_scalar(hwnd, HKM_GETHOTKEY, 0) as u16
    }

    pub fn set_hotkey(hwnd: Hwnd, hotkey: u16) {
        send_scalar(hwnd, HKM_SETHOTKEY, usize::from(hotkey));
    }

    fn send_scalar(hwnd: Hwnd, message: u32, wparam: usize) -> isize {
        // SAFETY: every caller provides a documented scalar-only control message.
        unsafe { SendMessageW(hwnd.as_raw(), message, wparam, 0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_leave_the_native_field_sequence_and_color_slots_intact() {
        let fields = PAGES.iter().flat_map(|page| page.iter().flat_map(|row| row.iter())).collect::<Vec<_>>();
        assert_eq!(fields.len(), 38);
        for (id, field) in [
            (2300, Field::AlwaysOnTop), (2303, Field::Language), (2304, Field::Region(mask::WORKING_SET)),
            (2313, Field::AutoThreshold), (2315, Field::AutoInterval), (2317, Field::Hotkey),
            (2318, Field::Transparency), (2327, Field::Font), (2328, Field::WarningLevel),
            (2334, Field::AllowFreeze), (2335, Field::LogResults),
            (DIAGNOSTIC_CHECK_ID, Field::DiagnosticLogging), (2337, Field::DiagnosticPath),
        ] {
            assert!(fields[id - 2300].field == field, "field changed for ID {id}");
        }
        let colors = fields.iter().enumerate()
            .filter_map(|(i, description)| description.swatch_index().map(|slot| (2300 + i, slot)))
            .collect::<Vec<_>>();
        assert_eq!(colors, [(2323, 0), (2324, 1), (2325, 2), (2326, 3)]);
        for (index, groups) in GROUPS.iter().enumerate() {
            assert_eq!(groups[0].0, 0);
            assert!(groups.len() <= PagePaint::default().panels.len());
            assert!(groups.windows(2).all(|pair| pair[0].0 < pair[1].0));
            assert!(groups.iter().all(|&(first, _)| first < PAGES[index].len()));
        }
    }

    #[test]
    fn only_a_click_from_the_registered_diagnostic_checkbox_notifies_the_owner() {
        let id = DIAGNOSTIC_CHECK_ID;
        let page = PagePaint { diagnostic_check: Some(Hwnd::from_raw(17usize as win::HwndRaw)), ..Default::default() };
        assert!(page.diagnostic_click(id, 17));
        assert!(!page.diagnostic_click(id | (0x0300 << 16), 17));
        assert!(!page.diagnostic_click(id + 1, 17));
        assert!(!page.diagnostic_click(id, 0));
        assert!(!page.diagnostic_click(id, 18));
        assert!(!PagePaint::default().diagnostic_click(id, 17));
    }

    #[test]
    fn grid_fits_compact_and_full_pages_across_dpis() {
        for dpi in [96, 120, 144, 168, 192, 240, 288] {
            let px = |value| win::scale_for_dpi(value, dpi);
            for (width, height) in [(504, 218), (516, 256), (588, 300), (588, 335), (736, 520)] {
                for index in 0..PAGES.len() {
                    let g = Grid::for_page(index, px(width), px(height), dpi);
                    let groups = GROUPS[index].len() as i32;
                    let bottom = g.top + (groups - 1) * g.gap + groups * (2 * g.pad + g.heading)
                        + PAGES[index].len() as i32 * g.row + g.hint;
                    assert!(bottom <= px(height));
                    assert!(g.row >= px(23));
                    assert!(g.field >= g.split && g.split - g.left >= px(224));
                    assert!(g.field + px(124) + px(10) + px(20) <= g.right);
                    if index == 1 && width < 564 {
                        assert!(g.right - g.split >= px(252), "priority-zero region needs a wider column");
                    }
                    if index == 2 {
                        let field = Grid::color_field_width(g.right - g.field, dpi);
                        let sample_end = g.field + field + px(10) + px(20) + px(5) + px(32);
                        assert!(field >= px(100));
                        assert!(g.right - sample_end >= px(50));
                        if g.heading == 0 {
                            assert!(g.right - g.field - px(158) >= px(67));
                        }
                    }
                    if height >= 300 {
                        assert!(g.heading >= px(22));
                    }
                }
            }
        }
    }

    #[test]
    fn numeric_units_move_only_when_the_catalog_uses_a_trailing_unit() {
        assert_eq!(split_unit("Очистка при заполнении: (%)", false), ("Очистка при заполнении", "%"));
        assert_eq!(split_unit("Clean every: (min.)", true), ("Clean every", "min."));
        assert_eq!(split_unit("每隔指定时间清理（分钟）", true), ("每隔指定时间清理", "分钟"));
        assert_eq!(split_unit("تنظيف عندما تكون أكبر من: (٪)", false), ("تنظيف عندما تكون أكبر من", "٪"));
        for caption in ["Her (dk.) temizle", "(%) :נקה כאשר מלא", "custom", "(%)", "missing ("] {
            assert_eq!(split_unit(caption, true), (caption, ""));
            assert_eq!(split_unit(caption, false), (caption, ""));
        }
        let threshold = PAGES[1][4][0];
        assert_eq!(threshold.caption(&Labels::english()), "Clean at or above");
        assert_eq!(threshold.text(&Labels::english()), "Clean at or above: (%)");
        let catalog = crate::g2_locale::LocaleCatalog::parse(
            "[Русский]\n051=Очистка при заполнении: (%)\n[Română]\n051=Custom rule: (%)\n"
        );
        let ru = catalog.select(Some("ru"));
        assert_eq!(threshold.caption(&ru), "Очистка при загрузке от");
        assert_eq!(threshold.text(&ru), "Очистка при загрузке от: (%)");
        assert_eq!(threshold.caption(&catalog.select(Some("ro"))), "Custom rule");
    }

    #[test]
    fn shipped_threshold_edits_and_menus_agree_at_equality() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/memreduct.lng");
        let catalog = crate::g2_locale::LocaleCatalog::load(&path).unwrap();
        let threshold = PAGES[1][4][0];
        let mut adjusted = 0;
        for name in catalog.language_names().chain(std::iter::once(ENGLISH)) {
            let labels = catalog.select(Some(name));
            let original = labels.text(ids::IDS_AUTOREDUCTENABLE_CHK);
            let translated = threshold.text(&labels);
            if translated == original { continue; }
            assert_eq!(threshold.caption(&labels), labels.threshold_label(ids::IDS_TRAY_POPUP_2), "{name}");
            assert_eq!(split_unit(&translated, false).1, if name == "العربية" { "٪" } else { "%" });
            adjusted += 1;
        }
        assert_eq!(adjusted, 25);
        let custom = crate::g2_locale::LocaleCatalog::parse("[العربية]\n015=My menu\n051=My label: (%)\n");
        let labels = custom.select(Some("العربية"));
        assert_eq!(labels.threshold_label(ids::IDS_TRAY_POPUP_2), "My menu");
        assert_eq!(threshold.caption(&labels), "My label");
    }

    #[test]
    fn manual_prompt_and_notification_labels_describe_separate_options() {
        let confirm = check(Field::Confirm, ids::IDS_REDUCTCONFIRMATION_CHK);
        let result = check(Field::NotificationResult, ids::IDS_SHOW_CLEAN_RESULT_CHK);
        let catalog = crate::g2_locale::LocaleCatalog::parse(
            "[Русский]\n041=Требовать подтверждение запуска очистки\n071=Показывать результат очистки памяти\n"
        );
        for (labels, prompt, notification) in [
            (Labels::english(), "Confirm manual cleanup in Mem Reduct", "Show a notification after cleanup"),
            (catalog.select(Some("ru")), "Подтверждать ручную очистку в Mem Reduct",
                "Показывать уведомление о результате очистки"),
        ] {
            for (field, expected) in [(confirm, prompt), (result, notification)] {
                assert_eq!(field.caption(&labels), expected);
                assert_eq!(field.text(&labels), expected);
            }
        }
        let custom = crate::g2_locale::LocaleCatalog::parse("[Русский]\n041=Мой запрос\n071=Мой результат\n")
            .select(Some("ru"));
        assert_eq!(confirm.caption(&custom), "Мой запрос");
        assert_eq!(result.caption(&custom), "Мой результат");
    }

    #[test]
    fn shipped_clarifications_respect_custom_wording() {
        let catalog = crate::g2_locale::LocaleCatalog::parse(
            "[Русский]\n037=Оповещения\n053=Моя клавиша\n089=Мои параметры автоочистки\n"
        );
        let labels = catalog.select(Some("Русский"));
        assert_eq!(group_title(3, ids::IDS_TITLE_9, &labels), "Оповещения");
        assert_eq!(PAGES[1][6][0].caption(&labels), "Моя клавиша");
        assert_eq!(PAGES[4][0][0].caption(&labels), "Мои параметры автоочистки");
        let english = Labels::english();
        assert_eq!(PAGES[4][0][0].caption(&english), "Allow automatic cleanup of standby and modified pages");
        assert_eq!(PAGES[4][1][0].caption(&english), "Save results to the cleanup log");
        assert_eq!(PAGES[3][2][0].caption(&english), PAGES[3][2][0].text(&english));
        assert_eq!(PAGES[3][2][0].caption(&english), "Left click");
    }

    #[test]
    fn tray_labels_and_color_names_match_visible_controls_and_keep_custom_catalogs() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/memreduct.lng");
        let catalog = crate::g2_locale::LocaleCatalog::load(&path).unwrap();
        let english = Labels::english();
        let russian = catalog.select(Some("ru"));
        for (labels, title, levels, colors) in [
            (&english, "When the tray icon changes color", ["Warning at or above", "Critical at or above"],
                ["Warning color", "Critical color"]),
            (&russian, "Когда значок меняет цвет", ["Предупреждение от", "Критический уровень от"],
                ["Цвет предупреждения", "Цвет критического уровня"]),
        ] {
            assert_eq!(group_title(3, ids::IDS_TITLE_7, labels), title);
            for i in 0..2 {
                let level = PAGES[3][i][0];
                let color = PAGES[2][5 + i][0];
                assert_eq!(level.caption(labels), levels[i]);
                assert_eq!(level.text(labels), format!("{}: (%)", levels[i]));
                assert_eq!(color.caption(labels), colors[i]);
                assert_eq!(color.text(labels), format!("{} (#RRGGBB)", colors[i]));
            }
        }
        let custom = crate::g2_locale::LocaleCatalog::parse(
            "[Русский]\n035=Моя индикация\n062=Сигнал\n065=Особый порог: (%)\n"
        ).select(Some("ru"));
        assert_eq!(group_title(3, ids::IDS_TITLE_7, &custom), "Моя индикация");
        assert_eq!(PAGES[2][5][0].caption(&custom), "Сигнал");
        assert_eq!(PAGES[3][1][0].caption(&custom), "Особый порог");
    }

    #[test]
    fn diagnostic_controls_have_localized_names_and_a_read_only_path() {
        let catalog = crate::g2_locale::LocaleCatalog::parse(
            "[Русский]\n090=Результаты очистки\n[Deutsch]\n090=Bereinigung\n"
        );
        let checkbox = PAGES[4][2][0];
        let path = PAGES[4][3][0];
        assert!(matches!(checkbox.kind, Kind::Check));
        assert!(matches!(path.kind, Kind::ReadOnlyPath));
        let russian = catalog.select(Some("ru"));
        assert_eq!(group_title(4, 0, &russian), "Журналы");
        assert_eq!(PAGES[4][1][0].caption(&russian), "Результаты очистки");
        assert_eq!(checkbox.caption(&russian), "Вести подробный журнал диагностики (до 1 МиБ)");
        assert_eq!(path.text(&russian), "Путь к журналу диагностики");
        for language in [ENGLISH, "Deutsch", "unknown"] {
            let labels = catalog.select(Some(language));
            assert_eq!(group_title(4, 0, &labels), "Logs");
            assert_eq!(checkbox.caption(&labels), "Record detailed diagnostics (up to 1 MiB)");
            assert_eq!(path.text(&labels), "Diagnostic log path");
        }
    }

    #[test]
    fn diagnostic_path_reveal_uses_filename_and_end_in_native_utf16_offsets() {
        let client = Rect::new(0, 0, 540, 30);
        let packed = |x: i16| (7 << 16) | (isize::from(x) & 0xFFFF);
        assert!(filename_clipped(packed(-212), client));
        assert!(!filename_clipped(packed(0), client));
        assert!(!filename_clipped(packed(320), client));
        assert!(filename_clipped(packed(540), client));
        let file = "memreduct.diagnostics.v2.jsonl";
        for directory in ["", "C:\\", "\\\\server\\share\\", "C:\\📁\\Журналы\\", "C:/مستندات/سجل/"] {
            let path = format!("{directory}{file}");
            let (start, end) = diagnostic_path_offsets(&path);
            let units: Vec<_> = path.encode_utf16().collect();
            assert_eq!(String::from_utf16(&units[..start]).unwrap(), directory);
            assert_eq!(String::from_utf16(&units[start..end]).unwrap(), file);
            assert_eq!(end, units.len());
        }
    }

    #[test]
    fn navigation_and_headings_use_the_selected_catalog() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bin/memreduct.lng");
        let catalog = crate::g2_locale::LocaleCatalog::load(&path).unwrap();
        assert_eq!(catalog.language_count(), 30);
        for language in catalog.language_names().chain([ENGLISH]) {
            let labels = catalog.select(Some(language));
            for (page, title) in page_titles(&labels).into_iter().enumerate() {
                assert!(!title.is_empty() && title.encode_utf16().count() < 256);
                for &(_, id) in GROUPS[page] {
                    let heading = group_title(page, id, &labels);
                    assert!(!heading.is_empty());
                    if id != 0 && !matches!(language, ENGLISH | "Русский") {
                        assert!(heading.starts_with(labels.text(id)));
                    }
                }
            }
        }
    }

    #[test]
    fn changing_regions_preserves_unknown_mask_bits_and_default_alias() {
        assert_eq!(edited_mask(0x100, mask::DEFAULT).unwrap(), 0x100);
        assert_eq!(edited_mask(0x100, mask::WORKING_SET).unwrap(), 0x101);
        assert!(edited_mask(mask::DEFAULT, 0).is_err());
    }

    #[test]
    fn tray_samples_match_effective_icon_colors_and_report_unknown_backdrops() {
        use crate::g2_icon::{IconKey, IconSettings};
        for change in [false, true] {
            for transparent in [false, true] {
                let settings = IconSettings {
                    tray_use_transparency: transparent, tray_change_bg: change, ..Default::default()
                };
                let colors = [settings.text_color, settings.bg_color, settings.warning_color, settings.danger_color];
                let samples = color_samples(colors.map(Some), change, transparent);
                for (value, sample) in [30, 70, 90].into_iter().zip(samples) {
                    let paint = IconKey::from_settings(&settings, Some(value)).paint_spec();
                    assert_eq!(sample.is_none(), paint.transparent);
                    if let Some(sample) = sample {
                        assert_eq!((sample.text, sample.background), (paint.text_color, paint.bg_color));
                    }
                }
                if change && !transparent {
                    assert!(samples[0].unwrap().contrast >= 4.5);
                    assert!(samples[1].unwrap().contrast < 3.0);
                    assert_eq!(contrast_hint(&samples, true, true), "#RRGGBB · Низкий контраст");
                    assert_eq!(contrast_hint(&samples, false, true), "#RRGGBB · Low contrast");
                    assert_eq!(contrast_hint(&samples, false, false), "#RRGGBB");
                }
            }
        }
        let draft = color_samples([Some(0), Some(0xFFFFFF), None, Some(0xFFFFFF)], true, false);
        assert!(draft[1].is_none());
        assert_eq!(draft[2].unwrap().contrast, 21.0);
        assert_eq!(contrast_hint(&draft, false, true), "#RRGGBB");
        assert_eq!(contrast_hint(&[draft[0]; 3], false, true), "#RRGGBB · Contrast ≥ 4.5:1");
        assert_eq!(contrast_hint(&[None; 3], true, true), "#RRGGBB");
    }

    #[test]
    fn tray_examples_respect_real_boundaries_even_when_one_state_is_unreachable() {
        assert_eq!(example_levels([Some(70), Some(90)]), [Some(50), Some(70), Some(90)]);
        assert_eq!(example_levels([Some(1), Some(100)]), [Some(0), Some(1), Some(100)]);
        assert_eq!(example_levels([Some(90), Some(90)]), [Some(50), None, Some(90)]);
        assert_eq!(example_levels([Some(90), Some(20)]), [Some(19), None, Some(20)]);
        assert_eq!(example_levels([Some(0), Some(0)]), [None, None, Some(0)]);
        assert_eq!(example_levels([Some(101), Some(100)]), [None; 3]);
        assert_eq!(example_levels([None, Some(100)]), [None; 3]);
        let pair = ColorSample { text: 0, background: 0, contrast: 4.499 };
        assert_eq!(pair.ratio_text(true), "! <4,5:1");
        assert_eq!(ColorSample { contrast: 4.5, ..pair }.ratio_text(false), "4.5:1");
    }

    #[test]
    fn contrast_repair_is_idempotent_and_preserves_every_unaffected_color() {
        use crate::g2_icon::{TRAY_COLOR_TEXT, TRAY_COLOR_BG, TRAY_COLOR_WARNING, TRAY_COLOR_DANGER};
        let defaults = [TRAY_COLOR_TEXT, TRAY_COLOR_BG, TRAY_COLOR_WARNING, TRAY_COLOR_DANGER];
        let improved = improve_colors(defaults, true, false);
        assert_eq!(&improved[..2], &defaults[..2]);
        assert_ne!(improved[2], defaults[2]);
        assert_ne!(improved[3], defaults[3]);
        for change in [false, true] {
            for transparent in [false, true] {
                for colors in [
                    defaults, [0; 4], [0x00FF_FFFF; 4], [0x0076_7676; 4], [0x0077_7777; 4],
                    [0, 0x00FF_FFFF, 0, 0x00FF_FFFF], [0x0024_1CEC, 0x00FF_8080, 0, 0x0078_7063],
                ] {
                    let adjusted = improve_colors(colors, change, transparent);
                    assert_eq!(improve_colors(adjusted, change, transparent), adjusted);
                    let shared = if change { 0 } else { 1 };
                    assert_eq!(adjusted[shared], colors[shared]);
                    let samples = |c: [u32; 4]| color_samples(c.map(Some), change, transparent);
                    for (i, sample) in [1 - shared, 2, 3].into_iter().zip(samples(colors)) {
                        assert_eq!(adjusted[i] != colors[i], sample.is_some_and(|p| p.contrast < MIN_ICON_CONTRAST));
                    }
                    for pair in samples(adjusted).into_iter().flatten() {
                        assert!(pair.contrast >= MIN_ICON_CONTRAST);
                    }
                }
            }
        }
    }

    #[test]
    fn colors_round_trip_between_ui_rgb_and_windows_colorref() {
        assert_eq!(rgb_text(0x0024_1CEC), "#EC1C24");
        assert_eq!(parse_rgb("#ec1c24"), Some(0x0024_1CEC));
        for invalid in ["", "#+abcde", "#é1234", "#12345678", "123456"] {
            assert_eq!(parse_rgb(invalid), None);
        }
    }

    #[test]
    fn hotkey_encoding_checks_key_and_modifier_bits() {
        assert!(valid_hotkey(crate::g2_locale::DEFAULT_HOTKEY_CLEAN));
        assert!(valid_hotkey(0x086F));
        for invalid in [0, 0x027B, 0x1270, 0x0211] {
            assert!(!valid_hotkey(invalid));
        }
    }

    #[test]
    fn confirmation_and_notification_switches_round_trip_independently() {
        let mut current = G2Settings::default();
        for (key, value) in [
            ("IsShowReductConfirmation", "1"),
            ("BalloonCleanResults", "1"),
            ("IsShowReductConfirmation", "0"),
            ("BalloonCleanResults", "0"),
        ] {
            let mut next = current.clone();
            next.apply_pairs([(key, value)]);
            let updates = changes(&current, &next);
            assert_eq!(updates, [(key, value.to_owned())]);
            current.apply_pairs(updates);
            assert_eq!(current, next);
        }
        assert_eq!(current, G2Settings::default());
    }

    #[test]
    fn changing_diagnostics_only_writes_its_own_flag_and_round_trips() {
        for legacy_value in ["0", "1"] {
            let before = G2Settings::from_pairs([("LogCleanResults", legacy_value)]);
            assert!(changes(&before, &before).is_empty());
            let enabled = G2Settings { diagnostic_logging: true, ..before.clone() };
            let mut restored = before.clone();
            for (target, value) in [(&enabled, "1"), (&before, "0")] {
                let updates = changes(&restored, target);
                assert_eq!(updates, [("DiagnosticLogging", value.to_owned())]);
                restored.apply_pairs(updates);
                assert_eq!(&restored, target);
            }
        }
    }

    #[test]
    fn updates_round_trip_and_leave_unedited_fields_alone() {
        let before = G2Settings::from_pairs([("ReductMask2", "0x101"), ("CheckUpdatesPeriod", "12")]);
        let mut after = before.clone();
        after.apply_pairs([
            (KEY_REDUCT_MASK2, "257"),
            (KEY_ALLOW_STANDBY_LIST_CLEANUP, "1"),
            ("Language", "Deutsch"),
            ("HotkeyCleanEnable", "true"),
            ("HotkeyClean", "0x374"),
            ("AutoreductIntervalValue", "55"),
            ("TrayActionDc", "2"),
            ("TrayFont", "Consolas;9;700"),
            ("TrayColorWarning", "0x606012"),
        ]);
        let values = changes(&before, &after);
        assert_eq!(values.len(), 8);
        assert_eq!(after.reduct_mask, 0x101);
        assert_eq!(after.check_updates_period, 12);
        let mut restored = before.clone();
        restored.apply_pairs(values);
        assert_eq!(restored, after);
        assert!(changes(&after, &restored).is_empty());
        assert_eq!(after.tray_font.unwrap().to_icon_font(144).height, -18);
    }
}
