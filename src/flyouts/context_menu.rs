//! Unified Liquid Glass context menu for Taskbar, Taskbar App Icons (with Jump Lists),
//! Network icon, Clock/Date, and System Tray icons (Show/Hide in `^`).

use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign};
use crate::flyouts::jump_list::{self, AppJumpList, JumpListEntry};
use crate::flyouts::previews;
use crate::flyouts::search_index::launch_shell_target_with_args;
use crate::flyouts::tray_overflow;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CASCADE_WINDOWS_HOW, CascadeWindows, HWND_BROADCAST, MDITILE_HORIZONTAL, MDITILE_VERTICAL,
    PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, TileWindows, WM_SETTINGCHANGE,
};
use windows::core::{HSTRING, PCWSTR};

const MENU_PAD_X: i32 = 8;
const MENU_PAD_Y: i32 = 8;
const ROW_H: i32 = 30;
const HEADER_H: i32 = 24;
const SEP_H: i32 = 9;
const MIN_W: i32 = 228;
const MAX_W: i32 = 336;
const MAX_H: i32 = 620;

#[derive(Debug, Clone)]
pub enum ContextMenuAction {
    OpenUri(String),
    LaunchExe { target: String, args: Option<String> },
    LaunchJumpItem(JumpListEntry),
    ToggleTaskbarPin { exe_path: String, pinned_lnk: Option<String> },
    TogglePinTopmost { hwnds: Vec<isize>, pin: bool },
    MoveWindowsToMonitor { hwnds: Vec<isize>, monitor_index: Option<usize> },
    MinimizeToTray { hwnds: Vec<isize>, mode: String },
    RestoreHiddenWindow(isize),
    CloseHiddenWindow(isize),
    RestoreAllHidden,
    CloseWindows(Vec<isize>),
    CascadeWindows,
    TileWindowsHorizontal,
    TileWindowsVertical,
    ShowDesktop,
    ToggleLockTaskbar,
    ToggleTaskViewButton,
    ToggleSearchMode,
    ToggleTouchKeyboard,
    OpenTaskbarFlowStudio,
    OpenVolumeMixer,
    OpenDisplaysFlyout,
    ToggleDisplaysLink,
    ToggleNightLight,
    SetKeepAwake(Option<u64>),
    PromoteTrayIcon {
        owner_hwnd: isize,
        uid: u32,
        exe_path: String,
        promote: bool,
    },
    NativeTrayMenu {
        owner_hwnd: isize,
        uid: u32,
        callback_msg: u32,
        version: u32,
        sx: i32,
        sy: i32,
    },
    NativeTrayOpen {
        owner_hwnd: isize,
        uid: u32,
        callback_msg: u32,
        version: u32,
        sx: i32,
        sy: i32,
    },
}

#[derive(Debug, Clone)]
pub enum ContextMenuRow {
    Header(String),
    Separator,
    Item {
        label: String,
        icon_path: Option<String>,
        glyph: Option<MenuGlyph>,
        checked: Option<bool>,
        danger: bool,
        action: ContextMenuAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuGlyph {
    Settings,
    TaskManager,
    Desktop,
    Windows,
    Lock,
    Network,
    Volume,
    Language,
    Diag,
    Clock,
    Bell,
    Pin,
    Unpin,
    Close,
    App,
    Eye,
    EyeOff,
    Menu,
    Spark,
    Sun,
    Moon,
    TrayHide,
    PinTop,
    MoveMonitor,
}

pub struct ContextMenuState {
    pub rows: Vec<ContextMenuRow>,
    pub hover_idx: Option<usize>,
    pub width: i32,
    pub height: i32,
}

impl ContextMenuState {
    pub fn from_rows(rows: Vec<ContextMenuRow>, r: &FlyoutRenderer) -> Self {
        let mut max_text_w = 0.0f32;
        let mut total_h = MENU_PAD_Y * 2;
        for row in &rows {
            match row {
                ContextMenuRow::Header(t) => {
                    total_h += HEADER_H;
                    let tw = r.measure_text_x(t, t.chars().count(), FontKind::Xs) + 32.0;
                    max_text_w = max_text_w.max(tw);
                }
                ContextMenuRow::Separator => {
                    total_h += SEP_H;
                }
                ContextMenuRow::Item { label, .. } => {
                    total_h += ROW_H;
                    let tw = r.measure_text_x(label, label.chars().count(), FontKind::Sm) + 64.0;
                    max_text_w = max_text_w.max(tw);
                }
            }
        }
        let width = (max_text_w.ceil() as i32).clamp(MIN_W, MAX_W);
        let height = total_h.clamp(48, MAX_H);
        Self {
            rows,
            hover_idx: None,
            width,
            height,
        }
    }

    pub fn desired_size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    pub fn prewarm_icons(&self, r: &mut FlyoutRenderer) {
        let batch: Vec<(String, u32)> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                ContextMenuRow::Item {
                    icon_path: Some(p), ..
                } if !p.is_empty() => Some((p.clone(), 16)),
                _ => None,
            })
            .collect();
        if !batch.is_empty() {
            r.prewarm_icons(batch);
        }
    }

    pub fn on_mouse_move(&mut self, _lx: i32, ly: i32) -> bool {
        let mut y = MENU_PAD_Y;
        let mut found = None;
        for (i, row) in self.rows.iter().enumerate() {
            let rh = match row {
                ContextMenuRow::Header(_) => HEADER_H,
                ContextMenuRow::Separator => SEP_H,
                ContextMenuRow::Item { .. } => ROW_H,
            };
            if matches!(row, ContextMenuRow::Item { .. }) && ly >= y && ly < y + rh {
                found = Some(i);
                break;
            }
            y += rh;
        }
        let changed = found != self.hover_idx;
        self.hover_idx = found;
        changed
    }

