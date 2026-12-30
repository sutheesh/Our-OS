// note lines
use alloc::collections::VecDeque;

use crate::framebuffer;

// character size in bytes
pub(super) fn note_char_len(text: &[u8], i: usize) -> usize {
    let rest = &text[i..];
    let n = match rest[0] {
        b'\r' if rest.get(1) == Some(&b'\n') => return 2,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 1,
    };
    if rest.len() >= n && core::str::from_utf8(&rest[..n]).is_ok() { n } else { 1 }
}

// previous character
pub(super) fn note_prev(text: &[u8], i: usize) -> usize {
    let len = (2..=4).rev().find(|&n| i >= n && note_char_len(text, i - n) == n);
    i.saturating_sub(len.unwrap_or(1))
}

fn note_newline(text: &[u8], i: usize) -> bool {
    text[i] == b'\n' || (text[i] == b'\r' && text.get(i + 1) == Some(&b'\n'))
}

pub(super) fn note_advance(b: u8) -> usize {
    if b == b'\t' { 4 * framebuffer::char_advance(b' ') } else { framebuffer::char_advance(b) }
}

// line end, next line
pub(super) fn note_line_end(text: &[u8], start: usize, max_w: usize) -> (usize, Option<usize>) {
    let mut i = start;
    let mut x = 0;
    while i < text.len() {
        let len = note_char_len(text, i);
        if note_newline(text, i) {
            return (i, Some(i + len));
        }
        x += note_advance(text[i]);
        if x > max_w && i > start {
            return (i, Some(i));
        }
        i += len;
    }
    (text.len(), None)
}

fn note_paragraph(text: &[u8], pos: usize) -> usize {
    text[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
}

pub(super) fn note_line_start(text: &[u8], pos: usize, max_w: usize) -> usize {
    let mut start = note_paragraph(text, pos);
    while let (_, Some(next)) = note_line_end(text, start, max_w) {
        if next > pos {
            break;
        }
        start = next;
    }
    start
}

pub(super) fn note_lines_up(text: &[u8], mut line: usize, mut rows: usize, max_w: usize) -> usize {
    while rows > 0 && line > 0 {
        // redo lines above
        let mut starts = VecDeque::new();
        let mut at = note_paragraph(text, line - 1);
        while at < line {
            starts.push_back(at);
            if starts.len() > rows {
                starts.pop_front();
            }
            match note_line_end(text, at, max_w).1 {
                Some(next) => at = next,
                None => break,
            }
        }
        rows -= starts.len();
        line = starts[0];
    }
    line
}

pub(super) fn note_lines_down(text: &[u8], mut line: usize, rows: usize, max_w: usize) -> usize {
    for _ in 0..rows {
        match note_line_end(text, line, max_w).1 {
            Some(next) => line = next,
            None => break,
        }
    }
    line
}

// closest character
pub(super) fn note_at_x(text: &[u8], start: usize, x: usize, max_w: usize) -> usize {
    let (end, next) = note_line_end(text, start, max_w);
    let mut i = start;
    let mut cx = 0;
    while i < end {
        let adv = note_advance(text[i]);
        if x < cx + adv / 2 {
            return i;
        }
        cx += adv;
        i += note_char_len(text, i);
    }
    // stay on this line
    if next == Some(end) { note_prev(text, end) } else { end }
}

pub(super) fn note_next(text: &[u8], i: usize) -> usize {
    if i < text.len() { i + note_char_len(text, i) } else { i }
}

pub(super) fn note_x(text: &[u8], line: usize, caret: usize) -> usize {
    let mut x = 0;
    let mut i = line;
    while i < caret {
        x += note_advance(text[i]);
        i += note_char_len(text, i);
    }
    x
}
