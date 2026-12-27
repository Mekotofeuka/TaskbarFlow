use crate::flyout_canvas::{normalize_win_path, resolve_lnk_target};
use crate::flyouts::everything_ipc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, BHID_EnumItems, FOLDERID_AppsFolder,
    IApplicationActivationManager, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
    SHFILEINFOW, SHGFI_DISPLAYNAME, SHGetFileInfoW, SHGetKnownFolderItem,
    SHOpenFolderAndSelectItems, SHParseDisplayName, SIGDN_NORMALDISPLAY,
    SIGDN_PARENTRELATIVEPARSING, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, w};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WINDOWS_EPOCH_DIFF_SECS: u64 = 11_644_473_600;
const LOCAL_INDEX_MAX_ENTRIES: usize = 250_000;
const QUERY_CACHE_TTL: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct PinnedTile {
    pub name: String,
    pub target: String,
    pub icon_path: String,
    pub is_uri: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    App,
    Folder,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchFilter {
    All,
    Apps,
    Folders,
    Files,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSort {
    Relevance,
    Newest,
    Oldest,
    Name,
    Path,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAppsView {
    All,
    Frequent,
    Recent,
    Folders,
    Shortcuts,
    System,
}

impl StartAppsView {
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Frequent,
        Self::Recent,
        Self::Folders,
        Self::Shortcuts,
        Self::System,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Frequent => "frequent",
            Self::Recent => "recent",
            Self::Folders => "folders",
            Self::Shortcuts => "shortcuts",
            Self::System => "system",
        }
    }

    pub fn from_config(s: &str) -> Self {
        match s {
            "frequent" => Self::Frequent,
            "recent" => Self::Recent,
            "folders" => Self::Folders,
            "shortcuts" => Self::Shortcuts,
            "system" => Self::System,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartAppsSort {
    NameAsc,
    NameDesc,
    Frequent,
}

impl StartAppsSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NameAsc => "az",
            Self::NameDesc => "za",
            Self::Frequent => "freq",
        }
    }

    pub fn from_config(s: &str) -> Self {
        match s {
            "za" => Self::NameDesc,
            "freq" => Self::Frequent,
            _ => Self::NameAsc,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::NameAsc => Self::NameDesc,
            Self::NameDesc => Self::Frequent,
            Self::Frequent => Self::NameAsc,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchEntry {
    pub name: String,
    pub name_lower: String,
    pub path: String,
    pub path_norm: String,
    pub keywords_norm: String,
    pub kind: EntryKind,
    pub modified_ts: u64,
    pub size_bytes: u64,
}

impl SearchEntry {
    pub fn new(
        name: String,
        path: String,
        keywords: &str,
        kind: EntryKind,
        modified_ts: u64,
        size_bytes: u64,
    ) -> Self {
        let name_lower = normalize_search_text(&name);
        let path_norm = normalize_path_key(&path);
        let keywords_norm = normalize_search_text(keywords);
        Self {
            name,
            name_lower,
            path,
            path_norm,
            keywords_norm,
            kind,
            modified_ts,
            size_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FrecencyRecord {
    count: u32,
    last_used_ts: u64,
    #[serde(default)]
    orig_path: String,
}

#[derive(Clone)]
struct QueryCacheEntry {
    key: (String, SearchFilter, SearchSort, usize),
    at: Instant,
    results: Vec<SearchEntry>,
}

#[derive(Clone)]
pub struct SearchIndex {
    apps: Arc<RwLock<Vec<SearchEntry>>>,
    files: Arc<RwLock<Vec<SearchEntry>>>,
    pinned_tiles: Arc<RwLock<Vec<PinnedTile>>>,
    recent_mru: Arc<RwLock<HashMap<String, (String, u64)>>>,
    frecency: Arc<RwLock<HashMap<String, FrecencyRecord>>>,
    frecency_path: Arc<PathBuf>,
    query_cache: Arc<Mutex<Option<QueryCacheEntry>>>,
}

struct ComStaGuard(bool);

impl ComStaGuard {
    fn enter() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
        Self(ok)
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

impl SearchIndex {
    pub fn spawn_background() -> Self {
        let frecency_path = default_frecency_path();
        let initial_frecency = load_frecency_file(&frecency_path);
        let idx = Self {
            apps: Arc::new(RwLock::new(Vec::new())),
            files: Arc::new(RwLock::new(Vec::new())),
            pinned_tiles: Arc::new(RwLock::new(Vec::new())),
            recent_mru: Arc::new(RwLock::new(HashMap::new())),
            frecency: Arc::new(RwLock::new(initial_frecency)),
            frecency_path: Arc::new(frecency_path),
            query_cache: Arc::new(Mutex::new(None)),
        };
        let apps_ref = Arc::clone(&idx.apps);
        let files_ref = Arc::clone(&idx.files);
        let tiles_ref = Arc::clone(&idx.pinned_tiles);
        let mru_ref = Arc::clone(&idx.recent_mru);
        let cache_ref = Arc::clone(&idx.query_cache);
        thread::spawn(move || {
            let _com = ComStaGuard::enter();

            let tiles = load_windows_pinned_tiles();
            if !tiles.is_empty()
                && let Ok(mut g) = tiles_ref.write()
            {
                *g = tiles;
            }

            let apps = scan_all_apps();
            if let Ok(mut g) = apps_ref.write() {
                *g = apps;
            }
            if let Ok(mut c) = cache_ref.lock() {
                *c = None;
            }

            let mru = load_windows_recent_mru();
            if !mru.is_empty()
                && let Ok(mut g) = mru_ref.write()
            {
                *g = mru;
            }

            // Priority BFS local fallback index (used seamlessly when Everything is stopped).
            let files = scan_fast_local_files(LOCAL_INDEX_MAX_ENTRIES);
            if let Ok(mut g) = files_ref.write() {
                *g = files;
            }
            if let Ok(mut c) = cache_ref.lock() {
                *c = None;
            }
        });
        idx
    }

    pub fn all_apps(&self) -> Vec<SearchEntry> {
        self.apps.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn pinned_tiles(&self) -> Vec<PinnedTile> {
        self.pinned_tiles.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn indexed_file_count(&self) -> usize {
        self.files.read().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns items for the left Start Menu column according to the persisted view and sort mode.
    pub fn apps_for_view(
        &self,
        view: StartAppsView,
        sort: StartAppsSort,
        ru: bool,
    ) -> Vec<SearchEntry> {
        let now_ts = now_unix_secs();
        let mru_snap = self.recent_mru.read().map(|g| g.clone()).unwrap_or_default();
        let frec_snap = self.frecency.read().map(|g| g.clone()).unwrap_or_default();

        let freq_score = |path_norm: &str| -> i32 {
            let mut s = 0i32;
            if let Some(rec) = frec_snap.get(path_norm) {
                s += compute_frecency_bonus(rec, now_ts);
            }
            if let Some(&(_, ts)) = mru_snap.get(path_norm) {
                let age = now_ts.saturating_sub(ts);
                s += if age <= 86_400 * 7 { 120 } else { 40 };
            }
            s
        };

        let mut list: Vec<SearchEntry> = match view {
            StartAppsView::All => self.all_apps(),
            StartAppsView::Frequent => {
                let apps = self.all_apps();
                let mut scored: Vec<(i32, SearchEntry)> = apps
                    .into_iter()
                    .map(|e| (freq_score(&e.path_norm), e))
                    .collect();
                let mut seen: HashSet<String> = scored.iter().map(|(_, e)| e.path_norm.clone()).collect();
                for (path_norm, rec) in &frec_snap {
                    if rec.count == 0 || seen.contains(path_norm) {
                        continue;
                    }
                    let real_path = if rec.orig_path.is_empty() { path_norm.as_str() } else { rec.orig_path.as_str() };
                    if let Some(entry) = entry_from_existing_path(real_path, rec.last_used_ts) {
                        seen.insert(entry.path_norm.clone());
                        scored.push((compute_frecency_bonus(rec, now_ts), entry));
                    }
                }
                let any_freq = scored.iter().any(|(s, _)| *s > 0);
                if any_freq {
                    scored.retain(|(s, _)| *s > 0);
                }
                scored.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| a.1.name_lower.cmp(&b.1.name_lower))
                });
                scored.into_iter().take(60).map(|(_, e)| e).collect()
            }
            StartAppsView::Recent => {
                let mut items: Vec<SearchEntry> = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                let mut pairs: Vec<(String, String, u64)> = Vec::with_capacity(mru_snap.len() + frec_snap.len());
                for (k, rec) in &frec_snap {
                    let orig = if rec.orig_path.is_empty() { k.clone() } else { rec.orig_path.clone() };
                    pairs.push((k.clone(), orig, rec.last_used_ts));
                }
                for (k, (orig, ts)) in &mru_snap {
                    pairs.push((k.clone(), orig.clone(), *ts));
                }
                pairs.sort_by(|a, b| b.2.cmp(&a.2));
                let apps_by_path: HashMap<String, SearchEntry> = self
                    .all_apps()
                    .into_iter()
                    .map(|e| (e.path_norm.clone(), e))
                    .collect();
                for (key, orig, ts) in pairs {
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    if let Some(mut app) = apps_by_path.get(&key).cloned() {
                        app.modified_ts = ts;
                        items.push(app);
                    } else if let Some(entry) = entry_from_existing_path(&orig, ts) {
                        items.push(entry);
                    }
                    if items.len() >= 60 {
                        break;
                    }
                }
                items
            }
            StartAppsView::Folders => collect_quick_folders(ru),
            StartAppsView::Shortcuts => collect_desktop_shortcuts(),
            StartAppsView::System => collect_system_tools_list(ru),
        };

        // Preserve natural ordering for Folders/Recent unless user explicitly chose A-Z / Z-A / Freq.
        match sort {
            StartAppsSort::NameAsc => {
                if !matches!(view, StartAppsView::Frequent | StartAppsView::Recent) {
                    list.sort_by(|a, b| a.name_lower.cmp(&b.name_lower));
                }
            }
            StartAppsSort::NameDesc => {
                list.sort_by(|a, b| b.name_lower.cmp(&a.name_lower));
            }
            StartAppsSort::Frequent => {
                list.sort_by(|a, b| {
                    let fa = freq_score(&a.path_norm);
                    let fb = freq_score(&b.path_norm);
                    fb.cmp(&fa)
                        .then_with(|| b.modified_ts.cmp(&a.modified_ts))
                        .then_with(|| a.name_lower.cmp(&b.name_lower))
                });
            }
        }
        list
    }

    /// Records a user launch for time-decayed frecency ranking and persists to disk.
    pub fn record_launch(&self, path: &str) {
        let key = normalize_path_key(path);
        if key.is_empty() {
            return;
        }
        let now = now_unix_secs();
        let snapshot = if let Ok(mut map) = self.frecency.write() {
            let rec = map.entry(key).or_default();
            rec.count = rec.count.saturating_add(1);
            rec.last_used_ts = now;
            rec.orig_path = path.to_string();
            if map.len() > 2000 {
                prune_frecency_map(&mut map, 1500);
            }
            Some(map.clone())
        } else {
            None
        };
        if let Ok(mut c) = self.query_cache.lock() {
            *c = None;
        }
        if let Some(map) = snapshot {
            let dst = (*self.frecency_path).clone();
            thread::spawn(move || {
                save_frecency_file(&dst, &map);
            });
        }
    }

    /// Full Everything-grade query engine supporting `SearchFilter`, `SearchSort`,
    /// Everything IPC (with BFS local fallback), `ё↔е`, Russian paths/spaces, wildcards, MRU and frecency.
    pub fn query_filtered(
        &self,
        raw_query: &str,
        filter: SearchFilter,
        sort: SearchSort,
        limit: usize,
    ) -> Vec<SearchEntry> {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Vec::new();
        }

        let cache_key = (trimmed.to_string(), filter, sort, limit);
        if let Ok(guard) = self.query_cache.lock()
            && let Some(hit) = guard.as_ref()
            && hit.key == cache_key
            && hit.at.elapsed() < QUERY_CACHE_TTL
        {
            return hit.results.clone();
        }

        let results = self.query_uncached(trimmed, filter, sort, limit, true);

        if let Ok(mut guard) = self.query_cache.lock() {
            *guard = Some(QueryCacheEntry {
                key: cache_key,
                at: Instant::now(),
                results: results.clone(),
            });
        }
        results
    }

    fn query_uncached(
        &self,
        trimmed: &str,
        filter: SearchFilter,
        sort: SearchSort,
        limit: usize,
        allow_everything: bool,
    ) -> Vec<SearchEntry> {
        let q = normalize_search_text(trimmed);
        let alt_raw = swap_ru_en_layout(&q);
        let alt_norm = normalize_search_text(&alt_raw);
        let alt_opt = (alt_norm != q).then_some(alt_norm.as_str());
        let single_char = q.chars().count() == 1;
        let is_ext_or_wildcard = is_extension_or_wildcard_query(&q);
        let has_path_or_spaces = q.contains(['\\', '/']) || q.split_whitespace().count() > 1;
        let now_ts = now_unix_secs();

        let mru_guard = self.recent_mru.read().ok();
        let frec_guard = self.frecency.read().ok();
        let bonus_for = |path_norm: &str| -> i32 {
            let mut b = 0i32;
            if let Some(mru) = &mru_guard
                && let Some(&(_, ts)) = mru.get(path_norm)
            {
                let age = now_ts.saturating_sub(ts);
                b += if age <= 86_400 * 7 {
                    120
                } else if age <= 86_400 * 30 {
                    60
                } else {
                    20
                };
            }
            if let Some(frec) = &frec_guard
                && let Some(rec) = frec.get(path_norm)
            {
                b += compute_frecency_bonus(rec, now_ts);
            }
            b
        };

        let mut candidates: Vec<(i32, SearchEntry)> = Vec::with_capacity(limit.min(256) + 32);
        let mut seen_paths: HashSet<String> = HashSet::with_capacity(limit.min(256) + 32);

        // 1. Always score Apps (when filter permits).
        if matches!(filter, SearchFilter::All | SearchFilter::Apps)
            && let Ok(apps) = self.apps.read()
        {
            let app_boost = if is_ext_or_wildcard || trimmed.contains(['\\', '/']) {
                0
            } else {
                400
            };
            for e in apps.iter() {
                if let Some(s) = score_search_entry(e, &q, alt_opt, false)
                    && seen_paths.insert(e.path_norm.clone())
                {
                    let total = s + app_boost + bonus_for(&e.path_norm);
                    candidates.push((total, e.clone()));
                }
            }
        }

        // 2. Files & Folders: prefer Everything IPC, seamlessly fall back to local BFS index.
        if matches!(
            filter,
            SearchFilter::All | SearchFilter::Folders | SearchFilter::Files
        ) {
            let fetch_cap = limit.max(200).min(300);
            let ev_results = if allow_everything {
                query_everything_with_fallbacks(trimmed, alt_opt, filter, sort, fetch_cap)
            } else {
                None
            };

            if let Some(ev_items) = ev_results {
                for (rank_idx, e) in ev_items.into_iter().enumerate() {
                    if !matches_kind_filter(e.kind, filter) {
                        continue;
                    }
                    if !seen_paths.insert(e.path_norm.clone()) {
                        continue;
                    }
                    let base = score_search_entry(&e, &q, alt_opt, false)
                        .unwrap_or_else(|| 480 - (rank_idx as i32).min(240));
                    let folder_bonus = if e.kind == EntryKind::Folder { 35 } else { 0 };
                    let total = base + folder_bonus + bonus_for(&e.path_norm);
                    candidates.push((total, e));
                }
            } else if let Ok(files) = self.files.read() {
                // Local BFS fallback index
                let pool_cap = limit.max(200);
                if sort == SearchSort::Relevance {
                    let mut top: Vec<(i32, usize, usize)> = Vec::with_capacity(pool_cap + 1);
                    for (idx, e) in files.iter().enumerate() {
                        if !matches_kind_filter(e.kind, filter) {
                            continue;
                        }
                        if let Some(s) = score_search_entry(
                            e,
                            &q,
                            alt_opt,
                            single_char && !is_ext_or_wildcard && !has_path_or_spaces,
                        ) {
                            let folder_bonus = if e.kind == EntryKind::Folder { 35 } else { 0 };
                            let total = s + folder_bonus + bonus_for(&e.path_norm);
                            let cand = (total, e.name.len(), idx);
                            insert_top_k(&mut top, cand, pool_cap);
                        }
                    }
                    for (score, _, idx) in top {
                        if let Some(e) = files.get(idx)
                            && seen_paths.insert(e.path_norm.clone())
                        {
                            candidates.push((score, e.clone()));
                        }
                    }
                } else {
                    // Explicit sort (Newest/Oldest/Name/Path/Size): collect matching pool (up to 4000) then sort faithfully!
                    let mut matched: Vec<(i32, usize)> = Vec::new();
                    for (idx, e) in files.iter().enumerate() {
                        if !matches_kind_filter(e.kind, filter) {
                            continue;
                        }
                        if let Some(s) = score_search_entry(
                            e,
                            &q,
                            alt_opt,
                            single_char && !is_ext_or_wildcard && !has_path_or_spaces,
                        ) {
                            matched.push((s + bonus_for(&e.path_norm), idx));
                            if matched.len() >= 4000 {
                                break;
                            }
                        }
                    }
                    for (score, idx) in matched {
                        if let Some(e) = files.get(idx)
                            && seen_paths.insert(e.path_norm.clone())
                        {
                            candidates.push((score, e.clone()));
                        }
                    }
                }
            }
        }

        sort_candidates(&mut candidates, sort);
        candidates.truncate(limit);
        candidates.into_iter().map(|(_, e)| e).collect()
    }
}

fn query_everything_with_fallbacks(
    trimmed: &str,
    alt_opt: Option<&str>,
    filter: SearchFilter,
    sort: SearchSort,
    fetch_cap: usize,
) -> Option<Vec<SearchEntry>> {
    let mut items = everything_ipc::query_everything(trimmed, filter, sort, fetch_cap, false)?;

    // For single-token relevance queries that returned few filename matches, widen once to path match.
    let single_non_path = !trimmed.contains(['\\', '/'])
        && trimmed.split_whitespace().count() == 1
        && !is_extension_or_wildcard_query(&normalize_search_text(trimmed));
    if items.len() < 15 && single_non_path && trimmed.chars().count() >= 3
        && let Some(path_items) =
            everything_ipc::query_everything(trimmed, filter, sort, fetch_cap, true)
    {
        let mut have: HashSet<String> = items.iter().map(|e| e.path_norm.clone()).collect();
        for extra in path_items {
            if have.insert(extra.path_norm.clone()) {
                items.push(extra);
                if items.len() >= fetch_cap {
                    break;
                }
            }
        }
    }

    // Automatic RU<->EN layout fallback when Everything found 0 matches on the original query.
    if items.is_empty()
        && let Some(alt) = alt_opt
        && !trimmed.contains(['\\', '/'])
        && let Some(alt_items) = everything_ipc::query_everything(alt, filter, sort, fetch_cap, false)
    {
        items = alt_items;
    }

    Some(items)
}

fn matches_kind_filter(kind: EntryKind, filter: SearchFilter) -> bool {
    match filter {
        SearchFilter::All => true,
        SearchFilter::Apps => kind == EntryKind::App,
        SearchFilter::Folders => kind == EntryKind::Folder,
        SearchFilter::Files => kind == EntryKind::File,
    }
}

fn insert_top_k(top: &mut Vec<(i32, usize, usize)>, cand: (i32, usize, usize), limit: usize) {
    let cmp_cand = |a: &(i32, usize, usize), b: &(i32, usize, usize)| {
        a.0.cmp(&b.0).reverse().then_with(|| a.1.cmp(&b.1))
    };
    if top.len() == limit && cmp_cand(&cand, top.last().unwrap()) != std::cmp::Ordering::Less {
        return;
    }
    let pos = top
        .binary_search_by(|probe| cmp_cand(probe, &cand))
        .unwrap_or_else(|e| e);
    if pos < limit {
        top.insert(pos, cand);
        if top.len() > limit {
            top.pop();
        }
    }
}

fn sort_candidates(candidates: &mut [(i32, SearchEntry)], sort: SearchSort) {
    match sort {
        SearchSort::Relevance => {
            candidates.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.name.len().cmp(&b.1.name.len()))
                    .then_with(|| a.1.name_lower.cmp(&b.1.name_lower))
            });
        }
        SearchSort::Newest => {
            candidates.sort_by(|a, b| {
                b.1.modified_ts
                    .cmp(&a.1.modified_ts)
                    .then_with(|| b.0.cmp(&a.0))
            });
        }
        SearchSort::Oldest => {
            candidates.sort_by(|a, b| {
                // Keep known timestamps (>0) ahead of items without mtime (0).
                let ak = if a.1.modified_ts == 0 { u64::MAX } else { a.1.modified_ts };
                let bk = if b.1.modified_ts == 0 { u64::MAX } else { b.1.modified_ts };
                ak.cmp(&bk).then_with(|| b.0.cmp(&a.0))
            });
        }
        SearchSort::Name => {
            candidates.sort_by(|a, b| {
                a.1.name_lower
                    .cmp(&b.1.name_lower)
                    .then_with(|| b.0.cmp(&a.0))
            });
        }
        SearchSort::Path => {
            candidates.sort_by(|a, b| {
                a.1.path_norm
                    .cmp(&b.1.path_norm)
                    .then_with(|| b.0.cmp(&a.0))
            });
        }
        SearchSort::Size => {
            candidates.sort_by(|a, b| {
                b.1.size_bytes
                    .cmp(&a.1.size_bytes)
                    .then_with(|| b.0.cmp(&a.0))
            });
        }
    }
}

/// Normalizes text for case- and `ё`/`е`-insensitive Russian/Latin search.
pub fn normalize_search_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.to_lowercase().chars() {
        out.push(if ch == 'ё' { 'е' } else { ch });
    }
    out
}

/// Normalizes a filesystem or shell path for deduplication and MRU/frecency keys.
pub fn normalize_path_key(s: &str) -> String {
    let norm = normalize_win_path(s);
    normalize_search_text(&norm)
}

fn is_extension_or_wildcard_query(q: &str) -> bool {
    q.contains(['*', '?'])
        || (q.starts_with('.')
            && q.len() >= 2
            && !q.contains(['\\', '/', ' '])
            && q[1..].chars().all(|c| c.is_alphanumeric() || c == '_'))
}

fn score_search_entry(
    entry: &SearchEntry,
    q: &str,
    alt: Option<&str>,
    prefix_only: bool,
) -> Option<i32> {
    let s1 = score_entry_for_query(entry, q, prefix_only);
    let s2 = alt
        .and_then(|a| score_entry_for_query(entry, a, prefix_only))
        .map(|s| s - 15);
    match (s1, s2) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn score_entry_for_query(entry: &SearchEntry, q: &str, prefix_only: bool) -> Option<i32> {
    let q_slash = if q.contains('/') {
        q.replace('/', "\\")
    } else {
        q.to_string()
    };
    let q_ref = q_slash.as_str();

    // 1. Extension shorthand `.png` / `.jpg` / `.jpeg`
    if let Some(ext) = q_ref.strip_prefix('.')
        && !ext.is_empty()
        && !ext.contains(['\\', '*', '?', ' '])
        && ext.chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        return score_extension(&entry.name_lower, ext);
    }

    // 2. Wildcard query (`*.png`, `*отчет*.docx`, `*.jp*g`)
    if q_ref.contains(['*', '?']) && !q_ref.contains(' ') && !q_ref.contains('\\') {
        if q_ref == "*.jpg" || q_ref == "*.jpeg" {
            return score_extension(&entry.name_lower, "jpg");
        }
        return wildcard_match(&entry.name_lower, q_ref).then_some(760);
    }

    // 3. Multi-token (spaces) or explicit path (`\` / `/`) query -> match all tokens across path + name + keywords
    let tokens: Vec<&str> = q_ref.split_whitespace().collect();
    if tokens.len() > 1 || q_ref.contains('\\') {
        let mut total_score = 0i32;
        for tok in &tokens {
            let tok_score = if let Some(ext) = tok.strip_prefix('.')
                && !ext.is_empty()
                && !ext.contains(['\\', '*', '?'])
                && ext.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                score_extension(&entry.name_lower, ext)
            } else if tok.contains(['*', '?']) {
                if wildcard_match(&entry.name_lower, tok) {
                    Some(680)
                } else if wildcard_match(&entry.path_norm, tok) {
                    Some(520)
                } else {
                    None
                }
            } else if let Some(ns) = score_single(&entry.name_lower, tok, false) {
                Some(ns + 80)
            } else if !entry.keywords_norm.is_empty()
                && let Some(ks) = score_keywords(&entry.keywords_norm, tok)
            {
                Some(ks + 40)
            } else if let Some(pos) = entry.path_norm.find(tok) {
                Some(460 - (pos.min(180) as i32))
            } else {
                None
            };
            total_score += tok_score?;
        }
        return Some(total_score / (tokens.len().max(1) as i32));
    }

    // 4. Single-token query: name > keywords/aliases > path substring (for >= 3 chars)
    let mut best = score_single(&entry.name_lower, q_ref, prefix_only);
    if !entry.keywords_norm.is_empty()
        && let Some(ks) = score_keywords(&entry.keywords_norm, q_ref)
    {
        best = Some(best.map_or(ks, |b| b.max(ks)));
    }
    if best.is_none()
        && !prefix_only
        && q_ref.chars().count() >= 3
        && let Some(pos) = entry.path_norm.find(q_ref)
    {
        best = Some(320 - (pos.min(180) as i32));
    }
    best
}

fn score_extension(name_lower: &str, ext: &str) -> Option<i32> {
    if ext == "jpg" || ext == "jpeg" {
        if name_lower.ends_with(".jpg") || name_lower.ends_with(".jpeg") {
            return Some(820);
        }
        return None;
    }
    let dot_ext = format!(".{ext}");
    name_lower.ends_with(&dot_ext).then_some(820)
}

fn score_keywords(keywords_norm: &str, q: &str) -> Option<i32> {
    let mut best: Option<i32> = None;
    for kw in keywords_norm.split('|') {
        let kw = kw.trim();
        if kw.is_empty() {
            continue;
        }
        if let Some(s) = score_single(kw, q, false) {
            let adj = s - 25;
            best = Some(best.map_or(adj, |b| b.max(adj)));
        }
    }
    best
}

/// Glob wildcard matcher supporting `*` (0+ chars) and `?` (1 char) over Unicode `char`s.
pub fn wildcard_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
fn score_entry(name_lower: &str, q: &str, alt: Option<&str>, prefix_only: bool) -> Option<i32> {
    let entry = SearchEntry::new(
        name_lower.to_string(),
        name_lower.to_string(),
        "",
        EntryKind::File,
        0,
        0,
    );
    let qn = normalize_search_text(q);
    let an = alt.map(normalize_search_text);
    score_search_entry(&entry, &qn, an.as_deref(), prefix_only)
}

fn score_single(name: &str, q: &str, prefix_only: bool) -> Option<i32> {
    if name == q {
        return Some(1000);
    }
    if name.starts_with(q) {
        return Some(850 - (name.len().min(80) as i32));
    }
    if prefix_only {
        return None;
    }
    if let Some(pos) = name.find(q) {
        let word_boundary = pos == 0
            || name[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric());
        return Some(if word_boundary { 700 } else { 560 } - (pos.min(100) as i32));
    }
    // Fuzzy subsequence match for queries >= 2 chars (e.g. "tg" -> "telegram", "vsc" -> "visual studio code").
    let q_chars: Vec<char> = q.chars().collect();
    if q_chars.len() < 2 {
        return None;
    }
    let mut qi = 0usize;
    let mut prev_matched = false;
    let mut streak = 0i32;
    let mut first_pos = 0i32;
    for (i, ch) in name.chars().enumerate() {
        if ch == q_chars[qi] {
            if qi == 0 {
                first_pos = i as i32;
            }
            if prev_matched {
                streak += 18;
            }
            prev_matched = true;
            qi += 1;
            if qi == q_chars.len() {
                return Some(240 + streak - first_pos.min(60) - (name.len().min(80) as i32));
            }
        } else {
            prev_matched = false;
        }
    }
    None
}

/// Converts mistyped Russian/English QWERTY<->ЙЦУКЕН queries (`ntktuhfv` <-> `telegram`, `ghbdtn` <-> `привет`).
pub fn swap_ru_en_layout(s: &str) -> String {
    const EN: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,./`";
    const RU: &str = "йцукенгшщзхъфывапролджэячсмитьбю.ё";
    let en_chars: Vec<char> = EN.chars().collect();
    let ru_chars: Vec<char> = RU.chars().collect();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if let Some(idx) = en_chars.iter().position(|&x| x == c) {
            out.push(ru_chars[idx]);
        } else if let Some(idx) = ru_chars.iter().position(|&x| x == c) {
            out.push(en_chars[idx]);
        } else {
            out.push(c);
        }
    }
    out
}

// ============================================================================
// Apps Enumeration: FOLDERID_AppsFolder (UWP + System) + Start Menu + Builtins
// ============================================================================

fn scan_all_apps() -> Vec<SearchEntry> {
    let mut raw: Vec<(u8, SearchEntry)> = Vec::new();

    // 1. Enumerate FOLDERID_AppsFolder (all UWP + Win32 registered apps with localized names).
    collect_apps_folder(&mut raw);

    // 2. Scan Start Menu & Desktop shortcuts with localized MUI display names.
    let mut roots = Vec::new();
    if let Ok(pd) = std::env::var("PROGRAMDATA") {
        roots.push(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(ad) = std::env::var("APPDATA") {
        roots.push(PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        roots.push(PathBuf::from(&up).join("Desktop"));
    }
    if let Ok(pub_dir) = std::env::var("PUBLIC") {
        roots.push(PathBuf::from(pub_dir).join("Desktop"));
    }
    for root in roots {
        collect_shortcuts(&root, 4, &mut raw);
    }

    // 3. Guaranteed built-in Windows system utilities (deduplicated below if already present).
    collect_builtin_system_apps(&mut raw);

    // Priority order: 0 = .lnk, 1 = AppsFolder (UWP/system), 2 = .exe/.appref-ms, 3 = builtin fallback, 4 = .url
    raw.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name_lower.cmp(&b.1.name_lower)));

    let mut index_by_name: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut out: Vec<SearchEntry> = Vec::with_capacity(raw.len());
    for (_, entry) in raw {
        if let Some(&pos) = index_by_name.get(&entry.name_lower) {
            // Merge keywords from duplicate entries so RU/EN aliases are never lost.
            merge_keywords(&mut out[pos].keywords_norm, &entry.keywords_norm);
        } else {
            index_by_name.insert(entry.name_lower.clone(), out.len());
            out.push(entry);
        }
    }
    out.sort_by(|a, b| a.name_lower.cmp(&b.name_lower));
    out
}

fn merge_keywords(dst: &mut String, extra: &str) {
    if extra.is_empty() {
        return;
    }
    for tok in extra.split('|') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let already = dst.split('|').any(|existing| existing.trim() == tok);
        if !already {
            if !dst.is_empty() {
                dst.push('|');
            }
            dst.push_str(tok);
        }
    }
}

fn collect_apps_folder(out: &mut Vec<(u8, SearchEntry)>) {
    // SAFETY: Runs on COM-initialized thread; all returned PWSTRs are freed with CoTaskMemFree.
    unsafe {
        let Ok(folder): windows::core::Result<IShellItem> =
            SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)
        else {
            return;
        };
        let Ok(enm): windows::core::Result<IEnumShellItems> =
            folder.BindToHandler(None, &BHID_EnumItems)
        else {
            return;
        };

        let mut batch: [Option<IShellItem>; 16] = Default::default();
        loop {
            let mut fetched = 0u32;
            let hr = enm.Next(&mut batch, Some(&mut fetched));
            if fetched == 0 {
                break;
            }
            for slot in batch.iter_mut().take(fetched as usize) {
                let Some(item) = slot.take() else {
                    continue;
                };
                let display = shell_item_display_name(&item, SIGDN_NORMALDISPLAY);
                let parsing = shell_item_display_name(&item, SIGDN_PARENTRELATIVEPARSING);
                let (Some(name), Some(aumid)) = (display, parsing) else {
                    continue;
                };
                let trimmed_name = name.trim();
                let trimmed_aumid = aumid.trim();
                if trimmed_name.is_empty() || trimmed_aumid.is_empty() {
                    continue;
                }
                let lower = normalize_search_text(trimmed_name);
                if lower.contains("uninstall") || lower.contains("удалить") || lower.contains("readme")
                {
                    continue;
                }
                let target = format!("shell:AppsFolder\\{trimmed_aumid}");
                let keywords = build_app_keywords(trimmed_name, Some(trimmed_aumid), None);
                out.push((
                    1,
                    SearchEntry::new(
                        trimmed_name.to_string(),
                        target,
                        &keywords,
                        EntryKind::App,
                        0,
                        0,
                    ),
                ));
            }
            if hr.is_err() {
                break;
            }
        }
    }
}

unsafe fn shell_item_display_name(
    item: &IShellItem,
    sigdn: windows::Win32::UI::Shell::SIGDN,
) -> Option<String> {
    let pwstr = unsafe { item.GetDisplayName(sigdn).ok()? };
    if pwstr.is_null() {
        return None;
    }
    let s = unsafe { pwstr.to_string().ok() };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
    s
}

fn localized_shell_display_name(path: &Path) -> Option<String> {
    let wide = HSTRING::from(path.as_os_str());
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_DISPLAYNAME,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = sfi
        .szDisplayName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(sfi.szDisplayName.len());
    if len == 0 {
        return None;
    }
    let s = String::from_utf16_lossy(&sfi.szDisplayName[..len]);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn collect_shortcuts(dir: &Path, depth: u32, out: &mut Vec<(u8, SearchEntry)>) {
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_shortcuts(&p, depth - 1, out);
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let prio = match ext.as_str() {
            "lnk" => 0,
            "exe" | "appref-ms" => 2,
            "url" => 4,
            _ => continue,
        };
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let display_name = if ext == "lnk" {
            localized_shell_display_name(&p)
                .map(|s| {
                    s.trim_end_matches(".lnk")
                        .trim_end_matches(".LNK")
                        .to_string()
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.to_string())
        } else {
            stem.to_string()
        };

        let lower = normalize_search_text(&display_name);
        if lower.contains("uninstall") || lower.contains("удалить") || lower.contains("readme") {
            continue;
        }
        let path_str = p.to_string_lossy().to_string();
        let target_exe_stem = if ext == "lnk" {
            resolve_lnk_target(&path_str).and_then(|t| {
                Path::new(&t)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
        } else {
            None
        };
        let keywords = build_app_keywords(&display_name, Some(stem), target_exe_stem.as_deref());
        out.push((
            prio,
            SearchEntry::new(display_name, path_str, &keywords, EntryKind::App, 0, 0),
        ));
    }
}

fn collect_builtin_system_apps(out: &mut Vec<(u8, SearchEntry)>) {
    let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let builtins: &[(&str, String, &str)] = &[
        (
            "Параметры",
            "ms-settings:".to_string(),
            "settings|настройки|параметры|options|control|система",
        ),
        (
            "Диспетчер задач",
            format!(r"{win_dir}\System32\Taskmgr.exe"),
            "taskmgr|task manager|диспетчер задач|процессы",
        ),
        (
            "Блокнот",
            format!(r"{win_dir}\System32\notepad.exe"),
            "notepad|блокнот|текстовый редактор",
        ),
        (
            "Калькулятор",
            format!(r"{win_dir}\System32\calc.exe"),
            "calc|calculator|калькулятор",
        ),
        (
            "Paint",
            format!(r"{win_dir}\System32\mspaint.exe"),
            "mspaint|paint|пейнт|рисование",
        ),
        (
            "Ножницы",
            format!(r"{win_dir}\System32\SnippingTool.exe"),
            "snipping|snippingtool|ножницы|скриншот|снимок экрана",
        ),
        (
            "Командная строка",
            format!(r"{win_dir}\System32\cmd.exe"),
            "cmd|command prompt|командная строка|консоль|терминал",
        ),
        (
            "Windows PowerShell",
            format!(r"{win_dir}\System32\WindowsPowerShell\v1.0\powershell.exe"),
            "powershell|ps|павершелл|терминал",
        ),
        (
            "Проводник",
            format!(r"{win_dir}\explorer.exe"),
            "explorer|file explorer|проводник|файлы",
        ),
        (
            "Панель управления",
            format!(r"{win_dir}\System32\control.exe"),
            "control|control panel|панель управления",
        ),
        (
            "Редактор реестра",
            format!(r"{win_dir}\regedit.exe"),
            "regedit|registry|реестр|редактор реестра",
        ),
    ];

    for (name, path, kw) in builtins {
        if path.starts_with("ms-settings:") || Path::new(path).exists() {
            out.push((
                3,
                SearchEntry::new((*name).to_string(), path.clone(), kw, EntryKind::App, 0, 0),
            ));
        }
    }
}

/// Builds pipe-separated normalized keywords (AUMID tokens, exe stems, and curated RU↔EN synonyms).
fn build_app_keywords(display_name: &str, extra_id: Option<&str>, exe_stem: Option<&str>) -> String {
    let mut bag: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let n = normalize_search_text(s.trim());
        if !n.is_empty() && !bag.iter().any(|x| x == &n) {
            bag.push(n);
        }
    };

    if let Some(id) = extra_id {
        push(id);
        // Extract meaningful identifier segments from AUMIDs (e.g. `Microsoft.WindowsCalculator_...` -> `windowscalculator`, `calculator`)
        let head = id.split('_').next().unwrap_or(id);
        let tail = head.rsplit(['.', '\\', '!']).next().unwrap_or(head);
        push(tail);
        if let Some(stripped) = tail
            .strip_prefix("Windows")
            .or_else(|| tail.strip_prefix("Microsoft"))
        {
            push(stripped);
        }
    }
    if let Some(stem) = exe_stem {
        push(stem);
    }

    let probe = format!(
        "{} {} {}",
        normalize_search_text(display_name),
        extra_id.map(normalize_search_text).unwrap_or_default(),
        exe_stem.map(normalize_search_text).unwrap_or_default(),
    );

    const SYNONYMS: &[(&[&str], &[&str])] = &[
        (&["calc", "калькулятор"], &["calc", "calculator", "калькулятор"]),
        (&["notepad", "блокнот"], &["notepad", "блокнот", "заметки"]),
        (
            &["immersivecontrolpanel", "параметры", "settings", "ms-settings"],
            &["settings", "параметры", "настройки", "options"],
        ),
        (
            &["taskmgr", "task manager", "диспетчер задач"],
            &["taskmgr", "task manager", "диспетчер задач", "процессы"],
        ),
        (
            &["explorer", "проводник"],
            &["explorer", "file explorer", "проводник", "мой компьютер"],
        ),
        (
            &["windowsterminal", "terminal", "терминал", "wt"],
            &["terminal", "wt", "терминал", "консоль"],
        ),
        (
            &["cmd", "командная строка", "command prompt"],
            &["cmd", "command prompt", "командная строка", "консоль"],
        ),
        (
            &["powershell", "павершелл"],
            &["powershell", "ps", "павершелл"],
        ),
        (
            &["snipping", "screensketch", "ножницы", "набросок"],
            &["snipping", "snippingtool", "screenshot", "ножницы", "скриншот", "снимок"],
        ),
        (&["mspaint", "paint", "пейнт"], &["paint", "mspaint", "пейнт", "рисование"]),
        (
            &["photos", "фотографии"],
            &["photos", "фотографии", "фото", "галерея"],
        ),
        (
            &["windowsstore", "microsoft store", "магазин"],
            &["store", "microsoft store", "магазин"],
        ),
        (
            &["control panel", "панель управления", "control.exe"],
            &["control", "control panel", "панель управления"],
        ),
        (&["regedit", "реестр"], &["regedit", "registry", "реестр"]),
        (
            &["soundrecorder", "запись голоса", "диктофон"],
            &["recorder", "диктофон", "запись голоса"],
        ),
        (
            &["windowsalarms", "часы", "будильник"],
            &["clock", "alarms", "timer", "часы", "будильник", "таймер"],
        ),
        (&["ayugram", "telegram"], &["telegram", "телеграм", "тг", "tg", "ayugram"]),
        (&["discord"], &["discord", "дискорд"]),
        (&["brave"], &["brave", "браузер", "брейв"]),
        (&["chrome"], &["chrome", "хром", "браузер"]),
        (&["msedge", "edge"], &["edge", "эдж", "браузер"]),
        (&["winword", "word"], &["word", "ворд", "документы"]),
        (&["excel"], &["excel", "эксель", "таблицы"]),
        (&["powerpnt", "powerpoint"], &["powerpoint", "презентация"]),
        (&["vscode", "visual studio code"], &["code", "vscode", "vsc", "код"]),
    ];

    for (triggers, aliases) in SYNONYMS {
        if triggers.iter().any(|t| probe.contains(t)) {
            for a in *aliases {
                push(a);
            }
        }
    }

    bag.join("|")
}

// ============================================================================
// Start Layout Pinned Tiles
// ============================================================================

/// Reads the user's actual Windows 10 pinned Start Screen tiles via `Export-StartLayout` in a hidden process.
fn load_windows_pinned_tiles() -> Vec<PinnedTile> {
    let tmp = std::env::temp_dir().join(format!("taskbarflow_start_{}.xml", std::process::id()));
    let cmd_str = format!(
        "Export-StartLayout -Path '{}' -ErrorAction SilentlyContinue",
        tmp.to_string_lossy().replace('\'', "''")
    );
    let _ = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &cmd_str,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(xml) = std::fs::read_to_string(&tmp) else {
        return Vec::new();
    };
    let _ = std::fs::remove_file(&tmp);
    parse_start_layout_xml(&xml)
}

fn parse_start_layout_xml(xml: &str) -> Vec<PinnedTile> {
    let mut ordered: Vec<(usize, i32, i32, PinnedTile)> = Vec::new();
    let mut group_idx = 0usize;

    for raw_line in xml.lines() {
        let line = raw_line.trim();
        if line.starts_with("<start:Group") {
            group_idx += 1;
            continue;
        }
        let row = extract_xml_attr(line, "Row")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(99);
        let col = extract_xml_attr(line, "Column")
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(99);

        if line.starts_with("<start:DesktopApplicationTile")
            && let Some(raw_path) = extract_xml_attr(line, "DesktopApplicationLinkPath")
        {
            let expanded = expand_env_path(&decode_xml_entities(&raw_path));
            let p = Path::new(&expanded);
            let name = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("App")
                .trim_end_matches(" — ярлык")
                .trim_end_matches(" - Shortcut")
                .to_string();
            ordered.push((
                group_idx,
                row,
                col,
                PinnedTile {
                    name,
                    target: expanded.clone(),
                    icon_path: expanded,
                    is_uri: false,
                },
            ));
        } else if line.starts_with("<start:Tile")
            && let Some(aumid) = extract_xml_attr(line, "AppUserModelID")
        {
            let aumid = decode_xml_entities(&aumid);
            let target = format!("shell:AppsFolder\\{aumid}");
            let name = friendly_aumid_name(&aumid);
            ordered.push((
                group_idx,
                row,
                col,
                PinnedTile {
                    name,
                    target: target.clone(),
                    icon_path: target,
                    is_uri: false,
                },
            ));
        }
    }

    ordered.sort_by_key(|(g, r, c, _)| (*g, *r, *c));
    ordered.into_iter().map(|(_, _, _, t)| t).collect()
}

fn extract_xml_attr(line: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn expand_env_path(raw: &str) -> String {
    let mut out = raw.to_string();
    for var in [
        "APPDATA",
        "ALLUSERSPROFILE",
        "PROGRAMDATA",
        "LOCALAPPDATA",
        "USERPROFILE",
        "WINDIR",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
    ] {
        let tok = format!("%{var}%");
        if out.to_ascii_uppercase().contains(&tok)
            && let Ok(val) = std::env::var(var)
        {
            let up = out.to_ascii_uppercase();
            if let Some(pos) = up.find(&tok) {
                out.replace_range(pos..pos + tok.len(), &val);
            }
        }
    }
    out
}

fn friendly_aumid_name(aumid: &str) -> String {
    let head = aumid.split('_').next().unwrap_or(aumid);
    let clean = head.rsplit('.').next().unwrap_or(head);
    match clean {
        "WindowsTerminal" => "Terminal".to_string(),
        "WindowsCalculator" => "Калькулятор".to_string(),
        "WindowsStore" => "Microsoft Store".to_string(),
        "WindowsNotepad" => "Блокнот".to_string(),
        "Photos" => "Фотографии".to_string(),
        _ => clean.to_string(),
    }
}

// ============================================================================
// Priority BFS Local File Indexer (FindFirstFileExW + LARGE_FETCH)
// ============================================================================

/// Fast priority-BFS local file indexer (fallback when Everything is stopped).
/// Phase 1 completely indexes USERPROFILE user directories (depth 7);
/// Phase 2 sweeps non-system drives `D:`..`Z:` breadth-first up to `max_entries`.
fn scan_fast_local_files(max_entries: usize) -> Vec<SearchEntry> {
    let mut out = Vec::with_capacity(16_384);

    // Phase 1: Complete user profile folders first so Desktop/Downloads/Documents are never starved.
    let mut user_queue: VecDeque<(String, u32)> = VecDeque::new();
    if let Ok(up) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(up);
        for sub in ["Desktop", "Downloads", "Documents", "Pictures", "Videos", "Music"] {
            let p = base.join(sub);
            if p.exists() {
                user_queue.push_back((p.to_string_lossy().to_string(), 7));
            }
        }
    }
    bfs_scan_queue(&mut user_queue, max_entries, &mut out);

    // Phase 2: Breadth-first across non-system local drives (D:, E:, F:, ...).
    let mut drive_queue: VecDeque<(String, u32)> = VecDeque::new();
    for letter in b'D'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        if Path::new(&root).exists() {
            drive_queue.push_back((root, 6));
        }
    }
    bfs_scan_queue(&mut drive_queue, max_entries, &mut out);
    out
}

fn bfs_scan_queue(
    queue: &mut VecDeque<(String, u32)>,
    max_entries: usize,
    out: &mut Vec<SearchEntry>,
) {
    while let Some((dir, depth)) = queue.pop_front() {
        if out.len() >= max_entries || depth == 0 {
            break;
        }
        scan_dir_win32(&dir, depth, max_entries, queue, out);
    }
}

fn scan_dir_win32(
    dir: &str,
    depth: u32,
    max_entries: usize,
    queue: &mut VecDeque<(String, u32)>,
    out: &mut Vec<SearchEntry>,
) {
    let pattern = if dir.ends_with('\\') {
        format!("{dir}*")
    } else {
        format!("{dir}\\*")
    };
    let wide = HSTRING::from(&pattern);
    let mut data = WIN32_FIND_DATAW::default();

    // SAFETY: Standard Win32 FindFirstFileExW/FindNextFileW/FindClose loop.
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(wide.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let Ok(handle) = handle else {
        return;
    };

    loop {
        if out.len() >= max_entries {
            break;
        }
        let name_len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        if name_len > 0 {
            let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
                if !is_reparse {
                    let lower = normalize_search_text(&name);
                    if !should_skip_name(&lower) {
                        let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                        let full_path = if dir.ends_with('\\') {
                            format!("{dir}{name}")
                        } else {
                            format!("{dir}\\{name}")
                        };
                        let modified_ts = filetime_pair_to_unix_secs(data.ftLastWriteTime);
                        let size_bytes = if is_dir {
                            0
                        } else {
                            ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
                        };
                        let path_norm = normalize_path_key(&full_path);
                        out.push(SearchEntry {
                            name,
                            name_lower: lower,
                            path: full_path.clone(),
                            path_norm,
                            keywords_norm: String::new(),
                            kind: if is_dir {
                                EntryKind::Folder
                            } else {
                                EntryKind::File
                            },
                            modified_ts,
                            size_bytes,
                        });
                        if is_dir && depth > 1 {
                            queue.push_back((full_path, depth - 1));
                        }
                    }
                }
            }
        }
        if unsafe { FindNextFileW(handle, &mut data).is_err() } {
            break;
        }
    }
    unsafe {
        let _ = FindClose(handle);
    }
}

fn should_skip_name(lower: &str) -> bool {
    lower.starts_with('$')
        || matches!(
            lower,
            "node_modules"
                | ".git"
                | "target"
                | "__pycache__"
                | ".venv"
                | "venv"
                | "windows"
                | "system volume information"
                | "winsxs"
                | "appdata"
                | "programdata"
                | "recovery"
                | "perflogs"
                | ".cache"
                | "cache"
                | "cache_data"
                | "code cache"
                | "gpucache"
                | "shadercache"
                | "shader"
                | "crashpad"
                | "temp"
        )
}

// ============================================================================
// Windows Recent MRU + Local Frecency Store
// ============================================================================

fn load_windows_recent_mru() -> HashMap<String, (String, u64)> {
    let mut map: HashMap<String, (String, u64)> = HashMap::new();
    let Ok(ad) = std::env::var("APPDATA") else {
        return map;
    };
    let recent_dir = PathBuf::from(ad).join(r"Microsoft\Windows\Recent");
    let Ok(rd) = std::fs::read_dir(&recent_dir) else {
        return map;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        let mtime = ent
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let lnk_str = p.to_string_lossy().to_string();
        if let Some(target) = resolve_lnk_target(&lnk_str) {
            let key = normalize_path_key(&target);
            let slot = map.entry(key).or_insert_with(|| (target.clone(), 0));
            if mtime >= slot.1 {
                slot.0 = target;
                slot.1 = mtime;
            }
        }
    }
    map
}

fn entry_from_existing_path(path: &str, mtime: u64) -> Option<SearchEntry> {
    let p = Path::new(path);
    let meta = std::fs::metadata(p).ok()?;
    let is_dir = meta.is_dir();
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string());
    let size = if is_dir { 0 } else { meta.len() };
    Some(SearchEntry::new(
        name,
        path.to_string(),
        "",
        if is_dir { EntryKind::Folder } else { EntryKind::File },
        mtime,
        size,
    ))
}

fn collect_quick_folders(ru: bool) -> Vec<SearchEntry> {
    let mut out = Vec::new();
    if let Ok(up) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(&up);
        let user_dirs = [
            ("Desktop", if ru { "Рабочий стол" } else { "Desktop" }),
            ("Downloads", if ru { "Загрузки" } else { "Downloads" }),
            ("Documents", if ru { "Документы" } else { "Documents" }),
            ("Pictures", if ru { "Изображения" } else { "Pictures" }),
            ("Videos", if ru { "Видео" } else { "Videos" }),
            ("Music", if ru { "Музыка" } else { "Music" }),
        ];
        for (sub, label) in user_dirs {
            let p = base.join(sub);
            if p.exists() {
                out.push(SearchEntry::new(
                    label.to_string(),
                    p.to_string_lossy().to_string(),
                    sub,
                    EntryKind::Folder,
                    0,
                    0,
                ));
            }
        }
        out.push(SearchEntry::new(
            if ru { "Профиль пользователя" } else { "User profile" }.to_string(),
            up,
            "userprofile",
            EntryKind::Folder,
            0,
            0,
        ));
    }
    if let Ok(ad) = std::env::var("APPDATA") {
        out.push(SearchEntry::new(
            "AppData (Roaming)".to_string(),
            ad,
            "appdata",
            EntryKind::Folder,
            0,
            0,
        ));
    }
    if let Ok(lad) = std::env::var("LOCALAPPDATA") {
        out.push(SearchEntry::new(
            "AppData (Local)".to_string(),
            lad,
            "localappdata",
            EntryKind::Folder,
            0,
            0,
        ));
    }
    // Local drives C:\ .. Z:\
    for letter in b'C'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        if Path::new(&root).exists() {
            let label = if ru {
                format!("Диск ({}:)", letter as char)
            } else {
                format!("Local Disk ({}:)", letter as char)
            };
            out.push(SearchEntry::new(label, root, "", EntryKind::Folder, 0, 0));
        }
    }
    // Top-level Start Menu Programs folders (like Open-Shell / StartAllBack)
    let mut seen_names: HashSet<String> = out.iter().map(|e| e.name_lower.clone()).collect();
    for env_var in ["PROGRAMDATA", "APPDATA"] {
        if let Ok(base) = std::env::var(env_var) {
            let dir = PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs");
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for ent in rd.flatten() {
                    if ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                        let p = ent.path();
                        let name = localized_shell_display_name(&p).unwrap_or_else(|| {
                            ent.file_name().to_string_lossy().to_string()
                        });
                        let key = normalize_search_text(&name);
                        if seen_names.insert(key) {
                            out.push(SearchEntry::new(
                                name,
                                p.to_string_lossy().to_string(),
                                "",
                                EntryKind::Folder,
                                0,
                                0,
                            ));
                        }
                    }
                }
            }
        }
    }
    out
}

fn collect_desktop_shortcuts() -> Vec<SearchEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for env_var in ["USERPROFILE", "PUBLIC"] {
        if let Ok(base) = std::env::var(env_var) {
            let desk = PathBuf::from(base).join("Desktop");
            let Ok(rd) = std::fs::read_dir(&desk) else {
                continue;
            };
            for ent in rd.flatten() {
                let p = ent.path();
                let Ok(ft) = ent.file_type() else {
                    continue;
                };
                let raw_name = ent.file_name().to_string_lossy().to_string();
                if raw_name.eq_ignore_ascii_case("desktop.ini") {
                    continue;
                }
                let is_dir = ft.is_dir();
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let name = if ext == "lnk" || ext == "url" {
                    p.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&raw_name)
                        .to_string()
                } else {
                    raw_name
                };
                let kind = if is_dir {
                    EntryKind::Folder
                } else if matches!(ext.as_str(), "lnk" | "exe" | "url" | "appref-ms") {
                    EntryKind::App
                } else {
                    EntryKind::File
                };
                let path_str = p.to_string_lossy().to_string();
                let key = normalize_path_key(&path_str);
                if seen.insert(key) {
                    out.push(SearchEntry::new(name, path_str, "", kind, 0, 0));
                }
            }
        }
    }
    out
}

fn collect_system_tools_list(ru: bool) -> Vec<SearchEntry> {
    let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let tools: &[(&str, &str, String)] = &[
        ("Параметры", "Settings", "ms-settings:".to_string()),
        ("Диспетчер задач", "Task Manager", format!(r"{win_dir}\System32\Taskmgr.exe")),
        ("Панель управления", "Control Panel", format!(r"{win_dir}\System32\control.exe")),
        ("Проводник", "File Explorer", format!(r"{win_dir}\explorer.exe")),
        (
            "Windows PowerShell",
            "Windows PowerShell",
            format!(r"{win_dir}\System32\WindowsPowerShell\v1.0\powershell.exe"),
        ),
        ("Командная строка", "Command Prompt", format!(r"{win_dir}\System32\cmd.exe")),
        ("Блокнот", "Notepad", format!(r"{win_dir}\System32\notepad.exe")),
        ("Калькулятор", "Calculator", format!(r"{win_dir}\System32\calc.exe")),
        ("Ножницы", "Snipping Tool", format!(r"{win_dir}\System32\SnippingTool.exe")),
        ("Paint", "Paint", format!(r"{win_dir}\System32\mspaint.exe")),
        ("Редактор реестра", "Registry Editor", format!(r"{win_dir}\regedit.exe")),
        ("Диспетчер устройств", "Device Manager", format!(r"{win_dir}\System32\devmgmt.msc")),
        ("Управление дисками", "Disk Management", format!(r"{win_dir}\System32\diskmgmt.msc")),
        ("Службы", "Services", format!(r"{win_dir}\System32\services.msc")),
        ("Сетевые подключения", "Network Connections", format!(r"{win_dir}\System32\ncpa.cpl")),
        ("Программы и компоненты", "Programs and Features", format!(r"{win_dir}\System32\appwiz.cpl")),
        ("Монитор ресурсов", "Resource Monitor", format!(r"{win_dir}\System32\resmon.exe")),
        ("Очистка диска", "Disk Cleanup", format!(r"{win_dir}\System32\cleanmgr.exe")),
    ];
    let mut out = Vec::with_capacity(tools.len());
    for (name_ru, name_en, path) in tools {
        if path.starts_with("ms-settings:") || Path::new(path).exists() {
            let label = if ru { *name_ru } else { *name_en };
            out.push(SearchEntry::new(
                label.to_string(),
                path.clone(),
                &format!("{name_ru}|{name_en}"),
                EntryKind::App,
                0,
                0,
            ));
        }
    }
    out
}

fn default_frecency_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local)
            .join("TaskbarFlow")
            .join("search_frecency.json")
    } else {
        std::env::temp_dir().join("taskbarflow_search_frecency.json")
    }
}

fn load_frecency_file(path: &Path) -> HashMap<String, FrecencyRecord> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_frecency_file(path: &Path, map: &HashMap<String, FrecencyRecord>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(map) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(&tmp, path).or_else(|_| std::fs::write(path, &json));
        }
    }
}

fn prune_frecency_map(map: &mut HashMap<String, FrecencyRecord>, keep: usize) {
    let now = now_unix_secs();
    let mut ranked: Vec<(String, i32)> = map
        .iter()
        .map(|(k, v)| (k.clone(), compute_frecency_bonus(v, now)))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    for (k, _) in ranked.into_iter().skip(keep) {
        map.remove(&k);
    }
}

fn compute_frecency_bonus(rec: &FrecencyRecord, now_ts: u64) -> i32 {
    if rec.count == 0 {
        return 0;
    }
    let age = now_ts.saturating_sub(rec.last_used_ts);
    let decay = if age <= 86_400 {
        4.0
    } else if age <= 86_400 * 7 {
        2.5
    } else if age <= 86_400 * 30 {
        1.5
    } else {
        0.8
    };
    let score = decay * (1.0 + f64::from(rec.count)).ln() * 65.0;
    (score as i32).min(420)
}

// ============================================================================
// Safe Shell Launching (Cyrillic, spaces, UWP AUMID, Reveal in Explorer)
// ============================================================================

/// Safely opens a file, folder, URI (`ms-settings:`), or UWP app (`shell:AppsFolder\<AUMID>`).
/// Grants foreground permission via `AllowSetForegroundWindow(ASFW_ANY)` so windows never open behind others.
pub fn launch_shell_target(target: &str, is_uri: bool) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. UWP / AppsFolder entries: activate via IApplicationActivationManager first.
    if lower.starts_with("shell:appsfolder\\") {
        let aumid = &trimmed["shell:appsfolder\\".len()..];
        if !aumid.is_empty() && activate_aumid(aumid) {
            return;
        }
        shell_execute_open(trimmed, None);
        return;
    }

    // 2. Shell URIs (`ms-settings:...`, `http://...`)
    if is_uri || lower.starts_with("ms-settings:") || lower.starts_with("shell:") {
        shell_execute_open(trimmed, None);
        return;
    }

    // 3. Regular filesystem paths / `.lnk` / `.exe` / folders: direct UTF-16 ShellExecuteW.
    let norm = normalize_win_path(trimmed);
    let p = Path::new(&norm);
    let work_dir = if p.is_file() {
        p.parent().map(|d| d.to_string_lossy().to_string())
    } else {
        None
    };
    shell_execute_open(&norm, work_dir.as_deref());
}

fn activate_aumid(aumid: &str) -> bool {
    let wide = HSTRING::from(aumid);
    // SAFETY: Standard COM activation of Windows ApplicationActivationManager.
    unsafe {
        let Ok(mgr): windows::core::Result<IApplicationActivationManager> =
            CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL)
        else {
            return false;
        };
        mgr.ActivateApplication(PCWSTR(wide.as_ptr()), PCWSTR::null(), AO_NONE)
            .is_ok()
    }
}

fn shell_execute_open(target: &str, working_dir: Option<&str>) {
    let wide_target = HSTRING::from(target);
    let wide_dir = working_dir.map(HSTRING::from);
    let dir_ptr = wide_dir
        .as_ref()
        .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr()));
    // SAFETY: ShellExecuteW takes valid null-terminated UTF-16 strings.
    let hinst = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide_target.as_ptr()),
            PCWSTR::null(),
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        let _ = Command::new("explorer.exe").arg(target).spawn();
    }
}

