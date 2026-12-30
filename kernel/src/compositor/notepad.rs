// notepad app
use super::*;
use crate::keyboard::{
    KEY_DELETE, KEY_DOWN, KEY_END, KEY_HOME, KEY_LEFT, KEY_PAGE_DOWN, KEY_PAGE_UP, KEY_RIGHT, KEY_UP,
};

pub(super) fn populate_notepad(win: &mut Window) {
    win.app = AppState::Notepad {
        text: Vec::new(),
        caret: 0,
        top: 0,
        goal: None,
        dirty: false,
        file: None,
        status: "New note",
    };
    draw_notepad(win);
}

// 1 MiB max
pub(super) const NOTE_MAX_LEN: usize = 1024 * 1024;

const NOTE_LINE_H: usize = 24;

pub(super) static CLIPBOARD: spin::Mutex<Vec<u8>> = spin::Mutex::new(Vec::new());

// lines that fit
fn note_rows(win: &Window) -> usize {
    (win.h.saturating_sub(8 + 32) / NOTE_LINE_H).max(1)
}

fn note_width(win: &Window) -> usize {
    win.w.saturating_sub(24)
}

pub(super) fn draw_notepad(win: &mut Window) {
    let (rows, max_w) = (note_rows(win), note_width(win));
    let (w, h) = (win.w, win.h);
    let AppState::Notepad { text: note, caret, top, status, .. } = &mut win.app else {
        return;
    };
    win.pixels.fill(surface_bright());

    // keep cursor visible
    let caret_line = note_line_start(note, *caret, max_w);
    *top = note_line_start(note, (*top).min(caret_line), max_w);
    if note_lines_down(note, *top, rows - 1, max_w) < caret_line {
        *top = note_lines_up(note, caret_line, rows - 1, max_w);
    }

    let mut caret_at = (12, 8);
    let mut line = *top;
    for row in 0..rows {
        let y = 8 + row * NOTE_LINE_H;
        let (end, next) = note_line_end(note, line, max_w);
        let mut x = 12;
        let mut i = line;
        while i < end {
            if line == caret_line && i <= *caret {
                caret_at = (x, y);
            }
            if note[i] != b'\t' {
                framebuffer::draw_glyph(&mut win.pixels, w, x, y, note[i], text());
            }
            x += note_advance(note[i]);
            i += note_char_len(note, i);
        }
        if line == caret_line && *caret >= end {
            caret_at = (x, y);
        }
        match next {
            Some(n) => line = n,
            None => break,
        }
    }
    let status = *status;

    win_fill(win, caret_at.0, caret_at.1, 1, framebuffer::text_height(), text());
    if h > 40 {
        win_fill(win, 0, h - 28, w, 1, surface_border());
        framebuffer::draw_text(&mut win.pixels, w, 12, h - 24, status, text_dim());
    }
}

pub(super) fn handle_notepad_click(win: &mut Window, cx: usize, cy: usize) {
    let (row, max_w) = (cy.saturating_sub(8) / NOTE_LINE_H, note_width(win));
    let row = row.min(note_rows(win) - 1);
    if let AppState::Notepad { text, caret, top, goal, .. } = &mut win.app {
        let line = note_lines_down(text, *top, row, max_w);
        *caret = note_at_x(text, line, cx.saturating_sub(12), max_w);
        *goal = None;
    }
    draw_notepad(win);
}

pub(super) fn note_insert(win: &mut Window, s: &[u8]) {
    if let AppState::Notepad { text, caret, goal, dirty, status, .. } = &mut win.app {
        if text.len() + s.len() > NOTE_MAX_LEN {
            *status = "Note is full";
        } else if text.try_reserve(s.len()).is_err() {
            *status = "Out of memory";
        } else if !s.is_empty() {
            text.splice(*caret..*caret, s.iter().copied());
            *caret += s.len();
            *goal = None;
            *dirty = true;
            *status = "Not saved";
        }
    }
    draw_notepad(win);
}

pub(super) fn handle_notepad_key(win: &mut Window, byte: u8) {
    match byte {
        b'\n' | b' '..=b'~' => return note_insert(win, &[byte]),
        KEY_UP | KEY_DOWN | KEY_PAGE_UP | KEY_PAGE_DOWN => move_lines(win, byte),
        0x08 | KEY_DELETE => note_delete(win, byte),
        _ => move_sideways(win, byte),
    }
    draw_notepad(win);
}

fn note_delete(win: &mut Window, byte: u8) {
    let AppState::Notepad { text, caret, goal, dirty, status, .. } = &mut win.app else {
        return;
    };
    // backspace
    let start = if byte == 0x08 { note_prev(text, *caret) } else { *caret };
    let end = if byte == 0x08 { *caret } else { note_next(text, *caret) };
    if start == end {
        return;
    }
    text.drain(start..end);
    *caret = start;
    *goal = None;
    *dirty = true;
    *status = "Not saved";
}

fn move_sideways(win: &mut Window, byte: u8) {
    let max_w = note_width(win);
    let AppState::Notepad { text, caret, goal, .. } = &mut win.app else {
        return;
    };
    let line = note_line_start(text, *caret, max_w);
    *goal = None;
    match byte {
        KEY_LEFT => *caret = note_prev(text, *caret),
        KEY_RIGHT => *caret = note_next(text, *caret),
        KEY_HOME => *caret = line,
        KEY_END => *caret = note_at_x(text, line, usize::MAX, max_w),
        _ => {}
    }
}

