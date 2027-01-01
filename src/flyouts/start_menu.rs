use crate::config::Config;
use crate::flyout_canvas::{FlyoutRenderer, FontKind, RgbaF, TextAlign, ThemePalette, resolve_lnk_target};
use crate::flyouts::search_index::{
    DriveInfo, EntryKind, PinnedTile, SearchEntry, SearchFilter, SearchIndex, SearchSort,
    StartAppsSort, StartAppsView, StartTileItem, clean_tile_display_name, format_file_size,
    format_unix_date, launch_shell_target, list_available_drives, reveal_in_explorer,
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
    FullShutdown,
    WinRe,
    Uefi,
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
    dragged: bool,
    started_at: Instant,
    last_tick: Instant,
}

const MIDDLE_SCROLL_DEADZONE: f32 = 10.0;

fn middle_scroll_speed_px_s(dy: f32) -> f32 {
    let ady = dy.abs();
    if ady <= MIDDLE_SCROLL_DEADZONE {
        return 0.0;
    }
    let eff = ady - MIDDLE_SCROLL_DEADZONE;
    // Chromium/Brave-grade progressive velocity curve: smooth slow start just outside the 10px
    // deadzone, accelerating steeply (eff^2.2) up to 16000 px/s when pulled far from anchor.
    dy.signum() * (eff * 6.0 + eff.powf(2.2) * 0.24).min(16000.0)
}

#[derive(Debug, Clone)]
enum DragSource {
    Tile(usize),
    App {
        entry: Box<SearchEntry>,
        tile: PinnedTile,
    },
}

#[derive(Debug, Clone)]
struct TileDragState {
    source: DragSource,
    start_x: f32,
    start_y: f32,
    cur_x: f32,
    cur_y: f32,
    active: bool,
    hover_target_idx: Option<usize>,
    hover_merge: bool,
    hover_append: bool,
    last_tick: Instant,
}

