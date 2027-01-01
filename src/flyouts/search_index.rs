use crate::flyout_canvas::{normalize_win_path, resolve_lnk_target};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{CloseHandle, FILETIME, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetDriveTypeW, GetFileSizeEx,
    GetLogicalDrives, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IDispatch, IServiceProvider,
};
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, BHID_EnumItems, CSIDL_DESKTOP, FOLDERID_AppsFolder,
    IApplicationActivationManager, IEnumShellItems, IShellBrowser, IShellDispatch2,
    IShellFolderViewDual, IShellItem, IShellView, IShellWindows, KF_FLAG_DEFAULT, SHFILEINFOW,
    SHGFI_DISPLAYNAME, SHGetFileInfoW, SHGetKnownFolderItem, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SID_STopLevelBrowser, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
    SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellExecuteW, ShellWindows,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{BSTR, HSTRING, Interface, PCWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WINDOWS_EPOCH_DIFF_SECS: u64 = 11_644_473_600;
const LOCAL_INDEX_MAX_ENTRIES: usize = 200_000;
const QUERY_CACHE_TTL: Duration = Duration::from_millis(1500);
const INDEX_MAGIC: &[u8; 8] = b"TFIX0001";
const INDEX_HEADER_BYTES: usize = 64;
const INDEX_REC_BYTES: usize = 12;
const NO_PARENT: u32 = u32::MAX;
const DRIVE_REMOVABLE_TYPE: u32 = 2;
const DRIVE_FIXED_TYPE: u32 = 3;
const DRIVE_REMOTE_TYPE: u32 = 4;
const DRIVE_RAMDISK_TYPE: u32 = 6;

static NEXT_FOLDER_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveInfo {
    pub letter: char,
    pub removable: bool,
}

/// Returns all currently mounted fixed/removable/network/RAM drives via Win32 bitmask (no disk I/O).
pub fn list_available_drives() -> Vec<DriveInfo> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::with_capacity(8);
    for bit in 0..26u32 {
        if (mask & (1u32 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = HSTRING::from(format!("{letter}:\\"));
        let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
        if matches!(
            kind,
            DRIVE_FIXED_TYPE | DRIVE_REMOVABLE_TYPE | DRIVE_REMOTE_TYPE | DRIVE_RAMDISK_TYPE
        ) {
            out.push(DriveInfo {
                letter,
                removable: kind == DRIVE_REMOVABLE_TYPE,
            });
        }
    }
    out
}

pub fn clean_tile_display_name(name: &str) -> String {
    let mut s = name.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if lower.ends_with(".lnk") || lower.ends_with(".url") {
            s = s[..s.len() - 4].trim_end();
        } else {
            break;
        }
    }
    if s.is_empty() {
        name.trim().to_string()
    } else {
        s.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedTile {
    pub name: String,
    pub target: String,
    pub icon_path: String,
    pub is_uri: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StartTileItem {
    App(PinnedTile),
    Folder {
        id: String,
        name: String,
        items: Vec<PinnedTile>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    App,
    Settings,
    ControlPanel,
    Registry,
    Folder,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchFilter {
    All,
    Apps,
    Settings,
    ControlPanel,
    Registry,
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

enum MappedBacking {
    Mmap {
        file: HANDLE,
        mapping: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        len: usize,
    },
    #[cfg(test)]
    Owned(Vec<u8>),
}

// SAFETY: The mapped view is strictly read-only (`PAGE_READONLY` + `FILE_MAP_READ`)
// and its backing handles remain valid until `Drop`.
unsafe impl Send for MappedBacking {}
unsafe impl Sync for MappedBacking {}

impl MappedBacking {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mmap { view, len, .. } => unsafe {
                std::slice::from_raw_parts(view.Value as *const u8, *len)
            },
            #[cfg(test)]
            Self::Owned(v) => v.as_slice(),
        }
    }
}

impl Drop for MappedBacking {
    fn drop(&mut self) {
        match self {
            Self::Mmap {
                file,
                mapping,
                view,
                ..
            } => unsafe {
                if !view.Value.is_null() {
                    let _ = UnmapViewOfFile(*view);
                }
                if !mapping.is_invalid() {
                    let _ = CloseHandle(*mapping);
                }
                if !file.is_invalid() {
                    let _ = CloseHandle(*file);
                }
            },
            #[cfg(test)]
            Self::Owned(_) => {}
        }
    }
}

/// Zero-private-RAM read-only memory-mapped file index (`file_index.bin`):
/// - `parent_id: u32` directory tree (no repeated path prefixes)
/// - Single UTF-8 string pool (no duplicate `norms` buffer; stack-folded on scan)
/// - SoA hot/cold layout (12 B hot entry vs cold `mtimes`/`sizes` on separate OS pages)
struct MmapFileIndex {
    backing: MappedBacking,
    dir_count: usize,
    entry_count: usize,
    dirs_off: usize,
    hot_off: usize,
    mtimes_off: usize,
    sizes_off: usize,
    names_off: usize,
    names_len: usize,
}

impl MmapFileIndex {
    fn from_backing(backing: MappedBacking) -> Option<Self> {
        let bytes = backing.as_slice();
        if bytes.len() < INDEX_HEADER_BYTES || &bytes[0..8] != INDEX_MAGIC {
            return None;
        }
        let version = read_le_u32(bytes, 8)?;
        if version != 1 {
            return None;
        }
        let dir_count = read_le_u32(bytes, 12)? as usize;
        let entry_count = read_le_u32(bytes, 16)? as usize;
        let dirs_off = read_le_u64(bytes, 24)? as usize;
        let hot_off = read_le_u64(bytes, 32)? as usize;
        let mtimes_off = read_le_u64(bytes, 40)? as usize;
        let sizes_off = read_le_u64(bytes, 48)? as usize;
        let names_off = read_le_u64(bytes, 56)? as usize;
        if names_off > bytes.len() {
            return None;
        }
        let names_len = bytes.len() - names_off;

        let dirs_end = dirs_off.checked_add(dir_count.checked_mul(INDEX_REC_BYTES)?)?;
        let hot_end = hot_off.checked_add(entry_count.checked_mul(INDEX_REC_BYTES)?)?;
        let mtimes_end = mtimes_off.checked_add(entry_count.checked_mul(4)?)?;
        let sizes_end = sizes_off.checked_add(entry_count.checked_mul(8)?)?;
        if dirs_end > bytes.len()
            || hot_end > bytes.len()
            || mtimes_end > bytes.len()
            || sizes_end > bytes.len()
        {
            return None;
        }
        Some(Self {
            backing,
            dir_count,
            entry_count,
            dirs_off,
            hot_off,
            mtimes_off,
            sizes_off,
            names_off,
            names_len,
        })
    }

    fn map_file(path: &Path) -> Option<Self> {
        let wide = HSTRING::from(path.as_os_str());
        let file = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .ok()?
        };
        if file == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut size_i64 = 0i64;
        if unsafe { GetFileSizeEx(file, &mut size_i64).is_err() } || size_i64 < INDEX_HEADER_BYTES as i64
        {
            unsafe {
                let _ = CloseHandle(file);
            }
            return None;
        }
        let len = size_i64 as usize;
        let mapping = unsafe {
            CreateFileMappingW(file, None, PAGE_READONLY, 0, 0, PCWSTR::null()).ok()
        };
        let Some(mapping) = mapping else {
            unsafe {
                let _ = CloseHandle(file);
            }
            return None;
        };
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
                let _ = CloseHandle(file);
            }
            return None;
        }
        Self::from_backing(MappedBacking::Mmap {
            file,
            mapping,
            view,
            len,
        })
    }

    #[inline]
    fn len(&self) -> usize {
        self.entry_count
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        self.backing.as_slice()
    }

    #[inline]
    fn hot_rec(&self, idx: usize) -> (u32, u32, u16, u8, u8) {
        let b = self.bytes();
        let o = self.hot_off + idx * INDEX_REC_BYTES;
        let parent_dir = u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let name_off = u32::from_le_bytes([b[o + 4], b[o + 5], b[o + 6], b[o + 7]]);
        let name_len = u16::from_le_bytes([b[o + 8], b[o + 9]]);
        let flags = b[o + 10];
        let drive_upper = b[o + 11];
        (parent_dir, name_off, name_len, flags, drive_upper)
    }

    #[inline]
    fn dir_rec(&self, dir_id: u32) -> Option<(u32, u32, u16)> {
        let idx = dir_id as usize;
        if idx >= self.dir_count {
            return None;
        }
        let b = self.bytes();
        let o = self.dirs_off + idx * INDEX_REC_BYTES;
        let parent_id = u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let name_off = u32::from_le_bytes([b[o + 4], b[o + 5], b[o + 6], b[o + 7]]);
        let name_len = u16::from_le_bytes([b[o + 8], b[o + 9]]);
        Some((parent_id, name_off, name_len))
    }

    #[inline]
    fn str_at(&self, off: u32, len: u16) -> &str {
        let s = off as usize;
        let e = s.saturating_add(len as usize);
        if e > self.names_len {
            return "";
        }
        let slice = &self.bytes()[self.names_off + s..self.names_off + e];
        std::str::from_utf8(slice).unwrap_or("")
    }

    #[inline]
    fn mtime_of(&self, idx: usize) -> u64 {
        let b = self.bytes();
        let o = self.mtimes_off + idx * 4;
        u64::from(u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]))
    }

    #[inline]
    fn size_of(&self, idx: usize) -> u64 {
        let b = self.bytes();
        let o = self.sizes_off + idx * 8;
        u64::from_le_bytes([
            b[o],
            b[o + 1],
            b[o + 2],
            b[o + 3],
            b[o + 4],
            b[o + 5],
            b[o + 6],
            b[o + 7],
        ])
    }

    /// Reconstructs directory path by walking `parent_id` chain into a reusable buffer.
    fn write_dir_path(&self, dir_id: u32, out: &mut String) {
        out.clear();
        if dir_id == NO_PARENT {
            return;
        }
        let mut chain = [(0u32, 0u16); 64];
        let mut depth = 0usize;
        let mut cur = dir_id;
        while cur != NO_PARENT && depth < chain.len() {
            let Some((parent, off, len)) = self.dir_rec(cur) else {
                break;
            };
            chain[depth] = (off, len);
            depth += 1;
            cur = parent;
        }
        for i in (0..depth).rev() {
            let (off, len) = chain[i];
            let seg = self.str_at(off, len);
            if !out.is_empty() && !out.ends_with('\\') {
                out.push('\\');
            }
            out.push_str(seg);
        }
    }

    fn materialize(&self, idx: usize) -> Option<SearchEntry> {
        if idx >= self.entry_count {
            return None;
        }
        let (parent_dir, name_off, name_len, flags, _) = self.hot_rec(idx);
        let name = self.str_at(name_off, name_len);
        let mut full_path = String::with_capacity(96);
        self.write_dir_path(parent_dir, &mut full_path);
        if !full_path.is_empty() && !full_path.ends_with('\\') {
            full_path.push('\\');
        }
        full_path.push_str(name);
        let name_lower = normalize_search_text(name);
        let path_norm = normalize_path_key(&full_path);
        let is_dir = (flags & 1) != 0;
        Some(SearchEntry {
            name: name.to_string(),
            name_lower,
            path: full_path,
            path_norm,
            keywords_norm: String::new(),
            kind: if is_dir {
                EntryKind::Folder
            } else {
                EntryKind::File
            },
            modified_ts: self.mtime_of(idx),
            size_bytes: if is_dir { 0 } else { self.size_of(idx) },
        })
    }

    #[cfg(test)]
    fn from_entries(list: Vec<SearchEntry>) -> Self {
        let mut b = IndexBuilder::default();
        for item in list {
            let p = Path::new(&item.path);
            let dir_str = p
                .parent()
                .map(|d| d.to_string_lossy().to_string())
                .unwrap_or_default();
            let dir_id = b.intern_dir_path(&dir_str);
            let drive_upper = item
                .path
                .as_bytes()
                .first()
                .copied()
                .filter(|c| c.is_ascii_alphabetic())
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or(0);
            b.push_entry(
                dir_id,
                drive_upper,
                &item.name,
                item.kind == EntryKind::Folder,
                item.modified_ts,
                item.size_bytes,
            );
        }
        Self::from_backing(MappedBacking::Owned(b.finish_bytes())).expect("valid index bytes")
    }
}

/// Builder for the flat SoA `TFIX0001` binary index (dropped immediately after writing `file_index.bin`).
#[derive(Default)]
struct IndexBuilder {
    dir_recs: Vec<(u32, u32, u16, u8)>, // (parent_id, name_off, name_len, drive_upper)
    dir_lookup: HashMap<(u32, String), u32>,
    hot_recs: Vec<(u32, u32, u16, u8, u8)>, // (parent_dir, name_off, name_len, flags, drive_upper)
    mtimes: Vec<u32>,
    sizes: Vec<u64>,
    names: Vec<u8>,
}

impl IndexBuilder {
    fn len(&self) -> usize {
        self.hot_recs.len()
    }

    fn push_str(&mut self, s: &str) -> Option<(u32, u16)> {
        if s.len() > u16::MAX as usize {
            return None;
        }
        let off = u32::try_from(self.names.len()).ok()?;
        self.names.extend_from_slice(s.as_bytes());
        Some((off, s.len() as u16))
    }

    fn push_dir_segment(&mut self, parent_id: u32, seg: &str, drive_upper: u8) -> u32 {
        let key = (parent_id, seg.to_string());
        if let Some(&id) = self.dir_lookup.get(&key) {
            return id;
        }
        let Some((off, len)) = self.push_str(seg) else {
            return parent_id;
        };
        let id = self.dir_recs.len() as u32;
        self.dir_recs.push((parent_id, off, len, drive_upper));
        self.dir_lookup.insert(key, id);
        id
    }

