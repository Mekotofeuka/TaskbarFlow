use crate::flyouts::search_index::{
    EntryKind, SearchEntry, SearchFilter, SearchSort, filetime_to_unix_secs, normalize_path_key,
    normalize_search_text,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, FindWindowW, HWND_MESSAGE, RegisterClassW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_COPYDATA, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

const EVERYTHING_IPC_COPYDATA_QUERY2W: usize = 18;
const REPLY_COPYDATA_MSG: u32 = 0x5446_4556; // "TFEV"
const IPC_TIMEOUT_MS: u32 = 80;

const EVERYTHING_IPC_MATCHPATH: u32 = 0x0000_0004;

const EVERYTHING_IPC_QUERY2_REQUEST_NAME: u32 = 0x0000_0001;
const EVERYTHING_IPC_QUERY2_REQUEST_PATH: u32 = 0x0000_0002;
const EVERYTHING_IPC_QUERY2_REQUEST_SIZE: u32 = 0x0000_0010;
const EVERYTHING_IPC_QUERY2_REQUEST_DATE_MODIFIED: u32 = 0x0000_0040;

const EVERYTHING_IPC_SORT_NAME_ASCENDING: u32 = 1;
const EVERYTHING_IPC_SORT_PATH_ASCENDING: u32 = 3;
const EVERYTHING_IPC_SORT_SIZE_DESCENDING: u32 = 6;
const EVERYTHING_IPC_SORT_DATE_MODIFIED_ASCENDING: u32 = 13;
const EVERYTHING_IPC_SORT_DATE_MODIFIED_DESCENDING: u32 = 14;

const EVERYTHING_IPC_FOLDER: u32 = 0x0000_0001;
const EVERYTHING_IPC_DRIVE: u32 = 0x0000_0002;

const REQUEST_FLAGS: u32 = EVERYTHING_IPC_QUERY2_REQUEST_NAME
    | EVERYTHING_IPC_QUERY2_REQUEST_PATH
    | EVERYTHING_IPC_QUERY2_REQUEST_SIZE
    | EVERYTHING_IPC_QUERY2_REQUEST_DATE_MODIFIED;

const REPLY_CLASS_NAME: PCWSTR = w!("TaskbarFlowEverythingIpcReply");

static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

thread_local! {
    static REPLY_HWND: RefCell<Option<HWND>> = const { RefCell::new(None) };
    static REPLY_RESULTS: RefCell<Option<Vec<SearchEntry>>> = const { RefCell::new(None) };
}

fn find_everything_window() -> Option<HWND> {
    // SAFETY: Standard Win32 window lookup by well-known Voidtools Everything IPC class names.
    unsafe {
        if let Ok(h) = FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION"), PCWSTR::null())
            && !h.is_invalid()
        {
            return Some(h);
        }
        if let Ok(h) = FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)"), PCWSTR::null())
            && !h.is_invalid()
        {
            return Some(h);
        }
    }
    None
}

#[cfg(test)]
pub fn is_everything_available() -> bool {
    find_everything_window().is_some()
}

fn ensure_reply_window() -> Option<HWND> {
    let ok = *CLASS_REGISTERED.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(reply_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: REPLY_CLASS_NAME,
            ..Default::default()
        };
        let atom = RegisterClassW(&wc);
        atom != 0 || windows::Win32::Foundation::GetLastError().0 == 1410 // ERROR_CLASS_ALREADY_EXISTS
    });
    if !ok {
        return None;
    }

    REPLY_HWND.with(|cell| {
        if let Some(h) = *cell.borrow()
            && !h.is_invalid()
        {
            return Some(h);
        }
        // SAFETY: Message-only window owned by current thread for synchronous WM_COPYDATA replies.
        let hwnd = unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                REPLY_CLASS_NAME,
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()
        };
        if let Some(h) = hwnd
            && !h.is_invalid()
        {
            *cell.borrow_mut() = Some(h);
            return Some(h);
        }
        None
    })
}