#[derive(Debug, Clone)]
enum PendingTileOp {
    PinApp(PinnedTile),
    PinAppAt {
        tile: PinnedTile,
        dst_idx: Option<usize>,
        merge_into_folder: bool,
        default_folder_name: String,
    },
    UnpinApp(String),
    CreateFolder {
        name: String,
        initial: Vec<PinnedTile>,
        open_and_rename: bool,
    },
    AddToFolder {
        folder_id: String,
        tile: PinnedTile,
    },
    MergeTilesIntoFolder {
        src_idx: usize,
        dst_idx: usize,
        default_name: String,
    },
    ReorderTile {
        from_idx: usize,
        to_idx: usize,
    },
    RenameFolder {
        folder_id: String,
        new_name: String,
    },
    UngroupFolder(String),
    DeleteFolder(String),
    RemoveFromFolder {
        folder_id: String,
        target: String,
        move_to_root: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContextAction {
    Open,
    RunAsAdmin,
    OpenLocation,
    CopyPath,
    PinToStart,
    UnpinFromStart,
    CreateEmptyFolder,
    CreateFolderWithItem,
    AddToFolderSubmenu,
    OpenFolder(String),
    RenameFolder(String),
    UngroupFolder(String),
    DeleteFolder(String),
    RemoveFromFolder(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextAnchor {
    None,
    App(usize),
    Tile(usize),
    Result(usize),
    FolderTile(usize),
}

#[derive(Debug, Clone)]
struct StartContextMenu {
    x: f32,
    y: f32,
    name: String,
    target: String,
    icon_path: String,
    is_uri: bool,
    is_uwp: bool,
    items: Vec<ContextAction>,
    folders: Vec<(String, String)>,
    submenu_open: bool,
    anchor: ContextAnchor,
    selected_idx: Option<usize>,
    submenu_selected_idx: Option<usize>,
}

impl StartContextMenu {
    #[allow(clippy::too_many_arguments)]
    fn for_item(
        x: f32,
        y: f32,
        name: String,
        target: String,
        icon_path: String,
        is_uri: bool,
        is_folder_entry: bool,
        pinned: bool,
        in_tile_folder_id: Option<String>,
        folders: Vec<(String, String)>,
        anchor: ContextAnchor,
    ) -> Self {
        let is_uwp = target.to_ascii_lowercase().starts_with("shell:");
        let mut items = vec![ContextAction::Open];
        if !is_uri && !is_uwp && !is_folder_entry {
            items.push(ContextAction::RunAsAdmin);
        }
        if !is_uri && !is_uwp {
            items.push(ContextAction::OpenLocation);
        }
        items.push(ContextAction::CopyPath);

        if let Some(fid) = in_tile_folder_id {
            items.push(ContextAction::RemoveFromFolder(fid));
            items.push(ContextAction::UnpinFromStart);
        } else {
            if pinned {
                items.push(ContextAction::UnpinFromStart);
            } else {
                items.push(ContextAction::PinToStart);
            }
            if !folders.is_empty() {
                items.push(ContextAction::AddToFolderSubmenu);
            }
            items.push(ContextAction::CreateFolderWithItem);
        }

        Self {
            x,
            y,
            name,
            target,
            icon_path,
            is_uri,
            is_uwp,
            items,
            folders,
            submenu_open: false,
            anchor,
            selected_idx: None,
            submenu_selected_idx: None,
        }
    }

    fn for_tile_folder(
        x: f32,
        y: f32,
        folder_id: String,
        folder_name: String,
        anchor: ContextAnchor,
    ) -> Self {
        let items = vec![
            ContextAction::OpenFolder(folder_id.clone()),
            ContextAction::RenameFolder(folder_id.clone()),
            ContextAction::UngroupFolder(folder_id.clone()),
            ContextAction::DeleteFolder(folder_id),
        ];
        Self {
            x,
            y,
            name: folder_name,
            target: String::new(),
            icon_path: String::new(),
            is_uri: false,
            is_uwp: false,
            items,
            folders: Vec::new(),
            submenu_open: false,
            anchor,
            selected_idx: None,
            submenu_selected_idx: None,
        }
    }

    fn for_empty_tiles(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            name: String::new(),
            target: String::new(),
            icon_path: String::new(),
            is_uri: false,
            is_uwp: false,
            items: vec![ContextAction::CreateEmptyFolder],
            folders: Vec::new(),
            submenu_open: false,
            anchor: ContextAnchor::None,
            selected_idx: None,
            submenu_selected_idx: None,
        }
    }

    fn rect(&self, flyout_w: f32, flyout_h: f32) -> (f32, f32, f32, f32) {
        let w = 256.0f32;
        let h = 12.0 + (self.items.len() as f32) * 32.0;
        let x = self.x.clamp(8.0, (flyout_w - w - 8.0).max(8.0));
        let y = self.y.clamp(8.0, (flyout_h - h - 8.0).max(8.0));
        (x, y, w, h)
    }

    fn submenu_rect(&self, flyout_w: f32, flyout_h: f32) -> Option<(f32, f32, f32, f32)> {
        if !self.submenu_open || self.folders.is_empty() {
            return None;
        }
        let sub_idx = self
            .items
            .iter()
            .position(|a| matches!(a, ContextAction::AddToFolderSubmenu))?;
        let (mx, my, mw, _) = self.rect(flyout_w, flyout_h);
        let sw = 184.0f32;
        let visible_cnt = self.folders.len().min(8);
        let sh = 12.0 + (visible_cnt as f32) * 30.0;
        let sx = if mx + mw + 6.0 + sw <= flyout_w - 8.0 {
            mx + mw + 4.0
        } else {
            (mx - sw - 4.0).max(8.0)
        };
        let sy = (my + 6.0 + (sub_idx as f32) * 32.0).clamp(8.0, (flyout_h - sh - 8.0).max(8.0));
        Some((sx, sy, sw, sh))
    }
}

const APPS_ROW_H: f32 = 36.0;
const APPS_LIST_Y: f32 = 88.0;
const FILTER_BAR_Y: f32 = 60.0;
const FILTER_BAR_H: f32 = 26.0;
const DRIVE_BAR_Y: f32 = 90.0;
const DRIVE_BAR_H: f32 = 24.0;
const RESULTS_LIST_Y: f32 = 120.0;
const RESULTS_ROW_H: f32 = 48.0;
pub const SEARCH_RESULTS_LIMIT: usize = 80;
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
    tiles: Vec<StartTileItem>,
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
    power_adv_open: bool,
    pub power_confirm: PowerConfirm,
    pub power_confirm_at: Option<Instant>,
    pub user_name: String,
    pub indexed_count: usize,
    pub search_focused: bool,
    selecting_search: bool,
    scroll_drag: Option<ScrollDragState>,
    middle_scroll: Option<MiddleScrollState>,
    tile_drag: Option<TileDragState>,
    open_folder_id: Option<String>,
    folder_rename_active: bool,
    folder_rename_input: TextInputState,
    selecting_folder_rename: bool,
    folder_picker_open: bool,
    pending_tile_op: Option<PendingTileOp>,
    context_menu: Option<StartContextMenu>,
    pub apps_view: StartAppsView,
    pub apps_sort: StartAppsSort,
    apps_view_menu_open: bool,
    pub search_filter: SearchFilter,
    pub search_sort: SearchSort,
    pub drives: Vec<DriveInfo>,
    pub drive_filter: Option<char>,
    pub search_generation: u64,
    pub search_pending: bool,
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
        let mut tiles = index.tile_items();
        if tiles.is_empty() {
            tiles = build_start_tiles(&index.all_apps())
                .into_iter()
                .map(StartTileItem::App)
                .collect();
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
            power_adv_open: false,
            power_confirm: PowerConfirm::None,
            power_confirm_at: None,
            user_name,
            indexed_count: index.indexed_file_count(),
            search_focused: false,
            selecting_search: false,
            scroll_drag: None,
            middle_scroll: None,
            tile_drag: None,
            open_folder_id: None,
            folder_rename_active: false,
            folder_rename_input: TextInputState::new(),
            selecting_folder_rename: false,
            folder_picker_open: false,
            pending_tile_op: None,
            context_menu: None,
            apps_view,
            apps_sort,
            apps_view_menu_open: false,
            search_filter: SearchFilter::All,
            search_sort: SearchSort::Relevance,
            drives: list_available_drives(),
            drive_filter: None,
            search_generation: 0,
            search_pending: false,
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

    pub fn refresh_tiles(&mut self, index: &SearchIndex) {
        let loaded = index.tile_items();
        if !loaded.is_empty() {
            self.tiles = loaded;
        }
        let max_px = self.max_tiles_scroll_px();
        self.tiles_scroll_px = self.tiles_scroll_px.clamp(0.0, max_px);
        self.tiles_target_px = self.tiles_target_px.clamp(0.0, max_px);
        if let Some(fid) = &self.open_folder_id {
            let exists = self
                .tiles
                .iter()
                .any(|item| matches!(item, StartTileItem::Folder { id, .. } if id == fid));
            if !exists {
                self.open_folder_id = None;
                self.folder_rename_active = false;
            }
        }
    }

    /// Executes any queued tile/folder layout mutation against `SearchIndex` and refreshes tiles.
    pub fn apply_pending_tile_op(&mut self, index: &SearchIndex) -> bool {
        let Some(op) = self.pending_tile_op.take() else {
            return false;
        };
        match op {
            PendingTileOp::PinApp(tile) => {
                index.pin_app(tile);
            }
            PendingTileOp::PinAppAt {
                tile,
                dst_idx,
                merge_into_folder,
                default_folder_name,
            } => {
                let (_, opened_fid) =
                    index.pin_app_at(tile, dst_idx, merge_into_folder, &default_folder_name);
                self.refresh_tiles(index);
                if let Some(fid) = opened_fid {
                    self.open_folder_id = Some(fid);
                }
                return true;
            }
            PendingTileOp::UnpinApp(target) => {
                index.unpin_app(&target);
            }
            PendingTileOp::CreateFolder {
                name,
                initial,
                open_and_rename,
            } => {
                let fid = index.create_folder(name.clone(), initial);
                self.refresh_tiles(index);
                if open_and_rename {
                    self.open_folder_id = Some(fid);
                    self.begin_folder_rename(&name);
                }
                return true;
            }
            PendingTileOp::AddToFolder { folder_id, tile } => {
                index.add_to_folder(&folder_id, tile);
            }
            PendingTileOp::MergeTilesIntoFolder {
                src_idx,
                dst_idx,
                default_name,
            } => {
                if let Some(fid) = index.merge_tiles_into_folder(src_idx, dst_idx, &default_name) {
                    self.refresh_tiles(index);
                    self.open_folder_id = Some(fid);
                    return true;
                }
            }
            PendingTileOp::ReorderTile { from_idx, to_idx } => {
                index.reorder_tile(from_idx, to_idx);
            }
            PendingTileOp::RenameFolder {
                folder_id,
                new_name,
            } => {
                index.rename_folder(&folder_id, new_name);
            }
            PendingTileOp::UngroupFolder(folder_id) => {
                if self.open_folder_id.as_deref() == Some(folder_id.as_str()) {
                    self.open_folder_id = None;
                    self.folder_rename_active = false;
                }
                index.ungroup_folder(&folder_id);
            }
            PendingTileOp::DeleteFolder(folder_id) => {
                if self.open_folder_id.as_deref() == Some(folder_id.as_str()) {
                    self.open_folder_id = None;
                    self.folder_rename_active = false;
                }
                index.delete_folder(&folder_id);
            }
            PendingTileOp::RemoveFromFolder {
                folder_id,
                target,
                move_to_root,
            } => {
                index.remove_from_folder(&folder_id, &target, move_to_root);
            }
        }
        self.refresh_tiles(index);
        true
    }

    pub fn take_launched_path(&mut self) -> Option<String> {
        self.last_launched.take()
    }

    /// Pre-queues visible pinned tiles and apps first so the initial viewport paints without waiting for off-screen rows.
    pub fn prewarm_icons(&self, r: &mut FlyoutRenderer) {
        let mut batch: Vec<(String, u32)> = Vec::with_capacity(self.tiles.len() * 2 + 48);
        let push_item_icons = |item: &StartTileItem, batch: &mut Vec<(String, u32)>| match item {
            StartTileItem::App(t) => {
                if !t.icon_path.is_empty() {
                    batch.push((t.icon_path.clone(), 34));
                }
            }
            StartTileItem::Folder { items, .. } => {
                for t in items.iter().take(4) {
                    if !t.icon_path.is_empty() {
                        batch.push((t.icon_path.clone(), 18));
                    }
                }
            }
        };
        for item in self.tiles.iter().take(12) {
            push_item_icons(item, &mut batch);
        }
        for a in self.apps.iter().take(18) {
            if !a.path.is_empty() {
                batch.push((a.path.clone(), 20));
            }
        }
        for item in self.tiles.iter().skip(12) {
            push_item_icons(item, &mut batch);
        }
        for a in self.apps.iter().skip(18).take(30) {
            if !a.path.is_empty() {
                batch.push((a.path.clone(), 20));
            }
        }
        r.prewarm_icons(batch);
    }

    pub fn is_search_mode(&self) -> bool {
        !self.input.text.trim().is_empty()
            || self.drive_filter.is_some()
            || self.search_filter != SearchFilter::All
    }

    /// Returns active middle-mouse autoscroll direction: `Some(-1)` up, `Some(0)` neutral, `Some(1)` down.
    pub fn middle_scroll_dir(&self) -> Option<i8> {
        let ms = self.middle_scroll?;
        let dy = ms.cur_y - ms.origin_y;
        if dy < -MIDDLE_SCROLL_DEADZONE {
            Some(-1)
        } else if dy > MIDDLE_SCROLL_DEADZONE {
            Some(1)
        } else {
            Some(0)
        }
    }

    pub fn cancel_middle_scroll(&mut self) -> StartAction {
        if self.middle_scroll.take().is_some() {
            return StartAction::ReleaseRedraw;
        }
        StartAction::None
    }

    pub fn wants_caret_timer(&self) -> bool {
        self.search_focused || self.folder_rename_active
    }

    pub fn clear_hover(&mut self) -> bool {
        let had = self.hover_x != -1 || self.hover_y != -1 || self.hover_sig != 0;
        self.hover_x = -1;
        self.hover_y = -1;
        self.hover_sig = 0;
        had
    }

    pub fn close_context_menu(&mut self) -> bool {
        if self.context_menu.take().is_some() {
            return true;
        }
        if self.folder_rename_active {
            self.folder_rename_active = false;
            return true;
        }
        if self.open_folder_id.take().is_some() {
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

    fn begin_folder_rename(&mut self, current_name: &str) {
        self.folder_rename_input = TextInputState::new();
        self.folder_rename_input.insert_str(current_name);
        self.folder_rename_input.select_all();
        self.folder_rename_active = true;
        self.search_focused = false;
    }

    fn commit_folder_rename(&mut self) {
        self.folder_rename_active = false;
        if let Some(fid) = self.open_folder_id.clone() {
            let trimmed = self.folder_rename_input.text.trim().to_string();
            if !trimmed.is_empty() {
                self.pending_tile_op = Some(PendingTileOp::RenameFolder {
                    folder_id: fid,
                    new_name: trimmed,
                });
            }
        }
    }

    fn folder_list(&self) -> Vec<(String, String)> {
        self.tiles
            .iter()
            .filter_map(|item| match item {
                StartTileItem::Folder { id, name, .. } => Some((id.clone(), name.clone())),
                StartTileItem::App(_) => None,
            })
            .collect()
    }

    fn is_target_pinned(&self, target: &str) -> bool {
        let needle = target.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return false;
        }
        self.tiles.iter().any(|item| match item {
            StartTileItem::App(t) => t.target.trim().to_ascii_lowercase() == needle,
            StartTileItem::Folder { items, .. } => items
                .iter()
                .any(|t| t.target.trim().to_ascii_lowercase() == needle),
        })
    }

    fn open_folder_ref(&self) -> Option<(&str, &str, &[PinnedTile])> {
        let fid = self.open_folder_id.as_deref()?;
        self.tiles.iter().find_map(|item| match item {
            StartTileItem::Folder { id, name, items } if id == fid => {
                Some((id.as_str(), name.as_str(), items.as_slice()))
            }
            _ => None,
        })
    }

    fn new_folder_btn_rect(w: i32) -> (f32, f32, f32, f32) {
        let wf = w as f32;
        let btn_w = 76.0;
        (wf - 22.0 - btn_w, 58.0, btn_w, 24.0)
    }

    fn folder_overlay_rect(w: i32, h: i32) -> (f32, f32, f32, f32) {
        let tiles_x = RAIL_W + 10.0 + APPS_W + 14.0;
        let fw = (w as f32) - tiles_x - 14.0;
        let fh = (h as f32) - 82.0;
        (tiles_x, 62.0, fw, fh)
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

    fn tile_drag_autoscroll_speed(&self, td: &TileDragState) -> f32 {
        let max_px = self.max_tiles_scroll_px();
        if max_px <= 0.5 {
            return 0.0;
        }
        let tiles_x = RAIL_W + 10.0 + APPS_W + 16.0;
        if matches!(td.source, DragSource::App { .. }) && td.cur_x < tiles_x - 12.0 {
            return 0.0;
        }
        let zone = 48.0;
        let tiles_bot = TILES_Y + self.tiles_viewport_h();
        if td.cur_y < TILES_Y + zone && self.tiles_scroll_px > 0.0 {
            let eff = (TILES_Y + zone - td.cur_y).max(0.0);
            return -(eff * 7.0 + eff.powf(2.05) * 0.35).min(6000.0);
        }
        if td.cur_y > tiles_bot - zone && self.tiles_scroll_px < max_px {
            let eff = (td.cur_y - (tiles_bot - zone)).max(0.0);
            return (eff * 7.0 + eff.powf(2.05) * 0.35).min(6000.0);
        }
        0.0
    }

    fn update_tile_drag_hover(&self, td: &mut TileDragState, wf: f32) {
        let src_tile_idx = match td.source {
            DragSource::Tile(i) => Some(i),
            DragSource::App { .. } => None,
        };
        let src_is_app = match &td.source {
            DragSource::Tile(i) => matches!(self.tiles.get(*i), Some(StartTileItem::App(_))),
            DragSource::App { .. } => true,
        };
        if let Some((dst_idx, in_merge)) = self.hit_tile_grid(td.cur_x, td.cur_y, wf)
            && Some(dst_idx) != src_tile_idx
        {
            let dst_is_folder =
                matches!(self.tiles.get(dst_idx), Some(StartTileItem::Folder { .. }));
            td.hover_target_idx = Some(dst_idx);
            td.hover_merge = src_is_app && (in_merge || dst_is_folder);
            td.hover_append = false;
            return;
        }
        td.hover_target_idx = None;
        td.hover_merge = false;
        let tiles_x = RAIL_W + 10.0 + APPS_W + 16.0;
        let tiles_w = wf - tiles_x - 22.0;
        let tiles_bot = TILES_Y + self.tiles_viewport_h();
        let in_tiles_zone = td.cur_x >= tiles_x
            && td.cur_x <= tiles_x + tiles_w
            && td.cur_y >= TILES_Y
            && td.cur_y <= tiles_bot;
        td.hover_append = matches!(td.source, DragSource::App { .. }) && in_tiles_zone;
    }

    pub fn is_scrolling(&self) -> bool {
        (self.apps_scroll_px - self.apps_target_px).abs() > 0.35
            || (self.tiles_scroll_px - self.tiles_target_px).abs() > 0.35
            || (self.results_scroll_px - self.results_target_px).abs() > 0.35
            || (self.rail_anim - self.rail_target()).abs() > 0.004
            || self.middle_scroll.is_some()
            || self.scroll_drag.is_some()
            || self.tile_drag.as_ref().is_some_and(|td| {
                td.active && self.tile_drag_autoscroll_speed(td) != 0.0
            })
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
            let speed = middle_scroll_speed_px_s(ms.cur_y - ms.origin_y);
            if speed != 0.0 {
                let delta = speed * dt;
                match ms.col {
                    ScrollColumn::Apps => {
                        let max_px = self.max_apps_scroll_px();
                        let prev = self.apps_scroll_px;
                        let next = (prev + delta).clamp(0.0, max_px);
                        if (next - prev).abs() > 1e-4 {
                            self.apps_scroll_px = next;
                            self.apps_target_px = next;
                            changed = next.round() != prev.round();
                        }
                    }
                    ScrollColumn::Tiles => {
                        let max_px = self.max_tiles_scroll_px();
                        let prev = self.tiles_scroll_px;
                        let next = (prev + delta).clamp(0.0, max_px);
                        if (next - prev).abs() > 1e-4 {
                            self.tiles_scroll_px = next;
                            self.tiles_target_px = next;
                            changed = next.round() != prev.round();
                        }
                    }
                    ScrollColumn::Results => {
                        let max_px = self.max_results_scroll_px();
                        let prev = self.results_scroll_px;
                        let next = (prev + delta).clamp(0.0, max_px);
                        if (next - prev).abs() > 1e-4 {
                            self.results_scroll_px = next;
                            self.results_target_px = next;
                            changed = next.round() != prev.round();
                        }
                    }
                }
            }
            return changed;
        }

        if let Some(mut td) = self.tile_drag.take() {
            let dt = now
                .saturating_duration_since(td.last_tick)
                .as_secs_f32()
                .clamp(0.001, 0.04);
            td.last_tick = now;
            if td.active {
                let speed = self.tile_drag_autoscroll_speed(&td);
                if speed != 0.0 {
                    let max_px = self.max_tiles_scroll_px();
                    let prev = self.tiles_scroll_px;
                    let next = (prev + speed * dt).clamp(0.0, max_px);
                    if (next - prev).abs() > 1e-4 {
                        self.tiles_scroll_px = next;
                        self.tiles_target_px = next;
                        self.update_tile_drag_hover(&mut td, FLYOUT_W as f32);
                        changed = true;
                    }
                }
            }
            self.tile_drag = Some(td);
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

    /// Zero-lag UI search start: fills instant (<0.5ms) app matches synchronously and returns
    /// a `generation` token for the background `SearchWorker` to supply full file/folder matches.
    pub fn begin_async_query(&mut self, index: &SearchIndex) -> u64 {
        self.search_generation = self.search_generation.wrapping_add(1);
        if !self.is_search_mode() {
            self.results.clear();
            self.search_pending = false;
            self.reset_after_query_change(index);
            return self.search_generation;
        }
        if matches!(
            self.search_filter,
            SearchFilter::All
                | SearchFilter::Apps
                | SearchFilter::Settings
                | SearchFilter::ControlPanel
        ) && self.search_sort == SearchSort::Relevance
            && (!self.input.text.trim().is_empty()
                || matches!(
                    self.search_filter,
                    SearchFilter::Settings | SearchFilter::ControlPanel
                ))
        {
            self.results = index.query_apps_fast(
                &self.input.text,
                self.search_filter,
                self.drive_filter,
                SEARCH_RESULTS_LIMIT,
            );
        } else {
            self.results.clear();
        }
        self.search_pending = true;
        self.reset_after_query_change(index);
        self.search_generation
    }

    /// Applies results from the background `SearchWorker` if the generation matches the latest query.
    pub fn apply_async_results(
        &mut self,
        generation: u64,
        results: Vec<SearchEntry>,
        indexed_count: usize,
    ) -> bool {
        if generation != self.search_generation {
            return false;
        }
        self.results = results;
        self.search_pending = false;
        self.indexed_count = indexed_count;
        if self.selected >= self.results.len() {
            self.selected = 0;
        }
        let max_px = self.max_results_scroll_px();
        self.results_scroll_px = self.results_scroll_px.clamp(0.0, max_px);
        self.results_target_px = self.results_target_px.clamp(0.0, max_px);
        true
    }

    fn reset_after_query_change(&mut self, index: &SearchIndex) {
        self.selected = 0;
        self.apps_scroll_px = 0.0;
        self.apps_target_px = 0.0;
        self.results_scroll_px = 0.0;
        self.results_target_px = 0.0;
        self.power_menu_open = false;
        self.context_menu = None;
        self.apps_view_menu_open = false;
        self.sort_menu_open = false;
        self.open_folder_id = None;
        self.folder_rename_active = false;
        self.indexed_count = index.indexed_file_count();
    }

    pub fn clear_query(&mut self, index: &SearchIndex) {
        self.input.clear();
        self.search_focused = false;
        self.search_filter = SearchFilter::All;
        self.search_sort = SearchSort::Relevance;
        self.drive_filter = None;
        self.sort_menu_open = false;
        self.search_pending = false;
        self.search_generation = self.search_generation.wrapping_add(1);
        self.results.clear();
        self.reset_after_query_change(index);
    }

    pub fn sync_search_scroll(&mut self, r: &FlyoutRenderer, w: i32) {
        let (_, text_w) = Self::search_text_bounds(w);
        let caret_x = r.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
        self.input.ensure_caret_visible(caret_x, text_w);
    }

    /// Returns `true` when input changed (caller schedules async search if `!folder_rename_active`).
    pub fn on_char(&mut self, ch: char, index: &SearchIndex) -> bool {
        if ch.is_control() || ch == '\x7f' {
            return false;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if self.folder_rename_active {
            return self.folder_rename_input.insert_str(s);
        }
        if self.input.insert_str(s) {
            self.search_focused = true;
            self.begin_async_query(index);
            return true;
        }
        false
    }

    /// Handles navigation, selection, editing, and clipboard shortcuts inside Start search box
    /// or active folder rename input. Returns true if the menu should redraw.
    pub fn on_key_down(
        &mut self,
        vk: u16,
        ctrl: bool,
        shift: bool,
        index: &SearchIndex,
    ) -> bool {
        const VK_BACK: u16 = 0x08;
        const VK_RETURN: u16 = 0x0D;
        const VK_END: u16 = 0x23;
        const VK_HOME: u16 = 0x24;
        const VK_LEFT: u16 = 0x25;
        const VK_RIGHT: u16 = 0x27;
        const VK_DELETE: u16 = 0x2E;
        const VK_A: u16 = 0x41;
        const VK_C: u16 = 0x43;
        const VK_V: u16 = 0x56;
        const VK_X: u16 = 0x58;

        if self.folder_rename_active {
            return match vk {
                VK_RETURN => {
                    self.commit_folder_rename();
                    true
                }
                VK_BACK => self.folder_rename_input.backspace(ctrl),
                VK_DELETE => self.folder_rename_input.delete(ctrl),
                VK_LEFT => self.folder_rename_input.move_left(shift, ctrl),
                VK_RIGHT => self.folder_rename_input.move_right(shift, ctrl),
                VK_HOME => self.folder_rename_input.move_home(shift),
                VK_END => self.folder_rename_input.move_end(shift),
                VK_A if ctrl => self.folder_rename_input.select_all(),
                VK_C if ctrl => {
                    let sel = self.folder_rename_input.selected_text();
                    if !sel.is_empty() {
                        set_clipboard_text(sel);
                    }
                    false
                }
                VK_X if ctrl => {
                    let sel = self.folder_rename_input.selected_text().to_string();
                    if !sel.is_empty() {
                        set_clipboard_text(&sel);
                        return self.folder_rename_input.delete_selection();
                    }
                    false
                }
                VK_V if ctrl => {
                    if let Some(clip) = get_clipboard_text() {
                        self.folder_rename_input.insert_str(&clip)
                    } else {
                        false
                    }
                }
                _ => false,
            };
        }

        match vk {
            VK_BACK => {
                if self.input.backspace(ctrl) {
                    self.begin_async_query(index);
                    return true;
                }
                false
            }
            VK_DELETE => {
                if self.input.delete(ctrl) {
                    self.begin_async_query(index);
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
                        self.begin_async_query(index);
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
                    self.begin_async_query(index);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    pub fn is_renaming_folder(&self) -> bool {
        self.folder_rename_active
    }

    pub fn has_context_menu(&self) -> bool {
        self.context_menu.is_some()
    }

    /// Handles keyboard navigation (`Right`, `Left`, `Enter`) when the Start context menu is open.
    pub fn handle_context_menu_key(&mut self, vk: u16) -> Option<StartAction> {
        let menu = self.context_menu.as_mut()?;
        match vk {
            0x27 => {
                // VK_RIGHT: open "Add to folder" submenu if focused on it
                if !menu.submenu_open
                    && !menu.folders.is_empty()
                    && menu
                        .selected_idx
                        .and_then(|i| menu.items.get(i))
                        .is_some_and(|a| matches!(a, ContextAction::AddToFolderSubmenu))
                {
                    menu.submenu_open = true;
                    menu.submenu_selected_idx = Some(0);
                    return Some(StartAction::Redraw);
                }
                Some(StartAction::None)
            }
            0x25 => {
                // VK_LEFT: close submenu back to parent menu
                if menu.submenu_open {
                    menu.submenu_open = false;
                    menu.submenu_selected_idx = None;
                    return Some(StartAction::Redraw);
                }
                Some(StartAction::None)
            }
            0x0D => {
                // VK_RETURN: activate selected submenu folder or menu item
                let menu_clone = menu.clone();
                if menu_clone.submenu_open && !menu_clone.folders.is_empty() {
                    let sub_idx = menu_clone
                        .submenu_selected_idx
                        .unwrap_or(0)
                        .min(menu_clone.folders.len().min(8) - 1);
                    self.context_menu = None;
                    if let Some((fid, _)) = menu_clone.folders.get(sub_idx) {
                        self.pending_tile_op = Some(PendingTileOp::AddToFolder {
                            folder_id: fid.clone(),
                            tile: PinnedTile {
                                name: clean_tile_display_name(&menu_clone.name),
                                target: menu_clone.target,
                                icon_path: menu_clone.icon_path,
                                is_uri: menu_clone.is_uri,
                            },
                        });
                        return Some(StartAction::TileOp);
                    }
                    return Some(StartAction::Redraw);
                }
                let idx = menu_clone
                    .selected_idx
                    .unwrap_or(0)
                    .min(menu_clone.items.len().saturating_sub(1));
                if let Some(act) = menu_clone.items.get(idx).cloned() {
                    if matches!(act, ContextAction::AddToFolderSubmenu)
                        && !menu_clone.folders.is_empty()
                    {
                        if let Some(m) = &mut self.context_menu {
                            m.submenu_open = true;
                            m.submenu_selected_idx = Some(0);
                        }
                        return Some(StartAction::Redraw);
                    }
                    self.context_menu = None;
                    return Some(self.execute_menu_action(&menu_clone, act));
                }
                self.context_menu = None;
                Some(StartAction::Redraw)
            }
            _ => None,
        }
    }

    pub fn move_selection(&mut self, delta: i32) -> bool {
        if let Some(menu) = &mut self.context_menu {
            if menu.submenu_open && !menu.folders.is_empty() {
                let cnt = menu.folders.len().min(8);
                let next = match menu.submenu_selected_idx {
                    Some(cur) => (cur as i32 + delta).rem_euclid(cnt as i32) as usize,
                    None if delta >= 0 => 0,
                    None => cnt - 1,
                };
                menu.submenu_selected_idx = Some(next);
                return true;
            }
            if menu.items.is_empty() {
                return false;
            }
            let cnt = menu.items.len();
            let next = match menu.selected_idx {
                Some(cur) => (cur as i32 + delta).rem_euclid(cnt as i32) as usize,
                None if delta >= 0 => 0,
                None => cnt - 1,
            };
            menu.selected_idx = Some(next);
            if !matches!(menu.items.get(next), Some(ContextAction::AddToFolderSubmenu)) {
                menu.submenu_open = false;
                menu.submenu_selected_idx = None;
            }
            return true;
        }
        if self.folder_rename_active {
            return false;
        }
        let len = if !self.is_search_mode() {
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
            if !self.is_search_mode() {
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
        if self.folder_rename_active {
            self.commit_folder_rename();
            return false;
        }
        let item = if !self.is_search_mode() {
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
        if delta == 0
            || self.context_menu.is_some()
            || self.apps_view_menu_open
            || self.sort_menu_open
            || self.open_folder_id.is_some()
        {
            return false;
        }
        let was_scrolling = self.is_scrolling();
        let notches = (delta as f32) / 120.0;
        if self.is_search_mode() {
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

    fn filter_chip_rects(content_x: f32, ru: bool) -> [(SearchFilter, f32, f32); 7] {
        let specs: [(SearchFilter, f32); 7] = if ru {
            [
                (SearchFilter::All, 36.0),
                (SearchFilter::Apps, 78.0),
                (SearchFilter::Settings, 74.0),
                (SearchFilter::ControlPanel, 56.0),
                (SearchFilter::Registry, 54.0),
                (SearchFilter::Folders, 48.0),
                (SearchFilter::Files, 50.0),
            ]
        } else {
            [
                (SearchFilter::All, 32.0),
                (SearchFilter::Apps, 44.0),
                (SearchFilter::Settings, 60.0),
                (SearchFilter::ControlPanel, 46.0),
                (SearchFilter::Registry, 60.0),
                (SearchFilter::Folders, 56.0),
                (SearchFilter::Files, 42.0),
            ]
        };
        let mut x = content_x;
        let mut out = [(SearchFilter::All, 0.0, 0.0); 7];
        for (i, (f, w)) in specs.into_iter().enumerate() {
            out[i] = (f, x, w);
            x += w + 4.0;
        }
        out
    }

    /// Computes dynamic drive chips (`Все`, `C:`, `D:`, `E:`, `F:`, ...).
    fn drive_chip_rects(&self, content_x: f32, content_w: f32) -> Vec<(Option<char>, f32, f32, bool)> {
        let mut out = Vec::with_capacity(self.drives.len() + 1);
        let max_x = content_x + content_w;
        let mut x = content_x + 44.0;
        let all_w = if self.ui_lang_ru { 40.0 } else { 36.0 };
        out.push((None, x, all_w, false));
        x += all_w + 5.0;
        for drv in &self.drives {
            let cw = if drv.removable { 44.0 } else { 34.0 };
            if x + cw > max_x {
                break;
            }
            out.push((Some(drv.letter), x, cw, drv.removable));
            x += cw + 5.0;
        }
        out
    }

    fn sort_btn_rect(content_x: f32, content_w: f32) -> (f32, f32, f32, f32) {
        let w = 156.0;
        (content_x + content_w - w, FILTER_BAR_Y, w, FILTER_BAR_H)
    }

    fn sort_menu_rect(content_x: f32, content_w: f32) -> (f32, f32, f32, f32) {
        let w = 168.0;
        let h = 12.0 + (SORT_OPTIONS.len() as f32) * 30.0;
        (content_x + content_w - w, FILTER_BAR_Y + FILTER_BAR_H + 2.0, w, h)
    }

    fn hit_tile_grid(&self, xf: f32, yf: f32, wf: f32) -> Option<(usize, bool)> {
        let content_x = RAIL_W + 10.0;
        let tiles_x = content_x + APPS_W + 16.0;
        let tiles_w = wf - tiles_x - 22.0;
        let tile_w = (tiles_w - TILE_GAP * 2.0) / 3.0;
        let tiles_bot = TILES_Y + self.tiles_viewport_h();
        if xf < tiles_x || xf > tiles_x + tiles_w || yf < TILES_Y || yf > tiles_bot {
            return None;
        }
        let vy = yf - TILES_Y + self.tiles_scroll_px;
        if vy < 0.0 {
            return None;
        }
        let row = (vy / TILE_STRIDE) as usize;
        let in_row_y = vy - (row as f32) * TILE_STRIDE;
        let rel_x = xf - tiles_x;
        let col = (rel_x / (tile_w + TILE_GAP)) as usize;
        let in_col_x = rel_x - (col as f32) * (tile_w + TILE_GAP);
        if col < 3 && in_row_y <= TILE_H && in_col_x <= tile_w {
            let idx = row * 3 + col;
            if idx < self.tiles.len() {
                let in_merge_zone = in_col_x >= tile_w * 0.20 && in_col_x <= tile_w * 0.80;
                return Some((idx, in_merge_zone));
            }
        }
        None
    }

    fn compute_hover_sig(&self, w: i32) -> u64 {
        let wf = w as f32;
        let hf = FLYOUT_H as f32;
        let xf = self.hover_x as f32;
        let yf = self.hover_y as f32;

        if let Some(menu) = &self.context_menu {
            if let Some((sx, sy, sw, sh)) = menu.submenu_rect(wf, hf)
                && xf >= sx
                && xf <= sx + sw
                && yf >= sy
                && yf <= sy + sh
            {
                let idx = ((yf - (sy + 6.0)) / 30.0).max(0.0) as u64;
                return 0x1100 | idx;
            }
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            if xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 32.0).max(0.0) as u64;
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
                let idx = self.power_popup_hit_index(py, yf).unwrap_or(99) as u64;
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
            && (SEARCH_BAR_Y..=SEARCH_BAR_Y + SEARCH_BAR_H).contains(&yf)
        {
            return 0x3F01;
        }
        if !self.is_search_mode() {
            if let Some((_, _, items)) = self.open_folder_ref() {
                let (ox, oy, ow, oh) = Self::folder_overlay_rect(w, FLYOUT_H);
                if xf >= ox && xf <= ox + ow && yf >= oy && yf <= oy + oh {
                    if yf <= oy + 44.0 {
                        if xf >= ox + ow - 34.0 {
                            return 0x8001;
                        }
                        if xf >= ox + ow - 64.0 {
                            return 0x8002;
                        }
                        return 0x8003;
                    }
                    let gx = ox + 12.0;
                    let gy = oy + 52.0;
                    let gw = ow - 24.0;
                    let cell_w = (gw - 16.0) / 3.0;
                    let cell_h = 94.0;
                    let rel_x = xf - gx;
                    let rel_y = yf - gy;
                    if rel_x >= 0.0 && rel_y >= 0.0 {
                        let col = (rel_x / (cell_w + 8.0)) as usize;
                        let row = (rel_y / (cell_h + 8.0)) as usize;
                        let in_x = rel_x - (col as f32) * (cell_w + 8.0);
                        let in_y = rel_y - (row as f32) * (cell_h + 8.0);
                        let idx = row * 3 + col;
                        if col < 3 && in_x <= cell_w && in_y <= cell_h && idx < items.len() {
                            return 0x8100 | (idx as u64);
                        }
                    }
                    return 0x80FF;
                }
            }

            let (vx, vy, vw, vh) = Self::apps_view_btn_rect();
            if xf >= vx && xf <= vx + vw && yf >= vy && yf <= vy + vh {
                return 0x4101;
            }
            let (sx, sy, sw, sh) = Self::apps_sort_btn_rect();
            if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                return 0x4102;
            }
            let (fx, fy, fw, fh) = Self::new_folder_btn_rect(w);
            if xf >= fx && xf <= fx + fw && yf >= fy && yf <= fy + fh {
                return 0x4103;
            }
            if let Some((bx, ty, th, _, _)) = self.apps_scrollbar_metrics()
                && xf >= bx - 4.0
                && xf <= bx + 8.0
                && yf >= ty
                && yf <= ty + th
            {
                return 0x4001;
            }
            if let Some((bx, ty, th, _, _)) = self.tiles_scrollbar_metrics(w)
                && xf >= bx - 6.0
                && xf <= bx + 10.0
                && yf >= ty
                && yf <= ty + th
            {
                return 0x4002;
            }
            let list_bot = hf - 16.0;
            if xf >= content_x && xf <= content_x + APPS_W && yf >= APPS_LIST_Y && yf < list_bot {
                let row = ((yf - APPS_LIST_Y + self.apps_scroll_px) / APPS_ROW_H).max(0.0) as usize;
                if row < self.apps.len() {
                    return 0x5000 | (row as u64);
                }
            }
            if let Some((idx, _)) = self.hit_tile_grid(xf, yf, wf) {
                return 0x6000 | (idx as u64);
            }
        } else {
            for (i, (_, cx, cw)) in Self::filter_chip_rects(content_x, self.ui_lang_ru)
                .iter()
                .enumerate()
            {
                if xf >= *cx
                    && xf <= *cx + *cw
                    && (FILTER_BAR_Y..=FILTER_BAR_Y + FILTER_BAR_H).contains(&yf)
                {
                    return 0x4200 | (i as u64);
                }
            }
            let (sx, sy, sw, sh) = Self::sort_btn_rect(content_x, content_w);
            if xf >= sx && xf <= sx + sw && yf >= sy && yf <= sy + sh {
                return 0x4210;
            }
            for (i, (_, cx, cw, _)) in self.drive_chip_rects(content_x, content_w).iter().enumerate() {
                if xf >= *cx
                    && xf <= *cx + *cw
                    && (DRIVE_BAR_Y..=DRIVE_BAR_Y + DRIVE_BAR_H).contains(&yf)
                {
                    return 0x4300 | (i as u64);
                }
            }
            if let Some((bx, ty, th, _, _)) = self.results_scrollbar_metrics(w)
                && xf >= bx - 6.0
                && xf <= bx + 10.0
                && yf >= ty
                && yf <= ty + th
            {
                return 0x4003;
            }
            if xf >= content_x
                && xf <= content_x + content_w
                && yf >= RESULTS_LIST_Y
                && yf < hf - 16.0
            {
                let row = ((yf - RESULTS_LIST_Y + self.results_scroll_px) / RESULTS_ROW_H)
                    .max(0.0) as usize;
                if row < self.results.len() {
                    return 0x7000 | (row as u64);
                }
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
            let caret_x =
                renderer.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
            self.input.ensure_caret_visible(caret_x, text_w);
            return true;
        }

        if self.selecting_folder_rename
            && let Some(renderer) = r
        {
            let (ix, _, iw, _) = Self::folder_rename_box_rect(w, FLYOUT_H);
            let text_x = ix + 8.0;
            let text_w = (iw - 16.0).max(20.0);
            let rel_x = (x as f32) - text_x + self.folder_rename_input.scroll_x;
            let idx = renderer.hit_test_text_char(&self.folder_rename_input.text, rel_x, FontKind::BodyBold);
            self.folder_rename_input.set_caret(idx, true);
            let caret_x = renderer.measure_text_x(
                &self.folder_rename_input.text,
                self.folder_rename_input.caret,
                FontKind::BodyBold,
            );
            self.folder_rename_input.ensure_caret_visible(caret_x, text_w);
            return true;
        }

        if let Some(drag) = self.scroll_drag {
            self.apply_scrollbar_drag(drag.col, drag.grab_offset, y as f32, w);
            return true;
        }

        if let Some(ms) = &mut self.middle_scroll {
            let prev_dir = if ms.cur_y - ms.origin_y < -MIDDLE_SCROLL_DEADZONE {
                -1i8
            } else if ms.cur_y - ms.origin_y > MIDDLE_SCROLL_DEADZONE {
                1i8
            } else {
                0i8
            };
            ms.cur_y = y as f32;
            if (ms.cur_y - ms.origin_y).abs() > 10.0 {
                ms.dragged = true;
            }
            let next_dir = if ms.cur_y - ms.origin_y < -MIDDLE_SCROLL_DEADZONE {
                -1i8
            } else if ms.cur_y - ms.origin_y > MIDDLE_SCROLL_DEADZONE {
                1i8
            } else {
                0i8
            };
            return prev_dir != next_dir;
        }

        if let Some(mut td) = self.tile_drag.take() {
            let xf = x as f32;
            let yf = y as f32;
            td.cur_x = xf;
            td.cur_y = yf;
            let dist = (xf - td.start_x).hypot(yf - td.start_y);
            if dist > 7.0 {
                td.active = true;
            }
            if td.active {
                self.update_tile_drag_hover(&mut td, w as f32);
            }
            let active = td.active;
            self.tile_drag = Some(td);
            if active {
                return true;
            }
        }

        // Sync context menu keyboard selection with mouse hover + auto-open/close folder submenu.
        let mut menu_changed = false;
        if let Some(menu) = &mut self.context_menu {
            let wf = w as f32;
            let hf = FLYOUT_H as f32;
            let xf = x as f32;
            let yf = y as f32;
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            if let Some((sx, sy, sw, sh)) = menu.submenu_rect(wf, hf)
                && xf >= sx
                && xf <= sx + sw
                && yf >= sy
                && yf <= sy + sh
            {
                let sub_idx = ((yf - (sy + 6.0)) / 30.0).max(0.0) as usize;
                let max_sub = menu.folders.len().min(8);
                let next_sub = (sub_idx < max_sub).then_some(sub_idx);
                if next_sub != menu.submenu_selected_idx {
                    menu.submenu_selected_idx = next_sub;
                    menu_changed = true;
                }
            } else if xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let idx = ((yf - (my + 6.0)) / 32.0).max(0.0) as usize;
                let next_sel = (idx < menu.items.len()).then_some(idx);
                if next_sel != menu.selected_idx {
                    menu.selected_idx = next_sel;
                    menu_changed = true;
                }
                if !menu.folders.is_empty() {
                    let want =
                        matches!(menu.items.get(idx), Some(ContextAction::AddToFolderSubmenu));
                    if want != menu.submenu_open {
                        menu.submenu_open = want;
                        menu.submenu_selected_idx = None;
                        menu_changed = true;
                    }
                }
            }
        }

        let sig = self.compute_hover_sig(w);
        if sig != self.hover_sig || menu_changed {
            self.hover_sig = sig;
            return true;
        }
        false
    }

    pub fn on_middle_down(&mut self, x: i32, y: i32, w: i32) -> StartAction {
        if self.middle_scroll.take().is_some() {
            return StartAction::ReleaseRedraw;
        }
        if self.rail_expanded || self.power_menu_open || self.open_folder_id.is_some() {
            return StartAction::None;
        }
        self.context_menu = None;
        let xf = x as f32;
        let yf = y as f32;
        let col = if self.is_search_mode() {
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
            if xf >= tiles_split_x
                && xf <= (w as f32) - 4.0
                && self.max_tiles_scroll_px() > 1.0
            {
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
        let now = Instant::now();
        self.middle_scroll = Some(MiddleScrollState {
            col,
            origin_x: xf,
            origin_y: yf,
            cur_y: yf,
            dragged: false,
            started_at: now,
            last_tick: now,
        });
        StartAction::CaptureRedraw
    }

    pub fn on_middle_up(&mut self) -> StartAction {
        if let Some(ms) = &self.middle_scroll {
            // Hold-and-drag stops on release; quick middle-click stays in sticky browser autoscroll until next click/Esc.
            if ms.dragged || ms.started_at.elapsed() >= std::time::Duration::from_millis(240) {
                self.middle_scroll = None;
                return StartAction::ReleaseRedraw;
            }
        }
        StartAction::None
    }

    pub fn on_mouse_up(&mut self) -> StartAction {
        if let Some(td) = self.tile_drag.take() {
            if td.active {
                let def_name = if self.ui_lang_ru { "Папка" } else { "Folder" };
                match td.source {
                    DragSource::Tile(src_idx) => {
                        if let Some(dst_idx) = td.hover_target_idx
                            && dst_idx != src_idx
                        {
                            if td.hover_merge {
                                self.pending_tile_op = Some(PendingTileOp::MergeTilesIntoFolder {
                                    src_idx,
                                    dst_idx,
                                    default_name: def_name.to_string(),
                                });
                            } else {
                                self.pending_tile_op = Some(PendingTileOp::ReorderTile {
                                    from_idx: src_idx,
                                    to_idx: dst_idx,
                                });
                            }
                            return StartAction::ReleaseTileOp;
                        }
                    }
                    DragSource::App { tile, .. } => {
                        if td.hover_target_idx.is_some() || td.hover_append {
                            self.pending_tile_op = Some(PendingTileOp::PinAppAt {
                                tile,
                                dst_idx: td.hover_target_idx,
                                merge_into_folder: td.hover_merge,
                                default_folder_name: def_name.to_string(),
                            });
                            return StartAction::ReleaseTileOp;
                        }
                    }
                }
                return StartAction::ReleaseRedraw;
            }
            // Short click without dragging -> launch app or tile / open folder overlay.
            match td.source {
                DragSource::Tile(src_idx) => {
                    if let Some(item) = self.tiles.get(src_idx).cloned() {
                        match item {
                            StartTileItem::App(tile) => {
                                if !tile.is_uri {
                                    self.last_launched = Some(tile.target.clone());
                                }
                                launch_tile(&tile, false);
                                return StartAction::Close;
                            }
                            StartTileItem::Folder { id, .. } => {
                                self.open_folder_id = Some(id);
                                self.folder_rename_active = false;
                                self.folder_picker_open = false;
                                return StartAction::ReleaseRedraw;
                            }
                        }
                    }
                }
                DragSource::App { entry, .. } => {
                    self.last_launched = Some(entry.path.clone());
                    launch_entry(&entry, false);
                    return StartAction::Close;
                }
            }
            return StartAction::ReleaseRedraw;
        }

        let was_capturing = self.selecting_search
            || self.selecting_folder_rename
            || self.scroll_drag.take().is_some();
        self.selecting_search = false;
        self.selecting_folder_rename = false;
        if was_capturing {
            return StartAction::ReleaseRedraw;
        }
        StartAction::None
    }

    fn folder_rename_box_rect(w: i32, h: i32) -> (f32, f32, f32, f32) {
        let (ox, oy, ow, _) = Self::folder_overlay_rect(w, h);
        (ox + 12.0, oy + 8.0, ow - 80.0, 28.0)
    }

    pub fn is_over_text_input_at(&self, x: i32, y: i32, w: i32, h: i32) -> bool {
        if self.is_over_search_bar_at(x, y, w) {
            return true;
        }
        if !self.is_search_mode()
            && self.open_folder_id.is_some()
            && self.folder_rename_active
            && self.context_menu.is_none()
        {
            let (ix, iy, iw, ih) = Self::folder_rename_box_rect(w, h);
            let xf = x as f32;
            let yf = y as f32;
            return xf >= ix && xf <= ix + iw && yf >= iy && yf <= iy + ih;
        }
        false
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
            && (SEARCH_BAR_Y..=SEARCH_BAR_Y + SEARCH_BAR_H).contains(&yf)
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
        let pw = if self.power_adv_open { 264.0 } else { 206.0 };
        let ph = if self.power_adv_open { 276.0 } else { 166.0 };
        let px = 8.0;
        let py = (h as f32) - 14.0 - 46.0 - ph - 8.0;
        (px, py, pw, ph)
    }

    fn power_popup_hit_index(&self, py: f32, yf: f32) -> Option<usize> {
        let rel = yf - (py + 8.0);
        if rel < 0.0 {
            return None;
        }
        // Rows 0..3: Sleep, Restart, Shutdown (each 36px)
        if rel < 108.0 {
            return Some((rel / 36.0) as usize);
        }
        // 8px separator before "Дополнительно"
        let adv_rel = rel - 116.0;
        if adv_rel < 0.0 {
            return None;
        }
        if adv_rel < 34.0 {
            return Some(3);
        }
        if self.power_adv_open {
            let sub = adv_rel - 36.0;
            if (0.0..108.0).contains(&sub) {
                return Some(4 + (sub / 36.0) as usize);
            }
        }
        None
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
            && (SEARCH_BAR_Y..=SEARCH_BAR_Y + SEARCH_BAR_H).contains(&yf);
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

        // 0. Context menu (and its "Add to folder" submenu) has highest hit priority when open.
        if let Some(menu) = self.context_menu.clone() {
            if let Some((sx, sy, sw, sh)) = menu.submenu_rect(wf, hf)
                && !right
                && xf >= sx
                && xf <= sx + sw
                && yf >= sy
                && yf <= sy + sh
            {
                let idx = ((yf - (sy + 6.0)) / 30.0).max(0.0) as usize;
                self.context_menu = None;
                if let Some((fid, _)) = menu.folders.get(idx) {
                    self.pending_tile_op = Some(PendingTileOp::AddToFolder {
                        folder_id: fid.clone(),
                        tile: PinnedTile {
                            name: clean_tile_display_name(&menu.name),
                            target: menu.target,
                            icon_path: menu.icon_path,
                            is_uri: menu.is_uri,
                        },
                    });
                    return StartAction::TileOp;
                }
                return StartAction::Redraw;
            }

            let (mx, my, mw, mh) = menu.rect(wf, hf);
            if !right && xf >= mx && xf <= mx + mw && yf >= my && yf <= my + mh {
                let rel_y = yf - (my + 6.0);
                let idx = (rel_y / 32.0).max(0.0) as usize;
                if let Some(act) = menu.items.get(idx).cloned() {
                    if matches!(act, ContextAction::AddToFolderSubmenu) {
                        if let Some(m) = &mut self.context_menu {
                            m.submenu_open = !m.submenu_open;
                        }
                        return StartAction::Redraw;
                    }
                    self.context_menu = None;
                    return self.execute_menu_action(&menu, act);
                }
                self.context_menu = None;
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
                match self.power_popup_hit_index(py, yf) {
                    Some(0) => return self.handle_power_click(PowerConfirm::Sleep),
                    Some(1) => {
                        if shift {
                            // Native Windows behavior: Shift + Restart directly boots into WinRE.
                            self.power_menu_open = false;
                            self.power_adv_open = false;
                            self.power_confirm = PowerConfirm::None;
                            self.power_confirm_at = None;
                            execute_power_action(PowerConfirm::WinRe);
                            return StartAction::Close;
                        }
                        return self.handle_power_click(PowerConfirm::Restart);
                    }
                    Some(2) => {
                        if shift {
                            // Native Windows behavior: Shift + Shutdown bypasses Fast Startup.
                            self.power_menu_open = false;
                            self.power_adv_open = false;
                            self.power_confirm = PowerConfirm::None;
                            self.power_confirm_at = None;
                            execute_power_action(PowerConfirm::FullShutdown);
                            return StartAction::Close;
                        }
                        return self.handle_power_click(PowerConfirm::Shutdown);
                    }
                    Some(3) => {
                        self.power_adv_open = !self.power_adv_open;
                        self.power_confirm = PowerConfirm::None;
                        self.power_confirm_at = None;
                        return StartAction::Redraw;
                    }
                    Some(4) if self.power_adv_open => {
                        return self.handle_power_click(PowerConfirm::FullShutdown);
                    }
                    Some(5) if self.power_adv_open => {
                        return self.handle_power_click(PowerConfirm::WinRe);
                    }
                    Some(6) if self.power_adv_open => {
                        return self.handle_power_click(PowerConfirm::Uefi);
                    }
                    _ => return StartAction::None,
                }
            } else {
                self.power_menu_open = false;
                self.power_adv_open = false;
                self.power_confirm = PowerConfirm::None;
                self.power_confirm_at = None;
            }
        }

        // 1.5. Open folder overlay interaction (over the right tiles column).
        if !self.is_search_mode()
            && let Some((fid, fname, items)) = self
                .open_folder_ref()
                .map(|(id, n, its)| (id.to_string(), n.to_string(), its.to_vec()))
        {
            let (ox, oy, ow, oh) = Self::folder_overlay_rect(w, h);
            if xf >= ox && xf <= ox + ow && yf >= oy && yf <= oy + oh {
                // Header bar: close button, rename button, or interactive folder-name text input
                if !right && yf <= oy + 44.0 {
                    if xf >= ox + ow - 34.0 {
                        if self.folder_rename_active {
                            self.commit_folder_rename();
                            self.open_folder_id = None;
                            self.folder_picker_open = false;
                            return StartAction::TileOp;
                        }
                        self.open_folder_id = None;
                        self.folder_picker_open = false;
                        return StartAction::Redraw;
                    }
                    if xf >= ox + ow - 64.0 {
                        if self.folder_rename_active {
                            self.commit_folder_rename();
                            return StartAction::TileOp;
                        }
                        self.begin_folder_rename(&fname);
                        return StartAction::Redraw;
                    }
                    if !self.folder_rename_active {
                        self.begin_folder_rename(&fname);
                        return StartAction::Redraw;
                    }
                    let (ix, _, iw, _) = Self::folder_rename_box_rect(w, h);
                    let text_x = ix + 8.0;
                    let text_w = (iw - 16.0).max(20.0);
                    let rel_x = xf - text_x + self.folder_rename_input.scroll_x;
                    let hit_char = r
                        .map(|ren| ren.hit_test_text_char(&self.folder_rename_input.text, rel_x, FontKind::BodyBold))
                        .unwrap_or_else(|| self.folder_rename_input.char_len());
                    if dbl {
                        self.folder_rename_input.select_word_at(hit_char);
                        self.selecting_folder_rename = false;
                        return StartAction::Redraw;
                    }
                    self.folder_rename_input.set_caret(hit_char, shift);
                    if let Some(ren) = r {
                        let caret_x = ren.measure_text_x(
                            &self.folder_rename_input.text,
                            self.folder_rename_input.caret,
                            FontKind::BodyBold,
                        );
                        self.folder_rename_input.ensure_caret_visible(caret_x, text_w);
                    }
                    self.selecting_folder_rename = true;
                    return StartAction::CaptureRedraw;
                }

                if self.folder_rename_active {
                    self.commit_folder_rename();
                    return StartAction::TileOp;
                }

                // Footer toggle button ("+ Добавить плитку" / "← Назад в папку") when folder has items
                let foot_y = oy + oh - 36.0;
                if !items.is_empty()
                    && !right
                    && yf >= foot_y
                    && yf <= oy + oh - 6.0
                    && xf >= ox + 12.0
                    && xf <= ox + ow - 12.0
                {
                    self.folder_picker_open = !self.folder_picker_open;
                    return StartAction::Redraw;
                }

                let show_picker = items.is_empty() || self.folder_picker_open;
                if show_picker {
                    let candidates: Vec<PinnedTile> = self
                        .tiles
                        .iter()
                        .filter_map(|t| match t {
                            StartTileItem::App(a) => Some(a.clone()),
                            StartTileItem::Folder { .. } => None,
                        })
                        .take(12)
                        .collect();
                    let gx = ox + 12.0;
                    let gy = oy + 72.0;
                    let gw = ow - 24.0;
                    let cell_w = (gw - 16.0) / 3.0;
                    let cell_h = 74.0;
                    let rel_x = xf - gx;
                    let rel_y = yf - gy;
                    if !right && rel_x >= 0.0 && rel_y >= 0.0 && yf < foot_y {
                        let col = (rel_x / (cell_w + 8.0)) as usize;
                        let row = (rel_y / (cell_h + 8.0)) as usize;
                        let in_x = rel_x - (col as f32) * (cell_w + 8.0);
                        let in_y = rel_y - (row as f32) * (cell_h + 8.0);
                        let idx = row * 3 + col;
                        if col < 3 && in_x <= cell_w && in_y <= cell_h
                            && let Some(tile) = candidates.get(idx).cloned()
                        {
                            self.pending_tile_op = Some(PendingTileOp::AddToFolder {
                                folder_id: fid,
                                tile,
                            });
                            return StartAction::TileOp;
                        }
                    }
                    return StartAction::Redraw;
                }

                let gx = ox + 12.0;
                let gy = oy + 52.0;
                let gw = ow - 24.0;
                let cell_w = (gw - 16.0) / 3.0;
                let cell_h = 94.0;
                let rel_x = xf - gx;
                let rel_y = yf - gy;
                if rel_x >= 0.0 && rel_y >= 0.0 && yf < foot_y {
                    let col = (rel_x / (cell_w + 8.0)) as usize;
                    let row = (rel_y / (cell_h + 8.0)) as usize;
                    let in_x = rel_x - (col as f32) * (cell_w + 8.0);
                    let in_y = rel_y - (row as f32) * (cell_h + 8.0);
                    let idx = row * 3 + col;
                    if col < 3 && in_x <= cell_w && in_y <= cell_h
                        && let Some(tile) = items.get(idx)
                    {
                        if right {
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                tile.name.clone(),
                                tile.target.clone(),
                                tile.icon_path.clone(),
                                tile.is_uri,
                                false,
                                true,
                                Some(fid),
                                Vec::new(),
                                ContextAnchor::FolderTile(idx),
                            ));
                            return StartAction::Redraw;
                        }
                        if !tile.is_uri {
                            self.last_launched = Some(tile.target.clone());
                        }
                        launch_tile(tile, false);
                        return StartAction::Close;
                    }
                }
                return StartAction::Redraw;
            } else if !right {
                // Click outside open folder closes overlay (committing any active rename).
                let had_rename = self.folder_rename_active;
                if had_rename {
                    self.commit_folder_rename();
                }
                self.open_folder_id = None;
                self.folder_picker_open = false;
                if had_rename {
                    return StartAction::TileOp;
                }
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
                            self.power_adv_open = false;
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
            && (SEARCH_BAR_Y..=SEARCH_BAR_Y + SEARCH_BAR_H).contains(&yf)
        {
            if !self.input.text.is_empty() && xf >= content_x + content_w - 34.0 {
                return StartAction::ClearSearch;
            }
            self.folder_rename_active = false;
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
                let caret_x =
                    ren.measure_text_x(&self.input.text, self.input.caret, FontKind::BodyBold);
                self.input.ensure_caret_visible(caret_x, text_w);
            }
            self.selecting_search = true;
            return StartAction::CaptureRedraw;
        }

        if !self.is_search_mode() {
            // 2.7. Left column view selector + sort toggle + right column "+ Folder" button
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
                let (fx, fy, fw, fh) = Self::new_folder_btn_rect(w);
                if xf >= fx && xf <= fx + fw && yf >= fy && yf <= fy + fh {
                    let def_name = if self.ui_lang_ru {
                        "Новая папка"
                    } else {
                        "New folder"
                    };
                    self.pending_tile_op = Some(PendingTileOp::CreateFolder {
                        name: def_name.to_string(),
                        initial: Vec::new(),
                        open_and_rename: true,
                    });
                    return StartAction::TileOp;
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
            let apps_w = APPS_W;
            let list_y = APPS_LIST_Y;
            let list_bot = hf - 16.0;
            if xf >= apps_x && xf <= apps_x + apps_w && yf >= list_y && yf < list_bot {
                let virtual_y = yf - list_y + self.apps_scroll_px;
                if virtual_y >= 0.0 {
                    let idx = (virtual_y / APPS_ROW_H) as usize;
                    if let Some(app) = self.apps.get(idx) {
                        if right {
                            let pinned = self.is_target_pinned(&app.path);
                            let folders = self.folder_list();
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                app.name.clone(),
                                app.path.clone(),
                                app.path.clone(),
                                false,
                                app.kind == EntryKind::Folder,
                                pinned,
                                None,
                                folders,
                                ContextAnchor::App(idx),
                            ));
                            return StartAction::Redraw;
                        }
                        let app_clone = app.clone();
                        let icon_path = if app_clone.kind == EntryKind::ControlPanel {
                            crate::flyouts::search_index::control_panel_icon_source(&app_clone.path)
                        } else {
                            app_clone.path.clone()
                        };
                        let tile = PinnedTile {
                            name: clean_tile_display_name(&app_clone.name),
                            target: app_clone.path.clone(),
                            icon_path,
                            is_uri: app_clone.kind == EntryKind::Settings,
                        };
                        self.tile_drag = Some(TileDragState {
                            source: DragSource::App {
                                entry: Box::new(app_clone),
                                tile,
                            },
                            start_x: xf,
                            start_y: yf,
                            cur_x: xf,
                            cur_y: yf,
                            active: false,
                            hover_target_idx: None,
                            hover_merge: false,
                            hover_append: false,
                            last_tick: Instant::now(),
                        });
                        return StartAction::CaptureRedraw;
                    }
                }
            }

            // 4. Right column: Start Screen Tiles (3-column grid with folders + drag-and-drop)
            if let Some((idx, _)) = self.hit_tile_grid(xf, yf, wf)
                && let Some(item) = self.tiles.get(idx).cloned()
            {
                if right {
                    match item {
                        StartTileItem::App(tile) => {
                            let folders = self.folder_list();
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                tile.name,
                                tile.target,
                                tile.icon_path,
                                tile.is_uri,
                                false,
                                true,
                                None,
                                folders,
                                ContextAnchor::Tile(idx),
                            ));
                        }
                        StartTileItem::Folder { id, name, .. } => {
                            self.context_menu = Some(StartContextMenu::for_tile_folder(
                                xf,
                                yf,
                                id,
                                name,
                                ContextAnchor::Tile(idx),
                            ));
                        }
                    }
                    return StartAction::Redraw;
                }
                self.tile_drag = Some(TileDragState {
                    source: DragSource::Tile(idx),
                    start_x: xf,
                    start_y: yf,
                    cur_x: xf,
                    cur_y: yf,
                    active: false,
                    hover_target_idx: None,
                    hover_merge: false,
                    hover_append: false,
                    last_tick: Instant::now(),
                });
                return StartAction::CaptureRedraw;
            } else if right {
                let tiles_x = content_x + APPS_W + 16.0;
                if xf >= tiles_x && xf <= wf - 10.0 && yf >= APPS_LIST_Y && yf < hf - 12.0 {
                    self.context_menu = Some(StartContextMenu::for_empty_tiles(xf, yf));
                    return StartAction::Redraw;
                }
            }
        } else {
            // Filter chips + sort selector bar
            if !right {
                for (flt, cx, cw) in Self::filter_chip_rects(content_x, self.ui_lang_ru) {
                    if xf >= cx
                        && xf <= cx + cw
                        && (FILTER_BAR_Y..=FILTER_BAR_Y + FILTER_BAR_H).contains(&yf)
                    {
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
                // Drive chips bar
                for (drv_opt, cx, cw, _) in self.drive_chip_rects(content_x, content_w) {
                    if xf >= cx
                        && xf <= cx + cw
                        && (DRIVE_BAR_Y..=DRIVE_BAR_Y + DRIVE_BAR_H).contains(&yf)
                    {
                        if self.drive_filter != drv_opt {
                            self.drive_filter = drv_opt;
                            self.sort_menu_open = false;
                            return StartAction::Requery;
                        }
                        return StartAction::Redraw;
                    }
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

            // Live Rust search results (scrollable up to 80 matches)
            let list_bot = hf - 16.0;
            let row_w = if self.results_scrollbar_metrics(w).is_some() {
                content_w - 10.0
            } else {
                content_w
            };
            if xf >= content_x
                && xf <= content_x + row_w
                && yf >= RESULTS_LIST_Y
                && yf < list_bot
            {
                let virtual_y = yf - RESULTS_LIST_Y + self.results_scroll_px;
                if virtual_y >= 0.0 {
                    let row = (virtual_y / RESULTS_ROW_H) as usize;
                    if let Some(entry) = self.results.get(row) {
                        if right {
                            let pinned = self.is_target_pinned(&entry.path);
                            let folders = self.folder_list();
                            let icon_path = if entry.kind == EntryKind::ControlPanel {
                                crate::flyouts::search_index::control_panel_icon_source(&entry.path)
                            } else {
                                entry.path.clone()
                            };
                            self.context_menu = Some(StartContextMenu::for_item(
                                xf,
                                yf,
                                entry.name.clone(),
                                entry.path.clone(),
                                icon_path,
                                entry.kind == EntryKind::Settings,
                                entry.kind == EntryKind::Folder,
                                pinned,
                                None,
                                folders,
                                ContextAnchor::Result(row),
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

    fn execute_menu_action(&mut self, menu: &StartContextMenu, act: ContextAction) -> StartAction {
        match act {
            ContextAction::Open => {
                if !menu.is_uri {
                    self.last_launched = Some(menu.target.clone());
                }
                launch_shell_target(&menu.target, menu.is_uri);
                StartAction::Close
            }
            ContextAction::RunAsAdmin => {
                let resolved =
                    resolve_lnk_target(&menu.target).unwrap_or_else(|| menu.target.clone());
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
            ContextAction::PinToStart => {
                self.pending_tile_op = Some(PendingTileOp::PinApp(PinnedTile {
                    name: clean_tile_display_name(&menu.name),
                    target: menu.target.clone(),
                    icon_path: menu.icon_path.clone(),
                    is_uri: menu.is_uri,
                }));
                StartAction::TileOp
            }
            ContextAction::UnpinFromStart => {
                self.pending_tile_op = Some(PendingTileOp::UnpinApp(menu.target.clone()));
                StartAction::TileOp
            }
            ContextAction::CreateEmptyFolder => {
                let def_name = if self.ui_lang_ru { "Новая папка" } else { "New folder" };
                self.pending_tile_op = Some(PendingTileOp::CreateFolder {
                    name: def_name.to_string(),
                    initial: Vec::new(),
                    open_and_rename: true,
                });
                StartAction::TileOp
            }
            ContextAction::CreateFolderWithItem => {
                let def_name = if self.ui_lang_ru { "Папка" } else { "Folder" };
                self.pending_tile_op = Some(PendingTileOp::CreateFolder {
                    name: def_name.to_string(),
                    initial: vec![PinnedTile {
                        name: clean_tile_display_name(&menu.name),
                        target: menu.target.clone(),
                        icon_path: menu.icon_path.clone(),
                        is_uri: menu.is_uri,
                    }],
                    open_and_rename: true,
                });
                StartAction::TileOp
            }
            ContextAction::AddToFolderSubmenu => StartAction::Redraw,
            ContextAction::OpenFolder(fid) => {
                self.open_folder_id = Some(fid);
                self.folder_rename_active = false;
                StartAction::Redraw
            }
            ContextAction::RenameFolder(fid) => {
                self.open_folder_id = Some(fid);
                self.begin_folder_rename(&menu.name);
                StartAction::Redraw
            }
            ContextAction::UngroupFolder(fid) => {
                self.pending_tile_op = Some(PendingTileOp::UngroupFolder(fid));
                StartAction::TileOp
            }
            ContextAction::DeleteFolder(fid) => {
                self.pending_tile_op = Some(PendingTileOp::DeleteFolder(fid));
                StartAction::TileOp
            }
            ContextAction::RemoveFromFolder(fid) => {
                self.pending_tile_op = Some(PendingTileOp::RemoveFromFolder {
                    folder_id: fid,
                    target: menu.target.clone(),
                    move_to_root: true,
                });
                StartAction::TileOp
            }
        }
    }

    fn handle_power_click(&mut self, kind: PowerConfirm) -> StartAction {
        if self.power_confirm == kind {
            self.power_confirm = PowerConfirm::None;
            self.power_confirm_at = None;
            self.power_menu_open = false;
            self.power_adv_open = false;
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

        // 1. Top Search Bar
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
            && !self.sort_menu_open
            && self.open_folder_id.is_none();

        if !self.is_search_mode() {
            // 2. Middle column: All Apps / View Selector + Sort Toggle
            let apps_x = content_x;
            let apps_w = APPS_W;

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
            let in_apps_clip =
                (self.hover_y as f32) >= list_y && (self.hover_y as f32) <= list_y + list_h;

            r.push_clip(apps_x - 2.0, list_y, apps_w + 4.0, list_h);
            for abs_idx in first_app..last_app {
                let app = &self.apps[abs_idx];
                let ry = list_y + (abs_idx as f32) * APPS_ROW_H - self.apps_scroll_px;
                let hov = in_apps_clip
                    && no_overlay
                    && self.hit(apps_x, ry, apps_w, APPS_ROW_H - 2.0);
                let is_ctx = self
                    .context_menu
                    .as_ref()
                    .is_some_and(|m| m.anchor == ContextAnchor::App(abs_idx));
                if is_ctx || abs_idx == self.selected || hov {
                    r.fill_rounded_rect(
                        apps_x,
                        ry,
                        apps_w,
                        APPS_ROW_H - 2.0,
                        9.0,
                        if is_ctx {
                            pal.accent_soft
                        } else if hov {
                            pal.card_hover
                        } else {
                            pal.accent_soft
                        },
                    );
                    if is_ctx {
                        r.stroke_rounded_rect(
                            apps_x,
                            ry,
                            apps_w,
                            APPS_ROW_H - 2.0,
                            9.0,
                            1.4,
                            pal.accent,
                        );
                    }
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

            r.draw_line(
                apps_x + apps_w + 8.0,
                66.0,
                apps_x + apps_w + 8.0,
                hf - 18.0,
                1.0,
                pal.divider,
            );

            // 3. Right column: Start Screen Tiles + Folders + "+ Folder" button
            let tiles_x = apps_x + apps_w + 16.0;
            let tiles_w = wf - tiles_x - 22.0;
            let (fx, fy, fw, fh) = Self::new_folder_btn_rect(w);

            r.draw_text(
                if ru { "Начальный экран" } else { "Start" },
                tiles_x + 2.0,
                60.0,
                tiles_w - fw - 70.0,
                20.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            let total_rows = self.tiles.len().div_ceil(3);
            if total_rows > VISIBLE_TILE_ROWS {
                let first_vis_row = (self.tiles_scroll_px / TILE_STRIDE).round().max(0.0) as usize;
                let page_txt = format!(
                    "{}–{}/{}",
                    (first_vis_row * 3 + 1).min(self.tiles.len()),
                    ((first_vis_row + VISIBLE_TILE_ROWS) * 3).min(self.tiles.len()),
                    self.tiles.len()
                );
                r.draw_text(
                    &page_txt,
                    fx - 74.0,
                    60.0,
                    68.0,
                    20.0,
                    FontKind::Xs,
                    TextAlign::Right,
                    pal.muted,
                );
            }

            let nf_hov = no_overlay && self.hit(fx, fy, fw, fh);
            r.fill_rounded_rect(
                fx,
                fy,
                fw,
                fh,
                7.0,
                if nf_hov { pal.card_hover } else { pal.card_bg },
            );
            r.stroke_rounded_rect(
                fx,
                fy,
                fw,
                fh,
                7.0,
                0.9,
                if nf_hov { pal.accent } else { pal.border },
            );
            r.draw_text(
                if ru { "+ Папка" } else { "+ Folder" },
                fx,
                fy,
                fw,
                fh,
                FontKind::Xs,
                TextAlign::Center,
                if nf_hov { pal.text } else { pal.muted },
            );

            let tile_w = (tiles_w - TILE_GAP * 2.0) / 3.0;
            let tiles_view_h = self.tiles_viewport_h();
            let first_row = (self.tiles_scroll_px / TILE_STRIDE).floor().max(0.0) as usize;
            let last_row = (((self.tiles_scroll_px + tiles_view_h) / TILE_STRIDE)
                .ceil()
                .max(0.0) as usize)
                .min(total_rows);
            let in_tiles_clip = (self.hover_y as f32) >= TILES_Y
                && (self.hover_y as f32) <= TILES_Y + tiles_view_h;
            let active_drag = self.tile_drag.as_ref().filter(|d| d.active);

            r.push_clip(tiles_x - 2.0, TILES_Y - 1.0, tiles_w + 4.0, tiles_view_h + 2.0);
            for row in first_row..last_row {
                for col in 0..3 {
                    let idx = row * 3 + col;
                    let Some(item) = self.tiles.get(idx) else {
                        break;
                    };
                    let tx = tiles_x + (col as f32) * (tile_w + TILE_GAP);
                    let ty = TILES_Y + (row as f32) * TILE_STRIDE - self.tiles_scroll_px;
                    let is_drag_src = active_drag
                        .is_some_and(|d| matches!(d.source, DragSource::Tile(si) if si == idx));
                    let is_merge_dst = active_drag
                        .is_some_and(|d| d.hover_target_idx == Some(idx) && d.hover_merge);
                    let is_reorder_dst = active_drag
                        .is_some_and(|d| d.hover_target_idx == Some(idx) && !d.hover_merge);
                    let hov = active_drag.is_none()
                        && in_tiles_clip
                        && no_overlay
                        && self.hit(tx, ty, tile_w, TILE_H);
                    let is_ctx = self
                        .context_menu
                        .as_ref()
                        .is_some_and(|m| m.anchor == ContextAnchor::Tile(idx));

                    let fill = if is_merge_dst || is_ctx {
                        pal.accent_soft
                    } else if hov {
                        pal.card_hover
                    } else if is_drag_src {
                        RgbaF {
                            a: pal.card_bg.a * 0.45,
                            ..pal.card_bg
                        }
                    } else {
                        pal.card_bg
                    };
                    let border = if is_merge_dst || is_ctx || hov {
                        pal.accent
                    } else {
                        pal.border
                    };
                    r.fill_rounded_rect(tx, ty, tile_w, TILE_H, 12.0, fill);
                    r.stroke_rounded_rect(
                        tx,
                        ty,
                        tile_w,
                        TILE_H,
                        12.0,
                        if is_merge_dst {
                            1.8
                        } else if is_ctx {
                            1.5
                        } else {
                            1.0
                        },
                        border,
                    );
                    if is_reorder_dst {
                        r.fill_rounded_rect(tx - 4.0, ty + 8.0, 3.0, TILE_H - 16.0, 1.5, pal.accent);
                    }

                    match item {
                        StartTileItem::App(tile) => {
                            let ix = tx + (tile_w - 34.0) * 0.5;
                            let drew = if !tile.icon_path.is_empty() {
                                r.draw_file_icon(&tile.icon_path, ix, ty + 18.0, 34.0)
                            } else {
                                false
                            };
                            if !drew {
                                draw_gear_glyph_scaled(
                                    r,
                                    tx + tile_w * 0.5,
                                    ty + 35.0,
                                    1.85,
                                    pal.accent,
                                );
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
                        StartTileItem::Folder { name, items, .. } => {
                            // 2×2 mini-icon grid inside a subtle glass pocket
                            let box_s = 46.0;
                            let bx = tx + (tile_w - box_s) * 0.5;
                            let by = ty + 12.0;
                            r.fill_rounded_rect(bx, by, box_s, box_s, 10.0, pal.card_active);
                            r.stroke_rounded_rect(bx, by, box_s, box_s, 10.0, 0.9, pal.border);
                            if items.is_empty() {
                                draw_folder_outline_glyph(
                                    r,
                                    bx + box_s * 0.5,
                                    by + box_s * 0.5,
                                    pal.accent,
                                );
                            } else {
                                for (k, sub) in items.iter().take(4).enumerate() {
                                    let mx = bx + 4.0 + ((k % 2) as f32) * 20.0;
                                    let my = by + 4.0 + ((k / 2) as f32) * 20.0;
                                    let drew = !sub.icon_path.is_empty()
                                        && r.draw_file_icon(&sub.icon_path, mx, my, 18.0);
                                    if !drew {
                                        r.fill_rounded_rect(mx + 2.0, my + 2.0, 14.0, 14.0, 3.0, pal.accent_soft);
                                    }
                                }
                            }
                            if !items.is_empty() {
                                let cnt = items.len().to_string();
                                r.draw_text(
                                    &cnt,
                                    tx + tile_w - 22.0,
                                    ty + 4.0,
                                    16.0,
                                    16.0,
                                    FontKind::Xs,
                                    TextAlign::Right,
                                    pal.muted,
                                );
                            }
                            r.draw_text(
                                name,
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
                }
            }
            r.pop_clip();

            if active_drag.is_some_and(|d| d.hover_append) {
                r.stroke_rounded_rect(
                    tiles_x - 2.0,
                    TILES_Y - 1.0,
                    tiles_w + 4.0,
                    tiles_view_h + 2.0,
                    12.0,
                    1.6,
                    pal.accent,
                );
            }

            // Drag ghost preview floating under cursor across the full flyout width
            if let Some(td) = active_drag {
                let ghost_info: Option<(&str, Option<&str>)> = match &td.source {
                    DragSource::Tile(si) => self.tiles.get(*si).map(|item| match item {
                        StartTileItem::App(t) => (
                            t.name.as_str(),
                            (!t.icon_path.is_empty()).then_some(t.icon_path.as_str()),
                        ),
                        StartTileItem::Folder { name, .. } => (name.as_str(), None),
                    }),
                    DragSource::App { tile, .. } => Some((
                        tile.name.as_str(),
                        (!tile.icon_path.is_empty()).then_some(tile.icon_path.as_str()),
                    )),
                };
                if let Some((lbl, icon_opt)) = ghost_info {
                    let gw = tile_w.min(96.0);
                    let gh = 72.0;
                    let gx = (td.cur_x - gw * 0.5).clamp(content_x, wf - gw - 8.0);
                    let gy = (td.cur_y - gh * 0.5).clamp(SEARCH_BAR_Y, hf - gh - 8.0);
                    r.fill_rounded_rect(gx, gy, gw, gh, 12.0, pal.card_active);
                    r.stroke_rounded_rect(gx, gy, gw, gh, 12.0, 1.5, pal.accent);
                    if let Some(ico) = icon_opt {
                        let _ = r.draw_file_icon(ico, gx + (gw - 24.0) * 0.5, gy + 10.0, 24.0);
                    }
                    r.draw_text(
                        lbl,
                        gx + 4.0,
                        gy + 40.0,
                        gw - 8.0,
                        24.0,
                        FontKind::Xs,
                        TextAlign::Center,
                        pal.text,
                    );
                }
            }

            if let Some((bar_x, track_y, track_h, thumb_y, thumb_h)) = self.tiles_scrollbar_metrics(w)
            {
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

            // 3.5. Open folder overlay (glass card over right column)
            if let Some((_, fname, items)) = self.open_folder_ref() {
                let (ox, oy, ow, oh) = Self::folder_overlay_rect(w, h);
                r.fill_rounded_rect(ox, oy, ow, oh, 14.0, pal.card_active);
                r.stroke_rounded_rect(ox, oy, ow, oh, 14.0, 1.25, pal.accent);

                // Header: inline rename input or clickable title + edit & close buttons
                if self.folder_rename_active {
                    let ix = ox + 12.0;
                    let iy = oy + 8.0;
                    let iw = ow - 80.0;
                    let ih = 28.0;
                    let sx = self.folder_rename_input.scroll_x;
                    r.fill_rounded_rect(ix, iy, iw, ih, 8.0, pal.card_bg);
                    r.stroke_rounded_rect(ix, iy, iw, ih, 8.0, 1.2, pal.accent);
                    r.push_clip(ix + 6.0, iy + 2.0, iw - 12.0, ih - 4.0);
                    if let Some((s, e)) = self.folder_rename_input.selection_range() {
                        let x1 = r.measure_text_x(&self.folder_rename_input.text, s, FontKind::BodyBold) - sx;
                        let x2 = r.measure_text_x(&self.folder_rename_input.text, e, FontKind::BodyBold) - sx;
                        r.fill_rounded_rect(ix + 8.0 + x1, iy + 4.0, (x2 - x1).max(2.0), ih - 8.0, 3.0, pal.accent_soft);
                    }
                    r.draw_text(
                        &self.folder_rename_input.text,
                        ix + 8.0 - sx,
                        iy,
                        (iw - 16.0) + sx + 200.0,
                        ih,
                        FontKind::BodyBold,
                        TextAlign::Left,
                        pal.text,
                    );
                    if self.folder_rename_input.is_caret_visible() {
                        let cx = ix
                            + 8.0
                            + r.measure_text_x(
                                &self.folder_rename_input.text,
                                self.folder_rename_input.caret,
                                FontKind::BodyBold,
                            )
                            - sx;
                        r.draw_line(cx, iy + 5.0, cx, iy + ih - 5.0, 1.5, pal.accent);
                    }
                    r.pop_clip();
                } else {
                    r.draw_text(
                        fname,
                        ox + 14.0,
                        oy + 8.0,
                        ow - 84.0,
                        28.0,
                        FontKind::BodyBold,
                        TextAlign::Left,
                        pal.text,
                    );
                }

                // Rename button (pencil)
                let rx = ox + ow - 62.0;
                let ry = oy + 10.0;
                let r_hov = self.context_menu.is_none() && self.hit(rx, ry, 24.0, 24.0);
                if r_hov || self.folder_rename_active {
                    r.fill_rounded_rect(
                        rx,
                        ry,
                        24.0,
                        24.0,
                        6.0,
                        if self.folder_rename_active { pal.accent_soft } else { pal.card_hover },
                    );
                }
                draw_pencil_glyph(r, rx + 12.0, ry + 12.0, if r_hov || self.folder_rename_active { pal.accent } else { pal.muted });

                // Close folder overlay button (×)
                let cx = ox + ow - 32.0;
                let cy = oy + 10.0;
                let c_hov = self.context_menu.is_none() && self.hit(cx, cy, 24.0, 24.0);
                if c_hov {
                    r.fill_rounded_rect(cx, cy, 24.0, 24.0, 6.0, pal.card_hover);
                }
                r.draw_text("×", cx, cy - 1.0, 24.0, 24.0, FontKind::BodyBold, TextAlign::Center, if c_hov { pal.text } else { pal.muted });

                r.draw_line(ox + 12.0, oy + 44.0, ox + ow - 12.0, oy + 44.0, 1.0, pal.divider);

                let foot_y = oy + oh - 36.0;
                let show_picker = items.is_empty() || self.folder_picker_open;
                if show_picker {
                    r.draw_text(
                        if ru {
                            "Нажмите на плитку, чтобы добавить в папку:"
                        } else {
                            "Click a tile to add to this folder:"
                        },
                        ox + 14.0,
                        oy + 48.0,
                        ow - 28.0,
                        20.0,
                        FontKind::Xs,
                        TextAlign::Left,
                        pal.muted,
                    );
                    let candidates: Vec<&PinnedTile> = self
                        .tiles
                        .iter()
                        .filter_map(|t| match t {
                            StartTileItem::App(a) => Some(a),
                            StartTileItem::Folder { .. } => None,
                        })
                        .take(12)
                        .collect();
                    let gx = ox + 12.0;
                    let gy = oy + 72.0;
                    let gw = ow - 24.0;
                    let cell_w = (gw - 16.0) / 3.0;
                    let cell_h = 74.0;
                    r.push_clip(ox + 6.0, oy + 68.0, ow - 12.0, (foot_y - (oy + 70.0)).max(20.0));
                    for (idx, tile) in candidates.iter().enumerate() {
                        let col = idx % 3;
                        let row = idx / 3;
                        let tx = gx + (col as f32) * (cell_w + 8.0);
                        let ty = gy + (row as f32) * (cell_h + 8.0);
                        let hov = self.context_menu.is_none() && self.hit(tx, ty, cell_w, cell_h);
                        r.fill_rounded_rect(
                            tx,
                            ty,
                            cell_w,
                            cell_h,
                            10.0,
                            if hov { pal.accent_soft } else { pal.card_bg },
                        );
                        r.stroke_rounded_rect(
                            tx,
                            ty,
                            cell_w,
                            cell_h,
                            10.0,
                            1.0,
                            if hov { pal.accent } else { pal.border },
                        );
                        let ix = tx + (cell_w - 26.0) * 0.5;
                        let drew = !tile.icon_path.is_empty()
                            && r.draw_file_icon(&tile.icon_path, ix, ty + 10.0, 26.0);
                        if !drew {
                            draw_gear_glyph_scaled(r, tx + cell_w * 0.5, ty + 23.0, 1.3, pal.accent);
                        }
                        r.draw_text(
                            &tile.name,
                            tx + 4.0,
                            ty + 42.0,
                            cell_w - 8.0,
                            28.0,
                            FontKind::Xs,
                            TextAlign::Center,
                            pal.text,
                        );
                    }
                    r.pop_clip();
                } else {
                    let gx = ox + 12.0;
                    let gy = oy + 52.0;
                    let gw = ow - 24.0;
                    let cell_w = (gw - 16.0) / 3.0;
                    let cell_h = 94.0;
                    r.push_clip(ox + 6.0, oy + 46.0, ow - 12.0, (foot_y - (oy + 50.0)).max(20.0));
                    for (idx, tile) in items.iter().take(12).enumerate() {
                        let col = idx % 3;
                        let row = idx / 3;
                        let tx = gx + (col as f32) * (cell_w + 8.0);
                        let ty = gy + (row as f32) * (cell_h + 8.0);
                        let hov = self.context_menu.is_none() && self.hit(tx, ty, cell_w, cell_h);
                        let is_ctx = self
                            .context_menu
                            .as_ref()
                            .is_some_and(|m| m.anchor == ContextAnchor::FolderTile(idx));
                        r.fill_rounded_rect(
                            tx,
                            ty,
                            cell_w,
                            cell_h,
                            10.0,
                            if is_ctx {
                                pal.accent_soft
                            } else if hov {
                                pal.card_hover
                            } else {
                                pal.card_bg
                            },
                        );
                        r.stroke_rounded_rect(
                            tx,
                            ty,
                            cell_w,
                            cell_h,
                            10.0,
                            if is_ctx { 1.4 } else { 1.0 },
                            if is_ctx || hov { pal.accent } else { pal.border },
                        );
                        let ix = tx + (cell_w - 30.0) * 0.5;
                        let drew = !tile.icon_path.is_empty()
                            && r.draw_file_icon(&tile.icon_path, ix, ty + 14.0, 30.0);
                        if !drew {
                            draw_gear_glyph_scaled(r, tx + cell_w * 0.5, ty + 29.0, 1.5, pal.accent);
                        }
                        r.draw_text(
                            &tile.name,
                            tx + 4.0,
                            ty + 54.0,
                            cell_w - 8.0,
                            34.0,
                            FontKind::Xs,
                            TextAlign::Center,
                            pal.text,
                        );
                    }
                    r.pop_clip();
                }

                // Footer action button ("+ Добавить плитку" / "Готово")
                let f_hov = self.context_menu.is_none() && self.hit(ox + 12.0, foot_y, ow - 24.0, 28.0);
                r.fill_rounded_rect(
                    ox + 12.0,
                    foot_y,
                    ow - 24.0,
                    28.0,
                    8.0,
                    if f_hov { pal.accent_soft } else { pal.card_bg },
                );
                r.stroke_rounded_rect(
                    ox + 12.0,
                    foot_y,
                    ow - 24.0,
                    28.0,
                    8.0,
                    1.0,
                    if f_hov { pal.accent } else { pal.border },
                );
                let foot_lbl = if !items.is_empty() && self.folder_picker_open {
                    if ru { "← Назад в папку" } else { "← Back to folder" }
                } else if items.is_empty() {
                    if ru { "Или перетащите любую плитку на папку" } else { "Or drag any tile onto the folder" }
                } else if ru {
                    "+ Добавить плитку"
                } else {
                    "+ Add tile"
                };
                r.draw_text(
                    foot_lbl,
                    ox + 12.0,
                    foot_y,
                    ow - 24.0,
                    28.0,
                    FontKind::Xs,
                    TextAlign::Center,
                    if f_hov { pal.accent } else { pal.text },
                );
            }
        } else {
            // Search filter chips & sort selector bar (row 1)
            for (flt, cx, cw) in Self::filter_chip_rects(content_x, ru) {
                let active = self.search_filter == flt;
                let hov = no_overlay && self.hit(cx, FILTER_BAR_Y, cw, FILTER_BAR_H);
                r.fill_rounded_rect(
                    cx,
                    FILTER_BAR_Y,
                    cw,
                    FILTER_BAR_H,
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
                    FILTER_BAR_Y,
                    cw,
                    FILTER_BAR_H,
                    8.0,
                    1.0,
                    if active { pal.accent } else { pal.border },
                );
                r.draw_text(
                    search_filter_label(flt, ru),
                    cx,
                    FILTER_BAR_Y,
                    cw,
                    FILTER_BAR_H,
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

            // Dynamic drive chips bar (row 2)
            r.draw_text(
                if ru { "Диск:" } else { "Drive:" },
                content_x + 2.0,
                DRIVE_BAR_Y,
                40.0,
                DRIVE_BAR_H,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );
            for (drv_opt, cx, cw, removable) in self.drive_chip_rects(content_x, content_w) {
                let active = self.drive_filter == drv_opt;
                let hov = no_overlay && self.hit(cx, DRIVE_BAR_Y, cw, DRIVE_BAR_H);
                r.fill_rounded_rect(
                    cx,
                    DRIVE_BAR_Y,
                    cw,
                    DRIVE_BAR_H,
                    7.0,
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
                    DRIVE_BAR_Y,
                    cw,
                    DRIVE_BAR_H,
                    7.0,
                    0.9,
                    if active { pal.accent } else { pal.border },
                );
                let lbl = match drv_opt {
                    None => if ru { "Все".to_string() } else { "All".to_string() },
                    Some(c) if removable => format!("{c}:•"),
                    Some(c) => format!("{c}:"),
                };
                r.draw_text(
                    &lbl,
                    cx,
                    DRIVE_BAR_Y,
                    cw,
                    DRIVE_BAR_H,
                    FontKind::Xs,
                    TextAlign::Center,
                    if active || hov { pal.text } else { pal.muted },
                );
            }

            if self.results.is_empty() {
                let empty_msg = if self.search_pending {
                    if ru { "Поиск..." } else { "Searching..." }
                } else if ru {
                    "Ничего не найдено"
                } else {
                    "No matches found"
                };
                r.draw_text(
                    empty_msg,
                    content_x,
                    172.0,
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
                let last_res = (((self.results_scroll_px + list_h) / RESULTS_ROW_H)
                    .ceil()
                    .max(0.0) as usize)
                    .min(self.results.len());
                let in_res_clip = (self.hover_y as f32) >= RESULTS_LIST_Y
                    && (self.hover_y as f32) <= RESULTS_LIST_Y + list_h;

                r.push_clip(content_x - 2.0, RESULTS_LIST_Y, row_w + 4.0, list_h);
                for i in first_res..last_res {
                    let entry = &self.results[i];
                    let ry = RESULTS_LIST_Y + (i as f32) * RESULTS_ROW_H - self.results_scroll_px;
                    let hov = in_res_clip
                        && no_overlay
                        && self.hit(content_x, ry, row_w, RESULTS_ROW_H - 4.0);
                    let is_sel = i == self.selected;
                    let is_ctx = self
                        .context_menu
                        .as_ref()
                        .is_some_and(|m| m.anchor == ContextAnchor::Result(i));
                    if is_ctx || is_sel || hov {
                        r.fill_rounded_rect(
                            content_x,
                            ry,
                            row_w,
                            RESULTS_ROW_H - 4.0,
                            10.0,
                            if is_ctx || is_sel {
                                pal.accent_soft
                            } else {
                                pal.card_hover
                            },
                        );
                        if is_ctx {
                            r.stroke_rounded_rect(
                                content_x,
                                ry,
                                row_w,
                                RESULTS_ROW_H - 4.0,
                                10.0,
                                1.4,
                                pal.accent,
                            );
                        }
                    }
                    let icon_drawn = match entry.kind {
                        EntryKind::Settings => {
                            let ok = r.draw_file_icon(&entry.path, content_x + 10.0, ry + 10.0, 24.0);
                            if !ok {
                                draw_gear_glyph(r, content_x + 22.0, ry + 22.0, pal.accent);
                            }
                            true
                        }
                        EntryKind::ControlPanel => {
                            let icon_src =
                                crate::flyouts::search_index::control_panel_icon_source(&entry.path);
                            r.draw_file_icon(&icon_src, content_x + 10.0, ry + 10.0, 24.0)
                        }
                        EntryKind::Registry => {
                            r.draw_file_icon(r"C:\Windows\regedit.exe", content_x + 10.0, ry + 10.0, 24.0)
                        }
                        _ => r.draw_file_icon(&entry.path, content_x + 10.0, ry + 10.0, 24.0),
                    };
                    if !icon_drawn {
                        draw_gear_glyph(r, content_x + 22.0, ry + 22.0, pal.muted);
                    }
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
                    let subtitle = match entry.kind {
                        EntryKind::Settings => {
                            if ru { "Параметры Windows" } else { "Windows Settings" }
                        }
                        EntryKind::ControlPanel => {
                            if ru { "Панель управления" } else { "Control Panel" }
                        }
                        _ => entry.path.as_str(),
                    };
                    r.draw_text(
                        subtitle,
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
                        EntryKind::Settings => (if ru { "Параметры" } else { "Settings" }).to_string(),
                        EntryKind::ControlPanel => {
                            (if ru { "Панель упр." } else { "Control Panel" }).to_string()
                        }
                        EntryKind::Registry => (if ru { "Реестр" } else { "Registry" }).to_string(),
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

        // 4. Left Vertical Rail (smoothly animated width & label fade-in)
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
            let hov = self.context_menu.is_none() && self.hit(bx, ry, bw, bh);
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

        if !self.rail_expanded
            && ease < 0.05
            && !self.power_menu_open
            && self.context_menu.is_none()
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

        // 5. Power Popup Menu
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
                    _ => {}
                }
                r.draw_text(label, px + 42.0, iy, pw - 52.0, 34.0, FontKind::Sm, TextAlign::Left, tc);
            }

            // Separator + Collapsible "Дополнительно ▸ / ▾"
            let sep_y = py + 8.0 + 111.0;
            r.draw_line(px + 12.0, sep_y, px + pw - 12.0, sep_y, 1.0, pal.border);

            let adv_y = py + 8.0 + 116.0;
            let adv_hov = self.hit(px + 6.0, adv_y, pw - 12.0, 34.0);
            if adv_hov || self.power_adv_open {
                r.fill_rounded_rect(
                    px + 6.0,
                    adv_y,
                    pw - 12.0,
                    34.0,
                    8.0,
                    if adv_hov { pal.card_hover } else { pal.card_bg },
                );
            }
            let adv_lbl = match (ru, self.power_adv_open) {
                (true, false) => "Дополнительно ▸",
                (true, true) => "Дополнительно ▾",
                (false, false) => "Advanced ▸",
                (false, true) => "Advanced ▾",
            };
            r.draw_text(
                adv_lbl,
                px + 16.0,
                adv_y,
                pw - 28.0,
                34.0,
                FontKind::Xs,
                TextAlign::Left,
                pal.muted,
            );

            if self.power_adv_open {
                let adv_items = [
                    (
                        PowerConfirm::FullShutdown,
                        if self.power_confirm == PowerConfirm::FullShutdown {
                            if ru { "Подтвердить: Полное выкл." } else { "Confirm: Full shutdown" }
                        } else if ru {
                            "Полное выключение"
                        } else {
                            "Full shutdown"
                        },
                    ),
                    (
                        PowerConfirm::WinRe,
                        if self.power_confirm == PowerConfirm::WinRe {
                            if ru { "Подтвердить: WinRE" } else { "Confirm: WinRE" }
                        } else if ru {
                            "Особые варианты (WinRE)"
                        } else {
                            "Recovery options (WinRE)"
                        },
                    ),
                    (
                        PowerConfirm::Uefi,
                        if self.power_confirm == PowerConfirm::Uefi {
                            if ru { "Подтвердить: UEFI / BIOS" } else { "Confirm: UEFI / BIOS" }
                        } else if ru {
                            "Перезагрузка в UEFI / BIOS"
                        } else {
                            "Reboot to UEFI / BIOS"
                        },
                    ),
                ];
                for (sub_idx, (kind, label)) in adv_items.iter().enumerate() {
                    let iy = adv_y + 36.0 + (sub_idx as f32) * 36.0;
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
                    match *kind {
                        PowerConfirm::FullShutdown => {
                            draw_power_glyph(r, px + 24.0, iy + 17.0, tc);
                        }
                        PowerConfirm::WinRe => {
                            draw_restart_glyph(r, px + 24.0, iy + 17.0, tc);
                        }
                        _ => {
                            // Chip/firmware icon for UEFI/BIOS
                            r.stroke_rounded_rect(px + 18.0, iy + 11.0, 12.0, 12.0, 2.0, 1.3, tc);
                            r.fill_rounded_rect(px + 21.5, iy + 14.5, 5.0, 5.0, 1.0, tc);
                        }
                    }
                    r.draw_text(label, px + 42.0, iy, pw - 50.0, 34.0, FontKind::Sm, TextAlign::Left, tc);
                }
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

        // 6. Right-click Liquid Glass Context Menu with Direct2D 16×16 vector icons + folder submenu
        if let Some(menu) = &self.context_menu {
            let (mx, my, mw, mh) = menu.rect(wf, hf);
            r.fill_rounded_rect(mx, my, mw, mh, 12.0, pal.card_active);
            r.stroke_rounded_rect(mx, my, mw, mh, 12.0, 1.15, pal.border);
            for (idx, act) in menu.items.iter().enumerate() {
                let iy = my + 6.0 + (idx as f32) * 32.0;
                let hov = if menu.selected_idx.is_some() {
                    menu.selected_idx == Some(idx)
                } else {
                    !menu.submenu_open && self.hit(mx + 6.0, iy, mw - 12.0, 30.0)
                } || (menu.submenu_open && matches!(act, ContextAction::AddToFolderSubmenu));
                if hov {
                    r.fill_rounded_rect(mx + 6.0, iy, mw - 12.0, 30.0, 8.0, pal.card_hover);
                }
                let is_danger = matches!(act, ContextAction::DeleteFolder(_));
                let icon_col = if is_danger {
                    pal.danger
                } else if hov {
                    pal.accent
                } else {
                    pal.text
                };
                draw_context_action_glyph(r, mx + 22.0, iy + 15.0, act, icon_col);

                let lbl = match act {
                    ContextAction::Open => if ru { "Открыть" } else { "Open" },
                    ContextAction::RunAsAdmin => {
                        if ru { "Запуск от администратора" } else { "Run as administrator" }
                    }
                    ContextAction::OpenLocation => {
                        if ru { "Расположение файла" } else { "Open file location" }
                    }
                    ContextAction::CopyPath => if ru { "Скопировать путь" } else { "Copy path" },
                    ContextAction::PinToStart => {
                        if ru { "Закрепить на экране" } else { "Pin to Start" }
                    }
                    ContextAction::UnpinFromStart => {
                        if ru { "Открепить с экрана" } else { "Unpin from Start" }
                    }
                    ContextAction::CreateEmptyFolder => {
                        if ru { "Создать папку" } else { "Create folder" }
                    }
                    ContextAction::CreateFolderWithItem => {
                        if ru { "Добавить в новую папку" } else { "Add to new folder" }
                    }
                    ContextAction::AddToFolderSubmenu => {
                        if ru { "Добавить в папку" } else { "Add to folder" }
                    }
                    ContextAction::OpenFolder(_) => if ru { "Открыть папку" } else { "Open folder" },
                    ContextAction::RenameFolder(_) => if ru { "Переименовать" } else { "Rename" },
                    ContextAction::UngroupFolder(_) => {
                        if ru { "Расформировать папку" } else { "Ungroup folder" }
                    }
                    ContextAction::DeleteFolder(_) => {
                        if ru { "Удалить папку" } else { "Delete folder" }
                    }
                    ContextAction::RemoveFromFolder(_) => {
                        if ru { "Убрать из папки" } else { "Remove from folder" }
                    }
                };
                r.draw_text(
                    lbl,
                    mx + 38.0,
                    iy,
                    mw - 54.0,
                    30.0,
                    FontKind::Sm,
                    TextAlign::Left,
                    if is_danger { pal.danger } else { pal.text },
                );
                if matches!(act, ContextAction::AddToFolderSubmenu) {
                    r.draw_text("›", mx + mw - 24.0, iy, 14.0, 30.0, FontKind::BodyBold, TextAlign::Right, pal.muted);
                }
            }

            if let Some((sx, sy, sw, sh)) = menu.submenu_rect(wf, hf) {
                r.fill_rounded_rect(sx, sy, sw, sh, 12.0, pal.card_active);
                r.stroke_rounded_rect(sx, sy, sw, sh, 12.0, 1.15, pal.border);
                for (idx, (_, fname)) in menu.folders.iter().take(8).enumerate() {
                    let iy = sy + 6.0 + (idx as f32) * 30.0;
                    let hov = if menu.submenu_selected_idx.is_some() {
                        menu.submenu_selected_idx == Some(idx)
                    } else {
                        self.hit(sx + 6.0, iy, sw - 12.0, 28.0)
                    };
                    if hov {
                        r.fill_rounded_rect(sx + 6.0, iy, sw - 12.0, 28.0, 8.0, pal.card_hover);
                    }
                    draw_folder_outline_glyph(r, sx + 20.0, iy + 14.0, if hov { pal.accent } else { pal.muted });
                    r.draw_text(fname, sx + 34.0, iy, sw - 44.0, 28.0, FontKind::Sm, TextAlign::Left, pal.text);
                }
            }
        }

        // 7. Browser-style autoscroll origin anchor indicator while middle-mouse scrolling.
        if let Some(ms) = &self.middle_scroll {
            let ox = ms.origin_x;
            let oy = ms.origin_y;
            let dir = self.middle_scroll_dir().unwrap_or(0);
            let up_col = if dir < 0 { pal.accent } else { pal.text };
            let dn_col = if dir > 0 { pal.accent } else { pal.text };
            r.fill_circle(ox, oy, 14.0, pal.card_active);
            r.stroke_circle(ox, oy, 14.0, 1.3, if dir != 0 { pal.accent } else { pal.border });
            r.fill_circle(ox, oy, 2.5, pal.accent);
            r.draw_line(ox - 3.8, oy - 5.5, ox, oy - 9.5, 1.6, up_col);
            r.draw_line(ox, oy - 9.5, ox + 3.8, oy - 5.5, 1.6, up_col);
            r.draw_line(ox - 3.8, oy + 5.5, ox, oy + 9.5, 1.6, dn_col);
            r.draw_line(ox, oy + 9.5, ox + 3.8, oy + 5.5, 1.6, dn_col);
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
    TileOp,
    ReleaseTileOp,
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
        (SearchFilter::Settings, true) => "Параметры",
        (SearchFilter::Settings, false) => "Settings",
        (SearchFilter::ControlPanel, true) => "Панель",
        (SearchFilter::ControlPanel, false) => "Panel",
        (SearchFilter::Registry, true) => "Реестр",
        (SearchFilter::Registry, false) => "Registry",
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
    tiles.push(PinnedTile {
        name: "Диспетчер".to_string(),
        target: taskmgr.clone(),
        icon_path: taskmgr,
        is_uri: false,
    });
    tiles.push(PinnedTile {
        name: "PowerShell".to_string(),
        target: powershell.clone(),
        icon_path: powershell,
        is_uri: false,
    });
    tiles.push(PinnedTile {
        name: "Блокнот".to_string(),
        target: notepad.clone(),
        icon_path: notepad,
        is_uri: false,
    });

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
    let non_fs = matches!(
        entry.kind,
        EntryKind::Settings | EntryKind::ControlPanel | EntryKind::Registry
    );
    if reveal_folder && !non_fs && !entry.path.to_ascii_lowercase().starts_with("shell:") {
        reveal_in_explorer(&entry.path);
    } else {
        launch_shell_target(&entry.path, entry.kind == EntryKind::Settings);
    }
}

fn is_fast_startup_enabled() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Power\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "HiberbootEnabled\0".encode_utf16().collect();
    let mut hkey = HKEY::default();
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if opened.is_err() {
        return false;
    }
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut data: u32 = 0;
    let mut data_len = std::mem::size_of::<u32>() as u32;
    let queried = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some((&mut data as *mut u32).cast::<u8>()),
            Some(&mut data_len),
        )
    };
    let _ = unsafe { RegCloseKey(hkey) };
    queried.is_ok() && reg_type == REG_DWORD && data == 1
}

fn shutdown_args(full: bool, fast_startup: bool) -> &'static [&'static str] {
    if !full && fast_startup {
        &["/s", "/hybrid", "/t", "0"]
    } else {
        &["/s", "/t", "0"]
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
                .args(shutdown_args(false, is_fast_startup_enabled()))
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::FullShutdown => {
            let _ = Command::new("shutdown.exe")
                .args(shutdown_args(true, false))
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::WinRe => {
            let _ = Command::new("shutdown.exe")
                .args(["/r", "/o", "/f", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
        PowerConfirm::Uefi => {
            // `/fw` requires SeSystemEnvironmentPrivilege (Administrator), so request UAC elevation.
            crate::flyouts::search_index::launch_shell_target_with_args(
                "shutdown.exe",
                Some("/r /fw /f /t 0"),
                None,
                false,
                Some("runas"),
            );
        }
        PowerConfirm::None => {}
    }
}

// ============================================================================
// Crisp Direct2D Vector Icons (16×16) for Rail, Power, Folders & Context Menus
// ============================================================================

fn draw_context_action_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, act: &ContextAction, col: RgbaF) {
    match act {
        ContextAction::Open => {
            // Launch arrow in box
            r.stroke_rounded_rect(cx - 6.0, cy - 5.5, 11.0, 11.0, 2.0, 1.3, col);
            r.draw_line(cx - 1.0, cy + 1.0, cx + 6.0, cy - 6.0, 1.5, col);
            r.draw_line(cx + 2.0, cy - 6.0, cx + 6.0, cy - 6.0, 1.5, col);
            r.draw_line(cx + 6.0, cy - 6.0, cx + 6.0, cy - 2.0, 1.5, col);
        }
        ContextAction::RunAsAdmin => {
            // Shield outline + check mark
            r.draw_line(cx, cy - 7.0, cx + 5.5, cy - 4.5, 1.4, col);
            r.draw_line(cx, cy - 7.0, cx - 5.5, cy - 4.5, 1.4, col);
            r.draw_line(cx - 5.5, cy - 4.5, cx - 5.0, cy + 1.5, 1.4, col);
            r.draw_line(cx + 5.5, cy - 4.5, cx + 5.0, cy + 1.5, 1.4, col);
            r.draw_line(cx - 5.0, cy + 1.5, cx, cy + 6.5, 1.4, col);
            r.draw_line(cx + 5.0, cy + 1.5, cx, cy + 6.5, 1.4, col);
            r.draw_line(cx - 2.2, cy + 0.2, cx - 0.4, cy + 2.2, 1.4, col);
            r.draw_line(cx - 0.4, cy + 2.2, cx + 2.8, cy - 1.8, 1.4, col);
        }
        ContextAction::OpenLocation | ContextAction::OpenFolder(_) => {
            draw_folder_outline_glyph(r, cx, cy, col);
        }
        ContextAction::CopyPath => {
            // Overlapping documents
            r.stroke_rounded_rect(cx - 5.5, cy - 6.5, 8.5, 10.5, 1.5, 1.3, col);
            r.stroke_rounded_rect(cx - 2.0, cy - 3.0, 8.5, 10.5, 1.5, 1.3, col);
        }
        ContextAction::PinToStart => {
            // Pushpin
            r.draw_line(cx - 3.5, cy - 5.5, cx + 3.5, cy - 5.5, 1.5, col);
            r.draw_line(cx - 2.5, cy - 5.5, cx - 2.5, cy - 0.5, 1.3, col);
            r.draw_line(cx + 2.5, cy - 5.5, cx + 2.5, cy - 0.5, 1.3, col);
            r.draw_line(cx - 4.5, cy - 0.5, cx + 4.5, cy - 0.5, 1.5, col);
            r.draw_line(cx, cy - 0.5, cx, cy + 6.5, 1.6, col);
        }
        ContextAction::UnpinFromStart => {
            // Pushpin with slash
            r.draw_line(cx - 3.0, cy - 5.5, cx + 3.0, cy - 5.5, 1.3, col);
            r.draw_line(cx - 4.0, cy - 0.5, cx + 4.0, cy - 0.5, 1.3, col);
            r.draw_line(cx, cy - 0.5, cx, cy + 5.5, 1.3, col);
            r.draw_line(cx - 6.0, cy + 5.5, cx + 6.0, cy - 6.0, 1.6, col);
        }
        ContextAction::CreateEmptyFolder | ContextAction::CreateFolderWithItem => {
            draw_folder_outline_glyph(r, cx, cy, col);
            r.draw_line(cx - 2.5, cy + 1.0, cx + 2.5, cy + 1.0, 1.4, col);
            r.draw_line(cx, cy - 1.5, cx, cy + 3.5, 1.4, col);
        }
        ContextAction::AddToFolderSubmenu => {
            draw_folder_outline_glyph(r, cx, cy, col);
            r.draw_line(cx - 2.0, cy + 1.0, cx + 2.5, cy + 1.0, 1.3, col);
            r.draw_line(cx + 0.5, cy - 1.0, cx + 2.5, cy + 1.0, 1.3, col);
            r.draw_line(cx + 0.5, cy + 3.0, cx + 2.5, cy + 1.0, 1.3, col);
        }
        ContextAction::RenameFolder(_) => {
            draw_pencil_glyph(r, cx, cy, col);
        }
        ContextAction::UngroupFolder(_) => {
            // Split squares
            r.stroke_rounded_rect(cx - 6.5, cy - 6.0, 6.0, 6.0, 1.5, 1.3, col);
            r.stroke_rounded_rect(cx + 0.5, cy + 0.5, 6.0, 6.0, 1.5, 1.3, col);
            r.draw_line(cx + 1.5, cy - 4.5, cx + 5.5, cy - 4.5, 1.3, col);
            r.draw_line(cx + 5.5, cy - 4.5, cx + 5.5, cy - 0.5, 1.3, col);
        }
        ContextAction::DeleteFolder(_) => {
            // Trash can
            r.draw_line(cx - 5.5, cy - 4.0, cx + 5.5, cy - 4.0, 1.4, col);
            r.draw_line(cx - 2.0, cy - 6.0, cx + 2.0, cy - 6.0, 1.4, col);
            r.stroke_rounded_rect(cx - 4.5, cy - 4.0, 9.0, 10.5, 1.5, 1.3, col);
            r.draw_line(cx - 1.5, cy - 1.5, cx - 1.5, cy + 4.0, 1.2, col);
            r.draw_line(cx + 1.5, cy - 1.5, cx + 1.5, cy + 4.0, 1.2, col);
        }
        ContextAction::RemoveFromFolder(_) => {
            // Arrow exiting box
            r.stroke_rounded_rect(cx - 6.0, cy - 5.5, 8.5, 11.0, 1.5, 1.3, col);
            r.draw_line(cx - 0.5, cy, cx + 6.0, cy, 1.5, col);
            r.draw_line(cx + 3.0, cy - 3.0, cx + 6.0, cy, 1.5, col);
            r.draw_line(cx + 3.0, cy + 3.0, cx + 6.0, cy, 1.5, col);
        }
    }
}

fn draw_folder_outline_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.draw_line(cx - 6.5, cy - 4.5, cx - 1.5, cy - 4.5, 1.4, col);
    r.draw_line(cx - 1.5, cy - 4.5, cx + 0.5, cy - 2.8, 1.4, col);
    r.stroke_rounded_rect(cx - 6.5, cy - 3.0, 13.0, 9.0, 1.8, 1.3, col);
}

fn draw_pencil_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    r.draw_line(cx - 4.5, cy + 4.5, cx + 3.5, cy - 3.5, 1.7, col);
    r.draw_line(cx + 2.0, cy - 5.0, cx + 5.0, cy - 2.0, 1.6, col);
    r.draw_line(cx - 5.5, cy + 5.5, cx - 2.5, cy + 5.0, 1.4, col);
    r.draw_line(cx - 5.5, cy + 5.5, cx - 5.0, cy + 2.5, 1.4, col);
}

fn draw_hamburger_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, col: RgbaF) {
    for dy in [-5.0, 0.0, 5.0] {
        r.draw_line(cx - 7.0, cy + dy, cx + 7.0, cy + dy, 1.6, col);
    }
}

fn draw_profile_glyph(r: &FlyoutRenderer, cx: f32, cy: f32, user: &str, pal: &ThemePalette) {
    r.fill_circle(cx, cy, 12.0, pal.accent_soft);
    r.stroke_circle(cx, cy, 12.0, 1.1, pal.accent);
    let init = user.chars().next().unwrap_or('U').to_uppercase().to_string();
    r.draw_text(
        &init,
        cx - 12.0,
        cy - 12.0,
        24.0,
        24.0,
        FontKind::Sm,
        TextAlign::Center,
        pal.accent,
    );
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
                .map(|i| {
                    StartTileItem::App(PinnedTile {
                        name: format!("Tile {i}"),
                        target: if i == 0 {
                            "shell:AppsFolder\\Microsoft.WindowsTerminal!App".to_string()
                        } else {
                            format!(r"C:\Apps\Tile{i}.lnk")
                        },
                        icon_path: String::new(),
                        is_uri: false,
                    })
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
            power_adv_open: false,
            power_confirm: PowerConfirm::None,
            power_confirm_at: None,
            user_name: "Test".to_string(),
            indexed_count: 0,
            search_focused: false,
            selecting_search: false,
            scroll_drag: None,
            middle_scroll: None,
            tile_drag: None,
            open_folder_id: None,
            folder_rename_active: false,
            folder_rename_input: TextInputState::new(),
            selecting_folder_rename: false,
            folder_picker_open: false,
            pending_tile_op: None,
            context_menu: None,
            apps_view: StartAppsView::All,
            apps_sort: StartAppsSort::NameAsc,
            apps_view_menu_open: false,
            search_filter: SearchFilter::All,
            search_sort: SearchSort::Relevance,
            drives: vec![
                DriveInfo { letter: 'C', removable: false },
                DriveInfo { letter: 'D', removable: false },
                DriveInfo { letter: 'F', removable: true },
            ],
            drive_filter: None,
            search_generation: 0,
            search_pending: false,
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
    fn right_click_opens_context_menu_with_safe_uwp_filtering_and_pin_actions() {
        let mut st = sample_state();
        let act = st.on_mouse_down(340, 120, FLYOUT_W, FLYOUT_H, true, false, false, None);
        assert_eq!(act, StartAction::Redraw);
        let menu = st.context_menu.as_ref().expect("context menu open");
        assert!(menu.is_uwp);
        assert!(!menu.items.contains(&ContextAction::RunAsAdmin));
        assert!(!menu.items.contains(&ContextAction::OpenLocation));
        assert!(menu.items.contains(&ContextAction::Open));
        assert!(menu.items.contains(&ContextAction::CopyPath));
        assert!(menu.items.contains(&ContextAction::UnpinFromStart));
        assert!(menu.items.contains(&ContextAction::CreateFolderWithItem));

        let act2 = st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, true, false, false, None);
        assert_eq!(act2, StartAction::Redraw);
        let menu2 = st.context_menu.as_ref().expect("app context menu open");
        assert!(menu2.items.contains(&ContextAction::RunAsAdmin));
        assert!(menu2.items.contains(&ContextAction::OpenLocation));
        assert!(menu2.items.contains(&ContextAction::PinToStart));
    }

    #[test]
    fn scrollbar_drag_and_middle_scroll_move_viewports() {
        let mut st = sample_state();
        let act = st.on_mouse_down(FLYOUT_W - 10, 480, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(act, StartAction::CaptureRedraw);
        assert!(st.tiles_scroll_px > 0.0);
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseRedraw);

        let mact = st.on_middle_down(140, 200, FLYOUT_W);
        assert_eq!(mact, StartAction::CaptureRedraw);
        assert!(st.middle_scroll_dir().is_some());
        st.on_mouse_move(140, 290, FLYOUT_W, None);
        if let Some(ms) = &mut st.middle_scroll {
            ms.last_tick = Instant::now() - std::time::Duration::from_millis(20);
        }
        assert!(st.tick_scroll());
        assert!(st.apps_scroll_px > 0.0);
        assert_eq!(st.on_middle_up(), StartAction::ReleaseRedraw);
        assert!(st.middle_scroll_dir().is_none());
    }

    #[test]
    fn search_results_scroll_and_drive_chips_work() {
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

        assert!(st.on_wheel(-120));
        assert!(st.results_target_px > 0.0);
        st.last_scroll_tick = Instant::now() - std::time::Duration::from_millis(16);
        assert!(st.tick_scroll());
        assert!(st.results_scroll_px > 0.0);

        let content_x = RAIL_W + 10.0;
        let content_w = (FLYOUT_W as f32) - content_x - 16.0;
        let chips = st.drive_chip_rects(content_x, content_w);
        assert_eq!(chips.len(), 4);
        let (_, dx, _, _) = chips[2]; // D:
        let act = st.on_mouse_down(dx as i32 + 6, DRIVE_BAR_Y as i32 + 8, FLYOUT_W, FLYOUT_H, false, false, false, None);
        assert_eq!(act, StartAction::Requery);
        assert_eq!(st.drive_filter, Some('D'));
    }

    #[test]
    fn tile_gap_hover_clears_and_clear_hover_resets() {
        let mut st = sample_state();
        // Move directly over tile 0
        assert!(st.on_mouse_move(340, 110, FLYOUT_W, None));
        assert_eq!(st.hover_sig, 0x6000);
        // Move into gap between row 0 and row 1 (TILES_Y + TILE_H + 4 = 198)
        assert!(st.on_mouse_move(340, 198, FLYOUT_W, None));
        assert_eq!(st.hover_sig, 0);
        // Clear hover
        assert!(st.clear_hover());
        assert_eq!(st.hover_x, -1);
        assert_eq!(st.hover_sig, 0);
    }

    #[test]
    fn async_results_respect_generation_and_folder_drag_merge_queues_op() {
        let mut st = sample_state();
        st.search_generation = 5;
        st.search_pending = true;
        assert!(!st.apply_async_results(4, Vec::new(), 10));
        assert!(st.search_pending);
        assert!(st.apply_async_results(5, Vec::new(), 42));
        assert!(!st.search_pending);
        assert_eq!(st.indexed_count, 42);

        // Drag tile 0 onto center of tile 1
        assert_eq!(
            st.on_mouse_down(340, 120, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::CaptureRedraw
        );
        assert!(st.on_mouse_move(470, 120, FLYOUT_W, None));
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseTileOp);
        assert!(matches!(
            st.pending_tile_op,
            Some(PendingTileOp::MergeTilesIntoFolder { src_idx: 0, dst_idx: 1, .. })
        ));
    }

    #[test]
    fn clean_tile_name_strips_shortcut_extensions() {
        assert_eq!(clean_tile_display_name("ИИ.lnk"), "ИИ");
        assert_eq!(clean_tile_display_name("ИГРЫ.LNK"), "ИГРЫ");
        assert_eq!(clean_tile_display_name("Steam.url"), "Steam");
        assert_eq!(clean_tile_display_name("VS Code"), "VS Code");
        assert_eq!(clean_tile_display_name(".lnk"), ".lnk");
    }

    #[test]
    fn tile_drag_autoscrolls_near_viewport_edges_and_updates_drop_target() {
        let mut st = sample_state();
        assert!(st.max_tiles_scroll_px() > 0.0);
        // Start dragging tile 0 near the bottom hot zone of tiles viewport
        let tiles_bot = TILES_Y + st.tiles_viewport_h();
        assert_eq!(
            st.on_mouse_down(340, 120, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::CaptureRedraw
        );
        assert!(st.on_mouse_move(340, (tiles_bot - 10.0) as i32, FLYOUT_W, None));
        assert!(st.is_scrolling());
        if let Some(td) = &mut st.tile_drag {
            td.last_tick = Instant::now() - std::time::Duration::from_millis(30);
        }
        assert!(st.tick_scroll());
        assert!(st.tiles_scroll_px > 0.0);
        assert_eq!(st.tiles_scroll_px, st.tiles_target_px);
    }

    #[test]
    fn power_popup_hits_full_shutdown_and_selects_hybrid_vs_full_args() {
        let mut st = sample_state();
        st.power_menu_open = true;
        st.power_adv_open = true;
        let (_, py, _, ph) = st.power_popup_rect(FLYOUT_H);
        assert_eq!(ph, 276.0);
        // Advanced sub-items start at py + 8 + 116 + 36 = py + 160
        assert_eq!(st.power_popup_hit_index(py, py + 160.0 + 10.0), Some(4));
        assert_eq!(st.power_popup_hit_index(py, py + 160.0 + 46.0), Some(5));
        assert_eq!(st.power_popup_hit_index(py, py + 160.0 + 82.0), Some(6));
        assert_eq!(shutdown_args(false, true), &["/s", "/hybrid", "/t", "0"]);
        assert_eq!(shutdown_args(false, false), &["/s", "/t", "0"]);
        assert_eq!(shutdown_args(true, true), &["/s", "/t", "0"]);
    }

    #[test]
    fn progressive_tile_drag_autoscroll_accelerates_and_gates_app_drag() {
        let mut st = sample_state();
        let tiles_bot = TILES_Y + st.tiles_viewport_h();
        let tiles_x = RAIL_W + 10.0 + APPS_W + 16.0;

        let mk_drag = |source: DragSource, cur_x: f32, cur_y: f32| TileDragState {
            source,
            start_x: cur_x,
            start_y: cur_y,
            cur_x,
            cur_y,
            active: true,
            hover_target_idx: None,
            hover_merge: false,
            hover_append: false,
            last_tick: Instant::now(),
        };

        // Inside bottom hot zone vs dragged far past window edge.
        let near = st.tile_drag_autoscroll_speed(&mk_drag(DragSource::Tile(0), 400.0, tiles_bot - 10.0));
        let far = st.tile_drag_autoscroll_speed(&mk_drag(DragSource::Tile(0), 400.0, tiles_bot + 120.0));
        let max_clamped = st.tile_drag_autoscroll_speed(&mk_drag(DragSource::Tile(0), 400.0, tiles_bot + 500.0));
        assert!(near > 0.0 && near < 1000.0, "near={near}");
        assert!(far > near * 3.0, "far={far}, near={near}");
        assert_eq!(max_clamped, 6000.0);

        // Upward autoscroll when scrolled down.
        st.tiles_scroll_px = 200.0;
        let up_near = st.tile_drag_autoscroll_speed(&mk_drag(DragSource::Tile(0), 400.0, TILES_Y + 10.0));
        let up_far = st.tile_drag_autoscroll_speed(&mk_drag(DragSource::Tile(0), 400.0, TILES_Y - 400.0));
        assert!(up_near < 0.0 && up_far == -6000.0);

        // Dragging an app from left column stays at 0 speed until pointer enters tiles area.
        st.tiles_scroll_px = 0.0;
        let app_entry = st.apps[0].clone();
        let app_tile = PinnedTile {
            name: app_entry.name.clone(),
            target: app_entry.path.clone(),
            icon_path: app_entry.path.clone(),
            is_uri: false,
        };
        let app_left = st.tile_drag_autoscroll_speed(&mk_drag(
            DragSource::App { entry: Box::new(app_entry.clone()), tile: app_tile.clone() },
            tiles_x - 40.0,
            tiles_bot - 5.0,
        ));
        let app_tiles = st.tile_drag_autoscroll_speed(&mk_drag(
            DragSource::App { entry: Box::new(app_entry), tile: app_tile },
            tiles_x + 20.0,
            tiles_bot - 5.0,
        ));
        assert_eq!(app_left, 0.0);
        assert!(app_tiles > 0.0);
    }

    #[test]
    fn drag_app_to_tiles_pins_and_outside_drop_cancels() {
        let mut st = sample_state();
        st.tiles.truncate(2);

        // Drag App 0 onto empty space in tiles grid -> PinAppAt append (dst_idx: None).
        assert_eq!(
            st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::CaptureRedraw
        );
        assert!(st.on_mouse_move(420, 380, FLYOUT_W, None));
        let td = st.tile_drag.as_ref().expect("drag active");
        assert!(td.active && td.hover_append && td.hover_target_idx.is_none());
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseTileOp);
        assert!(matches!(
            st.pending_tile_op,
            Some(PendingTileOp::PinAppAt { dst_idx: None, merge_into_folder: false, .. })
        ));
        st.pending_tile_op = None;

        // Drag App 0 onto center of Tile 0 -> PinAppAt with merge_into_folder = true.
        assert_eq!(
            st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::CaptureRedraw
        );
        assert!(st.on_mouse_move(380, 140, FLYOUT_W, None));
        let td = st.tile_drag.as_ref().expect("drag over tile");
        assert!(td.active && td.hover_target_idx == Some(0));
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseTileOp);
        assert!(matches!(
            st.pending_tile_op,
            Some(PendingTileOp::PinAppAt { dst_idx: Some(0), .. })
        ));
        st.pending_tile_op = None;

        // Drag App 0 and release outside tiles grid -> cancels without launching or pinning.
        assert_eq!(
            st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, false, false, false, None),
            StartAction::CaptureRedraw
        );
        assert!(st.on_mouse_move(120, 260, FLYOUT_W, None));
        let td = st.tile_drag.as_ref().expect("drag outside tiles");
        assert!(td.active && !td.hover_append && td.hover_target_idx.is_none());
        assert_eq!(st.on_mouse_up(), StartAction::ReleaseRedraw);
        assert!(st.pending_tile_op.is_none());
        assert!(st.last_launched.is_none());
    }

    #[test]
    fn context_menu_anchor_and_keyboard_navigation_work() {
        let mut st = sample_state();
        st.tiles.push(StartTileItem::Folder {
            id: "folder_1".to_string(),
            name: "Work".to_string(),
            items: Vec::new(),
        });
        st.tiles.push(StartTileItem::Folder {
            id: "folder_2".to_string(),
            name: "Games".to_string(),
            items: Vec::new(),
        });

        // Right-click tile 0 -> ContextAnchor::Tile(0).
        assert_eq!(
            st.on_mouse_down(340, 120, FLYOUT_W, FLYOUT_H, true, false, false, None),
            StartAction::Redraw
        );
        assert_eq!(st.context_menu.as_ref().unwrap().anchor, ContextAnchor::Tile(0));

        // Right-click app 0 -> ContextAnchor::App(0), keyboard arrows wrap and drive submenu.
        assert_eq!(
            st.on_mouse_down(120, 100, FLYOUT_W, FLYOUT_H, true, false, false, None),
            StartAction::Redraw
        );
        assert_eq!(st.context_menu.as_ref().unwrap().anchor, ContextAnchor::App(0));
        let item_count = st.context_menu.as_ref().unwrap().items.len();

        assert!(st.move_selection(1));
        assert_eq!(st.context_menu.as_ref().unwrap().selected_idx, Some(0));
        assert!(st.move_selection(-1));
        assert_eq!(st.context_menu.as_ref().unwrap().selected_idx, Some(item_count - 1));

        // Navigate to AddToFolderSubmenu, open with VK_RIGHT, move inside, close with VK_LEFT.
        let sub_pos = st
            .context_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .position(|a| matches!(a, ContextAction::AddToFolderSubmenu))
            .expect("submenu action present");
        st.context_menu.as_mut().unwrap().selected_idx = Some(sub_pos);
        assert_eq!(st.handle_context_menu_key(0x27), Some(StartAction::Redraw));
        assert!(st.context_menu.as_ref().unwrap().submenu_open);
        assert_eq!(st.context_menu.as_ref().unwrap().submenu_selected_idx, Some(0));

        assert!(st.move_selection(1));
        assert_eq!(st.context_menu.as_ref().unwrap().submenu_selected_idx, Some(1));
        assert!(st.move_selection(1)); // wrap around 2 folders
        assert_eq!(st.context_menu.as_ref().unwrap().submenu_selected_idx, Some(0));

        assert_eq!(st.handle_context_menu_key(0x25), Some(StartAction::Redraw));
        assert!(!st.context_menu.as_ref().unwrap().submenu_open);
        assert_eq!(st.context_menu.as_ref().unwrap().submenu_selected_idx, None);

        // VK_RETURN on AddToFolderSubmenu opens it; second VK_RETURN commits AddToFolder.
        assert_eq!(st.handle_context_menu_key(0x0D), Some(StartAction::Redraw));
        assert!(st.context_menu.as_ref().unwrap().submenu_open);
        assert_eq!(st.handle_context_menu_key(0x0D), Some(StartAction::TileOp));
        assert!(st.context_menu.is_none());
        assert!(matches!(
            st.pending_tile_op,
            Some(PendingTileOp::AddToFolder { ref folder_id, .. }) if folder_id == "folder_1"
        ));

        // Right-click search result 0 -> ContextAnchor::Result(0).
        st.input.insert_str("app");
        st.results = vec![st.apps[0].clone()];
        assert_eq!(
            st.on_mouse_down(120, 140, FLYOUT_W, FLYOUT_H, true, false, false, None),
            StartAction::Redraw
        );
        assert_eq!(st.context_menu.as_ref().unwrap().anchor, ContextAnchor::Result(0));
    }
}