fn move_lines(win: &mut Window, byte: u8) {
    let max_w = note_width(win);
    let page = note_rows(win).max(2) - 1;
    let AppState::Notepad { text, caret, goal, .. } = &mut win.app else {
        return;
    };
    let line = note_line_start(text, *caret, max_w);
    let new_line = match byte {
        KEY_UP => note_lines_up(text, line, 1, max_w),
        KEY_DOWN => note_lines_down(text, line, 1, max_w),
        KEY_PAGE_UP => note_lines_up(text, line, page, max_w),
        _ => note_lines_down(text, line, page, max_w),
    };
    // keep the same column
    let x = goal.unwrap_or_else(|| note_x(text, line, *caret));
    *goal = Some(x);
    *caret = note_at_x(text, new_line, x, max_w);
}

pub(super) fn open_note(mount: usize, path: &str, title: &str, content: Vec<u8>) {
    let file = Some((mount, path.to_string()));
    let open = WINDOWS
        .lock()
        .iter()
        .position(|w| matches!(&w.app, AppState::Notepad { file: f, .. } if *f == file));
    if let Some(id) = open {
        focus_window(id);
        return;
    }
    let plain = content.iter().all(|b| matches!(b, b' '..=b'~' | b'\n' | b'\r' | b'\t'));
    let status = if plain { "Opened" } else { "Opened (? = can't be shown, but is kept)" };
    let id = create_window(160, 110, 460, 320, title);
    if let Some(w) = WINDOWS.lock().get_mut(id) {
        w.app = AppState::Notepad {
            text: content,
            caret: 0,
            top: 0,
            goal: None,
            dirty: false,
            file,
            status,
        };
        draw_notepad(w);
    }
    mark_content_dirty();
}

pub(super) fn save_note(id: usize, ask: bool, then_close: bool) {
    let file = match WINDOWS.lock().get(id).map(|w| &w.app) {
        Some(AppState::Notepad { file, .. }) => file.clone(),
        _ => return,
    };
    let Some((mount, path)) = file.filter(|_| !ask) else {
        let name = free_name("NOTE", ".TXT");
        *RENAME.lock() = Some(RenameState {
            window: id,
            mount: 0,
            dir_path: Vec::new(),
            old_name: String::new(),
            text: name,
            saving: true,
            then_close,
            error: None,
        });
        mark_content_dirty();
        return;
    };
    let ok = with_note(id, |note| vfs::write_at(mount, &path, note)).unwrap_or(false);
    if let Some(w) = WINDOWS.lock().get_mut(id) {
        if let AppState::Notepad { dirty, status, .. } = &mut w.app {
            *dirty &= !ok;
            *status = if ok { "Saved" } else { "Couldn't save (disk full or read-only)" };
        }
        if ok && then_close {
            close_window(w);
        } else {
            draw_notepad(w);
        }
    }
    mark_content_dirty();
}

// borrow the text
fn with_note<R>(id: usize, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let note = match WINDOWS.lock().get_mut(id).map(|w| &mut w.app) {
        Some(AppState::Notepad { text, .. }) => core::mem::take(text),
        _ => return None,
    };
    let result = f(&note);
    // PUT THE TEXT BACK
    if let Some(AppState::Notepad { text, .. }) = WINDOWS.lock().get_mut(id).map(|w| &mut w.app) {
        *text = note;
    }
    Some(result)
}

fn name_taken(name: &str) -> bool {
    vfs::list().iter().any(|(n, _, _)| n.eq_ignore_ascii_case(name))
}

// NOTE.TXT, NOTE2.TXT
fn free_name(base: &str, ext: &str) -> String {
    let mut name = format!("{}{}", base, ext);
    let mut n = 2;
    while name_taken(&name) {
        name = format!("{}{}{}", base, n, ext);
        n += 1;
    }
    name
}

// save with new name
pub(super) fn finish_save_as(mut r: RenameState) {
    let name = r.text.to_ascii_uppercase();
    let valid = !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-~".contains(&b));
    let saved = if !valid {
        r.error = Some("Use letters and numbers, like NOTE.TXT");
        None
    } else if name_taken(&name) {
        r.error = Some("That name is taken");
        None
    } else {
        r.error = Some("Couldn't save (8 letters max, or disk full)");
        with_note(r.window, |note| vfs::write_new(&name, note)).flatten()
    };
    let Some(mount) = saved else {
        *RENAME.lock() = Some(r);
        return;
    };

    let mut windows = WINDOWS.lock();
    if let Some(w) = windows.get_mut(r.window) {
        w.title = [0; 32];
        w.title[..name.len()].copy_from_slice(name.as_bytes());
        w.title_len = name.len();
        if let AppState::Notepad { file, dirty, status, .. } = &mut w.app {
            *file = Some((mount, name));
            *dirty = false;
            *status = "Saved";
        }
        if r.then_close {
            close_window(w);
        } else {
            draw_notepad(w);
        }
    }
    // refresh Explorer
    for w in windows.iter_mut() {
        if let AppState::Explorer { mount, path, .. } = &w.app {
            let (mount, path) = (*mount, path.clone());
            load_explorer_dir(w, mount, path);
        }
    }
}