    fn intern_dir_path(&mut self, path: &str) -> u32 {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return NO_PARENT;
        }
        let drive_upper = trimmed
            .as_bytes()
            .first()
            .copied()
            .filter(|b| b.is_ascii_alphabetic())
            .map(|b| b.to_ascii_uppercase())
            .unwrap_or(0);
        let mut parent = NO_PARENT;
        let bytes = trimmed.as_bytes();
        let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let root = format!("{}:\\", drive_upper as char);
            parent = self.push_dir_segment(NO_PARENT, &root, drive_upper);
            trimmed[2..].trim_start_matches(['\\', '/'])
        } else {
            trimmed
        };
        for seg in rest.split(['\\', '/']) {
            if !seg.is_empty() {
                parent = self.push_dir_segment(parent, seg, drive_upper);
            }
        }
        parent
    }

    fn push_entry(
        &mut self,
        parent_dir: u32,
        drive_upper: u8,
        name: &str,
        is_dir: bool,
        modified_ts: u64,
        size_bytes: u64,
    ) {
        let Some((off, len)) = self.push_str(name) else {
            return;
        };
        self.hot_recs.push((
            parent_dir,
            off,
            len,
            u8::from(is_dir),
            drive_upper,
        ));
        self.mtimes.push(modified_ts.min(u64::from(u32::MAX)) as u32);
        self.sizes.push(if is_dir { 0 } else { size_bytes });
    }

    fn finish_bytes(self) -> Vec<u8> {
        let dir_count = self.dir_recs.len();
        let entry_count = self.hot_recs.len();
        let dirs_off = INDEX_HEADER_BYTES;
        let hot_off = dirs_off + dir_count * INDEX_REC_BYTES;
        // Align cold sections to 4KB page boundary so normal relevance scans never page-fault them!
        let mtimes_off = align_up(hot_off + entry_count * INDEX_REC_BYTES, 4096);
        let sizes_off = align_up(mtimes_off + entry_count * 4, 8);
        let names_off = align_up(sizes_off + entry_count * 8, 4096);
        let total = names_off + self.names.len();

        let mut out = vec![0u8; total];
        out[0..8].copy_from_slice(INDEX_MAGIC);
        out[8..12].copy_from_slice(&1u32.to_le_bytes());
        out[12..16].copy_from_slice(&(dir_count as u32).to_le_bytes());
        out[16..20].copy_from_slice(&(entry_count as u32).to_le_bytes());
        out[24..32].copy_from_slice(&(dirs_off as u64).to_le_bytes());
        out[32..40].copy_from_slice(&(hot_off as u64).to_le_bytes());
        out[40..48].copy_from_slice(&(mtimes_off as u64).to_le_bytes());
        out[48..56].copy_from_slice(&(sizes_off as u64).to_le_bytes());
        out[56..64].copy_from_slice(&(names_off as u64).to_le_bytes());

        for (i, &(parent, off, len, drv)) in self.dir_recs.iter().enumerate() {
            let o = dirs_off + i * INDEX_REC_BYTES;
            out[o..o + 4].copy_from_slice(&parent.to_le_bytes());
            out[o + 4..o + 8].copy_from_slice(&off.to_le_bytes());
            out[o + 8..o + 10].copy_from_slice(&len.to_le_bytes());
            out[o + 10] = drv;
        }
        for (i, &(parent, off, len, flags, drv)) in self.hot_recs.iter().enumerate() {
            let o = hot_off + i * INDEX_REC_BYTES;
            out[o..o + 4].copy_from_slice(&parent.to_le_bytes());
            out[o + 4..o + 8].copy_from_slice(&off.to_le_bytes());
            out[o + 8..o + 10].copy_from_slice(&len.to_le_bytes());
            out[o + 10] = flags;
            out[o + 11] = drv;
        }
        for (i, &mt) in self.mtimes.iter().enumerate() {
            let o = mtimes_off + i * 4;
            out[o..o + 4].copy_from_slice(&mt.to_le_bytes());
        }
        for (i, &sz) in self.sizes.iter().enumerate() {
            let o = sizes_off + i * 8;
            out[o..o + 8].copy_from_slice(&sz.to_le_bytes());
        }
        out[names_off..names_off + self.names.len()].copy_from_slice(&self.names);
        out
    }
}

#[inline]
fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

#[inline]
fn read_le_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn read_le_u64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Zero-allocation stack lowercase + `ё→е` folding for UTF-8 filenames (<=256 B fast path).
#[inline]
fn fold_name_into<'a>(raw: &str, stack: &'a mut [u8; 256], overflow: &'a mut String) -> &'a str {
    if raw.is_ascii() && raw.len() <= stack.len() {
        for (dst, &src) in stack.iter_mut().zip(raw.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        return std::str::from_utf8(&stack[..raw.len()]).unwrap_or("");
    }
    let mut pos = 0usize;
    let mut fits = true;
    let mut tmp = [0u8; 4];
    for ch in raw.chars() {
        for lc in ch.to_lowercase() {
            let c = if lc == 'ё' { 'е' } else { lc };
            let enc = c.encode_utf8(&mut tmp).as_bytes();
            if pos + enc.len() > stack.len() {
                fits = false;
                break;
            }
            stack[pos..pos + enc.len()].copy_from_slice(enc);
            pos += enc.len();
        }
        if !fits {
            break;
        }
    }
    if fits {
        return std::str::from_utf8(&stack[..pos]).unwrap_or("");
    }
    overflow.clear();
    for ch in raw.chars() {
        for lc in ch.to_lowercase() {
            overflow.push(if lc == 'ё' { 'е' } else { lc });
        }
    }
    overflow.as_str()
}

fn default_file_index_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("TaskbarFlow").join("file_index.bin")
    } else {
        std::env::temp_dir().join("taskbarflow_file_index.bin")
    }
}

#[derive(Clone)]
struct QueryCacheEntry {
    key: (String, SearchFilter, SearchSort, Option<char>, usize),
    at: Instant,
    results: Vec<SearchEntry>,
}

const INDEX_FRESH_MAX_AGE: Duration = Duration::from_secs(12 * 3600);
const INDEX_STARTUP_DEFER: Duration = Duration::from_secs(30);

struct ThreadBgPriorityGuard(bool);

impl ThreadBgPriorityGuard {
    fn enter() -> Self {
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }.is_ok();
        Self(ok)
    }
}

impl Drop for ThreadBgPriorityGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
    }
}

fn is_file_fresh(path: &Path, max_age: Duration) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() < INDEX_HEADER_BYTES as u64 {
        return false;
    }
    meta.modified()
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age < max_age)
}

/// Waits for a calm background window (no fullscreen game/app and not on battery) before disk crawl.
/// Normal light usage such as watching YouTube in a windowed browser is intentionally allowed.
fn wait_for_calm_crawl_window() {
    thread::sleep(INDEX_STARTUP_DEFER);
    for _ in 0..120 {
        if !crate::win32_api::is_on_battery() && !crate::win32_api::is_any_fullscreen_foreground() {
            return;
        }
        thread::sleep(Duration::from_secs(15));
    }
}

#[derive(Clone)]
pub struct SearchIndex {
    apps: Arc<RwLock<Vec<SearchEntry>>>,
    files: Arc<RwLock<Option<MmapFileIndex>>>,
    index_file_path: Arc<PathBuf>,
    tile_items: Arc<RwLock<Vec<StartTileItem>>>,
    layout_path: Arc<PathBuf>,
    recent_mru: Arc<RwLock<HashMap<String, (String, u64)>>>,
    frecency: Arc<RwLock<HashMap<String, FrecencyRecord>>>,
    frecency_path: Arc<PathBuf>,
    query_cache: Arc<Mutex<Option<QueryCacheEntry>>>,
    pending_layout_save: Arc<Mutex<Option<Vec<StartTileItem>>>>,
    layout_save_running: Arc<AtomicBool>,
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
    pub fn spawn_background(start_enabled: bool) -> Self {
        let frecency_path = default_frecency_path();
        let layout_path = default_start_layout_path();
        let apps_cache_path = default_apps_cache_path();
        let index_file_path = default_file_index_path();
        let initial_frecency = load_frecency_file(&frecency_path);
        let initial_layout = load_start_layout_file(&layout_path);
        let initial_apps = if start_enabled {
            load_apps_cache_file(&apps_cache_path)
        } else {
            Vec::new()
        };
        let has_saved_layout = initial_layout.is_some();
        let initial_mapped = if start_enabled {
            MmapFileIndex::map_file(&index_file_path)
        } else {
            None
        };
        let idx = Self {
            apps: Arc::new(RwLock::new(initial_apps)),
            files: Arc::new(RwLock::new(initial_mapped)),
            index_file_path: Arc::new(index_file_path),
            tile_items: Arc::new(RwLock::new(initial_layout.unwrap_or_default())),
            layout_path: Arc::new(layout_path),
            recent_mru: Arc::new(RwLock::new(HashMap::new())),
            frecency: Arc::new(RwLock::new(initial_frecency)),
            frecency_path: Arc::new(frecency_path),
            query_cache: Arc::new(Mutex::new(None)),
            pending_layout_save: Arc::new(Mutex::new(None)),
            layout_save_running: Arc::new(AtomicBool::new(false)),
        };
        if !start_enabled {
            return idx;
        }
        let apps_ref = Arc::clone(&idx.apps);
        let files_ref = Arc::clone(&idx.files);
        let index_dst = (*idx.index_file_path).clone();
        let tiles_ref = Arc::clone(&idx.tile_items);
        let layout_dst = (*idx.layout_path).clone();
        let mru_ref = Arc::clone(&idx.recent_mru);
        let cache_ref = Arc::clone(&idx.query_cache);
        thread::spawn(move || {
            let mut needs_retry_apps = false;
            {
                // Keep STA COM scoped strictly to fast shell metadata queries so long file crawls
                // never block OleMainThreadWnd broadcasts.
                let _com = ComStaGuard::enter();

                if !has_saved_layout {
                    let win_tiles: Vec<StartTileItem> = load_windows_pinned_tiles()
                        .into_iter()
                        .map(StartTileItem::App)
                        .collect();
                    if !win_tiles.is_empty() {
                        if let Ok(mut g) = tiles_ref.write()
                            && g.is_empty()
                        {
                            *g = win_tiles.clone();
                        }
                        save_start_layout_file(&layout_dst, &win_tiles);
                    }
                }

                let cached_len = apps_ref.read().map(|g| g.len()).unwrap_or(0);
                let apps = scan_all_apps();
                if should_accept_app_scan(cached_len, apps.len()) {
                    save_apps_cache_file(&apps_cache_path, &apps);
                    if let Ok(mut g) = apps_ref.write() {
                        *g = apps;
                    }
                    if let Ok(mut c) = cache_ref.lock() {
                        *c = None;
                    }
                } else {
                    needs_retry_apps = true;
                }

                let mru = load_windows_recent_mru();
                if !mru.is_empty()
                    && let Ok(mut g) = mru_ref.write()
                {
                    *g = mru;
                }
            }

            // Early logon can run before Shell/AppsFolder finishes initializing; retry once cleanly.
            if needs_retry_apps {
                thread::sleep(Duration::from_secs(6));
                let _com = ComStaGuard::enter();
                let cached_len = apps_ref.read().map(|g| g.len()).unwrap_or(0);
                let apps = scan_all_apps();
                if should_accept_app_scan(cached_len, apps.len()) {
                    save_apps_cache_file(&apps_cache_path, &apps);
                    if let Ok(mut g) = apps_ref.write() {
                        *g = apps;
                    }
                    if let Ok(mut c) = cache_ref.lock() {
                        *c = None;
                    }
                }
            }

            // Skip startup disk crawl when an existing on-disk index is still fresh (< 12h).
            if is_file_fresh(&index_dst, INDEX_FRESH_MAX_AGE) {
                return;
            }

            wait_for_calm_crawl_window();
            let _bg = ThreadBgPriorityGuard::enter();

            // Build fresh flat SoA binary index and atomically swap `file_index.bin`, then mmap read-only.
            let bytes = scan_fast_local_files(LOCAL_INDEX_MAX_ENTRIES).finish_bytes();
            if let Some(parent) = index_dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp_path = index_dst.with_extension("bin.tmp");
            let wrote_file = std::fs::write(&tmp_path, &bytes).is_ok();
            drop(bytes);

            if wrote_file
                && let Ok(mut g) = files_ref.write()
            {
                // Release active mapping handle before atomic replace; always re-map even on failure.
                *g = None;
                let replaced = crate::win32_api::atomic_replace_file(&tmp_path, &index_dst);
                if !replaced {
                    let _ = std::fs::remove_file(&tmp_path);
                }
                *g = MmapFileIndex::map_file(&index_dst);
            }
            if let Ok(mut c) = cache_ref.lock() {
                *c = None;
            }
        });
        idx
    }

    /// Unmaps `file_index.bin` and clears query cache when Start Menu has been idle,
    /// dropping file-index Working Set and Private Bytes to ~0 MB until next search.
    pub fn release_idle_memory(&self) {
        if let Ok(mut c) = self.query_cache.lock() {
            *c = None;
        }
        if let Ok(mut g) = self.files.write()
            && matches!(g.as_ref().map(|m| &m.backing), Some(MappedBacking::Mmap { .. }))
        {
            *g = None;
        }
    }

    fn ensure_mapped(&self) {
        if let Ok(g) = self.files.read()
            && g.is_some()
        {
            return;
        }
        if let Some(mapped) = MmapFileIndex::map_file(&self.index_file_path)
            && let Ok(mut g) = self.files.write()
            && g.is_none()
        {
            *g = Some(mapped);
        }
    }

    pub fn all_apps(&self) -> Vec<SearchEntry> {
        self.apps
            .read()
            .map(|g| g.iter().filter(|e| e.kind == EntryKind::App).cloned().collect())
            .unwrap_or_default()
    }

