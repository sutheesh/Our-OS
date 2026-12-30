//! macOS-inspired compositor and window manager.
//!
//! Windows 11 light & dark themes, switchable from the menu bar. Features:
//! - Top menu bar with the OS name and a live clock/date (CMOS RTC)
//! - Bottom dock with a Launchpad launcher and all app icons
//! - Centered Launchpad (app grid) with a search box and recommended files
//! - Rounded-corner windows with right-side caption controls (minimize/maximize/close)
//! - Real acrylic: the back buffer is box-blurred behind translucent surfaces

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::framebuffer;
use crate::html;
use crate::keyboard::CTRL_S;
use crate::mouse;
use crate::net;
use crate::rtc;
use crate::vfs;
use crate::wallpapers;

mod close_box;
mod note_lines;
mod notepad;

use close_box::*;
use note_lines::*;
use notepad::*;

/// Height of the macOS-style top menu bar.
pub const MENU_BAR_H: usize = 28;

/// Height of the macOS-style bottom dock.
pub const DOCK_H: usize = 72;

/// Height of a window's title bar.
pub const TITLE_H: usize = 32;

// ── Theme (Windows 11 light & dark palettes) ────────────────────────────────
//
// Colors are read through the accessor functions below, which consult the
// global `THEME` flag so the whole shell can be restyled at runtime.

#[derive(Clone, Copy)]
struct Theme {
    wall_top: u32,
    wall_mid: u32,
    wall_bot: u32,
    surface: u32,
    surface_bright: u32,
    surface_border: u32,
    text: u32,
    text_dim: u32,
    accent: u32,
    danger: u32,
}

const LIGHT: Theme = Theme {
    wall_top: framebuffer::rgb(0x1B, 0x4A, 0x8F),
    wall_mid: framebuffer::rgb(0x6B, 0xA6, 0xE6),
    wall_bot: framebuffer::rgb(0xE9, 0xF1, 0xFB),
    surface: framebuffer::rgb(0xF3, 0xF3, 0xF3),
    surface_bright: framebuffer::rgb(0xFF, 0xFF, 0xFF),
    surface_border: framebuffer::rgb(0xE0, 0xE0, 0xE0),
    text: framebuffer::rgb(0x1A, 0x1A, 0x1A),
    text_dim: framebuffer::rgb(0x6E, 0x6E, 0x6E),
    accent: framebuffer::rgb(0x00, 0x67, 0xC0),
    danger: framebuffer::rgb(0xC4, 0x2B, 0x1C),
};

const DARK: Theme = Theme {
    wall_top: framebuffer::rgb(0x0B, 0x12, 0x20),
    wall_mid: framebuffer::rgb(0x16, 0x20, 0x3A),
    wall_bot: framebuffer::rgb(0x1E, 0x29, 0x36),
    surface: framebuffer::rgb(0x20, 0x20, 0x20),
    surface_bright: framebuffer::rgb(0x2D, 0x2D, 0x2D),
    surface_border: framebuffer::rgb(0x3A, 0x3A, 0x3A),
    text: framebuffer::rgb(0xFF, 0xFF, 0xFF),
    text_dim: framebuffer::rgb(0x9A, 0x9A, 0x9A),
    accent: framebuffer::rgb(0x4C, 0xC2, 0xFF),
    danger: framebuffer::rgb(0xE5, 0x48, 0x4D),
};

/// `false` = light, `true` = dark.
static THEME: AtomicBool = AtomicBool::new(false);

/// The currently active theme.
fn theme() -> Theme {
    if THEME.load(Ordering::Relaxed) { DARK } else { LIGHT }
}

/// Toggle between the light and dark themes and restyle open windows.
fn toggle_theme() {
    let dark = THEME.load(Ordering::Relaxed);
    THEME.store(!dark, Ordering::Relaxed);
    restyle_windows();
    mark_content_dirty();
}

/// Re-render every open window's content with the current theme colors.
fn restyle_windows() {
    let mut windows = WINDOWS.lock();
    for w in windows.iter_mut() {
        for p in w.pixels.iter_mut() {
            *p = surface_bright();
        }
        // Explorer and FileView carry state (navigation depth / loaded
        // text) that a title-based `populate_app` re-dispatch can't
        // reconstruct — Explorer would reset to the root and FileView has
        // no title-keyed populate function at all, so it'd just go blank.
        // Redraw those from their own state instead of re-populating.
        match &w.app {
            AppState::Explorer { mount, path, .. } => {
                let (mount, path) = (*mount, path.clone());
                load_explorer_dir(w, mount, path);
            }
            AppState::FileView { .. } => draw_file_view(w),
            AppState::Notepad { .. } => draw_notepad(w),
            _ => {
                let mut name = [0u8; 32];
                let n = w.title_len.min(31);
                name[..n].copy_from_slice(&w.title[..n]);
                let app = core::str::from_utf8(&name[..n]).unwrap_or("");
                populate_app(w, app);
            }
        }
    }
}

fn wall_top() -> u32 { theme().wall_top }
fn wall_mid() -> u32 { theme().wall_mid }
fn wall_bot() -> u32 { theme().wall_bot }
fn surface() -> u32 { theme().surface }
fn surface_bright() -> u32 { theme().surface_bright }
fn surface_border() -> u32 { theme().surface_border }
fn text() -> u32 { theme().text }
fn text_dim() -> u32 { theme().text_dim }
fn accent() -> u32 { theme().accent }
fn danger() -> u32 { theme().danger }

// ── Wallpaper gallery ────────────────────────────────────────────────────────
//
// The desktop wallpaper is one of a small set of presets, selected either from
// Settings → Personalization or the desktop's right-click menu. Index 0 is
// the default: a gradient that follows the light/dark theme.

/// One selectable wallpaper.
#[derive(Clone, Copy)]
enum WallpaperSpec {
    /// The light/dark theme gradient (the default).
    Theme,
    /// A fixed three-stop vertical gradient.
    Gradient { top: u32, mid: u32, bot: u32 },
    /// A solid colour.
    Solid(u32),
    /// An embedded bitmap wallpaper (`wallpapers::WALLPAPER_BMPS` index).
    Bitmap(usize),
}

/// The gallery, in display order. `WALLPAPER_NAMES` holds the matching label
/// for each entry — keep the two arrays the same length.
const WALLPAPERS: &[WallpaperSpec] = &[
    WallpaperSpec::Theme,
    WallpaperSpec::Gradient { top: 0x1B4A8F, mid: 0x6BA6E6, bot: 0xE9F1FB },
    WallpaperSpec::Gradient { top: 0x2D1B4E, mid: 0xC8505F, bot: 0xFFB26B },
    WallpaperSpec::Solid(0x3A3F47),
    WallpaperSpec::Bitmap(0),
    WallpaperSpec::Bitmap(1),
];

const WALLPAPER_NAMES: &[&str] = &["Default", "Blue Sky", "Sunset", "Slate", "Peaks", "Aurora"];

/// Index into [`WALLPAPERS`] of the currently active wallpaper.
static WALLPAPER_IDX: AtomicUsize = AtomicUsize::new(0);

/// Switch the desktop wallpaper to gallery entry `idx`.
fn apply_wallpaper(idx: usize) {
    if idx < WALLPAPERS.len() {
        WALLPAPER_IDX.store(idx, Ordering::Relaxed);
        mark_content_dirty();
    }
}

/// Applications available in the taskbar and Start menu. Each has a matching
/// vector icon drawn by [`draw_app_icon`].
const APPS: &[&str] = &[
    "Explorer",
    "Terminal",
    "Notepad",
    "Settings",
    "Calculator",
    "About OS",
    "Chrome",
];

/// Dock icon size and spacing. Index 0 is the Launchpad launcher; the rest are
/// the apps in [`APPS`].
const DOCK_ICON: usize = 48;
const DOCK_GAP: usize = 12;

/// Width of a menu-bar status item (the theme toggle).
const MENU_ITEM_W: usize = 28;

// ── Window state ─────────────────────────────────────────────────────────────

/// Which screen the Settings window is showing.
#[derive(Clone, Copy, PartialEq)]
enum SettingsPage {
    /// The top-level list of categories.
    Main,
    /// The wallpaper gallery.
    Personalization,
}

/// A browser tab: title, current URL, decoded HTML, and back/forward history.
struct Tab {
    title: String,
    url: String,
    html: String,
    status: TabStatus,
    history: Vec<String>,
    hist_pos: usize,
    /// Clickable link regions from the last render (client coordinates).
    links: Vec<html::LinkRegion>,
    /// Text fields on the current page: region + the user's typed value.
    fields: Vec<(html::FieldRegion, String)>,
    /// Submit buttons from the last render (for click hit-testing).
    buttons: Vec<html::ButtonRegion>,
    /// Index into `fields` of the focused field, or `None`.
    focused_field: Option<usize>,
}

/// Loading state of a browser tab.
#[derive(Clone, Copy, PartialEq)]
enum TabStatus {
    /// A fresh tab with no page loaded yet.
    Empty,
    Loading,
    Ok,
    Error,
}

impl Tab {
    fn new() -> Tab {
        Tab {
            title: String::from("New Tab"),
            url: String::new(),
            html: String::new(),
            status: TabStatus::Empty,
            history: Vec::new(),
            hist_pos: 0,
            links: Vec::new(),
            fields: Vec::new(),
            buttons: Vec::new(),
            focused_field: None,
        }
    }
}

/// Per-app state carried by a window, so an app can remember things like the
/// File Explorer's entry list and selection across repaints.
#[derive(Default)]
enum AppState {
    #[default]
    None,
    Explorer {
        /// `None` while showing the merged root (every mount's root,
        /// concatenated); `Some(i)` once navigated into mount `i`'s
        /// subdirectory tree.
        mount: Option<usize>,
        /// Path components below that mount's root (always empty while
        /// `mount` is `None` — the merged root has no path of its own).
        path: Vec<String>,
        /// `(name, is_dir, owning mount index)` for every listed entry —
        /// tracked per-entry (not just once for the whole window) because
        /// the merged root view can mix entries from several mounts.
        entries: Vec<(String, bool, usize)>,
        /// Currently highlighted row, if any. Index 0 is the synthetic
        /// ".." row when `path` is non-empty, so real entries start at 1
        /// in that case (0 otherwise).
        selected: Option<usize>,
    },
    Settings {
        /// The screen currently shown in the window.
        page: SettingsPage,
    },
    /// A read-only view of a file's contents, opened by double-clicking it
    /// in the File Explorer.
    FileView { text: String },
    Notepad {
        // raw bytes
        text: Vec<u8>,
        caret: usize,
        // first visible line
        top: usize,
        // column for Up/Down
        goal: Option<usize>,
        // not saved yet
        dirty: bool,
        // mount and path
        file: Option<(usize, String)>,
        status: &'static str,
    },
    /// The Chrome-shaped browser.
    Browser {
        tabs: Vec<Tab>,
        active: usize,
        omnibox: String,
        omnibox_focus: bool,
    },
}

/// A window with position, title, client pixel buffer, and state.
pub struct Window {
    /// Stable id == index into [`WINDOWS`] (needed to defer work that must
    /// run after the window lock is released, e.g. browser fetches).
    pub id: usize,
    pub x: i32,
    pub y: i32,
    pub w: usize,
    pub h: usize,
    pub z: u32,
    pub title: [u8; 32],
    pub title_len: usize,
    pub pixels: Vec<u32>,
    pub focused: bool,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub prev_x: i32,
    pub prev_y: i32,
    pub prev_w: usize,
    pub prev_h: usize,
    pub cx: usize,
    pub cy: usize,
    /// Per-app state; private to the compositor.
    app: AppState,
}

/// All windows, indexed by window ID.
static WINDOWS: spin::Mutex<Vec<Window>> = spin::Mutex::new(Vec::new());

/// Monotonically increasing z-order counter.
static NEXT_Z: AtomicU32 = AtomicU32::new(1);

/// In-progress window drag state.
struct Drag {
    window: usize,
    off_x: i32,
    off_y: i32,
}

static DRAG: spin::Mutex<Option<Drag>> = spin::Mutex::new(None);
static PREV_LEFT: AtomicBool = AtomicBool::new(false);
static PREV_RIGHT: AtomicBool = AtomicBool::new(false);

/// Start menu open toggle.
static START_OPEN: AtomicBool = AtomicBool::new(false);

/// Initialize the compositor. No windows open at boot; applications launch on
/// demand when clicked in the taskbar or Start menu.
pub fn init() {
    mark_content_dirty();
}

/// Create a new window and return its ID.
pub fn create_window(x: i32, y: i32, w: usize, h: usize, title: &str) -> usize {
    let mut windows = WINDOWS.lock();
    let id = windows.len();
    let mut pixels = Vec::new();
    pixels.resize(w * h, surface_bright());
    let mut title_buf = [0u8; 32];
    let n = title.len().min(31);
    title_buf[..n].copy_from_slice(&title.as_bytes()[..n]);

    windows.push(Window {
        id,
        x,
        y,
        w,
        h,
        z: NEXT_Z.fetch_add(1, Ordering::Relaxed),
        title: title_buf,
        title_len: n,
        pixels,
        focused: true,
        visible: true,
        minimized: false,
        maximized: false,
        prev_x: x,
        prev_y: y,
        prev_w: w,
        prev_h: h,
        cx: 12,
        cy: 8,
        app: AppState::None,
    });

    for (j, other) in windows.iter_mut().enumerate() {
        other.focused = j == id;
    }

    mark_content_dirty();
    id
}

/// Fill a rectangle in a window's client buffer.
pub fn fill_window(id: usize, x: usize, y: usize, w: usize, h: usize, color: u32) -> bool {
    let mut windows = WINDOWS.lock();
    let Some(win) = windows.get_mut(id) else {
        return false;
    };
    let x1 = x.saturating_add(w).min(win.w);
    let y1 = y.saturating_add(h).min(win.h);
    for yy in y..y1 {
        for xx in x..x1 {
            win.pixels[yy * win.w + xx] = color;
        }
    }
    mark_content_dirty();
    true
}

// ── App windows ──────────────────────────────────────────────────────────────

/// Create a new application window and populate it with the app's content.
fn create_app_window(app: &str) -> usize {
    let id = create_window(120, 90, 460, 300, app);
    let mut windows = WINDOWS.lock();
    if let Some(win) = windows.get_mut(id) {
        populate_app(win, app);
    }
    mark_content_dirty();
    id
}

/// Fill a newly-created window's client buffer with app-specific content.
fn populate_app(win: &mut Window, app: &str) {
    match app {
        "Terminal" => populate_terminal(win),
        "Explorer" => populate_explorer(win),
        "Notepad" => populate_notepad(win),
        "Settings" => populate_settings(win),
        "Calculator" => populate_calculator(win),
        "About OS" => populate_about(win),
        "Chrome" => populate_chrome(win),
        _ => {}
    }
}

fn populate_terminal(win: &mut Window) {
    framebuffer::draw_text(&mut win.pixels, win.w, 12, 8, "Windows Terminal", text());
    win.cy = 8 + framebuffer::text_height() + 6;
    let prompt = "C:\\Users\\os> ";
    framebuffer::draw_text(&mut win.pixels, win.w, 12, win.cy, prompt, text_dim());
    win.cx = 12 + framebuffer::text_width(prompt);
}

/// Row height of a File Explorer entry (shared by drawing and click mapping).
const EXPLORER_ROW_H: usize = 26;

/// Y offset where the File Explorer's first entry row starts (below the
/// "This PC" header and its divider).
const EXPLORER_ROWS_Y: i32 = 40;

fn populate_explorer(win: &mut Window) {
    load_explorer_dir(win, None, Vec::new());
}

/// (Re)populate an Explorer window's listing for `(mount, path)` and repaint
/// it. `mount = None` is the merged root (every mount's root, concatenated);
/// `Some(i)` with `path` is mount `i`'s subdirectory at that path. Used for
/// the initial open, descending into a folder, going back up, and Refresh —
/// anything that needs to reload what the window is currently showing.
fn load_explorer_dir(win: &mut Window, mount: Option<usize>, path: Vec<String>) {
    let mut entries = match mount {
        None => vfs::list(),
        Some(m) => vfs::list_at(m, &path.join("/")),
    };
    // Directories first, then alphabetical — the classic file-manager order.
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    win.app = AppState::Explorer {
        mount,
        path,
        entries,
        selected: None,
    };
    draw_explorer(win);
}

