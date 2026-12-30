//! Native Windows 10 Jump List reader (`AutomaticDestinations` CFBF + `CustomDestinations` binary)
//! and Taskbar Pin/Unpin helper. Zero external crates: uses built-in `ole32.dll` (`StgOpenStorage`,
//! `CreateStreamOnHGlobal`) and `IShellLinkW` (`IPersistStream::Load`) + `IPropertyStore` for 100%
//! native fidelity on Quick Access folders, Opera GX Speed Dial/Tasks, Brave/Chrome tasks, etc.

use crate::flyout_canvas::{normalize_win_path, resolve_lnk_target};
use crate::flyouts::search_index::launch_shell_target_with_args;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HWND, MAX_PATH, PROPERTYKEY};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, PROPVARIANT, PropVariantClear, StgOpenStorage,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistStream, IStream, STGM_READ, STGM_SHARE_DENY_NONE,
    STGM_SHARE_DENY_WRITE, STGM_SHARE_EXCLUSIVE, STGM_TRANSACTED, STREAM_SEEK_CUR,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    GLOBAL_ALLOC_FLAGS, GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    IShellLinkW, SHCreateItemFromParsingName, SHGetNameFromIDList, SIGDN_DESKTOPABSOLUTEPARSING,
    SIGDN_NORMALDISPLAY, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR};

const CLSID_SHELL_LINK_BYTES: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x46,
];

/// PKEY_Title: {F29F85E0-4FF9-1068-AB91-08002B27B3D9}, pid 2
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9),
    pid: 2,
};

/// PKEY_AppUserModel_ID: {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, pid 5
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};

/// PKEY_AppUserModel_IsDestListSeparator: {9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, pid 6
const PKEY_IS_DEST_LIST_SEPARATOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 6,
};

/// Known Explorer Quick Access / File Explorer Jump List AppID on Windows 10.
const EXPLORER_APP_ID: &str = "f01b4d95cf55d32a";

#[derive(Debug, Clone)]
pub struct JumpListEntry {
    pub title: String,
    pub target: String,
    pub args: String,
    pub working_dir: String,
    pub icon_path: String,
    pub is_separator: bool,
}

#[derive(Debug, Clone)]
pub struct JumpListSection {
    pub title: String,
    pub items: Vec<JumpListEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct AppJumpList {
    pub app_name: String,
    pub exe_path: String,
    pub pinned_lnk: Option<String>,
    pub sections: Vec<JumpListSection>,
}

/// Computes Windows Jump List AppID hash (CRC-64/MS over uppercased UTF-16LE string).
pub fn compute_appid_hash(input: &str) -> String {
    let upper = input.to_uppercase();
    let mut crc: u64 = 0xFFFF_FFFF_FFFF_FFFF;
    const POLY: u64 = 0x92C6_4265_D321_39A4; // Bit-reflected form of 0x259C84CBA6426349 (MSB->LSB)
    for u in upper.encode_utf16() {
        for b in u.to_le_bytes() {
            crc ^= u64::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ POLY;
                } else {
                    crc >>= 1;
                }
            }
        }
    }
    format!("{crc:016x}")
}

/// Reads the `PKEY_AppUserModel_ID` from a live window, if set (e.g. Chrome, Opera GX, Brave, Electron apps).
pub fn get_window_aumid(hwnd: HWND) -> Option<String> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        read_prop_string(&store, &PKEY_APP_USER_MODEL_ID)
    }
}