unsafe extern "system" fn reply_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_COPYDATA && lparam.0 != 0 {
        // SAFETY: Windows guarantees lparam points to a valid COPYDATASTRUCT for WM_COPYDATA.
        let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
        if cds.dwData == REPLY_COPYDATA_MSG as usize
            && !cds.lpData.is_null()
            && cds.cbData >= 20
        {
            let bytes = unsafe {
                std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize)
            };
            let parsed = parse_ipc_list2(bytes);
            REPLY_RESULTS.with(|cell| {
                *cell.borrow_mut() = Some(parsed);
            });
            return LRESULT(1);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Formats a user query into Everything search syntax (handling `.ext`, `.jpg`/`.jpeg`, `ё↔е`,
/// paths with `/` or `\`, spaces, and `file:`/`folder:` filters).
/// Returns `(everything_query, search_flags, needs_yo_post_filter)`.
pub fn build_everything_query(
    raw_query: &str,
    filter: SearchFilter,
    force_match_path: bool,
) -> (String, u32, bool) {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return (String::new(), 0, false);
    }

    let has_path_sep = trimmed.contains('\\') || trimmed.contains('/');
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let multi_token = tokens.len() > 1;
    let mut flags = 0u32;
    if has_path_sep || multi_token || force_match_path {
        flags |= EVERYTHING_IPC_MATCHPATH;
    }

    let mut parts: Vec<String> = Vec::with_capacity(tokens.len() + 1);
    match filter {
        SearchFilter::Folders => parts.push("folder:".to_string()),
        SearchFilter::Files => parts.push("file:".to_string()),
        SearchFilter::All | SearchFilter::Apps => {}
    }

    let mut needs_yo_post_filter = false;
    for tok in tokens {
        let normalized_sep = if tok.contains('/') && !tok.starts_with("http") {
            tok.replace('/', "\\")
        } else {
            tok.to_string()
        };
        let lower = normalized_sep.to_lowercase();

        // Dot-extension shorthand: `.png` -> `*.png`, `.jpg`/`.jpeg` -> `<*.jpg|*.jpeg>`
        if let Some(ext) = lower.strip_prefix('.')
            && !ext.is_empty()
            && !ext.contains(['\\', '/', '*', '?', '<', '>', '|'])
            && ext.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            if ext == "jpg" || ext == "jpeg" {
                parts.push("<*.jpg|*.jpeg>".to_string());
            } else {
                parts.push(format!("*.{ext}"));
            }
            continue;
        }

        if lower == "*.jpg" || lower == "*.jpeg" {
            parts.push("<*.jpg|*.jpeg>".to_string());
            continue;
        }

        let (expanded, used_qmark) = expand_yo_token(&normalized_sep);
        if used_qmark {
            needs_yo_post_filter = true;
        }
        parts.push(expanded);
    }

    (parts.join(" "), flags, needs_yo_post_filter)
}

/// Expands Russian `е`/`ё` ambiguity for Everything:
/// - 0 occurrences: unchanged
/// - 1..=3 occurrences: exact `<v1|v2|...>` alternation (2..8 variants, zero false positives)
/// - >3 occurrences: replaces `е`/`ё` with `?` wildcard and signals post-filtering.
fn expand_yo_token(token: &str) -> (String, bool) {
    // Do not break user-supplied Everything grouping/OR syntax.
    if token.contains(['<', '>', '|', '"']) {
        return (token.to_string(), false);
    }
    let chars: Vec<char> = token.chars().collect();
    let mut positions = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, 'е' | 'ё' | 'Е' | 'Ё') {
            positions.push(i);
        }
    }
    if positions.is_empty() {
        return (token.to_string(), false);
    }
    if positions.len() > 3 {
        let mut out = String::with_capacity(token.len());
        for c in chars {
            if matches!(c, 'е' | 'ё' | 'Е' | 'Ё') {
                out.push('?');
            } else {
                out.push(c);
            }
        }
        return (out, true);
    }
    let count = 1usize << positions.len();
    let mut variants = Vec::with_capacity(count);
    let mut buf = chars.clone();
    for mask in 0..count {
        for (bit, &pos) in positions.iter().enumerate() {
            buf[pos] = if (mask & (1 << bit)) != 0 { 'ё' } else { 'е' };
        }
        variants.push(buf.iter().collect::<String>());
    }
    (format!("<{}>", variants.join("|")), false)
}

fn map_sort_type(sort: SearchSort) -> u32 {
    match sort {
        SearchSort::Relevance => EVERYTHING_IPC_SORT_DATE_MODIFIED_DESCENDING,
        SearchSort::Newest => EVERYTHING_IPC_SORT_DATE_MODIFIED_DESCENDING,
        SearchSort::Oldest => EVERYTHING_IPC_SORT_DATE_MODIFIED_ASCENDING,
        SearchSort::Name => EVERYTHING_IPC_SORT_NAME_ASCENDING,
        SearchSort::Path => EVERYTHING_IPC_SORT_PATH_ASCENDING,
        SearchSort::Size => EVERYTHING_IPC_SORT_SIZE_DESCENDING,
    }
}

