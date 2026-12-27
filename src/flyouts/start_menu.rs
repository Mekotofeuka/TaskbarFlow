use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette, resolve_lnk_target};
use crate::flyouts::search_index::{
    EntryKind, PinnedTile, SearchEntry, SearchFilter, SearchIndex, SearchSort, StartAppsSort,
    StartAppsView, format_file_size, format_unix_date, launch_shell_target, reveal_in_explorer,
};
use crate::flyouts::text_input::{
    TextInputState, get_clipboard_text, run_as_administrator, set_clipboard_text,
};
use crate::flyouts::volume::open_shell_uri;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

const FLYOUT_W: i32 = 696;
const FLYOUT_H: i32 = 584;
const RAIL_W: f32 = 52.0;
const RAIL_EXPANDED_W: f32 = 186.0;
const APPS_W: f32 = 242.0;
const VISIBLE_TILE_ROWS: usize = 4;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SEARCH_BAR_Y: f32 = 14.0;
const SEARCH_BAR_H: f32 = 40.0;
const SEARCH_TEXT_LEFT_PAD: f32 = 38.0;
const SEARCH_TEXT_RIGHT_PAD: f32 = 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerConfirm {
    None,
    Sleep,
    Restart,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailItem {
    Expand,
    Profile,
    Documents,
    Pictures,
    Settings,
    Power,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollColumn {
    Apps,
    Tiles,
    Results,
}

#[derive(Debug, Clone, Copy)]
struct ScrollDragState {
    col: ScrollColumn,
    grab_offset: f32,
}

#[derive(Debug, Clone, Copy)]
struct MiddleScrollState {
    col: ScrollColumn,
    origin_x: f32,
    origin_y: f32,
    cur_y: f32,
    last_tick: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextAction {
    Open,
    RunAsAdmin,
    OpenLocation,
    CopyPath,
}

#[derive(Debug, Clone)]
struct StartContextMenu {
    x: f32,
    y: f32,
    target: String,
    is_uri: bool,
    is_uwp: bool,
    items: Vec<ContextAction>,
}

impl StartContextMenu {
    fn for_item(x: f32, y: f32, target: String, is_uri: bool, is_folder: bool) -> Self {
        let is_uwp = target.to_ascii_lowercase().starts_with("shell:");
        let mut items = vec![ContextAction::Open];
        if !is_uri && !is_uwp && !is_folder {
            items.push(ContextAction::RunAsAdmin);
        }
        if !is_uri && !is_uwp {
            items.push(ContextAction::OpenLocation);
        }
        items.push(ContextAction::CopyPath);
        Self {
            x,
            y,
            target,
            is_uri,
            is_uwp,
            items,
        }
    }

    fn rect(&self, flyout_w: f32, flyout_h: f32) -> (f32, f32, f32, f32) {
        let w = 224.0f32;
        let h = 12.0 + (self.items.len() as f32) * 34.0;
        let x = self.x.clamp(8.0, (flyout_w - w - 8.0).max(8.0));
        let y = self.y.clamp(8.0, (flyout_h - h - 8.0).max(8.0));
        (x, y, w, h)
    }
}

const APPS_ROW_H: f32 = 36.0;
const APPS_LIST_Y: f32 = 88.0;
const FILTER_BAR_Y: f32 = 60.0;
const FILTER_BAR_H: f32 = 28.0;
const RESULTS_LIST_Y: f32 = 96.0;
const RESULTS_ROW_H: f32 = 48.0;
const SEARCH_RESULTS_LIMIT: usize = 80;
const TILES_Y: f32 = 88.0;
const TILE_H: f32 = 106.0;
const TILE_GAP: f32 = 10.0;
const TILE_STRIDE: f32 = TILE_H + TILE_GAP;

const SORT_OPTIONS: [SearchSort; 6] = [
    SearchSort::Relevance,
    SearchSort::Newest,
    SearchSort::Oldest,
    SearchSort::Name,
    SearchSort::Path,
    SearchSort::Size,
];

pub struct StartMenuState {
    pub input: TextInputState,
    pub results: Vec<SearchEntry>,
    pub apps: Vec<SearchEntry>,
    tiles: Vec<PinnedTile>,
    pub selected: usize,
    pub apps_scroll_px: f32,
    pub apps_target_px: f32,
    pub tiles_scroll_px: f32,
    pub tiles_target_px: f32,
    pub results_scroll_px: f32,
    pub results_target_px: f32,
    last_scroll_tick: Instant,
    pub hover_x: i32,
    pub hover_y: i32,
    hover_sig: u64,
    rail_expanded: bool,
    rail_anim: f32,
    power_menu_open: bool,
    pub power_confirm: PowerConfirm,
    pub power_confirm_at: Option<Instant>,
    pub user_name: String,
    pub indexed_count: usize,
    pub search_focused: bool,
    selecting_search: bool,
    scroll_drag: Option<ScrollDragState>,
    middle_scroll: Option<MiddleScrollState>,
    context_menu: Option<StartContextMenu>,
    pub apps_view: StartAppsView,
    pub apps_sort: StartAppsSort,
    apps_view_menu_open: bool,
    pub search_filter: SearchFilter,
    pub search_sort: SearchSort,
    sort_menu_open: bool,
    pub ui_lang_ru: bool,
    last_launched: Option<String>,
}

impl StartMenuState {
    pub fn open_fresh(index: &SearchIndex, cfg: &Config) -> Self {
        let ru = cfg.ui_lang == "ru";
        let apps_view = StartAppsView::from_config(&cfg.start_apps_view);
        let apps_sort = StartAppsSort::from_config(&cfg.start_apps_sort);
        let apps = index.apps_for_view(apps_view, apps_sort, ru);
        let user_name = std::env::var("USERNAME").unwrap_or_else(|_| "User".to_string());
        let mut tiles = index.pinned_tiles();
        if tiles.is_empty() {
            tiles = build_start_tiles(&index.all_apps());
        }
        Self {
            input: TextInputState::new(),
            results: Vec::new(),
            apps,
            tiles,
            selected: 0,
            apps_scroll_px: 0.0,
            apps_target_px: 0.0,
            tiles_scroll_px: 0.0,
            tiles_target_px: 0.0,
            results_scroll_px: 0.0,
            results_target_px: 0.0,
            last_scroll_tick: Instant::now(),
            hover_x: -1,
            hover_y: -1,
            hover_sig: 0,
            rail_expanded: false,
            rail_anim: 0.0,
            power_menu_open: false,
            power_confirm: PowerConfirm::None,
            power_confirm_at: None,
            user_name,
            indexed_count: index.indexed_file_count(),
            search_focused: false,
            selecting_search: false,
            scroll_drag: None,
            middle_scroll: None,
            context_menu: None,
            apps_view,
            apps_sort,
            apps_view_menu_open: false,
            search_filter: SearchFilter::All,
            search_sort: SearchSort::Relevance,
            sort_menu_open: false,
            ui_lang_ru: ru,
            last_launched: None,
        }
    }

    pub fn refresh_apps(&mut self, index: &SearchIndex) {
        self.apps = index.apps_for_view(self.apps_view, self.apps_sort, self.ui_lang_ru);
        self.apps_scroll_px = 0.0;
        self.apps_target_px = 0.0;
        self.selected = 0;
    }

    pub fn take_launched_path(&mut self) -> Option<String> {
        self.last_launched.take()
    }

    /// Pre-queues visible pinned tiles and apps first so the initial viewport paints without waiting for off-screen rows.
    pub fn prewarm_icons(&self, r: &mut FlyoutRenderer) {
        let mut batch: Vec<(String, u32)> = Vec::with_capacity(self.tiles.len() + 48);
        for t in self.tiles.iter().take(12) {
            if !t.icon_path.is_empty() {
                batch.push((t.icon_path.clone(), 34));
            }
        }
        for a in self.apps.iter().take(18) {
            if !a.path.is_empty() {
                batch.push((a.path.clone(), 20));
            }
        }
        for t in self.tiles.iter().skip(12) {
            if !t.icon_path.is_empty() {
                batch.push((t.icon_path.clone(), 34));
            }
        }
        for a in self.apps.iter().skip(18).take(30) {
            if !a.path.is_empty() {
                batch.push((a.path.clone(), 20));
            }
        }
        r.prewarm_icons(batch);
    }

    pub fn query(&self) -> &str {
        &self.input.text
    }

    pub fn is_middle_scrolling(&self) -> bool {
        self.middle_scroll.is_some()
    }

    pub fn wants_caret_timer(&self) -> bool {
        self.search_focused
    }

    pub fn close_context_menu(&mut self) -> bool {
        if self.context_menu.take().is_some() {
            return true;
        }
        if self.sort_menu_open {
            self.sort_menu_open = false;
            return true;
        }
        if self.apps_view_menu_open {
            self.apps_view_menu_open = false;
            return true;
        }
        false
    }

    pub fn desired_size(&self) -> (i32, i32) {
        (FLYOUT_W, FLYOUT_H)
    }

    fn search_text_bounds(w: i32) -> (f32, f32) {
        let content_x = RAIL_W + 10.0;
        let content_w = (w as f32) - content_x - 16.0;
        (
            content_x + SEARCH_TEXT_LEFT_PAD,
            (content_w - SEARCH_TEXT_LEFT_PAD - SEARCH_TEXT_RIGHT_PAD).max(40.0),
        )
    }

    fn apps_viewport_h(&self) -> f32 {
        (FLYOUT_H as f32) - 16.0 - APPS_LIST_Y
    }

    fn max_apps_scroll_px(&self) -> f32 {
        ((self.apps.len() as f32) * APPS_ROW_H - self.apps_viewport_h()).max(0.0)
    }

    fn tiles_viewport_h(&self) -> f32 {
        (VISIBLE_TILE_ROWS as f32) * TILE_H + ((VISIBLE_TILE_ROWS - 1) as f32) * TILE_GAP
    }

    fn max_tiles_scroll_px(&self) -> f32 {
        let total_rows = self.tiles.len().div_ceil(3);
        if total_rows <= VISIBLE_TILE_ROWS {
            return 0.0;
        }
        ((total_rows as f32) * TILE_STRIDE - TILE_GAP - self.tiles_viewport_h()).max(0.0)
    }

    fn results_viewport_h(&self) -> f32 {
        (FLYOUT_H as f32) - 16.0 - RESULTS_LIST_Y
    }

    fn max_results_scroll_px(&self) -> f32 {
        ((self.results.len() as f32) * RESULTS_ROW_H - self.results_viewport_h()).max(0.0)
    }

    fn rail_target(&self) -> f32 {
        if self.rail_expanded { 1.0 } else { 0.0 }
    }

    pub fn is_scrolling(&self) -> bool {
        (self.apps_scroll_px - self.apps_target_px).abs() > 0.35
            || (self.tiles_scroll_px - self.tiles_target_px).abs() > 0.35
            || (self.results_scroll_px - self.results_target_px).abs() > 0.35
            || (self.rail_anim - self.rail_target()).abs() > 0.004
            || self.middle_scroll.is_some()
            || self.scroll_drag.is_some()
    }

    /// Frame-rate independent exponential smoothing + gentle middle-mouse velocity scrolling at 240Hz.
    pub fn tick_scroll(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;

        if let Some(ms) = &mut self.middle_scroll {
            let dt = now
                .saturating_duration_since(ms.last_tick)
                .as_secs_f32()
                .clamp(0.001, 0.04);
            ms.last_tick = now;
            let dy = ms.cur_y - ms.origin_y;
            if dy.abs() > 6.0 {
                let sign = dy.signum();
                let mag = dy.abs() - 6.0;
                // Responsive, controllable curve (55..1150 px/s) with immediate direction reversal.
                let speed = (55.0 + mag * 4.6 + mag * mag * 0.011).min(1150.0);
                let delta = sign * speed * dt;
                match ms.col {
                    ScrollColumn::Apps => {
                        let max_px = self.max_apps_scroll_px();
                        let next = (self.apps_scroll_px + delta).clamp(0.0, max_px);
                        if (next - self.apps_scroll_px).abs() > 0.05 {
                            self.apps_scroll_px = next;
                            self.apps_target_px = next;
                            changed = true;
                        }
                    }
                    ScrollColumn::Tiles => {
                        let max_px = self.max_tiles_scroll_px();
                        let next = (self.tiles_scroll_px + delta).clamp(0.0, max_px);
                        if (next - self.tiles_scroll_px).abs() > 0.05 {
                            self.tiles_scroll_px = next;
                            self.tiles_target_px = next;
                            changed = true;
                        }
                    }
                    ScrollColumn::Results => {
                        let max_px = self.max_results_scroll_px();
                        let next = (self.results_scroll_px + delta).clamp(0.0, max_px);
                        if (next - self.results_scroll_px).abs() > 0.05 {
                            self.results_scroll_px = next;
                            self.results_target_px = next;
                            changed = true;
                        }
                    }
                }
            }
            return changed;
        }

        let dt = now
            .saturating_duration_since(self.last_scroll_tick)
            .as_secs_f32()
            .clamp(0.001, 0.05);
        self.last_scroll_tick = now;
        let factor = 1.0 - (-dt * 24.0).exp();

        let da = self.apps_target_px - self.apps_scroll_px;
        if da.abs() > 0.35 {
            self.apps_scroll_px += da * factor;
            changed = true;
        } else if da != 0.0 {
            self.apps_scroll_px = self.apps_target_px;
            changed = true;
        }

        let dtiles = self.tiles_target_px - self.tiles_scroll_px;
        if dtiles.abs() > 0.35 {
            self.tiles_scroll_px += dtiles * factor;
            changed = true;
        } else if dtiles != 0.0 {
            self.tiles_scroll_px = self.tiles_target_px;
            changed = true;
        }

        let dres = self.results_target_px - self.results_scroll_px;
        if dres.abs() > 0.35 {
            self.results_scroll_px += dres * factor;
            changed = true;
        } else if dres != 0.0 {
            self.results_scroll_px = self.results_target_px;
            changed = true;
        }

        let r_target = self.rail_target();
        let d_rail = r_target - self.rail_anim;
        if d_rail.abs() > 0.004 {
            let rail_factor = 1.0 - (-dt * 20.0).exp();
            self.rail_anim = (self.rail_anim + d_rail * rail_factor).clamp(0.0, 1.0);
            changed = true;
        } else if (self.rail_anim - r_target).abs() > 0.0 {
            self.rail_anim = r_target;
            changed = true;
        }
        changed
    }

    pub fn update_query(&mut self, index: &SearchIndex) {
        self.results = index.query_filtered(
            &self.input.text,
            self.search_filter,
            self.search_sort,
            SEARCH_RESULTS_LIMIT,
        );
        self.selected = 0;
        self.apps_scroll_px = 0.0;
        self.apps_target_px = 0.0;
        self.results_scroll_px = 0.0;
        self.results_target_px = 0.0;
        self.power_menu_open = false;
        self.context_menu = None;
        self.apps_view_menu_open = false;
        self.sort_menu_open = false;
        self.indexed_count = index.indexed_file_count();
    }

    pub fn clear_query(&mut self, index: &SearchIndex) {
        self.input.clear();
        self.search_focused = false;
        self.search_filter = SearchFilter::All;
        self.search_sort = SearchSort::Relevance;
        self.sort_menu_open = false;
        self.update_query(index);
    }

    pub fn sync_search_scroll(&mut self, r: &FlyoutRenderer, w: i32) {
        let (_, text_w) = Self::search_text_bounds(w);
        let caret_x = r.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
        self.input.ensure_caret_visible(caret_x, text_w);
    }

    pub fn on_char(&mut self, ch: char, index: &SearchIndex) -> bool {
        // Backspace (0x08), Ctrl+Backspace (0x7f), and Ctrl shortcuts (< 0x20) are handled in on_key_down.
        if ch.is_control() || ch == '\x7f' {
            return false;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if self.input.insert_str(s) {
            self.search_focused = true;
            self.update_query(index);
            return true;
        }
        false
    }

    /// Handles navigation, selection, editing, and clipboard shortcuts inside Start search box.
    /// Returns true if the menu should redraw.
    pub fn on_key_down(
        &mut self,
        vk: u16,
        ctrl: bool,
        shift: bool,
        index: &SearchIndex,
    ) -> bool {
        const VK_BACK: u16 = 0x08;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_RIGHT: u16 = 0x27;
        const VK_DELETE: u16 = 0x2E;
        const VK_A: u16 = 0x41;
        const VK_C: u16 = 0x43;
        const VK_V: u16 = 0x56;
        const VK_X: u16 = 0x58;

        match vk {
            VK_BACK => {
                if self.input.backspace(ctrl) {
                    self.update_query(index);
                    return true;
                }
                false
            }
            VK_DELETE => {
                if self.input.delete(ctrl) {
                    self.update_query(index);
                    return true;
                }
                false
            }
            VK_LEFT => self.input.move_left(shift, ctrl),
            VK_RIGHT => self.input.move_right(shift, ctrl),
            VK_HOME => self.input.move_home(shift),
            VK_END => self.input.move_end(shift),
            VK_A if ctrl => self.input.select_all(),
            VK_C if ctrl => {
                let sel = self.input.selected_text();
                if !sel.is_empty() {
                    set_clipboard_text(sel);
                }
                false
            }
            VK_X if ctrl => {
                let sel = self.input.selected_text().to_string();
                if !sel.is_empty() {
                    set_clipboard_text(&sel);
                    if self.input.delete_selection() {
                        self.update_query(index);
                        return true;
                    }
                }
                false
            }
            VK_V if ctrl => {
                if let Some(clip) = get_clipboard_text()
                    && self.input.insert_str(&clip)
                {
                    self.search_focused = true;
                    self.update_query(index);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    pub fn move_selection(&mut self, delta: i32) -> bool {
        let len = if self.input.text.trim().is_empty() {
            self.apps.len()
        } else {
            self.results.len()
        };
        if len == 0 {
            return false;
        }
        let next = (self.selected as i32 + delta).clamp(0, (len - 1) as i32) as usize;
        if next != self.selected {
            self.selected = next;
            if self.input.text.trim().is_empty() {
                let row_top = (self.selected as f32) * APPS_ROW_H;
                let row_bot = row_top + APPS_ROW_H;
                let view_h = self.apps_viewport_h();
                if row_top < self.apps_target_px {
                    self.apps_target_px = row_top;
                    self.last_scroll_tick = Instant::now();
                } else if row_bot > self.apps_target_px + view_h {
                    self.apps_target_px = (row_bot - view_h).clamp(0.0, self.max_apps_scroll_px());
                    self.last_scroll_tick = Instant::now();
                }
            } else {
                let row_top = (self.selected as f32) * RESULTS_ROW_H;
                let row_bot = row_top + RESULTS_ROW_H;
                let view_h = self.results_viewport_h();
                if row_top < self.results_target_px {
                    self.results_target_px = row_top;
                    self.last_scroll_tick = Instant::now();
                } else if row_bot > self.results_target_px + view_h {
                    self.results_target_px = (row_bot - view_h).clamp(0.0, self.max_results_scroll_px());
                    self.last_scroll_tick = Instant::now();
                }
            }
            return true;
        }
        false
    }

    pub fn launch_selected(&mut self, reveal_folder: bool) -> bool {
        let item = if self.input.text.trim().is_empty() {
            self.apps.get(self.selected)
        } else {
            self.results.get(self.selected)
        };
        let Some(entry) = item.cloned() else {
            return false;
        };
        if !reveal_folder {
            self.last_launched = Some(entry.path.clone());
        }
        launch_entry(&entry, reveal_folder);
        true
    }

    pub fn on_wheel(&mut self, delta: i32) -> bool {
        if delta == 0 || self.context_menu.is_some() || self.apps_view_menu_open || self.sort_menu_open {
            return false;
        }
        let was_scrolling = self.is_scrolling();
        let notches = (delta as f32) / 120.0;
        if !self.input.text.trim().is_empty() {
            let max_px = self.max_results_scroll_px();
            let next = (self.results_target_px - notches * (RESULTS_ROW_H * 2.5)).clamp(0.0, max_px);
            if (next - self.results_target_px).abs() > 0.1 {
                self.results_target_px = next;
                if !was_scrolling {
                    self.last_scroll_tick = Instant::now();
                }
                return true;
            }
            return false;
        }
        let tiles_split_x = RAIL_W + 10.0 + APPS_W + 8.0;
        if (self.hover_x as f32) >= tiles_split_x {
            let max_px = self.max_tiles_scroll_px();
            let next = (self.tiles_target_px - notches * TILE_STRIDE).clamp(0.0, max_px);
            if (next - self.tiles_target_px).abs() > 0.1 {
                self.tiles_target_px = next;
                if !was_scrolling {
                    self.last_scroll_tick = Instant::now();
                }
                return true;
            }
            return false;
        }
        let max_px = self.max_apps_scroll_px();
        let next = (self.apps_target_px - notches * (APPS_ROW_H * 2.5)).clamp(0.0, max_px);
        if (next - self.apps_target_px).abs() > 0.1 {
            self.apps_target_px = next;
            if !was_scrolling {
                self.last_scroll_tick = Instant::now();
            }
            return true;
        }
        false
    }

    fn apps_scrollbar_metrics(&self) -> Option<(f32, f32, f32, f32, f32)> {
        let max_px = self.max_apps_scroll_px();
        if max_px <= 1.0 {
            return None;
        }
        let list_h = self.apps_viewport_h();
        let total_h = (self.apps.len() as f32) * APPS_ROW_H;
        let thumb_h = ((list_h / total_h) * list_h).clamp(24.0, list_h);
        let frac = (self.apps_scroll_px / max_px).clamp(0.0, 1.0);
        let thumb_y = APPS_LIST_Y + frac * (list_h - thumb_h);
        let bar_x = RAIL_W + 10.0 + APPS_W + 2.0;
        Some((bar_x, APPS_LIST_Y, list_h, thumb_y, thumb_h))
    }

    fn tiles_scrollbar_metrics(&self, w: i32) -> Option<(f32, f32, f32, f32, f32)> {
        let max_px = self.max_tiles_scroll_px();
        if max_px <= 1.0 {
            return None;
        }
        let total_rows = self.tiles.len().div_ceil(3);
        let view_h = self.tiles_viewport_h();
        let total_h = (total_rows as f32) * TILE_STRIDE - TILE_GAP;
        let thumb_h = ((view_h / total_h) * view_h).clamp(28.0, view_h);
        let frac = (self.tiles_scroll_px / max_px).clamp(0.0, 1.0);
        let thumb_y = TILES_Y + frac * (view_h - thumb_h);
        let bar_x = (w as f32) - 12.0;
        Some((bar_x, TILES_Y, view_h, thumb_y, thumb_h))
    }

    fn results_scrollbar_metrics(&self, w: i32) -> Option<(f32, f32, f32, f32, f32)> {
        let max_px = self.max_results_scroll_px();
        if max_px <= 1.0 {
            return None;
        }
        let list_h = self.results_viewport_h();
        let total_h = (self.results.len() as f32) * RESULTS_ROW_H;
        let thumb_h = ((list_h / total_h) * list_h).clamp(24.0, list_h);
        let frac = (self.results_scroll_px / max_px).clamp(0.0, 1.0);
        let thumb_y = RESULTS_LIST_Y + frac * (list_h - thumb_h);
        let bar_x = (w as f32) - 12.0;
        Some((bar_x, RESULTS_LIST_Y, list_h, thumb_y, thumb_h))
    }

    fn apply_scrollbar_drag(&mut self, col: ScrollColumn, grab_offset: f32, y: f32, w: i32) {
        let (track_y, track_h, thumb_h, max_px) = match col {
            ScrollColumn::Apps => {
                let Some((_, ty, th, _, thumb_h)) = self.apps_scrollbar_metrics() else {
                    return;
                };
                (ty, th, thumb_h, self.max_apps_scroll_px())
            }
            ScrollColumn::Tiles => {
                let Some((_, ty, th, _, thumb_h)) = self.tiles_scrollbar_metrics(w) else {
                    return;
                };
                (ty, th, thumb_h, self.max_tiles_scroll_px())
            }
            ScrollColumn::Results => {
                let Some((_, ty, th, _, thumb_h)) = self.results_scrollbar_metrics(w) else {
                    return;
                };
                (ty, th, thumb_h, self.max_results_scroll_px())
            }
        };
        let travel = (track_h - thumb_h).max(1.0);
        let frac = ((y - grab_offset - track_y) / travel).clamp(0.0, 1.0);
        let px = frac * max_px;
        match col {
            ScrollColumn::Apps => {
                self.apps_scroll_px = px;
                self.apps_target_px = px;
            }
            ScrollColumn::Tiles => {
                self.tiles_scroll_px = px;
                self.tiles_target_px = px;
            }
            ScrollColumn::Results => {
                self.results_scroll_px = px;
                self.results_target_px = px;
            }
        }
    }

    fn apps_view_btn_rect() -> (f32, f32, f32, f32) {
        (RAIL_W + 10.0, 58.0, 172.0, 24.0)
    }

    fn apps_sort_btn_rect() -> (f32, f32, f32, f32) {
        (RAIL_W + 10.0 + 176.0, 58.0, 66.0, 24.0)
    }

    fn apps_view_menu_rect() -> (f32, f32, f32, f32) {
        let h = 12.0 + (StartAppsView::ALL.len() as f32) * 32.0;
        (RAIL_W + 10.0, 84.0, 188.0, h)
    }

    fn filter_chip_rects(content_x: f32, ru: bool) -> [(SearchFilter, f32, f32); 4] {
        let specs: [(SearchFilter, f32); 4] = if ru {
            [
                (SearchFilter::All, 46.0),
                (SearchFilter::Apps, 98.0),
                (SearchFilter::Folders, 62.0),
                (SearchFilter::Files, 62.0),
            ]
        } else {
            [
                (SearchFilter::All, 40.0),
                (SearchFilter::Apps, 56.0),
                (SearchFilter::Folders, 68.0),
                (SearchFilter::Files, 52.0),
            ]
        };
        let mut x = content_x;
        let mut out = [(SearchFilter::All, 0.0, 0.0); 4];
        for (i, (f, w)) in specs.into_iter().enumerate() {
            out[i] = (f, x, w);
            x += w + 6.0;
        }
        out
    }

    fn sort_btn_rect(content_x: f32, content_w: f32) -> (f32, f32, f32, f32) {
        let w = 156.0;
        (content_x + content_w - w, FILTER_BAR_Y + 1.0, w, 26.0)
    }

    fn sort_menu_rect(content_x: f32, content_w: f32) -> (f32, f32, f32, f32) {
        let w = 168.0;
        let h = 12.0 + (SORT_OPTIONS.len() as f32) * 30.0;
        (content_x + content_w - w, FILTER_BAR_Y + FILTER_BAR_H + 2.0, w, h)
    }

    fn compute_hover_sig(&self, w: i32) -> u64 {
        let wf = w as f32;
        let hf = FLYOUT_H as f32;
        let xf = self.hover_x as f32;
        let yf = self.hover_y as f32;

        if let Some(menu) = &self.context_menu {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            if xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 34.0).max(0.0) as u64;
                return 0x1000 | idx;
            }
            return 0x10FF;
        }
        if self.apps_view_menu_open {
            let (mx, my, mw, mh) = Self::apps_view_menu_rect();
            if xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 32.0).max(0.0) as u64;
                return 0x1800 | idx;
            }
            return 0x18FF;
        }
        let content_x = RAIL_W + 10.0;
        let content_w = wf - content_x - 16.0;
        if self.sort_menu_open {
            let (mx, my, mw, mh) = Self::sort_menu_rect(content_x, content_w);
            if xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 30.0).max(0.0) as u64;
                return 0x1900 | idx;
            }
            return 0x19FF;
        }
        if self.power_menu_open {
            let (px, py, pw, ph) = self.power_popup_rect(FLYOUT_H);
            if xf >= px && xf <= px + pw && yf >= py && yf <= py + ph {
                let idx = ((yf - (py + 8.0)) / 36.0).max(0.0) as u64;
                return 0x2000 | idx;
            }
        }
        let rail_w = RAIL_W + (RAIL_EXPANDED_W - RAIL_W) * self.rail_anim;
        if xf >= 6.0 && xf <= rail_w - 6.0 {
            for (i, (_, ry)) in self.rail_slots(FLYOUT_H).iter().enumerate() {
                if yf >= *ry && yf <= *ry + 42.0 {
                    return 0x3000 | (i as u64);
                }
            }
        }
        if !self.input.text.is_empty()
            && xf >= content_x + content_w - 34.0
            && xf <= content_x + content_w
            && yf >= SEARCH_BAR_Y
            && yf <= SEARCH_BAR_Y + SEARCH_BAR_H
        {
            return 0x3F01;
        }
        if self.input.text.trim().is_empty() {
            let (vx, vy, vw, vh) = Self::apps_view_btn_rect();
            if xf >= vx && xf <= vx + vw && yf >= vy && yf <= vy + vh {
                return 0x4101;
            }
            let (sx, sy, sw, sh) = Self::apps_sort_btn_rect();
            if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                return 0x4102;
            }
            if let Some((bx, ty, th, _, _)) = self.apps_scrollbar_metrics()
                && xf >= bx - 4.0 && xf <= bx + 8.0 && yf >= ty && yf <= ty + th
            {
                return 0x4001;
            }
            if let Some((bx, ty, th, _, _)) = self.tiles_scrollbar_metrics(w)
                && xf >= bx - 6.0 && xf <= bx + 10.0 && yf >= ty && yf <= ty + th
            {
                return 0x4002;
            }
            let list_bot = hf - 16.0;
            if xf >= content_x && xf <= content_x + APPS_W && yf >= APPS_LIST_Y && yf < list_bot {
                let row = ((yf - APPS_LIST_Y + self.apps_scroll_px) / APPS_ROW_H).max(0.0) as u64;
                return 0x5000 | row;
            }
            let tiles_x = content_x + APPS_W + 16.0;
            let tiles_w = wf - tiles_x - 22.0;
            let tile_w = (tiles_w - TILE_GAP * 2.0) / 3.0;
            if xf >= tiles_x && xf <= tiles_x + tiles_w && yf >= TILES_Y && yf <= TILES_Y + self.tiles_viewport_h() {
                let vy = yf - TILES_Y + self.tiles_scroll_px;
                let row = (vy / TILE_STRIDE).max(0.0) as u64;
                let col = ((xf - tiles_x) / (tile_w + TILE_GAP)).max(0.0) as u64;
                return 0x6000 | (row << 3) | (col & 7);
            }
        } else {
            for (i, (_, cx, cw)) in Self::filter_chip_rects(content_x, self.ui_lang_ru).iter().enumerate() {
                if xf >= *cx && xf <= *cx + *cw && yf >= FILTER_BAR_Y && yf <= FILTER_BAR_Y + FILTER_BAR_H {
                    return 0x4200 | (i as u64);
                }
            }
            let (sx, sy, sw, sh) = Self::sort_btn_rect(content_x, content_w);
            if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                return 0x4210;
            }
            if let Some((bx, ty, th, _, _)) = self.results_scrollbar_metrics(w)
                && xf >= bx - 6.0 && xf <= bx + 10.0 && yf >= ty && yf <= ty + th
            {
                return 0x4003;
            }
            if xf >= content_x && xf <= content_x + content_w && yf >= RESULTS_LIST_Y && yf < hf - 16.0 {
                let row = ((yf - RESULTS_LIST_Y + self.results_scroll_px) / RESULTS_ROW_H).max(0.0) as u64;
                return 0x7000 | row;
            }
        }
        0
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, w: i32, r: Option<&FlyoutRenderer>) -> bool {
        self.hover_x = x;
        self.hover_y = y;

        if self.selecting_search
            && let Some(renderer) = r
        {
            let (text_x, text_w) = Self::search_text_bounds(w);
            let rel_x = (x as f32) - text_x + self.input.scroll_x;
            let idx = renderer.hit_test_text_char(&self.input.text, rel_x, FontKind::BodyBold);
            self.input.set_caret(idx, true);
            let caret_x = renderer.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
            self.input.ensure_caret_visible(caret_x, text_w);
            return true;
        }

        if let Some(drag) = self.scroll_drag {
            self.apply_scrollbar_drag(drag.col, drag.grab_offset, y as f32, w);
            return true;
        }

        if let Some(ms) = &mut self.middle_scroll {
            ms.cur_y = y as f32;
            return false;
        }

        let sig = self.compute_hover_sig(w);
        if sig != self.hover_sig {
            self.hover_sig = sig;
            return true;
        }
        false
    }

    pub fn on_middle_down(&mut self, x: i32, y: i32, w: i32) -> StartAction {
        if self.rail_expanded || self.power_menu_open {
            return StartAction::None;
        }
        self.context_menu = None;
        let xf = x as f32;
        let yf = y as f32;
        let col = if !self.input.text.trim().is_empty() {
            if yf >= RESULTS_LIST_Y
                && xf >= RAIL_W + 6.0
                && xf <= (w as f32) - 4.0
                && self.max_results_scroll_px() > 1.0
            {
                Some(ScrollColumn::Results)
            } else {
                None
            }
        } else if yf >= APPS_LIST_Y {
            let tiles_split_x = RAIL_W + 10.0 + APPS_W + 8.0;
            if xf >= tiles_split_x && xf <= (w as f32) - 4.0 && self.max_tiles_scroll_px() > 1.0 {
                Some(ScrollColumn::Tiles)
            } else if xf >= RAIL_W + 6.0 && xf < tiles_split_x && self.max_apps_scroll_px() > 1.0 {
                Some(ScrollColumn::Apps)
            } else {
                None
            }
        } else {
            None
        };
        let Some(col) = col else {
            return StartAction::None;
        };
        self.middle_scroll = Some(MiddleScrollState {
            col,
            origin_x: xf,
            origin_y: yf,
            cur_y: yf,
            last_tick: Instant::now(),
        });
        StartAction::CaptureRedraw
    }

    pub fn on_middle_up(&mut self) -> StartAction {
        if self.middle_scroll.take().is_some() {
            return StartAction::ReleaseRedraw;
        }
        StartAction::None
    }

    pub fn on_mouse_up(&mut self) -> StartAction {
        let was_capturing = self.selecting_search || self.scroll_drag.take().is_some();
        self.selecting_search = false;
        if was_capturing {
            return StartAction::ReleaseRedraw;
        }
        StartAction::None
    }

    pub fn is_over_search_bar_at(&self, x: i32, y: i32, w: i32) -> bool {
        let content_x = RAIL_W + 10.0;
        let content_w = (w as f32) - content_x - 16.0;
        let xf = x as f32;
        let yf = y as f32;
        !self.rail_expanded
            && !self.power_menu_open
            && self.context_menu.is_none()
            && xf >= content_x
            && xf <= content_x + content_w
            && yf >= SEARCH_BAR_Y
            && yf <= SEARCH_BAR_Y + SEARCH_BAR_H
    }

    #[cfg(test)]
    pub fn is_over_search_bar(&self, w: i32) -> bool {
        self.is_over_search_bar_at(self.hover_x, self.hover_y, w)
    }

    fn rail_slots(&self, h: i32) -> [(RailItem, f32); 6] {
        let hf = h as f32;
        let step = 46.0;
        let base = hf - 14.0 - step;
        [
            (RailItem::Expand, 14.0),
            (RailItem::Profile, base - step * 4.0),
            (RailItem::Documents, base - step * 3.0),
            (RailItem::Pictures, base - step * 2.0),
            (RailItem::Settings, base - step),
            (RailItem::Power, base),
        ]
    }

    fn power_popup_rect(&self, h: i32) -> (f32, f32, f32, f32) {
        let pw = 188.0;
        let ph = 124.0;
        let px = 8.0;
        let py = (h as f32) - 14.0 - 46.0 - ph - 8.0;
        (px, py, pw, ph)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_mouse_down(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        right: bool,
        dbl: bool,
        shift: bool,
        r: Option<&FlyoutRenderer>,
    ) -> StartAction {
        let wf = w as f32;
        let hf = h as f32;
        let xf = x as f32;
        let yf = y as f32;

        if self.middle_scroll.take().is_some() {
            return StartAction::ReleaseRedraw;
        }

        let content_x_chk = RAIL_W + 10.0;
        let content_w_chk = wf - content_x_chk - 16.0;
        let in_search_bar = !right
            && xf >= content_x_chk
            && xf <= content_x_chk + content_w_chk
            && yf >= SEARCH_BAR_Y
            && yf <= SEARCH_BAR_Y + SEARCH_BAR_H;
        if !in_search_bar && self.input.text.is_empty() {
            self.search_focused = false;
        }

        if self
            .power_confirm_at
            .is_some_and(|t| t.elapsed().as_secs() >= 4)
        {
            self.power_confirm = PowerConfirm::None;
            self.power_confirm_at = None;
        }

        // 0. Context menu has highest hit priority when open.
        if let Some(menu) = self.context_menu.clone() {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            if !right && xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let rel_y = yf - (my + 6.0);
                let idx = (rel_y / 34.0) as usize;
                self.context_menu = None;
                if let Some(&act) = menu.items.get(idx) {
                    if act == ContextAction::Open && !menu.is_uri {
                        self.last_launched = Some(menu.target.clone());
                    }
                    return execute_context_action(&menu, act);
                }
                return StartAction::Redraw;
            }
            self.context_menu = None;
            if !right {
                return StartAction::Redraw;
            }
        }

        // 0.2. Apps view dropdown menu
        if self.apps_view_menu_open {
            let (mx, my, mw, mh) = Self::apps_view_menu_rect();
            if !right && xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 32.0) as usize;
                self.apps_view_menu_open = false;
                if let Some(&view) = StartAppsView::ALL.get(idx) {
                    self.apps_view = view;
                    return StartAction::SaveStartPrefs;
                }
                return StartAction::Redraw;
            }
            self.apps_view_menu_open = false;
            if !right {
                return StartAction::Redraw;
            }
        }

        // 0.3. Search sort dropdown menu
        if self.sort_menu_open {
            let (mx, my, mw, mh) = Self::sort_menu_rect(content_x_chk, content_w_chk);
            if !right && xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 30.0) as usize;
                self.sort_menu_open = false;
                if let Some(&sort) = SORT_OPTIONS.get(idx) {
                    self.search_sort = sort;
                    return StartAction::Requery;
                }
                return StartAction::Redraw;
            }
            self.sort_menu_open = false;
            if !right {
                return StartAction::Redraw;
            }
        }

        // 1. Power popup menu has next priority when open.
        if self.power_menu_open {
            let (px, py, pw, ph) = self.power_popup_rect(h);
            if xf >= px && xf <= px + pw && yf >= py && yf <= py + ph {
                let rel_y = yf - (py + 8.0);
                let idx = (rel_y / 36.0) as i32;
                let kind = match idx {
                    0 => Some(PowerConfirm::Sleep),
                    1 => Some(PowerConfirm::Restart),
                    2 => Some(PowerConfirm::Shutdown),
                    _ => None,
                };
                if let Some(k) = kind {
                    return self.handle_power_click(k);
                }
                return StartAction::None;
            } else {
                self.power_menu_open = false;
                self.power_confirm = PowerConfirm::None;
                self.power_confirm_at = None;
            }
        }

        // 2. Left vertical Windows 10 rail.
        let active_rail_w = RAIL_W + (RAIL_EXPANDED_W - RAIL_W) * self.rail_anim;
        if !right && xf >= 6.0 && xf <= active_rail_w - 4.0 {
            for (item, ry) in self.rail_slots(h) {
                if yf >= ry && yf <= ry + 42.0 {
                    match item {
                        RailItem::Expand => {
                            if !self.is_scrolling() {
                                self.last_scroll_tick = Instant::now();
                            }
                            self.rail_expanded = !self.rail_expanded;
                            self.apps_view_menu_open = false;
                            self.sort_menu_open = false;
                            return StartAction::Redraw;
                        }
                        RailItem::Profile => {
                            open_shell_uri("ms-settings:yourinfo");
                            return StartAction::Close;
                        }
                        RailItem::Documents => {
                            open_user_folder("Documents");
                            return StartAction::Close;
                        }
                        RailItem::Pictures => {
                            open_user_folder("Pictures");
                            return StartAction::Close;
                        }
                        RailItem::Settings => {
                            open_shell_uri("ms-settings:");
                            return StartAction::Close;
                        }
                        RailItem::Power => {
                            self.power_menu_open = !self.power_menu_open;
                            self.power_confirm = PowerConfirm::None;
                            self.power_confirm_at = None;
                            return StartAction::Redraw;
                        }
                    }
                }
            }
        }

        if self.rail_expanded && xf > active_rail_w {
            if !self.is_scrolling() {
                self.last_scroll_tick = Instant::now();
            }
            self.rail_expanded = false;
        }

        let content_x = RAIL_W + 10.0;
        let content_w = wf - content_x - 16.0;

        // 2.5. Search bar click / clear `×` button / double-click / drag selection.
        if !right
            && xf >= content_x
            && xf <= content_x + content_w
            && yf >= SEARCH_BAR_Y
            && yf <= SEARCH_BAR_Y + SEARCH_BAR_H
        {
            if !self.input.text.is_empty() && xf >= content_x + content_w - 34.0 {
                return StartAction::ClearSearch;
            }
            self.search_focused = true;
            let (text_x, text_w) = Self::search_text_bounds(w);
            let rel_x = xf - text_x + self.input.scroll_x;
            let hit_char = r
                .map(|ren| ren.hit_test_text_char(&self.input.text, rel_x, FontKind::BodyBold))
                .unwrap_or_else(|| self.input.char_len());
            if dbl {
                self.input.select_word_at(hit_char);
                self.selecting_search = false;
                return StartAction::Redraw;
            }
            self.input.set_caret(hit_char, shift);
            if let Some(ren) = r {
                let caret_x = ren.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
                self.input.ensure_caret_visible(caret_x, text_w);
            }
            self.selecting_search = true;
            return StartAction::CaptureRedraw;
        }

        if self.input.text.trim().is_empty() {
            // 2.7. Left column view selector + sort toggle (persisted to config.toml)
            if !right {
                let (vx, vy, vw, vh) = Self::apps_view_btn_rect();
                if xf >= vx && xf <= vx + vw && yf >= vy && yf <= vy + vh {
                    self.apps_view_menu_open = !self.apps_view_menu_open;
                    return StartAction::Redraw;
                }
                let (sx, sy, sw, sh) = Self::apps_sort_btn_rect();
                if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                    self.apps_sort = self.apps_sort.next();
                    return StartAction::SaveStartPrefs;
                }
            }

            // 2.8. Scrollbar thumb drag & track click for All Apps and Start Screen Tiles.
            if !right {
                if let Some((bx, ty, th, thumb_y, thumb_h)) = self.apps_scrollbar_metrics()
                    && xf >= bx - 4.0
                    && xf <= bx + 8.0
                    && yf >= ty
                    && yf <= ty + th
                {
                    let grab_offset = if yf >= thumb_y && yf <= thumb_y + thumb_h {
                        yf - thumb_y
                    } else {
                        thumb_h * 0.5
                    };
                    self.scroll_drag = Some(ScrollDragState {
                        col: ScrollColumn::Apps,
                        grab_offset,
                    });
                    self.apply_scrollbar_drag(ScrollColumn::Apps, grab_offset, yf, w);
                    return StartAction::CaptureRedraw;
                }
                if let Some((bx, ty, th, thumb_y, thumb_h)) = self.tiles_scrollbar_metrics(w)
                    && xf >= bx - 6.0
                    && xf <= bx + 10.0
                    && yf >= ty
                    && yf <= ty + th
                {
                    let grab_offset = if yf >= thumb_y && yf <= thumb_y + thumb_h {
                        yf - thumb_y
                    } else {
                        thumb_h * 0.5
                    };
                    self.scroll_drag = Some(ScrollDragState {
                        col: ScrollColumn::Tiles,
                        grab_offset,
                    });
                    self.apply_scrollbar_drag(ScrollColumn::Tiles, grab_offset, yf, w);
                    return StartAction::CaptureRedraw;
                }
            }

            // 3. Middle column: All Apps smooth-scrolled list
            let apps_x = content_x;
            let apps_w = 242.0;
            let list_y = APPS_LIST_Y;
            let list_bot = hf - 16.0;
            if xf >= apps_x && xf <= apps_x + apps_w && yf >= list_y && yf < list_bot {
                let virtual_y = yf - list_y + self.apps_scroll_px;
                if virtual_y >= 0.0 {
                    let idx = (virtual_y / APPS_ROW_H) as usize;
                    if let Some(app) = self.apps.get(idx) {
                        if right {
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                app.path.clone(),
                                false,
                                app.kind == EntryKind::Folder,
                            ));
                            return StartAction::Redraw;
                        }
                        let app_clone = app.clone();
                        self.last_launched = Some(app_clone.path.clone());
                        launch_entry(&app_clone, false);
                        return StartAction::Close;
                    }
                }
            }

            // 4. Right column: Start Screen Tiles (smooth-scrolled 3-column grid)
            let tiles_x = apps_x + APPS_W + 16.0;
            let tiles_w = wf - tiles_x - 22.0;
            let tile_w = (tiles_w - TILE_GAP * 2.0) / 3.0;
            let tiles_bot = TILES_Y + self.tiles_viewport_h();
            if xf >= tiles_x && xf <= tiles_x + tiles_w && yf >= TILES_Y && yf <= tiles_bot {
                let vy = yf - TILES_Y + self.tiles_scroll_px;
                if vy >= 0.0 {
                    let row = (vy / TILE_STRIDE) as usize;
                    let in_row_y = vy - (row as f32) * TILE_STRIDE;
                    let rel_x = xf - tiles_x;
                    let col = (rel_x / (tile_w + TILE_GAP)) as usize;
                    let in_col_x = rel_x - (col as f32) * (tile_w + TILE_GAP);
                    if col < 3 && in_row_y <= TILE_H && in_col_x <= tile_w {
                        let idx = row * 3 + col;
                        if let Some(tile) = self.tiles.get(idx) {
                            if right {
                                self.context_menu = Some(StartContextMenu::for_item(
                                    xf,
                                    yf,
                                    tile.target.clone(),
                                    tile.is_uri,
                                    false,
                                ));
                                return StartAction::Redraw;
                            }
                            let tile_clone = tile.clone();
                            if !tile_clone.is_uri {
                                self.last_launched = Some(tile_clone.target.clone());
                            }
                            launch_tile(&tile_clone, false);
                            return StartAction::Close;
                        }
                    }
                }
            }
        } else {
            // Filter chips + sort selector bar
            if !right {
                for (flt, cx, cw) in Self::filter_chip_rects(content_x, self.ui_lang_ru) {
                    if xf >= cx && xf <= cx + cw && yf >= FILTER_BAR_Y && yf <= FILTER_BAR_Y + FILTER_BAR_H {
                        if self.search_filter != flt {
                            self.search_filter = flt;
                            self.sort_menu_open = false;
                            return StartAction::Requery;
                        }
                        return StartAction::Redraw;
                    }
                }
                let (sx, sy, sw, sh) = Self::sort_btn_rect(content_x, content_w);
                if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                    self.sort_menu_open = !self.sort_menu_open;
                    return StartAction::Redraw;
                }
            }

            // Scrollbar thumb drag & track click for Search Results
            if !right
                && let Some((bx, ty, th, thumb_y, thumb_h)) = self.results_scrollbar_metrics(w)
                && xf >= bx - 6.0
                && xf <= bx + 10.0
                && yf >= ty
                && yf <= ty + th
            {
                let grab_offset = if yf >= thumb_y && yf <= thumb_y + thumb_h {
                    yf - thumb_y
                } else {
                    thumb_h * 0.5
                };
                self.scroll_drag = Some(ScrollDragState {
                    col: ScrollColumn::Results,
                    grab_offset,
                });
                self.apply_scrollbar_drag(ScrollColumn::Results, grab_offset, yf, w);
                return StartAction::CaptureRedraw;
            }

            // Live Rust search results (scrollable up to 60 matches)
            let list_bot = hf - 16.0;
            let row_w = if self.results_scrollbar_metrics(w).is_some() {
                content_w - 10.0
            } else {
                content_w
            };
            if xf >= content_x && xf <= content_x + row_w && yf >= RESULTS_LIST_Y && yf < list_bot {
                let virtual_y = yf - RESULTS_LIST_Y + self.results_scroll_px;
                if virtual_y >= 0.0 {
                    let row = (virtual_y / RESULTS_ROW_H) as usize;
                    if let Some(entry) = self.results.get(row) {
                        if right {
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                entry.path.clone(),
                                false,
                                entry.kind == EntryKind::Folder,
                            ));
                            return StartAction::Redraw;
                        }
                        let entry_clone = entry.clone();
                        self.last_launched = Some(entry_clone.path.clone());
                        launch_entry(&entry_clone, false);
                        return StartAction::Close;
                    }
                }
            }
        }

        StartAction::Redraw
    }

    fn handle_power_click(&mut self, kind: PowerConfirm) -> StartAction {
        if self.power_confirm == kind {
            self.power_confirm = PowerConfirm::None;
            self.power_confirm_at = None;
            self.power_menu_open = false;
            execute_power_action(kind);
            StartAction::Close
        } else {
            self.power_confirm = kind;
            self.power_confirm_at = Some(Instant::now());
            StartAction::Redraw
        }
    }

    pub fn render(&self, r: &mut FlyoutRenderer, cfg: &Config, w: i32, h: i32) {
        let pal = r.palette(cfg);
        let ru = cfg.ui_lang == "ru";
        let wf = w as f32;
        let hf = h as f32;

        let content_x = RAIL_W + 10.0;
        let content_w = wf - content_x - 16.0;

        // 1. Top Search Bar (full interactive text input: blinking caret, selection, shortcuts)
        r.fill_rounded_rect(content_x, SEARCH_BAR_Y, content_w, SEARCH_BAR_H, 12.0, pal.card_active);
        r.stroke_rounded_rect(content_x, SEARCH_BAR_Y, content_w, SEARCH_BAR_H, 12.0, 1.1, pal.accent);
        draw_search_glyph(r, content_x + 20.0, SEARCH_BAR_Y + 20.0, pal.accent);

        let (text_x, text_w) = Self::search_text_bounds(w);
        r.push_clip(text_x - 2.0, SEARCH_BAR_Y + 2.0, text_w + 4.0, SEARCH_BAR_H - 4.0);
        if self.input.text.is_empty() {
            let placeholder = if ru {
                "Поиск программ и файлов (RU↔EN, опечатки)..."
            } else {
                "Search apps and files (fuzzy + RU↔EN)..."
            };
            r.draw_text(
                placeholder,
                text_x + 3.0,
                SEARCH_BAR_Y,
                text_w - 3.0,
                SEARCH_BAR_H,
                FontKind::Body,
                TextAlign::Left,
                pal.muted,
            );
            if self.search_focused && self.input.is_caret_visible() {
                r.draw_line(
                    text_x + 0.5,
                    SEARCH_BAR_Y + 9.0,
                    text_x + 0.5,
                    SEARCH_BAR_Y + SEARCH_BAR_H - 9.0,
                    1.6,
                    pal.accent,
                );
            }
        } else {
            if let Some((sel_s, sel_e)) = self.input.selection_range() {
                let x1 = r.measure_text_x(&self.input.text, sel_s, FontKind::BodyBold) - self.input.scroll_x;
                let x2 = r.measure_text_x(&self.input.text, sel_e, FontKind::BodyBold) - self.input.scroll_x;
                let sw = (x2 - x1).max(2.0);
                r.fill_rounded_rect(text_x + x1, SEARCH_BAR_Y + 7.0, sw, SEARCH_BAR_H - 14.0, 4.0, pal.accent_soft);
            }
            r.draw_text(
                &self.input.text,
                text_x - self.input.scroll_x,
                SEARCH_BAR_Y,
                4096.0,
                SEARCH_BAR_H,
                FontKind::BodyBold,
                TextAlign::Left,
                pal.text,
            );
            if self.search_focused && self.input.is_caret_visible() {
                let cx = text_x
                    + r.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold)
                    - self.input.scroll_x;
                r.draw_line(
                    cx,
                    SEARCH_BAR_Y + 9.0,
                    cx,
                    SEARCH_BAR_Y + SEARCH_BAR_H - 9.0,
                    1.6,
                    pal.accent,
                );
            }
        }
        r.pop_clip();

        if !self.input.text.is_empty() {
            let clr_x = content_x + content_w - 30.0;
            let clr_y = SEARCH_BAR_Y + 7.0;
            let clr_hov = self.hit(clr_x, clr_y, 24.0, 24.0);
            if clr_hov {
                r.fill_rounded_rect(clr_x, clr_y, 24.0, 24.0, 6.0, pal.card_hover);
            }
            r.draw_text(
                "×",
                clr_x,
                clr_y - 1.0,
                24.0,
                24.0,
                FontKind::BodyBold,
                TextAlign::Center,
                if clr_hov { pal.text } else { pal.muted },
            );
        }

        let no_overlay = !self.rail_expanded
            && self.rail_anim < 0.05
            && !self.power_menu_open
            && self.context_menu.is_none()
            && !self.apps_view_menu_open
            && !self.sort_menu_open;

        if self.input.text.trim().is_empty() {
            // 2. Middle column: All Apps / View Selector + Sort Toggle
            let apps_x = content_x;
            let apps_w = 242.0;

            let (vx, vy, vw, vh) = Self::apps_view_btn_rect();
            let v_hov = self.apps_view_menu_open || (no_overlay && self.hit(vx, vy, vw, vh));
            if v_hov {
                r.fill_rounded_rect(vx, vy, vw, vh, 7.0, pal.card_hover);
            }
            let view_lbl = format!("{} ▾", apps_view_label(self.apps_view, ru));
            r.draw_text(
                &view_lbl,
                vx + 6.0,
                vy,
                vw - 10.0,
                vh,
                FontKind::Xs,
                TextAlign::Left,
                if v_hov { pal.text } else { pal.muted },
            );

            let (sx, sy, sw, sh) = Self::apps_sort_btn_rect();
            let s_hov = no_overlay && self.hit(sx, sy, sw, sh);
            r.fill_rounded_rect(
                sx,
                sy,
                sw,
                sh,
                7.0,
                if s_hov { pal.card_hover } else { pal.card_bg },
            );
            r.stroke_rounded_rect(
                sx,
                sy,
                sw,
                sh,
                7.0,
                0.9,
                if s_hov { pal.accent } else { pal.border },
            );
            r.draw_text(
                apps_sort_label(self.apps_sort, ru),
                sx,
                sy,
                sw,
                sh,
                FontKind::Xs,
                TextAlign::Center,
                if s_hov { pal.text } else { pal.muted },
            );

            let list_y = APPS_LIST_Y;
            let list_h = (hf - 16.0 - list_y).max(1.0);
            if self.apps.is_empty() {
                r.draw_text(
                    if ru { "Пока пусто" } else { "No items yet" },
                    apps_x,
                    list_y + 40.0,
                    apps_w,
                    24.0,
                    FontKind::Sm,
                    TextAlign::Center,
                    pal.muted,
                );
            }
            let first_app = (self.apps_scroll_px / APPS_ROW_H).floor().max(0.0) as usize;
            let last_app = (((self.apps_scroll_px + list_h) / APPS_ROW_H).ceil().max(0.0) as usize)
                .min(self.apps.len());
            let in_apps_clip = (self.hover_y as f32) >= list_y && (self.hover_y as f32) <= list_y + list_h;

            r.push_clip(apps_x - 2.0, list_y, apps_w + 4.0, list_h);
            for abs_idx in first_app..last_app {
                let app = &self.apps[abs_idx];
                let ry = list_y + (abs_idx as f32) * APPS_ROW_H - self.apps_scroll_px;
                let hov = in_apps_clip
                    && no_overlay
                    && self.hit(apps_x, ry, apps_w, APPS_ROW_H - 2.0);
                if abs_idx == self.selected || hov {
                    r.fill_rounded_rect(
                        apps_x,
                        ry,
                        apps_w,
                        APPS_ROW_H - 2.0,
                        9.0,
                        if hov { pal.card_hover } else { pal.accent_soft },
                    );
                }
                let _ = r.draw_file_icon(&app.path, apps_x + 8.0, ry + 7.0, 20.0);
                r.draw_text(
                    &app.name,
                    apps_x + 36.0,
                    ry,
                    apps_w - 44.0,
                    APPS_ROW_H - 2.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    pal.text,
                );
            }
            r.pop_clip();

            // Interactive draggable scrollbar for All Apps list
            if let Some((bar_x, track_y, track_h, thumb_y, thumb_h)) = self.apps_scrollbar_metrics() {
                let active = matches!(self.scroll_drag, Some(d) if d.col == ScrollColumn::Apps)
                    || (no_overlay && self.hit(bar_x - 4.0, track_y, 12.0, track_h));
                r.fill_rounded_rect(bar_x, track_y, 4.0, track_h, 2.0, pal.card_bg);
                r.fill_rounded_rect(
                    bar_x - if active { 0.5 } else { 0.0 },
                    thumb_y,
                    if active { 5.0 } else { 3.5 },
                    thumb_h,
                    2.5,
                    if active { pal.accent } else { pal.muted },
                );
            }

            // Vertical divider between All Apps and Start Screen Tiles
            r.draw_line(apps_x + apps_w + 8.0, 66.0, apps_x + apps_w + 8.0, hf - 18.0, 1.0, pal.divider);

            // 3. Right column: Start Screen Tiles (Начальный экран — real Windows 10 tiles, 240Hz smooth scroll!)
            let tiles_x = apps_x + apps_w + 16.0;
            let tiles_w = wf - tiles_x - 22.0;
            r.draw_text(
                if ru { "Начальный экран" } else { "Start" },
                tiles_x + 2.0,
                62.0,
                tiles_w - 72.0,
                20.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            let total_rows = self.tiles.len().div_ceil(3);
            if total_rows > VISIBLE_TILE_ROWS {
                let first_vis_row = (self.tiles_scroll_px / TILE_STRIDE).round().max(0.0) as usize;
                let page_txt = format!(
                    "{}–{} / {}",
                    (first_vis_row * 3 + 1).min(self.tiles.len()),
                    ((first_vis_row + VISIBLE_TILE_ROWS) * 3).min(self.tiles.len()),
                    self.tiles.len()
                );
                r.draw_text(
                    &page_txt,
                    tiles_x + tiles_w - 84.0,
                    62.0,
                    82.0,
                    20.0,
                    FontKind::Xs,
                    TextAlign::Right,
                    pal.muted,
                );
            }

            let tile_w = (tiles_w - TILE_GAP * 2.0) / 3.0;
            let tiles_view_h = self.tiles_viewport_h();
            let first_row = (self.tiles_scroll_px / TILE_STRIDE).floor().max(0.0) as usize;
            let last_row = (((self.tiles_scroll_px + tiles_view_h) / TILE_STRIDE).ceil().max(0.0) as usize)
                .min(total_rows);
            let in_tiles_clip = (self.hover_y as f32) >= TILES_Y
                && (self.hover_y as f32) <= TILES_Y + tiles_view_h;

            r.push_clip(tiles_x - 2.0, TILES_Y - 1.0, tiles_w + 4.0, tiles_view_h + 2.0);
            for row in first_row..last_row {
                for col in 0..3 {
                    let idx = row * 3 + col;
                    let Some(tile) = self.tiles.get(idx) else {
                        break;
                    };
                    let tx = tiles_x + (col as f32) * (tile_w + TILE_GAP);
                    let ty = TILES_Y + (row as f32) * TILE_STRIDE - self.tiles_scroll_px;
                    let hov = in_tiles_clip
                        && no_overlay
                        && self.hit(tx, ty, tile_w, TILE_H);
                    r.fill_rounded_rect(
                        tx,
                        ty,
                        tile_w,
                        TILE_H,
                        12.0,
                        if hov { pal.card_hover } else { pal.card_bg },
                    );
                    r.stroke_rounded_rect(
                        tx,
                        ty,
                        tile_w,
                        TILE_H,
                        12.0,
                        1.0,
                        if hov { pal.accent } else { pal.border },
                    );
                    let ix = tx + (tile_w - 34.0) * 0.5;
                    let drew = if !tile.icon_path.is_empty() {
                        r.draw_file_icon(&tile.icon_path, ix, ty + 18.0, 34.0)
                    } else {
                        false
                    };
                    if !drew {
                        draw_gear_glyph_scaled(r, tx + tile_w * 0.5, ty + 35.0, 1.85, pal.accent);
                    }
                    r.draw_text(
                        &tile.name,
                        tx + 6.0,
                        ty + 64.0,
                        tile_w - 12.0,
                        34.0,
                        FontKind::Xs,
                        TextAlign::Center,
                        pal.text,
                    );
                }
            }
            r.pop_clip();

            // Interactive draggable scrollbar for Start Screen Tiles
            if let Some((bar_x, track_y, track_h, thumb_y, thumb_h)) = self.tiles_scrollbar_metrics(w) {
                let active = matches!(self.scroll_drag, Some(d) if d.col == ScrollColumn::Tiles)
                    || (no_overlay && self.hit(bar_x - 6.0, track_y, 16.0, track_h));
                r.fill_rounded_rect(bar_x, track_y, 4.0, track_h, 2.0, pal.card_bg);
                r.fill_rounded_rect(
                    bar_x - if active { 0.5 } else { 0.0 },
                    thumb_y,
                    if active { 5.0 } else { 4.0 },
                    thumb_h,
                    2.5,
                    if active { pal.accent } else { pal.muted },
                );
            }
        } else {
            // Search filter chips & sort selector bar
            for (flt, cx, cw) in Self::filter_chip_rects(content_x, ru) {
                let active = self.search_filter == flt;
                let hov = no_overlay && self.hit(cx, FILTER_BAR_Y + 1.0, cw, 26.0);
                r.fill_rounded_rect(
                    cx,
                    FILTER_BAR_Y + 1.0,
                    cw,
                    26.0,
                    8.0,
                    if active {
                        pal.accent_soft
                    } else if hov {
                        pal.card_hover
                    } else {
                        pal.card_bg
                    },
                );
                r.stroke_rounded_rect(
                    cx,
                    FILTER_BAR_Y + 1.0,
                    cw,
                    26.0,
                    8.0,
                    1.0,
                    if active { pal.accent } else { pal.border },
                );
                r.draw_text(
                    search_filter_label(flt, ru),
                    cx,
                    FILTER_BAR_Y + 1.0,
                    cw,
                    26.0,
                    FontKind::Xs,
                    TextAlign::Center,
                    if active || hov { pal.text } else { pal.muted },
                );
            }

            let (sx, sy, sw, sh) = Self::sort_btn_rect(content_x, content_w);
            let s_hov = self.sort_menu_open || (no_overlay && self.hit(sx, sy, sw, sh));
            r.fill_rounded_rect(
                sx,
                sy,
                sw,
                sh,
                8.0,
                if s_hov { pal.card_hover } else { pal.card_bg },
            );
            r.stroke_rounded_rect(
                sx,
                sy,
                sw,
                sh,
                8.0,
                1.0,
                if self.sort_menu_open || s_hov { pal.accent } else { pal.border },
            );
            let sort_lbl = format!("⇅ {} ▾", search_sort_label(self.search_sort, ru));
            r.draw_text(
                &sort_lbl,
                sx + 6.0,
                sy,
                sw - 12.0,
                sh,
                FontKind::Xs,
                TextAlign::Center,
                if s_hov { pal.text } else { pal.muted },
            );

            if self.results.is_empty() {
                r.draw_text(
                    if ru { "Ничего не найдено" } else { "No matches found" },
                    content_x,
                    160.0,
                    content_w,
                    32.0,
                    FontKind::Body,
                    TextAlign::Center,
                    pal.muted,
                );
            } else {
                let list_h = self.results_viewport_h();
                let bar = self.results_scrollbar_metrics(w);
                let row_w = if bar.is_some() { content_w - 10.0 } else { content_w };
                let first_res = (self.results_scroll_px / RESULTS_ROW_H).floor().max(0.0) as usize;
                let last_res = (((self.results_scroll_px + list_h) / RESULTS_ROW_H).ceil().max(0.0) as usize)
                    .min(self.results.len());
                let in_res_clip = (self.hover_y as f32) >= RESULTS_LIST_Y
                    && (self.hover_y as f32) <= RESULTS_LIST_Y + list_h;

                r.push_clip(content_x - 2.0, RESULTS_LIST_Y, row_w + 4.0, list_h);
                for i in first_res..last_res {
                    let entry = &self.results[i];
                    let ry = RESULTS_LIST_Y + (i as f32) * RESULTS_ROW_H - self.results_scroll_px;
                    let hov = in_res_clip && no_overlay && self.hit(content_x, ry, row_w, RESULTS_ROW_H - 4.0);
                    let is_sel = i == self.selected;
                    if is_sel || hov {
                        r.fill_rounded_rect(
                            content_x,
                            ry,
                            row_w,
                            RESULTS_ROW_H - 4.0,
                            10.0,
                            if is_sel { pal.accent_soft } else { pal.card_hover },
                        );
                    }
                    let _ = r.draw_file_icon(&entry.path, content_x + 10.0, ry + 10.0, 24.0);
                    let meta_w = 112.0;
                    let text_w = (row_w - 52.0 - meta_w).max(80.0);
                    r.draw_text(
                        &entry.name,
                        content_x + 44.0,
                        ry + 4.0,
                        text_w,
                        20.0,
                        FontKind::BodyBold,
                        TextAlign::Left,
                        pal.text,
                    );
                    r.draw_text(
                        &entry.path,
                        content_x + 44.0,
                        ry + 24.0,
                        text_w,
                        16.0,
                        FontKind::Xs,
                        TextAlign::Left,
                        pal.muted,
                    );
                    let top_meta = match entry.kind {
                        EntryKind::App => (if ru { "Приложение" } else { "App" }).to_string(),
                        EntryKind::Folder => (if ru { "Папка" } else { "Folder" }).to_string(),
                        EntryKind::File => {
                            let sz = format_file_size(entry.size_bytes, ru);
                            if sz.is_empty() {
                                (if ru { "Файл" } else { "File" }).to_string()
                            } else {
                                sz
                            }
                        }
                    };
                    let date_str = format_unix_date(entry.modified_ts);
                    let meta_x = content_x + row_w - meta_w - 6.0;
                    if date_str.is_empty() {
                        r.draw_text(
                            &top_meta,
                            meta_x,
                            ry + 12.0,
                            meta_w,
                            20.0,
                            FontKind::Xs,
                            TextAlign::Right,
                            pal.muted,
                        );
                    } else {
                        r.draw_text(
                            &top_meta,
                            meta_x,
                            ry + 5.0,
                            meta_w,
                            18.0,
                            FontKind::Xs,
                            TextAlign::Right,
                            pal.muted,
                        );
                        r.draw_text(
                            &date_str,
                            meta_x,
                            ry + 24.0,
                            meta_w,
                            16.0,
                            FontKind::Xs,
                            TextAlign::Right,
                            pal.muted,
                        );
                    }
                }
                r.pop_clip();

                if let Some((bar_x, track_y, track_h, thumb_y, thumb_h)) = bar {
                    let active = matches!(self.scroll_drag, Some(d) if d.col == ScrollColumn::Results)
                        || (no_overlay && self.hit(bar_x - 6.0, track_y, 16.0, track_h));
                    r.fill_rounded_rect(bar_x, track_y, 4.0, track_h, 2.0, pal.card_bg);
                    r.fill_rounded_rect(
                        bar_x - if active { 0.5 } else { 0.0 },
                        thumb_y,
                        if active { 5.0 } else { 4.0 },
                        thumb_h,
                        2.5,
                        if active { pal.accent } else { pal.muted },
                    );
                }
            }
        }

        // 4. Left Vertical Rail (smoothly animated width & label fade-in!)
        let ease = self.rail_anim;
        let rail_w = RAIL_W + (RAIL_EXPANDED_W - RAIL_W) * ease;
        if ease > 0.01 {
            let bg_col = RgbaF {
                a: pal.card_active.a * ease,
                ..pal.card_active
            };
            let brd_col = RgbaF {
                a: pal.border.a * ease,
                ..pal.border
            };
            r.fill_rounded_rect(4.0, 4.0, rail_w - 4.0, hf - 8.0, 14.0, bg_col);
            r.stroke_rounded_rect(4.0, 4.0, rail_w - 4.0, hf - 8.0, 14.0, 1.0, brd_col);
        }
        if ease < 0.95 {
            let div_col = RgbaF {
                a: pal.divider.a * (1.0 - ease),
                ..pal.divider
            };
            r.draw_line(RAIL_W, 14.0, RAIL_W, hf - 14.0, 1.0, div_col);
        }

        let mut hovered_rail: Option<(RailItem, f32)> = None;
        r.push_clip(4.0, 4.0, rail_w - 4.0, hf - 8.0);
        for (item, ry) in self.rail_slots(h) {
            let bx = 6.0;
            let bw = rail_w - 12.0;
            let bh = 42.0;
            let hov = self.hit(bx, ry, bw, bh);
            let is_power_open = item == RailItem::Power && self.power_menu_open;
            if hov || is_power_open {
                r.fill_rounded_rect(
                    bx,
                    ry,
                    bw,
                    bh,
                    10.0,
                    if is_power_open { pal.accent_soft } else { pal.card_hover },
                );
                if hov {
                    hovered_rail = Some((item, ry));
                }
            }
            let cx = 26.0;
            let cy = ry + bh * 0.5;
            let col = if is_power_open { pal.accent } else { pal.text };
            match item {
                RailItem::Expand => draw_hamburger_glyph(r, cx, cy, col),
                RailItem::Profile => draw_profile_glyph(r, cx, cy, &self.user_name, &pal),
                RailItem::Documents => draw_documents_glyph(r, cx, cy, col),
                RailItem::Pictures => draw_pictures_glyph(r, cx, cy, col),
                RailItem::Settings => draw_gear_glyph(r, cx, cy, col),
                RailItem::Power => draw_power_glyph(r, cx, cy, col),
            }
            if ease > 0.15 {
                let text_alpha = ((ease - 0.15) / 0.85).clamp(0.0, 1.0);
                let lbl = self.rail_label(item, ru);
                r.draw_text(
                    &lbl,
                    48.0,
                    ry,
                    (RAIL_EXPANDED_W - 58.0).max(40.0),
                    bh,
                    FontKind::Sm,
                    TextAlign::Left,
                    RgbaF {
                        a: pal.text.a * text_alpha,
                        ..pal.text
                    },
                );
            }
        }
        r.pop_clip();

        // Hover tooltip badge for collapsed rail icons
        if !self.rail_expanded
            && ease < 0.05
            && !self.power_menu_open
            && let Some((item, ry)) = hovered_rail
        {
            let lbl = self.rail_label(item, ru);
            let tw = (lbl.chars().count() as f32 * 7.6 + 24.0).clamp(84.0, 180.0);
            let tx = RAIL_W + 6.0;
            let ty = ry + 6.0;
            r.fill_rounded_rect(tx, ty, tw, 30.0, 9.0, pal.card_active);
            r.stroke_rounded_rect(tx, ty, tw, 30.0, 9.0, 1.0, pal.border);
            r.draw_text(&lbl, tx + 10.0, ty, tw - 20.0, 30.0, FontKind::Xs, TextAlign::Left, pal.text);
        }

        // 5. Power Popup Menu (Sleep / Restart / Shutdown with 2-click safety confirmation)
        if self.power_menu_open {
            let (px, py, pw, ph) = self.power_popup_rect(h);
            r.fill_rounded_rect(px, py, pw, ph, 12.0, pal.card_active);
            r.stroke_rounded_rect(px, py, pw, ph, 12.0, 1.1, pal.border);

            let items = [
                (
                    PowerConfirm::Sleep,
                    if self.power_confirm == PowerConfirm::Sleep {
                        if ru { "Подтвердить: Сон" } else { "Confirm: Sleep" }
                    } else if ru {
                        "Спящий режим"
                    } else {
                        "Sleep"
                    },
                ),
                (
                    PowerConfirm::Restart,
                    if self.power_confirm == PowerConfirm::Restart {
                        if ru { "Подтвердить: Ребут" } else { "Confirm: Restart" }
                    } else if ru {
                        "Перезагрузка"
                    } else {
                        "Restart"
                    },
                ),
                (
                    PowerConfirm::Shutdown,
                    if self.power_confirm == PowerConfirm::Shutdown {
                        if ru { "Подтвердить: Выкл." } else { "Confirm: Shut down" }
                    } else if ru {
                        "Завершение работы"
                    } else {
                        "Shut down"
                    },
                ),
            ];
            for (idx, (kind, label)) in items.iter().enumerate() {
                let iy = py + 8.0 + (idx as f32) * 36.0;
                let hov = self.hit(px + 6.0, iy, pw - 12.0, 34.0);
                let active = self.power_confirm == *kind;
                if active || hov {
                    r.fill_rounded_rect(
                        px + 6.0,
                        iy,
                        pw - 12.0,
                        34.0,
                        8.0,
                        if active { pal.danger } else { pal.card_hover },
                    );
                }
                let tc = if active {
                    RgbaF::rgb(255, 255, 255, 1.0)
                } else {
                    pal.text
                };
                match kind {
                    PowerConfirm::Sleep => draw_moon_glyph(r, px + 24.0, iy + 17.0, tc),
                    PowerConfirm::Restart => draw_restart_glyph(r, px + 24.0, iy + 17.0, tc),
                    PowerConfirm::Shutdown => draw_power_glyph(r, px + 24.0, iy + 17.0, tc),
                    PowerConfirm::None => {}
                }
                r.draw_text(
                    label,
                    px + 42.0,
                    iy,
                    pw - 52.0,
                    34.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    tc,
                );
            }
        }

        // 5.5. Dropdown menus for All Apps View Selector and Search Sort
        if self.apps_view_menu_open {
            let (mx, my, mw, mh) = Self::apps_view_menu_rect();
            r.fill_rounded_rect(mx, my, mw, mh, 12.0, pal.card_active);
            r.stroke_rounded_rect(mx, my, mw, mh, 12.0, 1.15, pal.border);
            for (idx, &view) in StartAppsView::ALL.iter().enumerate() {
                let iy = my + 6.0 + (idx as f32) * 32.0;
                let active = self.apps_view == view;
                let hov = self.hit(mx + 6.0, iy, mw - 12.0, 30.0);
                if active || hov {
                    r.fill_rounded_rect(
                        mx + 6.0,
                        iy,
                        mw - 12.0,
                        30.0,
                        8.0,
                        if active { pal.accent_soft } else { pal.card_hover },
                    );
                }
                let lbl = apps_view_label(view, ru);
                r.draw_text(
                    lbl,
                    mx + 14.0,
                    iy,
                    mw - 28.0,
                    30.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    if active { pal.accent } else { pal.text },
                );
            }
        }

        if self.sort_menu_open {
            let (mx, my, mw, mh) = Self::sort_menu_rect(content_x, content_w);
            r.fill_rounded_rect(mx, my, mw, mh, 12.0, pal.card_active);
            r.stroke_rounded_rect(mx, my, mw, mh, 12.0, 1.15, pal.border);
            for (idx, &sort) in SORT_OPTIONS.iter().enumerate() {
                let iy = my + 6.0 + (idx as f32) * 30.0;
                let active = self.search_sort == sort;
                let hov = self.hit(mx + 6.0, iy, mw - 12.0, 28.0);
                if active || hov {
                    r.fill_rounded_rect(
                        mx + 6.0,
                        iy,
                        mw - 12.0,
                        28.0,
                        8.0,
                        if active { pal.accent_soft } else { pal.card_hover },
                    );
                }
                let lbl = search_sort_label(sort, ru);
                r.draw_text(
                    lbl,
                    mx + 14.0,
                    iy,
                    mw - 28.0,
                    28.0,
                    FontKind::Xs,
                    TextAlign::Left,
                    if active { pal.accent } else { pal.text },
                );
            }
        }

        // 6. Right-click Liquid Glass Context Menu (rendered topmost above everything)
        if let Some(menu) = &self.context_menu {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            r.fill_rounded_rect(mx, my, mw, mh, 12.0, pal.card_active);
            r.stroke_rounded_rect(mx, my, mw, mh, 12.0, 1.15, pal.border);
            for (idx, &act) in menu.items.iter().enumerate() {
                let iy = my + 6.0 + (idx as f32) * 34.0;
                let hov = self.hit(mx + 6.0, iy, mw - 12.0, 32.0);
                if hov {
                    r.fill_rounded_rect(mx + 6.0, iy, mw - 12.0, 32.0, 8.0, pal.card_hover);
                }
                let lbl = match act {
                    ContextAction::Open => if ru { "Открыть" } else { "Open" },
                    ContextAction::RunAsAdmin => {
                        if ru { "Запуск от имени администратора" } else { "Run as administrator" }
                    }
                    ContextAction::OpenLocation => {
                        if ru { "Открыть расположение файла" } else { "Open file location" }
                    }
                    ContextAction::CopyPath => if ru { "Скопировать путь" } else { "Copy path" },
                };
                r.draw_text(
                    lbl,
                    mx + 14.0,
                    iy,
                    mw - 28.0,
                    32.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    pal.text,
                );
            }
        }

        // 7. Browser-style autoscroll origin anchor indicator while middle-mouse scrolling.
        if let Some(ms) = &self.middle_scroll {
            let ox = ms.origin_x;
            let oy = ms.origin_y;
            r.fill_circle(ox, oy, 13.0, pal.card_active);
            r.stroke_circle(ox, oy, 13.0, 1.2, pal.border);
            r.fill_circle(ox, oy, 2.4, pal.accent);
            // Up arrow ▲
            r.draw_line(ox - 3.5, oy - 5.5, ox, oy - 9.0, 1.5, pal.text);
            r.draw_line(ox, oy - 9.0, ox + 3.5, oy - 5.5, 1.5, pal.text);
            // Down arrow ▼
            r.draw_line(ox - 3.5, oy + 5.5, ox, oy + 9.0, 1.5, pal.text);
            r.draw_line(ox, oy + 9.0, ox + 3.5, oy + 5.5, 1.5, pal.text);
        }
    }

    fn rail_label(&self, item: RailItem, ru: bool) -> String {
        match item {
            RailItem::Expand => if ru { "Пуск" } else { "Start" }.to_string(),
            RailItem::Profile => self.user_name.clone(),
            RailItem::Documents => if ru { "Документы" } else { "Documents" }.to_string(),
            RailItem::Pictures => if ru { "Изображения" } else { "Pictures" }.to_string(),
            RailItem::Settings => if ru { "Параметры" } else { "Settings" }.to_string(),
            RailItem::Power => if ru { "Выключение" } else { "Power" }.to_string(),
        }
    }

    fn hit(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hx = self.hover_x as f32;
        let hy = self.hover_y as f32;
        hx >= x && hx <= x + w && hy >= y && hy <= y + h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAction {
    None,
    Redraw,
    Close,
    CaptureRedraw,
    ReleaseRedraw,
    ClearSearch,
    Requery,
    SaveStartPrefs,
}

fn apps_view_label(v: StartAppsView, ru: bool) -> &'static str {
    match (v, ru) {
        (StartAppsView::All, true) => "Все приложения",
        (StartAppsView::All, false) => "All apps",
        (StartAppsView::Frequent, true) => "Частые",
        (StartAppsView::Frequent, false) => "Frequent",
        (StartAppsView::Recent, true) => "Недавние",
        (StartAppsView::Recent, false) => "Recent",
        (StartAppsView::Folders, true) => "Папки и диски",
        (StartAppsView::Folders, false) => "Folders & drives",
        (StartAppsView::Shortcuts, true) => "Рабочий стол",
        (StartAppsView::Shortcuts, false) => "Desktop",
        (StartAppsView::System, true) => "Система",
        (StartAppsView::System, false) => "System tools",
    }
}