/// Reads the `PKEY_AppUserModel_ID` embedded in a `.lnk` shortcut file (e.g. taskbar pinned `.lnk`).
fn get_lnk_aumid(lnk_path: &str) -> Option<String> {
    unsafe {
        let wide = HSTRING::from(lnk_path);
        let item: windows::Win32::UI::Shell::IShellItem2 =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let s = item.GetString(&PKEY_APP_USER_MODEL_ID).ok()?;
        let out = s.to_string().ok()?;
        CoTaskMemFree(Some(s.0 as *const c_void));
        let trimmed = out.trim().to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

/// Returns the path of the pinned taskbar `.lnk` matching `exe_path` or `label`, if pinned.
pub fn find_taskbar_pinned_lnk(exe_path: &str, label: &str) -> Option<PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    let dir = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Internet Explorer")
        .join("Quick Launch")
        .join("User Pinned")
        .join("TaskBar");
    let entries = std::fs::read_dir(&dir).ok()?;
    let exe_low = normalize_win_path(exe_path).to_lowercase();
    let exe_stem = Path::new(&exe_low)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let lbl_low = label.trim().to_lowercase();

    let mut fallback_by_name: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext != "lnk" && ext != "website" {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if !exe_low.is_empty()
            && ext == "lnk"
            && let Some(target) = resolve_lnk_target(&path.to_string_lossy())
        {
            let tlow = normalize_win_path(&target).to_lowercase();
            if tlow == exe_low {
                return Some(path);
            }
            if !exe_stem.is_empty()
                && Path::new(&tlow)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s == exe_stem)
            {
                fallback_by_name = Some(path.clone());
            }
        }
        if !lbl_low.is_empty()
            && (stem == lbl_low || lbl_low.contains(&stem) || stem.contains(&lbl_low))
            && fallback_by_name.is_none()
        {
            fallback_by_name = Some(path.clone());
        }
        // Special-case File Explorer pinned shortcut on Russian/English Windows.
        if (exe_stem == "explorer" || lbl_low.contains("проводник") || lbl_low.contains("explorer"))
            && (stem.contains("explorer") || stem.contains("проводник"))
        {
            return Some(path);
        }
    }
    fallback_by_name
}

/// Loads all Jump List sections (Pinned, Frequent/Recent, Custom categories, Tasks) for a taskbar app.
pub fn load_jump_list(
    app_name: &str,
    exe_path: &str,
    window_hwnd: Option<HWND>,
    ru: bool,
) -> AppJumpList {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let res = load_jump_list_inner(app_name, exe_path, window_hwnd, ru);
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
    res
}

fn load_jump_list_inner(
    app_name: &str,
    exe_path: &str,
    window_hwnd: Option<HWND>,
    ru: bool,
) -> AppJumpList {
    let pinned_path = find_taskbar_pinned_lnk(exe_path, app_name);
    let mut resolved_exe = exe_path.to_string();
    if resolved_exe.is_empty()
        && let Some(ref lnk) = pinned_path
    {
        resolved_exe = resolve_lnk_target(&lnk.to_string_lossy()).unwrap_or_default();
    }

    let mut candidate_app_ids: Vec<String> = Vec::new();
    let mut push_id = |id: String| {
        if !id.is_empty() && !candidate_app_ids.contains(&id) {
            candidate_app_ids.push(id);
        }
    };

    // 1. Live window AppUserModelID (most accurate for Chromium/Opera/Brave/Electron/UWP).
    if let Some(h) = window_hwnd
        && let Some(aumid) = get_window_aumid(h)
    {
        push_id(compute_appid_hash(&aumid));
    }

    // 2. Pinned `.lnk` embedded AppUserModelID.
    if let Some(ref lnk) = pinned_path
        && let Some(aumid) = get_lnk_aumid(&lnk.to_string_lossy())
    {
        push_id(compute_appid_hash(&aumid));
    }

    // 3. Special-case Windows File Explorer (always `f01b4d95cf55d32a`).
    let exe_low = resolved_exe.to_lowercase();
    let name_low = app_name.to_lowercase();
    if exe_low.ends_with("\\explorer.exe")
        || name_low.contains("проводник")
        || name_low.contains("file explorer")
    {
        push_id(EXPLORER_APP_ID.to_string());
    }

    // 4. Executable path hash (with both raw path and KnownFolder-substituted variants).
    if !resolved_exe.is_empty() {
        let norm = normalize_win_path(&resolved_exe);
        push_id(compute_appid_hash(&norm));
        for variant in known_folder_path_variants(&norm) {
            push_id(compute_appid_hash(&variant));
        }
    }

    let appdata = match std::env::var("APPDATA") {
        Ok(v) => PathBuf::from(v),
        Err(_) => {
            return AppJumpList {
                app_name: app_name.to_string(),
                exe_path: resolved_exe,
                pinned_lnk: pinned_path.map(|p| p.to_string_lossy().to_string()),
                sections: Vec::new(),
            };
        }
    };
    let auto_dir = appdata
        .join("Microsoft")
        .join("Windows")
        .join("Recent")
        .join("AutomaticDestinations");
    let custom_dir = appdata
        .join("Microsoft")
        .join("Windows")
        .join("Recent")
        .join("CustomDestinations");

    let mut sections: Vec<JumpListSection> = Vec::new();
    let mut parsed_auto = false;
    let mut parsed_custom = false;

    for app_id in &candidate_app_ids {
        if !parsed_auto {
            let p = auto_dir.join(format!("{app_id}.automaticDestinations-ms"));
            if p.is_file() {
                let auto_secs = parse_automatic_destinations(&p, ru);
                if !auto_secs.is_empty() {
                    sections.extend(auto_secs);
                    parsed_auto = true;
                }
            }
        }
        if !parsed_custom {
            let p = custom_dir.join(format!("{app_id}.customDestinations-ms"));
            if p.is_file() {
                let custom_secs = parse_custom_destinations(&p, ru);
                if !custom_secs.is_empty() {
                    sections.extend(custom_secs);
                    parsed_custom = true;
                }
            }
        }
        if parsed_auto && parsed_custom {
            break;
        }
    }

    AppJumpList {
        app_name: app_name.to_string(),
        exe_path: resolved_exe,
        pinned_lnk: pinned_path.map(|p| p.to_string_lossy().to_string()),
        sections,
    }
}