/// Queries the running Voidtools Everything instance via native `WM_COPYDATA` IPC v2.
/// Returns `None` if Everything is not running or timed out (>80ms), so caller falls back cleanly.
pub fn query_everything(
    raw_query: &str,
    filter: SearchFilter,
    sort: SearchSort,
    limit: usize,
    force_match_path: bool,
) -> Option<Vec<SearchEntry>> {
    if filter == SearchFilter::Apps || limit == 0 {
        return Some(Vec::new());
    }
    let ev_hwnd = find_everything_window()?;
    let reply_hwnd = ensure_reply_window()?;

    let (ev_query, search_flags, needs_yo_post_filter) =
        build_everything_query(raw_query, filter, force_match_path);
    if ev_query.is_empty() {
        return Some(Vec::new());
    }

    let wide_q: Vec<u16> = ev_query.encode_utf16().chain(std::iter::once(0)).collect();
    let header_bytes = 7 * 4;
    let total_bytes = header_bytes + wide_q.len() * 2;
    let mut payload = Vec::with_capacity(total_bytes);

    let reply_hwnd_u32 = (reply_hwnd.0 as usize & 0xFFFF_FFFF) as u32;
    let max_results = (limit as u32).clamp(1, 500);
    let sort_type = map_sort_type(sort);

    for word in [
        reply_hwnd_u32,
        REPLY_COPYDATA_MSG,
        search_flags,
        0u32, // offset
        max_results,
        REQUEST_FLAGS,
        sort_type,
    ] {
        payload.extend_from_slice(&word.to_le_bytes());
    }
    for ch in &wide_q {
        payload.extend_from_slice(&ch.to_le_bytes());
    }

    REPLY_RESULTS.with(|cell| {
        *cell.borrow_mut() = None;
    });

    let cds = COPYDATASTRUCT {
        dwData: EVERYTHING_IPC_COPYDATA_QUERY2W,
        cbData: payload.len() as u32,
        lpData: payload.as_ptr() as *mut c_void,
    };
    let mut send_res = 0usize;
    // SAFETY: `cds` and `payload` remain valid for the duration of SendMessageTimeoutW.
    let ok = unsafe {
        SendMessageTimeoutW(
            ev_hwnd,
            WM_COPYDATA,
            WPARAM(reply_hwnd.0 as usize),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            IPC_TIMEOUT_MS,
            Some(&mut send_res),
        )
    };
    if ok.0 == 0 {
        return None;
    }

    let mut entries = REPLY_RESULTS.with(|cell| cell.borrow_mut().take())?;
    if needs_yo_post_filter {
        let norm_tokens: Vec<String> = raw_query
            .split_whitespace()
            .map(normalize_search_text)
            .filter(|t| !t.is_empty() && !t.contains(['*', '?']))
            .collect();
        entries.retain(|e| {
            let hay = if (search_flags & EVERYTHING_IPC_MATCHPATH) != 0 {
                &e.path_norm
            } else {
                &e.name_lower
            };
            norm_tokens.iter().all(|tok| hay.contains(tok.as_str()))
        });
    }
    Some(entries)
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let slice = buf.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_ipc_wstr(buf: &[u8], off: &mut usize) -> Option<String> {
    let char_len = read_u32_le(buf, *off)? as usize;
    *off += 4;
    let byte_len = char_len.checked_mul(2)?;
    let str_bytes = buf.get(*off..*off + byte_len)?;
    let mut u16s = Vec::with_capacity(char_len);
    for chunk in str_bytes.chunks_exact(2) {
        u16s.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    // Skip characters + trailing UTF-16 NUL terminator.
    *off = (*off).checked_add(byte_len)?.checked_add(2)?;
    Some(String::from_utf16_lossy(&u16s))
}

/// Parses an `EVERYTHING_IPC_LIST2` binary buffer sent via `WM_COPYDATA`.
pub(crate) fn parse_ipc_list2(bytes: &[u8]) -> Vec<SearchEntry> {
    let Some(numitems) = read_u32_le(bytes, 12) else {
        return Vec::new();
    };
    let count = (numitems as usize).min(1000);
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let item_off = 20 + i * 8;
        let Some(flags) = read_u32_le(bytes, item_off) else {
            break;
        };
        let Some(data_off) = read_u32_le(bytes, item_off + 4) else {
            break;
        };
        let mut cursor = data_off as usize;

        let Some(name) = read_ipc_wstr(bytes, &mut cursor) else {
            continue;
        };
        let Some(dir_path) = read_ipc_wstr(bytes, &mut cursor) else {
            continue;
        };
        let raw_size = read_u64_le(bytes, cursor).unwrap_or(u64::MAX);
        cursor = cursor.saturating_add(8);
        let raw_mtime = read_u64_le(bytes, cursor).unwrap_or(u64::MAX);

        let is_folder = (flags & (EVERYTHING_IPC_FOLDER | EVERYTHING_IPC_DRIVE)) != 0;
        let full_path = if dir_path.is_empty() {
            name.clone()
        } else if dir_path.ends_with('\\') {
            format!("{dir_path}{name}")
        } else {
            format!("{dir_path}\\{name}")
        };

        let size_bytes = if is_folder || raw_size == u64::MAX || (raw_size as i64) < 0 {
            0
        } else {
            raw_size
        };
        let modified_ts = if raw_mtime == 0 || raw_mtime == u64::MAX {
            0
        } else {
            filetime_to_unix_secs(raw_mtime)
        };

        let name_lower = normalize_search_text(&name);
        let path_norm = normalize_path_key(&full_path);

        out.push(SearchEntry {
            name,
            name_lower,
            path: full_path,
            path_norm,
            keywords_norm: String::new(),
            kind: if is_folder {
                EntryKind::Folder
            } else {
                EntryKind::File
            },
            modified_ts,
            size_bytes,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_everything_query_handles_extensions_yo_and_paths() {
        let (q, flags, post) = build_everything_query(".png", SearchFilter::Files, false);
        assert_eq!(q, "file: *.png");
        assert_eq!(flags, 0);
        assert!(!post);

        let (q2, flags2, _) = build_everything_query(".jpg", SearchFilter::All, false);
        assert_eq!(q2, "<*.jpg|*.jpeg>");
        assert_eq!(flags2, 0);

        let (q3, flags3, post3) = build_everything_query("отчет", SearchFilter::All, false);
        assert_eq!(q3, "<отчет|отчёт>");
        assert_eq!(flags3, 0);
        assert!(!post3);

        let (q4, flags4, _) =
            build_everything_query("D:/учеба/отчет 2026", SearchFilter::Folders, false);
        assert!(q4.starts_with("folder: "));
        assert!(q4.contains("D:\\уч"));
        assert!(q4.contains("2026"));
        assert_ne!(flags4 & EVERYTHING_IPC_MATCHPATH, 0);
    }

    #[test]
    fn parse_ipc_list2_decodes_packed_items_safely() {
        let mut buf = Vec::new();
        // Header: totfolders=0, totfiles=1, totitems=1, numitems=1, index=0
        for w in [0u32, 1, 1, 1, 0] {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        // Item 0: flags=0 (file), data_offset=28
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&28u32.to_le_bytes());

        let write_wstr = |b: &mut Vec<u8>, s: &str| {
            let u16s: Vec<u16> = s.encode_utf16().collect();
            b.extend_from_slice(&(u16s.len() as u32).to_le_bytes());
            for c in u16s {
                b.extend_from_slice(&c.to_le_bytes());
            }
            b.extend_from_slice(&0u16.to_le_bytes());
        };
        write_wstr(&mut buf, "Отчёт 2026.docx");
        write_wstr(&mut buf, r"D:\Учёба\Курсовая работа");
        buf.extend_from_slice(&2_048_576u64.to_le_bytes());
        // FILETIME for 2026-01-01 00:00:00 UTC: (1767225600 + 11644473600) * 10_000_000
        let ft = (1_767_225_600u64 + 11_644_473_600u64) * 10_000_000u64;
        buf.extend_from_slice(&ft.to_le_bytes());

        let parsed = parse_ipc_list2(&buf);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Отчёт 2026.docx");
        assert_eq!(parsed[0].name_lower, "отчет 2026.docx");
        assert_eq!(parsed[0].path, r"D:\Учёба\Курсовая работа\Отчёт 2026.docx");
        assert_eq!(parsed[0].size_bytes, 2_048_576);
        assert_eq!(parsed[0].modified_ts, 1_767_225_600);
        assert_eq!(parsed[0].kind, EntryKind::File);
    }
}