    pub fn tile_items(&self) -> Vec<StartTileItem> {
        self.tile_items.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn pinned_tiles(&self) -> Vec<PinnedTile> {
        let mut out = Vec::new();
        if let Ok(g) = self.tile_items.read() {
            for item in g.iter() {
                match item {
                    StartTileItem::App(t) => out.push(t.clone()),
                    StartTileItem::Folder { items, .. } => out.extend(items.iter().cloned()),
                }
            }
        }
        out
    }

    fn persist_layout_snapshot(&self, snapshot: Vec<StartTileItem>) {
        // Single serialized latest-wins queue so rapid tile drags never race out of order.
        if let Ok(mut slot) = self.pending_layout_save.lock() {
            *slot = Some(snapshot);
        }
        if self
            .layout_save_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let pending = Arc::clone(&self.pending_layout_save);
        let running = Arc::clone(&self.layout_save_running);
        let dst = (*self.layout_path).clone();
        thread::spawn(move || {
            loop {
                let next = pending.lock().ok().and_then(|mut s| s.take());
                match next {
                    Some(items) => save_start_layout_file(&dst, &items),
                    None => {
                        running.store(false, Ordering::Release);
                        // Re-check once after clearing flag to close the race window.
                        let has_more = pending.lock().ok().is_some_and(|s| s.is_some());
                        if !has_more
                            || running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
    }

    #[cfg(test)]
    pub fn is_pinned(&self, target: &str) -> bool {
        let needle = normalize_path_key(target);
        if needle.is_empty() {
            return false;
        }
        let Ok(g) = self.tile_items.read() else {
            return false;
        };
        g.iter().any(|item| match item {
            StartTileItem::App(t) => normalize_path_key(&t.target) == needle,
            StartTileItem::Folder { items, .. } => {
                items.iter().any(|t| normalize_path_key(&t.target) == needle)
            }
        })
    }

    pub fn pin_app(&self, tile: PinnedTile) -> bool {
        self.pin_app_at(tile, None, false, "Папка").0
    }

    /// Pins an app onto the Start Screen at an optional slot, optionally merging into a folder.
    /// Returns `(changed, opened_folder_id)`. Never creates duplicate pinned tiles.
    pub fn pin_app_at(
        &self,
        mut tile: PinnedTile,
        dst_idx: Option<usize>,
        merge_into_folder: bool,
        default_folder_name: &str,
    ) -> (bool, Option<String>) {
        let needle = normalize_path_key(&tile.target);
        if needle.is_empty() {
            return (false, None);
        }
        tile.name = clean_tile_display_name(&tile.name);

        let mut opened_folder: Option<String> = None;
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            let existing_root = g.iter().position(|item| match item {
                StartTileItem::App(t) => normalize_path_key(&t.target) == needle,
                StartTileItem::Folder { .. } => false,
            });
            let existing_in_folder = g.iter().any(|item| match item {
                StartTileItem::Folder { items, .. } => {
                    items.iter().any(|t| normalize_path_key(&t.target) == needle)
                }
                StartTileItem::App(_) => false,
            });

            if let Some(dst) = dst_idx
                && dst < g.len()
            {
                if existing_root == Some(dst) {
                    return (false, None);
                }
                if merge_into_folder {
                    let adj_dst = if let Some(prev) = existing_root {
                        g.remove(prev);
                        if prev < dst { dst - 1 } else { dst }
                    } else {
                        for item in g.iter_mut() {
                            if let StartTileItem::Folder { items, .. } = item {
                                items.retain(|t| normalize_path_key(&t.target) != needle);
                            }
                        }
                        dst
                    };
                    if adj_dst < g.len() {
                        let fid = match &mut g[adj_dst] {
                            StartTileItem::Folder { id, items, .. } => {
                                if !items.iter().any(|t| normalize_path_key(&t.target) == needle) {
                                    items.push(tile);
                                }
                                id.clone()
                            }
                            StartTileItem::App(dst_tile) => {
                                let dst_clone = dst_tile.clone();
                                let seq = NEXT_FOLDER_SEQ.fetch_add(1, Ordering::Relaxed);
                                let id = format!("folder_{}_{}", now_unix_secs(), seq);
                                g[adj_dst] = StartTileItem::Folder {
                                    id: id.clone(),
                                    name: default_folder_name.to_string(),
                                    items: vec![dst_clone, tile],
                                };
                                id
                            }
                        };
                        opened_folder = Some(fid);
                        Some(g.clone())
                    } else {
                        None
                    }
                } else if let Some(prev) = existing_root {
                    let item = g.remove(prev);
                    let pos = dst.min(g.len());
                    g.insert(pos, item);
                    Some(g.clone())
                } else if !existing_in_folder {
                    let pos = dst.min(g.len());
                    g.insert(pos, StartTileItem::App(tile));
                    Some(g.clone())
                } else {
                    None
                }
            } else if existing_root.is_none() && !existing_in_folder {
                g.push(StartTileItem::App(tile));
                Some(g.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            (true, opened_folder)
        } else {
            (false, None)
        }
    }

    pub fn unpin_app(&self, target: &str) -> bool {
        let needle = normalize_path_key(target);
        if needle.is_empty() {
            return false;
        }
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            let mut changed = false;
            g.retain(|item| match item {
                StartTileItem::App(t) => {
                    let keep = normalize_path_key(&t.target) != needle;
                    if !keep {
                        changed = true;
                    }
                    keep
                }
                StartTileItem::Folder { .. } => true,
            });
            for item in g.iter_mut() {
                if let StartTileItem::Folder { items, .. } = item {
                    let before = items.len();
                    items.retain(|t| normalize_path_key(&t.target) != needle);
                    if items.len() != before {
                        changed = true;
                    }
                }
            }
            changed.then(|| g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn create_folder(&self, name: String, mut initial_items: Vec<PinnedTile>) -> String {
        let seq = NEXT_FOLDER_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("folder_{}_{}", now_unix_secs(), seq);
        let clean_name = if name.trim().is_empty() {
            "Папка".to_string()
        } else {
            name.trim().to_string()
        };
        for item in &mut initial_items {
            item.name = clean_tile_display_name(&item.name);
        }
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            g.push(StartTileItem::Folder {
                id: id.clone(),
                name: clean_name,
                items: initial_items,
            });
            Some(g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
        }
        id
    }

    pub fn add_to_folder(&self, folder_id: &str, mut tile: PinnedTile) -> bool {
        let needle = normalize_path_key(&tile.target);
        if needle.is_empty() {
            return false;
        }
        tile.name = clean_tile_display_name(&tile.name);
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            g.retain(|item| match item {
                StartTileItem::App(t) => normalize_path_key(&t.target) != needle,
                StartTileItem::Folder { .. } => true,
            });
            let mut added = false;
            for item in g.iter_mut() {
                if let StartTileItem::Folder { id, items, .. } = item
                    && id == folder_id
                {
                    if !items.iter().any(|t| normalize_path_key(&t.target) == needle) {
                        items.push(tile.clone());
                    }
                    added = true;
                    break;
                }
            }
            added.then(|| g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    /// Dragging a top-level app tile onto another app creates a folder; onto a folder adds it there.
    pub fn merge_tiles_into_folder(
        &self,
        src_idx: usize,
        dst_idx: usize,
        default_name: &str,
    ) -> Option<String> {
        if src_idx == dst_idx {
            return None;
        }
        let (folder_id, snapshot) = {
            let mut g = self.tile_items.write().ok()?;
            if src_idx >= g.len() || dst_idx >= g.len() {
                return None;
            }
            let src_tile = match &g[src_idx] {
                StartTileItem::App(t) => t.clone(),
                StartTileItem::Folder { .. } => return None,
            };
            let src_key = normalize_path_key(&src_tile.target);
            let adj_dst = if src_idx < dst_idx { dst_idx - 1 } else { dst_idx };
            g.remove(src_idx);
            let fid = match &mut g[adj_dst] {
                StartTileItem::Folder { id, items, .. } => {
                    if !items.iter().any(|t| normalize_path_key(&t.target) == src_key) {
                        items.push(src_tile);
                    }
                    id.clone()
                }
                StartTileItem::App(dst_tile) => {
                    let dst_clone = dst_tile.clone();
                    let seq = NEXT_FOLDER_SEQ.fetch_add(1, Ordering::Relaxed);
                    let id = format!("folder_{}_{}", now_unix_secs(), seq);
                    let mut items = vec![dst_clone];
                    if !items.iter().any(|t| normalize_path_key(&t.target) == src_key) {
                        items.push(src_tile);
                    }
                    g[adj_dst] = StartTileItem::Folder {
                        id: id.clone(),
                        name: default_name.to_string(),
                        items,
                    };
                    id
                }
            };
            (fid, g.clone())
        };
        self.persist_layout_snapshot(snapshot);
        Some(folder_id)
    }

    pub fn remove_from_folder(&self, folder_id: &str, target: &str, move_to_root: bool) -> bool {
        let needle = normalize_path_key(target);
        if needle.is_empty() {
            return false;
        }
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            let mut removed_tile: Option<PinnedTile> = None;
            for item in g.iter_mut() {
                if let StartTileItem::Folder { id, items, .. } = item
                    && id == folder_id
                    && let Some(pos) = items
                        .iter()
                        .position(|t| normalize_path_key(&t.target) == needle)
                {
                    removed_tile = Some(items.remove(pos));
                    break;
                }
            }
            if let Some(tile) = removed_tile {
                if move_to_root {
                    g.push(StartTileItem::App(tile));
                }
                Some(g.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn rename_folder(&self, folder_id: &str, new_name: String) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            let mut changed = false;
            for item in g.iter_mut() {
                if let StartTileItem::Folder { id, name, .. } = item
                    && id == folder_id
                {
                    *name = trimmed.to_string();
                    changed = true;
                    break;
                }
            }
            changed.then(|| g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn ungroup_folder(&self, folder_id: &str) -> bool {
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            if let Some(pos) = g.iter().position(|item| {
                matches!(item, StartTileItem::Folder { id, .. } if id == folder_id)
            }) {
                if let StartTileItem::Folder { items, .. } = g.remove(pos) {
                    for (offset, t) in items.into_iter().enumerate() {
                        g.insert(pos + offset, StartTileItem::App(t));
                    }
                    Some(g.clone())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn delete_folder(&self, folder_id: &str) -> bool {
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            let before = g.len();
            g.retain(|item| !matches!(item, StartTileItem::Folder { id, .. } if id == folder_id));
            (g.len() != before).then(|| g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn reorder_tile(&self, from_idx: usize, to_idx: usize) -> bool {
        if from_idx == to_idx {
            return false;
        }
        let snapshot = if let Ok(mut g) = self.tile_items.write() {
            if from_idx >= g.len() || to_idx >= g.len() {
                return false;
            }
            let item = g.remove(from_idx);
            g.insert(to_idx, item);
            Some(g.clone())
        } else {
            None
        };
        if let Some(snap) = snapshot {
            self.persist_layout_snapshot(snap);
            true
        } else {
            false
        }
    }

    pub fn indexed_file_count(&self) -> usize {
        self.files
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(MmapFileIndex::len))
            .unwrap_or(0)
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
                    if let Some(entry) = entry_from_cached_path(real_path, rec.last_used_ts) {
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
                pairs.sort_by_key(|p| std::cmp::Reverse(p.2));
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
                    } else if let Some(entry) = entry_from_cached_path(&orig, ts) {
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

    /// Instant (<0.5ms) in-memory app/settings/control-panel search for zero-lag typing while the async worker runs.
    pub fn query_apps_fast(
        &self,
        raw_query: &str,
        filter: SearchFilter,
        drive_filter: Option<char>,
        limit: usize,
    ) -> Vec<SearchEntry> {
        let trimmed = raw_query.trim();
        let (effective_drive, effective_query) = extract_drive_prefix(trimmed, drive_filter);
        if limit == 0 {
            return Vec::new();
        }
        let allow_empty = matches!(filter, SearchFilter::Settings | SearchFilter::ControlPanel);
        if effective_query.is_empty() && !allow_empty {
            return Vec::new();
        }
        let q = normalize_search_text(effective_query);
        let alt_raw = swap_ru_en_layout(&q);
        let alt_norm = normalize_search_text(&alt_raw);
        let alt_opt = (alt_norm != q).then_some(alt_norm.as_str());
        let now_ts = now_unix_secs();
        let frec_guard = self.frecency.read().ok();
        let mut hits: Vec<(i32, SearchEntry)> = Vec::new();
        if let Ok(apps) = self.apps.read() {
            for e in apps.iter() {
                if !matches_kind_filter(e.kind, filter) {
                    continue;
                }
                if let Some(drv) = effective_drive
                    && e.kind == EntryKind::App
                    && !path_matches_drive(&e.path_norm, drv)
                {
                    continue;
                }
                if q.is_empty() {
                    hits.push((500, e.clone()));
                } else if let Some(s) = score_search_entry(e, &q, alt_opt, false) {
                    let bonus = frec_guard
                        .as_ref()
                        .and_then(|f| f.get(&e.path_norm))
                        .map(|r| compute_frecency_bonus(r, now_ts))
                        .unwrap_or(0);
                    let kind_boost = if matches!(e.kind, EntryKind::Settings | EntryKind::ControlPanel)
                        && s >= 600
                    {
                        560
                    } else {
                        400
                    };
                    hits.push((s + kind_boost + bonus, e.clone()));
                }
            }
        }
        sort_candidates(
            &mut hits,
            if q.is_empty() {
                SearchSort::Name
            } else {
                SearchSort::Relevance
            },
        );
        hits.truncate(limit);
        hits.into_iter().map(|(_, e)| e).collect()
    }

    /// Standalone native search engine supporting `SearchFilter`, `SearchSort`,
    /// compact mmap SoA index, `ё↔е`, Russian paths/spaces, wildcards, MRU, frecency,
    /// drive scoping (`d: query` / `e:\path`) and bounded live `FindFirstFileExW` fallback.
    pub fn query_filtered_on_drive(
        &self,
        raw_query: &str,
        filter: SearchFilter,
        sort: SearchSort,
        drive_filter: Option<char>,
        limit: usize,
    ) -> Vec<SearchEntry> {
        let trimmed = raw_query.trim();
        let (effective_drive, _) = extract_drive_prefix(trimmed, drive_filter);
        let allow_empty = matches!(
            filter,
            SearchFilter::Settings | SearchFilter::ControlPanel | SearchFilter::Registry
        );
        if (trimmed.is_empty() && effective_drive.is_none() && !allow_empty) || limit == 0 {
            return Vec::new();
        }

        let cache_key = (trimmed.to_string(), filter, sort, effective_drive, limit);
        if let Ok(guard) = self.query_cache.lock()
            && let Some(hit) = guard.as_ref()
            && hit.key == cache_key
            && hit.at.elapsed() < QUERY_CACHE_TTL
        {
            return hit.results.clone();
        }

        let results = self.query_uncached(trimmed, filter, sort, effective_drive, limit, true);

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
        drive_filter: Option<char>,
        limit: usize,
        allow_live_drive_scan: bool,
    ) -> Vec<SearchEntry> {
        let (effective_drive, effective_query) = extract_drive_prefix(trimmed, drive_filter);
        let q = normalize_search_text(effective_query);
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

        // 1. Always score Apps, Settings & Control Panel items (when filter permits).
        let allow_empty_sys = matches!(filter, SearchFilter::Settings | SearchFilter::ControlPanel);
        if (!q.is_empty() || allow_empty_sys)
            && matches!(
                filter,
                SearchFilter::All
                    | SearchFilter::Apps
                    | SearchFilter::Settings
                    | SearchFilter::ControlPanel
            )
            && let Ok(apps) = self.apps.read()
        {
            let suppress_boost = is_ext_or_wildcard || effective_query.contains(['\\', '/']);
            for e in apps.iter() {
                if !matches_kind_filter(e.kind, filter) {
                    continue;
                }
                if let Some(drv) = effective_drive
                    && e.kind == EntryKind::App
                    && !path_matches_drive(&e.path_norm, drv)
                {
                    continue;
                }
                if q.is_empty() {
                    if seen_paths.insert(e.path_norm.clone()) {
                        candidates.push((500 + bonus_for(&e.path_norm), e.clone()));
                    }
                } else if let Some(s) = score_search_entry(e, &q, alt_opt, false)
                    && seen_paths.insert(e.path_norm.clone())
                {
                    let kind_boost = if suppress_boost {
                        0
                    } else if matches!(e.kind, EntryKind::Settings | EntryKind::ControlPanel)
                        && s >= 600
                    {
                        560
                    } else {
                        400
                    };
                    let total = s + kind_boost + bonus_for(&e.path_norm);
                    candidates.push((total, e.clone()));
                }
            }
        }

        // 1.5. Live Windows Registry search (in Registry filter, or when query starts with HKLM\/HKCU\/HKEY_).
        if filter == SearchFilter::Registry
            || (filter == SearchFilter::All && is_registry_query(effective_query))
        {
            for (score, entry) in query_registry_live(effective_query, &q, limit) {
                if seen_paths.insert(entry.path_norm.clone()) {
                    candidates.push((score + bonus_for(&entry.path_norm), entry));
                }
            }
        }

        // 2. Files & Folders: standalone read-only mmap SoA index + live FindFirstFileExW on targeted drive.
        if matches!(
            filter,
            SearchFilter::All | SearchFilter::Folders | SearchFilter::Files
        ) {
            self.ensure_mapped();
            let drv_byte = effective_drive.map(|c| c.to_ascii_uppercase() as u8);
            let prefix_only = single_char && !is_ext_or_wildcard && !has_path_or_spaces;
            let needs_dir_path = has_path_or_spaces || (!prefix_only && q.chars().count() >= 3);
            let mut file_hits_count = 0usize;

            if let Ok(guard) = self.files.read()
                && let Some(files) = guard.as_ref()
            {
                let pool_cap = limit.max(200);
                let mut name_stack = [0u8; 256];
                let mut name_overflow = String::new();
                let mut cached_dir_id = NO_PARENT;
                let mut cached_dir_raw = String::new();
                let mut cached_dir_norm = String::new();

                if sort == SearchSort::Relevance {
                    let mut top: Vec<(i32, usize, usize)> = Vec::with_capacity(pool_cap + 1);
                    for idx in 0..files.len() {
                        let (parent_dir, name_off, name_len, flags, entry_drv) = files.hot_rec(idx);
                        let is_dir = (flags & 1) != 0;
                        let kind = if is_dir {
                            EntryKind::Folder
                        } else {
                            EntryKind::File
                        };
                        if !matches_kind_filter(kind, filter) {
                            continue;
                        }
                        if let Some(db) = drv_byte
                            && entry_drv != db
                        {
                            continue;
                        }
                        let score_opt = if q.is_empty() {
                            Some(300)
                        } else {
                            let raw_name = files.str_at(name_off, name_len);
                            let name_norm =
                                fold_name_into(raw_name, &mut name_stack, &mut name_overflow);
                            // Fast path: match name first without even walking parent_dir unless needed.
                            let dir_norm = if needs_dir_path {
                                if parent_dir != cached_dir_id {
                                    cached_dir_id = parent_dir;
                                    files.write_dir_path(parent_dir, &mut cached_dir_raw);
                                    cached_dir_norm = normalize_path_key(&cached_dir_raw);
                                }
                                cached_dir_norm.as_str()
                            } else {
                                ""
                            };
                            score_parts_with_alt(name_norm, dir_norm, "", &q, alt_opt, prefix_only)
                        };
                        if let Some(s) = score_opt {
                            let folder_bonus = if is_dir { 35 } else { 0 };
                            let cand = (s + folder_bonus, name_len as usize, idx);
                            insert_top_k(&mut top, cand, pool_cap);
                        }
                    }
                    for (base_score, _, idx) in top {
                        if let Some(entry) = files.materialize(idx)
                            && seen_paths.insert(entry.path_norm.clone())
                        {
                            let total = base_score + bonus_for(&entry.path_norm);
                            candidates.push((total, entry));
                            file_hits_count += 1;
                        }
                    }
                } else {
                    let mut matched: Vec<(i32, usize)> = Vec::new();
                    for idx in 0..files.len() {
                        let (parent_dir, name_off, name_len, flags, entry_drv) = files.hot_rec(idx);
                        let is_dir = (flags & 1) != 0;
                        let kind = if is_dir {
                            EntryKind::Folder
                        } else {
                            EntryKind::File
                        };
                        if !matches_kind_filter(kind, filter) {
                            continue;
                        }
                        if let Some(db) = drv_byte
                            && entry_drv != db
                        {
                            continue;
                        }
                        let score_opt = if q.is_empty() {
                            Some(300)
                        } else {
                            let raw_name = files.str_at(name_off, name_len);
                            let name_norm =
                                fold_name_into(raw_name, &mut name_stack, &mut name_overflow);
                            let dir_norm = if needs_dir_path {
                                if parent_dir != cached_dir_id {
                                    cached_dir_id = parent_dir;
                                    files.write_dir_path(parent_dir, &mut cached_dir_raw);
                                    cached_dir_norm = normalize_path_key(&cached_dir_raw);
                                }
                                cached_dir_norm.as_str()
                            } else {
                                ""
                            };
                            score_parts_with_alt(name_norm, dir_norm, "", &q, alt_opt, prefix_only)
                        };
                        if let Some(s) = score_opt {
                            matched.push((s, idx));
                            if matched.len() >= 4000 {
                                break;
                            }
                        }
                    }
                    for (base_score, idx) in matched {
                        if let Some(entry) = files.materialize(idx)
                            && seen_paths.insert(entry.path_norm.clone())
                        {
                            let total = base_score + bonus_for(&entry.path_norm);
                            candidates.push((total, entry));
                            file_hits_count += 1;
                        }
                    }
                }
            }

            // If user explicitly targeted a drive/subpath (e.g. removable USB or deep dir) and
            // compact index had few matches there, supplement with bounded live FindFirstFileExW scan.
            if allow_live_drive_scan
                && let Some(drv) = effective_drive
                && file_hits_count < 20
            {
                let live_hits = live_scan_drive_for_query(
                    drv,
                    effective_query,
                    &q,
                    alt_opt,
                    filter,
                    limit.max(80),
                );
                for (rank_idx, e) in live_hits.into_iter().enumerate() {
                    if !seen_paths.insert(e.path_norm.clone()) {
                        continue;
                    }
                    let base = if q.is_empty() {
                        480 - (rank_idx as i32).min(240)
                    } else {
                        score_search_entry(&e, &q, alt_opt, false)
                            .unwrap_or_else(|| 440 - (rank_idx as i32).min(240))
                    };
                    let folder_bonus = if e.kind == EntryKind::Folder { 35 } else { 0 };
                    candidates.push((base + folder_bonus + bonus_for(&e.path_norm), e));
                }
            }
        }

        sort_candidates(&mut candidates, sort);
        candidates.truncate(limit);
        candidates.into_iter().map(|(_, e)| e).collect()
    }
}

/// Extracts an inline drive prefix like `d: query`, `d:`, or `e:\path\file`, falling back to `explicit_drive`.
pub fn extract_drive_prefix(raw_query: &str, explicit_drive: Option<char>) -> (Option<char>, &str) {
    let trimmed = raw_query.trim();
    let b = trimmed.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let letter = (b[0] as char).to_ascii_uppercase();
        if b.len() == 2 {
            return (Some(letter), "");
        }
        if b[2].is_ascii_whitespace() {
            return (Some(letter), trimmed[2..].trim());
        }
        if b[2] == b'\\' || b[2] == b'/' {
            return (Some(letter), trimmed);
        }
    }
    (
        explicit_drive
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_uppercase()),
        trimmed,
    )
}

fn path_matches_drive(path_norm: &str, drive: char) -> bool {
    let b = path_norm.as_bytes();
    b.len() >= 3
        && b[0].to_ascii_uppercase() == drive.to_ascii_uppercase() as u8
        && b[1] == b':'
        && b[2] == b'\\'
}

/// Bounded live `FindFirstFileExW` BFS fallback for a single drive (e.g. FAT32/exFAT USB not yet in the local index).
fn live_scan_drive_for_query(
    drive: char,
    effective_query: &str,
    q_norm: &str,
    alt_opt: Option<&str>,
    filter: SearchFilter,
    limit: usize,
) -> Vec<SearchEntry> {
    let drv = drive.to_ascii_uppercase();
    let mut start_dir = format!("{drv}:\\");
    if effective_query.contains(['\\', '/']) {
        let candidate_raw = effective_query.replace('/', "\\");
        let first_tok = candidate_raw.split_whitespace().next().unwrap_or("");
        let p = Path::new(first_tok);
        if p.is_dir() {
            start_dir = first_tok.to_string();
        } else if let Some(parent) = p.parent()
            && parent.is_dir()
        {
            start_dir = parent.to_string_lossy().to_string();
        }
    }

    let deadline = Instant::now() + Duration::from_millis(120);
    let max_visited = 15_000usize;
    let mut visited = 0usize;
    let mut queue: VecDeque<(String, u32)> = VecDeque::new();
    queue.push_back((start_dir, 5));
    let mut out = Vec::with_capacity(limit.min(128));
    let single_char = q_norm.chars().count() == 1
        && !is_extension_or_wildcard_query(q_norm)
        && !q_norm.contains(['\\', '/']);

    while let Some((dir, depth)) = queue.pop_front() {
        if out.len() >= limit || visited >= max_visited || Instant::now() >= deadline || depth == 0
        {
            break;
        }
        let pattern = if dir.ends_with('\\') {
            format!("{dir}*")
        } else {
            format!("{dir}\\*")
        };
        let wide = HSTRING::from(&pattern);
        let mut data = WIN32_FIND_DATAW::default();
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
            continue;
        };

        loop {
            if out.len() >= limit || visited >= max_visited || Instant::now() >= deadline {
                break;
            }
            visited += 1;
            let name_len = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            if name_len > 0 {
                let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
                if name != "." && name != ".." {
                    let attrs = data.dwFileAttributes;
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        let lower = normalize_search_text(&name);
                        if !should_skip_name(&lower) {
                            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                            let full_path = if dir.ends_with('\\') {
                                format!("{dir}{name}")
                            } else {
                                format!("{dir}\\{name}")
                            };
                            if is_dir && depth > 1 {
                                queue.push_back((full_path.clone(), depth - 1));
                            }
                            let kind = if is_dir {
                                EntryKind::Folder
                            } else {
                                EntryKind::File
                            };
                            if matches_kind_filter(kind, filter) {
                                let modified_ts = filetime_pair_to_unix_secs(data.ftLastWriteTime);
                                let size_bytes = if is_dir {
                                    0
                                } else {
                                    ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
                                };
                                let path_norm = normalize_path_key(&full_path);
                                let entry = SearchEntry {
                                    name,
                                    name_lower: lower,
                                    path: full_path,
                                    path_norm,
                                    keywords_norm: String::new(),
                                    kind,
                                    modified_ts,
                                    size_bytes,
                                };
                                if q_norm.is_empty()
                                    || score_search_entry(&entry, q_norm, alt_opt, single_char)
                                        .is_some()
                                {
                                    out.push(entry);
                                }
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
    out
}

fn matches_kind_filter(kind: EntryKind, filter: SearchFilter) -> bool {
    match filter {
        SearchFilter::All => true,
        SearchFilter::Apps => kind == EntryKind::App,
        SearchFilter::Settings => kind == EntryKind::Settings,
        SearchFilter::ControlPanel => kind == EntryKind::ControlPanel,
        SearchFilter::Registry => kind == EntryKind::Registry,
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
    score_parts_with_alt(
        &entry.name_lower,
        &entry.path_norm,
        &entry.keywords_norm,
        q,
        alt,
        prefix_only,
    )
}

fn score_parts_with_alt(
    name_lower: &str,
    path_or_dir_norm: &str,
    keywords_norm: &str,
    q: &str,
    alt: Option<&str>,
    prefix_only: bool,
) -> Option<i32> {
    let s1 = score_parts_for_query(name_lower, path_or_dir_norm, keywords_norm, q, prefix_only);
    let s2 = alt
        .and_then(|a| {
            score_parts_for_query(name_lower, path_or_dir_norm, keywords_norm, a, prefix_only)
        })
        .map(|s| s - 15);
    match (s1, s2) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn score_parts_for_query(
    name_lower: &str,
    path_or_dir_norm: &str,
    keywords_norm: &str,
    q: &str,
    prefix_only: bool,
) -> Option<i32> {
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
        return score_extension(name_lower, ext);
    }

    // 2. Wildcard query (`*.png`, `*отчет*.docx`, `*.jp*g`)
    if q_ref.contains(['*', '?']) && !q_ref.contains(' ') && !q_ref.contains('\\') {
        if q_ref == "*.jpg" || q_ref == "*.jpeg" {
            return score_extension(name_lower, "jpg");
        }
        return wildcard_match(name_lower, q_ref).then_some(760);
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
                score_extension(name_lower, ext)
            } else if tok.contains(['*', '?']) {
                if wildcard_match(name_lower, tok) {
                    Some(680)
                } else if wildcard_match(path_or_dir_norm, tok) {
                    Some(520)
                } else {
                    None
                }
            } else if let Some(ns) = score_single(name_lower, tok, false) {
                Some(ns + 80)
            } else if !keywords_norm.is_empty()
                && let Some(ks) = score_keywords(keywords_norm, tok)
            {
                Some(ks + 40)
            } else if let Some(pos) = path_or_dir_norm.find(tok) {
                Some(460 - (pos.min(180) as i32))
            } else if tok.contains('\\') {
                let full_norm = if path_or_dir_norm.ends_with('\\') {
                    format!("{path_or_dir_norm}{name_lower}")
                } else {
                    format!("{path_or_dir_norm}\\{name_lower}")
                };
                full_norm.find(tok).map(|pos| 460 - (pos.min(180) as i32))
            } else {
                None
            };
            total_score += tok_score?;
        }
        return Some(total_score / (tokens.len().max(1) as i32));
    }

    // 4. Single-token query: name > keywords/aliases > path substring (for >= 3 chars)
    let mut best = score_single(name_lower, q_ref, prefix_only);
    if !keywords_norm.is_empty()
        && let Some(ks) = score_keywords(keywords_norm, q_ref)
    {
        best = Some(best.map_or(ks, |b| b.max(ks)));
    }
    if best.is_none()
        && !prefix_only
        && q_ref.chars().count() >= 3
        && let Some(pos) = path_or_dir_norm.find(q_ref)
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
    let builtins: &[(&str, String, &str, EntryKind, u8)] = &[
        // --- Windows Settings (`ms-settings:`) ---
        (
            "Параметры",
            "ms-settings:".to_string(),
            "settings|настройки|параметры|options|система|ms-settings",
            EntryKind::Settings,
            0,
        ),
        (
            "Питание и спящий режим",
            "ms-settings:powersleep".to_string(),
            "питание|электропитание|спящий режим|сон|отключение экрана|батарея|power|sleep|battery|powercfg",
            EntryKind::Settings,
            0,
        ),
        (
            "Дисплей",
            "ms-settings:display".to_string(),
            "дисплей|экран|монитор|разрешение|масштаб|герцовка|частота|яркость|hdr|display|screen|monitor|resolution",
            EntryKind::Settings,
            0,
        ),
        (
            "Звук (Параметры)",
            "ms-settings:sound".to_string(),
            "звук|аудио|микрофон|динамики|наушники|громкость|sound|audio|volume|microphone",
            EntryKind::Settings,
            0,
        ),
        (
            "Уведомления и действия",
            "ms-settings:notifications".to_string(),
            "уведомления|фокусировка|notifications|focus assist",
            EntryKind::Settings,
            0,
        ),
        (
            "Сеть и Интернет",
            "ms-settings:network-status".to_string(),
            "сеть|интернет|ethernet|network|internet|подключение",
            EntryKind::Settings,
            0,
        ),
        (
            "Wi-Fi",
            "ms-settings:network-wifi".to_string(),
            "wifi|wi-fi|вайфай|беспроводная сеть",
            EntryKind::Settings,
            0,
        ),
        (
            "VPN",
            "ms-settings:network-vpn".to_string(),
            "vpn|впн|туннель",
            EntryKind::Settings,
            0,
        ),
        (
            "Прокси-сервер",
            "ms-settings:network-proxy".to_string(),
            "прокси|proxy",
            EntryKind::Settings,
            0,
        ),
        (
            "Bluetooth и устройства",
            "ms-settings:bluetooth".to_string(),
            "bluetooth|блютуз|устройства|принтеры|devices",
            EntryKind::Settings,
            0,
        ),
        (
            "Параметры мыши",
            "ms-settings:mousetouchpad".to_string(),
            "мышь|курсор|колесико|сенсорная панель|mouse|touchpad",
            EntryKind::Settings,
            0,
        ),
        (
            "Персонализация",
            "ms-settings:personalization".to_string(),
            "персонализация|обои|фон|тема|personalization|wallpaper|theme",
            EntryKind::Settings,
            0,
        ),
        (
            "Цвета и тема",
            "ms-settings:colors".to_string(),
            "цвета|темная тема|светлая тема|акцент|colors|dark mode",
            EntryKind::Settings,
            0,
        ),
        (
            "Панель задач (Параметры)",
            "ms-settings:taskbar".to_string(),
            "панель задач|трей|taskbar",
            EntryKind::Settings,
            0,
        ),
        (
            "Приложения и возможности",
            "ms-settings:appsfeatures".to_string(),
            "приложения|удаление программ|установка программ|apps|uninstall",
            EntryKind::Settings,
            0,
        ),
        (
            "Автозагрузка",
            "ms-settings:startupapps".to_string(),
            "автозагрузка|автозапуск|startup",
            EntryKind::Settings,
            0,
        ),
        (
            "Приложения по умолчанию",
            "ms-settings:defaultapps".to_string(),
            "приложения по умолчанию|ассоциации|default apps",
            EntryKind::Settings,
            0,
        ),
        (
            "Учётные записи",
            "ms-settings:yourinfo".to_string(),
            "учетные записи|аккаунт|пользователь|пароль|вход|accounts|user",
            EntryKind::Settings,
            0,
        ),
        (
            "Время и язык",
            "ms-settings:dateandtime".to_string(),
            "время|дата|часовой пояс|язык|раскладка|date|time|language",
            EntryKind::Settings,
            0,
        ),
        (
            "Игровой режим",
            "ms-settings:gaming-gamemode".to_string(),
            "игры|игровой режим|game mode|gaming",
            EntryKind::Settings,
            0,
        ),
        (
            "Память устройства",
            "ms-settings:storagesense".to_string(),
            "память|хранилище|диск|очистка|storage",
            EntryKind::Settings,
            0,
        ),
        (
            "Конфиденциальность",
            "ms-settings:privacy".to_string(),
            "конфиденциальность|приватность|камера|микрофон|privacy",
            EntryKind::Settings,
            0,
        ),
        (
            "Центр обновления Windows",
            "ms-settings:windowsupdate".to_string(),
            "обновление|центр обновления|апдейт|windows update",
            EntryKind::Settings,
            0,
        ),
        (
            "Восстановление",
            "ms-settings:recovery".to_string(),
            "восстановление|сброс|recovery|reset|uefi|winre",
            EntryKind::Settings,
            0,
        ),
        (
            "Безопасность Windows",
            "ms-settings:windowsdefender".to_string(),
            "защитник|антивирус|безопасность|defender|security",
            EntryKind::Settings,
            0,
        ),
        (
            "О системе",
            "ms-settings:about".to_string(),
            "о системе|характеристики|процессор|озу|about|system info",
            EntryKind::Settings,
            0,
        ),
        // --- Control Panel & System MMC Snap-ins ---
        (
            "Панель управления",
            format!(r"{win_dir}\System32\control.exe"),
            "control|control panel|панель управления",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Изменение схемы управления питанием",
            "control.exe /name Microsoft.PowerOptions /page pagePlanSettings".to_string(),
            "питание|электропитание|схема управления питанием|схема питания|энергосбережение|быстрый запуск|power|power plan|powercfg|battery",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Электропитание",
            "control.exe powercfg.cpl".to_string(),
            "питание|электропитание|энергопитание|быстрый запуск|кнопка питания|power|powercfg|power options",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Программы и компоненты",
            "control.exe appwiz.cpl".to_string(),
            "программы и компоненты|удалить программу|установка и удаление|appwiz|uninstall",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Звук (Панель управления)",
            "control.exe mmsys.cpl".to_string(),
            "звук|устройства воспроизведения|микрофон|запись|mmsys|sound",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Сетевые подключения",
            "control.exe ncpa.cpl".to_string(),
            "сетевые подключения|адаптеры|ethernet|dns|ip|ncpa|network connections",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Центр управления сетями",
            "control.exe /name Microsoft.NetworkAndSharingCenter".to_string(),
            "сеть|центр управления сетями|общий доступ|network sharing",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Брандмауэр Защитника Windows",
            "control.exe firewall.cpl".to_string(),
            "брандмауэр|фаервол|порты|firewall",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Свойства системы",
            "control.exe sysdm.cpl".to_string(),
            "свойства системы|переменные среды|быстродействие|файл подкачки|sysdm|environment",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Диспетчер устройств",
            "devmgmt.msc".to_string(),
            "диспетчер устройств|драйверы|оборудование|devmgmt|device manager",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Управление дисками",
            "diskmgmt.msc".to_string(),
            "управление дисками|разделы|тома|диски|diskmgmt|disk management",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Службы",
            "services.msc".to_string(),
            "службы|сервисы|services",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Планировщик заданий",
            "taskschd.msc".to_string(),
            "планировщик заданий|задачи|taskschd|task scheduler",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Просмотр событий",
            "eventvwr.msc".to_string(),
            "просмотр событий|журнал событий|логи|eventvwr|event viewer",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Редактор локальной групповой политики",
            "gpedit.msc".to_string(),
            "групповая политика|политики|gpedit|group policy",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Учётные записи пользователей",
            "control.exe nusrmgr.cpl".to_string(),
            "учетные записи|пользователи|nusrmgr|user accounts",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Диспетчер учётных данных",
            "control.exe /name Microsoft.CredentialManager".to_string(),
            "учетные данные|пароли|credential manager",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Свойства мыши",
            "control.exe main.cpl".to_string(),
            "мышь|курсор|указатель|main.cpl|mouse",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Дата и время",
            "control.exe timedate.cpl".to_string(),
            "дата и время|часы|timedate",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Региональные стандарты",
            "control.exe intl.cpl".to_string(),
            "регион|формат|язык|intl",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Свойства браузера",
            "control.exe inetcpl.cpl".to_string(),
            "свойства браузера|свойства обозревателя|прокси|inetcpl",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Устройства и принтеры",
            "control.exe printers".to_string(),
            "устройства и принтеры|принтеры|printers",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Шрифты",
            "control.exe fonts".to_string(),
            "шрифты|fonts",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Очистка диска",
            "cleanmgr.exe".to_string(),
            "очистка диска|cleanmgr|disk cleanup",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Сведения о системе",
            "msinfo32.exe".to_string(),
            "сведения о системе|msinfo32|system information",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Монитор ресурсов",
            "resmon.exe".to_string(),
            "монитор ресурсов|resmon|resource monitor",
            EntryKind::ControlPanel,
            0,
        ),
        (
            "Конфигурация системы",
            "msconfig.exe".to_string(),
            "конфигурация системы|msconfig|загрузка",
            EntryKind::ControlPanel,
            0,
        ),
        // --- Core Windows Apps ---
        (
            "Диспетчер задач",
            format!(r"{win_dir}\System32\Taskmgr.exe"),
            "taskmgr|task manager|диспетчер задач|процессы",
            EntryKind::App,
            3,
        ),
        (
            "Блокнот",
            format!(r"{win_dir}\System32\notepad.exe"),
            "notepad|блокнот|текстовый редактор",
            EntryKind::App,
            3,
        ),
        (
            "Калькулятор",
            format!(r"{win_dir}\System32\calc.exe"),
            "calc|calculator|калькулятор",
            EntryKind::App,
            3,
        ),
        (
            "Paint",
            format!(r"{win_dir}\System32\mspaint.exe"),
            "mspaint|paint|пейнт|рисование",
            EntryKind::App,
            3,
        ),
        (
            "Ножницы",
            format!(r"{win_dir}\System32\SnippingTool.exe"),
            "snipping|snippingtool|ножницы|скриншот|снимок экрана",
            EntryKind::App,
            3,
        ),
        (
            "Командная строка",
            format!(r"{win_dir}\System32\cmd.exe"),
            "cmd|command prompt|командная строка|консоль|терминал",
            EntryKind::App,
            3,
        ),
        (
            "Windows PowerShell",
            format!(r"{win_dir}\System32\WindowsPowerShell\v1.0\powershell.exe"),
            "powershell|ps|павершелл|терминал",
            EntryKind::App,
            3,
        ),
        (
            "Проводник",
            format!(r"{win_dir}\explorer.exe"),
            "explorer|file explorer|проводник|файлы",
            EntryKind::App,
            3,
        ),
        (
            "Редактор реестра",
            format!(r"{win_dir}\regedit.exe"),
            "regedit|registry|реестр|редактор реестра",
            EntryKind::App,
            3,
        ),
    ];

    for (name, path, kw, kind, prio) in builtins {
        let valid = *kind != EntryKind::App
            || path.starts_with("ms-settings:")
            || Path::new(path).exists();
        if valid {
            out.push((
                *prio,
                SearchEntry::new((*name).to_string(), path.clone(), kw, *kind, 0, 0),
            ));
        }
    }
}

// ============================================================================
// Bounded Live Windows Registry Search + Direct Jump in regedit.exe
// ============================================================================

struct RegKeyGuard(windows::Win32::System::Registry::HKEY);
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Registry::RegCloseKey(self.0);
            }
        }
    }
}

fn is_registry_query(raw: &str) -> bool {
    let up = raw.trim().to_ascii_uppercase();
    up.starts_with("HKLM\\")
        || up.starts_with("HKCU\\")
        || up.starts_with("HKCR\\")
        || up.starts_with("HKU\\")
        || up.starts_with("HKCC\\")
        || up.starts_with("HKEY_")
        || matches!(up.as_str(), "HKLM" | "HKCU" | "HKCR" | "HKU" | "HKCC")
}

fn parse_registry_path(raw: &str) -> Option<(windows::Win32::System::Registry::HKEY, &'static str, &'static str, String)> {
    use windows::Win32::System::Registry::{
        HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS,
    };
    let s = raw.trim().trim_start_matches("reg:").trim().replace('/', "\\");
    let stripped = s
        .strip_prefix("Компьютер\\")
        .or_else(|| s.strip_prefix("Computer\\"))
        .unwrap_or(&s);
    let (head, rest) = match stripped.split_once('\\') {
        Some((h, r)) => (h, r.trim_matches('\\').to_string()),
        None => (stripped, String::new()),
    };
    let (root, short_name, full_name) = match head.to_ascii_uppercase().as_str() {
        "HKLM" | "HKEY_LOCAL_MACHINE" => (HKEY_LOCAL_MACHINE, "HKLM", "HKEY_LOCAL_MACHINE"),
        "HKCU" | "HKEY_CURRENT_USER" => (HKEY_CURRENT_USER, "HKCU", "HKEY_CURRENT_USER"),
        "HKCR" | "HKEY_CLASSES_ROOT" => (HKEY_CLASSES_ROOT, "HKCR", "HKEY_CLASSES_ROOT"),
        "HKU" | "HKEY_USERS" => (HKEY_USERS, "HKU", "HKEY_USERS"),
        "HKCC" | "HKEY_CURRENT_CONFIG" => (HKEY_CURRENT_CONFIG, "HKCC", "HKEY_CURRENT_CONFIG"),
        _ => return None,
    };
    Some((root, short_name, full_name, rest))
}

fn reg_open_read(
    root: windows::Win32::System::Registry::HKEY,
    subpath: &str,
) -> Option<RegKeyGuard> {
    use windows::Win32::System::Registry::{HKEY, KEY_READ, RegOpenKeyExW};
    let wide: Vec<u16> = subpath.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey = HKEY::default();
    let res = unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), Some(0), KEY_READ, &mut hkey) };
    res.is_ok().then_some(RegKeyGuard(hkey))
}

fn reg_enum_subkeys(key: &RegKeyGuard, max_count: usize) -> Vec<String> {
    use windows::Win32::System::Registry::RegEnumKeyExW;
    use windows::core::PWSTR;
    let mut out = Vec::new();
    let mut buf = [0u16; 260];
    for idx in 0..max_count as u32 {
        let mut len = buf.len() as u32;
        let res = unsafe {
            RegEnumKeyExW(
                key.0,
                idx,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if res.is_err() {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

fn query_registry_live(raw_query: &str, q_norm: &str, limit: usize) -> Vec<(i32, SearchEntry)> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let mut out: Vec<(i32, SearchEntry)> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(120);

    // Quick popular branches when query is empty in Registry filter.
    const QUICK_BRANCHES: &[(&str, &str, &str)] = &[
        (
            "Автозагрузка (Текущий пользователь)",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "run|автозагрузка|startup|hkcu",
        ),
        (
            "Автозагрузка (Система)",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            "run|автозагрузка|startup|hklm",
        ),
        (
            "Проводник (Explorer)",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer",
            "explorer|проводник|панель задач|taskbar",
        ),
        (
            "Электропитание (Power / Fast Startup)",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Power",
            "power|питание|hiberboot|быстрый запуск",
        ),
        (
            "Службы Windows (Services)",
            r"HKLM\SYSTEM\CurrentControlSet\Services",
            "services|службы|драйверы",
        ),
        (
            "Установленные программы (Uninstall)",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            "uninstall|программы|удаление",
        ),
        (
            "Групповые политики (Policies)",
            r"HKLM\SOFTWARE\Policies",
            "policies|политики|gpedit",
        ),
        (
            "Темы и персонализация",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "themes|personalize|тема|dark mode",
        ),
        (
            "Прокси и сеть (Internet Settings)",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
            "proxy|прокси|internet|сеть",
        ),
        (
            "Окружение системы (Environment)",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            "environment|path|переменные среды",
        ),
    ];

    if q_norm.is_empty() {
        for (i, (label, path, kw)) in QUICK_BRANCHES.iter().enumerate() {
            out.push((
                900 - (i as i32) * 10,
                SearchEntry::new((*label).to_string(), (*path).to_string(), kw, EntryKind::Registry, 0, 0),
            ));
        }
        return out;
    }

    // 1. Direct registry path browsing (`HKLM\SYSTEM\...` / `HKCU\Software\...`)
    if let Some((root, short_root, _, sub)) = parse_registry_path(raw_query) {
        if let Some(key) = reg_open_read(root, &sub) {
            let full = if sub.is_empty() {
                short_root.to_string()
            } else {
                format!(r"{short_root}\{sub}")
            };
            let title = sub.rsplit('\\').next().filter(|s| !s.is_empty()).unwrap_or(short_root);
            out.push((
                1500,
                SearchEntry::new(title.to_string(), full.clone(), "", EntryKind::Registry, 0, 0),
            ));
            for child in reg_enum_subkeys(&key, limit.min(60)) {
                let child_path = format!(r"{full}\{child}");
                out.push((
                    1350,
                    SearchEntry::new(child, child_path, "", EntryKind::Registry, 0, 0),
                ));
            }
            return out;
        }
        // Partial last segment: open parent key and filter subkeys by prefix/substring.
        let (parent_sub, tail) = match sub.rsplit_once('\\') {
            Some((p, t)) => (p, t),
            None => ("", sub.as_str()),
        };
        if let Some(parent_key) = reg_open_read(root, parent_sub) {
            let tail_norm = normalize_search_text(tail);
            for child in reg_enum_subkeys(&parent_key, 250) {
                if out.len() >= limit || Instant::now() >= deadline {
                    break;
                }
                let child_norm = normalize_search_text(&child);
                if let Some(s) = score_single(&child_norm, &tail_norm, false) {
                    let child_path = if parent_sub.is_empty() {
                        format!(r"{short_root}\{child}")
                    } else {
                        format!(r"{short_root}\{parent_sub}\{child}")
                    };
                    out.push((
                        s + 500,
                        SearchEntry::new(child, child_path, "", EntryKind::Registry, 0, 0),
                    ));
                }
            }
        }
        return out;
    }

    // 2. Keyword search in Registry filter: quick branches + bounded BFS over high-value hives.
    let mut seen: HashSet<String> = HashSet::new();
    for (label, path, kw) in QUICK_BRANCHES {
        let entry = SearchEntry::new((*label).to_string(), (*path).to_string(), kw, EntryKind::Registry, 0, 0);
        if let Some(s) = score_search_entry(&entry, q_norm, None, false)
            && seen.insert(entry.path_norm.clone())
        {
            out.push((s + 450, entry));
        }
    }

    let roots: &[(windows::Win32::System::Registry::HKEY, &str, &str, u8)] = &[
        (HKEY_CURRENT_USER, "HKCU", r"Software\Microsoft\Windows\CurrentVersion", 2),
        (HKEY_LOCAL_MACHINE, "HKLM", r"SOFTWARE\Microsoft\Windows\CurrentVersion", 2),
        (HKEY_LOCAL_MACHINE, "HKLM", r"SYSTEM\CurrentControlSet\Control", 2),
        (HKEY_LOCAL_MACHINE, "HKLM", r"SYSTEM\CurrentControlSet\Services", 1),
        (HKEY_CURRENT_USER, "HKCU", "Software", 2),
        (HKEY_LOCAL_MACHINE, "HKLM", r"SOFTWARE\Policies", 2),
    ];

    let mut queue: VecDeque<(windows::Win32::System::Registry::HKEY, &'static str, String, u8)> =
        VecDeque::new();
    for &(rk, short_root, base, depth) in roots {
        queue.push_back((rk, short_root, base.to_string(), depth));
    }

    while let Some((rk, short_root, sub, depth)) = queue.pop_front() {
        if Instant::now() >= deadline || out.len() >= limit.min(80) {
            break;
        }
        let Some(guard) = reg_open_read(rk, &sub) else {
            continue;
        };
        for child in reg_enum_subkeys(&guard, 220) {
            if Instant::now() >= deadline || out.len() >= limit.min(80) {
                break;
            }
            let child_sub = if sub.is_empty() {
                child.clone()
            } else {
                format!(r"{sub}\{child}")
            };
            let child_norm = normalize_search_text(&child);
            if let Some(s) = score_single(&child_norm, q_norm, false) {
                let full_path = format!(r"{short_root}\{child_sub}");
                let entry = SearchEntry::new(child, full_path, "", EntryKind::Registry, 0, 0);
                if seen.insert(entry.path_norm.clone()) {
                    out.push((s + 300, entry));
                }
            }
            if depth > 1 {
                queue.push_back((rk, short_root, child_sub, depth - 1));
            }
        }
    }
    out
}

fn open_registry_key_in_regedit(raw_key: &str) {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, REG_VALUE_TYPE,
        RegCreateKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    let Some((_, _, full_root, sub)) = parse_registry_path(raw_key) else {
        shell_execute_detached("regedit.exe", None, None, None);
        return;
    };
    let regedit_key: Vec<u16> =
        "Software\\Microsoft\\Windows\\CurrentVersion\\Applets\\Regedit\0"
            .encode_utf16()
            .collect();
    let val_name: Vec<u16> = "LastKey\0".encode_utf16().collect();

    let mut hkey = HKEY::default();
    let opened = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(regedit_key.as_ptr()),
            Some(0),
            None,
            windows::Win32::System::Registry::REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if opened.is_ok() {
        let _guard = RegKeyGuard(hkey);
        // Preserve existing root label ("Компьютер" on RU Windows, "Computer" on EN Windows).
        let mut buf = [0u16; 260];
        let mut bytes = (buf.len() * 2) as u32;
        let mut rtype = REG_VALUE_TYPE(0);
        let prefix = if unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                None,
                Some(&mut rtype),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut bytes),
            )
            .is_ok()
        } {
            let cur = String::from_utf16_lossy(&buf[..(bytes as usize / 2)]);
            cur.split('\\')
                .next()
                .filter(|p| !p.is_empty() && !p.starts_with("HKEY_"))
                .unwrap_or("Computer")
                .to_string()
        } else {
            "Computer".to_string()
        };
        let last_key = if sub.is_empty() {
            format!(r"{prefix}\{full_root}")
        } else {
            format!(r"{prefix}\{full_root}\{sub}")
        };
        let wide: Vec<u16> = last_key.encode_utf16().chain(std::iter::once(0)).collect();
        let data = unsafe {
            std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2)
        };
        let _ = unsafe {
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), Some(0), REG_SZ, Some(data))
        };
    }
    let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let regedit = format!(r"{win_dir}\regedit.exe");
    shell_execute_detached(&regedit, Some("-m"), None, None);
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
            let name = clean_tile_display_name(
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("App")
                    .trim_end_matches(" — ярлык")
                    .trim_end_matches(" - Shortcut"),
            );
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

/// Fast priority-BFS local file indexer into a flat SoA `parent_id` binary index.
/// Phase 1 indexes USERPROFILE user directories (depth 7);
/// Phase 2 sweeps all mounted non-system drives breadth-first up to `max_entries`.
fn scan_fast_local_files(max_entries: usize) -> IndexBuilder {
    let mut out = IndexBuilder::default();

    // Phase 1: Complete user profile folders first so Desktop/Downloads/Documents are never starved.
    let mut user_queue: VecDeque<(String, u32, u32)> = VecDeque::new();
    if let Ok(up) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(up);
        for sub in ["Desktop", "Downloads", "Documents", "Pictures", "Videos", "Music"] {
            let p = base.join(sub);
            if p.exists() {
                let s = p.to_string_lossy().to_string();
                let dir_id = out.intern_dir_path(&s);
                user_queue.push_back((s, dir_id, 7));
            }
        }
    }
    bfs_scan_queue(&mut user_queue, max_entries, &mut out);

    // Phase 2: Breadth-first across local fixed non-system drives only (never spin up USB/SMB drives).
    let mut drive_queue: VecDeque<(String, u32, u32)> = VecDeque::new();
    for drv in list_available_drives() {
        if drv.letter == 'C' || drv.removable {
            continue;
        }
        let root = format!("{}:\\", drv.letter);
        let root_w = HSTRING::from(&root);
        let kind = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
        if kind != DRIVE_FIXED_TYPE {
            continue;
        }
        let dir_id = out.intern_dir_path(&root);
        drive_queue.push_back((root, dir_id, 6));
    }
    bfs_scan_queue(&mut drive_queue, max_entries, &mut out);
    out
}

fn bfs_scan_queue(
    queue: &mut VecDeque<(String, u32, u32)>,
    max_entries: usize,
    out: &mut IndexBuilder,
) {
    while let Some((dir, dir_id, depth)) = queue.pop_front() {
        if out.len() >= max_entries || depth == 0 {
            break;
        }
        scan_dir_win32(&dir, dir_id, depth, max_entries, queue, out);
    }
}

fn scan_dir_win32(
    dir: &str,
    dir_id: u32,
    depth: u32,
    max_entries: usize,
    queue: &mut VecDeque<(String, u32, u32)>,
    out: &mut IndexBuilder,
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

    let drive_upper = dir
        .as_bytes()
        .first()
        .copied()
        .filter(|b| b.is_ascii_alphabetic())
        .map(|b| b.to_ascii_uppercase())
        .unwrap_or(0);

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
                        let modified_ts = filetime_pair_to_unix_secs(data.ftLastWriteTime);
                        let size_bytes = if is_dir {
                            0
                        } else {
                            ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
                        };
                        out.push_entry(
                            dir_id,
                            drive_upper,
                            &name,
                            is_dir,
                            modified_ts,
                            size_bytes,
                        );
                        if is_dir && depth > 1 {
                            let child_dir_id = out.push_dir_segment(dir_id, &name, drive_upper);
                            let full_path = if dir.ends_with('\\') {
                                format!("{dir}{name}")
                            } else {
                                format!("{dir}\\{name}")
                            };
                            queue.push_back((full_path, child_dir_id, depth - 1));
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

/// Builds a `SearchEntry` directly from a cached path string with zero disk I/O
/// (avoids stalling the UI thread on sleeping HDDs or disconnected shares).
fn entry_from_cached_path(path: &str, mtime: u64) -> Option<SearchEntry> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| trimmed.to_string());
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = if trimmed.starts_with("shell:") || trimmed.starts_with("ms-settings:") {
        EntryKind::App
    } else if trimmed.ends_with('\\') || trimmed.ends_with('/') || ext.is_empty() {
        EntryKind::Folder
    } else if matches!(ext.as_str(), "lnk" | "exe" | "url" | "appref-ms" | "msc" | "cpl") {
        EntryKind::App
    } else {
        EntryKind::File
    };
    Some(SearchEntry::new(
        name,
        trimmed.to_string(),
        "",
        kind,
        mtime,
        0,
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
            out.push(SearchEntry::new(
                label.to_string(),
                p.to_string_lossy().to_string(),
                sub,
                EntryKind::Folder,
                0,
                0,
            ));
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
    // Dynamic drives via Win32 bitmask (zero synchronous disk stat / Path::exists).
    for drv in list_available_drives() {
        let root = format!("{}:\\", drv.letter);
        let label = if ru {
            if drv.removable {
                format!("Съёмный диск ({}:)", drv.letter)
            } else {
                format!("Диск ({}:)", drv.letter)
            }
        } else if drv.removable {
            format!("Removable ({}:)", drv.letter)
        } else {
            format!("Local Disk ({}:)", drv.letter)
        };
        out.push(SearchEntry::new(label, root, "", EntryKind::Folder, 0, 0));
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
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedAppEntry {
    name: String,
    path: String,
    keywords: String,
}

fn default_apps_cache_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local)
            .join("TaskbarFlow")
            .join("apps_cache.json")
    } else {
        std::env::temp_dir().join("taskbarflow_apps_cache.json")
    }
}

/// Guards against early-boot Shell/AppsFolder scans overwriting a healthy on-disk cache
/// with an empty or stub-only list before Windows finishes starting Shell services.
fn should_accept_app_scan(cached_len: usize, fresh_len: usize) -> bool {
    if fresh_len == 0 {
        return false;
    }
    if cached_len >= 25 && fresh_len * 3 < cached_len {
        return false;
    }
    true
}

fn load_apps_cache_file(path: &Path) -> Vec<SearchEntry> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(entries): Result<Vec<CachedAppEntry>, _> = serde_json::from_str(&raw) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|e| !e.name.trim().is_empty() && !e.path.trim().is_empty())
        .map(|e| SearchEntry::new(e.name, e.path, &e.keywords, EntryKind::App, 0, 0))
        .collect()
}

fn save_apps_cache_file(path: &Path, apps: &[SearchEntry]) {
    if apps.is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let slim: Vec<CachedAppEntry> = apps
        .iter()
        .filter(|e| e.kind == EntryKind::App)
        .map(|e| CachedAppEntry {
            name: e.name.clone(),
            path: e.path.clone(),
            keywords: e.keywords_norm.clone(),
        })
        .collect();
    if let Ok(json) = serde_json::to_string(&slim) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok()
            && !crate::win32_api::atomic_replace_file(&tmp, path)
        {
            let _ = std::fs::write(path, &json);
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn default_start_layout_path() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local)
            .join("TaskbarFlow")
            .join("start_layout.json")
    } else {
        std::env::temp_dir().join("taskbarflow_start_layout.json")
    }
}

fn load_start_layout_file(path: &Path) -> Option<Vec<StartTileItem>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut items: Vec<StartTileItem> = serde_json::from_str(&raw).ok()?;
    let mut cleaned = false;
    for item in &mut items {
        match item {
            StartTileItem::App(tile) => {
                let next = clean_tile_display_name(&tile.name);
                if next != tile.name {
                    tile.name = next;
                    cleaned = true;
                }
            }
            StartTileItem::Folder { items: sub, .. } => {
                for tile in sub.iter_mut() {
                    let next = clean_tile_display_name(&tile.name);
                    if next != tile.name {
                        tile.name = next;
                        cleaned = true;
                    }
                }
            }
        }
    }
    if cleaned {
        save_start_layout_file(path, &items);
    }
    Some(items)
}

fn save_start_layout_file(path: &Path, items: &[StartTileItem]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(items) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok()
            && !crate::win32_api::atomic_replace_file(&tmp, path)
        {
            let _ = std::fs::write(path, &json);
            let _ = std::fs::remove_file(&tmp);
        }
    }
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
    ranked.sort_by_key(|r| std::cmp::Reverse(r.1));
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

/// Safely opens a file, folder, URI (`ms-settings:`), or UWP app (`shell:AppsFolder\<AUMID>`)
/// asynchronously on a background worker thread and delegates execution to `explorer.exe` via COM
/// `IShellDispatch2::ShellExecute` so Start Menu closes in 0ms and Task Manager NEVER groups
/// launched apps under `TaskbarFlow.exe`.
pub fn launch_shell_target(target: &str, is_uri: bool) {
    launch_shell_target_with_args(target, None, None, is_uri, None);
}

/// Async detached shell launcher supporting explicit arguments, working directory, and verb (`"open"` / `"runas"`).
pub fn launch_shell_target_with_args(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    is_uri: bool,
    verb: Option<&str>,
) {
    let trimmed = target.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    let args_owned = args.map(str::to_string);
    let dir_owned = working_dir.map(str::to_string);
    let verb_owned = verb.map(str::to_string);

    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    let _ = thread::Builder::new()
        .name("tf-launch".to_string())
        .spawn(move || {
            let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
            unsafe {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
            }
            launch_shell_target_sync(
                &trimmed,
                args_owned.as_deref(),
                dir_owned.as_deref(),
                is_uri,
                verb_owned.as_deref(),
            );
            if com_ok {
                unsafe {
                    CoUninitialize();
                }
            }
        });
}

/// Resolves a native icon source file for Control Panel / MMC / System32 entries
/// (e.g. `powercfg.cpl` for Power Options so the green battery+plug icon is rendered).
pub fn control_panel_icon_source(path: &str) -> String {
    let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    control_panel_icon_source_with_windir(path, &win_dir)
}

fn control_panel_icon_source_with_windir(path: &str, win_dir: &str) -> String {
    let trimmed = path.trim();
    let lower = trimmed.to_ascii_lowercase();

    for token in trimmed.split_whitespace() {
        let clean = token
            .split(',')
            .next()
            .unwrap_or(token)
            .trim_matches(|c| c == '"' || c == ';');
        let clean_low = clean.to_ascii_lowercase();
        if clean_low.ends_with(".cpl") {
            if clean.contains(['\\', '/']) {
                return clean.to_string();
            }
            return format!(r"{win_dir}\System32\{clean}");
        }
    }

    if lower.contains("microsoft.poweroptions") {
        return format!(r"{win_dir}\System32\powercfg.cpl");
    }
    if lower.contains("microsoft.networkandsharingcenter") {
        return format!(r"{win_dir}\System32\ncpa.cpl");
    }
    if lower.contains("microsoft.credentialmanager") {
        return format!(r"{win_dir}\System32\credwiz.exe");
    }
    if lower.starts_with("control.exe ") {
        return format!(r"{win_dir}\System32\control.exe");
    }
    if !trimmed.contains(['\\', '/'])
        && (lower.ends_with(".msc") || lower.ends_with(".cpl") || lower.ends_with(".exe"))
    {
        return format!(r"{win_dir}\System32\{trimmed}");
    }
    trimmed.to_string()
}

fn read_active_power_scheme_guid() -> Option<String> {
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, REG_SZ, REG_VALUE_TYPE, RegQueryValueExW,
    };
    let guard = reg_open_read(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Power\User\PowerSchemes",
    )?;
    let val_name: Vec<u16> = "ActivePowerScheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut buf = [0u16; 128];
    let mut bytes = (buf.len() * 2) as u32;
    let res = unsafe {
        RegQueryValueExW(
            guard.0,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut bytes),
        )
    };
    if res.is_err() || reg_type != REG_SZ || bytes < 2 {
        return None;
    }
    let wchar_len = (bytes as usize / 2).min(buf.len());
    let guid = String::from_utf16_lossy(&buf[..wchar_len])
        .trim_matches(|c| c == '\0' || c == ' ')
        .to_string();
    (!guid.is_empty()).then_some(guid)
}

fn resolve_control_panel_args(rest: &str) -> String {
    let trimmed = rest.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("/name microsoft.poweroptions /page pageplansettings")
        && !trimmed.contains(',')
        && let Some(guid) = read_active_power_scheme_guid()
    {
        return format!("{trimmed},,{guid}");
    }
    trimmed.to_string()
}

fn launch_shell_target_sync(
    trimmed: &str,
    args: Option<&str>,
    explicit_dir: Option<&str>,
    is_uri: bool,
    verb: Option<&str>,
) {
    let lower = trimmed.to_ascii_lowercase();

    // 0. Registry key jump (`HKLM\...`, `HKCU\...`, `HKEY_...`)
    if args.is_none() && parse_registry_path(trimmed).is_some() {
        open_registry_key_in_regedit(trimmed);
        return;
    }

    // 0.5. Control Panel / System32 commands with inline args (`control.exe powercfg.cpl`, `devmgmt.msc`, etc.)
    if args.is_none() {
        let win_dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
        if let Some(rest) = trimmed
            .strip_prefix("control.exe ")
            .or_else(|| trimmed.strip_prefix("CONTROL.EXE "))
        {
            let control = format!(r"{win_dir}\System32\control.exe");
            let resolved_args = resolve_control_panel_args(rest);
            shell_execute_detached(&control, Some(&resolved_args), None, verb);
            return;
        }
        if !trimmed.contains(['\\', '/'])
            && (lower.ends_with(".msc") || lower.ends_with(".cpl") || lower.ends_with(".exe"))
        {
            let sys_path = format!(r"{win_dir}\System32\{trimmed}");
            if Path::new(&sys_path).exists() {
                shell_execute_detached(&sys_path, None, None, verb);
                return;
            }
        }
    }

    // 1. UWP / AppsFolder entries: activate via IApplicationActivationManager (runs under RuntimeBroker, not TaskbarFlow).
    if lower.starts_with("shell:appsfolder\\") && verb.is_none() && args.is_none() {
        let aumid = &trimmed["shell:appsfolder\\".len()..];
        if !aumid.is_empty() && activate_aumid(aumid) {
            return;
        }
        shell_execute_detached(trimmed, args, explicit_dir, verb);
        return;
    }

    // 2. Shell URIs (`ms-settings:...`, `shell:...`, `http://...`)
    if is_uri
        || lower.starts_with("ms-settings:")
        || lower.starts_with("shell:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        shell_execute_detached(trimmed, args, explicit_dir, verb);
        return;
    }

    // 3. Regular filesystem paths / `.lnk` / `.exe` / folders: delegate to explorer.exe.
    let norm = normalize_win_path(trimmed);
    let computed_dir = if explicit_dir.is_some() {
        None
    } else {
        let p = Path::new(&norm);
        if p.is_file() {
            p.parent().map(|d| d.to_string_lossy().to_string())
        } else {
            None
        }
    };
    let dir = explicit_dir.or(computed_dir.as_deref());
    shell_execute_detached(&norm, args, dir, verb);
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

/// Delegates `ShellExecute` to the running `explorer.exe` desktop shell via COM `IShellDispatch2`
/// (Raymond Chen's official pattern) so the spawned process's kernel ParentProcessId is `explorer.exe`.
fn shell_execute_via_explorer(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    verb: &str,
) -> bool {
    unsafe {
        let Ok(shell_windows): windows::core::Result<IShellWindows> =
            CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)
        else {
            return false;
        };
        let vt_loc = VARIANT::from(CSIDL_DESKTOP as i32);
        let vt_empty = VARIANT::default();
        let mut hwnd_out = 0i32;
        let Ok(disp) = shell_windows.FindWindowSW(
            &vt_loc,
            &vt_empty,
            SWC_DESKTOP,
            &mut hwnd_out,
            SWFO_NEEDDISPATCH,
        ) else {
            return false;
        };
        let Ok(sp) = disp.cast::<IServiceProvider>() else {
            return false;
        };
        let Ok(browser) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else {
            return false;
        };
        let Ok(view): windows::core::Result<IShellView> = browser.QueryActiveShellView() else {
            return false;
        };
        let Ok(bg_disp): windows::core::Result<IDispatch> = view.GetItemObject(SVGIO_BACKGROUND)
        else {
            return false;
        };
        let Ok(folder_view) = bg_disp.cast::<IShellFolderViewDual>() else {
            return false;
        };
        let Ok(app_disp) = folder_view.Application() else {
            return false;
        };
        let Ok(shell_disp) = app_disp.cast::<IShellDispatch2>() else {
            return false;
        };

        let file = BSTR::from(target);
        let v_args = match args {
            Some(a) if !a.is_empty() => VARIANT::from(BSTR::from(a)),
            _ => VARIANT::from(BSTR::new()),
        };
        let v_dir = match working_dir {
            Some(d) if !d.is_empty() => VARIANT::from(BSTR::from(d)),
            _ => VARIANT::from(BSTR::new()),
        };
        let v_verb = VARIANT::from(BSTR::from(verb));
        let v_show = VARIANT::from(SW_SHOWNORMAL.0);
        shell_disp
            .ShellExecute(&file, &v_args, &v_dir, &v_verb, &v_show)
            .is_ok()
    }
}

fn shell_execute_detached(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    verb: Option<&str>,
) {
    let verb_str = verb.unwrap_or("open");
    if shell_execute_via_explorer(target, args, working_dir, verb_str) {
        return;
    }

    // Fallback when Explorer desktop COM is temporarily unavailable.
    let wide_verb = HSTRING::from(verb_str);
    let wide_target = HSTRING::from(target);
    let wide_args = args.map(HSTRING::from);
    let wide_dir = working_dir.map(HSTRING::from);
    let args_ptr = wide_args
        .as_ref()
        .map_or(PCWSTR::null(), |a| PCWSTR(a.as_ptr()));
    let dir_ptr = wide_dir
        .as_ref()
        .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr()));
    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(wide_verb.as_ptr()),
            PCWSTR(wide_target.as_ptr()),
            args_ptr,
            dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 && verb.is_none() && args.is_none() {
        let _ = Command::new("explorer.exe").arg(target).spawn();
    }
}

/// Opens Explorer and highlights the target file/folder asynchronously using PIDL-based
/// `SHOpenFolderAndSelectItems` (immune to spaces, Cyrillic, commas, and quotes).
pub fn reveal_in_explorer(path: &str) {
    let path_owned = path.to_string();
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let _ = thread::Builder::new()
        .name("tf-reveal".to_string())
        .spawn(move || {
            let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
            let norm = normalize_win_path(&path_owned);
            let resolved = resolve_lnk_target(&norm).unwrap_or(norm);
            if Path::new(&resolved).exists() {
                let wide = HSTRING::from(&resolved);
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
                    let arg = format!("/select,\"{resolved}\"");
                    shell_execute_detached("explorer.exe", Some(&arg), None, None);
                }
            }
            if com_ok {
                unsafe {
                    CoUninitialize();
                }
            }
        });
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
        let pid = std::process::id();
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        SearchIndex {
            apps: Arc::new(RwLock::new(apps)),
            files: Arc::new(RwLock::new(Some(MmapFileIndex::from_entries(files)))),
            index_file_path: Arc::new(base.join(format!("tf_test_idx_{pid}.bin"))),
            tile_items: Arc::new(RwLock::new(Vec::new())),
            layout_path: Arc::new(base.join(format!("tf_test_layout_{pid}.json"))),
            recent_mru: Arc::new(RwLock::new(HashMap::new())),
            frecency: Arc::new(RwLock::new(HashMap::new())),
            frecency_path: Arc::new(base.join(format!("tf_test_frec_{pid}.json"))),
            query_cache: Arc::new(Mutex::new(None)),
            pending_layout_save: Arc::new(Mutex::new(None)),
            layout_save_running: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn fresh_index_helper_rejects_missing_and_tiny_files() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        let missing = base.join("tf_missing_index_check.bin");
        let _ = std::fs::remove_file(&missing);
        assert!(!is_file_fresh(&missing, Duration::from_secs(3600)));

        let tiny = base.join(format!("tf_tiny_index_{}.bin", std::process::id()));
        std::fs::write(&tiny, b"short").unwrap();
        assert!(!is_file_fresh(&tiny, Duration::from_secs(3600)));

        let valid = base.join(format!("tf_valid_index_{}.bin", std::process::id()));
        std::fs::write(&valid, vec![0u8; INDEX_HEADER_BYTES + 16]).unwrap();
        assert!(is_file_fresh(&valid, Duration::from_secs(3600)));
        let _ = std::fs::remove_file(&tiny);
        let _ = std::fs::remove_file(&valid);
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
        let r1 = idx.query_uncached("отчет", SearchFilter::All, SearchSort::Relevance, None, 10, false);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].name, "Отчёт 2026.docx");

        let r2 = idx.query_uncached("ёлка", SearchFilter::All, SearchSort::Relevance, None, 10, false);
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].name, "Елка.png");

        let r3 = idx.query_uncached(
            "учеба отчет 2026",
            SearchFilter::All,
            SearchSort::Relevance,
            None,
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
            idx.query_uncached("calc", SearchFilter::Apps, SearchSort::Relevance, None, 10, false)[0]
                .name,
            "Калькулятор"
        );
        assert_eq!(
            idx.query_uncached(
                "калькулятор",
                SearchFilter::Apps,
                SearchSort::Relevance,
                None,
                10,
                false
            )[0]
            .name,
            "Калькулятор"
        );

        // `.jpg` matches both `.jpg` and `.jpeg`
        let jpgs = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Size, None, 10, false);
        assert_eq!(jpgs.len(), 2);
        assert_eq!(jpgs[0].name, "a_large.jpeg");
        assert_eq!(jpgs[1].name, "z_small.jpg");

        // Oldest vs Newest
        let oldest = idx.query_uncached("*.jp*g", SearchFilter::Files, SearchSort::Oldest, None, 10, false);
        assert_eq!(oldest[0].name, "z_small.jpg");
        let newest = idx.query_uncached("*.jp*g", SearchFilter::Files, SearchSort::Newest, None, 10, false);
        assert_eq!(newest[0].name, "a_large.jpeg");

        // Name & Path sort
        let by_name = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Name, None, 10, false);
        assert_eq!(by_name[0].name, "a_large.jpeg");
        let by_path = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Path, None, 10, false);
        assert_eq!(by_path[0].path, r"C:\Images\a_large.jpeg");

        // Folders filter
        let dirs = idx.query_uncached("photo", SearchFilter::Folders, SearchSort::Relevance, None, 10, false);
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].kind, EntryKind::Folder);

        // Drive-scoped filter (both explicit and inline `d: ...`)
        let d_only = idx.query_uncached(".jpg", SearchFilter::Files, SearchSort::Relevance, Some('D'), 10, false);
        assert_eq!(d_only.len(), 1);
        assert_eq!(d_only[0].name, "z_small.jpg");
        let c_inline = idx.query_uncached("c: .jpg", SearchFilter::Files, SearchSort::Relevance, None, 10, false);
        assert_eq!(c_inline.len(), 1);
        assert_eq!(c_inline[0].name, "a_large.jpeg");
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
        let res = idx.query_uncached("report", SearchFilter::Files, SearchSort::Relevance, None, 10, false);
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
        let res = idx.query_uncached("1", SearchFilter::All, SearchSort::Relevance, None, 10, false);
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
    fn live_apps_folder_and_views_integration() {
        let _com = ComStaGuard::enter();
        let apps = scan_all_apps();
        assert!(!apps.is_empty(), "scan_all_apps must return installed apps");

        let idx = test_index(apps, Vec::new());
        for q in ["калькулятор", "calc", "блокнот", "notepad", "параметры", "диспетчер задач"] {
            let hits = idx.query_uncached(q, SearchFilter::Apps, SearchSort::Relevance, None, 10, false);
            assert!(!hits.is_empty(), "expected app match for query `{q}`");
        }

        // All 6 left-column views must return valid lists without panicking.
        for view in StartAppsView::ALL {
            let list = idx.apps_for_view(view, StartAppsSort::NameAsc, true);
            if matches!(view, StartAppsView::All | StartAppsView::Folders | StartAppsView::System) {
                assert!(!list.is_empty(), "view {view:?} should not be empty");
            }
        }
    }

    #[test]
    fn custom_pins_folders_and_drive_prefix_work() {
        assert_eq!(extract_drive_prefix("d: отчет", None), (Some('D'), "отчет"));
        assert_eq!(extract_drive_prefix("e:\\Work\\a.txt", None), (Some('E'), "e:\\Work\\a.txt"));
        assert_eq!(extract_drive_prefix("notes", Some('f')), (Some('F'), "notes"));
        assert!(!list_available_drives().is_empty());

        let idx = test_index(vec![], vec![]);
        let a = PinnedTile {
            name: "App A".to_string(),
            target: r"C:\Apps\A.exe".to_string(),
            icon_path: r"C:\Apps\A.exe".to_string(),
            is_uri: false,
        };
        let b = PinnedTile {
            name: "App B".to_string(),
            target: r"C:\Apps\B.exe".to_string(),
            icon_path: r"C:\Apps\B.exe".to_string(),
            is_uri: false,
        };
        assert!(idx.pin_app(a.clone()));
        assert!(!idx.pin_app(a.clone())); // duplicate rejected
        assert!(idx.pin_app(b.clone()));
        assert!(idx.is_pinned(&a.target));

        let fid = idx.merge_tiles_into_folder(0, 1, "Work").expect("merge should create folder");
        assert_eq!(idx.tile_items().len(), 1);
        assert!(idx.rename_folder(&fid, "Dev".to_string()));
        assert!(idx.remove_from_folder(&fid, &a.target, true));
        assert_eq!(idx.tile_items().len(), 2);
        assert!(idx.reorder_tile(0, 1));
        assert!(idx.ungroup_folder(&fid));
        assert_eq!(idx.tile_items().len(), 2);
        assert!(idx.unpin_app(&b.target));
        assert!(!idx.is_pinned(&b.target));

        // Verify real on-disk TFIX0001 binary + Win32 MapViewOfFile roundtrip + idle unmap.
        let tmp_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("tf_mmap_test_{}.bin", std::process::id()));
        let mut builder = IndexBuilder::default();
        let d_id = builder.intern_dir_path(r"D:\Учёба\2026");
        builder.push_entry(d_id, b'D', "Отчёт.docx", false, 1_767_225_600, 42_000);
        let raw = builder.finish_bytes();
        std::fs::write(&tmp_bin, &raw).expect("write test bin");
        let mapped = MmapFileIndex::map_file(&tmp_bin).expect("map_file");
        assert_eq!(mapped.len(), 1);
        let mat = mapped.materialize(0).expect("materialize");
        assert_eq!(mat.name, "Отчёт.docx");
        assert_eq!(mat.path, r"D:\Учёба\2026\Отчёт.docx");
        assert_eq!(mat.size_bytes, 42_000);
        assert_eq!(mat.modified_ts, 1_767_225_600);
        drop(mapped);
        let _ = std::fs::remove_file(&tmp_bin);
    }

    #[test]
    fn settings_control_panel_and_registry_search_rank_power_options_first() {
        let mut raw = Vec::new();
        collect_builtin_system_apps(&mut raw);
        let mut apps: Vec<SearchEntry> = raw.into_iter().map(|(_, e)| e).collect();
        apps.push(SearchEntry::new(
            "Локальная политика безопасности".to_string(),
            r"C:\Windows\System32\secpol.msc".to_string(),
            "secpol|security policy",
            EntryKind::App,
            0,
            0,
        ));
        let idx = test_index(
            apps,
            vec![SearchEntry::new(
                "Питание_план.txt".to_string(),
                r"D:\Docs\Питание_план.txt".to_string(),
                "",
                EntryKind::File,
                0,
                128,
            )],
        );

        let res = idx.query_filtered_on_drive("питание", SearchFilter::All, SearchSort::Relevance, None, 10);
        assert!(res.len() >= 3);
        // Top results must be Windows Settings / Control Panel power items, never secpol or random files.
        assert!(
            matches!(res[0].kind, EntryKind::Settings | EntryKind::ControlPanel),
            "expected power setting/control panel first, got {:?}",
            res[0]
        );
        assert!(res.iter().take(3).all(|e| matches!(e.kind, EntryKind::Settings | EntryKind::ControlPanel)));

        // Category filters isolate their respective kinds even on empty query.
        let settings = idx.query_filtered_on_drive("", SearchFilter::Settings, SearchSort::Name, None, 50);
        assert!(!settings.is_empty() && settings.iter().all(|e| e.kind == EntryKind::Settings));
        let cpanel = idx.query_filtered_on_drive("", SearchFilter::ControlPanel, SearchSort::Name, None, 50);
        assert!(!cpanel.is_empty() && cpanel.iter().all(|e| e.kind == EntryKind::ControlPanel));

        // Registry path parsing + live query
        let parsed = parse_registry_path(r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Power");
        assert!(parsed.is_some());
        let (_, short_root, full_root, sub) = parsed.unwrap();
        assert_eq!(short_root, "HKLM");
        assert_eq!(full_root, "HKEY_LOCAL_MACHINE");
        assert_eq!(sub, r"SYSTEM\CurrentControlSet\Control\Session Manager\Power");
        let reg_res = idx.query_filtered_on_drive("", SearchFilter::Registry, SearchSort::Relevance, None, 20);
        assert!(!reg_res.is_empty() && reg_res.iter().all(|e| e.kind == EntryKind::Registry));
    }

    #[test]
    fn control_panel_icon_source_resolves_native_cpl_and_system32() {
        let win = r"C:\Windows";
        assert_eq!(
            control_panel_icon_source_with_windir("powercfg.cpl", win),
            r"C:\Windows\System32\powercfg.cpl"
        );
        assert_eq!(
            control_panel_icon_source_with_windir(
                "control.exe /name Microsoft.PowerOptions /page pagePlanSettings",
                win
            ),
            r"C:\Windows\System32\powercfg.cpl"
        );
        assert_eq!(
            control_panel_icon_source_with_windir(
                "control.exe /name Microsoft.NetworkAndSharingCenter",
                win
            ),
            r"C:\Windows\System32\ncpa.cpl"
        );
        assert_eq!(
            control_panel_icon_source_with_windir(
                "control.exe /name Microsoft.CredentialManager",
                win
            ),
            r"C:\Windows\System32\credwiz.exe"
        );
        assert_eq!(
            control_panel_icon_source_with_windir("control.exe mmsys.cpl,,1", win),
            r"C:\Windows\System32\mmsys.cpl"
        );
        assert_eq!(
            control_panel_icon_source_with_windir("control.exe /name Microsoft.Display", win),
            r"C:\Windows\System32\control.exe"
        );
        assert_eq!(
            control_panel_icon_source_with_windir("devmgmt.msc", win),
            r"C:\Windows\System32\devmgmt.msc"
        );
        assert_eq!(
            control_panel_icon_source_with_windir("taskmgr.exe", win),
            r"C:\Windows\System32\taskmgr.exe"
        );
        assert_eq!(
            control_panel_icon_source_with_windir(r"D:\Custom\my.cpl", win),
            r"D:\Custom\my.cpl"
        );
        assert_eq!(
            control_panel_icon_source_with_windir("ms-settings:sound", win),
            "ms-settings:sound"
        );
    }

    #[test]
    fn pin_app_at_inserts_moves_merges_and_prevents_duplicates() {
        let idx = test_index(vec![], vec![]);
        let mk = |name: &str, exe: &str| PinnedTile {
            name: name.to_string(),
            target: format!(r"C:\Apps\{exe}.exe"),
            icon_path: format!(r"C:\Apps\{exe}.exe"),
            is_uri: false,
        };
        let a = mk("App A", "A");
        let b = mk("App B", "B");
        let c = mk("App C", "C");
        let d = mk("App D", "D");

        // Append at end and reject duplicate.
        assert_eq!(idx.pin_app_at(a.clone(), None, false, "Папка"), (true, None));
        assert_eq!(idx.pin_app_at(a.clone(), None, false, "Папка"), (false, None));

        // Insert new app at index 0 -> [B, A].
        assert_eq!(idx.pin_app_at(b.clone(), Some(0), false, "Папка"), (true, None));
        let items = idx.tile_items();
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], StartTileItem::App(t) if t.name == "App B"));
        assert!(matches!(&items[1], StartTileItem::App(t) if t.name == "App A"));

        // Reorder existing root tile A to index 0 -> [A, B]; same slot is no-op.
        assert_eq!(idx.pin_app_at(a.clone(), Some(0), false, "Папка"), (true, None));
        assert_eq!(idx.pin_app_at(a.clone(), Some(0), false, "Папка"), (false, None));
        let items = idx.tile_items();
        assert!(matches!(&items[0], StartTileItem::App(t) if t.name == "App A"));

        // Merge C onto tile B (index 1) -> creates folder [B, C].
        let (changed, fid) = idx.pin_app_at(c.clone(), Some(1), true, "Работа");
        assert!(changed);
        let fid = fid.expect("folder created");
        // Merge D into existing folder at index 1 -> same folder [B, C, D].
        let (changed2, fid2) = idx.pin_app_at(d.clone(), Some(1), true, "Работа");
        assert!(changed2);
        assert_eq!(fid2.as_deref(), Some(fid.as_str()));

        // Already inside a folder -> inserting at root is rejected.
        assert_eq!(idx.pin_app_at(c.clone(), Some(0), false, "Папка"), (false, None));

        // Merging C onto root tile A (index 0) moves C out of old folder into new folder [A, C].
        let (changed3, fid3) = idx.pin_app_at(c.clone(), Some(0), true, "Новое");
        assert!(changed3);
        assert!(fid3.is_some());
        let items = idx.tile_items();
        match &items[0] {
            StartTileItem::Folder { items: f0, .. } => assert_eq!(f0.len(), 2),
            other => panic!("expected new folder at 0, got {other:?}"),
        }
        match &items[1] {
            StartTileItem::Folder { items: f1, .. } => {
                assert_eq!(f1.len(), 2);
                assert!(f1.iter().all(|t| t.name != "App C"));
            }
            other => panic!("expected old folder at 1 without C, got {other:?}"),
        }
    }

    #[test]
    fn apps_cache_roundtrip_and_early_boot_guard() {
        assert!(!should_accept_app_scan(0, 0));
        assert!(should_accept_app_scan(0, 12));
        assert!(!should_accept_app_scan(80, 10));
        assert!(should_accept_app_scan(80, 75));

        let test_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let tmp = test_dir.join(format!("tf_apps_cache_test_{}.json", std::process::id()));
        let sample = vec![
            SearchEntry::new(
                "Telegram".to_string(),
                r"C:\Apps\Telegram.exe".to_string(),
                "telegram|телеграм",
                EntryKind::App,
                0,
                0,
            ),
            SearchEntry::new(
                "Brave".to_string(),
                "shell:AppsFolder\\Brave".to_string(),
                "brave|браузер",
                EntryKind::App,
                0,
                0,
            ),
        ];
        save_apps_cache_file(&tmp, &sample);
        let loaded = load_apps_cache_file(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "Telegram");
        assert_eq!(loaded[1].path, "shell:AppsFolder\\Brave");
    }
}
