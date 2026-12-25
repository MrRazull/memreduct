//! Native controls for the five settings pages. The host owns the settings
//! window and the Apply transaction. Every HWND here belongs to that window.

use crate::config::{KEY_ALLOW_STANDBY_LIST_CLEANUP, KEY_REDUCT_MASK2};
use crate::g2_locale::{ENGLISH, G2Settings, LANGUAGE_ALIASES, Labels, PreviewText, TrayAction, TrayFont, ids};
use crate::g2_win_gui::{self as win, Font, Hwnd};
use crate::mask;
use std::marker::PhantomData;
use std::rc::Rc;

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
}

#[derive(Clone, Copy)]
enum Kind {
    Check,
    Value,
    Language,
    Action,
    Hotkey,
}

#[derive(Clone, Copy)]
struct Description {
    field: Field,
    kind: Kind,
    label: u16,
}

impl Description {
    fn text(self, labels: &Labels) -> String {
        let text = labels.text(self.label);
        match self.field {
            Field::TextColor | Field::BackgroundColor | Field::WarningColor | Field::DangerColor => {
                format!("{text} (#RRGGBB)")
            }
            Field::Font => format!("{text} name; pt; weight"),
            _ => text.to_owned(),
        }
    }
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
    ],
];

const ACTIONS: [TrayAction; 3] = [TrayAction::ShowHide, TrayAction::Clean, TrayAction::TaskManager];
const DEFAULT_LANGUAGE: &str = "Default (English)";

struct Control {
    description: Description,
    hwnd: Hwnd,
    label: Option<Hwnd>,
}