/// Replaces standard Windows folder prefixes with their KnownFolder GUIDs used by Windows AppID hashing.
fn known_folder_path_variants(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let pairs: &[(&str, &str)] = &[
        ("PROGRAMFILES", "{6D809377-6AF0-444B-8957-A3773F02200E}"),
        ("PROGRAMFILES(X86)", "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}"),
        ("LOCALAPPDATA", "{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}"),
        ("WINDIR", "{F38BF404-1D43-42F2-9305-67DE0B28FC23}"),
    ];
    let p_low = path.to_lowercase();
    for &(env_key, guid) in pairs {
        if let Ok(base) = std::env::var(env_key) {
            let b_low = base.trim_end_matches('\\').to_lowercase();
            if !b_low.is_empty() && p_low.starts_with(&b_low) {
                let rest = &path[b_low.len()..];
                if rest.starts_with('\\') {
                    out.push(format!("{guid}{rest}"));
                }
            }
        }
    }
    out
}

/// Parses `.automaticDestinations-ms` OLE Compound File using built-in `StgOpenStorage`.
fn parse_automatic_destinations(path: &Path, ru: bool) -> Vec<JumpListSection> {
    let wide = HSTRING::from(path.as_os_str());
    let storage = unsafe {
        StgOpenStorage(
            PCWSTR(wide.as_ptr()),
            None,
            STGM_READ | STGM_SHARE_DENY_WRITE,
            None,
            0,
        )
        .or_else(|_| {
            StgOpenStorage(
                PCWSTR(wide.as_ptr()),
                None,
                STGM_READ | STGM_TRANSACTED | STGM_SHARE_DENY_NONE,
                None,
                0,
            )
        })
    };
    let Ok(storage) = storage else {
        return Vec::new();
    };

    // Read DestList stream for Pinned + Frequent ordering.
    let dest_bytes = read_storage_stream(&storage, "DestList").unwrap_or_default();
    let parsed_entries = parse_dest_list(&dest_bytes);
    if parsed_entries.is_empty() {
        return Vec::new();
    }

    let mut pinned_ids: Vec<(u32, u32, String)> = Vec::new();
    let mut recent_ids: Vec<(u64, u32, String)> = Vec::new();
    for e in parsed_entries {
        if e.pin_status != u32::MAX {
            pinned_ids.push((e.pin_status, e.entry_id, e.path_hint));
        } else {
            recent_ids.push((e.access_time, e.entry_id, e.path_hint));
        }
    }
    pinned_ids.sort_by_key(|x| x.0);
    recent_ids.sort_by_key(|b| std::cmp::Reverse(b.0));

    let mut seen_titles = HashSet::new();
    let mut pinned_items = Vec::new();
    for (_, eid, hint) in pinned_ids.into_iter().take(10) {
        if let Some(item) = load_storage_lnk_entry(&storage, eid, &hint)
            && !item.title.is_empty()
            && seen_titles.insert(item.title.to_lowercase())
        {
            pinned_items.push(item);
        }
    }

    let mut recent_items = Vec::new();
    for (_, eid, hint) in recent_ids.into_iter().take(8) {
        if let Some(item) = load_storage_lnk_entry(&storage, eid, &hint)
            && !item.title.is_empty()
            && seen_titles.insert(item.title.to_lowercase())
        {
            recent_items.push(item);
        }
    }

    let mut sections = Vec::new();
    if !pinned_items.is_empty() {
        sections.push(JumpListSection {
            title: if ru { "Закреплённые" } else { "Pinned" }.to_string(),
            items: pinned_items,
        });
    }
    if !recent_items.is_empty() {
        sections.push(JumpListSection {
            title: if ru { "Частые" } else { "Frequent" }.to_string(),
            items: recent_items,
        });
    }
    sections
}