fn apps_sort_label(s: StartAppsSort, ru: bool) -> &'static str {
    match (s, ru) {
        (StartAppsSort::NameAsc, true) => "А→Я",
        (StartAppsSort::NameAsc, false) => "A→Z",
        (StartAppsSort::NameDesc, true) => "Я→А",
        (StartAppsSort::NameDesc, false) => "Z→A",
        (StartAppsSort::Frequent, true) => "★ Топ",
        (StartAppsSort::Frequent, false) => "★ Top",
    }
}

fn search_filter_label(f: SearchFilter, ru: bool) -> &'static str {
    match (f, ru) {
        (SearchFilter::All, true) => "Все",
        (SearchFilter::All, false) => "All",
        (SearchFilter::Apps, true) => "Приложения",
        (SearchFilter::Apps, false) => "Apps",
        (SearchFilter::Folders, true) => "Папки",
        (SearchFilter::Folders, false) => "Folders",
        (SearchFilter::Files, true) => "Файлы",
        (SearchFilter::Files, false) => "Files",
    }
}

fn search_sort_label(s: SearchSort, ru: bool) -> &'static str {
    match (s, ru) {
        (SearchSort::Relevance, true) => "Релевантность",
        (SearchSort::Relevance, false) => "Relevance",
        (SearchSort::Newest, true) => "Новые ↓",
        (SearchSort::Newest, false) => "Newest ↓",
        (SearchSort::Oldest, true) => "Старые ↑",
        (SearchSort::Oldest, false) => "Oldest ↑",
        (SearchSort::Name, true) => "Имя",
        (SearchSort::Name, false) => "Name",
        (SearchSort::Path, true) => "Путь",
        (SearchSort::Path, false) => "Path",
        (SearchSort::Size, true) => "Размер ↓",
        (SearchSort::Size, false) => "Size ↓",
    }
}

