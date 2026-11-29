//! Single-line text editing widget (movable cursor, selection, word jumps,
//! horizontal scrolling) and zero-dependency system clipboard helpers.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use layout::{FontId, FontSet};

/// Single-line editable text field with UTF-8-safe cursor, selection, and horizontal scroll.
#[derive(Clone, Debug, Default)]
pub struct TextField {
    pub text: String,
    /// Caret byte offset into `text` (always on a UTF-8 char boundary).
    pub cursor: usize,
    /// Selection anchor byte offset (`anchor == cursor` means no active selection).
    pub anchor: usize,
    /// Horizontal scroll offset in CSS pixels for long text.
    pub scroll_x: f32,
}

impl TextField {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let len = text.len();
        Self {
            text,
            cursor: len,
            anchor: len,
            scroll_x: 0.0,
        }
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        let len = self.text.len();
        self.cursor = len;
        self.anchor = len;
        self.scroll_x = 0.0;
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns `(start, end)` byte offsets if a non-empty selection is active.
    #[inline]
    pub fn selection(&self) -> Option<(usize, usize)> {
        if self.anchor == self.cursor {
            None
        } else if self.anchor < self.cursor {
            Some((self.anchor, self.cursor))
        } else {
            Some((self.cursor, self.anchor))
        }
    }

    #[inline]
    pub fn selected_text(&self) -> &str {
        match self.selection() {
            Some((s, e)) => &self.text[s..e],
            None => "",
        }
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
    }

    pub fn clear_selection(&mut self) {
        self.anchor = self.cursor;
    }

    /// Deletes the active selection and places the cursor at its start.
    pub fn delete_selection(&mut self) -> bool {
        if let Some((start, end)) = self.selection() {
            self.text.replace_range(start..end, "");
            self.cursor = start;
            self.anchor = start;
            true
        } else {
            false
        }
    }

    /// Inserts `s` at the cursor (replacing any active selection), stripping control chars.
    pub fn insert_str(&mut self, s: &str) -> bool {
        let clean: String = s.chars().filter(|&c| !c.is_control()).collect();
        if clean.is_empty() {
            return false;
        }
        self.delete_selection();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.anchor = self.cursor;
        true
    }

    /// Deletes selection or the character/word immediately before the cursor.
    pub fn backspace(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let target = if word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_char_boundary(&self.text, self.cursor)
        };
        self.text.replace_range(target..self.cursor, "");
        self.cursor = target;
        self.anchor = target;
        true
    }

    /// Deletes selection or the character/word immediately after the cursor.
    pub fn delete_forward(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let target = if word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_char_boundary(&self.text, self.cursor)
        };
        self.text.replace_range(self.cursor..target, "");
        self.anchor = self.cursor;
        true
    }

    pub fn move_left(&mut self, word: bool, extend_selection: bool) {
        if !extend_selection && let Some((start, _)) = self.selection() {
            self.cursor = start;
            self.anchor = start;
            return;
        }
        self.cursor = if word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_char_boundary(&self.text, self.cursor)
        };
        if !extend_selection {
            self.anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, word: bool, extend_selection: bool) {
        if !extend_selection && let Some((_, end)) = self.selection() {
            self.cursor = end;
            self.anchor = end;
            return;
        }
        self.cursor = if word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_char_boundary(&self.text, self.cursor)
        };
        if !extend_selection {
            self.anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend_selection: bool) {
        self.cursor = 0;
        if !extend_selection {
            self.anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend_selection: bool) {
        self.cursor = self.text.len();
        if !extend_selection {
            self.anchor = self.cursor;
        }
    }

    /// Places the cursor at the character boundary closest to `rel_x` (relative to text box left).
    pub fn set_cursor_from_x(
        &mut self,
        rel_x: f32,
        fonts: &FontSet,
        font_id: FontId,
        font_size: f32,
        extend_selection: bool,
    ) {
        let target_x = (rel_x + self.scroll_x).max(0.0);
        let mut accum = 0.0f32;
        let mut best_idx = 0usize;

        for (byte_idx, ch) in self.text.char_indices() {
            let adv = fonts.char_advance(font_id, ch, font_size);
            if target_x < accum + adv * 0.5 {
                best_idx = byte_idx;
                break;
            }
            accum += adv;
            best_idx = byte_idx + ch.len_utf8();
        }

        self.cursor = best_idx;
        if !extend_selection {
            self.anchor = best_idx;
        }
    }

    /// Adjusts `scroll_x` so the caret remains inside `[0, visible_width]`.
    pub fn ensure_cursor_visible(
        &mut self,
        visible_width: f32,
        fonts: &FontSet,
        font_id: FontId,
        font_size: f32,
    ) {
        if visible_width <= 8.0 {
            self.scroll_x = 0.0;
            return;
        }
        let cursor_x = fonts.measure_text(font_id, &self.text[..self.cursor], font_size);
        let total_w = fonts.measure_text(font_id, &self.text, font_size);
        let margin = 8.0f32.min(visible_width * 0.25);

        if cursor_x < self.scroll_x {
            self.scroll_x = (cursor_x - margin).max(0.0);
        } else if cursor_x > self.scroll_x + visible_width - 2.0 {
            self.scroll_x = (cursor_x - visible_width + margin).max(0.0);
        }

        let max_scroll = (total_w - visible_width + 4.0).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll);
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let ch = s[idx..].chars().next().unwrap();
    idx + ch.len_utf8()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    // Skip any non-word chars immediately to the left
    while i > 0 {
        let p = prev_char_boundary(s, i);
        let ch = s[p..i].chars().next().unwrap();
        if is_word_char(ch) {
            break;
        }
        i = p;
    }
    // Skip word chars
    while i > 0 {
        let p = prev_char_boundary(s, i);
        let ch = s[p..i].chars().next().unwrap();
        if !is_word_char(ch) {
            break;
        }
        i = p;
    }
    i
}