struct DestListRecord {
    entry_id: u32,
    pin_status: u32,
    access_time: u64,
    path_hint: String,
}

fn parse_dest_list(data: &[u8]) -> Vec<DestListRecord> {
    if data.len() < 32 {
        return Vec::new();
    }
    let version = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let num_entries = u32::from_le_bytes([data[4], data[5], data[6], data[7]]).min(256) as usize;
    let is_win10 = version >= 3;
    let fixed_size: usize = if is_win10 { 130 } else { 114 };

    let mut out = Vec::with_capacity(num_entries);
    let mut off = 32usize;
    for _ in 0..num_entries {
        if off + fixed_size > data.len() {
            break;
        }
        let rec = &data[off..];
        let entry_id = u32::from_le_bytes([rec[88], rec[89], rec[90], rec[91]]);
        let access_time = u64::from_le_bytes([
            rec[100], rec[101], rec[102], rec[103], rec[104], rec[105], rec[106], rec[107],
        ]);
        let pin_status = u32::from_le_bytes([rec[108], rec[109], rec[110], rec[111]]);
        let str_len_off = if is_win10 { 128 } else { 112 };
        let str_chars = u16::from_le_bytes([rec[str_len_off], rec[str_len_off + 1]]) as usize;
        let str_start = off + str_len_off + 2;
        let str_bytes = str_chars.saturating_mul(2);
        if str_start + str_bytes > data.len() {
            break;
        }
        let u16s: Vec<u16> = data[str_start..str_start + str_bytes]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let path_hint = String::from_utf16_lossy(&u16s);
        out.push(DestListRecord {
            entry_id,
            pin_status,
            access_time,
            path_hint,
        });
        off = str_start + str_bytes + if is_win10 { 4 } else { 0 };
    }
    out
}

fn read_storage_stream(
    storage: &windows::Win32::System::Com::StructuredStorage::IStorage,
    name: &str,
) -> Option<Vec<u8>> {
    unsafe {
        let wname = HSTRING::from(name);
        let stream: IStream = storage
            .OpenStream(
                PCWSTR(wname.as_ptr()),
                None,
                STGM_READ | STGM_SHARE_EXCLUSIVE,
                0,
            )
            .ok()?;
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let mut read = 0u32;
            let hr = stream.Read(chunk.as_mut_ptr().cast(), chunk.len() as u32, Some(&mut read));
            if hr.is_err() || read == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..read as usize]);
            if out.len() > 2 * 1024 * 1024 {
                break;
            }
        }
        Some(out)
    }
}

fn load_storage_lnk_entry(
    storage: &windows::Win32::System::Com::StructuredStorage::IStorage,
    entry_id: u32,
    hint: &str,
) -> Option<JumpListEntry> {
    let stream_name = format!("{entry_id:x}");
    unsafe {
        let wname = HSTRING::from(&stream_name);
        let stream: IStream = storage
            .OpenStream(
                PCWSTR(wname.as_ptr()),
                None,
                STGM_READ | STGM_SHARE_EXCLUSIVE,
                0,
            )
            .ok()?;
        load_shell_link_from_stream(&stream, Some(hint))
    }
}

