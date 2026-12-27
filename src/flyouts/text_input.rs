use std::ffi::c_void;
use std::time::Instant;
use windows::Win32::Foundation::{GlobalFree, HANDLE};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR};

const CF_UNICODETEXT_FMT: u32 = 13;
const MAX_QUERY_CHARS: usize = 64;

/// Single-line text input state with caret, selection, word navigation, and blink tracking.
#[derive(Debug, Clone)]
pub struct TextInputState {
    pub text: String,
    pub caret: usize,
    pub anchor: usize,
    pub scroll_x: f32,
    pub blink_at: Instant,
}

impl TextInputState {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            caret: 0,
            anchor: 0,
            scroll_x: 0.0,
            blink_at: Instant::now(),
        }
    }

    pub fn reset_blink(&mut self) {
        self.blink_at = Instant::now();
    }

    pub fn is_caret_visible(&self) -> bool {
        (self.blink_at.elapsed().as_millis() / 530) % 2 == 0
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.caret == self.anchor {
            None
        } else {
            Some((self.caret.min(self.anchor), self.caret.max(self.anchor)))
        }
    }

    pub fn selected_text(&self) -> &str {
        let Some((s, e)) = self.selection_range() else {
            return "";
        };
        let bs = char_to_byte(&self.text, s);
        let be = char_to_byte(&self.text, e);
        &self.text[bs..be]
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.caret = 0;
        self.anchor = 0;
        self.scroll_x = 0.0;
        self.reset_blink();
    }

    pub fn set_caret(&mut self, pos: usize, extend_selection: bool) {
        let clamped = pos.min(self.char_len());
        self.caret = clamped;
        if !extend_selection {
            self.anchor = clamped;
        }
        self.reset_blink();
    }

    pub fn select_all(&mut self) -> bool {
        let len = self.char_len();
        let changed = self.anchor != 0 || self.caret != len;
        self.anchor = 0;
        self.caret = len;
        self.reset_blink();
        changed
    }

    pub fn select_word_at(&mut self, char_pos: usize) -> bool {
        let chars: Vec<char> = self.text.chars().collect();
        if chars.is_empty() {
            return false;
        }
        let idx = char_pos.min(chars.len().saturating_sub(1));
        if chars[idx].is_whitespace() {
            return self.select_all();
        }
        let mut start = idx;
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < chars.len() && !chars[end].is_whitespace() {
            end += 1;
        }
        self.anchor = start;
        self.caret = end;
        self.reset_blink();
        true
    }

    pub fn move_left(&mut self, shift: bool, ctrl: bool) -> bool {
        let prev = (self.caret, self.anchor);
        if !shift && let Some((s, _)) = self.selection_range() {
            self.caret = s;
            self.anchor = s;
        } else if self.caret > 0 {
            self.caret = if ctrl {
                prev_word_boundary(&self.text, self.caret)
            } else {
                self.caret - 1
            };
            if !shift {
                self.anchor = self.caret;
            }
        }
        self.reset_blink();
        (self.caret, self.anchor) != prev
    }

    pub fn move_right(&mut self, shift: bool, ctrl: bool) -> bool {
        let prev = (self.caret, self.anchor);
        let len = self.char_len();
        if !shift && let Some((_, e)) = self.selection_range() {
            self.caret = e;
            self.anchor = e;
        } else if self.caret < len {
            self.caret = if ctrl {
                next_word_boundary(&self.text, self.caret)
            } else {
                self.caret + 1
            };
            if !shift {
                self.anchor = self.caret;
            }
        }
        self.reset_blink();
        (self.caret, self.anchor) != prev
    }

    pub fn move_home(&mut self, shift: bool) -> bool {
        let prev = (self.caret, self.anchor);
        self.caret = 0;
        if !shift {
            self.anchor = 0;
        }
        self.reset_blink();
        (self.caret, self.anchor) != prev
    }

    pub fn move_end(&mut self, shift: bool) -> bool {
        let prev = (self.caret, self.anchor);
        let len = self.char_len();
        self.caret = len;
        if !shift {
            self.anchor = len;
        }
        self.reset_blink();
        (self.caret, self.anchor) != prev
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((s, e)) = self.selection_range() else {
            return false;
        };
        let bs = char_to_byte(&self.text, s);
        let be = char_to_byte(&self.text, e);
        self.text.replace_range(bs..be, "");
        self.caret = s;
        self.anchor = s;
        self.reset_blink();
        true
    }

    pub fn insert_str(&mut self, raw: &str) -> bool {
        let clean: String = raw
            .chars()
            .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
            .collect();
        if clean.is_empty() {
            return false;
        }
        let had_sel = self.delete_selection();
        let avail = MAX_QUERY_CHARS.saturating_sub(self.char_len());
        if avail == 0 {
            return had_sel;
        }
        let to_insert: String = clean.chars().take(avail).collect();
        let added = to_insert.chars().count();
        let byte_pos = char_to_byte(&self.text, self.caret);
        self.text.insert_str(byte_pos, &to_insert);
        self.caret += added;
        self.anchor = self.caret;
        self.reset_blink();
        true
    }

    pub fn backspace(&mut self, ctrl: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret == 0 {
            return false;
        }
        let start = if ctrl {
            prev_word_boundary(&self.text, self.caret)
        } else {
            self.caret - 1
        };
        let bs = char_to_byte(&self.text, start);
        let be = char_to_byte(&self.text, self.caret);
        self.text.replace_range(bs..be, "");
        self.caret = start;
        self.anchor = start;
        self.reset_blink();
        true
    }

    pub fn delete(&mut self, ctrl: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.caret >= len {
            return false;
        }
        let end = if ctrl {
            next_word_boundary(&self.text, self.caret)
        } else {
            self.caret + 1
        };
        let bs = char_to_byte(&self.text, self.caret);
        let be = char_to_byte(&self.text, end);
        self.text.replace_range(bs..be, "");
        self.anchor = self.caret;
        self.reset_blink();
        true
    }

    pub fn ensure_caret_visible(&mut self, caret_x: f32, viewport_w: f32) {
        if viewport_w <= 8.0 {
            self.scroll_x = 0.0;
            return;
        }
        if caret_x < self.scroll_x {
            self.scroll_x = caret_x.max(0.0);
        } else if caret_x > self.scroll_x + viewport_w - 4.0 {
            self.scroll_x = (caret_x - viewport_w + 4.0).max(0.0);
        }
        if self.text.is_empty() {
            self.scroll_x = 0.0;
        }
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

fn prev_word_boundary(s: &str, from_char: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut i = from_char.min(chars.len());
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

fn next_word_boundary(s: &str, from_char: usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();
    let mut i = from_char.min(len);
    while i < len && !chars[i].is_whitespace() {
        i += 1;
    }
    while i < len && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

/// Writes UTF-16 text to the Windows clipboard cleanly (non-blocking, bounded).
pub fn set_clipboard_text(text: &str) -> bool {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_UNICODETEXT_FMT, Some(HANDLE(hmem.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hmem));
        }
        let _ = CloseClipboard();
        ok
    }
}

/// Reads UTF-16 text from the Windows clipboard if available.
pub fn get_clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let res = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT_FMT).ok()?;
            if handle.is_invalid() {
                return None;
            }
            let hmem = windows::Win32::Foundation::HGLOBAL(handle.0 as *mut c_void);
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 1024 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hmem);
            Some(s)
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Launches `path` elevated via UAC (`ShellExecuteW` with `"runas"` verb).
pub fn run_as_administrator(path: &str) {
    let verb = HSTRING::from("runas");
    let file = HSTRING::from(path);
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_input_supports_caret_selection_words_and_unicode() {
        let mut ti = TextInputState::new();
        assert!(ti.insert_str("Привет мир 123"));
        assert_eq!(ti.caret, 14);
        assert!(ti.select_all());
        assert_eq!(ti.selected_text(), "Привет мир 123");

        assert!(ti.move_left(false, false));
        assert_eq!(ti.caret, 0);
        assert_eq!(ti.selection_range(), None);

        assert!(ti.move_right(true, true)); // selects "Привет "
        assert_eq!(ti.selected_text(), "Привет ");
        assert!(ti.insert_str("Тест "));
        assert_eq!(ti.text, "Тест мир 123");

        assert!(ti.move_end(false));
        assert!(ti.backspace(true)); // deletes "123"
        assert_eq!(ti.text, "Тест мир ");

        assert!(ti.move_home(false));
        assert!(ti.delete(true)); // deletes "Тест "
        assert_eq!(ti.text, "мир ");

        assert!(ti.select_word_at(1));
        assert_eq!(ti.selected_text(), "мир");
        assert!(ti.delete(false));
        assert_eq!(ti.text, " ");
    }

    #[test]
    fn text_input_handles_single_digit_and_control_filtering() {
        let mut ti = TextInputState::new();
        assert!(ti.insert_str("1\r\n"));
        assert_eq!(ti.text, "1");
        assert_eq!(ti.caret, 1);
        assert!(!ti.insert_str("\x03\x01"));
        assert!(ti.backspace(false));
        assert_eq!(ti.text, "");
        assert_eq!(ti.caret, 0);
    }
}