fn next_word_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    // Skip current word chars
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if !is_word_char(ch) {
            break;
        }
        i += ch.len_utf8();
    }
    // Skip trailing non-word separators
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if is_word_char(ch) {
            break;
        }
        i += ch.len_utf8();
    }
    i
}

// ---- Zero-dependency Linux Clipboard Helpers ----

static FALLBACK_CLIPBOARD: OnceLock<Mutex<String>> = OnceLock::new();

fn fallback_clipboard() -> &'static Mutex<String> {
    FALLBACK_CLIPBOARD.get_or_init(|| Mutex::new(String::new()))
}

/// Reads UTF-8 text from the system clipboard (`wl-paste`, `xclip`, or `xsel`),
/// falling back to an in-process buffer if no system clipboard utility is present.
pub fn read_clipboard() -> Option<String> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

    let candidates: &[(&str, &[&str])] = if is_wayland {
        &[
            ("wl-paste", &["-n"]),
            ("xclip", &["-o", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--output"]),
        ]
    } else {
        &[
            ("xclip", &["-o", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--output"]),
            ("wl-paste", &["-n"]),
        ]
    };

    for &(bin, args) in candidates {
        if let Ok(out) = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
            && let Ok(text) = String::from_utf8(out.stdout)
        {
            return Some(text);
        }
    }

    let fb = fallback_clipboard().lock().ok()?;
    if fb.is_empty() {
        None
    } else {
        Some(fb.clone())
    }
}

/// Writes UTF-8 text to the system clipboard (`wl-copy`, `xclip`, or `xsel`) and updates fallback.
pub fn write_clipboard(text: &str) {
    if let Ok(mut fb) = fallback_clipboard().lock() {
        *fb = text.to_string();
    }

    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[(&str, &[&str])] = if is_wayland {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-i", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[
            ("xclip", &["-i", "-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
            ("wl-copy", &[]),
        ]
    };

    for &(bin, args) in candidates {
        // Stdio::null() for stdout/stderr prevents hanging on `xclip`'s forked selection daemon.
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if let Ok(status) = child.wait()
                && status.success()
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_movement_selection_and_editing() {
        let mut f = TextField::new("https://example.com/path");
        assert_eq!(f.cursor, f.text.len());

        // Move left 4 chars ("path") and select them
        for _ in 0..4 {
            f.move_left(false, true);
        }
        assert_eq!(f.selected_text(), "path");

        // Replace selection with "wiki"
        f.insert_str("wiki");
        assert_eq!(f.as_str(), "https://example.com/wiki");
        assert!(f.selection().is_none());

        // Word-left jump and backspace
        f.move_left(true, false);
        assert_eq!(&f.text[f.cursor..], "wiki");
        f.delete_forward(true);
        assert_eq!(f.as_str(), "https://example.com/");

        // Home, insert, End, select all, backspace
        f.move_home(false);
        assert_eq!(f.cursor, 0);
        f.move_right(false, false);
        f.backspace(false);
        assert_eq!(f.as_str(), "ttps://example.com/");
        f.insert_str("h");
        assert_eq!(f.as_str(), "https://example.com/");

        f.select_all();
        assert_eq!(f.selected_text(), "https://example.com/");
        f.insert_str("https://laindex.net/\n");
        assert_eq!(f.as_str(), "https://laindex.net/");
    }
}