/// Opens Explorer and highlights the target file/folder using PIDL-based `SHOpenFolderAndSelectItems`
/// (immune to spaces, Cyrillic, commas, and quotes), with safe fallback.
pub fn reveal_in_explorer(path: &str) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let norm = normalize_win_path(path);
    let resolved = resolve_lnk_target(&norm).unwrap_or(norm);
    if !Path::new(&resolved).exists() {
        return;
    }
    let wide = HSTRING::from(&resolved);
    // SAFETY: Standard Shell PIDL creation & release via CoTaskMemFree.
    let ok = unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        if SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None).is_ok()
            && !pidl.is_null()
        {
            let res = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
            CoTaskMemFree(Some(pidl as *const _));
            res
        } else {
            false
        }
    };
    if !ok {
        let _ = Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{resolved}\""))
            .spawn();
    }
}

// ============================================================================
// Time & Size Formatting Helpers (zero external crates)
// ============================================================================

pub fn filetime_to_unix_secs(ft_100ns: u64) -> u64 {
    let secs = ft_100ns / 10_000_000;
    secs.saturating_sub(WINDOWS_EPOCH_DIFF_SECS)
}

fn filetime_pair_to_unix_secs(ft: FILETIME) -> u64 {
    let raw = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    filetime_to_unix_secs(raw)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn local_tz_offset_secs() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let (local, utc) = unsafe { (GetLocalTime(), GetSystemTime()) };
        let l_secs = systemtime_to_pseudo_secs(
            i32::from(local.wYear),
            u32::from(local.wMonth),
            u32::from(local.wDay),
            u32::from(local.wHour),
            u32::from(local.wMinute),
        );
        let u_secs = systemtime_to_pseudo_secs(
            i32::from(utc.wYear),
            u32::from(utc.wMonth),
            u32::from(utc.wDay),
            u32::from(utc.wHour),
            u32::from(utc.wMinute),
        );
        // Round to nearest 15-minute timezone increment to eliminate second-boundary jitter.
        let diff = l_secs - u_secs;
        ((diff + if diff >= 0 { 450 } else { -450 }) / 900) * 900
    })
}