    pub fn on_click(&mut self, lx: i32, ly: i32) -> Option<ContextMenuAction> {
        self.on_mouse_move(lx, ly);
        let idx = self.hover_idx?;
        match self.rows.get(idx)? {
            ContextMenuRow::Item { action, .. } => Some(action.clone()),
            _ => None,
        }
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, _h: i32) {
        let pal = r.palette(cfg);
        let wf = w as f32;
        let mut y = MENU_PAD_Y as f32;

        for (i, row) in self.rows.iter().enumerate() {
            match row {
                ContextMenuRow::Header(title) => {
                    r.draw_text(
                        title,
                        (MENU_PAD_X + 10) as f32,
                        y + 2.0,
                        wf - (MENU_PAD_X * 2 + 20) as f32,
                        (HEADER_H - 2) as f32,
                        FontKind::Xs,
                        TextAlign::Left,
                        pal.muted,
                    );
                    y += HEADER_H as f32;
                }
                ContextMenuRow::Separator => {
                    let sy = y + (SEP_H as f32) * 0.5;
                    r.draw_line(
                        (MENU_PAD_X + 8) as f32,
                        sy,
                        wf - (MENU_PAD_X + 8) as f32,
                        sy,
                        1.0,
                        pal.border,
                    );
                    y += SEP_H as f32;
                }
                ContextMenuRow::Item {
                    label,
                    icon_path,
                    glyph,
                    checked,
                    danger,
                    ..
                } => {
                    let hov = self.hover_idx == Some(i);
                    let rx = MENU_PAD_X as f32;
                    let rw = wf - (MENU_PAD_X * 2) as f32;
                    if hov {
                        r.fill_rounded_rect(
                            rx,
                            y + 1.0,
                            rw,
                            (ROW_H - 2) as f32,
                            8.0,
                            if *danger { pal.danger } else { pal.card_hover },
                        );
                    }
                    let tc = if hov && *danger {
                        RgbaF::rgb(255, 255, 255, 1.0)
                    } else {
                        pal.text
                    };
                    let icon_x = rx + 10.0;
                    let icon_cy = y + (ROW_H as f32) * 0.5;

                    let mut drew_icon = false;
                    if let Some(p) = icon_path
                        && !p.is_empty()
                    {
                        drew_icon = r.draw_file_icon(p, icon_x, icon_cy - 8.0, 16.0);
                    }
                    if !drew_icon {
                        if let Some(is_checked) = checked {
                            if *is_checked {
                                draw_check_glyph(r, icon_x + 8.0, icon_cy, pal.accent);
                            }
                        } else if let Some(g) = glyph {
                            draw_menu_glyph(r, icon_x + 8.0, icon_cy, *g, tc);
                        }
                    }

                    r.draw_text(
                        label,
                        rx + 34.0,
                        y,
                        rw - 44.0,
                        ROW_H as f32,
                        FontKind::Sm,
                        TextAlign::Left,
                        tc,
                    );
                    y += ROW_H as f32;
                }
            }
        }
    }
}

