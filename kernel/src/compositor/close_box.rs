// unsaved changes box
use super::*;

// note being closed
pub(super) static CLOSING: spin::Mutex<Option<usize>> = spin::Mutex::new(None);

pub(super) enum CloseAnswer {
    Save,
    Discard,
    Cancel,
}

// ask before closing
pub(super) fn request_close(w: &mut Window) {
    let mut rename = RENAME.lock();
    if rename.as_ref().is_some_and(|r| r.saving && r.window == w.id) {
        *rename = None;
    }
    drop(rename);

    let unsaved = match &w.app {
        // empty note is fine
        AppState::Notepad { text, file, dirty, .. } => *dirty && (file.is_some() || !text.is_empty()),
        _ => false,
    };
    if unsaved {
        *CLOSING.lock() = Some(w.id);
    } else {
        close_window(w);
    }
}

pub(super) fn close_window(w: &mut Window) {
    w.visible = false;
    if matches!(&w.app, AppState::Notepad { .. }) {
        w.app = AppState::None;
        w.title_len = 0;
        w.pixels = Vec::new();
    }
}

pub(super) fn answer_close(answer: CloseAnswer) {
    let Some(id) = CLOSING.lock().take() else { return };
    match answer {
        CloseAnswer::Save => {
            focus_window(id);
            save_note(id, false, true);
        }
        CloseAnswer::Discard => {
            if let Some(w) = WINDOWS.lock().get_mut(id) {
                close_window(w);
            }
        }
        CloseAnswer::Cancel => focus_window(id),
    }
    mark_content_dirty();
}

const CLOSE_BOX_W: usize = 380;
const CLOSE_BOX_H: usize = 124;

fn close_box_pos() -> (usize, usize) {
    let (sw, sh) = framebuffer::screen_size();
    (sw.saturating_sub(CLOSE_BOX_W) / 2, sh.saturating_sub(CLOSE_BOX_H) / 2)
}

// label, x, width
const CLOSE_BUTTONS: [(&str, usize, usize, CloseAnswer); 3] = [
    ("Save", 16, 108, CloseAnswer::Save),
    ("Don't Save", 136, 108, CloseAnswer::Discard),
    ("Cancel", 256, 108, CloseAnswer::Cancel),
];
const CLOSE_BUTTON_Y: usize = 76;
const CLOSE_BUTTON_H: usize = 32;

pub(super) fn close_box_hit(mx: i32, my: i32) -> Option<CloseAnswer> {
    let (x, y) = close_box_pos();
    let (dx, dy) = (mx - x as i32, my - (y + CLOSE_BUTTON_Y) as i32);
    if dy < 0 || dy >= CLOSE_BUTTON_H as i32 {
        return None;
    }
    CLOSE_BUTTONS
        .into_iter()
        .find(|b| dx >= b.1 as i32 && dx < (b.1 + b.2) as i32)
        .map(|b| b.3)
}

pub(super) fn draw_close_box() {
    let Some(id) = *CLOSING.lock() else { return };
    let name = match WINDOWS.lock().get(id).map(|w| &w.app) {
        Some(AppState::Notepad { file: Some((_, path)), .. }) => {
            path.rsplit('/').next().unwrap_or(path).to_string()
        }
        _ => String::from("this note"),
    };
    let (x, y) = close_box_pos();
    framebuffer::draw_drop_shadow(x, y, CLOSE_BOX_W, CLOSE_BOX_H, 10, 4);
    rounded_surface(x, y, CLOSE_BOX_W, CLOSE_BOX_H, 10, surface_bright(), surface_border());
    framebuffer::put_text(x + 16, y + 14, &format!("Save changes to {}?", name), text());
    framebuffer::put_text(x + 16, y + 42, "They'll be lost if you don't save.", text_dim());

    for (label, bx, bw, answer) in CLOSE_BUTTONS {
        let main = matches!(answer, CloseAnswer::Save);
        let fill = if main { accent() } else { surface() };
        let color = if main { framebuffer::rgb(0xFF, 0xFF, 0xFF) } else { text() };
        let by = y + CLOSE_BUTTON_Y;
        rounded_surface(x + bx, by, bw, CLOSE_BUTTON_H, 6, fill, surface_border());
        let tx = x + bx + (bw - framebuffer::text_width(label)) / 2;
        framebuffer::put_text(tx, by + (CLOSE_BUTTON_H - framebuffer::text_height()) / 2, label, color);
    }
}