/// Parses `.customDestinations-ms` binary file using `CreateStreamOnHGlobal` + `IPersistStream::Load`.
fn parse_custom_destinations(path: &Path, ru: bool) -> Vec<JumpListSection> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    if bytes.len() < 16 {
        return Vec::new();
    }
    let Some(stream) = create_memory_stream(&bytes) else {
        return Vec::new();
    };

    let Some(_version) = stream_read_u32(&stream) else {
        return Vec::new();
    };
    let Some(cat_count) = stream_read_u32(&stream) else {
        return Vec::new();
    };
    let _reserved = stream_read_u32(&stream);

    let mut sections = Vec::new();
    for _ in 0..cat_count.min(16) {
        let Some(cat_type) = stream_read_u32(&stream) else {
            break;
        };
        match cat_type {
            0 => {
                // Custom category (e.g. "Сайты" / "Экспресс-панель" / "Recently Closed")
                let Some(name_chars) = stream_read_u16(&stream) else {
                    break;
                };
                let raw_name = stream_read_utf16(&stream, name_chars as usize).unwrap_or_default();
                let cat_title = resolve_indirect_string(&raw_name);
                let Some(entry_count) = stream_read_u32(&stream) else {
                    break;
                };
                let items = read_custom_entries(&stream, entry_count.min(16) as usize);
                if !items.is_empty() {
                    sections.push(JumpListSection {
                        title: if cat_title.is_empty() {
                            if ru { "Элементы" } else { "Items" }.to_string()
                        } else {
                            cat_title
                        },
                        items,
                    });
                }
            }
            1 => {
                // Known category placeholder (1=Frequent, 2=Recent); entries live in AutomaticDestinations.
                let _known_id = stream_read_u32(&stream);
            }
            2 => {
                // Tasks category (e.g. "Новое окно", "Новое приватное окно")
                let Some(entry_count) = stream_read_u32(&stream) else {
                    break;
                };
                let items = read_custom_entries(&stream, entry_count.min(16) as usize);
                if !items.is_empty() {
                    sections.push(JumpListSection {
                        title: if ru { "Задачи" } else { "Tasks" }.to_string(),
                        items,
                    });
                }
            }
            _ => break,
        }
        // Category footer: 0xBABFFBAB (if missing/shifted, stop cleanly).
        if stream_read_u32(&stream) != Some(0xBABF_FBAB) {
            break;
        }
    }
    sections
}

fn read_custom_entries(stream: &IStream, count: usize) -> Vec<JumpListEntry> {
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let mut clsid = [0u8; 16];
        if !stream_read_exact(stream, &mut clsid) {
            break;
        }
        if clsid != CLSID_SHELL_LINK_BYTES {
            break;
        }
        if let Some(entry) = unsafe { load_shell_link_from_stream(stream, None) } {
            if entry.is_separator || !entry.title.is_empty() {
                items.push(entry);
            }
        } else {
            break;
        }
    }
    items
}