/// Builds the full Windows 10 Taskbar empty-area context menu in Liquid Glass style.
pub fn build_taskbar_menu(ru: bool, r: &FlyoutRenderer) -> ContextMenuState {
    let locked = read_explorer_adv_dword("TaskbarSizeMove").unwrap_or(0) == 0;
    let task_view = read_explorer_adv_dword("ShowTaskViewButton").unwrap_or(1) != 0;
    let search_shown = read_search_mode() != 0;
    let touch_kb = read_touch_kb_shown();

    let rows = vec![
        ContextMenuRow::Item {
            label: if ru { "Поиск на панели задач" } else { "Show Search" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(search_shown),
            danger: false,
            action: ContextMenuAction::ToggleSearchMode,
        },
        ContextMenuRow::Item {
            label: if ru { "Показать кнопку Просмотра задач" } else { "Show Task View button" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(task_view),
            danger: false,
            action: ContextMenuAction::ToggleTaskViewButton,
        },
        ContextMenuRow::Item {
            label: if ru { "Кнопка сенсорной клавиатуры" } else { "Show touch keyboard button" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(touch_kb),
            danger: false,
            action: ContextMenuAction::ToggleTouchKeyboard,
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Окна каскадом" } else { "Cascade windows" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::CascadeWindows,
        },
        ContextMenuRow::Item {
            label: if ru { "Отображать окна стопкой" } else { "Show windows stacked" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::TileWindowsHorizontal,
        },
        ContextMenuRow::Item {
            label: if ru { "Отображать окна рядом" } else { "Show windows side by side" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::TileWindowsVertical,
        },
        ContextMenuRow::Item {
            label: if ru { "Показать рабочий стол" } else { "Show the desktop" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Desktop),
            checked: None,
            danger: false,
            action: ContextMenuAction::ShowDesktop,
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Диспетчер задач" } else { "Task Manager" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::TaskManager),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "taskmgr.exe".into(),
                args: None,
            },
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Закрепить все панели задач" } else { "Lock all taskbars" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Lock),
            checked: Some(locked),
            danger: false,
            action: ContextMenuAction::ToggleLockTaskbar,
        },
        ContextMenuRow::Item {
            label: if ru { "Настройка значков уведомлений" } else { "Customize notification icons" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Bell),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:notifications".into()),
        },
        ContextMenuRow::Item {
            label: if ru { "Параметры TaskbarFlow Studio" } else { "TaskbarFlow Studio Settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Spark),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenTaskbarFlowStudio,
        },
        ContextMenuRow::Item {
            label: if ru { "Параметры панели задач" } else { "Taskbar settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:taskbar".into()),
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds the Volume tray icon right-click Liquid Glass context menu.
pub fn build_volume_menu(ru: bool, use_custom_mixer: bool, r: &FlyoutRenderer) -> ContextMenuState {
    let mixer_action = if use_custom_mixer {
        ContextMenuAction::OpenVolumeMixer
    } else {
        ContextMenuAction::LaunchExe {
            target: "sndvol.exe".into(),
            args: None,
        }
    };
    let rows = vec![
        ContextMenuRow::Item {
            label: if ru { "Открыть параметры звука" } else { "Open Sound settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Volume),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:sound".into()),
        },
        ContextMenuRow::Item {
            label: if ru { "Открыть микшер громкости" } else { "Open Volume mixer" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: mixer_action,
        },
        ContextMenuRow::Item {
            label: if ru { "Звуки и устройства" } else { "Sounds & devices" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Volume),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "control.exe".into(),
                args: Some("mmsys.cpl".into()),
            },
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Диагностика неполадок со звуком" } else { "Troubleshoot sound problems" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Diag),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "msdt.exe".into(),
                args: Some("/id AudioPlaybackDiagnostic".into()),
            },
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Параметры панели задач" } else { "Taskbar settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:taskbar".into()),
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds the Displays (sun) tray icon right-click Liquid Glass context menu.
pub fn build_displays_menu(
    ru: bool,
    link_all: bool,
    night_on: bool,
    r: &FlyoutRenderer,
) -> ContextMenuState {
    let awake = crate::flyouts::brightness::keep_awake_status();
    let is_off = awake.mode == crate::flyouts::brightness::KeepAwakeMode::Off;
    let is_inf = awake.mode == crate::flyouts::brightness::KeepAwakeMode::Indefinite;
    let is_timed = |secs: u64| {
        awake.mode == crate::flyouts::brightness::KeepAwakeMode::Timed && awake.total_secs == secs
    };
    let rows = vec![
        ContextMenuRow::Header(if ru { "Экраны и яркость" } else { "Displays & Brightness" }.into()),
        ContextMenuRow::Item {
            label: if ru { "Открыть шторку «Экраны»" } else { "Open Displays flyout" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Sun),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenDisplaysFlyout,
        },
        ContextMenuRow::Item {
            label: if ru { "Связать все мониторы" } else { "Link all monitors" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(link_all),
            danger: false,
            action: ContextMenuAction::ToggleDisplaysLink,
        },
        ContextMenuRow::Item {
            label: if ru { "Ночной свет" } else { "Night Light" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Moon),
            checked: Some(night_on),
            danger: false,
            action: ContextMenuAction::ToggleNightLight,
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Header(if ru { "Не гасить экран" } else { "Keep screen on" }.into()),
        ContextMenuRow::Item {
            label: if ru { "Выкл" } else { "Off" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(is_off),
            danger: false,
            action: ContextMenuAction::SetKeepAwake(None),
        },
        ContextMenuRow::Item {
            label: if ru { "30 мин" } else { "30 min" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(is_timed(1800)),
            danger: false,
            action: ContextMenuAction::SetKeepAwake(Some(1800)),
        },
        ContextMenuRow::Item {
            label: if ru { "1 час" } else { "1 hour" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(is_timed(3600)),
            danger: false,
            action: ContextMenuAction::SetKeepAwake(Some(3600)),
        },
        ContextMenuRow::Item {
            label: if ru { "2 часа" } else { "2 hours" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(is_timed(7200)),
            danger: false,
            action: ContextMenuAction::SetKeepAwake(Some(7200)),
        },
        ContextMenuRow::Item {
            label: if ru { "Пока не выключу" } else { "Indefinite" }.into(),
            icon_path: None,
            glyph: None,
            checked: Some(is_inf),
            danger: false,
            action: ContextMenuAction::SetKeepAwake(Some(0)),
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Настройки TaskbarFlow" } else { "TaskbarFlow Studio" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Spark),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenTaskbarFlowStudio,
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds the Input/Language indicator right-click Liquid Glass context menu.
pub fn build_language_menu(ru: bool, r: &FlyoutRenderer) -> ContextMenuState {
    let rows = vec![
        ContextMenuRow::Item {
            label: if ru { "Параметры языка" } else { "Language settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Language),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:regionlanguage".into()),
        },
        ContextMenuRow::Item {
            label: if ru { "Параметры ввода и клавиатуры" } else { "Typing & keyboard settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Language),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:typing".into()),
        },
        ContextMenuRow::Item {
            label: if ru { "Региональные стандарты (intl.cpl)" } else { "Region settings (intl.cpl)" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "control.exe".into(),
                args: Some("intl.cpl".into()),
            },
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Параметры панели задач" } else { "Taskbar settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:taskbar".into()),
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds the Network tray icon right-click Liquid Glass context menu.
pub fn build_network_menu(ru: bool, r: &FlyoutRenderer) -> ContextMenuState {
    let rows = vec![
        ContextMenuRow::Item {
            label: if ru { "Диагностика неполадок" } else { "Troubleshoot problems" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Diag),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "msdt.exe".into(),
                args: Some("/id NetworkDiagnosticsNetworkAdapter".into()),
            },
        },
        ContextMenuRow::Item {
            label: if ru { "Открыть «Параметры сети и Интернет»" } else { "Open Network & Internet settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Network),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:network-status".into()),
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Сетевые подключения (ncpa.cpl)" } else { "Network Connections (ncpa.cpl)" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "ncpa.cpl".into(),
                args: None,
            },
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds the Clock/Date right-click Liquid Glass context menu.
pub fn build_clock_menu(ru: bool, r: &FlyoutRenderer) -> ContextMenuState {
    let locked = read_explorer_adv_dword("TaskbarSizeMove").unwrap_or(0) == 0;
    let rows = vec![
        ContextMenuRow::Item {
            label: if ru { "Настройка даты и времени" } else { "Adjust date/time" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Clock),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:dateandtime".into()),
        },
        ContextMenuRow::Item {
            label: if ru { "Настройка значков уведомлений" } else { "Customize notification icons" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Bell),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:notifications".into()),
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Окна каскадом" } else { "Cascade windows" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::CascadeWindows,
        },
        ContextMenuRow::Item {
            label: if ru { "Отображать окна стопкой" } else { "Show windows stacked" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::TileWindowsHorizontal,
        },
        ContextMenuRow::Item {
            label: if ru { "Отображать окна рядом" } else { "Show windows side by side" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Windows),
            checked: None,
            danger: false,
            action: ContextMenuAction::TileWindowsVertical,
        },
        ContextMenuRow::Item {
            label: if ru { "Показать рабочий стол" } else { "Show the desktop" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Desktop),
            checked: None,
            danger: false,
            action: ContextMenuAction::ShowDesktop,
        },
        ContextMenuRow::Separator,
        ContextMenuRow::Item {
            label: if ru { "Диспетчер задач" } else { "Task Manager" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::TaskManager),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: "taskmgr.exe".into(),
                args: None,
            },
        },
        ContextMenuRow::Item {
            label: if ru { "Закрепить все панели задач" } else { "Lock all taskbars" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Lock),
            checked: Some(locked),
            danger: false,
            action: ContextMenuAction::ToggleLockTaskbar,
        },
        ContextMenuRow::Item {
            label: if ru { "Параметры TaskbarFlow Studio" } else { "TaskbarFlow Studio Settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Spark),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenTaskbarFlowStudio,
        },
        ContextMenuRow::Item {
            label: if ru { "Параметры панели задач" } else { "Taskbar settings" }.into(),
            icon_path: None,
            glyph: Some(MenuGlyph::Settings),
            checked: None,
            danger: false,
            action: ContextMenuAction::OpenUri("ms-settings:taskbar".into()),
        },
    ];
    ContextMenuState::from_rows(rows, r)
}

/// Builds a Taskbar App Icon Jump List Liquid Glass menu (Pinned/Frequent/Custom/Tasks + Launch/Pin/Close).
pub fn build_app_jump_list_menu(
    jl: AppJumpList,
    running_hwnds: Vec<isize>,
    minimize_mode: &str,
    window_actions_enabled: bool,
    ru: bool,
    r: &FlyoutRenderer,
) -> ContextMenuState {
    let mut rows: Vec<ContextMenuRow> = Vec::new();
    let mut budget_items = 14usize;

    for sec in jl.sections {
        if budget_items == 0 {
            break;
        }
        let valid: Vec<JumpListEntry> = sec
            .items
            .into_iter()
            .filter(|e| !e.is_separator && !e.title.is_empty())
            .take(budget_items.min(8))
            .collect();
        if valid.is_empty() {
            continue;
        }
        rows.push(ContextMenuRow::Header(sec.title));
        for entry in valid {
            budget_items = budget_items.saturating_sub(1);
            let icon = (!entry.icon_path.is_empty()).then(|| entry.icon_path.clone());
            rows.push(ContextMenuRow::Item {
                label: entry.title.clone(),
                icon_path: icon,
                glyph: Some(MenuGlyph::App),
                checked: None,
                danger: false,
                action: ContextMenuAction::LaunchJumpItem(entry),
            });
        }
        rows.push(ContextMenuRow::Separator);
    }

    // Bottom standard app actions: Launch app, Pin/Unpin, Close window(s).
    let app_display = if !jl.app_name.is_empty() {
        jl.app_name.clone()
    } else if ru {
        "Открыть программу".to_string()
    } else {
        "Open application".to_string()
    };

    if !jl.exe_path.is_empty() || jl.pinned_lnk.is_some() {
        let launch_target = jl
            .pinned_lnk
            .clone()
            .unwrap_or_else(|| jl.exe_path.clone());
        let icon = (!jl.exe_path.is_empty())
            .then(|| jl.exe_path.clone())
            .or_else(|| jl.pinned_lnk.clone());
        rows.push(ContextMenuRow::Item {
            label: app_display,
            icon_path: icon,
            glyph: Some(MenuGlyph::App),
            checked: None,
            danger: false,
            action: ContextMenuAction::LaunchExe {
                target: launch_target,
                args: None,
            },
        });
        let is_pinned = jl.pinned_lnk.is_some();
        rows.push(ContextMenuRow::Item {
            label: if is_pinned {
                if ru { "Открепить от панели задач" } else { "Unpin from taskbar" }
            } else if ru {
                "Закрепить на панели задач"
            } else {
                "Pin to taskbar"
            }
            .into(),
            icon_path: None,
            glyph: Some(if is_pinned { MenuGlyph::Unpin } else { MenuGlyph::Pin }),
            checked: None,
            danger: false,
            action: ContextMenuAction::ToggleTaskbarPin {
                exe_path: jl.exe_path,
                pinned_lnk: jl.pinned_lnk,
            },
        });
    }

    if !running_hwnds.is_empty() {
        if window_actions_enabled {
            let any_pinned = running_hwnds
                .iter()
                .any(|&h| crate::window_actions::is_window_pinned(h));
            let pin_label = if ru {
                "Поверх всех окон"
            } else {
                "Always on top"
            };
            rows.push(ContextMenuRow::Item {
                label: pin_label.to_string(),
                icon_path: None,
                glyph: Some(MenuGlyph::PinTop),
                checked: any_pinned.then_some(true),
                danger: false,
                action: ContextMenuAction::TogglePinTopmost {
                    hwnds: running_hwnds.clone(),
                    pin: !any_pinned,
                },
            });

            let monitors = crate::window_actions::list_monitors();
            if monitors.len() >= 2 {
                let cur_idx = crate::window_actions::window_monitor_index(running_hwnds[0], &monitors);
                let targets: Vec<&crate::window_actions::MonitorTarget> = monitors
                    .iter()
                    .filter(|m| Some(m.index) != cur_idx)
                    .collect();
                let list = if targets.is_empty() {
                    monitors.iter().collect::<Vec<_>>()
                } else {
                    targets
                };
                for m in list {
                    let short_name = if m.friendly_name.is_empty() {
                        String::new()
                    } else {
                        let s: String = m.friendly_name.chars().take(18).collect();
                        format!(" ({s})")
                    };
                    let move_label = if ru {
                        format!("Перенести на экран {}{short_name}", m.index)
                    } else {
                        format!("Move to screen {}{short_name}", m.index)
                    };
                    rows.push(ContextMenuRow::Item {
                        label: move_label,
                        icon_path: None,
                        glyph: Some(MenuGlyph::MoveMonitor),
                        checked: None,
                        danger: false,
                        action: ContextMenuAction::MoveWindowsToMonitor {
                            hwnds: running_hwnds.clone(),
                            monitor_index: Some(m.index),
                        },
                    });
                }
            }
        }
        let m_mode = crate::tray_minimize::MinimizeToTrayMode::from_str(minimize_mode);
        if m_mode.is_enabled() {
            let tray_label = if running_hwnds.len() > 1 {
                if ru {
                    format!("Свернуть все в трей ({})", running_hwnds.len())
                } else {
                    format!("Minimize all to tray ({})", running_hwnds.len())
                }
            } else if ru {
                "Свернуть в трей".to_string()
            } else {
                "Minimize to tray".to_string()
            };
            rows.push(ContextMenuRow::Item {
                label: tray_label,
                icon_path: None,
                glyph: Some(MenuGlyph::TrayHide),
                checked: None,
                danger: false,
                action: ContextMenuAction::MinimizeToTray {
                    hwnds: running_hwnds.clone(),
                    mode: m_mode.as_str().to_string(),
                },
            });
        }
        let close_label = if running_hwnds.len() > 1 {
            if ru {
                format!("Закрыть все окна ({})", running_hwnds.len())
            } else {
                format!("Close all windows ({})", running_hwnds.len())
            }
        } else if ru {
            "Закрыть окно".to_string()
        } else {
            "Close window".to_string()
        };
        rows.push(ContextMenuRow::Item {
            label: close_label,
            icon_path: None,
            glyph: Some(MenuGlyph::Close),
            checked: None,
            danger: true,
            action: ContextMenuAction::CloseWindows(running_hwnds),
        });
    }

    ContextMenuState::from_rows(rows, r)
}

/// Builds a Liquid Glass context menu for a window minimized into our `^` tray drawer.
pub fn build_hidden_window_menu(
    hwnd: isize,
    title: &str,
    total_hidden: usize,
    ru: bool,
    r: &FlyoutRenderer,
) -> ContextMenuState {
    let mut rows = Vec::new();
    let clean = title.trim();
    if !clean.is_empty() {
        rows.push(ContextMenuRow::Header(clean.to_string()));
    }
    rows.push(ContextMenuRow::Item {
        label: if ru { "Восстановить окно" } else { "Restore window" }.into(),
        icon_path: None,
        glyph: Some(MenuGlyph::Windows),
        checked: None,
        danger: false,
        action: ContextMenuAction::RestoreHiddenWindow(hwnd),
    });
    if total_hidden > 1 {
        rows.push(ContextMenuRow::Item {
            label: if ru {
                format!("Вернуть все окна ({total_hidden})")
            } else {
                format!("Restore all windows ({total_hidden})")
            },
            icon_path: None,
            glyph: Some(MenuGlyph::Eye),
            checked: None,
            danger: false,
            action: ContextMenuAction::RestoreAllHidden,
        });
    }
    rows.push(ContextMenuRow::Separator);
    rows.push(ContextMenuRow::Item {
        label: if ru { "Закрыть окно" } else { "Close window" }.into(),
        icon_path: None,
        glyph: Some(MenuGlyph::Close),
        checked: None,
        danger: true,
        action: ContextMenuAction::CloseHiddenWindow(hwnd),
    });
    ContextMenuState::from_rows(rows, r)
}

/// Builds a Liquid Glass context menu for a System Tray icon (in `^` overflow or visible tray),
/// letting the user toggle Show/Hide on taskbar AND immediately open the app's native tray menu.
#[allow(clippy::too_many_arguments)]
pub fn build_tray_icon_menu(
    title: &str,
    owner_hwnd: isize,
    uid: u32,
    callback_msg: u32,
    version: u32,
    exe_path: String,
    is_hidden_in_overflow: bool,
    sx: i32,
    sy: i32,
    ru: bool,
    r: &FlyoutRenderer,
) -> ContextMenuState {
    let mut rows = Vec::new();
    if !title.is_empty() {
        rows.push(ContextMenuRow::Header(title.to_string()));
    }
    rows.push(ContextMenuRow::Item {
        label: if ru { "Меню приложения..." } else { "App menu..." }.into(),
        icon_path: None,
        glyph: Some(MenuGlyph::Menu),
        checked: None,
        danger: false,
        action: ContextMenuAction::NativeTrayMenu {
            owner_hwnd,
            uid,
            callback_msg,
            version,
            sx,
            sy,
        },
    });
    rows.push(ContextMenuRow::Item {
        label: if ru { "Открыть" } else { "Open" }.into(),
        icon_path: (!exe_path.is_empty()).then(|| exe_path.clone()),
        glyph: Some(MenuGlyph::App),
        checked: None,
        danger: false,
        action: ContextMenuAction::NativeTrayOpen {
            owner_hwnd,
            uid,
            callback_msg,
            version,
            sx,
            sy,
        },
    });
    rows.push(ContextMenuRow::Separator);
    rows.push(ContextMenuRow::Item {
        label: if is_hidden_in_overflow {
            if ru { "Показать на панели задач" } else { "Show on taskbar" }
        } else if ru {
            "Скрыть в меню ^"
        } else {
            "Hide in overflow (^)"
        }
        .into(),
        icon_path: None,
        glyph: Some(if is_hidden_in_overflow {
            MenuGlyph::Eye
        } else {
            MenuGlyph::EyeOff
        }),
        checked: None,
        danger: false,
        action: ContextMenuAction::PromoteTrayIcon {
            owner_hwnd,
            uid,
            exe_path,
            promote: is_hidden_in_overflow,
        },
    });
    ContextMenuState::from_rows(rows, r)
}

/// Executes the selected Liquid Glass context menu action (always non-blocking).
pub fn execute_context_action(action: ContextMenuAction) {
    match action {
        ContextMenuAction::OpenUri(uri) => {
            launch_shell_target_with_args(&uri, None, None, true, None);
        }
        ContextMenuAction::LaunchExe { target, args } => {
            launch_shell_target_with_args(&target, args.as_deref(), None, false, None);
        }
        ContextMenuAction::LaunchJumpItem(entry) => {
            jump_list::launch_jump_list_entry(&entry);
        }
        ContextMenuAction::ToggleTaskbarPin {
            exe_path,
            pinned_lnk,
        } => {
            jump_list::toggle_taskbar_pin(&exe_path, pinned_lnk.as_deref());
        }
        ContextMenuAction::TogglePinTopmost { hwnds, pin } => {
            for raw in hwnds {
                if pin {
                    let _ = crate::window_actions::pin_window(raw);
                } else {
                    let _ = crate::window_actions::unpin_window(raw);
                }
            }
        }
        ContextMenuAction::MoveWindowsToMonitor {
            hwnds,
            monitor_index,
        } => {
            let dest = match monitor_index {
                Some(idx) => crate::window_actions::MoveDestination::MonitorIndex(idx),
                None => crate::window_actions::MoveDestination::Next,
            };
            for raw in hwnds {
                crate::window_actions::move_window_to_monitor_async(raw, dest);
            }
        }
        ContextMenuAction::MinimizeToTray { hwnds, mode } => {
            let parsed = crate::tray_minimize::MinimizeToTrayMode::from_str(&mode);
            let list: Vec<HWND> = hwnds
                .into_iter()
                .map(|raw| HWND(raw as *mut std::ffi::c_void))
                .collect();
            let _ = crate::tray_minimize::hide_windows(&list, parsed);
        }
        ContextMenuAction::RestoreHiddenWindow(raw) => {
            let _ = crate::tray_minimize::restore_window(HWND(raw as *mut std::ffi::c_void));
        }
        ContextMenuAction::CloseHiddenWindow(raw) => {
            let _ = crate::tray_minimize::close_hidden_window(HWND(raw as *mut std::ffi::c_void));
        }
        ContextMenuAction::RestoreAllHidden => {
            let _ = crate::tray_minimize::restore_all();
        }
        ContextMenuAction::CloseWindows(hwnds) => {
            for raw in hwnds {
                previews::close_target_window(HWND(raw as *mut std::ffi::c_void));
            }
        }
        ContextMenuAction::CascadeWindows => unsafe {
            let _ = CascadeWindows(None, CASCADE_WINDOWS_HOW(0), None, None);
        },
        ContextMenuAction::TileWindowsHorizontal => unsafe {
            let _ = TileWindows(None, MDITILE_HORIZONTAL, None, None);
        },
        ContextMenuAction::TileWindowsVertical => unsafe {
            let _ = TileWindows(None, MDITILE_VERTICAL, None, None);
        },
        ContextMenuAction::ShowDesktop => {
            toggle_desktop();
        }
        ContextMenuAction::ToggleLockTaskbar => {
            let locked = read_explorer_adv_dword("TaskbarSizeMove").unwrap_or(0) == 0;
            let next = if locked { 1 } else { 0 };
            write_explorer_adv_dword("TaskbarSizeMove", next);
            notify_taskbar_setting_change();
        }
        ContextMenuAction::ToggleTaskViewButton => {
            let shown = read_explorer_adv_dword("ShowTaskViewButton").unwrap_or(1) != 0;
            write_explorer_adv_dword("ShowTaskViewButton", if shown { 0 } else { 1 });
            notify_taskbar_setting_change();
        }
        ContextMenuAction::ToggleSearchMode => {
            let cur = read_search_mode();
            write_reg_dword(
                "Software\\Microsoft\\Windows\\CurrentVersion\\Search",
                "SearchboxTaskbarMode",
                if cur == 0 { 1 } else { 0 },
            );
            notify_taskbar_setting_change();
        }
        ContextMenuAction::ToggleTouchKeyboard => {
            let shown = read_touch_kb_shown();
            write_reg_dword(
                "Software\\Microsoft\\TabletTip\\1.7",
                "TipbandDesiredVisibility",
                if shown { 0 } else { 1 },
            );
            notify_taskbar_setting_change();
        }
        ContextMenuAction::OpenTaskbarFlowStudio => {
            crate::ipc_tray::spawn_ui_process();
        }
        ContextMenuAction::OpenVolumeMixer
        | ContextMenuAction::OpenDisplaysFlyout
        | ContextMenuAction::ToggleDisplaysLink
        | ContextMenuAction::ToggleNightLight => {
            // Handled directly inside flyout_wnd_proc with live SharedFlyoutState access.
        }
        ContextMenuAction::SetKeepAwake(mode) => match mode {
            None => crate::flyouts::brightness::stop_keep_awake(),
            Some(0) => crate::flyouts::brightness::set_keep_awake(
                crate::flyouts::brightness::KeepAwakeMode::Indefinite,
                None,
            ),
            Some(secs) => crate::flyouts::brightness::set_keep_awake(
                crate::flyouts::brightness::KeepAwakeMode::Timed,
                Some(secs),
            ),
        },
        ContextMenuAction::PromoteTrayIcon {
            owner_hwnd,
            uid,
            exe_path,
            promote,
        } => {
            tray_overflow::set_tray_icon_promoted_async(
                HWND(owner_hwnd as *mut std::ffi::c_void),
                uid,
                exe_path,
                promote,
            );
        }
        ContextMenuAction::NativeTrayMenu {
            owner_hwnd,
            uid,
            callback_msg,
            version,
            sx,
            sy,
        } => {
            tray_overflow::dispatch_tray_icon_raw(
                HWND(owner_hwnd as *mut std::ffi::c_void),
                uid,
                callback_msg,
                version,
                sx,
                sy,
                true,
                false,
            );
        }
        ContextMenuAction::NativeTrayOpen {
            owner_hwnd,
            uid,
            callback_msg,
            version,
            sx,
            sy,
        } => {
            tray_overflow::dispatch_tray_icon_raw(
                HWND(owner_hwnd as *mut std::ffi::c_void),
                uid,
                callback_msg,
                version,
                sx,
                sy,
                false,
                true,
            );
        }
    }
}

fn toggle_desktop() {
    std::thread::spawn(|| unsafe {
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        };
        use windows::Win32::UI::Shell::{IShellDispatch4, Shell};
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        if let Ok(sh) = CoCreateInstance::<_, IShellDispatch4>(&Shell, None, CLSCTX_ALL) {
            let _ = sh.ToggleDesktop();
        }
        if com_ok {
            CoUninitialize();
        }
    });
}

fn read_reg_dword(subkey: &str, name: &str) -> Option<u32> {
    unsafe {
        let sk = HSTRING::from(subkey);
        let vn = HSTRING::from(name);
        let mut hkey = Default::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(vn.as_ptr()),
            None,
            None,
            Some((&mut val as *mut u32).cast()),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        ok.then_some(val)
    }
}

fn write_reg_dword(subkey: &str, name: &str, val: u32) {
    unsafe {
        let sk = HSTRING::from(subkey);
        let vn = HSTRING::from(name);
        let mut hkey = Default::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), Some(0), KEY_WRITE, &mut hkey).is_ok() {
            let bytes = val.to_le_bytes();
            let _ = RegSetValueExW(hkey, PCWSTR(vn.as_ptr()), Some(0), REG_DWORD, Some(&bytes));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn read_explorer_adv_dword(name: &str) -> Option<u32> {
    read_reg_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced",
        name,
    )
}

fn write_explorer_adv_dword(name: &str, val: u32) {
    write_reg_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced",
        name,
        val,
    );
}

fn read_search_mode() -> u32 {
    read_reg_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Search",
        "SearchboxTaskbarMode",
    )
    .unwrap_or(1)
}

fn read_touch_kb_shown() -> bool {
    read_reg_dword("Software\\Microsoft\\TabletTip\\1.7", "TipbandDesiredVisibility")
        .unwrap_or(0)
        != 0
}

fn notify_taskbar_setting_change() {
    std::thread::spawn(|| unsafe {
        let section = HSTRING::from("TraySettings");
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(section.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            300,
            None,
        );
        if let Ok(tray) = windows::Win32::UI::WindowsAndMessaging::FindWindowW(
            windows::core::w!("Shell_TrayWnd"),
            PCWSTR::null(),
        ) && !tray.is_invalid()
        {
            let _ = PostMessageW(
                Some(tray),
                WM_SETTINGCHANGE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    });
}

fn draw_check_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, c: RgbaF) {
    r.draw_line(cx - 5.0, cy, cx - 1.5, cy + 3.5, 1.8, c);
    r.draw_line(cx - 1.5, cy + 3.5, cx + 5.5, cy - 4.0, 1.8, c);
}

fn draw_menu_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, g: MenuGlyph, c: RgbaF) {
    match g {
        MenuGlyph::Settings => {
            r.stroke_circle(cx, cy, 4.8, 1.3, c);
            r.fill_circle(cx, cy, 1.8, c);
        }
        MenuGlyph::TaskManager => {
            r.stroke_rounded_rect(cx - 6.5, cy - 5.0, 13.0, 10.0, 2.0, 1.2, c);
            r.draw_line(cx - 4.5, cy + 1.5, cx - 1.5, cy - 2.0, 1.3, c);
            r.draw_line(cx - 1.5, cy - 2.0, cx + 1.0, cy + 1.5, 1.3, c);
            r.draw_line(cx + 1.0, cy + 1.5, cx + 4.5, cy - 2.5, 1.3, c);
        }
        MenuGlyph::Desktop => {
            r.stroke_rounded_rect(cx - 6.5, cy - 5.0, 13.0, 9.0, 1.8, 1.2, c);
            r.draw_line(cx - 3.5, cy + 6.0, cx + 3.5, cy + 6.0, 1.3, c);
        }
        MenuGlyph::Windows => {
            r.stroke_rounded_rect(cx - 6.0, cy - 4.5, 8.5, 7.0, 1.5, 1.2, c);
            r.stroke_rounded_rect(cx - 2.0, cy - 1.5, 8.5, 7.0, 1.5, 1.2, c);
        }
        MenuGlyph::Lock => {
            r.stroke_rounded_rect(cx - 4.5, cy - 0.5, 9.0, 6.5, 1.5, 1.2, c);
            r.stroke_circle(cx, cy - 2.5, 2.6, 1.2, c);
        }
        MenuGlyph::Network => {
            r.stroke_circle(cx, cy, 5.5, 1.2, c);
            r.draw_line(cx - 5.5, cy, cx + 5.5, cy, 1.0, c);
            r.draw_line(cx, cy - 5.5, cx, cy + 5.5, 1.0, c);
        }
        MenuGlyph::Volume => {
            r.stroke_rounded_rect(cx - 6.0, cy - 2.2, 3.4, 4.4, 1.0, 1.2, c);
            r.draw_line(cx - 2.6, cy - 2.2, cx + 1.0, cy - 5.0, 1.3, c);
            r.draw_line(cx - 2.6, cy + 2.2, cx + 1.0, cy + 5.0, 1.3, c);
            r.draw_line(cx + 1.0, cy - 5.0, cx + 1.0, cy + 5.0, 1.2, c);
            r.draw_line(cx + 3.6, cy - 2.4, cx + 3.6, cy + 2.4, 1.3, c);
            r.draw_line(cx + 6.0, cy - 4.0, cx + 6.0, cy + 4.0, 1.2, c);
        }
        MenuGlyph::Language => {
            r.stroke_rounded_rect(cx - 6.2, cy - 4.2, 12.4, 8.4, 2.0, 1.2, c);
            r.draw_line(cx - 3.6, cy - 1.2, cx + 3.6, cy - 1.2, 1.1, c);
            r.draw_line(cx - 2.4, cy + 1.6, cx + 2.4, cy + 1.6, 1.1, c);
        }
        MenuGlyph::Diag => {
            r.stroke_circle(cx, cy, 5.5, 1.2, c);
            r.draw_line(cx, cy - 2.8, cx, cy + 0.8, 1.4, c);
            r.fill_circle(cx, cy + 3.0, 1.0, c);
        }
        MenuGlyph::Clock => {
            r.stroke_circle(cx, cy, 5.5, 1.2, c);
            r.draw_line(cx, cy, cx, cy - 3.2, 1.3, c);
            r.draw_line(cx, cy, cx + 2.8, cy + 1.0, 1.3, c);
        }
        MenuGlyph::Bell => {
            r.stroke_circle(cx, cy - 1.0, 4.2, 1.2, c);
            r.draw_line(cx - 5.0, cy + 3.5, cx + 5.0, cy + 3.5, 1.3, c);
        }
        MenuGlyph::Pin | MenuGlyph::Unpin => {
            r.stroke_circle(cx, cy - 2.0, 3.0, 1.2, c);
            r.draw_line(cx, cy + 1.0, cx, cy + 6.0, 1.3, c);
            if g == MenuGlyph::Unpin {
                r.draw_line(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0, 1.3, c);
            }
        }
        MenuGlyph::Close => {
            r.draw_line(cx - 4.2, cy - 4.2, cx + 4.2, cy + 4.2, 1.5, c);
            r.draw_line(cx + 4.2, cy - 4.2, cx - 4.2, cy + 4.2, 1.5, c);
        }
        MenuGlyph::App => {
            r.stroke_rounded_rect(cx - 5.5, cy - 5.5, 11.0, 11.0, 2.5, 1.2, c);
        }
        MenuGlyph::Eye | MenuGlyph::EyeOff => {
            r.stroke_circle(cx, cy, 3.0, 1.2, c);
            r.draw_line(cx - 6.0, cy, cx - 3.2, cy, 1.1, c);
            r.draw_line(cx + 3.2, cy, cx + 6.0, cy, 1.1, c);
            if g == MenuGlyph::EyeOff {
                r.draw_line(cx - 5.0, cy - 4.5, cx + 5.0, cy + 4.5, 1.4, c);
            }
        }
        MenuGlyph::Menu => {
            r.draw_line(cx - 5.0, cy - 3.5, cx + 5.0, cy - 3.5, 1.3, c);
            r.draw_line(cx - 5.0, cy, cx + 5.0, cy, 1.3, c);
            r.draw_line(cx - 5.0, cy + 3.5, cx + 5.0, cy + 3.5, 1.3, c);
        }
        MenuGlyph::Spark => {
            r.draw_line(cx, cy - 5.5, cx, cy + 5.5, 1.4, c);
            r.draw_line(cx - 5.5, cy, cx + 5.5, cy, 1.4, c);
            r.draw_line(cx - 3.5, cy - 3.5, cx + 3.5, cy + 3.5, 1.1, c);
            r.draw_line(cx + 3.5, cy - 3.5, cx - 3.5, cy + 3.5, 1.1, c);
        }
        MenuGlyph::Sun => {
            r.stroke_circle(cx, cy, 3.1, 1.3, c);
            for (dx, dy) in [
                (0.0, -5.8),
                (0.0, 5.8),
                (-5.8, 0.0),
                (5.8, 0.0),
                (-4.1, -4.1),
                (4.1, -4.1),
                (-4.1, 4.1),
                (4.1, 4.1),
            ] {
                r.draw_line(cx + dx * 0.72, cy + dy * 0.72, cx + dx, cy + dy, 1.2, c);
            }
        }
        MenuGlyph::Moon => {
            r.fill_crescent_moon(cx, cy, 5.2, c);
        }
        MenuGlyph::TrayHide => {
            // Downward arrow pointing into a tray U-bracket.
            r.draw_line(cx, cy - 5.2, cx, cy + 1.4, 1.4, c);
            r.draw_line(cx - 2.8, cy - 1.4, cx, cy + 1.6, 1.3, c);
            r.draw_line(cx + 2.8, cy - 1.4, cx, cy + 1.6, 1.3, c);
            r.draw_line(cx - 5.4, cy + 1.8, cx - 5.4, cy + 5.0, 1.3, c);
            r.draw_line(cx - 5.4, cy + 5.0, cx + 5.4, cy + 5.0, 1.3, c);
            r.draw_line(cx + 5.4, cy + 1.8, cx + 5.4, cy + 5.0, 1.3, c);
        }
        MenuGlyph::PinTop => {
            // 45-degree tilted pushpin: clear head, angled collar, sharp needle to bottom-left.
            r.draw_line(cx + 0.5, cy - 5.2, cx + 5.2, cy - 0.5, 1.5, c);
            r.draw_line(cx + 1.5, cy - 4.2, cx - 1.6, cy - 1.0, 1.3, c);
            r.draw_line(cx + 4.2, cy - 1.5, cx + 1.0, cy + 1.6, 1.3, c);
            r.draw_line(cx - 2.4, cy - 1.8, cx + 1.8, cy + 2.4, 1.5, c);
            r.draw_line(cx - 0.4, cy + 0.4, cx - 5.0, cy + 5.0, 1.4, c);
        }
        MenuGlyph::MoveMonitor => {
            // Monitor rectangle with stand + right-pointing arrow crossing out of screen.
            r.stroke_rounded_rect(cx - 6.4, cy - 4.6, 10.6, 7.6, 1.6, 1.2, c);
            r.draw_line(cx - 3.0, cy + 4.6, cx + 0.8, cy + 4.6, 1.2, c);
            r.draw_line(cx - 1.2, cy - 0.8, cx + 6.2, cy - 0.8, 1.4, c);
            r.draw_line(cx + 3.6, cy - 3.2, cx + 6.2, cy - 0.8, 1.3, c);
            r.draw_line(cx + 3.6, cy + 1.6, cx + 6.2, cy - 0.8, 1.3, c);
        }
    }
}