/// Repaint a window's client area from its current [`AppState`].
fn draw_explorer(win: &mut Window) {
    // Fresh canvas (restyle / resize may have left stale pixels).
    for p in win.pixels.iter_mut() {
        *p = surface_bright();
    }
    // Snapshot the app state so we can freely call `&mut win` drawing helpers
    // below without fighting the borrow checker (entries are few).
    let (path, entries, selected) = match &win.app {
        AppState::Explorer { path, entries, selected, .. } => {
            (path.clone(), entries.clone(), *selected)
        }
        _ => return,
    };

    let header = if path.is_empty() {
        String::from("This PC")
    } else {
        format!("This PC > {}", path.join(" > "))
    };
    framebuffer::draw_text(&mut win.pixels, win.w, 12, 8, &header, text());
    win_fill(win, 12, 30, win.w - 24, 1, surface_border());

    // A synthetic ".." row (index 0) navigates back up when not at the
    // merged root; real entries follow it, shifted by one row.
    let up = !path.is_empty();
    let mut y = EXPLORER_ROWS_Y as usize;
    if up {
        if selected == Some(0) {
            win_fill(win, 4, y - 4, win.w - 8, EXPLORER_ROW_H, lerp_color(surface_bright(), accent(), 45));
        }
        win_mini_folder(win, 12, y + 2);
        framebuffer::draw_text(&mut win.pixels, win.w, 36, y, "..", text_dim());
        y += EXPLORER_ROW_H;
    }
    for (i, (name, is_dir, _)) in entries.iter().enumerate() {
        let row = i + if up { 1 } else { 0 };
        if selected == Some(row) {
            win_fill(
                win,
                4,
                y - 4,
                win.w - 8,
                EXPLORER_ROW_H,
                lerp_color(surface_bright(), accent(), 45),
            );
        }
        if *is_dir {
            win_mini_folder(win, 12, y + 2);
        } else {
            win_mini_file(win, 12, y + 2);
        }
        framebuffer::draw_text(
            &mut win.pixels,
            win.w,
            36,
            y,
            name,
            if *is_dir { text() } else { text_dim() },
        );
        y += EXPLORER_ROW_H;
    }
}

// open file
fn open_file_viewer(mount: usize, path: &str, title: &str) {
    const MAX_PREVIEW: usize = 16 * 1024;
    let Some(content) = vfs::read_all_at(mount, path) else {
        crate::serial_println!("[explorer] could not open '{}'", path);
        return;
    };
    if content.len() <= NOTE_MAX_LEN {
        open_note(mount, path, title, content);
        return;
    }

    let text = String::from_utf8_lossy(&content[..MAX_PREVIEW]).into_owned();
    drop(content);
    let id = create_window(160, 110, 460, 320, title);
    let mut windows = WINDOWS.lock();
    if let Some(w) = windows.get_mut(id) {
        w.app = AppState::FileView { text };
        draw_file_view(w);
    }
    drop(windows);
    mark_content_dirty();
}

/// Repaint a [`AppState::FileView`] window's client area with its text.
fn draw_file_view(win: &mut Window) {
    for p in win.pixels.iter_mut() {
        *p = surface_bright();
    }
    let AppState::FileView { text: content } = &win.app else {
        return;
    };
    let line_h = framebuffer::text_height() + 4;
    let mut y = 8;
    for line in content.lines() {
        if y + framebuffer::text_height() > win.h {
            break;
        }
        framebuffer::draw_text(&mut win.pixels, win.w, 12, y, line, text());
        y += line_h;
    }
}

/// Fill a rounded rectangle into a window's client pixel buffer (solid).
fn win_rounded_rect(win: &mut Window, x: usize, y: usize, w: usize, h: usize, r: usize, color: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let r = r.min(w / 2).min(h / 2);
    let x1 = x.saturating_add(w).min(win.w);
    let y1 = y.saturating_add(h).min(win.h);
    for yy in y..y1 {
        let dy = yy - y;
        for xx in x..x1 {
            let dx = xx - x;
            if inside_rounded_rect(dx, dy, w, h, r) {
                win.pixels[yy * win.w + xx] = color;
            }
        }
    }
}

/// Whether a point `(dx, dy)` lies inside a `w x h` rounded rectangle with
/// corner radius `r` (mirrors `framebuffer::inside_rounded_rect`).
fn inside_rounded_rect(dx: usize, dy: usize, w: usize, h: usize, r: usize) -> bool {
    let in_top_left = dx < r && dy < r;
    let in_top_right = dx >= w - r && dy < r;
    let in_bottom_left = dx < r && dy >= h - r;
    let in_bottom_right = dx >= w - r && dy >= h - r;
    if !(in_top_left || in_top_right || in_bottom_left || in_bottom_right) {
        return true;
    }
    let (cx, cy) = if in_top_left {
        (r as i32 - 1 - dx as i32, r as i32 - 1 - dy as i32)
    } else if in_top_right {
        (dx as i32 - (w - r) as i32, r as i32 - 1 - dy as i32)
    } else if in_bottom_left {
        (r as i32 - 1 - dx as i32, dy as i32 - (h - r) as i32)
    } else {
        (dx as i32 - (w - r) as i32, dy as i32 - (h - r) as i32)
    };
    let rr = r as i32;
    cx * cx + cy * cy <= rr * rr
}

/// A 16x14 amber folder with a lighter rounded tab and a darker bottom fold —
/// the same shape family as the dock's folder icon, so directories read as
/// folders at a glance.
fn win_mini_folder(win: &mut Window, ox: usize, oy: usize) {
    let body = framebuffer::rgb(0xF5, 0xB3, 0x01);
    let tab = framebuffer::rgb(0xF9, 0xCB, 0x5E);
    let shade = framebuffer::rgb(0xD9, 0x9E, 0x00);
    // Tab (sits above and overlapping the body).
    win_rounded_rect(win, ox + 1, oy, 8, 5, 1, tab);
    // Body.
    win_rounded_rect(win, ox, oy + 3, 16, 11, 2, body);
    // A darker strip along the body's bottom for a subtle 3D fold.
    win_fill(win, ox + 2, oy + 12, 12, 1, shade);
}

/// A 16x14 white file page with a folded top-right corner and grey text lines.
fn win_mini_file(win: &mut Window, ox: usize, oy: usize) {
    let page = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    let border = framebuffer::rgb(0xC8, 0xC8, 0xC8);
    let fold = framebuffer::rgb(0xE0, 0xE0, 0xE0);
    let grey = framebuffer::rgb(0xAF, 0xAF, 0xAF);
    // Page outline + body.
    win_rounded_rect(win, ox, oy + 1, 14, 13, 2, border);
    win_rounded_rect(win, ox + 1, oy + 2, 12, 11, 2, page);
    // Folded corner: a small triangle in the page's top-right.
    for j in 0..4 {
        for i in 0..(4 - j) {
            win_fill(win, ox + 13 - i, oy + 2 + j, 1, 1, fold);
        }
    }
    // Text lines.
    win_fill(win, ox + 3, oy + 6, 7, 1, grey);
    win_fill(win, ox + 3, oy + 9, 7, 1, grey);
}

// bring window to front
fn focus_window(id: usize) {
    let mut windows = WINDOWS.lock();
    for (i, w) in windows.iter_mut().enumerate() {
        w.focused = i == id;
        if i == id {
            w.visible = true;
            w.minimized = false;
            w.z = NEXT_Z.fetch_add(1, Ordering::Relaxed);
        }
    }
    mark_content_dirty();
}

fn populate_settings(win: &mut Window) {
    // Preserve the page already stored on the window (fresh windows default to
    // Main); repopulate it from scratch either way.
    let page = match &win.app {
        AppState::Settings { page } => *page,
        _ => SettingsPage::Main,
    };
    win.app = AppState::Settings { page };
    for p in win.pixels.iter_mut() {
        *p = surface_bright();
    }
    match page {
        SettingsPage::Main => draw_settings_list(win),
        SettingsPage::Personalization => draw_personalization(win),
    }
}

fn draw_settings_list(win: &mut Window) {
    let items = ["System", "Display", "Sound", "Network", "Personalization", "About"];
    let mut y = 8;
    for it in items {
        // The Personalization row opens the wallpaper gallery — hint that it's
        // clickable with the accent colour.
        let color = if it == "Personalization" { accent() } else { text() };
        framebuffer::draw_text(&mut win.pixels, win.w, 12, y, it, color);
        y += framebuffer::text_height() + 12;
    }
}

// ── Personalization / wallpaper gallery ──────────────────────────────────────

/// Gallery grid: 3 swatches per row.
const SWATCH_COLS: usize = 3;
const SWATCH_W: usize = 120;
const SWATCH_H: usize = 70;
const SWATCH_GAP_X: usize = 14;
/// Gap between a swatch and the label under it.
const SWATCH_LABEL_H: usize = 16;
const SWATCH_GAP_Y: usize = 20;

/// Top-left corner of gallery swatch `i` within the window's client area.
fn swatch_pos(i: usize) -> (usize, usize) {
    let col = i % SWATCH_COLS;
    let row = i / SWATCH_COLS;
    (
        12 + col * (SWATCH_W + SWATCH_GAP_X),
        44 + row * (SWATCH_H + SWATCH_LABEL_H + SWATCH_GAP_Y),
    )
}

fn draw_personalization(win: &mut Window) {
    // Header: back chip + title.
    win_fill(win, 12, 10, 56, 24, surface());
    win_rect_outline(win, 12, 10, 56, 24, surface_border());
    framebuffer::draw_text(&mut win.pixels, win.w, 20, 15, "< Back", text());
    framebuffer::draw_text(&mut win.pixels, win.w, 80, 15, "Wallpaper", text());

    let sel = WALLPAPER_IDX.load(Ordering::Relaxed);
    for (i, spec) in WALLPAPERS.iter().enumerate() {
        let (x, y) = swatch_pos(i);
        if i == sel {
            // Accent ring around the active swatch.
            win_fill(win, x - 2, y - 2, SWATCH_W + 4, SWATCH_H + 4, accent());
        }
        win_wallpaper_preview(win, x, y, SWATCH_W, SWATCH_H, *spec);
        let label = WALLPAPER_NAMES[i];
        let lx = x + (SWATCH_W - framebuffer::text_width(label)) / 2;
        framebuffer::draw_text(
            &mut win.pixels,
            win.w,
            lx,
            y + SWATCH_H + 3,
            label,
            if i == sel { accent() } else { text_dim() },
        );
    }
}

/// Draw a miniature of wallpaper `spec` into the window's client buffer.
fn win_wallpaper_preview(win: &mut Window, x: usize, y: usize, w: usize, h: usize, spec: WallpaperSpec) {
    match spec {
        WallpaperSpec::Theme => {
            win_gradient(win, x, y, w, h, wall_top(), wall_mid(), wall_bot())
        }
        WallpaperSpec::Gradient { top, mid, bot } => {
            win_gradient(win, x, y, w, h, top, mid, bot)
        }
        WallpaperSpec::Solid(c) => win_fill(win, x, y, w, h, c),
        WallpaperSpec::Bitmap(i) => {
            for row in 0..h {
                let start = (y + row) * win.w + x;
                wallpapers::render_row(i, row, h, w, &mut win.pixels[start..]);
            }
        }
    }
}

/// Draw a three-stop gradient into a window's client buffer.
fn win_gradient(win: &mut Window, x: usize, y: usize, w: usize, h: usize, top: u32, mid: u32, bot: u32) {
    if h == 0 {
        return;
    }
    let half = h / 2;
    for row in 0..h {
        let color = if row < half {
            lerp_color(top, mid, (row * 255 / half.max(1)) as u32)
        } else {
            lerp_color(mid, bot, ((row - half) * 255 / (h - half).max(1)) as u32)
        };
        win_fill(win, x, y + row, w, 1, color);
    }
}

fn populate_about(win: &mut Window) {
    let lines = [
        ("Our OS", text()),
        ("A bare-metal x86-64 kernel", text_dim()),
        ("Windows 11-style desktop shell", text_dim()),
        ("UI font: Inter 18px", text_dim()),
    ];
    let mut y = 8;
    for (s, c) in lines {
        framebuffer::draw_text(&mut win.pixels, win.w, 12, y, s, c);
        y += framebuffer::text_height() + 8;
    }
}

fn populate_calculator(win: &mut Window) {
    // Display.
    win_fill(win, 12, 12, win.w - 24, 44, surface());
    framebuffer::draw_text(
        &mut win.pixels,
        win.w,
        20,
        12 + (44 - framebuffer::text_height()) / 2,
        "0",
        text(),
    );

    // 4x4 button grid.
    let labels = ["7", "8", "9", "/", "4", "5", "6", "*", "1", "2", "3", "-", "0", ".", "=", "+"];
    let gap = 8;
    let pad = 12;
    let cols = 4;
    let rows = 4;
    let bw = (win.w - pad * 2 - gap * (cols - 1)) / cols;
    let bh = 36;
    let by0 = 12 + 44 + 12;
    for r in 0..rows {
        for c in 0..cols {
            let x = pad + c * (bw + gap);
            let y = by0 + r * (bh + gap);
            win_fill(win, x, y, bw, bh, surface());
            win_rect_outline(win, x, y, bw, bh, surface_border());
            let label = labels[r * cols + c];
            let lx = x + (bw - framebuffer::text_width(label)) / 2;
            let ly = y + (bh - framebuffer::text_height()) / 2;
            framebuffer::draw_text(&mut win.pixels, win.w, lx, ly, label, text());
        }
    }
}

/// Fill a rectangle in a window's client pixel buffer.
fn win_fill(win: &mut Window, x: usize, y: usize, w: usize, h: usize, color: u32) {
    let x1 = x.saturating_add(w).min(win.w);
    let y1 = y.saturating_add(h).min(win.h);
    for yy in y..y1 {
        for xx in x..x1 {
            win.pixels[yy * win.w + xx] = color;
        }
    }
}

/// Draw a 1px rectangle outline in a window's client pixel buffer.
fn win_rect_outline(win: &mut Window, x: usize, y: usize, w: usize, h: usize, color: u32) {
    if w == 0 || h == 0 {
        return;
    }
    win_fill(win, x, y, w, 1, color);
    win_fill(win, x, y + h - 1, w, 1, color);
    win_fill(win, x, y, 1, h, color);
    win_fill(win, x + w - 1, y, 1, h, color);
}

// ── Chrome (browser) ────────────────────────────────────────────────────────
//
// A Chrome-shaped browser shell: a tab strip, a toolbar (back/forward/reload
// plus an omnibox with real text-input state), and a content area rendered by
// the HTML engine. Navigation is synchronous (it spins on the NIC), so the
// desktop freezes for the ~1s fetch; that's an acceptable trade-off for a
// single-threaded, polled network stack.

/// Height of the tab strip, toolbar, and where page content begins.
const CHROME_TAB_H: usize = 26;
const CHROME_TOOLBAR_H: usize = 34;
const CHROME_CONTENT_Y: usize = CHROME_TAB_H + CHROME_TOOLBAR_H;
/// X where the omnibox starts (after the back/forward/reload buttons).
const CHROME_OMNI_X: usize = 92;

/// The page shown in a fresh (empty) tab.
const START_PAGE: &str = "\
<h1>Our OS Browser</h1>\
<p>Type an address in the address bar and press Enter.</p>\
<p>Try <a href=\"http://example.com\">example.com</a></p>";

fn populate_chrome(win: &mut Window) {
    let mut tabs = Vec::new();
    tabs.push(Tab::new());
    win.app = AppState::Browser {
        tabs,
        active: 0,
        omnibox: String::new(),
        omnibox_focus: false,
    };
    draw_chrome(win);
}