fn execute_context_action(menu: &StartContextMenu, act: ContextAction) -> StartAction {
    match act {
        ContextAction::Open => {
            launch_shell_target(&menu.target, menu.is_uri);
            StartAction::Close
        }
        ContextAction::RunAsAdmin => {
            let resolved = resolve_lnk_target(&menu.target).unwrap_or_else(|| menu.target.clone());
            run_as_administrator(&resolved);
            StartAction::Close
        }
        ContextAction::OpenLocation => {
            if !menu.is_uri && !menu.is_uwp {
                reveal_in_explorer(&menu.target);
            }
            StartAction::Close
        }
        ContextAction::CopyPath => {
            let path = if !menu.is_uri && !menu.is_uwp {
                resolve_lnk_target(&menu.target).unwrap_or_else(|| menu.target.clone())
            } else {
                menu.target.clone()
            };
            set_clipboard_text(&path);
            StartAction::Redraw
        }
    }
}

fn build_start_tiles(apps: &[SearchEntry]) -> Vec<PinnedTile> {
    let mut tiles = Vec::with_capacity(12);
    let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let explorer = format!(r"{win_dir}\explorer.exe");
    let taskmgr = format!(r"{win_dir}\System32\Taskmgr.exe");
    let notepad = format!(r"{win_dir}\System32\notepad.exe");
    let powershell = format!(r"{win_dir}\System32\WindowsPowerShell\v1.0\powershell.exe");

    tiles.push(PinnedTile {
        name: "Проводник".to_string(),
        target: explorer.clone(),
        icon_path: explorer,
        is_uri: false,
    });
    tiles.push(PinnedTile {
        name: "Параметры".to_string(),
        target: "ms-settings:".to_string(),
        icon_path: String::new(),
        is_uri: true,
    });
    if PathBuf::from(&taskmgr).exists() {
        tiles.push(PinnedTile {
            name: "Диспетчер".to_string(),
            target: taskmgr.clone(),
            icon_path: taskmgr,
            is_uri: false,
        });
    }
    if PathBuf::from(&powershell).exists() {
        tiles.push(PinnedTile {
            name: "PowerShell".to_string(),
            target: powershell.clone(),
            icon_path: powershell,
            is_uri: false,
        });
    }
    if PathBuf::from(&notepad).exists() {
        tiles.push(PinnedTile {
            name: "Блокнот".to_string(),
            target: notepad.clone(),
            icon_path: notepad,
            is_uri: false,
        });
    }

    let preferred = [
        "telegram", "opera", "chrome", "firefox", "steam", "spotify", "discord", "code", "vscode",
        "obs", "vlc", "7-zip",
    ];
    for kw in preferred {
        if tiles.len() >= 12 {
            break;
        }
        if let Some(app) = apps.iter().find(|a| {
            !a.path.to_ascii_lowercase().ends_with(".url")
                && a.name.to_lowercase().contains(kw)
                && !tiles.iter().any(|t| t.target.eq_ignore_ascii_case(&a.path))
        }) {
            tiles.push(PinnedTile {
                name: app.name.clone(),
                target: app.path.clone(),
                icon_path: app.path.clone(),
                is_uri: false,
            });
        }
    }
    for app in apps {
        if tiles.len() >= 12 {
            break;
        }
        if !app.path.to_ascii_lowercase().ends_with(".url")
            && !tiles.iter().any(|t| t.target.eq_ignore_ascii_case(&app.path))
        {
            tiles.push(PinnedTile {
                name: app.name.clone(),
                target: app.path.clone(),
                icon_path: app.path.clone(),
                is_uri: false,
            });
        }
    }
    tiles
}

