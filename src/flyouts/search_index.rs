use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::thread;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

#[derive(Debug, Clone)]
pub struct SearchEntry {
    pub name: String,
    pub name_lower: String,
    pub path: String,
    pub kind: EntryKind,
}

#[derive(Clone)]
pub struct SearchIndex {
    apps: Arc<RwLock<Vec<SearchEntry>>>,
    files: Arc<RwLock<Vec<SearchEntry>>>,
    pinned_tiles: Arc<RwLock<Vec<PinnedTile>>>,
}

impl SearchIndex {
    pub fn spawn_background() -> Self {
        let idx = Self {
            apps: Arc::new(RwLock::new(Vec::new())),
            files: Arc::new(RwLock::new(Vec::new())),
            pinned_tiles: Arc::new(RwLock::new(Vec::new())),
        };
        let apps_ref = Arc::clone(&idx.apps);
        let files_ref = Arc::clone(&idx.files);
        let tiles_ref = Arc::clone(&idx.pinned_tiles);
        thread::spawn(move || {
            let tiles = load_windows_pinned_tiles();
            if !tiles.is_empty()
                && let Ok(mut g) = tiles_ref.write()
            {
                *g = tiles;
            }
            let apps = scan_start_menu_apps();
            if let Ok(mut g) = apps_ref.write() {
                *g = apps;
            }
            let files = scan_fast_local_files(140_000);
            if let Ok(mut g) = files_ref.write() {
                *g = files;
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

    /// Searches apps + local files with exact/prefix/fuzzy scoring and automatic RU<->EN layout fallback.
    /// Keeps only top-`limit` indices during scan (0 clones for non-matching/discarded entries).
    pub fn query(&self, raw_query: &str, limit: usize) -> Vec<SearchEntry> {
        let q = raw_query.trim().to_lowercase();
        if q.is_empty() || limit == 0 {
            return Vec::new();
        }
        let alt = swap_ru_en_layout(&q);
        let alt_opt = (alt != q).then_some(alt.as_str());
        let single_char = q.chars().count() == 1;

        // Top-K buffer: (score, name_len, is_app, idx), sorted best-first.
        let mut top: Vec<(i32, usize, bool, usize)> = Vec::with_capacity(limit + 1);
        let push_top = |top: &mut Vec<(i32, usize, bool, usize)>, cand: (i32, usize, bool, usize)| {
            let better = |a: &(i32, usize, bool, usize), b: &(i32, usize, bool, usize)| {
                a.0.cmp(&b.0).reverse().then_with(|| a.1.cmp(&b.1))
            };
            if top.len() == limit && better(&cand, top.last().unwrap()) != std::cmp::Ordering::Less {
                return;
            }
            let pos = top
                .binary_search_by(|probe| better(probe, &cand))
                .unwrap_or_else(|e| e);
            if pos < limit {
                top.insert(pos, cand);
                if top.len() > limit {
                    top.pop();
                }
            }
        };

        let apps_guard = self.apps.read().ok();
        let files_guard = self.files.read().ok();

        if let Some(apps) = &apps_guard {
            for (idx, e) in apps.iter().enumerate() {
                if let Some(s) = score_entry(&e.name_lower, &q, alt_opt, false) {
                    push_top(&mut top, (s + 400, e.name.len(), true, idx));
                }
            }
        }
        if let Some(files) = &files_guard {
            for (idx, e) in files.iter().enumerate() {
                if let Some(s) = score_entry(&e.name_lower, &q, alt_opt, single_char) {
                    let bonus = if e.kind == EntryKind::Folder { 35 } else { 0 };
                    push_top(&mut top, (s + bonus, e.name.len(), false, idx));
                }
            }
        }

        let mut out = Vec::with_capacity(top.len());
        for (_, _, is_app, idx) in top {
            if is_app {
                if let Some(e) = apps_guard.as_ref().and_then(|g| g.get(idx)) {
                    out.push(e.clone());
                }
            } else if let Some(e) = files_guard.as_ref().and_then(|g| g.get(idx)) {
                out.push(e.clone());
            }
        }
        out
    }
}

fn score_entry(name_lower: &str, q: &str, alt: Option<&str>, prefix_only: bool) -> Option<i32> {
    let s1 = score_single(name_lower, q, prefix_only);
    let s2 = alt
        .and_then(|a| score_single(name_lower, a, prefix_only))
        .map(|s| s - 15);
    match (s1, s2) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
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

fn scan_start_menu_apps() -> Vec<SearchEntry> {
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

    let mut raw: Vec<(u8, SearchEntry)> = Vec::new();
    for root in roots {
        collect_shortcuts(&root, 4, &mut raw);
    }
    // Prefer real `.lnk`/`.exe`/`.appref-ms` shortcuts over web `.url` files (prevents e.g. `FurMark\Discord.url` stealing `Discord.lnk`).
    raw.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name_lower.cmp(&b.1.name_lower)));
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (_, entry) in raw {
        if seen.insert(entry.name_lower.clone()) {
            out.push(entry);
        }
    }
    out.sort_by(|a, b| a.name_lower.cmp(&b.name_lower));
    out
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
            "exe" | "appref-ms" => 1,
            "url" => 2,
            _ => continue,
        };
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = stem.to_lowercase();
        if lower.contains("uninstall") || lower.contains("удалить") || lower.contains("readme") {
            continue;
        }
        out.push((
            prio,
            SearchEntry {
                name: stem.to_string(),
                name_lower: lower,
                path: p.to_string_lossy().to_string(),
                kind: EntryKind::App,
            },
        ));
    }
}

/// Reads the user's actual Windows 10 pinned Start Screen tiles via `Export-StartLayout` in a hidden process.
fn load_windows_pinned_tiles() -> Vec<PinnedTile> {
    let tmp = std::env::temp_dir().join(format!("taskbarflow_start_{}.xml", std::process::id()));
    let cmd_str = format!(
        "Export-StartLayout -Path '{}' -ErrorAction SilentlyContinue",
        tmp.to_string_lossy().replace('\'', "''")
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &cmd_str])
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

/// Fast multi-root local file indexer (pure Rust, zero external dependencies, bounded memory).
fn scan_fast_local_files(max_entries: usize) -> Vec<SearchEntry> {
    let mut roots: Vec<(PathBuf, u32)> = Vec::new();
    if let Ok(up) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(up);
        for sub in ["Desktop", "Downloads", "Documents", "Pictures", "Videos", "Music"] {
            let p = base.join(sub);
            if p.exists() {
                roots.push((p, 6));
            }
        }
    }
    // Index non-system local drives (D:, E:, F:, etc.) to depth 5 for instant project/media search.
    for letter in b'D'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if root.exists() {
            roots.push((root, 5));
        }
    }

    let mut out = Vec::with_capacity(8192);
    let mut stack: Vec<(PathBuf, u32)> = roots;
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= max_entries || depth == 0 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if out.len() >= max_entries {
                break;
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            if should_skip_name(&lower) {
                continue;
            }
            let p = ent.path();
            let is_dir = ft.is_dir();
            out.push(SearchEntry {
                name,
                name_lower: lower,
                path: p.to_string_lossy().to_string(),
                kind: if is_dir { EntryKind::Folder } else { EntryKind::File },
            });
            if is_dir && depth > 1 {
                stack.push((p, depth - 1));
            }
        }
    }
    out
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
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ru_en_layout_swap_and_fuzzy_match_work() {
        assert_eq!(swap_ru_en_layout("ghbdtn"), "привет");
        assert_eq!(swap_ru_en_layout("ntktuhfv"), "телеграм");
        assert_eq!(swap_ru_en_layout("еудупкфь"), "telegram");
        assert!(score_entry("telegram", "еудупк", Some("telegr"), false).is_some());
        assert!(score_entry("visual studio code", "vsc", None, false).is_some());
    }

    #[test]
    fn single_digit_query_1_is_fast_and_prioritizes_prefix_and_apps() {
        let apps = vec![
            SearchEntry {
                name: "1Password".to_string(),
                name_lower: "1password".to_string(),
                path: r"C:\Apps\1Password.lnk".to_string(),
                kind: EntryKind::App,
            },
            SearchEntry {
                name: "Formula 1".to_string(),
                name_lower: "formula 1".to_string(),
                path: r"C:\Apps\Formula1.lnk".to_string(),
                kind: EntryKind::App,
            },
        ];
        let mut files = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let name = if i == 42 {
                "1_notes.txt".to_string()
            } else {
                format!("document_2021_{i}.txt")
            };
            files.push(SearchEntry {
                name_lower: name.to_lowercase(),
                name,
                path: format!(r"D:\data\{i}.txt"),
                kind: EntryKind::File,
            });
        }
        let idx = SearchIndex {
            apps: Arc::new(RwLock::new(apps)),
            files: Arc::new(RwLock::new(files)),
            pinned_tiles: Arc::new(RwLock::new(Vec::new())),
        };
        let res = idx.query("1", 10);
        assert_eq!(res.len(), 3);
        assert_eq!(res[0].name, "1Password");
        assert_eq!(res[1].name, "Formula 1");
        assert_eq!(res[2].name, "1_notes.txt");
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
}