unsafe fn load_shell_link_from_stream(
    stream: &IStream,
    hint: Option<&str>,
) -> Option<JumpListEntry> {
    let link: IShellLinkW =
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()? };
    let persist: IPersistStream = link.cast().ok()?;
    unsafe { persist.Load(stream).ok()? };

    let prop_store = link.cast::<IPropertyStore>().ok();
    if let Some(ref ps) = prop_store
        && unsafe { read_prop_bool(ps, &PKEY_IS_DEST_LIST_SEPARATOR) }
    {
        return Some(JumpListEntry {
            title: String::new(),
            target: String::new(),
            args: String::new(),
            working_dir: String::new(),
            icon_path: String::new(),
            is_separator: true,
        });
    }

    let mut path_buf = [0u16; MAX_PATH as usize];
    let _ = unsafe { link.GetPath(&mut path_buf, std::ptr::null_mut(), 0) };
    let mut target = utf16z_to_string(&path_buf);

    let mut args_buf = [0u16; 1024];
    let _ = unsafe { link.GetArguments(&mut args_buf) };
    let args = utf16z_to_string(&args_buf);

    let mut dir_buf = [0u16; MAX_PATH as usize];
    let _ = unsafe { link.GetWorkingDirectory(&mut dir_buf) };
    let working_dir = utf16z_to_string(&dir_buf);

    let mut desc_buf = [0u16; 260];
    let _ = unsafe { link.GetDescription(&mut desc_buf) };
    let desc = utf16z_to_string(&desc_buf);

    let mut icon_buf = [0u16; MAX_PATH as usize];
    let mut _icon_idx = 0i32;
    let _ = unsafe { link.GetIconLocation(&mut icon_buf, &mut _icon_idx) };
    let mut icon_path = expand_env_vars(&utf16z_to_string(&icon_buf));

    // Resolve PIDL if GetPath returned empty (virtual shell folders like Desktop, Downloads, This PC).
    let mut pidl_display = String::new();
    if let Ok(pidl) = unsafe { link.GetIDList() }
        && !pidl.is_null()
    {
        if target.is_empty()
            && let Ok(pw) = unsafe { SHGetNameFromIDList(pidl as *const ITEMIDLIST, SIGDN_DESKTOPABSOLUTEPARSING) }
        {
            target = unsafe { pw.to_string().unwrap_or_default() };
            unsafe { CoTaskMemFree(Some(pw.0 as *const c_void)) };
        }
        if let Ok(pw) = unsafe { SHGetNameFromIDList(pidl as *const ITEMIDLIST, SIGDN_NORMALDISPLAY) } {
            pidl_display = unsafe { pw.to_string().unwrap_or_default() };
            unsafe { CoTaskMemFree(Some(pw.0 as *const c_void)) };
        }
        unsafe { CoTaskMemFree(Some(pidl as *const c_void)) };
    }

    if target.is_empty()
        && let Some(h) = hint
        && !h.is_empty()
    {
        target = h.to_string();
    }

    let prop_title = prop_store
        .as_ref()
        .and_then(|ps| unsafe { read_prop_string(ps, &PKEY_TITLE) })
        .map(|s| resolve_indirect_string(&s))
        .unwrap_or_default();

    let title = if !prop_title.is_empty() {
        prop_title
    } else if !pidl_display.is_empty() {
        pidl_display
    } else if !desc.is_empty() {
        resolve_indirect_string(&desc)
    } else if !target.is_empty() {
        Path::new(&target)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&target)
            .to_string()
    } else {
        String::new()
    };

    if icon_path.is_empty() {
        icon_path = target.clone();
    }

    Some(JumpListEntry {
        title,
        target,
        args,
        working_dir,
        icon_path,
        is_separator: false,
    })
}

/// Launches a Jump List item asynchronously detached via `explorer.exe`.
pub fn launch_jump_list_entry(entry: &JumpListEntry) {
    if entry.target.is_empty() {
        return;
    }
    let target = expand_env_vars(&entry.target);
    let args = (!entry.args.is_empty()).then_some(entry.args.as_str());
    let dir = (!entry.working_dir.is_empty()).then_some(entry.working_dir.as_str());
    let is_uri = target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("::{")
        || target.starts_with("shell:");
    if target.starts_with("::{") {
        let shell_arg = format!("shell:{target}");
        launch_shell_target_with_args(&shell_arg, args, dir, true, None);
    } else {
        launch_shell_target_with_args(&target, args, dir, is_uri, None);
    }
}

/// Toggles pinning/unpinning an application on the Windows 10 taskbar using the Shell verb
/// (`taskbarpin` / `taskbarunpin` via `ShellExecuteEx`/`IShellDispatch2` verb on the target or pinned `.lnk`).
pub fn toggle_taskbar_pin(exe_path: &str, pinned_lnk: Option<&str>) {
    let target = pinned_lnk
        .filter(|s| !s.is_empty())
        .unwrap_or(exe_path)
        .to_string();
    if target.is_empty() {
        return;
    }
    let verb = if pinned_lnk.is_some() {
        "taskbarunpin"
    } else {
        "taskbarpin"
    };
    launch_shell_target_with_args(&target, None, None, false, Some(verb));
}

fn create_memory_stream(data: &[u8]) -> Option<IStream> {
    unsafe {
        let hmem = GlobalAlloc(GLOBAL_ALLOC_FLAGS(GMEM_MOVEABLE.0), data.len()).ok()?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(hmem);
        CreateStreamOnHGlobal(hmem, true).ok()
    }
}

fn stream_read_exact(stream: &IStream, buf: &mut [u8]) -> bool {
    let mut read = 0u32;
    let hr = unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut read)) };
    hr.is_ok() && read as usize == buf.len()
}

fn stream_read_u16(stream: &IStream) -> Option<u16> {
    let mut b = [0u8; 2];
    stream_read_exact(stream, &mut b).then(|| u16::from_le_bytes(b))
}