fn open_user_folder(sub: &str) {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let dir = PathBuf::from(profile).join(sub);
        launch_shell_target(&dir.to_string_lossy(), false);
    }
}

fn launch_tile(tile: &PinnedTile, reveal_folder: bool) {
    if reveal_folder && !tile.is_uri && !tile.target.to_ascii_lowercase().starts_with("shell:") {
        reveal_in_explorer(&tile.target);
    } else {
        launch_shell_target(&tile.target, tile.is_uri);
    }
}

fn launch_entry(entry: &SearchEntry, reveal_folder: bool) {
    if reveal_folder && !entry.path.to_ascii_lowercase().starts_with("shell:") {
        reveal_in_explorer(&entry.path);
    } else {
        launch_shell_target(&entry.path, false);
    }
}

fn execute_power_action(kind: PowerConfirm) {
    match kind {
        PowerConfirm::Sleep => {
            let _ = Command::new("rundll32.exe")
                .args(["powrprof.dll,SetSuspendState", "0,1,0"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::Restart => {
            let _ = Command::new("shutdown.exe")
                .args(["/r", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::Shutdown => {
            let _ = Command::new("shutdown.exe")
                .args(["/s", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::None => {}
    }
}

// ============================================================================
// Crisp Direct2D Vector Icons for Start Rail & Power Menu (0 blurry glyphs)
// ============================================================================

fn draw_hamburger_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    for dy in [-5.0, 0.0, 5.0] {
        r.draw_line(cx - 7.0, cy + dy, cx + 7.0, cy + dy, 1.6, col);
    }
}

fn draw_profile_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, user: &str, pal: &ThemePalette) {
    r.fill_circle(cx, cy, 12.0, pal.accent_soft);
    r.stroke_circle(cx, cy, 12.0, 1.1, pal.accent);
    let init = user.chars().next().unwrap_or('U').to_uppercase().to_string();
    r.draw_text(&init, cx - 12.0, cy - 12.0, 24.0, 24.0, FontKind::Sm, TextAlign::Center, pal.accent);
}

fn draw_documents_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_rounded_rect(cx - 6.5, cy - 8.0, 13.0, 16.0, 2.0, 1.5, col);
    r.draw_line(cx - 3.5, cy - 3.0, cx + 3.5, cy - 3.0, 1.3, col);
    r.draw_line(cx - 3.5, cy + 0.5, cx + 3.5, cy + 0.5, 1.3, col);
    r.draw_line(cx - 3.5, cy + 4.0, cx + 1.5, cy + 4.0, 1.3, col);
}

fn draw_pictures_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_rounded_rect(cx - 8.0, cy - 6.5, 16.0, 13.0, 2.0, 1.5, col);
    r.fill_circle(cx - 3.5, cy - 2.0, 1.6, col);
    r.draw_line(cx - 6.0, cy + 4.5, cx - 1.0, cy - 0.5, 1.4, col);
    r.draw_line(cx - 1.0, cy - 0.5, cx + 2.5, cy + 3.0, 1.4, col);
    r.draw_line(cx + 1.0, cy + 1.8, cx + 4.0, cy - 1.0, 1.4, col);
    r.draw_line(cx + 4.0, cy - 1.0, cx + 6.5, cy + 4.5, 1.4, col);
}

fn draw_gear_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    draw_gear_glyph_scaled(r, cx, cy, 1.0, col);
}

fn draw_gear_glyph_scaled(r: &FlyoutRenderer, cx: f32, cy: f32, scale: f32, col: RgbaF) {
    r.stroke_circle(cx, cy, 4.6 * scale, 1.6 * scale.sqrt(), col);
    for i in 0..8 {
        let ang = (i as f32) * std::f32::consts::FRAC_PI_4;
        let (s, c) = ang.sin_cos();
        r.draw_line(
            cx + c * 5.6 * scale,
            cy + s * 5.6 * scale,
            cx + c * 8.2 * scale,
            cy + s * 8.2 * scale,
            1.7 * scale.sqrt(),
            col,
        );
    }
}

fn draw_power_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_circle(cx, cy + 1.0, 6.2, 1.7, col);
    r.draw_line(cx, cy - 7.5, cx, cy - 0.5, 1.9, col);
}

fn draw_moon_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_circle(cx, cy, 5.5, 1.6, col);
    r.draw_line(cx + 1.5, cy - 4.5, cx + 4.5, cy - 4.5, 1.4, col);
}

fn draw_restart_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_circle(cx, cy, 5.8, 1.6, col);
    r.draw_line(cx + 2.5, cy - 5.5, cx + 6.2, cy - 4.8, 1.6, col);
    r.draw_line(cx + 5.8, cy - 4.8, cx + 4.5, cy - 1.5, 1.6, col);
}

fn draw_search_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.stroke_circle(cx - 1.5, cy - 1.5, 5.5, 1.7, col);
    r.draw_line(cx + 2.6, cy + 2.6, cx + 6.8, cy + 6.8, 1.9, col);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> StartMenuState {
        StartMenuState {
            input: TextInputState::new(),
            results: Vec::new(),
            apps: (0..30)
                .map(|i| {
                    SearchEntry::new(
                        format!("App {i}"),
                        format!(r"C:\Apps\App{i}.lnk"),
                        "",
                        EntryKind::App,
                        0,
                        0,
                    )
                })
                .collect(),
            tiles: (0..30)
                .map(|i| PinnedTile {
                    name: format!("Tile {i}"),
                    target: if i == 0 {
                        "shell:AppsFolder\\Microsoft.WindowsTerminal!App".to_string()
                    } else {
                        format!(r"C:\Apps\Tile{i}.lnk")
                    },
                    icon_path: String::new(),
                    is_uri: false,
                })
                .collect(),
            selected: 0,
            apps_scroll_px: 0.0,
            apps_target_px: 0.0,
            tiles_scroll_px: 0.0,
            tiles_target_px: 0.0,
            results_scroll_px: 0.0,
            results_target_px: 0.0,
            last_scroll_tick: Instant::now() - std::time::Duration::from_millis(20),
            hover_x: 500,
            hover_y: 200,
            hover_sig: 0,
            rail_expanded: false,
            rail_anim: 0.0,
            power_menu_open: false,
            power_confirm: PowerConfirm::None,
            power_confirm_at: None,
            user_name: "Test".to_string(),
            indexed_count: 0,
            search_focused: false,
            selecting_search: false,
            scroll_drag: None,
            middle_scroll: None,
            context_menu: None,
            apps_view: StartAppsView::All,
            apps_sort: StartAppsSort::NameAsc,
            apps_view_menu_open: false,
            search_filter: SearchFilter::All,
            search_sort: SearchSort::Relevance,
            sort_menu_open: false,
            ui_lang_ru: true,
            last_launched: None,
        }
    }

    #[test]
    fn smooth_wheel_scrolls_tiles_and_apps_independently() {
        let mut st = sample_state();

        assert!(st.on_wheel(-120));
        assert!(st.tiles_target_px > 0.0);
        assert_eq!(st.apps_target_px, 0.0);
        assert!(st.is_scrolling());
        st.last_scroll_tick = Instant::now() - std::time::Duration::from_millis(16);
        assert!(st.tick_scroll());
        assert!(st.tiles_scroll_px > 0.0 && st.tiles_scroll_px <= st.tiles_target_px);

        st.on_mouse_move(120, 200, FLYOUT_W, None);
        assert!(st.on_wheel(-120));
        assert!(st.apps_target_px > 0.0);

        st.on_mouse_move(200, 30, FLYOUT_W, None);
        assert!(st.is_over_search_bar(FLYOUT_W));
        st.on_mouse_move(200, 200, FLYOUT_W, None);
        assert!(!st.is_over_search_bar(FLYOUT_W));
    }

    #[test]
    fn right_click_opens_context_menu_with_safe_uwp_filtering() {
        let mut st = sample_state();
        // Right-click UWP tile #0 (top-left of tiles column)
        let act = st.on_mouse_down(340, 120, FLYOUT_W, FLYOUT_H, true, false, false, None);
        assert_eq!(act, StartAction::Redraw);
        let menu = st.context_menu.as_ref().expect("context menu open");
        assert!(menu.is_uwp);
        assert!(!menu.items.contains(&ContextAction::RunAsAdmin));
        assert!(!menu.items.contains(&ContextAction::OpenLocation));
        assert!(menu.items.contains(&ContextAction::Open));
        assert!(menu.items.contains(&ContextAction::CopyPath));

        // Right-click regular .lnk app in All Apps column
        let act2 = st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, true, false, false, None);
        assert_eq!(act2, StartAction::Redraw);
        let menu2 = st.context_menu.as_ref().expect("app context menu open");
        assert!(menu2.items.contains(&ContextAction::RunAsAdmin));
        assert!(menu2.items.contains(&ContextAction::OpenLocation));
    }

    #[test]
    fn scrollbar_drag_and_middle_scroll_move_viewports() {
        let mut st = sample_state();
        // Click & drag Tiles scrollbar track at bottom
        let act = st.on_mouse_down(FLYOUT_W - 10, 480, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(act, StartAction::CaptureRedraw);
        assert!(st.tiles_scroll_px > 0.0);
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseRedraw);

        // Middle-mouse drag scroll down on Apps column
        let mact = st.on_middle_down(140, 200, FLYOUT_W);
        assert_eq!(mact, StartAction::CaptureRedraw);
        assert!(st.is_middle_scrolling());
        st.on_mouse_move(140, 290, FLYOUT_W, None);
        if let Some(ms) = &mut st.middle_scroll {
            ms.last_tick = Instant::now() - std::time::Duration::from_millis(20);
        }
        assert!(st.tick_scroll());
        assert!(st.apps_scroll_px > 0.0);
        assert_eq!(st.on_middle_up(), StartAction::ReleaseRedraw);
        assert!(!st.is_middle_scrolling());
    }

    #[test]
    fn search_results_scroll_with_wheel_keys_scrollbar_and_middle_mouse() {
        let mut st = sample_state();
        assert!(!st.search_focused);
        st.input.insert_str("курсовая");
        st.search_focused = true;
        st.results = (0..45)
            .map(|i| {
                SearchEntry::new(
                    format!("Курсовая {i}.docx"),
                    format!(r"D:\Study\Курсовая_{i}.docx"),
                    "",
                    EntryKind::File,
                    1_767_225_600,
                    65_536,
                )
            })
            .collect();

        // Wheel scrolls search results
        assert!(st.on_wheel(-120));
        assert!(st.results_target_px > 0.0);
        st.last_scroll_tick = Instant::now() - std::time::Duration::from_millis(16);
        assert!(st.tick_scroll());
        assert!(st.results_scroll_px > 0.0);

        // Down key advances selection and auto-scrolls viewport
        st.results_scroll_px = 0.0;
        st.results_target_px = 0.0;
        for _ in 0..15 {
            assert!(st.move_selection(1));
        }
        assert_eq!(st.selected, 15);
        assert!(st.results_target_px > 0.0);

        // Middle-mouse drag scrolls results list too
        st.results_scroll_px = 0.0;
        st.results_target_px = 0.0;
        assert_eq!(st.on_middle_down(240, 200, FLYOUT_W), StartAction::CaptureRedraw);
        st.on_mouse_move(240, 280, FLYOUT_W, None);
        if let Some(ms) = &mut st.middle_scroll {
            ms.last_tick = Instant::now() - std::time::Duration::from_millis(20);
        }
        assert!(st.tick_scroll());
        assert!(st.results_scroll_px > 0.0);
        assert_eq!(st.on_middle_up(), StartAction::ReleaseRedraw);
    }

    #[test]
    fn search_caret_starts_unfocused_and_activates_on_click_or_type() {
        let mut st = sample_state();
        assert!(!st.wants_caret_timer());
        // Click inside search bar activates caret
        let act = st.on_mouse_down(200, 30, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(act, StartAction::CaptureRedraw);
        assert!(st.wants_caret_timer());
        let _ = st.on_mouse_up();
        // Click outside search bar with empty query hides caret
        let _ = st.on_mouse_down(15, 25, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert!(!st.wants_caret_timer());
    }

    #[test]
    fn rail_animates_smoothly_and_start_prefs_and_search_controls_work() {
        let mut st = sample_state();
        // Click hamburger button (top-left of rail)
        let act = st.on_mouse_down(24, 28, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(act, StartAction::Redraw);
        assert!(st.rail_expanded);
        assert!(st.is_scrolling());
        st.last_scroll_tick = Instant::now() - std::time::Duration::from_millis(30);
        assert!(st.tick_scroll());
        assert!(st.rail_anim > 0.1 && st.rail_anim <= 1.0);

        // Collapse rail cleanly
        let _ = st.on_mouse_down(300, 300, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert!(!st.rail_expanded);
        st.rail_anim = 0.0;

        // Open left-column view dropdown and pick Folders -> SaveStartPrefs
        let (vx, vy, _, _) = StartMenuState::apps_view_btn_rect();
        assert_eq!(
            st.on_mouse_down(vx as i32 + 10, vy as i32 + 10, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::Redraw
        );
        assert!(st.apps_view_menu_open);
        let (mx, my, _, _) = StartMenuState::apps_view_menu_rect();
        // Item index 3 is Folders
        let pick = st.on_mouse_down(mx as i32 + 20, my as i32 + 6 + 3 * 32 + 10, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(pick, StartAction::SaveStartPrefs);
        assert_eq!(st.apps_view, StartAppsView::Folders);

        // Toggle sort button -> SaveStartPrefs
        let (sx, sy, _, _) = StartMenuState::apps_sort_btn_rect();
        let sact = st.on_mouse_down(sx as i32 + 10, sy as i32 + 10, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(sact, StartAction::SaveStartPrefs);
        assert_eq!(st.apps_sort, StartAppsSort::NameDesc);

        // Search filter chip & sort dropdown -> Requery
        st.input.insert_str("test");
        let chips = StartMenuState::filter_chip_rects(RAIL_W + 10.0, true);
        let (_, fx, _) = chips[3]; // Files chip
        let fact = st.on_mouse_down(fx as i32 + 10, FILTER_BAR_Y as i32 + 10, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(fact, StartAction::Requery);
        assert_eq!(st.search_filter, SearchFilter::Files);
    }
}