/// Repaint a Chrome window's client area from its [`AppState::Browser`] state.
fn draw_chrome(win: &mut Window) {
    for p in win.pixels.iter_mut() {
        *p = surface_bright();
    }
    let (titles, active, omnibox, omnibox_focus, active_html, active_status, active_fields, active_focused) =
        match &win.app {
            AppState::Browser { tabs, active, omnibox, omnibox_focus } => {
                let titles: Vec<String> = tabs.iter().map(|t| t.title.clone()).collect();
                let fields: Vec<(String, String)> = tabs[*active]
                    .fields
                    .iter()
                    .map(|(r, v)| (r.name.clone(), v.clone()))
                    .collect();
                let focused = tabs[*active]
                    .focused_field
                    .and_then(|i| tabs[*active].fields.get(i))
                    .map(|(r, _)| r.name.clone());
                (
                    titles,
                    *active,
                    omnibox.clone(),
                    *omnibox_focus,
                    tabs[*active].html.clone(),
                    tabs[*active].status,
                    fields,
                    focused,
                )
            }
            _ => return,
        };

    // ── Tab strip ──
    let (rects, plus_x) = chrome_tab_layout(&titles, win.w);
    for (i, (x, w)) in rects.iter().enumerate() {
        let is_active = i == active;
        let bg = if is_active { surface_bright() } else { surface() };
        win_rounded_rect(win, *x, 4, *w, CHROME_TAB_H - 6, 5, bg);
        if is_active {
            win_rect_outline(win, *x, 4, *w, CHROME_TAB_H - 6, surface_border());
            // A colored top accent makes the active tab unambiguous at a
            // glance, instead of relying on a thin, easy-to-miss outline.
            win_fill(win, *x + 3, 4, w.saturating_sub(6), 2, accent());
        }
        // Reserve room for the close "×" so long titles never draw under it.
        let title_w = w.saturating_sub(26);
        let title = truncate_to_width(&titles[i], title_w);
        framebuffer::draw_text(
            &mut win.pixels,
            win.w,
            *x + 10,
            8,
            &title,
            if is_active { text() } else { text_dim() },
        );
        // Close "×" (two diagonal strokes) at the tab's right edge.
        let cx = (*x + *w - 16) as i32;
        let cy = (4 + (CHROME_TAB_H - 6) / 2) as i32;
        win_line(win, cx - 4, cy - 4, cx + 4, cy + 4, text_dim());
        win_line(win, cx + 4, cy - 4, cx - 4, cy + 4, text_dim());
    }
    // "+" new-tab button.
    win_rounded_rect(win, plus_x, 6, 20, CHROME_TAB_H - 10, 5, surface());
    framebuffer::draw_text(&mut win.pixels, win.w, plus_x + 6, 7, "+", text_dim());

    // ── Toolbar ──
    let tcy = (CHROME_TAB_H + CHROME_TOOLBAR_H / 2) as i32;
    chrome_chevron(win, 8, tcy, -1, text());
    chrome_chevron(win, 34, tcy, 1, text());
    chrome_reload(win, 60, tcy, text());

    let omni_w = win.w.saturating_sub(CHROME_OMNI_X + 8);
    win_rounded_rect(win, CHROME_OMNI_X, CHROME_TAB_H + 6, omni_w, 22, 11, surface());
    win_rect_outline(win, CHROME_OMNI_X, CHROME_TAB_H + 6, omni_w, 22, surface_border());
    let label: &str;
    let label_color: u32;
    if omnibox.is_empty() && !omnibox_focus {
        label = "Search or enter address";
        label_color = text_dim();
    } else {
        label = &omnibox;
        label_color = text();
    }
    framebuffer::draw_text(&mut win.pixels, win.w, CHROME_OMNI_X + 12, CHROME_TAB_H + 9, label, label_color);
    if omnibox_focus && caret_visible() {
        let caret_x = CHROME_OMNI_X + 12 + framebuffer::text_width(&omnibox);
        win_fill(win, caret_x, CHROME_TAB_H + 8, 1, 18, text());
    }

    // ── Content area ──
    let content: &str = match active_status {
        TabStatus::Empty => START_PAGE,
        TabStatus::Loading => "<p>Loading...</p>",
        TabStatus::Error => "<p>Could not load the page.</p>",
        TabStatus::Ok => active_html.as_str(),
    };
    let pal = html::Palette {
        text: text(),
        text_dim: text_dim(),
        link: accent(),
        heading: accent(),
        accent: accent(),
        field_bg: surface(),
        field_border: surface_border(),
        bg: surface_bright(),
    };
    let out = html::render(
        &mut win.pixels,
        win.w,
        win.h,
        0,
        CHROME_CONTENT_Y,
        content,
        &active_fields,
        active_focused.as_deref(),
        &pal,
    );
    if let AppState::Browser { tabs, active, .. } = &mut win.app {
        let tab = &mut tabs[*active];
        tab.links = out.links;
        // Rebuild the field list from the render, preserving typed values by
        // name (so a re-render on each keystroke doesn't reset the field).
        let old: Vec<(String, String)> = tab
            .fields
            .iter()
            .map(|(r, v)| (r.name.clone(), v.clone()))
            .collect();
        tab.fields = out
            .fields
            .into_iter()
            .map(|r| {
                let val = old
                    .iter()
                    .find(|(n, _)| *n == r.name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                (r, val)
            })
            .collect();
        tab.buttons = out.buttons;
        if tab.focused_field.map_or(false, |i| i >= tab.fields.len()) {
            tab.focused_field = None;
        }
    }
}

/// Minimum width a tab is allowed to shrink to before tabs start running
/// past the window edge — matches the "shrink, then stop" behavior real
/// browsers use as more tabs are opened.
const CHROME_MIN_TAB_W: usize = 60;
/// Gap between adjacent tabs.
const CHROME_TAB_GAP: usize = 2;
/// Space reserved after the last tab for the "+" new-tab button.
const CHROME_PLUS_W: usize = 26;

/// Compute `(x, width)` for each tab (from its title) and the "+" button x.
/// Tabs are shrunk to share the window's width once they'd otherwise
/// overflow it, rather than always drawing at full natural width and
/// running off the edge.
fn chrome_tab_layout(titles: &[String], window_w: usize) -> (Vec<(usize, usize)>, usize) {
    const START_X: usize = 4;
    let n = titles.len();
    let natural: Vec<usize> = titles
        .iter()
        .map(|t| framebuffer::text_width(t).min(110) + 40)
        .collect();
    if n == 0 {
        return (Vec::new(), START_X);
    }
    let natural_total: usize = natural.iter().sum::<usize>() + CHROME_TAB_GAP * (n - 1);
    let budget = window_w.saturating_sub(START_X + CHROME_PLUS_W);
    let widths: Vec<usize> = if natural_total > budget {
        let shrink_budget = budget.saturating_sub(CHROME_TAB_GAP * (n - 1));
        let equal_share = (shrink_budget / n).max(CHROME_MIN_TAB_W);
        natural.iter().map(|w| (*w).min(equal_share)).collect()
    } else {
        natural
    };
    let mut rects = Vec::with_capacity(n);
    let mut x = START_X;
    for w in widths {
        rects.push((x, w));
        x += w + CHROME_TAB_GAP;
    }
    (rects, x)
}

/// Truncate `s` to fit within `max_w` pixels of the UI font, appending an
/// ellipsis when it doesn't fit whole.
fn truncate_to_width(s: &str, max_w: usize) -> String {
    if framebuffer::text_width(s) <= max_w {
        return s.to_string();
    }
    let ellipsis_w = framebuffer::text_width("...");
    let budget = max_w.saturating_sub(ellipsis_w);
    let mut out = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let mut buf = [0u8; 4];
        let bytes = c.encode_utf8(&mut buf).as_bytes();
        let cw: usize = bytes.iter().map(|b| framebuffer::char_advance(*b)).sum();
        if w + cw > budget {
            break;
        }
        w += cw;
        out.push(c);
    }
    out.push_str("...");
    out
}

/// A left (`dir = -1`) or right (`dir = 1`) chevron into a window buffer.
fn chrome_chevron(win: &mut Window, x: usize, cy: i32, dir: i32, color: u32) {
    let cx = (x + 13) as i32;
    let (a, b) = (cx + 3 * dir, cx - 3 * dir);
    win_line(win, a, cy - 6, b, cy, color);
    win_line(win, b, cy, a, cy + 6, color);
}

/// A circular-arrow "reload" glyph into a window buffer.
fn chrome_reload(win: &mut Window, x: usize, cy: i32, color: u32) {
    let cx = (x + 13) as i32;
    win_circle_outline(win, cx, cy, 6, color);
    win_line(win, cx - 1, cy - 6, cx + 2, cy - 4, color);
    win_line(win, cx + 2, cy - 4, cx - 1, cy - 2, color);
}

/// Set one pixel in a window's client buffer (clipped).
fn win_px(win: &mut Window, x: i32, y: i32, color: u32) {
    if x >= 0 && y >= 0 && (x as usize) < win.w && (y as usize) < win.h {
        win.pixels[y as usize * win.w + x as usize] = color;
    }
}

/// Draw a line into a window's client buffer (Bresenham).
fn win_line(win: &mut Window, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
    let (mut x, mut y) = (x0, y0);
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        win_px(win, x, y, color);
        if x == x1 && y == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Draw a 1px circle outline into a window's client buffer.
fn win_circle_outline(win: &mut Window, cx: i32, cy: i32, r: i32, color: u32) {
    let (mut x, mut y) = (0, r);
    let mut d = 3 - 2 * r;
    while x <= y {
        win_px(win, cx + x, cy + y, color);
        win_px(win, cx - x, cy + y, color);
        win_px(win, cx + x, cy - y, color);
        win_px(win, cx - x, cy - y, color);
        win_px(win, cx + y, cy + x, color);
        win_px(win, cx - y, cy + x, color);
        win_px(win, cx + y, cy - x, color);
        win_px(win, cx - y, cy - x, color);
        if d < 0 {
            d += 4 * x + 6;
        } else {
            d += 4 * (x - y) + 10;
            y -= 1;
        }
        x += 1;
    }
}

/// Handle a click in a Chrome window's client area at `(cx, cy)`.
fn handle_chrome_click(win: &mut Window, cx: usize, cy: usize) {
    if cy < CHROME_TAB_H {
        let titles: Vec<String> = match &win.app {
            AppState::Browser { tabs, .. } => tabs.iter().map(|t| t.title.clone()).collect(),
            _ => return,
        };
        let (rects, plus_x) = chrome_tab_layout(&titles, win.w);
        if cx >= plus_x && cx < plus_x + 20 {
            add_browser_tab(win);
            return;
        }
        for (i, (x, w)) in rects.iter().enumerate() {
            if cx >= *x && cx < *x + *w {
                if cx >= *x + *w - 20 {
                    close_browser_tab(win, i);
                } else {
                    activate_browser_tab(win, i);
                }
                return;
            }
        }
        return;
    }

    if cy < CHROME_CONTENT_Y {
        if cx < 34 {
            browser_back(win);
        } else if cx < 60 {
            browser_forward(win);
        } else if cx < 86 {
            browser_reload(win);
        } else if cx >= CHROME_OMNI_X {
            let AppState::Browser { tabs, active, omnibox_focus, .. } = &mut win.app else { return };
            *omnibox_focus = true;
            tabs[*active].focused_field = None;
            draw_chrome(win);
            mark_content_dirty();
        }
        return;
    }

    // Content area, top to bottom: submit button → text field → link → blur.
    let button = match &win.app {
        AppState::Browser { tabs, active, .. } => tabs[*active]
            .buttons
            .iter()
            .find(|b| cx >= b.x && cx < b.x + b.w && cy >= b.y && cy < b.y + b.h)
            .map(|b| b.action.clone()),
        _ => None,
    };
    if let Some(action) = button {
        submit_form(win, &action);
        return;
    }

    let field = match &win.app {
        AppState::Browser { tabs, active, .. } => tabs[*active]
            .fields
            .iter()
            .position(|(r, _)| cx >= r.x && cx < r.x + r.w && cy >= r.y && cy < r.y + r.h),
        _ => None,
    };
    if let Some(i) = field {
        let AppState::Browser { tabs, active, omnibox_focus, .. } = &mut win.app else { return };
        tabs[*active].focused_field = Some(i);
        *omnibox_focus = false;
        draw_chrome(win);
        mark_content_dirty();
        return;
    }

    let href = match &win.app {
        AppState::Browser { tabs, active, .. } => tabs[*active]
            .links
            .iter()
            .find(|l| cx >= l.x && cx < l.x + l.w && cy >= l.y && cy < l.y + l.h)
            .map(|l| (l.href.clone(), tabs[*active].url.clone())),
        _ => None,
    };
    if let Some((href, base)) = href {
        // Real pages overwhelmingly use relative hrefs (`/wiki/Foo`,
        // `page2.html`, `#section`) rather than fully-qualified URLs.
        // `normalize_url` (used for typed omnibox text) has no notion of the
        // current page, so it either mangles these into a bogus `http://`
        // host or silently redirects them into a Google search — resolve
        // against the page's own URL first, the same way form submission
        // already does via `net::resolve_url_str`.
        browser_navigate(win, &net::resolve_url_str(&base, &href));
        return;
    }

    // Click on empty content: blur the omnibox and any focused field.
    let AppState::Browser { tabs, active, omnibox_focus, .. } = &mut win.app else { return };
    let mut changed = false;
    if *omnibox_focus {
        *omnibox_focus = false;
        changed = true;
    }
    if tabs[*active].focused_field.is_some() {
        tabs[*active].focused_field = None;
        changed = true;
    }
    if changed {
        draw_chrome(win);
        mark_content_dirty();
    }
}

fn activate_browser_tab(win: &mut Window, i: usize) {
    {
        let AppState::Browser { tabs, active, omnibox, omnibox_focus } = &mut win.app else { return };
        if i < tabs.len() {
            *active = i;
            *omnibox = tabs[i].url.clone();
            *omnibox_focus = false;
        }
    }
    draw_chrome(win);
    mark_content_dirty();
}

fn add_browser_tab(win: &mut Window) {
    {
        let AppState::Browser { tabs, active, omnibox, omnibox_focus } = &mut win.app else { return };
        tabs.push(Tab::new());
        *active = tabs.len() - 1;
        *omnibox = String::new();
        *omnibox_focus = true;
    }
    draw_chrome(win);
    mark_content_dirty();
}

fn close_browser_tab(win: &mut Window, i: usize) {
    {
        let AppState::Browser { tabs, active, omnibox, omnibox_focus } = &mut win.app else { return };
        if tabs.len() <= 1 {
            return;
        }
        tabs.remove(i);
        if i < *active {
            *active -= 1;
        }
        if *active >= tabs.len() {
            *active = tabs.len() - 1;
        }
        *omnibox = tabs[*active].url.clone();
        *omnibox_focus = false;
    }
    draw_chrome(win);
    mark_content_dirty();
}

fn normalize_url(url: &str) -> String {
    let u = url.trim();
    if u.contains("://") {
        return u.to_string();
    }
    // Browser address bars treat ordinary words (including spaces) as a
    // search, while host-looking input remains a navigable HTTP URL.
    let looks_like_host = !u.is_empty()
        && !u.chars().any(|c| c.is_whitespace())
        && (u == "localhost" || u.contains('.') || u.starts_with("127.0.0.1"));
    if looks_like_host {
        alloc::format!("http://{}", u)
    } else {
        // Google's results page requires JavaScript to actually render
        // results — without a JS engine (which this browser doesn't have),
        // every search just hits Google's "turn on JavaScript" wall.
        // DuckDuckGo's `/html/` endpoint is a real, plain-HTML results page
        // built for exactly this case (it's what text browsers like lynx
        // and w3m use), so search still works without JS.
        alloc::format!("https://html.duckduckgo.com/html/?q={}", urlencode(u))
    }
}

fn host_of(url: &str) -> String {
    let s = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    match s.find('/') {
        Some(i) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// A browser navigation deferred until `WINDOWS` is released.
///
/// `net::fetch_page` blocks on the NIC for seconds (DNS + TCP + the body
/// download), and doing that while the window lock is held freezes the whole
/// desktop with no repaint — the "Loading…" state would never even show.
/// So [`browser_fetch`] only records the request here and paints the
/// loading chrome; [`apply_pending_browser_nav`] (called from the main loop
/// with no locks held) runs the fetch and repaints the result.
/// `(window id, url)`.
static PENDING_NAV: spin::Mutex<Option<(usize, String)>> = spin::Mutex::new(None);

/// Begin loading `url` in the active tab (no history change). The fetch
/// itself is deferred — see [`PENDING_NAV`].
fn browser_fetch(win: &mut Window, url: &str) {
    {
        let AppState::Browser { tabs, active, omnibox, .. } = &mut win.app else { return };
        let tab = &mut tabs[*active];
        tab.status = TabStatus::Loading;
        tab.url = url.to_string();
        *omnibox = url.to_string();
    }
    *PENDING_NAV.lock() = Some((win.id, url.to_string()));
    // Paint "Loading…" now; the main loop composites it (via `poll_ui`)
    // before the deferred fetch starts spinning.
    draw_chrome(win);
    mark_content_dirty();
}

/// Carry out a deferred navigation: fetch, store the result in the tab, and
/// repaint. Called from the main loop, never while `WINDOWS` is held.
fn apply_pending_browser_nav() {
    let pending = PENDING_NAV.lock().take();
    let Some((id, url)) = pending else { return };
    let result = net::fetch_page(&url);
    let mut windows = WINDOWS.lock();
    if let Some(win) = windows.iter_mut().find(|w| w.id == id) {
        {
            let AppState::Browser { tabs, active, .. } = &mut win.app else {
                drop(windows);
                return;
            };
            let tab = &mut tabs[*active];
            match result {
                Some(page) => {
                    tab.title = html::extract_title(&page.html).unwrap_or_else(|| host_of(&url));
                    tab.html = page.html;
                    tab.status = TabStatus::Ok;
                }
                None => {
                    tab.status = TabStatus::Error;
                    tab.html = String::new();
                }
            }
            // New page: drop field focus (fields/buttons are rebuilt by the
            // next `draw_chrome`).
            tab.focused_field = None;
        }
        draw_chrome(win);
    }
    drop(windows);
    mark_content_dirty();
}

/// Navigate the active tab to `url` (pushing onto its history).
fn browser_navigate(win: &mut Window, url: &str) {
    let url = normalize_url(url);
    {
        let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
        let tab = &mut tabs[*active];
        tab.history.truncate(tab.hist_pos + 1);
        tab.history.push(url.clone());
        tab.hist_pos = tab.history.len() - 1;
    }
    browser_fetch(win, &url);
}

fn browser_reload(win: &mut Window) {
    let url = match &win.app {
        AppState::Browser { tabs, active, .. } => tabs[*active].url.clone(),
        _ => return,
    };
    if url.is_empty() {
        return;
    }
    browser_fetch(win, &url);
}

fn browser_back(win: &mut Window) {
    let url = {
        let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
        let tab = &mut tabs[*active];
        if tab.hist_pos > 0 {
            tab.hist_pos -= 1;
            Some(tab.history[tab.hist_pos].clone())
        } else {
            None
        }
    };
    if let Some(url) = url {
        browser_fetch(win, &url);
    }
}

fn browser_forward(win: &mut Window) {
    let url = {
        let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
        let tab = &mut tabs[*active];
        if tab.hist_pos + 1 < tab.history.len() {
            tab.hist_pos += 1;
            Some(tab.history[tab.hist_pos].clone())
        } else {
            None
        }
    };
    if let Some(url) = url {
        browser_fetch(win, &url);
    }
}

/// Submit the active tab's form to `action` (resolved against the page URL),
/// building a `?name=value&...` query from the page's text fields.
fn submit_form(win: &mut Window, action: &str) {
    let (base, fields) = match &win.app {
        AppState::Browser { tabs, active, .. } => {
            let tab = &tabs[*active];
            (tab.url.clone(), tab.fields.clone())
        }
        _ => return,
    };
    let action = net::resolve_url_str(&base, action);
    let mut query = String::new();
    for (r, v) in &fields {
        if r.name.is_empty() {
            continue;
        }
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&r.name);
        query.push('=');
        query.push_str(&urlencode(v));
    }
    let target = if query.is_empty() {
        action
    } else {
        let separator = if action.contains('?') { '&' } else { '?' };
        alloc::format!("{}{}{}", action, separator, query)
    };
    browser_navigate(win, &target);
}

/// Minimal URL encoding for query values: spaces become `+`, everything else
/// printable stays, the rest is percent-encoded.
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            ' ' => out.push('+'),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                for &byte in c.encode_utf8(&mut buf).as_bytes() {
                    out.push('%');
                    out.push_str(&alloc::format!("{:02X}", byte));
                }
            }
        }
    }
    out
}