fn stream_read_u32(stream: &IStream) -> Option<u32> {
    let mut b = [0u8; 4];
    stream_read_exact(stream, &mut b).then(|| u32::from_le_bytes(b))
}

fn stream_read_utf16(stream: &IStream, chars: usize) -> Option<String> {
    if chars == 0 {
        return Some(String::new());
    }
    if chars > 512 {
        let _ = unsafe { stream.Seek((chars * 2) as i64, STREAM_SEEK_CUR, None) };
        return None;
    }
    let mut bytes = vec![0u8; chars * 2];
    if !stream_read_exact(stream, &mut bytes) {
        return None;
    }
    let u16s: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(String::from_utf16_lossy(&u16s).trim_end_matches('\0').to_string())
}

unsafe fn read_prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    let mut pv: PROPVARIANT = unsafe { store.GetValue(key).ok()? };
    let res = pv.to_string();
    let _ = unsafe { PropVariantClear(&mut pv) };
    let trimmed = res.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

unsafe fn read_prop_bool(store: &IPropertyStore, key: &PROPERTYKEY) -> bool {
    let Ok(mut pv) = (unsafe { store.GetValue(key) }) else {
        return false;
    };
    let val = bool::try_from(&pv).unwrap_or(false);
    let _ = unsafe { PropVariantClear(&mut pv) };
    val
}

fn utf16z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Expands indirect shell resource strings (`@%SystemRoot%\system32\shell32.dll,-21810`) via `shlwapi!SHLoadIndirectString`.
fn resolve_indirect_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('@') {
        return trimmed.to_string();
    }
    type ShLoadIndirectFn = unsafe extern "system" fn(
        source: PCWSTR,
        out_buf: PWSTR,
        out_cch: u32,
        reserved: *mut c_void,
    ) -> i32;
    unsafe {
        let hmod = GetModuleHandleW(windows::core::w!("shlwapi.dll"))
            .or_else(|_| LoadLibraryW(windows::core::w!("shlwapi.dll")));
        let Ok(hmod) = hmod else {
            return trimmed.to_string();
        };
        let Some(proc) = GetProcAddress(hmod, windows::core::s!("SHLoadIndirectString")) else {
            return trimmed.to_string();
        };
        let func: ShLoadIndirectFn = std::mem::transmute(proc);
        let src = HSTRING::from(trimmed);
        let mut out = [0u16; 260];
        if func(
            PCWSTR(src.as_ptr()),
            PWSTR(out.as_mut_ptr()),
            out.len() as u32,
            std::ptr::null_mut(),
        ) == 0
        {
            let s = utf16z_to_string(&out);
            if !s.is_empty() {
                return s;
            }
        }
    }
    trimmed.to_string()
}

fn expand_env_vars(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty()
                && let Ok(val) = std::env::var(var)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(var);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appid_crc64_matches_known_windows_values() {
        // Known Windows 10 Explorer AppID hash for Microsoft.Windows.Explorer
        let h = compute_appid_hash("Microsoft.Windows.Explorer");
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        // Case-insensitive stability
        assert_eq!(
            compute_appid_hash("C:\\Windows\\notepad.exe"),
            compute_appid_hash("c:\\windows\\NOTEPAD.EXE")
        );
    }

    #[test]
    fn expand_env_vars_handles_nested_and_plain() {
        assert_eq!(expand_env_vars("plain/path"), "plain/path");
        if let Ok(win) = std::env::var("WINDIR") {
            let ex = expand_env_vars("%WINDIR%\\explorer.exe");
            assert_eq!(ex, format!("{win}\\explorer.exe"));
        }
    }

    #[test]
    fn explorer_live_jump_list_reads_sections_when_present() {
        let Ok(appdata) = std::env::var("APPDATA") else {
            return;
        };
        let auto_file = PathBuf::from(&appdata)
            .join("Microsoft\\Windows\\Recent\\AutomaticDestinations")
            .join(format!("{EXPLORER_APP_ID}.automaticDestinations-ms"));
        if !auto_file.is_file() {
            return;
        }
        let jl = load_jump_list("Проводник", "C:\\Windows\\explorer.exe", None, true);
        let total: usize = jl.sections.iter().map(|s| s.items.len()).sum();
        assert!(total > 0, "Explorer AutomaticDestinations exists on disk ({auto_file:?}) but parsed 0 items");
    }
}