struct Page {
    hwnd: Hwnd,
    headings: Option<[Hwnd; 2]>,
    rows: Vec<Vec<Control>>,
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
            for (row_index, row) in rows.iter().enumerate() {
                if page_index == 1 && matches!(row_index, 0 | 4) {
                    headings.push(native::create_label(page, "")?);
                }
                let mut columns = Vec::with_capacity(row.len());
                for &description in *row {
                    let text = description.text(labels);
                    let (hwnd, label) = match description.kind {
                        Kind::Check => (native::create_check(page, next_id, &text)?, None),
                        kind => {
                            let label = if description.label == 0 {
                                None
                            } else {
                                Some(native::create_label(page, &text)?)
                            };
                            let hwnd = native::create_input(page, next_id, kind)?;
                            (hwnd, label)
                        }
                    };
                    next_id += 1;
                    columns.push(Control { description, hwnd, label });
                }
                controls.push(columns);
            }
            pages.push(Page { hwnd: page, headings: headings.try_into().ok(), rows: controls });
        }
        let mut controls = Self { pages, labels: labels.clone(), heading_font: None, _ui_thread: PhantomData };
        controls.set_languages(LANGUAGE_ALIASES.iter().map(|alias| alias.native))?;
        controls.set_labels(labels)?;
        controls.set_page(0);
        Ok(controls)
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
        for [areas, rules] in self.pages.iter().filter_map(|page| page.headings) {
            win::set_window_text(areas, PreviewText::MemoryAreas.get(labels)).map_err(|error| error.to_string())?;
            win::set_window_text(rules, PreviewText::CleanupRules.get(labels)).map_err(|error| error.to_string())?;
        }
        for page in &self.pages {
            for row in &page.rows {
                for (index, control) in row.iter().enumerate() {
                    let description = control.description;
                    if let Some(label) = control.label {
                        win::set_window_text(label, &description.text(labels))
                            .map_err(|error| error.to_string())?;
                    }
                    if matches!(description.kind, Kind::Check) {
                        win::set_window_text(control.hwnd, &description.text(labels))
                            .map_err(|error| error.to_string())?;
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
        let heading = Font::create("Segoe UI", -win::scale_for_dpi(14, dpi), 600, false).ok();
        for hwnd in self.pages.iter().filter_map(|page| page.headings).flatten() {
            win::set_control_font(hwnd, heading.as_ref().unwrap_or(font));
        }
        for control in self.controls() {
            win::set_control_font(control.hwnd, font);
            if let Some(label) = control.label {
                win::set_control_font(label, font);
            }
        }
        self.heading_font = heading;
    }

    pub fn set_rtl(&self, rtl: bool) {
        for page in &self.pages {
            win::set_rtl_layout(page.hwnd, rtl);
            for heading in page.headings.into_iter().flatten() {
                win::set_rtl_layout(heading, rtl);
            }
        }
        for control in self.controls() {
            win::set_rtl_layout(control.hwnd, rtl);
            if let Some(label) = control.label {
                win::set_rtl_layout(label, rtl);
            }
        }
    }

    pub fn layout(&self, x: i32, y: i32, width: i32, height: i32, dpi: u32) -> Result<(), String> {
        let gap = win::scale_for_dpi(12, dpi);
        let compact = height < win::scale_for_dpi(250, dpi);
        let show_headings = height >= win::scale_for_dpi(195, dpi);
        let offset = win::scale_for_dpi(if compact { 7 } else { 15 }, dpi);
        let content_width = (width - 2 * offset).max(0);
        for page in &self.pages {
            move_control(page.hwnd, x, y, width, height)?;
            // On a very short tab page, give the editable rows the available
            // height. Their own captions identify each option.
            for heading in page.headings.into_iter().flatten() {
                win::set_control_visible(heading, show_headings);
            }
            let heading_height = if page.headings.is_some() && show_headings {
                win::scale_for_dpi(if compact { 21 } else { 29 }, dpi)
            } else {
                0
            };
            let row_height = win::scale_for_dpi(39, dpi)
                .min((height - 2 * offset - 2 * heading_height) / page.rows.len() as i32).max(0);
            let mut top = offset;
            for (index, row) in page.rows.iter().enumerate() {
                if show_headings && let Some([areas, rules]) = page.headings {
                    match index {
                        0 | 4 => {
                            let heading = if index == 0 { areas } else { rules };
                            move_control(heading, offset, top, content_width, heading_height)?;
                            top += heading_height;
                        }
                        _ => {}
                    }
                }
                let count = row.len() as i32;
                let col_width = ((content_width - (count - 1) * gap) / count).max(0);
                for (column, control) in row.iter().enumerate() {
                    let left = offset + column as i32 * (col_width + gap);
                    let input_height = win::scale_for_dpi(30, dpi).min(row_height);
                    let input_y = top + (row_height - input_height) / 2;
                    if let Some(label) = control.label {
                        let label_width = col_width * 11 / 20;
                        move_control(label, left, top, label_width, row_height)?;
                        let input_x = left + label_width + gap;
                        let combo = matches!(control.description.kind, Kind::Language | Kind::Action);
                        let max_width = match control.description.field {
                            Field::WarningLevel | Field::DangerLevel => 96,
                            Field::TextColor | Field::BackgroundColor | Field::WarningColor | Field::DangerColor => 130,
                            _ => 248,
                        };
                        let input_width = (col_width - label_width - gap).clamp(0, win::scale_for_dpi(max_width, dpi));
                        let input_height = if combo {
                            native::combo_field_height(control.hwnd, input_height);
                            win::scale_for_dpi(180, dpi)
                        } else {
                            input_height
                        };
                        move_control(control.hwnd, input_x, input_y, input_width, input_height)?;
                    } else if matches!(control.description.kind, Kind::Check) {
                        move_control(control.hwnd, left, top, col_width, row_height)?;
                    } else {
                        let max_width = if matches!(control.description.kind, Kind::Hotkey) { 160 } else { 96 };
                        let input_width = win::scale_for_dpi(max_width, dpi).min(col_width);
                        move_control(control.hwnd, left, input_y, input_width, input_height)?;
                    }
                }
                top += row_height;
            }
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
        let mut result = base.clone();
        let selected = mask::Region::ORDER
            .iter()
            .map(|region| region.bit())
            .filter(|&bit| checked(Field::Region(bit)))
            .fold(0, |selected, bit| selected | bit);
        result.reduct_mask = edited_mask(base.reduct_mask, selected)?;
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
            return Err(format!("{} Choose a valid key combination.", self.labels.text(ids::IDS_HOTKEY_CLEAN_CHK)));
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
                format!("{} Enter name;points;weight (1–99 points, 0–1000 weight).", self.labels.text(ids::IDS_FONT_HINT))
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
            format!("{} Choose an available language.", self.labels.text(ids::IDS_LANGUAGE_HINT))
        })?;
        native::combo_item_text(combo, index).map(Some)
    }

    fn number(&self, field: Field, label: u16, min: u16, max: u16) -> Result<u16, String> {
        let text = native::text(self.field(field))?;
        text.trim()
            .parse::<u16>()
            .ok()
            .filter(|number| (min..=max).contains(number))
            .ok_or_else(|| format!("{} Enter a whole number from {min} to {max}.", self.labels.text(label)))
    }

    fn color(&self, field: Field, previous: u32) -> Result<u32, String> {
        let control = self.controls().find(|control| control.description.field == field)
            .expect("all editable colors have a control");
        let text = native::text(control.hwnd)?;
        let parsed = parse_rgb(text.trim()).ok_or_else(|| {
            format!("{} Enter a color as #RRGGBB.", self.labels.text(control.description.label))
        })?;
        Ok(if parsed == previous & 0x00FF_FFFF { previous } else { parsed })
    }

    fn action(&self, field: Field) -> Result<TrayAction, String> {
        native::combo_selected(self.field(field))
            .and_then(|index| ACTIONS.get(index))
            .copied()
            .ok_or_else(|| "Select a tray action.".to_owned())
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
    values
}

#[allow(unsafe_code)]
mod native {
    use super::{Hwnd, Kind, win};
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

    // IValueProvider (UIAutomationCore.h), for standard writable EDITs only.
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

    unsafe extern "system" fn value_set(this: *mut NameProvider, text: *const u16) -> i32 {
        if text.is_null() { return E_POINTER; }
        let Some(hwnd) = (unsafe { &*this }).live_window() else { return UIA_ELEMENT_NOT_AVAILABLE; };
        // SAFETY: UIA supplies an LPCWSTR valid for the synchronous call.
        if unsafe { IsWindowEnabled(hwnd.as_raw()) } == 0 { return 0x8004_0200u32 as i32; }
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
        unsafe { *out = i32::from(IsWindowEnabled(hwnd.as_raw()) == 0) };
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

    extern "system" fn page_proc(
        window: win::HwndRaw, message: u32, wparam: usize, lparam: isize, id: usize, _data: usize,
    ) -> isize {
        match message {
            0x0135 | 0x0138 => return win::window_static_colors(wparam), // WM_CTLCOLORBTN, WM_CTLCOLORSTATIC
            0x0082 => {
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
        // SAFETY: the page and its subclass run on this UI thread.
        if unsafe { SetWindowSubclass(page.as_raw(), page_proc, 1, 0) } == 0 {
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

    pub fn create_input(parent: Hwnd, id: u32, kind: Kind) -> Result<Hwnd, String> {
        let (class, style, ex_style) = match kind {
            Kind::Value => ("EDIT", ES_AUTOHSCROLL, WS_EX_CLIENTEDGE),
            Kind::Language => ("COMBOBOX", CBS_DROPDOWN | CBS_HASSTRINGS | WS_VSCROLL, 0),
            Kind::Action => ("COMBOBOX", CBS_DROPDOWNLIST | CBS_HASSTRINGS | WS_VSCROLL, 0),
            Kind::Hotkey => ("msctls_hotkey32", 0, WS_EX_CLIENTEDGE),
            Kind::Check => unreachable!("a checkbox is created with its label"),
        };
        let hwnd = create(parent, id, class, "", win::WS_VISIBLE | WS_TABSTOP | style, ex_style)?;
        let control_type = match kind {
            Kind::Language | Kind::Action => UIA_COMBO,
            Kind::Value => UIA_EDIT,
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
    fn changing_regions_preserves_unknown_mask_bits_and_default_alias() {
        assert_eq!(edited_mask(0x100, mask::DEFAULT).unwrap(), 0x100);
        assert_eq!(edited_mask(0x100, mask::WORKING_SET).unwrap(), 0x101);
        assert!(edited_mask(mask::DEFAULT, 0).is_err());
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