/// Route one keystroke to a Chrome window whose omnibox — or a page text
/// field — is focused.
fn handle_browser_key(win: &mut Window, byte: u8) {
    // A focused page field takes priority over the omnibox.
    let field_focused = match &win.app {
        AppState::Browser { tabs, active, .. } => tabs[*active].focused_field.is_some(),
        _ => false,
    };
    if field_focused {
        handle_field_key(win, byte);
        return;
    }
    match byte {
        b'\n' => {
            let url = match &win.app {
                AppState::Browser { omnibox, .. } => omnibox.clone(),
                _ => return,
            };
            if url.is_empty() {
                return;
            }
            browser_navigate(win, &url);
        }
        0x1B => {
            {
                let AppState::Browser { omnibox_focus, .. } = &mut win.app else { return };
                *omnibox_focus = false;
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        0x08 => {
            {
                let AppState::Browser { omnibox, .. } = &mut win.app else { return };
                omnibox.pop();
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        b' '..=b'~' => {
            {
                let AppState::Browser { omnibox, .. } = &mut win.app else { return };
                if omnibox.len() < 200 {
                    omnibox.push(byte as char);
                }
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        _ => {}
    }
}

/// Edit the focused page text field: Enter submits its form, Esc blurs,
/// Backspace deletes, printable characters append.
fn handle_field_key(win: &mut Window, byte: u8) {
    match byte {
        b'\n' => {
            let action = match &win.app {
                AppState::Browser { tabs, active, .. } => tabs[*active]
                    .focused_field
                    .and_then(|i| tabs[*active].fields.get(i))
                    .map(|(r, _)| r.action.clone()),
                _ => None,
            };
            if let Some(action) = action {
                submit_form(win, &action);
            }
        }
        0x1B => {
            {
                let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
                tabs[*active].focused_field = None;
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        0x08 => {
            {
                let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
                let tab = &mut tabs[*active];
                if let Some(i) = tab.focused_field {
                    if let Some((_, v)) = tab.fields.get_mut(i) {
                        v.pop();
                    }
                }
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        b' '..=b'~' => {
            {
                let AppState::Browser { tabs, active, .. } = &mut win.app else { return };
                let tab = &mut tabs[*active];
                if let Some(i) = tab.focused_field {
                    if let Some((_, v)) = tab.fields.get_mut(i) {
                        if v.len() < 200 {
                            v.push(byte as char);
                        }
                    }
                }
            }
            draw_chrome(win);
            mark_content_dirty();
        }
        _ => {}
    }
}

// ── Context menus ────────────────────────────────────────────────────────────
//
// A single floating menu at a time (the File Explorer's right-click menu, and
// later the desktop's). It's drawn last, on top of windows, and swallows left
// clicks while open: a click on an item runs it, a click anywhere else
// dismisses it. Escape also dismisses it.

/// Row height of a context-menu item.
const MENU_ITEM_H: usize = 28;

/// Vertical padding around the item stack inside a context menu.
const MENU_PAD: usize = 6;

/// What a context-menu item does when clicked.
#[derive(Clone, Copy)]
enum MenuAction {
    NewFolder,
    NewFile,
    Rename,
    Refresh,
    /// Open Settings on the Personalization (wallpaper) page.
    Personalization,
    NewNote,
    Save,
    SaveAs,
    CutAll,
    CopyAll,
    Paste,
    ToggleTheme,
    Minimize,
    Maximize,
    CloseWindow,
    About,
    Nothing,
}

/// An open context menu: its items, position, and the window it belongs to
/// (`None` for desktop menus, which have no owning window).
struct ContextMenu {
    items: Vec<(String, MenuAction)>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    owner: Option<usize>,
}

/// The currently open context menu, or `None`.
static MENU: spin::Mutex<Option<ContextMenu>> = spin::Mutex::new(None);

/// State for the open rename box (a small modal text field), or `None` when
/// it's closed. While open it swallows all keystrokes (see `handle_key`).
struct RenameState {
    /// The Explorer window the renamed entry belongs to, so its listing can
    /// be refreshed after a successful rename.
    window: usize,
    mount: usize,
    /// Directory the entry lives in, relative to `mount`'s root.
    dir_path: Vec<String>,
    old_name: String,
    /// The text field's current contents, edited in place as the user types.
    text: String,
    // Save As box
    saving: bool,
    then_close: bool,
    error: Option<&'static str>,
}

/// The open rename box, or `None`.
static RENAME: spin::Mutex<Option<RenameState>> = spin::Mutex::new(None);

/// Longest name the rename box will accept — matches FAT 8.3's own limit
/// (8 + '.' + 3), so it can never produce a name `to_8_3` would reject as
/// too long anyway.
const RENAME_MAX_LEN: usize = 12;

/// Open a context menu at `(x, y)` (clamped on-screen), taking over from any
/// open one.
fn open_context_menu(x: usize, y: usize, items: Vec<(String, MenuAction)>, owner: Option<usize>) {
    let mut w = 0;
    for (label, _) in &items {
        w = w.max(framebuffer::text_width(label));
    }
    let w = w + MENU_PAD * 2 + 16;
    let h = items.len() * MENU_ITEM_H + MENU_PAD * 2;
    let (sw, sh) = framebuffer::screen_size();
    let x = x.min(sw.saturating_sub(w));
    let y = y.min(sh.saturating_sub(h));
    *MENU.lock() = Some(ContextMenu {
        items,
        x,
        y,
        w,
        h,
        owner,
    });
    mark_content_dirty();
}

/// Dismiss the open context menu, if any.
fn close_context_menu() {
    OPEN_TITLE.store(usize::MAX, Ordering::Relaxed);
    if MENU.lock().take().is_some() {
        mark_content_dirty();
    }
}

/// If `(mx, my)` hits the open menu, consume it: take the menu out, return
/// the clicked item's action plus its owning window. `None` means the click
/// missed (caller should dismiss the menu).
fn take_context_menu_action(mx: i32, my: i32) -> Option<(Option<usize>, MenuAction)> {
    let mut menu = MENU.lock();
    let m = menu.as_ref()?;
    if mx < m.x as i32
        || mx >= (m.x + m.w) as i32
        || my < m.y as i32
        || my >= (m.y + m.h) as i32
    {
        return None;
    }
    let idx = (my as usize).saturating_sub(m.y + MENU_PAD) / MENU_ITEM_H;
    if idx >= m.items.len() {
        return None;
    }
    let owner = m.owner;
    let action = menu.take().unwrap().items.remove(idx).1;
    OPEN_TITLE.store(usize::MAX, Ordering::Relaxed);
    mark_content_dirty();
    Some((owner, action))
}

/// Draw the open context menu on top of everything (before the cursor).
fn draw_context_menu() {
    let menu = MENU.lock();
    let Some(m) = menu.as_ref() else {
        return;
    };

    framebuffer::blur_region(m.x, m.y, m.w, m.h, 3);
    rounded_surface(m.x, m.y, m.w, m.h, 8, surface_bright(), surface_border());

    let (mx, my) = mouse::position();
    let mx = mx as usize;
    let my = my as usize;
    for (i, (label, action)) in m.items.iter().enumerate() {
        let nothing = matches!(action, MenuAction::Nothing);
        let iy = m.y + MENU_PAD + i * MENU_ITEM_H;
        let hover = mx >= m.x && mx < m.x + m.w && my >= iy && my < iy + MENU_ITEM_H;
        if hover && !nothing {
            framebuffer::fill_rounded_rect_alpha(
                m.x + 4,
                iy,
                m.w - 8,
                MENU_ITEM_H,
                4,
                text_dim(),
                36,
            );
        }
        framebuffer::put_text(
            m.x + 14,
            iy + (MENU_ITEM_H - framebuffer::text_height()) / 2,
            label,
            if nothing { text_dim() } else { text() },
        );
    }
}

/// The File Explorer's right-click menu. New Folder/New File only make sense
/// at the merged root — `create` is root-only (see `vfs::create`), so
/// offering them while inside a subdirectory would silently create
/// somewhere other than where you're looking, which is exactly the kind of
/// silent, confusing "nothing happened" failure already fixed once for the
/// case-sensitivity bug. Rename only makes sense with a selected row.
fn explorer_menu_items(at_root: bool, has_selection: bool) -> Vec<(String, MenuAction)> {
    let mut items = Vec::new();
    if at_root {
        items.push((String::from("New Folder"), MenuAction::NewFolder));
        items.push((String::from("New File"), MenuAction::NewFile));
    }
    if has_selection {
        items.push((String::from("Rename"), MenuAction::Rename));
    }
    items.push((String::from("Refresh"), MenuAction::Refresh));
    items
}

/// If the cursor is over an Explorer window's client area, select whatever
/// row it landed on (so Rename has an unambiguous target) and return the
/// window's ID and the menu to open there.
fn explorer_menu_at(mx: i32, my: i32) -> Option<(Option<usize>, Vec<(String, MenuAction)>)> {
    let mut windows = WINDOWS.lock();
    let mut best: Option<(usize, u32)> = None;
    for (i, w) in windows.iter().enumerate() {
        if !w.visible || w.minimized {
            continue;
        }
        if !matches!(&w.app, AppState::Explorer { .. }) {
            continue;
        }
        let total_h = (TITLE_H + w.h) as i32;
        let in_client = mx >= w.x
            && mx < w.x + w.w as i32
            && my >= w.y + TITLE_H as i32
            && my < w.y + total_h;
        if in_client && (best.is_none() || w.z > best.unwrap().1) {
            best = Some((i, w.z));
        }
    }
    let (i, _) = best?;
    let w = &mut windows[i];
    let cy = my - (w.y + TITLE_H as i32);
    let row = (cy - EXPLORER_ROWS_Y) / EXPLORER_ROW_H as i32;
    let AppState::Explorer { path, entries, selected, .. } = &mut w.app else {
        return None;
    };
    let up = !path.is_empty();
    let row_count = entries.len() + if up { 1 } else { 0 };
    let hit = row >= 0 && (row as usize) < row_count;
    *selected = if hit { Some(row as usize) } else { None };
    // The synthetic ".." row (row 0 when `up`) isn't a real entry to rename.
    let has_selection = hit && !(up && row == 0);
    let at_root = path.is_empty();
    Some((Some(i), explorer_menu_items(at_root, has_selection)))
}

/// The desktop's right-click menu: offered when the click isn't over a
/// window, the menu bar, or the dock. Has no owning window.
fn desktop_menu_at(mx: i32, my: i32, sh: usize) -> Option<(Option<usize>, Vec<(String, MenuAction)>)> {
    if my < MENU_BAR_H as i32 || my >= (sh - DOCK_H) as i32 {
        return None;
    }
    let windows = WINDOWS.lock();
    let over_window = windows.iter().any(|w| {
        w.visible
            && !w.minimized
            && mx >= w.x
            && mx < w.x + w.w as i32
            && my >= w.y
            && my < w.y + (TITLE_H + w.h) as i32
    });
    if over_window {
        return None;
    }
    Some((
        None,
        vec![(String::from("Change Wallpaper"), MenuAction::Personalization)],
    ))
}

/// Run a clicked menu action against its owning window (`None` for desktop
/// menus, which don't own a window).
fn run_menu_action(action: MenuAction, owner: Option<usize>) {
    match action {
        MenuAction::NewFolder => {
            if let Some(id) = owner {
                create_explorer_entry(id, true);
            }
        }
        MenuAction::NewFile => {
            if let Some(id) = owner {
                create_explorer_entry(id, false);
            }
        }
        MenuAction::Rename => {
            if let Some(id) = owner {
                start_rename(id);
            }
        }
        MenuAction::Refresh => {
            if let Some(id) = owner {
                refresh_explorer(id);
            }
        }
        MenuAction::Personalization => open_settings_personalization(),
        MenuAction::NewNote => {
            create_app_window("Notepad");
        }
        MenuAction::Save | MenuAction::SaveAs => {
            if let Some(id) = owner {
                save_note(id, matches!(action, MenuAction::SaveAs), false);
            }
        }
        MenuAction::ToggleTheme => toggle_theme(),
        MenuAction::About => open_or_focus("About OS"),
        MenuAction::CutAll
        | MenuAction::CopyAll
        | MenuAction::Paste
        | MenuAction::Minimize
        | MenuAction::Maximize
        | MenuAction::CloseWindow => {
            let mut windows = WINDOWS.lock();
            if let Some(w) = owner.and_then(|id| windows.get_mut(id)) {
                run_window_action(action, w);
            }
            mark_content_dirty();
        }
        MenuAction::Nothing => {}
    }
}

fn run_window_action(action: MenuAction, w: &mut Window) {
    match action {
        MenuAction::Minimize => w.minimized = true,
        MenuAction::CloseWindow => request_close(w),
        MenuAction::Maximize => {
            let (sw, sh) = framebuffer::screen_size();
            toggle_maximize(w, sw, sh);
        }
        MenuAction::Paste => note_insert(w, &CLIPBOARD.lock()),
        MenuAction::CutAll | MenuAction::CopyAll => {
            if let AppState::Notepad { text, caret, goal, dirty, status, .. } = &mut w.app {
                *goal = None;
                if matches!(action, MenuAction::CutAll) {
                    *CLIPBOARD.lock() = core::mem::take(text);
                    *caret = 0;
                    *dirty = true;
                    *status = "Not saved";
                } else {
                    *CLIPBOARD.lock() = text.clone();
                    *status = "Copied";
                }
            }
            draw_notepad(w);
        }
        _ => {}
    }
}


// menu bar

const MENU_TITLES: &[&str] = &["File", "Edit", "View", "Window", "Help"];

// open menu
static OPEN_TITLE: AtomicUsize = AtomicUsize::new(usize::MAX);

// title positions
fn menu_title_spans(app_name: &str) -> Vec<(usize, usize)> {
    let app_x = 28 + framebuffer::text_width("Our OS") + 18;
    let mut x = app_x + framebuffer::text_width(app_name) + 18;
    MENU_TITLES
        .iter()
        .map(|t| {
            let w = framebuffer::text_width(t);
            let span = (x, w);
            x += w + 18;
            span
        })
        .collect()
}

fn active_window() -> (Option<usize>, String) {
    let windows = WINDOWS.lock();
    match windows.iter().find(|w| w.focused && w.visible && !w.minimized) {
        Some(w) => {
            let title = core::str::from_utf8(&w.title[..w.title_len]).unwrap_or("");
            (Some(w.id), title.to_string())
        }
        None => (None, String::from("Desktop")),
    }
}

// open menu
fn open_title_menu(mx: i32) -> bool {
    let (owner, app_name) = active_window();
    let spans = menu_title_spans(&app_name);
    let Some(i) = spans.iter().position(|&(x, w)| {
        mx >= x as i32 - 9 && mx < (x + w + 9) as i32
    }) else {
        return false;
    };
    let items = title_menu_items(i, owner);
    open_context_menu(spans[i].0.saturating_sub(14), MENU_BAR_H, items, owner);
    OPEN_TITLE.store(i, Ordering::Relaxed);
    true
}

// menu items
fn title_menu_items(title: usize, owner: Option<usize>) -> Vec<(String, MenuAction)> {
    let windows = WINDOWS.lock();
    let win = owner.and_then(|id| windows.get(id));
    let notepad = matches!(win.map(|w| &w.app), Some(AppState::Notepad { .. }));
    let mut items: Vec<(&str, MenuAction)> = Vec::new();
    match MENU_TITLES[title] {
        "File" => {
            items.push(("New Note", MenuAction::NewNote));
            if notepad {
                items.push(("Save  (Ctrl+S)", MenuAction::Save));
                items.push(("Save As...", MenuAction::SaveAs));
            }
            if let Some(AppState::Explorer { path, .. }) = win.map(|w| &w.app) {
                if path.is_empty() {
                    items.push(("New Folder", MenuAction::NewFolder));
                    items.push(("New File", MenuAction::NewFile));
                }
            }
        }
        "Edit" => {
            if notepad {
                items.push(("Cut All", MenuAction::CutAll));
                items.push(("Copy All", MenuAction::CopyAll));
                items.push(("Paste", MenuAction::Paste));
            }
            if let Some(AppState::Explorer { path, selected: Some(row), .. }) = win.map(|w| &w.app) {
                // skip the .. row
                if path.is_empty() || *row > 0 {
                    items.push(("Rename", MenuAction::Rename));
                }
            }
        }
        "View" => {
            let dark = THEME.load(Ordering::Relaxed);
            items.push((if dark { "Light Mode" } else { "Dark Mode" }, MenuAction::ToggleTheme));
            items.push(("Change Wallpaper", MenuAction::Personalization));
            if matches!(win.map(|w| &w.app), Some(AppState::Explorer { .. })) {
                items.push(("Refresh", MenuAction::Refresh));
            }
        }
        "Window" => {
            if let Some(w) = win {
                items.push(("Minimize", MenuAction::Minimize));
                items.push((if w.maximized { "Restore" } else { "Maximize" }, MenuAction::Maximize));
                items.push(("Close", MenuAction::CloseWindow));
            }
        }
        _ => items.push(("About Our OS", MenuAction::About)),
    }
    if items.is_empty() {
        items.push(("Nothing here yet", MenuAction::Nothing));
    }
    items.into_iter().map(|(s, a)| (s.to_string(), a)).collect()
}

/// Open the rename box for the currently-selected row in Explorer window
/// `window`. `explorer_menu_at` already made sure a real (non-"..") row is
/// selected before offering "Rename" at all, but re-checks here rather than
/// trusting that invariant across the gap between opening the menu and
/// clicking the item.
fn start_rename(window: usize) {
    let windows = WINDOWS.lock();
    let Some(w) = windows.get(window) else { return };
    let AppState::Explorer { mount, path, entries, selected } = &w.app else {
        return;
    };
    let Some(sel) = *selected else { return };
    let up = !path.is_empty();
    if up && sel == 0 {
        return;
    }
    let idx = sel - if up { 1 } else { 0 };
    let Some((name, _, entry_mount)) = entries.get(idx) else {
        return;
    };
    let state = RenameState {
        window,
        mount: mount.unwrap_or(*entry_mount),
        dir_path: path.clone(),
        old_name: name.clone(),
        text: name.clone(),
        saving: false,
        then_close: false,
        error: None,
    };
    drop(windows);
    *RENAME.lock() = Some(state);
    mark_content_dirty();
}

/// Open (or focus) the Settings window on the Personalization page — the
/// target of the desktop's "Change Wallpaper" menu item.
fn open_settings_personalization() {
    let found = {
        let mut windows = WINDOWS.lock();
        let mut found = None;
        for (i, w) in windows.iter_mut().enumerate() {
            let title = core::str::from_utf8(&w.title[..w.title_len]).unwrap_or("");
            if title == "Settings" {
                w.visible = true;
                w.minimized = false;
                w.z = NEXT_Z.fetch_add(1, Ordering::Relaxed);
                for (j, other) in windows.iter_mut().enumerate() {
                    other.focused = j == i;
                }
                found = Some(i);
                break;
            }
        }
        found
    };
    let id = match found {
        Some(id) => id,
        None => create_app_window("Settings"),
    };
    let mut windows = WINDOWS.lock();
    if let Some(w) = windows.get_mut(id) {
        w.app = AppState::Settings {
            page: SettingsPage::Personalization,
        };
        populate_settings(w);
    }
    mark_content_dirty();
}

/// Create a new folder (`is_dir`) or file in the explorer's root, picking a
/// name that doesn't collide with what's currently listed ("Folder",
/// "Folder2", ... / "File.txt", "File2.txt", ... — all valid 8.3 names),
/// then repaint the owning window with the new entry.
fn create_explorer_entry(owner: usize, is_dir: bool) {
    let name = {
        let windows = WINDOWS.lock();
        let mut taken: Vec<String> = Vec::new();
        if let Some(w) = windows.get(owner) {
            if let AppState::Explorer { entries, .. } = &w.app {
                taken.extend(entries.iter().map(|(n, _, _)| n.clone()));
            }
        }
        // Case-insensitive: FAT always stores and lists 8.3 names in
        // uppercase, so a listed "FOLDER" must still count as a collision
        // with the candidate "Folder" — comparing case-sensitively here
        // meant this never detected that collision, kept proposing the same
        // taken name every time, and silently failed on every attempt after
        // the first (the FAT driver's own case-correct check caught it and
        // rejected the create, but that only surfaced as a serial log line,
        // never anything visible in the UI).
        let is_taken = |candidate: &str| taken.iter().any(|t| t.eq_ignore_ascii_case(candidate));
        let base = if is_dir { "Folder" } else { "File.txt" };
        if !is_taken(base) {
            base.to_string()
        } else {
            let mut n = 2;
            loop {
                let candidate = if is_dir {
                    format!("Folder{}", n)
                } else {
                    format!("File{}.txt", n)
                };
                if !is_taken(&candidate) {
                    break candidate;
                }
                n += 1;
            }
        }
    };
    if vfs::create(&name, is_dir) {
        refresh_explorer(owner);
    } else {
        crate::serial_println!(
            "[explorer] could not create '{}' (read-only FS, name taken, or invalid)",
            name
        );
    }
}

/// Re-list the *current* directory (not necessarily the root — Refresh
/// should reload wherever the window currently is) and repaint.
fn refresh_explorer(id: usize) {
    let mut windows = WINDOWS.lock();
    if let Some(w) = windows.get_mut(id) {
        let (mount, path) = match &w.app {
            AppState::Explorer { mount, path, .. } => (*mount, path.clone()),
            _ => return,
        };
        load_explorer_dir(w, mount, path);
    }
    mark_content_dirty();
}

/// Ticks (100 Hz) since boot of the most recent Explorer row click, keyed by
/// `(window, row)` — a second click on the *same* row of the *same* window
/// within [`DOUBLE_CLICK_TICKS`] counts as a double-click ("open").
static LAST_ROW_CLICK: spin::Mutex<Option<(usize, usize, u64)>> = spin::Mutex::new(None);
const DOUBLE_CLICK_TICKS: u64 = 40; // 400 ms

/// What double-clicking an Explorer row resolves to, carried out by the
/// caller once `WINDOWS` is no longer locked — opening/listing needs `vfs`,
/// which (like everywhere else in this file) must not be called while
/// holding the window lock.
enum PendingOpen {
    NavigateUp { window: usize },
    Navigate { window: usize, mount: usize, path: Vec<String> },
    ViewFile { mount: usize, path: Vec<String>, title: String },
}

/// Route a click inside a window's client area to the app's own handler.
/// `window_id` is needed for double-click bookkeeping and to defer any
/// resulting open/navigate until after the caller drops `WINDOWS`.
fn handle_client_click(window_id: usize, w: &mut Window, mx: i32, my: i32) -> Option<PendingOpen> {
    if matches!(&w.app, AppState::Browser { .. }) {
        let cx = (mx - w.x) as usize;
        let cy = (my - (w.y + TITLE_H as i32)) as usize;
        handle_chrome_click(w, cx, cy);
        return None;
    }
    if matches!(&w.app, AppState::Explorer { .. }) {
        let cy = my - (w.y + TITLE_H as i32);
        let row = (cy - EXPLORER_ROWS_Y) / EXPLORER_ROW_H as i32;
        let AppState::Explorer { mount, path, entries, selected } = &mut w.app else {
            return None;
        };
        let up = !path.is_empty();
        let row_count = entries.len() + if up { 1 } else { 0 };
        let hit = if row >= 0 && (row as usize) < row_count {
            Some(row as usize)
        } else {
            None
        };
        *selected = hit;
        let Some(row) = hit else { return None };

        let now = crate::interrupts::ticks();
        let mut last = LAST_ROW_CLICK.lock();
        let is_double = matches!(
            *last,
            Some((lw, lr, lt)) if lw == window_id && lr == row && now.saturating_sub(lt) <= DOUBLE_CLICK_TICKS
        );
        *last = if is_double { None } else { Some((window_id, row, now)) };
        drop(last);
        if !is_double {
            return None;
        }

        if up && row == 0 {
            return Some(PendingOpen::NavigateUp { window: window_id });
        }
        let (name, is_dir, entry_mount) = &entries[row - if up { 1 } else { 0 }];
        let mut full_path = path.clone();
        full_path.push(name.clone());
        let target_mount = mount.unwrap_or(*entry_mount);
        return Some(if *is_dir {
            PendingOpen::Navigate { window: window_id, mount: target_mount, path: full_path }
        } else {
            PendingOpen::ViewFile { mount: target_mount, path: full_path, title: name.clone() }
        });
    }
    if matches!(&w.app, AppState::Notepad { .. }) {
        let cx = (mx - w.x) as usize;
        let cy = (my - (w.y + TITLE_H as i32)) as usize;
        handle_notepad_click(w, cx, cy);
        return None;
    }
    if matches!(&w.app, AppState::Settings { .. }) {
        let cx = (mx - w.x) as usize;
        let cy = (my - (w.y + TITLE_H as i32)) as usize;
        handle_settings_click(w, cx, cy);
    }
    None
}

/// Carry out a [`PendingOpen`] resolved by [`handle_client_click`], after
/// `WINDOWS` has been released.
fn apply_pending_open(action: PendingOpen) {
    match action {
        PendingOpen::NavigateUp { window } => {
            let mut windows = WINDOWS.lock();
            if let Some(w) = windows.get_mut(window) {
                let (mount, mut path) = match &w.app {
                    AppState::Explorer { mount, path, .. } => (*mount, path.clone()),
                    _ => return,
                };
                path.pop();
                if path.is_empty() {
                    load_explorer_dir(w, None, Vec::new());
                } else {
                    load_explorer_dir(w, mount, path);
                }
            }
            mark_content_dirty();
        }
        PendingOpen::Navigate { window, mount, path } => {
            let mut windows = WINDOWS.lock();
            if let Some(w) = windows.get_mut(window) {
                load_explorer_dir(w, Some(mount), path);
            }
            mark_content_dirty();
        }
        PendingOpen::ViewFile { mount, path, title } => {
            open_file_viewer(mount, &path.join("/"), &title);
        }
    }
}

/// Handle a click in the Settings window's client area at `(cx, cy)`.
fn handle_settings_click(w: &mut Window, cx: usize, cy: usize) {
    let page = match &w.app {
        AppState::Settings { page } => *page,
        _ => SettingsPage::Main,
    };
    match page {
        SettingsPage::Main => {
            // The list rows are at y = 8 + n * (text_height + 12); the
            // Personalization row is 4th (0-based).
            let row_h = framebuffer::text_height() + 12;
            if cy.saturating_sub(8) / row_h == 4 {
                w.app = AppState::Settings {
                    page: SettingsPage::Personalization,
                };
                populate_settings(w);
            }
        }
        SettingsPage::Personalization => {
            // Back chip.
            if cx >= 12 && cx < 68 && cy >= 10 && cy < 34 {
                w.app = AppState::Settings {
                    page: SettingsPage::Main,
                };
                populate_settings(w);
            } else {
                // A swatch click applies that wallpaper.
                for i in 0..WALLPAPERS.len() {
                    let (x, y) = swatch_pos(i);
                    if cx >= x && cx < x + SWATCH_W && cy >= y && cy < y + SWATCH_H {
                        apply_wallpaper(i);
                        break;
                    }
                }
            }
        }
    }
}

// ── Mouse & input handling ───────────────────────────────────────────────────

enum TaskbarAction {
    Launchpad,
    App(usize),
    Theme,
}

pub fn handle_mouse() {
    let left = mouse::left();
    let prev = PREV_LEFT.swap(left, Ordering::Relaxed);
    let right = mouse::right();
    let prev_right = PREV_RIGHT.swap(right, Ordering::Relaxed);
    let (mx, my) = mouse::position();
    let (sw, sh) = framebuffer::screen_size();
    if sw == 0 || sh == 0 {
        return;
    }

    // Movement alone doesn't need a full recomposite (see `redraw_cursor_only`)
    // *unless* it's over chrome that shows hover feedback (dock/menu-bar tint,
    // the close-button highlight, the context menu) — that still needs
    // `composite()` to redraw. Gated on `cursor_moved_to` so parking the mouse
    // there doesn't force a full repaint every tick, only on the moves that
    // actually happen.
    let menu_open = MENU.lock().is_some();
    if cursor_moved_to(mx, my) && (cursor_over_hoverable(mx, my, sh) || menu_open) {
        mark_content_dirty();
    }

    // close box first
    if CLOSING.lock().is_some() {
        if left && !prev {
            if let Some(answer) = close_box_hit(mx, my) {
                answer_close(answer);
            }
        }
        return;
    }

    // ── Right-click: dismiss whatever menu is open, then offer the context
    // menu of whatever's under the cursor — the File Explorer's inside an
    // Explorer window, the desktop's (Change Wallpaper) on empty desktop.
    if right && !prev_right {
        close_context_menu();
        if START_OPEN.swap(false, Ordering::Relaxed) {
            mark_content_dirty();
        }
        if let Some((owner, items)) =
            explorer_menu_at(mx, my).or_else(|| desktop_menu_at(mx, my, sh))
        {
            open_context_menu(mx as usize, my as usize, items, owner);
        }
        mark_content_dirty();
        return;
    }

    // ── Left-click while a context menu is open: the menu swallows it — an
    // item click runs the action, a click anywhere else dismisses the menu.
    if menu_open {
        if left && !prev {
            match take_context_menu_action(mx, my) {
                Some((owner, action)) => run_menu_action(action, owner),
                None => {
                    let was = OPEN_TITLE.load(Ordering::Relaxed);
                    close_context_menu();
                    // switch or close menu
                    if my < MENU_BAR_H as i32
                        && open_title_menu(mx)
                        && OPEN_TITLE.load(Ordering::Relaxed) == was
                    {
                        close_context_menu();
                    }
                }
            }
        }
        return;
    }

    // Start menu interactions take priority while it's open.
    if START_OPEN.load(Ordering::Relaxed) {
        if left && !prev && !handle_start_click(mx, my, sw, sh) {
            START_OPEN.store(false, Ordering::Relaxed);
            mark_content_dirty();
        }
        return;
    }

    let mut drag = DRAG.lock();
    // Set by a client-area double-click (Explorer open/navigate); applied
    // after `windows` below is released, since opening/listing needs `vfs`
    // calls that must not happen while the window lock is held.
    let mut pending_open: Option<PendingOpen> = None;

    if left && !prev {
        // Top menu bar click (the theme toggle lives here).
        if my < MENU_BAR_H as i32 {
            if let Some(action) = menu_bar_hit(mx, sw) {
                handle_taskbar(action);
            } else {
                open_title_menu(mx);
            }
            return;
        }

        // Dock (bottom strip) click.
        if my >= (sh - DOCK_H) as i32 {
            if let Some(action) = dock_hit(mx, sw) {
                handle_taskbar(action);
            }
            return;
        }

        // Window hit-testing (topmost first).
        let mut windows = WINDOWS.lock();
        let mut hit_idx: Option<usize> = None;
        let mut best_z: u32 = 0;

        for (i, w) in windows.iter().enumerate() {
            if !w.visible || w.minimized {
                continue;
            }
            let total_h = (TITLE_H + w.h) as i32;
            let inside = mx >= w.x && mx < w.x + w.w as i32 && my >= w.y && my < w.y + total_h;
            if inside && (hit_idx.is_none() || w.z > best_z) {
                hit_idx = Some(i);
                best_z = w.z;
            }
        }

        if let Some(i) = hit_idx {
            let w = &mut windows[i];
            let in_title = my < w.y + TITLE_H as i32;

            // Caption controls (right side of the title bar).
            if in_title {
                let close_x = w.x + w.w as i32 - 40;
                let max_x = w.x + w.w as i32 - 80;
                let min_x = w.x + w.w as i32 - 120;

                if mx >= close_x {
                    request_close(w);
                    mark_content_dirty();
                    return;
                }
                if mx >= max_x {
                    toggle_maximize(w, sw, sh);
                    return;
                }
                if mx >= min_x {
                    w.minimized = true;
                    mark_content_dirty();
                    return;
                }

                // Restore a maximized window before it can be dragged.
                if w.maximized {
                    toggle_maximize(w, sw, sh);
                }

                *drag = Some(Drag {
                    window: i,
                    off_x: mx - w.x,
                    off_y: my - w.y,
                });
            } else {
                // Client-area click: route to the app's own click handler
                // (Explorer row selection/open, Settings navigation, ...).
                pending_open = handle_client_click(i, w, mx, my);
            }

            // Bring window to top & focus.
            w.z = NEXT_Z.fetch_add(1, Ordering::Relaxed);
            for (j, other) in windows.iter_mut().enumerate() {
                other.focused = j == i;
            }
            mark_content_dirty();
        }
    } else if !left && prev {
        *drag = None;
    }

    // Drag movement.
    if let Some(d) = &*drag {
        let mut windows = WINDOWS.lock();
        if let Some(w) = windows.get_mut(d.window) {
            let total_h = (TITLE_H + w.h) as i32;
            let max_x = (sw as i32 - w.w as i32).max(0);
            let max_y = (sh as i32 - DOCK_H as i32 - total_h).max(MENU_BAR_H as i32);
            w.x = (mx - d.off_x).clamp(0, max_x);
            w.y = (my - d.off_y).clamp(MENU_BAR_H as i32, max_y);
            mark_content_dirty();
        }
    }
    drop(drag);

    if let Some(action) = pending_open {
        apply_pending_open(action);
    }
}

/// Toggle a window between its maximized and restored geometry.
fn toggle_maximize(w: &mut Window, sw: usize, sh: usize) {
    if w.maximized {
        w.x = w.prev_x;
        w.y = w.prev_y;
        w.w = w.prev_w;
        w.h = w.prev_h;
        w.maximized = false;
    } else {
        w.prev_x = w.x;
        w.prev_y = w.y;
        w.prev_w = w.w;
        w.prev_h = w.h;
        w.x = 0;
        w.y = MENU_BAR_H as i32;
        w.w = sw;
        w.h = sh.saturating_sub(MENU_BAR_H + DOCK_H + TITLE_H);
        w.maximized = true;
    }
    w.pixels.resize(w.w * w.h, surface_bright());
    draw_notepad(w);
    mark_content_dirty();
}

/// Map a dock click to an action, or `None` if the click missed an icon.
fn dock_hit(mx: i32, sw: usize) -> Option<TaskbarAction> {
    for i in 0..(1 + APPS.len()) {
        let x = dock_icon_x(i, sw) as i32;
        if mx >= x && mx < x + DOCK_ICON as i32 {
            return Some(if i == 0 {
                TaskbarAction::Launchpad
            } else {
                TaskbarAction::App(i - 1)
            });
        }
    }
    None
}

/// Map a menu-bar click to an action (the theme toggle), or `None`.
fn menu_bar_hit(mx: i32, sw: usize) -> Option<TaskbarAction> {
    let (_, _, btn_x, _, _) = menu_bar_status(sw);
    if mx >= btn_x as i32 && mx < (btn_x + MENU_ITEM_W) as i32 {
        return Some(TaskbarAction::Theme);
    }
    None
}

fn handle_taskbar(action: TaskbarAction) {
    match action {
        TaskbarAction::Launchpad => {
            let open = START_OPEN.load(Ordering::Relaxed);
            START_OPEN.store(!open, Ordering::Relaxed);
            mark_content_dirty();
        }
        TaskbarAction::App(i) => open_or_focus(APPS[i]),
        TaskbarAction::Theme => toggle_theme(),
    }
}

/// Open an application window or un-minimize/bring it to the front.
fn open_or_focus(app: &str) {
    let mut windows = WINDOWS.lock();
    let mut found = false;
    for (i, w) in windows.iter_mut().enumerate() {
        let title = core::str::from_utf8(&w.title[..w.title_len]).unwrap_or("");
        if title == app {
            w.visible = true;
            w.minimized = false;
            w.z = NEXT_Z.fetch_add(1, Ordering::Relaxed);
            for (j, other) in windows.iter_mut().enumerate() {
                other.focused = j == i;
            }
            found = true;
            break;
        }
    }
    drop(windows);

    if !found {
        create_app_window(app);
    }
    mark_content_dirty();
}

/// Handle clicks inside the Start menu. Returns `false` if the click landed
/// outside the menu (so the caller can dismiss it).
fn handle_start_click(mx: i32, my: i32, sw: usize, sh: usize) -> bool {
    let (x, y, w, h) = start_menu_rect(sw, sh);
    let mxu = mx as usize;
    let myu = my as usize;
    if mx < x as i32 || mxu >= x + w || my < y as i32 || myu >= y + h {
        return false;
    }

    for i in 0..APPS.len() {
        let (tx, ty) = pinned_tile(i, sw, sh);
        if mxu >= tx && mxu < tx + 84 && myu >= ty && myu < ty + 84 {
            START_OPEN.store(false, Ordering::Relaxed);
            open_or_focus(APPS[i]);
            return true;
        }
    }
    true
}

/// Route keyboard input to the focused window or handle global shortcuts.
/// Handle one keystroke while the rename box is open: edit its text field,
/// or confirm/cancel.
fn handle_rename_key(byte: u8) {
    match byte {
        0x1B => {
            // Escape: cancel, discarding whatever was typed.
            *RENAME.lock() = None;
            mark_content_dirty();
        }
        b'\n' => {
            // Enter: confirm. Take the state so the box closes regardless
            // of whether the rename actually succeeds.
            let Some(r) = RENAME.lock().take() else { return };
            if r.saving {
                finish_save_as(r);
            } else if r.text.is_empty() || r.text == r.old_name {
                // Nothing to do (empty or unchanged) — just close.
            } else if vfs::rename_at(r.mount, &r.dir_path.join("/"), &r.old_name, &r.text) {
                let mut windows = WINDOWS.lock();
                if let Some(w) = windows.get_mut(r.window) {
                    let (mount, path) = match &w.app {
                        AppState::Explorer { mount, path, .. } => (*mount, path.clone()),
                        _ => (None, Vec::new()),
                    };
                    load_explorer_dir(w, mount, path);
                }
            } else {
                crate::serial_println!(
                    "[explorer] could not rename '{}' to '{}' (name taken, read-only FS, or invalid)",
                    r.old_name,
                    r.text
                );
            }
            mark_content_dirty();
        }
        0x08 => {
            if let Some(r) = RENAME.lock().as_mut() {
                r.text.pop();
            }
            mark_content_dirty();
        }
        b' '..=b'~' => {
            if let Some(r) = RENAME.lock().as_mut() {
                if r.text.len() < RENAME_MAX_LEN {
                    r.text.push(byte as char);
                }
            }
            mark_content_dirty();
        }
        _ => {}
    }
}

pub fn handle_key(byte: u8) {
    if CLOSING.lock().is_some() {
        match byte {
            b'\n' => answer_close(CloseAnswer::Save),
            0x1B => answer_close(CloseAnswer::Cancel),
            _ => {}
        }
        return;
    }

    // The rename box, if open, swallows every keystroke.
    if RENAME.lock().is_some() {
        handle_rename_key(byte);
        return;
    }

    // Escape closes an open context menu, then the Start menu.
    if byte == 0x1B {
        let menu_open = MENU.lock().is_some();
        if menu_open {
            close_context_menu();
            return;
        }
        if START_OPEN.load(Ordering::Relaxed) {
            START_OPEN.store(false, Ordering::Relaxed);
            mark_content_dirty();
            return;
        }
    }

    let mut windows = WINDOWS.lock();
    let Some(w) = windows.iter_mut().find(|w| w.focused && w.visible && !w.minimized) else {
        return;
    };

    // Chrome input: while the omnibox — or a page text field — is focused,
    // keystrokes edit it instead of drawing glyphs into the client area.
    let browser_typing = match &w.app {
        AppState::Browser { omnibox_focus, tabs, active, .. } => {
            *omnibox_focus || tabs[*active].focused_field.is_some()
        }
        _ => false,
    };
    if browser_typing {
        handle_browser_key(w, byte);
        return;
    }

    if matches!(&w.app, AppState::Notepad { .. }) {
        if byte == CTRL_S {
            let id = w.id;
            drop(windows);
            save_note(id, false, false);
        } else {
            handle_notepad_key(w, byte);
            mark_content_dirty();
        }
        return;
    }

    let step = framebuffer::char_advance(b' ');
    match byte {
        b'\n' => {
            w.cy += framebuffer::text_height() + 6;
            w.cx = 12;
        }
        0x08 => {
            if w.cx >= step {
                w.cx -= step;
            }
            let (ex, ey) = (w.cx, w.cy);
            for yy in 0..framebuffer::text_height() {
                for xx in 0..step {
                    let px = ex + xx;
                    let py = ey + yy;
                    if px < w.w && py < w.h {
                        w.pixels[py * w.w + px] = surface_bright();
                    }
                }
            }
        }
        b' '..=b'~' => {
            framebuffer::draw_glyph(&mut w.pixels, w.w, w.cx, w.cy, byte, text());
            w.cx += framebuffer::char_advance(byte);
            if w.cx + step > w.w {
                w.cx = 12;
                w.cy += framebuffer::text_height() + 6;
            }
        }
        _ => {}
    }

    if w.cy + framebuffer::text_height() > w.h {
        w.cy = 8;
    }
    mark_content_dirty();
}

// ── Compositing & drawing ────────────────────────────────────────────────────

pub fn composite() {
    let (sw, sh) = framebuffer::screen_size();
    if sw == 0 || sh == 0 {
        return;
    }

    // 1. Wallpaper.
    draw_wallpaper(sw, sh);

    // 2. Windows in z-order.
    let windows = WINDOWS.lock();
    let mut order: Vec<(u32, usize)> = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| w.visible && !w.minimized)
        .map(|(i, w)| (w.z, i))
        .collect();
    order.sort_by_key(|&(z, _)| z);
    for (_, i) in order {
        draw_window(&windows[i]);
    }
    drop(windows);

    // 3. Dock (acrylic; drawn after windows so it blurs them too).
    draw_dock(sw, sh);

    // 4. Top menu bar (drawn over windows so it blurs them too).
    draw_menu_bar(sw, sh);

    // 5. Start menu overlay.
    if START_OPEN.load(Ordering::Relaxed) {
        draw_start_menu(sw, sh);
    }

    // 6. Context menu (floats above everything except the rename box/cursor).
    let menu_open = MENU.lock().is_some();
    if menu_open {
        draw_context_menu();
    }

    // 7. Rename box (a modal, so it sits above the context menu too).
    if RENAME.lock().is_some() {
        draw_rename_box();
    }

    draw_close_box();

    // 8. Cursor on top.
    draw_cursor();
}

/// Draw the rename box: a small centered modal with a text field.
fn draw_rename_box() {
    let rename = RENAME.lock();
    let Some(r) = rename.as_ref() else { return };
    let (sw, sh) = framebuffer::screen_size();
    let w = 320;
    let h = 112;
    let x = sw.saturating_sub(w) / 2;
    let y = sh.saturating_sub(h) / 2;

    framebuffer::draw_drop_shadow(x, y, w, h, 10, 4);
    rounded_surface(x, y, w, h, 10, surface_bright(), surface_border());
    let heading = if r.saving { "Save as" } else { "Rename" };
    framebuffer::put_text(x + 16, y + 14, heading, text());

    rounded_surface(x + 16, y + 44, w - 32, 32, 6, surface(), surface_border());
    framebuffer::put_text(x + 24, y + 52, &r.text, text());
    let caret_x = x + 24 + framebuffer::text_width(&r.text) + 1;
    framebuffer::fill_rect(caret_x, y + 50, 1, framebuffer::text_height(), text());

    match r.error {
        Some(e) => framebuffer::put_text(x + 16, y + h - 26, e, danger()),
        None => {
            framebuffer::put_text(x + 16, y + h - 26, "Enter to confirm, Esc to cancel", text_dim())
        }
    }
}

/// Whether the *desktop* (anything besides pure cursor position — windows,
/// clicks, drags, text, theme, the clock) needs a full [`composite`] pass.
/// Starts `true` so the first frame actually paints something.
///
/// This is deliberately separate from `framebuffer`'s own dirty-*rectangle*
/// tracking, which records exactly which pixels a completed draw touched.
/// This flag instead answers a cheaper question up front — "is a full
/// recomposite even necessary this iteration?" — so the main loop can take
/// the far cheaper [`redraw_cursor_only`] path on the very common "only the
/// mouse moved" frame instead of re-rendering the entire desktop just to
/// move a 12x16 sprite.
static CONTENT_DIRTY: AtomicBool = AtomicBool::new(true);

/// The last caret-blink phase (tick / 25) we redrew focused windows for, so
/// the caret animates at ~2 Hz without redrawing on every tick.
static LAST_CARET_PHASE: AtomicU64 = AtomicU64::new(u64::MAX);

/// Mark the desktop (not just the cursor) as needing a full recomposite.
fn mark_content_dirty() {
    CONTENT_DIRTY.store(true, Ordering::Relaxed);
}

/// Consume the content-dirty flag: `true` at most once per real change.
pub fn take_content_dirty() -> bool {
    CONTENT_DIRTY.swap(false, Ordering::Relaxed)
}

/// Whether a text caret should be visible right now. Blinks at ~2 Hz (25 PIT
/// ticks on, 25 off) so focused search boxes feel alive even when idle.
fn caret_visible() -> bool {
    (crate::interrupts::ticks() / 25) % 2 == 0
}

/// Per-tick hook called from the main loop. Three jobs:
///
/// 1. Redraw any browser window whose focused field is in the *other* half of
///    its blink cycle, so the caret actually animates on screen (the window
///    is otherwise only repainted on input).
/// 2. Composite anything pending *before* a deferred browser fetch starts
///    spinning — otherwise the "Loading…" state painted by `browser_fetch`
///    would never be seen (the fetch blocks the loop, so the composite
///    that happens after it would already show the finished page).
/// 3. Kick off any pending navigation (see [`apply_pending_browser_nav`]).
pub fn poll_ui() {
    if caret_blink_tick() {
        if framebuffer::content_redraw_allowed() && take_content_dirty() {
            composite();
            framebuffer::flush();
        }
    }
    if framebuffer::content_redraw_allowed() && take_content_dirty() {
        composite();
        framebuffer::flush();
    }
    apply_pending_browser_nav();
}

/// Redraw browser windows with a focused text field whenever the caret blink
/// phase flips, so the caret visibly blinks. Returns `true` if anything was
/// redrawn (so the caller composites).
fn caret_blink_tick() -> bool {
    let phase = crate::interrupts::ticks() / 25;
    if LAST_CARET_PHASE.swap(phase, Ordering::Relaxed) == phase {
        return false;
    }
    let mut redrawn = false;
    {
        let mut windows = WINDOWS.lock();
        for w in windows.iter_mut() {
            let focused = match &w.app {
                AppState::Browser { tabs, active, .. } => tabs[*active].focused_field.is_some(),
                _ => false,
            };
            if focused {
                draw_chrome(w);
                redrawn = true;
            }
        }
    }
    if redrawn {
        mark_content_dirty();
    }
    redrawn
}

/// Repaint the screen from inside a long synchronous operation (a browser
/// fetch's NIC spin loops, via `net::ui_yield`). Only safe when no locks are
/// held — which is guaranteed for fetches, since they run in
/// [`apply_pending_browser_nav`] after `WINDOWS` is released.
pub fn refresh_ui() {
    if framebuffer::content_redraw_allowed() && take_content_dirty() {
        composite();
        framebuffer::flush();
    } else if cursor_moved() && framebuffer::cursor_redraw_allowed() {
        redraw_cursor_only();
        framebuffer::flush();
    }
}

/// Whether the cursor has moved since it was last drawn — the trigger for
/// the [`redraw_cursor_only`] fast path.
pub fn cursor_moved() -> bool {
    let (mx, my) = mouse::position();
    cursor_moved_to(mx, my)
}

fn cursor_moved_to(mx: i32, my: i32) -> bool {
    *CURSOR_DRAWN_AT.lock() != Some((mx, my))
}

/// Whether `(mx, my)` is over UI chrome that shows live hover feedback (the
/// menu bar, the dock, or a window's caption-control cluster) — regions
/// where pure cursor movement still needs a full [`composite`], not just
/// [`redraw_cursor_only`], for the highlight itself to update.
fn cursor_over_hoverable(mx: i32, my: i32, sh: usize) -> bool {
    if my < MENU_BAR_H as i32 || my >= (sh - DOCK_H) as i32 {
        return true;
    }
    let windows = WINDOWS.lock();
    windows.iter().any(|w| {
        w.visible
            && !w.minimized
            && my >= w.y
            && my < w.y + TITLE_H as i32
            && mx >= w.x + w.w as i32 - 120
            && mx < w.x + w.w as i32
    })
}

/// Last displayed minute-of-day (0..1440), or `u32::MAX` before the first
/// check. Cheap to poll every main-loop iteration (a handful of CMOS port
/// reads) so the menu-bar clock stays live even though nothing else marks
/// the screen dirty between mouse/keyboard events.
static LAST_CLOCK_MINUTE: AtomicU32 = AtomicU32::new(u32::MAX);

/// Mark the desktop dirty if the displayed clock would now read differently.
pub fn tick_clock() {
    let dt = rtc::read();
    let minute_of_day = dt.hour as u32 * 60 + dt.minute as u32;
    if LAST_CLOCK_MINUTE.swap(minute_of_day, Ordering::Relaxed) != minute_of_day {
        mark_content_dirty();
    }
}

fn lerp_color(a: u32, b: u32, t: u32) -> u32 {
    let ar = ((a >> 16) & 0xFF) as i32;
    let ag = ((a >> 8) & 0xFF) as i32;
    let ab = (a & 0xFF) as i32;
    let br = ((b >> 16) & 0xFF) as i32;
    let bg = ((b >> 8) & 0xFF) as i32;
    let bb = (b & 0xFF) as i32;
    let t = t as i32;
    let r = (ar + ((br - ar) * t >> 8)) as u8;
    let g = (ag + ((bg - ag) * t >> 8)) as u8;
    let b = (ab + ((bb - ab) * t >> 8)) as u8;
    framebuffer::rgb(r, g, b)
}

/// Draw the currently selected wallpaper across the whole screen.
fn draw_wallpaper(sw: usize, sh: usize) {
    match WALLPAPERS.get(WALLPAPER_IDX.load(Ordering::Relaxed)).copied() {
        Some(WallpaperSpec::Theme) => draw_gradient(sw, sh, wall_top(), wall_mid(), wall_bot()),
        Some(WallpaperSpec::Gradient { top, mid, bot }) => draw_gradient(sw, sh, top, mid, bot),
        Some(WallpaperSpec::Solid(c)) => framebuffer::fill_rect(0, 0, sw, sh, c),
        Some(WallpaperSpec::Bitmap(i)) => {
            // Render row-by-row into a scratch row and blit each strip — no
            // full-screen allocation needed.
            let mut row = [0u32; 2048];
            for y in 0..sh {
                wallpapers::render_row(i, y, sh, sw, &mut row[..sw.min(2048)]);
                framebuffer::blit_region(0, y, sw, 1, &row[..sw.min(2048)]);
            }
        }
        None => draw_gradient(sw, sh, wall_top(), wall_mid(), wall_bot()),
    }
}

/// Draw a smooth three-stop vertical gradient across the whole screen.
fn draw_gradient(sw: usize, sh: usize, top: u32, mid: u32, bot: u32) {
    if sh < 2 {
        framebuffer::fill_rect(0, 0, sw, sh, mid);
        return;
    }
    let half = sh / 2;
    for y in 0..sh {
        let color = if y < half {
            lerp_color(top, mid, (y * 255 / half) as u32)
        } else {
            lerp_color(mid, bot, ((y - half) * 255 / (sh - half)) as u32)
        };
        framebuffer::fill_rect(0, y, sw, 1, color);
    }
}

/// Draw a rounded surface with an optional 1px border (Windows 11 cards).
fn rounded_surface(x: usize, y: usize, w: usize, h: usize, radius: usize, fill: u32, border: u32) {
    if border != 0 && w > 2 && h > 2 {
        framebuffer::fill_rounded_rect_alpha(x, y, w, h, radius, border, 255);
        framebuffer::fill_rounded_rect_alpha(x + 1, y + 1, w - 2, h - 2, radius.saturating_sub(1), fill, 255);
    } else {
        framebuffer::fill_rounded_rect_alpha(x, y, w, h, radius, fill, 255);
    }
}

// ── Vector app icons ─────────────────────────────────────────────────────────

/// Draw the vector icon for app `index` into a 32x32 box at `(ox, oy)`.
fn draw_app_icon(index: usize, ox: usize, oy: usize) {
    match index {
        0 => draw_icon_folder(ox, oy),
        1 => draw_icon_terminal(ox, oy),
        2 => draw_icon_notepad(ox, oy),
        3 => draw_icon_settings(ox, oy),
        4 => draw_icon_calculator(ox, oy),
        5 => draw_icon_about(ox, oy),
        6 => draw_icon_chrome(ox, oy),
        _ => draw_icon_about(ox, oy),
    }
}

/// File Explorer: an amber folder with a lighter tab.
fn draw_icon_folder(ox: usize, oy: usize) {
    let body = framebuffer::rgb(0xF5, 0xB3, 0x01);
    let tab = framebuffer::rgb(0xF9, 0xCB, 0x5E);
    framebuffer::fill_rounded_rect_alpha(ox + 3, oy + 12, 26, 15, 3, body, 255);
    framebuffer::fill_rounded_rect_alpha(ox + 5, oy + 7, 12, 7, 2, tab, 255);
}

/// Terminal: a dark rounded tile with a white `>_` prompt.
fn draw_icon_terminal(ox: usize, oy: usize) {
    let dark = framebuffer::rgb(0x1E, 0x1E, 0x1E);
    let white = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    framebuffer::fill_rounded_rect_alpha(ox + 2, oy + 3, 28, 26, 6, dark, 255);
    // Chevron (2px thick) + underscore.
    framebuffer::draw_line((ox + 9) as i32, (oy + 12) as i32, (ox + 15) as i32, (oy + 16) as i32, white);
    framebuffer::draw_line((ox + 10) as i32, (oy + 12) as i32, (ox + 16) as i32, (oy + 16) as i32, white);
    framebuffer::draw_line((ox + 15) as i32, (oy + 16) as i32, (ox + 9) as i32, (oy + 20) as i32, white);
    framebuffer::draw_line((ox + 16) as i32, (oy + 16) as i32, (ox + 10) as i32, (oy + 20) as i32, white);
    framebuffer::fill_rect(ox + 18, oy + 20, 8, 2, white);
}

/// Notepad: a white page with a red margin and grey text lines.
fn draw_icon_notepad(ox: usize, oy: usize) {
    let white = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    let border = framebuffer::rgb(0xD0, 0xD0, 0xD0);
    let red = framebuffer::rgb(0xE5, 0x48, 0x4D);
    let grey = framebuffer::rgb(0xB4, 0xB4, 0xB4);
    framebuffer::fill_rounded_rect_alpha(ox + 7, oy + 4, 18, 24, 2, border, 255);
    framebuffer::fill_rounded_rect_alpha(ox + 8, oy + 5, 16, 22, 1, white, 255);
    framebuffer::fill_rect(ox + 12, oy + 9, 1, 14, red);
    framebuffer::fill_rect(ox + 15, oy + 10, 7, 1, grey);
    framebuffer::fill_rect(ox + 15, oy + 13, 7, 1, grey);
    framebuffer::fill_rect(ox + 15, oy + 16, 7, 1, grey);
    framebuffer::fill_rect(ox + 15, oy + 19, 5, 1, grey);
}

/// Settings: three horizontal sliders with round knobs.
fn draw_icon_settings(ox: usize, oy: usize) {
    let grey = framebuffer::rgb(0x6B, 0x72, 0x80);
    framebuffer::fill_rect(ox + 6, oy + 9, 20, 2, grey);
    framebuffer::fill_circle((ox + 12) as i32, (oy + 10) as i32, 3, grey);
    framebuffer::fill_rect(ox + 6, oy + 15, 20, 2, grey);
    framebuffer::fill_circle((ox + 22) as i32, (oy + 16) as i32, 3, grey);
    framebuffer::fill_rect(ox + 6, oy + 21, 20, 2, grey);
    framebuffer::fill_circle((ox + 16) as i32, (oy + 22) as i32, 3, grey);
}

/// Calculator: a rounded body with a display and a 2x2 button grid.
fn draw_icon_calculator(ox: usize, oy: usize) {
    let mint = framebuffer::rgb(0x10, 0xB9, 0x81);
    let white = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    framebuffer::fill_rounded_rect_alpha(ox + 5, oy + 4, 22, 24, 4, mint, 255);
    framebuffer::fill_rect(ox + 8, oy + 7, 16, 5, white);
    for r in 0..2 {
        for c in 0..2 {
            framebuffer::fill_rect(ox + 8 + c * 6, oy + 15 + r * 6, 4, 4, white);
        }
    }
}

/// About OS: a violet circle with a white "i".
fn draw_icon_about(ox: usize, oy: usize) {
    let violet = framebuffer::rgb(0x8B, 0x5C, 0xF6);
    let white = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    framebuffer::fill_circle((ox + 16) as i32, (oy + 16) as i32, 9, violet);
    framebuffer::fill_rect(ox + 15, oy + 13, 2, 2, white);
    framebuffer::fill_rect(ox + 15, oy + 17, 2, 5, white);
}

/// Chrome: a blue globe with red/green/yellow accents.
fn draw_icon_chrome(ox: usize, oy: usize) {
    let cx = (ox + 16) as i32;
    let cy = (oy + 16) as i32;
    let blue = framebuffer::rgb(0x42, 0x85, 0xF4);
    let white = framebuffer::rgb(0xFF, 0xFF, 0xFF);
    let red = framebuffer::rgb(0xEA, 0x43, 0x35);
    let green = framebuffer::rgb(0x34, 0xA8, 0x53);
    let yellow = framebuffer::rgb(0xFB, 0xBC, 0x05);
    framebuffer::fill_circle(cx, cy, 10, blue);
    framebuffer::fill_circle(cx, cy, 6, white);
    framebuffer::fill_circle(cx, cy - 4, 2, red);
    framebuffer::fill_circle(cx + 3, cy + 2, 2, green);
    framebuffer::fill_circle(cx - 3, cy + 2, 2, yellow);
    framebuffer::fill_circle(cx, cy, 1, blue);
}

/// Draw the menu-bar theme toggle icon: a crescent moon in light mode (click to
/// switch to dark) or a sun in dark mode (click to switch to light).
fn draw_theme_icon_small(ox: usize, oy: usize) {
    let fg = text();
    let cx = (ox + MENU_ITEM_W / 2) as i32;
    let cy = (oy + MENU_BAR_H / 2) as i32;

    if THEME.load(Ordering::Relaxed) {
        // Dark mode: a sun (filled disc + 8 rays).
        framebuffer::fill_circle(cx, cy, 5, fg);
        for (dx, dy) in [
            (0, -1),
            (1, -1),
            (1, 0),
            (1, 1),
            (0, 1),
            (-1, 1),
            (-1, 0),
            (-1, -1),
        ] {
            framebuffer::draw_line(cx + dx * 7, cy + dy * 7, cx + dx * 9, cy + dy * 9, fg);
        }
    } else {
        // Light mode: a crescent moon (disc with a bite taken out).
        framebuffer::fill_circle(cx, cy, 6, fg);
        framebuffer::fill_circle(cx + 3, cy - 3, 5, surface());
    }
}

/// Draw the dock's Launchpad launcher icon: an accent disc with a 3x3 app grid.
fn draw_launchpad_icon(ox: usize, oy: usize) {
    let cx = (ox + DOCK_ICON / 2) as i32;
    let cy = (oy + DOCK_ICON / 2) as i32;
    framebuffer::fill_circle(cx, cy, 20, accent());
    for r in 0..3 {
        for c in 0..3 {
            framebuffer::fill_rounded_rect_alpha(
                ox + 10 + c * 8,
                oy + 10 + r * 8,
                4,
                4,
                1,
                surface_bright(),
                255,
            );
        }
    }
}

/// Draw a Windows 11-style window with rounded corners and right-side controls.
fn draw_window(w: &Window) {
    let x = w.x.max(0) as usize;
    let y = w.y.max(0) as usize;
    let total_h = TITLE_H + w.h;

    // Soft drop shadow.
    framebuffer::draw_drop_shadow(x, y, w.w, total_h, 10, 4);

    // Window surface (rounded, with a 1px border).
    let bg = if w.focused { surface_bright() } else { surface() };
    rounded_surface(x, y, w.w, total_h, 8, bg, surface_border());

    // Title/body divider.
    framebuffer::fill_rect(x + 1, y + TITLE_H - 1, w.w.saturating_sub(2), 1, surface_border());

    // Title text.
    let title = core::str::from_utf8(&w.title[..w.title_len]).unwrap_or("Window");
    framebuffer::put_text(x + 12, y + (TITLE_H - framebuffer::text_height()) / 2, title, if w.focused { text() } else { text_dim() });

    // Caption controls (right-aligned).
    let (mx, my) = mouse::position();
    let mx = mx as i32;
    let my = my as i32;
    let close_x = x + w.w - 40;
    let max_x = x + w.w - 80;
    let min_x = x + w.w - 120;

    let hover_close = w.focused
        && mx >= close_x as i32
        && mx < (x + w.w) as i32
        && my >= y as i32
        && my < (y + TITLE_H) as i32;

    if hover_close {
        framebuffer::fill_rect(close_x, y, 40, TITLE_H, danger());
    }
    let close_color = if hover_close { surface_bright() } else { text_dim() };
    let ctrl_color = if w.focused { text_dim() } else { surface_border() };

    draw_close(close_x, y, close_color);
    draw_maximize(max_x, y, ctrl_color);
    draw_minimize(min_x, y, ctrl_color);

    // Client area.
    framebuffer::blit_region(x, y + TITLE_H, w.w, w.h, &w.pixels);
}

fn draw_minimize(cx: usize, y: usize, color: u32) {
    let cy = y + TITLE_H / 2;
    framebuffer::fill_rect(cx + 14, cy, 12, 1, color);
}

fn draw_maximize(cx: usize, y: usize, color: u32) {
    let cy = y + TITLE_H / 2 - 5;
    framebuffer::draw_rect(cx + 14, cy, 12, 10, color);
}

fn draw_close(cx: usize, y: usize, color: u32) {
    let cx = (cx + 20) as i32;
    let cy = (y + TITLE_H / 2) as i32;
    framebuffer::draw_line(cx - 6, cy - 6, cx + 6, cy + 6, color);
    framebuffer::draw_line(cx + 6, cy - 6, cx - 6, cy + 6, color);
}

/// X position of the `index`-th dock icon (0 = Launchpad, then the apps).
fn dock_icon_x(index: usize, sw: usize) -> usize {
    let count = 1 + APPS.len();
    let total = count * DOCK_ICON + (count - 1) * DOCK_GAP;
    let start = (sw.saturating_sub(total)) / 2;
    start + index * (DOCK_ICON + DOCK_GAP)
}

/// Layout of the menu bar's right-side status cluster: returns the x positions
/// of the time, the date, and the theme toggle, plus the two strings.
fn menu_bar_status(sw: usize) -> (usize, usize, usize, alloc::string::String, alloc::string::String) {
    let (time, date) = clock_strings();
    let time_x = sw.saturating_sub(12 + framebuffer::text_width(&time));
    let date_x = time_x.saturating_sub(16 + framebuffer::text_width(&date));
    let btn_x = date_x.saturating_sub(12 + MENU_ITEM_W);
    (time_x, date_x, btn_x, time, date)
}

/// Current time ("3:42 PM") and date ("Sun Aug 16") from the CMOS RTC.
fn clock_strings() -> (alloc::string::String, alloc::string::String) {
    let dt = rtc::read();
    let mut h = dt.hour % 24;
    let ampm = if h < 12 { "AM" } else { "PM" };
    if h == 0 {
        h = 12;
    }
    if h > 12 {
        h -= 12;
    }
    let time = format!("{}:{:02} {}", h, dt.minute, ampm);
    let date = format!(
        "{} {} {:02}",
        weekday_name(dt.weekday),
        month_name(dt.month),
        dt.day
    );
    (time, date)
}

fn weekday_name(w: u8) -> &'static str {
    match w {
        1 => "Sun",
        2 => "Mon",
        3 => "Tue",
        4 => "Wed",
        5 => "Thu",
        6 => "Fri",
        7 => "Sat",
        _ => "?",
    }
}

fn month_name(m: u8) -> &'static str {
    match m {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "?",
    }
}

/// Draw the macOS-style dock: a translucent rounded bar holding the Launchpad
/// launcher followed by all app icons.
fn draw_dock(sw: usize, sh: usize) {
    let y = sh - DOCK_H;
    let (mx, my) = mouse::position();
    let mx = mx as i32;
    let my = my as i32;

    // Translucent rounded dock bar behind the icons.
    let count = 1 + APPS.len();
    let total = count * DOCK_ICON + (count - 1) * DOCK_GAP;
    let pad = 10;
    let bar_x = dock_icon_x(0, sw).saturating_sub(pad);
    let bar_y = y + 4;
    let bar_w = total + pad * 2;
    let bar_h = DOCK_ICON + 14;
    framebuffer::blur_region(bar_x, bar_y, bar_w, bar_h, 3);
    framebuffer::fill_rounded_rect_alpha(bar_x, bar_y, bar_w, bar_h, 16, surface(), 190);

    let iy = y + 8;
    for i in 0..count {
        let ix = dock_icon_x(i, sw);
        let hover = mx >= ix as i32
            && mx < (ix + DOCK_ICON) as i32
            && my >= iy as i32
            && my < (iy + DOCK_ICON) as i32;
        if hover {
            framebuffer::fill_rounded_rect_alpha(ix, iy, DOCK_ICON, DOCK_ICON, 10, text_dim(), 40);
        }

        if i == 0 {
            draw_launchpad_icon(ix, iy);
        } else {
            let app = i - 1;
            let name = APPS[app];
            // Center the 32px app icon inside the 48px dock tile.
            draw_app_icon(app, ix + 8, iy + 8);

            // Running-indicator dot below the icon.
            let running = WINDOWS.lock().iter().any(|w| {
                let t = core::str::from_utf8(&w.title[..w.title_len]).unwrap_or("");
                t == name && w.visible
            });
            if running {
                framebuffer::fill_circle(
                    (ix + DOCK_ICON / 2) as i32,
                    (y + DOCK_H - 10) as i32,
                    3,
                    accent(),
                );
            }
        }
    }
}

/// Draw the macOS-style top menu bar: OS name on the left, theme toggle + date
/// + time on the right.
fn draw_menu_bar(sw: usize, _sh: usize) {
    let (mx, _my) = mouse::position();
    let mx = mx as i32;

    // Translucent bar with a hairline border underneath.
    framebuffer::blur_region(0, 0, sw, MENU_BAR_H, 2);
    framebuffer::fill_rect_alpha(0, 0, sw, MENU_BAR_H, surface(), 220);
    framebuffer::fill_rect(0, MENU_BAR_H - 1, sw, 1, surface_border());

    let ty = (MENU_BAR_H - framebuffer::text_height()) / 2;

    // Left: logo + OS name + active (focused) app name.
    framebuffer::fill_circle(16, (MENU_BAR_H / 2) as i32, 5, accent());
    framebuffer::put_text(28, ty, "Our OS", text_dim());

    // The focused window's title (the "active app"), or "Desktop" when nothing
    // is focused — mirroring macOS showing "Finder" on an empty desktop.
    let (_, app_name) = active_window();
    let app_x = 28 + framebuffer::text_width("Our OS") + 18;
    framebuffer::put_text(app_x, ty, &app_name, text());

    // Standard macOS-style application menus after the app name.
    let open = OPEN_TITLE.load(Ordering::Relaxed);
    for (i, (x, w)) in menu_title_spans(&app_name).into_iter().enumerate() {
        if i == open {
            framebuffer::fill_rect_alpha(x - 9, 0, w + 18, MENU_BAR_H - 1, text_dim(), 40);
        }
        framebuffer::put_text(x, ty, MENU_TITLES[i], text_dim());
    }

    // Right: network status, theme toggle, date, time.
    let (time_x, date_x, btn_x, time, date) = menu_bar_status(sw);
    framebuffer::put_text(time_x, ty, &time, text());
    framebuffer::put_text(date_x, ty, &date, text_dim());
    let (net_buf, net_len) = crate::net::status();
    let net_label = core::str::from_utf8(&net_buf[..net_len]).unwrap_or("");
    if !net_label.is_empty() {
        let net_x = btn_x.saturating_sub(20 + framebuffer::text_width(net_label));
        framebuffer::put_text(net_x, ty, net_label, text_dim());
    }

    let hover = mx >= btn_x as i32 && mx < (btn_x + MENU_ITEM_W) as i32;
    if hover {
        framebuffer::fill_rect_alpha(btn_x, 0, MENU_ITEM_W, MENU_BAR_H, text_dim(), 40);
    }
    draw_theme_icon_small(btn_x, 0);
}

fn start_menu_rect(sw: usize, sh: usize) -> (usize, usize, usize, usize) {
    let w = 520;
    let h = 420;
    let x = (sw.saturating_sub(w)) / 2;
    let y = sh.saturating_sub(DOCK_H + h + 12);
    (x, y, w, h)
}

fn pinned_tile(index: usize, sw: usize, sh: usize) -> (usize, usize) {
    let (mx, my, _, _) = start_menu_rect(sw, sh);
    let tile = 84;
    let gap_x = 24;
    let gap_y = 16;
    let col = index % 3;
    let row = index / 3;
    (mx + 24 + col * (tile + gap_x), my + 96 + row * (tile + gap_y))
}

/// Draw the centered Launchpad-style app launcher.
fn draw_start_menu(sw: usize, sh: usize) {
    let (x, y, w, h) = start_menu_rect(sw, sh);

    // Acrylic panel.
    framebuffer::blur_region(x, y, w, h, 3);
    rounded_surface(x, y, w, h, 8, surface_bright(), surface_border());

    // Search box.
    rounded_surface(x + 20, y + 16, w - 40, 36, 8, surface(), surface_border());
    framebuffer::put_text(x + 40, y + 25, "Type here to search", text_dim());

    // Pinned apps.
    framebuffer::put_text(x + 24, y + 68, "Pinned", text());
    for i in 0..APPS.len() {
        let (tx, ty) = pinned_tile(i, sw, sh);
        let name = APPS[i];

        // Light rounded tile behind each icon.
        rounded_surface(tx + 24, ty, 36, 36, 8, surface(), surface_border());
        draw_app_icon(i, tx + 26, ty + 2);

        let nx = tx + (84 - framebuffer::text_width(name)) / 2;
        framebuffer::put_text(nx, ty + 42, name, text());
    }

    // Recommended files.
    framebuffer::put_text(x + 24, y + 236, "Recommended", text());
    for (i, f) in ["hello.txt", "FAT.TXT", "SUBDIR/NESTED.TXT"].iter().enumerate() {
        framebuffer::put_text(x + 24, y + 262 + i * 24, f, text_dim());
    }

    // Bottom row: account + power.
    framebuffer::put_text(x + 24, y + h - 32, "user", text());
    rounded_surface(x + w - 56, y + h - 42, 36, 28, 6, surface(), surface_border());
    framebuffer::put_text(x + w - 44, y + h - 36, "P", text());
}

// ── Cursor (drawn as a save-under sprite) ────────────────────────────────────
//
// The cursor is redrawn far more often than anything else on screen (every
// mouse-move packet), so it's the one thing worth not routing through a full
// `composite()` pass. Every draw — whether from `composite()` or the fast
// path below — goes through `capture_and_draw_cursor`, which first saves the
// small patch of back buffer the sprite is about to cover. A later
// cursor-only move can then cheaply undo the old draw by restoring that
// patch, instead of repainting the wallpaper/windows/dock/menu bar just to
// shift a 12x16 sprite.

const CURSOR_W: usize = 12;
const CURSOR_H: usize = 16;

const CURSOR: [[u8; CURSOR_W]; CURSOR_H] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 1, 1, 1, 1, 0, 0],
    [1, 2, 2, 1, 2, 2, 1, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 1, 2, 2, 1, 0, 0, 0, 0],
    [1, 1, 0, 0, 1, 2, 2, 1, 0, 0, 0, 0],
    [1, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0, 0],
    [0, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0],
];

/// Back-buffer pixels saved from under the cursor's last draw.
static CURSOR_UNDER: spin::Mutex<[u32; CURSOR_W * CURSOR_H]> =
    spin::Mutex::new([0; CURSOR_W * CURSOR_H]);

/// Screen position the cursor was last drawn at (and `CURSOR_UNDER` was
/// captured at), or `None` before the first draw.
static CURSOR_DRAWN_AT: spin::Mutex<Option<(i32, i32)>> = spin::Mutex::new(None);

/// Draw the mouse cursor at its current position, saving what's underneath
/// first. Called at the end of every full [`composite`] pass.
fn draw_cursor() {
    let (mx, my) = mouse::position();
    capture_and_draw_cursor(mx, my);
}

/// Save the patch of back buffer at `(mx, my)`, draw the cursor sprite over
/// it, and record where — the shared core of both [`draw_cursor`] and
/// [`redraw_cursor_only`].
fn capture_and_draw_cursor(mx: i32, my: i32) {
    let mut under = [0u32; CURSOR_W * CURSOR_H];
    framebuffer::capture_region(mx as usize, my as usize, CURSOR_W, CURSOR_H, &mut under);

    for (row, line) in CURSOR.iter().enumerate() {
        for (col, &cell) in line.iter().enumerate() {
            let color = match cell {
                1 => framebuffer::rgb(0x00, 0x00, 0x00),
                2 => framebuffer::rgb(0xFF, 0xFF, 0xFF),
                _ => continue,
            };
            framebuffer::put_pixel(mx as usize + col, my as usize + row, color);
        }
    }

    *CURSOR_UNDER.lock() = under;
    *CURSOR_DRAWN_AT.lock() = Some((mx, my));
}

/// Fast path for a frame where *only* the cursor moved: erase it at its old
/// position (restoring the patch saved under it) and redraw at the new one,
/// touching two ~12x16 regions instead of repainting the whole desktop.
///
/// Only correct when nothing else has changed the back buffer since the
/// cursor was last drawn — callers must check [`take_content_dirty`] first
/// and take the full `composite()` path instead whenever that's true.
pub fn redraw_cursor_only() {
    if let Some((px, py)) = *CURSOR_DRAWN_AT.lock() {
        let under = *CURSOR_UNDER.lock();
        framebuffer::blit_region(px as usize, py as usize, CURSOR_W, CURSOR_H, &under);
    }
    let (mx, my) = mouse::position();
    capture_and_draw_cursor(mx, my);
}