fn systemtime_to_pseudo_secs(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> i64 {
    let days = days_from_civil(y, m, d);
    days * 86_400 + i64::from(hh) * 3600 + i64::from(mm) * 60
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from(m) + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Formats a Unix timestamp (seconds) into local `DD.MM.YYYY`, or empty string if 0.
pub fn format_unix_date(ts: u64) -> String {
    if ts == 0 {
        return String::new();
    }
    let local_ts = (ts as i64).saturating_add(local_tz_offset_secs());
    let days = local_ts.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{d:02}.{m:02}.{y:04}")
}

/// Formats file size cleanly without trailing `.0` (`1.4 МБ`, `512 КБ`, `2 ГБ`).
pub fn format_file_size(bytes: u64, ru: bool) -> String {
    if bytes == 0 {
        return String::new();
    }
    let units = if ru {
        ["Б", "КБ", "МБ", "ГБ", "ТБ"]
    } else {
        ["B", "KB", "MB", "GB", "TB"]
    };
    if bytes < 1024 {
        return format!("{bytes} {}", units[0]);
    }
    let mut val = bytes as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    let rounded = (val * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < 0.05 || rounded >= 100.0 {
        format!("{} {}", rounded.round() as u64, units[idx])
    } else {
        format!("{rounded:.1} {}", units[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_index(apps: Vec<SearchEntry>, files: Vec<SearchEntry>) -> SearchIndex {
        SearchIndex {
            apps: Arc::new(RwLock::new(apps)),
            files: Arc::new(RwLock::new(files)),
            pinned_tiles: Arc::new(RwLock::new(Vec::new())),
            recent_mru: Arc::new(RwLock::new(HashMap::new())),
            frecency: Arc::new(RwLock::new(HashMap::new())),
            frecency_path: Arc::new(
                std::env::temp_dir().join(format!("tf_test_frec_{}.json", std::process::id())),
            ),
            query_cache: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn ru_en_layout_swap_and_fuzzy_match_work() {
        assert_eq!(swap_ru_en_layout("ghbdtn"), "привет");
        assert_eq!(swap_ru_en_layout("ntktuhfv"), "телеграм");
        assert_eq!(swap_ru_en_layout("еудупкфь"), "telegram");
        assert!(score_entry("telegram", "еудупк", Some("telegr"), false).is_some());
        assert!(score_entry("visual studio code", "vsc", None, false).is_some());
    }

    #[test]
    fn yo_and_e_normalization_matches_both_ways() {
        assert_eq!(normalize_search_text("Отчёт Ёлка"), "отчет елка");
        let idx = test_index(
            vec![],
            vec![
                SearchEntry::new(
                    "Отчёт 2026.docx".to_string(),
                    r"D:\Учёба\Отчёт 2026.docx".to_string(),
                    "",
                    EntryKind::File,
                    1_767_225_600,
                    45_000,
                ),
                SearchEntry::new(
                    "Елка.png".to_string(),
                    r"D:\Фото\Елка.png".to_string(),
                    "",
                    EntryKind::File,
                    1_767_300_000,
                    120_000,
                ),
            ],
        );
        let r1 = idx.query_uncached("отчет", SearchFilter::All, SearchSort::Relevance, 10, false);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].name, "Отчёт 2026.docx");

        let r2 = idx.query_uncached("ёлка", SearchFilter::All, SearchSort::Relevance, 10, false);
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].name, "Елка.png");

        let r3 = idx.query_uncached(
            "учеба отчет 2026",
            SearchFilter::All,
            SearchSort::Relevance,
            10,
            false,
        );
        assert_eq!(r3.len(), 1);
        assert_eq!(r3[0].name, "Отчёт 2026.docx");
    }

    #[test]
    fn extensions_wildcards_filters_and_all_sorts_work() {
        let apps = vec![SearchEntry::new(
            "Калькулятор".to_string(),
            "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
            "calc|calculator|калькулятор",
            EntryKind::App,
            0,
            0,
        )];
        let files = vec![
            SearchEntry::new(
                "z_small.jpg".to_string(),
                r"D:\Photos\z_small.jpg".to_string(),
                "",
                EntryKind::File,
                1_700_000_000,
                1_000,
            ),
            SearchEntry::new(
                "a_large.jpeg".to_string(),
                r"C:\Images\a_large.jpeg".to_string(),
                "",
                EntryKind::File,
                1_760_000_000,
                5_000_000,
            ),
            SearchEntry::new(
                "photo_dir".to_string(),
                r"D:\photo_dir".to_string(),
                "",
                EntryKind::Folder,
                1_750_000_000,
                0,
            ),
        ];
        let idx = test_index(apps, files);

        // App alias lookup works both RU & EN
        assert_eq!(
            idx.query_uncached("calc", SearchFilter::Apps, SearchSort::Relevance, 10, false)[0]
                .name,
            "Калькулятор"
        );
        assert_eq!(
            idx.query_uncached(
                "калькулятор",
                SearchFilter::Apps,
                SearchSort::Relevance,
                10,
                false
            )[0]
            .name,
            "Калькулятор"
        );

        // `.jpg` matches both `.jpg` and `.jpeg`
        let jpgs = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Size, 10, false);
        assert_eq!(jpgs.len(), 2);
        assert_eq!(jpgs[0].name, "a_large.jpeg");
        assert_eq!(jpgs[1].name, "z_small.jpg");

        // Oldest vs Newest
        let oldest = idx.query_uncached("*.jp*g", SearchFilter::Files, SearchSort::Oldest, 10, false);
        assert_eq!(oldest[0].name, "z_small.jpg");
        let newest = idx.query_uncached("*.jp*g", SearchFilter::Files, SearchSort::Newest, 10, false);
        assert_eq!(newest[0].name, "a_large.jpeg");

        // Name & Path sort
        let by_name = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Name, 10, false);
        assert_eq!(by_name[0].name, "a_large.jpeg");
        let by_path = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Path, 10, false);
        assert_eq!(by_path[0].path, r"C:\Images\a_large.jpeg");

        // Folders filter
        let dirs = idx.query_uncached("photo", SearchFilter::Folders, SearchSort::Relevance, 10, false);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].kind, EntryKind::Folder);
    }

    #[test]
    fn frecency_and_mru_boost_ranking() {
        let files = vec![
            SearchEntry::new(
                "report_a.docx".to_string(),
                r"D:\Work\report_a.docx".to_string(),
                "",
                EntryKind::File,
                1_750_000_000,
                10_000,
            ),
            SearchEntry::new(
                "report_b.docx".to_string(),
                r"D:\Work\report_b.docx".to_string(),
                "",
                EntryKind::File,
                1_750_000_000,
                10_000,
            ),
        ];
        let idx = test_index(vec![], files);
        // Boost report_b via MRU + frecency
        idx.recent_mru.write().unwrap().insert(
            normalize_path_key(r"D:\Work\report_b.docx"),
            (r"D:\Work\report_b.docx".to_string(), now_unix_secs()),
        );
        idx.frecency.write().unwrap().insert(
            normalize_path_key(r"D:\Work\report_b.docx"),
            FrecencyRecord {
                count: 5,
                last_used_ts: now_unix_secs(),
                orig_path: r"D:\Work\report_b.docx".to_string(),
            },
        );
        let res = idx.query_uncached("report", SearchFilter::Files, SearchSort::Relevance, 10, false);
        assert_eq!(res[0].name, "report_b.docx");
    }

    #[test]
    fn single_digit_query_1_is_fast_and_prioritizes_prefix_and_apps() {
        let apps = vec![
            SearchEntry::new(
                "1Password".to_string(),
                r"C:\Apps\1Password.lnk".to_string(),
                "",
                EntryKind::App,
                0,
                0,
            ),
            SearchEntry::new(
                "Formula 1".to_string(),
                r"C:\Apps\Formula1.lnk".to_string(),
                "",
                EntryKind::App,
                0,
                0,
            ),
        ];
        let mut files = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let name = if i == 42 {
                "1_notes.txt".to_string()
            } else {
                format!("document_2021_{i}.txt")
            };
            files.push(SearchEntry::new(
                name,
                format!(r"D:\data\{i}.txt"),
                "",
                EntryKind::File,
                0,
                0,
            ));
        }
        let idx = test_index(apps, files);
        let res = idx.query_uncached("1", SearchFilter::All, SearchSort::Relevance, 10, false);
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].name, "1Password");
        assert_eq!(res[1].name, "Formula 1");
        assert_eq!(res[2].name, "1_notes.txt");
    }

    #[test]
    fn format_size_and_date_produce_clean_strings() {
        assert_eq!(format_file_size(512, true), "512 Б");
        assert_eq!(format_file_size(1024, true), "1 КБ");
        assert_eq!(format_file_size(1_536 * 1024, true), "1.5 МБ");
        assert_eq!(format_file_size(2 * 1024 * 1024 * 1024, false), "2 GB");
        assert_eq!(format_unix_date(0), "");
        let d = format_unix_date(1_767_225_600);
        assert!(d.ends_with(".2026") || d.ends_with(".2025"));
    }

    #[test]
    fn parse_start_layout_xml_orders_groups_rows_and_cols() {
        let xml = r#"
        <start:Group Name="">
          <start:DesktopApplicationTile Size="2x2" Column="2" Row="2" DesktopApplicationLinkPath="C:\A\Second.lnk" />
          <start:DesktopApplicationTile Size="2x2" Column="0" Row="0" DesktopApplicationLinkPath="C:\A\First — ярлык.lnk" />
          <start:Tile Size="2x2" Column="4" Row="0" AppUserModelID="Microsoft.WindowsTerminal_8wekyb3d8bbwe!App" />
        </start:Group>
        <start:Group Name="Two">
          <start:DesktopApplicationTile Size="2x2" Column="0" Row="0" DesktopApplicationLinkPath="C:\A\Third &amp; Co.lnk" />
        </start:Group>
        "#;
        let tiles = parse_start_layout_xml(xml);
        assert_eq!(tiles.len(), 4);
        assert_eq!(tiles[0].name, "First");
        assert_eq!(tiles[1].name, "Terminal");
        assert!(tiles[1].target.starts_with("shell:AppsFolder\\"));
        assert_eq!(tiles[2].name, "Second");
        assert_eq!(tiles[3].name, "Third & Co");
    }

    #[test]
    fn live_apps_folder_and_everything_ipc_integration() {
        let _com = ComStaGuard::enter();
        let apps = scan_all_apps();
        assert!(!apps.is_empty(), "scan_all_apps must return installed apps");

        let idx = test_index(apps, Vec::new());
        for q in ["калькулятор", "calc", "блокнот", "notepad", "параметры", "диспетчер задач"] {
            let hits = idx.query_uncached(q, SearchFilter::Apps, SearchSort::Relevance, 10, false);
            assert!(!hits.is_empty(), "expected app match for query `{q}`");
        }

        // All 6 left-column views must return valid lists without panicking.
        for view in StartAppsView::ALL {
            let list = idx.apps_for_view(view, StartAppsSort::NameAsc, true);
            if matches!(view, StartAppsView::All | StartAppsView::Folders | StartAppsView::System) {
                assert!(!list.is_empty(), "view {view:?} should not be empty");
            }
        }

        // Live Everything IPC check when Everything is running on the host machine.
        if everything_ipc::is_everything_available() {
            let pngs = idx.query_filtered("*.png", SearchFilter::Files, SearchSort::Newest, 20);
            assert!(!pngs.is_empty(), "Everything IPC should find *.png files");
            assert!(pngs.iter().all(|e| e.kind == EntryKind::File));
            assert!(pngs.windows(2).all(|w| w[0].modified_ts >= w[1].modified_ts));

            let dot_png = idx.query_filtered(".png", SearchFilter::Files, SearchSort::Size, 20);
            assert!(!dot_png.is_empty(), "Everything IPC should resolve .png shorthand");
            assert!(dot_png.windows(2).all(|w| w[0].size_bytes >= w[1].size_bytes));

            let dirs = idx.query_filtered("Windows", SearchFilter::Folders, SearchSort::Name, 20);
            assert!(!dirs.is_empty(), "Everything IPC folder: filter should find folders");
            assert!(dirs.iter().all(|e| e.kind == EntryKind::Folder));
        }
    }
}
