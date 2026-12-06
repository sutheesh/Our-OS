//! CSS2/CSS3 engine: tokenize → parse → match → cascade → compute.
//!
//! Supports: tag/class/id selectors, descendant/child/sibling combinators,
//! pseudo-classes, specificity, inheritance, box model, flexbox, typography.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

// ═══════════════════════════════════════════════════════════════════════════════
// Types
// ═══════════════════════════════════════════════════════════════════════════════

pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

pub struct Rule {
    pub selectors: Vec<ComplexSelector>,
    pub declarations: Vec<Declaration>,
    pub source_order: usize,
}

#[derive(Clone)]
pub struct Declaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

#[derive(Clone)]
pub struct ComplexSelector {
    pub parts: Vec<SelectorPart>,
}

#[derive(Clone)]
pub struct SelectorPart {
    pub compound: CompoundSelector,
    /// Combinator joining this part to the previous one (`None` on the first
    /// part). Read by right-to-left matching to walk the ancestor chain.
    pub combinator: Option<Combinator>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Combinator {
    Descendant,
    Child,
    Adjacent,
    Subsequent,
}

#[derive(Clone, Default)]
pub struct CompoundSelector {
    pub type_name: Option<String>,
    pub classes: Vec<String>,
    pub id: Option<String>,
    pub pseudo_classes: Vec<PseudoClass>,
    pub pseudo_element: Option<String>,
    pub negated: Option<Box<CompoundSelector>>,
}

#[derive(Clone)]
pub enum PseudoClass {
    Hover,
    Focus,
    FirstChild,
    LastChild,
    NthChild(i32, i32),
    NthOfType(i32, i32),
    Enabled,
    Disabled,
    Checked,
    Link,
    Visited,
    Empty,
}

// ── Computed style types ─────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub enum DisplayType {
    Block, Inline, InlineBlock, Flex, InlineFlex, Grid, InlineGrid,
    ListItem, Table, TableRow, TableCell, None,
}

#[derive(Clone, Copy, PartialEq)]
pub enum PositionType { Static, Relative, Absolute, Fixed }

#[derive(Clone, Copy, PartialEq)]
pub enum FloatType { None, Left, Right }

#[derive(Clone, Copy, PartialEq)]
pub enum FlexDirection { Row, RowReverse, Column, ColumnReverse }

#[derive(Clone, Copy, PartialEq)]
pub enum FlexWrap { NoWrap, Wrap }

#[derive(Clone, Copy, PartialEq)]
pub enum JustifyContent { FlexStart, FlexEnd, Center, SpaceBetween, SpaceAround, SpaceEvenly }

#[derive(Clone, Copy, PartialEq)]
pub enum AlignItems { FlexStart, FlexEnd, Center, Stretch, Baseline }

#[derive(Clone, Copy, PartialEq)]
pub enum TextAlign { Left, Right, Center, Justify }

#[derive(Clone, Copy, PartialEq)]
pub enum Overflow { Visible, Hidden, Scroll, Auto }

#[derive(Clone, Copy, PartialEq)]
pub enum BorderStyle { None, Solid, Dashed, Dotted }

#[derive(Clone, Copy, PartialEq)]
pub enum WhiteSpace { Normal, Pre, Nowrap, PreWrap }

#[derive(Clone, Copy, PartialEq)]
pub enum ListStyle { None, Disc, Circle, Square, Decimal }

#[derive(Clone, Copy, PartialEq)]
pub enum CursorType { Default, Pointer, Text, NotAllowed }

/// Modeled by the cascade; flex distribution isn't implemented in the line
/// renderer yet, so the payloads go unread until a flex layout exists.
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum FlexBasis { Auto, Content, Length(f32), Percentage(f32) }

#[derive(Clone, Copy, Default)]
pub struct Sides<T: Copy> {
    pub top: T, pub right: T, pub bottom: T, pub left: T,
}

impl<T: Copy> Sides<T> {
    pub fn all(v: T) -> Self { Sides { top: v, right: v, bottom: v, left: v } }
}

/// Some box-model / flex / positioning fields are modeled (and populated by
/// the cascade) but not yet consumed by the line renderer — flex distribution,
/// `float`, `overflow` scrolling, `z-index`, and per-axis alignment. Keep them
/// so future layout work can read them rather than churning the API surface.
#[allow(dead_code)]
#[derive(Clone)]
pub struct ComputedStyle {
    pub display: DisplayType,
    pub position: PositionType,
    pub float: FloatType,
    pub clear: bool,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
    pub min_height: Option<f32>,
    pub max_height: Option<f32>,
    pub margin: Sides<f32>,
    pub padding: Sides<f32>,
    pub border_width: Sides<f32>,
    /// `None` = no `border-color` declared. CSS falls back to `currentColor`
    /// (the text color) in that case; the renderer uses that or the palette.
    pub border_color: Option<u32>,
    pub border_style: BorderStyle,
    pub border_radius: f32,
    /// `top`/`right`/`bottom`/`left` offsets for `position: relative` (and,
    /// later, absolute/fixed) positioning. `None` = `auto`.
    pub top: Option<f32>,
    pub right: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    pub overflow: Overflow,
    pub visibility: bool,
    pub color: u32,
    pub background_color: Option<u32>,
    pub font_size: f32,
    pub font_weight: u32,
    pub line_height: f32,
    pub text_align: TextAlign,
    pub text_decoration: u8,
    pub white_space: WhiteSpace,
    pub vertical_align: f32,
    pub letter_spacing: f32,
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    pub align_self: AlignItems,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: FlexBasis,
    pub gap: f32,
    pub z_index: i32,
    pub opacity: f32,
    pub list_style: ListStyle,
    pub cursor: CursorType,
}

impl Default for ComputedStyle {
    fn default() -> Self {
        ComputedStyle {
            display: DisplayType::Block,
            position: PositionType::Static,
            float: FloatType::None,
            clear: false,
            width: None, height: None,
            min_width: None, max_width: None, min_height: None, max_height: None,
            margin: Sides::all(0.0),
            padding: Sides::all(0.0),
            border_width: Sides::all(0.0),
            border_color: None, border_style: BorderStyle::None, border_radius: 0.0,
            top: None, right: None, bottom: None, left: None,
            overflow: Overflow::Visible, visibility: true,
            color: 0, background_color: None,
            font_size: 16.0, font_weight: 400, line_height: 1.2,
            text_align: TextAlign::Left, text_decoration: 0,
            white_space: WhiteSpace::Normal, vertical_align: 0.0, letter_spacing: 0.0,
            flex_direction: FlexDirection::Row, flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch, align_self: AlignItems::Stretch,
            flex_grow: 0.0, flex_shrink: 1.0, flex_basis: FlexBasis::Auto,
            gap: 0.0, z_index: 0, opacity: 1.0,
            list_style: ListStyle::Disc, cursor: CursorType::Default,
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Tokenizer
// ═══════════════════════════════════════════════════════════════════════════════

// Legacy tokenizer retained for future CSS work (nested selectors, `@media`
// query values, …) — the current parser scans raw bytes directly.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f32),
    Dimension(f32, String),
    Percentage(f32),
    Hash(String),
    String(String),
    Colon, Semicolon, Comma, Dot,
    HashSig, Greater, Plus, Tilde, Star,
    OpenParen, CloseParen, OpenBrace, CloseBrace,
    OpenBracket, CloseBracket,
    AtRule(String),
    Important,
    EOF,
}

struct Tokenizer<'a> {
    src: &'a [u8],
    pos: usize,
}

#[allow(dead_code)] // legacy tokenizer, see `Token`
impl<'a> Tokenizer<'a> {
    fn new(src: &'a [u8]) -> Self { Tokenizer { src, pos: 0 } }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn skip_comment(&mut self) -> bool {
        if self.pos + 1 < self.src.len() && self.src[self.pos] == b'/' && self.src[self.pos + 1] == b'*' {
            self.pos += 2;
            while self.pos + 1 < self.src.len() {
                if self.src[self.pos] == b'*' && self.src[self.pos + 1] == b'/' {
                    self.pos += 2;
                    return true;
                }
                self.pos += 1;
            }
            self.pos = self.src.len();
            return true;
        }
        false
    }

    fn next_token(&mut self) -> Token {
        loop {
            self.skip_ws();
            if self.pos >= self.src.len() { return Token::EOF; }
            if !self.skip_comment() { break; }
        }
        let b = self.src[self.pos];
        self.pos += 1;
        match b {
            b'{' => Token::OpenBrace,
            b'}' => Token::CloseBrace,
            b'(' => Token::OpenParen,
            b')' => Token::CloseParen,
            b'[' => Token::OpenBracket,
            b']' => Token::CloseBracket,
            b':' => Token::Colon,
            b';' => Token::Semicolon,
            b',' => Token::Comma,
            b'.' => Token::Dot,
            b'>' => Token::Greater,
            b'+' => Token::Plus,
            b'~' => Token::Tilde,
            b'*' => Token::Star,
            b'#' => {
                if self.pos < self.src.len() && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_') {
                    let start = self.pos;
                    while self.pos < self.src.len() && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_' || self.src[self.pos] == b'-') {
                        self.pos += 1;
                    }
                    Token::Hash(alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
                } else {
                    Token::HashSig
                }
            }
            b'@' => {
                let start = self.pos;
                while self.pos < self.src.len() && (self.src[self.pos].is_ascii_alphabetic() || self.src[self.pos] == b'-') {
                    self.pos += 1;
                }
                Token::AtRule(alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
            }
            b'0'..=b'9' => self.read_number(b),
            b'-' => {
                if self.pos < self.src.len() && self.src[self.pos] == b'-' {
                    let start = self.pos - 1;
                    self.pos += 1;
                    while self.pos < self.src.len() && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_' || self.src[self.pos] == b'-') {
                        self.pos += 1;
                    }
                    Token::Ident(alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
                } else if self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
                    self.read_number(b)
                } else {
                    self.read_ident_after(b)
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = self.pos - 1;
                while self.pos < self.src.len()
                    && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_' || self.src[self.pos] == b'-')
                { self.pos += 1; }
                Token::Ident(alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
            }
            b'\'' | b'"' => {
                let q = b;
                let start = self.pos;
                while self.pos < self.src.len() && self.src[self.pos] != q {
                    if self.src[self.pos] == b'\\' { self.pos += 1; }
                    self.pos += 1;
                }
                let s = alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string();
                if self.pos < self.src.len() { self.pos += 1; }
                Token::String(s)
            }
            b'!' => {
                self.skip_ws();
                if self.pos + 8 < self.src.len() && &self.src[self.pos..self.pos + 9] == b"important" {
                    self.pos += 9;
                    Token::Important
                } else {
                    Token::Ident(alloc::string::String::from("!"))
                }
            }
            _ => Token::Ident(alloc::string::String::from_utf8_lossy(&[b]).to_string()),
        }
    }

    fn read_number(&mut self, _first: u8) -> Token {
        let start = self.pos - 1;
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() { self.pos += 1; }
        if self.pos < self.src.len() && self.src[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() { self.pos += 1; }
        }
        let num_str = core::str::from_utf8(&self.src[start..self.pos]).unwrap_or("0");
        let num = num_str.parse::<f32>().unwrap_or(0.0);
        if self.pos < self.src.len() && self.src[self.pos].is_ascii_alphabetic() {
            let ustart = self.pos;
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_alphabetic() { self.pos += 1; }
            let unit = alloc::string::String::from_utf8_lossy(&self.src[ustart..self.pos]).to_string();
            Token::Dimension(num, unit)
        } else if self.pos < self.src.len() && self.src[self.pos] == b'%' {
            self.pos += 1;
            Token::Percentage(num)
        } else {
            Token::Number(num)
        }
    }

    fn read_ident_after(&mut self, _first: u8) -> Token {
        let start = self.pos - 1;
        while self.pos < self.src.len()
            && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_' || self.src[self.pos] == b'-')
        { self.pos += 1; }
        Token::Ident(alloc::string::String::from_utf8_lossy(&self.src[start..self.pos]).to_string())
    }

    fn peek_byte(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// CSS Parser
// ═══════════════════════════════════════════════════════════════════════════════

pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let mut tok = Tokenizer::new(css.as_bytes());
    let mut rules = Vec::new();
    let mut order = 0usize;
    loop {
        tok.skip_ws();
        if tok.pos >= tok.src.len() { break; }
        if tok.src[tok.pos] == b'@' {
            let start = tok.pos;
            tok.pos += 1;
            while tok.pos < tok.src.len() && (tok.src[tok.pos].is_ascii_alphabetic() || tok.src[tok.pos] == b'-') {
                tok.pos += 1;
            }
            let rule_name = alloc::string::String::from_utf8_lossy(&tok.src[start + 1..tok.pos]).to_string();
            if rule_name == "media" || rule_name == "supports" {
                // Skip the whole condition — `(min-width: 600px) and
                // (max-width: 900px)` etc. — up to the block's `{`. Scanning
                // only the first parenthesized group stopped at the first `)`
                // and left ` and (…)` behind, which then misparsed as a
                // selector and poisoned the rest of the stylesheet.
                tok.skip_ws();
                while tok.pos < tok.src.len() && tok.src[tok.pos] != b'{' {
                    tok.pos += 1;
                }
                if tok.peek_byte() == Some(b'{') {
                    tok.pos += 1;
                    let inner = parse_block_rules(&mut tok);
                    for mut r in inner {
                        r.source_order = order;
                        order += 1;
                        rules.push(r);
                    }
                }
            } else {
                // skip unknown @-rule
                skip_at_rule(&mut tok);
            }
            continue;
        }
        if let Some(rule) = parse_rule(&mut tok, order) {
            order += 1;
            rules.push(rule);
        } else {
            // skip to next rule
            while tok.pos < tok.src.len() && tok.src[tok.pos] != b'}' {
                if tok.src[tok.pos] == b'{' {
                    skip_block(&mut tok);
                    break;
                }
                tok.pos += 1;
            }
            if tok.peek_byte() == Some(b'}') { tok.pos += 1; }
        }
    }
    Stylesheet { rules }
}

fn skip_at_rule(tok: &mut Tokenizer) {
    let mut depth = 0i32;
    while tok.pos < tok.src.len() {
        match tok.src[tok.pos] {
            b'{' => { depth += 1; if depth == 1 { tok.pos += 1; continue; } }
            b'}' => {
                depth -= 1;
                if depth <= 0 { tok.pos += 1; return; }
            }
            b';' if depth == 0 => { tok.pos += 1; return; }
            _ => {}
        }
        tok.pos += 1;
    }
}

/// Skip a `{...}` block. `tok.pos` sits *on* the opening `{` and `depth = 1`
/// already accounts for it, so the scan starts at the next byte — counting
/// the opening brace twice made the block never close, and the recovery path
/// swallowed the entire rest of the stylesheet (Google's CSS, with its many
/// `@media (a) and (b){…}` blocks, hit this constantly).
fn skip_block(tok: &mut Tokenizer) {
    let mut depth = 1i32;
    if tok.pos < tok.src.len() {
        tok.pos += 1; // past the opening '{'
    }
    while tok.pos < tok.src.len() && depth > 0 {
        match tok.src[tok.pos] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'\'' | b'"' => {
                let q = tok.src[tok.pos];
                tok.pos += 1;
                while tok.pos < tok.src.len() && tok.src[tok.pos] != q {
                    if tok.src[tok.pos] == b'\\' { tok.pos += 1; }
                    tok.pos += 1;
                }
            }
            _ => {}
        }
        tok.pos += 1;
    }
}

fn parse_block_rules(tok: &mut Tokenizer) -> Vec<Rule> {
    let mut rules = Vec::new();
    let mut order = 0;
    loop {
        tok.skip_ws();
        if tok.pos >= tok.src.len() || tok.peek_byte() == Some(b'}') {
            if tok.pos < tok.src.len() { tok.pos += 1; }
            break;
        }
        if tok.peek_byte() == Some(b'@') {
            skip_at_rule(tok);
            continue;
        }
        if let Some(rule) = parse_rule(tok, order) {
            order += 1;
            rules.push(rule);
        } else {
            while tok.pos < tok.src.len() && tok.peek_byte() != Some(b'}') {
                if tok.peek_byte() == Some(b'{') { skip_block(tok); break; }
                tok.pos += 1;
            }
            if tok.peek_byte() == Some(b'}') { tok.pos += 1; }
        }
    }
    rules
}

fn parse_rule(tok: &mut Tokenizer, source_order: usize) -> Option<Rule> {
    let selectors = parse_selector_list(tok)?;
    tok.skip_ws();
    if tok.peek_byte() != Some(b'{') { return None; }
    tok.pos += 1;
    let declarations = parse_declarations(tok);
    if tok.peek_byte() == Some(b'}') { tok.pos += 1; }
    if selectors.is_empty() { return None; }
    Some(Rule { selectors, declarations, source_order })
}

fn parse_selector_list(tok: &mut Tokenizer) -> Option<Vec<ComplexSelector>> {
    let mut selectors = Vec::new();
    loop {
        tok.skip_ws();
        if let Some(sel) = parse_complex_selector(tok) {
            selectors.push(sel);
        } else { break; }
        tok.skip_ws();
        if tok.peek_byte() == Some(b',') {
            tok.pos += 1;
        } else { break; }
    }
    if selectors.is_empty() { None } else { Some(selectors) }
}

fn is_selector_end(b: u8) -> bool {
    b == b'{' || b == b'}' || b == b','
}

fn parse_complex_selector(tok: &mut Tokenizer) -> Option<ComplexSelector> {
    let mut parts = Vec::new();
    tok.skip_ws();
    if tok.pos >= tok.src.len() { return None; }
    if is_selector_end(tok.src[tok.pos]) { return None; }
    let first = parse_compound_selector(tok)?;
    parts.push(SelectorPart { compound: first, combinator: None });
    loop {
        tok.skip_ws();
        if tok.pos >= tok.src.len() { break; }
        if is_selector_end(tok.src[tok.pos]) { break; }
        let combinator = match tok.src[tok.pos] {
            b'>' => { tok.pos += 1; Combinator::Child }
            b'+' => { tok.pos += 1; Combinator::Adjacent }
            b'~' => { tok.pos += 1; Combinator::Subsequent }
            _ => Combinator::Descendant,
        };
        tok.skip_ws();
        if tok.pos >= tok.src.len() { break; }
        if is_selector_end(tok.src[tok.pos]) { break; }
        let compound = parse_compound_selector(tok)?;
        parts.push(SelectorPart { compound, combinator: Some(combinator) });
    }
    if parts.is_empty() { None } else { Some(ComplexSelector { parts }) }
}

fn parse_compound_selector(tok: &mut Tokenizer) -> Option<CompoundSelector> {
    tok.skip_ws();
    if tok.pos >= tok.src.len() { return None; }
    let b = tok.src[tok.pos];
    if is_selector_end(b) || b == b'>' || b == b'+' || b == b'~' { return None; }
    let mut sel = CompoundSelector::default();
    match b {
        b'*' => { tok.pos += 1; }
        b'.' | b'#' | b':' | b'[' => {}
        _ if b.is_ascii_alphabetic() || b == b'_' || b == b'-' => {
            let start = tok.pos;
            while tok.pos < tok.src.len()
                && (tok.src[tok.pos].is_ascii_alphanumeric() || tok.src[tok.pos] == b'_' || tok.src[tok.pos] == b'-')
            { tok.pos += 1; }
            sel.type_name = Some(alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).to_string().to_ascii_lowercase());
        }
        _ => return None,
    }
    loop {
        tok.skip_ws();
        if tok.pos >= tok.src.len() { break; }
        match tok.src[tok.pos] {
            b'.' => {
                tok.pos += 1;
                let start = tok.pos;
                while tok.pos < tok.src.len()
                    && (tok.src[tok.pos].is_ascii_alphanumeric() || tok.src[tok.pos] == b'_' || tok.src[tok.pos] == b'-')
                { tok.pos += 1; }
                if tok.pos > start {
                    sel.classes.push(alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).to_string().to_ascii_lowercase());
                }
            }
            b'#' => {
                tok.pos += 1;
                let start = tok.pos;
                while tok.pos < tok.src.len()
                    && (tok.src[tok.pos].is_ascii_alphanumeric() || tok.src[tok.pos] == b'_' || tok.src[tok.pos] == b'-')
                { tok.pos += 1; }
                if tok.pos > start {
                    sel.id = Some(alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).to_string());
                }
            }
            b':' => {
                tok.pos += 1;
                if tok.pos < tok.src.len() && tok.src[tok.pos] == b':' {
                    tok.pos += 1;
                    let start = tok.pos;
                    while tok.pos < tok.src.len() && tok.src[tok.pos].is_ascii_alphanumeric() { tok.pos += 1; }
                    sel.pseudo_element = Some(alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).to_string().to_ascii_lowercase());
                } else {
                    let start = tok.pos;
                    while tok.pos < tok.src.len() && (tok.src[tok.pos].is_ascii_alphanumeric() || tok.src[tok.pos] == b'-') { tok.pos += 1; }
                    let name = alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).to_string().to_ascii_lowercase();
                    match name.as_str() {
                        "hover" => sel.pseudo_classes.push(PseudoClass::Hover),
                        "focus" => sel.pseudo_classes.push(PseudoClass::Focus),
                        "first-child" => sel.pseudo_classes.push(PseudoClass::FirstChild),
                        "last-child" => sel.pseudo_classes.push(PseudoClass::LastChild),
                        "enabled" => sel.pseudo_classes.push(PseudoClass::Enabled),
                        "disabled" => sel.pseudo_classes.push(PseudoClass::Disabled),
                        "checked" => sel.pseudo_classes.push(PseudoClass::Checked),
                        "link" => sel.pseudo_classes.push(PseudoClass::Link),
                        "visited" => sel.pseudo_classes.push(PseudoClass::Visited),
                        "empty" => sel.pseudo_classes.push(PseudoClass::Empty),
                        "not" => {
                            tok.skip_ws();
                            if tok.peek_byte() == Some(b'(') {
                                tok.pos += 1;
                                tok.skip_ws();
                                if let Some(inner) = parse_compound_selector(tok) {
                                    sel.negated = Some(Box::new(inner));
                                }
                                tok.skip_ws();
                                if tok.peek_byte() == Some(b')') { tok.pos += 1; }
                            }
                        }
                        "nth-child" | "nth-of-type" => {
                            let (a, bv) = parse_nth(tok);
                            if name == "nth-child" { sel.pseudo_classes.push(PseudoClass::NthChild(a, bv)); }
                            else { sel.pseudo_classes.push(PseudoClass::NthOfType(a, bv)); }
                        }
                        _ => {}
                    }
                }
            }
            b'[' => {
                tok.pos += 1;
                let mut depth = 0i32;
                while tok.pos < tok.src.len() {
                    match tok.src[tok.pos] {
                        b'[' => depth += 1,
                        b']' if depth == 0 => { tok.pos += 1; break; }
                        b']' => depth -= 1,
                        _ => {}
                    }
                    tok.pos += 1;
                }
            }
            _ => break,
        }
    }
    Some(sel)
}

fn parse_nth(tok: &mut Tokenizer) -> (i32, i32) {
    tok.skip_ws();
    if tok.peek_byte() != Some(b'(') { return (0, 0); }
    tok.pos += 1;
    tok.skip_ws();
    let start = tok.pos;
    while tok.pos < tok.src.len() && tok.src[tok.pos] != b')' { tok.pos += 1; }
    let arg = alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).trim().to_string();
    if tok.peek_byte() == Some(b')') { tok.pos += 1; }
    match arg.as_str() {
        "odd" => return (2, 1),
        "even" => return (2, 0),
        "n" => return (1, 0),
        "-n" => return (-1, 0),
        _ => {}
    }
    if let Some(pos) = arg.find('n') {
        let a_str = arg[..pos].trim();
        let b_str = arg[pos + 1..].trim();
        let a = if a_str.is_empty() || a_str == "+" { 1 }
            else if a_str == "-" { -1 }
            else { a_str.parse::<i32>().unwrap_or(1) };
        let bv = if b_str.is_empty() { 0 }
            else if b_str.starts_with('+') { b_str[1..].trim().parse::<i32>().unwrap_or(0) }
            else { b_str.parse::<i32>().unwrap_or(0) };
        (a, bv)
    } else {
        (0, arg.parse::<i32>().unwrap_or(0))
    }
}

fn parse_declarations(tok: &mut Tokenizer) -> Vec<Declaration> {
    let mut decls = Vec::new();
    loop {
        tok.skip_ws();
        if tok.pos >= tok.src.len() || tok.peek_byte() == Some(b'}') { break; }
        let start = tok.pos;
        while tok.pos < tok.src.len() && tok.src[tok.pos] != b':' && tok.src[tok.pos] != b'}' && tok.src[tok.pos] != b';' {
            tok.pos += 1;
        }
        let prop = alloc::string::String::from_utf8_lossy(&tok.src[start..tok.pos]).trim().to_string().to_ascii_lowercase();
        if prop.is_empty() || tok.peek_byte() != Some(b':') {
            while tok.pos < tok.src.len() && tok.peek_byte() != Some(b';') && tok.peek_byte() != Some(b'}') { tok.pos += 1; }
            continue;
        }
        tok.pos += 1;
        tok.skip_ws();
        let vstart = tok.pos;
        let mut depth_p = 0i32;
        while tok.pos < tok.src.len() {
            match tok.src[tok.pos] {
                b'(' => depth_p += 1,
                b')' => depth_p = depth_p.saturating_sub(1),
                b';' if depth_p == 0 => break,
                b'}' if depth_p == 0 => break,
                _ => {}
            }
            tok.pos += 1;
        }
        let val_raw = alloc::string::String::from_utf8_lossy(&tok.src[vstart..tok.pos]).trim().to_string();
        let (val, important) = {
            let lower = val_raw.to_ascii_lowercase();
            if lower.ends_with("!important") {
                (val_raw[..val_raw.len() - 10].trim().to_string(), true)
            } else {
                (val_raw, false)
            }
        };
        if !val.is_empty() && !prop.is_empty() {
            decls.push(Declaration { property: prop, value: val, important });
        }
        if tok.peek_byte() == Some(b';') { tok.pos += 1; }
    }
    decls
}

// ═══════════════════════════════════════════════════════════════════════════════
// Selector matching
// ═══════════════════════════════════════════════════════════════════════════════

/// Minimal identity of an ancestor element, enough for descendant/child
/// combinator matching (tag, id, classes). Pseudo-classes on ancestors
/// aren't tracked.
#[derive(Clone)]
pub struct AncestorInfo {
    pub tag_name: String,
    pub id: String,
    pub classes: Vec<String>,
}

pub struct ElementInfo<'a> {
    pub tag_name: &'a str,
    pub id: &'a str,
    pub classes: &'a [String],
    pub nth_child: usize,
    pub nth_of_type: usize,
    pub child_count: usize,
    pub is_focused: bool,
    /// The element's ancestors, nearest first (index 0 = parent). Used to
    /// match descendant (`A B`) and child (`A > B`) combinators properly.
    pub ancestors: &'a [AncestorInfo],
}

pub fn selector_matches(selector: &ComplexSelector, el: &ElementInfo) -> bool {
    if selector.parts.is_empty() { return false; }
    match_right_to_left(&selector.parts, selector.parts.len() - 1, el)
}

/// Match a complex selector right-to-left, walking the ancestor chain for
/// each remaining part instead of the old stub that accepted any multi-part
/// selector whose rightmost compound matched (which made menu-widget rules
/// like `.effkwc g-menu-item a` apply to every link on a page).
fn match_right_to_left(parts: &[SelectorPart], idx: usize, el: &ElementInfo) -> bool {
    let part = &parts[idx];
    if !compound_matches(&part.compound, el) { return false; }
    if idx == 0 { return true; }
    // The combinator between parts[idx-1] and parts[idx] is recorded on
    // parts[idx] (parts[0] carries `None`).
    match part.combinator {
        Some(Combinator::Descendant) => {
            // parts[idx-1] can sit at any depth above the element; try each
            // ancestor as the match point and continue left from there.
            for i in 0..el.ancestors.len() {
                if ancestor_matches(&parts[idx - 1].compound, &el.ancestors[i])
                    && match_right_to_left_from(parts, idx - 1, el, i)
                {
                    return true;
                }
            }
            false
        }
        Some(Combinator::Child) => {
            if el.ancestors.is_empty() {
                return false;
            }
            if !ancestor_matches(&parts[idx - 1].compound, &el.ancestors[0]) {
                return false;
            }
            match_right_to_left_from(parts, idx - 1, el, 0)
        }
        // Adjacent/subsequent sibling combinators need sibling info we don't
        // track; matching conservatively false keeps `A + B` from styling
        // everything.
        _ => false,
    }
}

/// Continue right-to-left matching from a matched ancestor position: parts[0..=idx]
/// are matched against the element chain starting at ancestor index `pos` (nearest
/// first, so a deeper position means a closer ancestor).
fn match_right_to_left_from(parts: &[SelectorPart], idx: usize, el: &ElementInfo, pos: usize) -> bool {
    if idx == 0 { return true; }
    // The remaining parts match progressively farther ancestors. Map ancestor
    // index `pos + offset` (nearest-first) back to the natural chain order.
    match parts[idx].combinator {
        Some(Combinator::Descendant) => {
            // parts[idx-1] must be at some depth strictly above the ancestor
            // at `pos`, i.e. farther from the element.
            for i in (pos + 1)..el.ancestors.len() {
                if ancestor_matches(&parts[idx - 1].compound, &el.ancestors[i])
                    && match_right_to_left_from(parts, idx - 1, el, i)
                {
                    return true;
                }
            }
            false
        }
        Some(Combinator::Child) => {
            if pos + 1 >= el.ancestors.len() {
                return false;
            }
            if !ancestor_matches(&parts[idx - 1].compound, &el.ancestors[pos + 1]) {
                return false;
            }
            match_right_to_left_from(parts, idx - 1, el, pos + 1)
        }
        _ => false,
    }
}

/// Match a compound selector against an ancestor's identity (no pseudo-classes
/// on ancestors). Shared by the element's own compound match.
fn ancestor_matches(sel: &CompoundSelector, anc: &AncestorInfo) -> bool {
    if let Some(ref negated) = sel.negated {
        if identity_matches(negated, &anc.tag_name, &anc.id, &anc.classes) { return false; }
    }
    identity_matches(sel, &anc.tag_name, &anc.id, &anc.classes)
}

/// Match tag / id / classes against a target identity.
fn identity_matches(
    sel: &CompoundSelector,
    tag_name: &str,
    target_id: &str,
    classes: &[String],
) -> bool {
    if let Some(ref type_name) = sel.type_name {
        if !type_name.eq_ignore_ascii_case(tag_name) { return false; }
    }
    if let Some(ref sel_id) = sel.id {
        if !sel_id.eq_ignore_ascii_case(target_id) { return false; }
    }
    for cls in &sel.classes {
        if !classes.iter().any(|c| c.eq_ignore_ascii_case(cls)) { return false; }
    }
    true
}

fn compound_matches(sel: &CompoundSelector, el: &ElementInfo) -> bool {
    if !identity_matches(sel, el.tag_name, el.id, el.classes) { return false; }
    for pc in &sel.pseudo_classes {
        match pc {
            PseudoClass::Hover => {}
            PseudoClass::Focus => { if !el.is_focused { return false; } }
            PseudoClass::FirstChild => { if el.nth_child != 1 { return false; } }
            PseudoClass::LastChild => {} // simplified
            PseudoClass::NthChild(a, b) => {
                if *a == 0 {
                    if el.nth_child as i32 != *b { return false; }
                } else {
                    let n = (el.nth_child as i32 - b) / a;
                    if n < 0 || a * n + b != el.nth_child as i32 { return false; }
                }
            }
            PseudoClass::NthOfType(a, b) => {
                if *a == 0 {
                    if el.nth_of_type as i32 != *b { return false; }
                } else {
                    let n = (el.nth_of_type as i32 - b) / a;
                    if n < 0 || a * n + b != el.nth_of_type as i32 { return false; }
                }
            }
            PseudoClass::Empty => { if el.child_count > 0 { return false; } }
            PseudoClass::Enabled => {}
            PseudoClass::Disabled => return false,
            PseudoClass::Checked => return false,
            // No link-visit tracking, so every link is unvisited.
            PseudoClass::Visited => return false,
            PseudoClass::Link => {}
        }
    }
    true
}

pub fn matches_any(selectors: &[ComplexSelector], el: &ElementInfo) -> bool {
    selectors.iter().any(|s| selector_matches(s, el))
}

// ═══════════════════════════════════════════════════════════════════════════════
// Specificity
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Specificity { pub a: u16, pub b: u16, pub c: u16 }

fn compound_specificity(sel: &CompoundSelector) -> (u16, u16, u16) {
    let mut a = 0u16;
    let mut b = 0u16;
    let mut c = 0u16;
    if sel.id.is_some() { a += 1; }
    b += sel.classes.len() as u16;
    b += sel.pseudo_classes.len() as u16;
    if sel.type_name.is_some() { c += 1; }
    if sel.pseudo_element.is_some() { c += 1; }
    if let Some(ref negated) = sel.negated {
        let (na, nb, nc) = compound_specificity(negated);
        a += na; b += nb; c += nc;
    }
    (a, b, c)
}

pub fn selector_specificity(sel: &ComplexSelector) -> Specificity {
    let mut total = (0u16, 0u16, 0u16);
    for part in &sel.parts {
        let (a, b, c) = compound_specificity(&part.compound);
        total.0 += a; total.1 += b; total.2 += c;
    }
    Specificity { a: total.0, b: total.1, c: total.2 }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Value parsing helpers
// ═══════════════════════════════════════════════════════════════════════════════

pub fn parse_length(value: &str) -> Option<f32> {
    let v = value.trim();
    if v == "auto" || v == "inherit" || v == "initial" || v == "unset" { return None; }
    if let Some(px) = v.strip_suffix("px") { px.trim().parse::<f32>().ok() }
    else if let Some(em) = v.strip_suffix("em") { em.trim().parse::<f32>().ok() }
    else if let Some(rem) = v.strip_suffix("rem") { rem.trim().parse::<f32>().ok() }
    else if let Some(pt) = v.strip_suffix("pt") { pt.trim().parse::<f32>().ok().map(|p| p * 1.333) }
    else if let Some(pct) = v.strip_suffix('%') { pct.trim().parse::<f32>().ok() }
    else if v == "0" || v == "0px" || v == "0em" || v == "0%" { Some(0.0) }
    else { v.parse::<f32>().ok() }
}

pub fn parse_length_auto(value: &str) -> Option<f32> {
    if value.trim() == "auto" { None } else { parse_length(value) }
}

pub fn parse_color(value: &str) -> Option<u32> {
    let v = value.trim();
    if v == "transparent" || v == "inherit" || v == "currentColor" || v == "initial" { return None; }
    if let Some(hex) = v.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
                Some(((r as u32) << 20) | ((r as u32) << 16) | ((g as u32) << 12) | ((g as u32) << 8) | ((b as u32) << 4) | b as u32)
            }
            6 => u32::from_str_radix(hex, 16).ok(),
            _ => None,
        };
    }
    if v.starts_with("rgb(") || v.starts_with("rgba(") {
        let inner = v.trim_start_matches("rgb(").trim_start_matches("rgba(").trim_end_matches(')');
        let mut parts = inner.split(',').map(|p| p.trim());
        let r = parts.next()?.parse::<u32>().ok()?;
        let g = parts.next()?.parse::<u32>().ok()?;
        let b = parts.next()?.parse::<u32>().ok()?;
        return Some(((r & 0xFF) << 16) | ((g & 0xFF) << 8) | (b & 0xFF));
    }
    named_color(v)
}

pub fn named_color(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "black" => 0x000000, "white" => 0xFFFFFF, "red" => 0xFF0000,
        "green" | "lime" => 0x00FF00, "blue" => 0x0000FF, "yellow" => 0xFFFF00,
        "orange" => 0xFFA500, "purple" | "magenta" | "fuchsia" => 0xFF00FF,
        "cyan" | "aqua" => 0x00FFFF, "gray" | "grey" => 0x808080,
        "silver" => 0xC0C0C0, "maroon" => 0x800000, "navy" => 0x000080,
        "teal" => 0x008080, "olive" => 0x808000, "pink" => 0xFFC0CB,
        "brown" => 0xA52A2A, "gold" => 0xFFD700, "indigo" => 0x4B0082,
        "coral" => 0xFF7F50, "salmon" => 0xFA8072, "crimson" => 0xDC143C,
        "darkred" => 0x8B0000, "darkblue" => 0x00008B, "darkgreen" => 0x006400,
        "darkgray" | "darkgrey" => 0xA9A9A9, "lightgray" | "lightgrey" => 0xD3D3D3,
        "lightblue" => 0xADD8E6, "lightgreen" => 0x90EE90, "skyblue" => 0x87CEEB,
        "steelblue" => 0x4682B4, "slategray" => 0x708090, "tan" => 0xD2B48C,
        "tomato" => 0xFF6347, "dodgerblue" => 0x1E90FF, "forestgreen" => 0x228B22,
        "hotpink" => 0xFF69B4, "deeppink" => 0xFF1493, "orchid" => 0xDA70D6,
        "palegreen" => 0x98FB98, "wheat" => 0xF5DEB3, "snow" => 0xFFFAFA,
        "lavender" => 0xE6E6FA, "turquoise" => 0x40E0D0, "violet" => 0xEE82EE,
        "plum" => 0xDDA0DD, "khaki" => 0xF0E68C, "chocolate" => 0xD2691E,
        "royalblue" => 0x4169E1, "seagreen" => 0x2E8B57, "firebrick" => 0xB22222,
        "orangered" => 0xFF4500, "mediumblue" => 0x0000CD, "midnightblue" => 0x191970,
        "darkorange" => 0xFF8C00, "darkorchid" => 0x9932CC, "darkviolet" => 0x9400D3,
        _ => return None,
    })
}

pub fn parse_font_weight(value: &str) -> u32 {
    match value.trim().to_ascii_lowercase().as_str() {
        "normal" => 400, "bold" | "bolder" => 700, "lighter" => 300,
        "100" => 100, "200" => 200, "300" => 300, "400" => 400,
        "500" => 500, "600" => 600, "700" => 700, "800" => 800, "900" => 900,
        _ => 400,
    }
}

pub fn parse_font_size(value: &str) -> Option<f32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "xx-small" => Some(8.0), "x-small" => Some(10.0), "small" => Some(12.0),
        "medium" => Some(16.0), "large" => Some(18.0), "x-large" => Some(24.0),
        "xx-large" => Some(32.0), "smaller" => Some(12.0), "larger" => Some(20.0),
        _ => parse_length(value),
    }
}

pub fn parse_border_shorthand(value: &str) -> (f32, BorderStyle, Option<u32>) {
    let mut width = 1.0f32;
    let mut style = BorderStyle::Solid;
    let mut color = None;
    for part in value.split_whitespace() {
        if let Some(w) = parse_length(part) { width = w; }
        else if part == "solid" { style = BorderStyle::Solid; }
        else if part == "dashed" { style = BorderStyle::Dashed; }
        else if part == "dotted" { style = BorderStyle::Dotted; }
        else if part == "none" || part == "hidden" { style = BorderStyle::None; }
        else if let Some(c) = parse_color(part) { color = Some(c); }
    }
    (width, style, color)
}

pub fn expand_shorthand_4(value: &str) -> Sides<f32> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    match parts.len() {
        1 => { let v = parse_length(parts[0]).unwrap_or(0.0); Sides::all(v) }
        2 => {
            let tb = parse_length(parts[0]).unwrap_or(0.0);
            let lr = parse_length(parts[1]).unwrap_or(0.0);
            Sides { top: tb, right: lr, bottom: tb, left: lr }
        }
        3 => {
            let t = parse_length(parts[0]).unwrap_or(0.0);
            let lr = parse_length(parts[1]).unwrap_or(0.0);
            let b = parse_length(parts[2]).unwrap_or(0.0);
            Sides { top: t, right: lr, bottom: b, left: lr }
        }
        _ => {
            let t = parse_length(parts[0]).unwrap_or(0.0);
            let r = parse_length(parts[1]).unwrap_or(0.0);
            let b = parse_length(parts[2]).unwrap_or(0.0);
            let l = parse_length(parts[3]).unwrap_or(0.0);
            Sides { top: t, right: r, bottom: b, left: l }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Cascade / style resolution
// ═══════════════════════════════════════════════════════════════════════════════

pub fn resolve_style(
    inline_decls: &[Declaration],
    matched_rules: &[(Specificity, usize, &[Declaration])],
    parent_style: &ComputedStyle,
) -> ComputedStyle {
    let mut style = ComputedStyle::default();
    inherit_from(&mut style, parent_style);
    // Collect normal vs important declarations
    let mut normal: Vec<&Declaration> = Vec::new();
    let mut important: Vec<&Declaration> = Vec::new();
    for &(_, _, decls) in matched_rules {
        for d in decls {
            if d.important { important.push(d); } else { normal.push(d); }
        }
    }
    for d in inline_decls {
        if d.important { important.push(d); } else { normal.push(d); }
    }
    for decl in normal { apply_declaration(&mut style, &decl.property, &decl.value); }
    for decl in important { apply_declaration(&mut style, &decl.property, &decl.value); }
    style
}

fn inherit_from(style: &mut ComputedStyle, parent: &ComputedStyle) {
    style.color = parent.color;
    style.font_size = parent.font_size;
    style.font_weight = parent.font_weight;
    style.line_height = parent.line_height;
    style.text_align = parent.text_align;
    style.text_decoration = parent.text_decoration;
    style.white_space = parent.white_space;
    style.letter_spacing = parent.letter_spacing;
    style.visibility = parent.visibility;
    style.cursor = parent.cursor;
    // `list-style` is inherited in CSS, so `ul { list-style: none }` reaches
    // the `<li>` items that draw the markers.
    style.list_style = parent.list_style;
}

pub fn apply_declaration(style: &mut ComputedStyle, property: &str, value: &str) {
    match property {
        "display" => style.display = parse_display(value),
        "position" => style.position = parse_position(value),
        "float" => style.float = parse_float(value),
        "clear" => style.clear = value != "none",
        "width" => style.width = parse_length_auto(value),
        "height" => style.height = parse_length_auto(value),
        "min-width" => style.min_width = parse_length(value),
        "max-width" => style.max_width = parse_length(value),
        "min-height" => style.min_height = parse_length(value),
        "max-height" => style.max_height = parse_length(value),
        "margin" => style.margin = expand_shorthand_4(value),
        "margin-top" => style.margin.top = parse_length(value).unwrap_or(0.0),
        "margin-right" => style.margin.right = parse_length(value).unwrap_or(0.0),
        "margin-bottom" => style.margin.bottom = parse_length(value).unwrap_or(0.0),
        "margin-left" => style.margin.left = parse_length(value).unwrap_or(0.0),
        "padding" => style.padding = expand_shorthand_4(value),
        "padding-top" => style.padding.top = parse_length(value).unwrap_or(0.0),
        "padding-right" => style.padding.right = parse_length(value).unwrap_or(0.0),
        "padding-bottom" => style.padding.bottom = parse_length(value).unwrap_or(0.0),
        "padding-left" => style.padding.left = parse_length(value).unwrap_or(0.0),
        "border" => {
            let (w, s, c) = parse_border_shorthand(value);
            style.border_width = Sides::all(w);
            style.border_style = s;
            if let Some(color) = c { style.border_color = Some(color); }
        }
        "border-width" => style.border_width = expand_shorthand_4(value),
        "border-color" => { if let Some(c) = parse_color(value) { style.border_color = Some(c); } }
        "border-style" => {
            style.border_style = match value.trim() {
                "solid" => BorderStyle::Solid, "dashed" => BorderStyle::Dashed,
                "dotted" => BorderStyle::Dotted, _ => BorderStyle::None,
            };
        }
        "border-top" => { let (w, s, c) = parse_border_shorthand(value); style.border_width.top = w; style.border_style = s; if let Some(color) = c { style.border_color = Some(color); } }
        "border-bottom" => { let (w, _s, c) = parse_border_shorthand(value); style.border_width.bottom = w; if let Some(color) = c { style.border_color = Some(color); } }
        "border-left" => { let (w, _s, c) = parse_border_shorthand(value); style.border_width.left = w; if let Some(color) = c { style.border_color = Some(color); } }
        "border-right" => { let (w, _s, c) = parse_border_shorthand(value); style.border_width.right = w; if let Some(color) = c { style.border_color = Some(color); } }
        "border-radius" => style.border_radius = parse_length(value).unwrap_or(0.0),
        "top" => style.top = parse_length_auto(value),
        "right" => style.right = parse_length_auto(value),
        "bottom" => style.bottom = parse_length_auto(value),
        "left" => style.left = parse_length_auto(value),
        "overflow" => style.overflow = match value.trim() { "hidden" => Overflow::Hidden, "scroll" => Overflow::Scroll, "auto" => Overflow::Auto, _ => Overflow::Visible },
        "visibility" => style.visibility = value != "hidden",
        "opacity" => style.opacity = value.parse::<f32>().unwrap_or(1.0).min(1.0).max(0.0),
        "color" => { if let Some(c) = parse_color(value) { style.color = c; } }
        "background-color" | "background" => { if let Some(c) = parse_color(value) { style.background_color = Some(c); } }
        "font-size" => { if let Some(s) = parse_font_size(value) { style.font_size = s; } }
        "font-weight" => style.font_weight = parse_font_weight(value),
        "line-height" => {
            if value == "normal" { style.line_height = 1.2; }
            else if let Some(v) = parse_length(value) { style.line_height = if v < 10.0 { v } else { v / style.font_size }; }
        }
        "text-align" => style.text_align = match value.trim() { "center" => TextAlign::Center, "right" => TextAlign::Right, "justify" => TextAlign::Justify, _ => TextAlign::Left },
        "text-decoration" => {
            style.text_decoration = 0;
            if value.contains("underline") { style.text_decoration |= 1; }
            if value.contains("overline") { style.text_decoration |= 2; }
            if value.contains("line-through") { style.text_decoration |= 4; }
        }
        "white-space" => style.white_space = match value.trim() { "pre" => WhiteSpace::Pre, "nowrap" => WhiteSpace::Nowrap, "pre-wrap" => WhiteSpace::PreWrap, _ => WhiteSpace::Normal },
        "letter-spacing" => style.letter_spacing = parse_length(value).unwrap_or(0.0),
        "vertical-align" => { style.vertical_align = match value.trim() { "top" => -1.0, "bottom" => 1.0, "middle" => 0.0, _ => parse_length(value).unwrap_or(0.0) }; }
        "flex-direction" => style.flex_direction = match value.trim() { "row-reverse" => FlexDirection::RowReverse, "column" => FlexDirection::Column, "column-reverse" => FlexDirection::ColumnReverse, _ => FlexDirection::Row },
        "flex-wrap" => style.flex_wrap = match value.trim() { "wrap" => FlexWrap::Wrap, _ => FlexWrap::NoWrap },
        "justify-content" => style.justify_content = match value.trim() { "flex-end" => JustifyContent::FlexEnd, "center" => JustifyContent::Center, "space-between" => JustifyContent::SpaceBetween, "space-around" => JustifyContent::SpaceAround, "space-evenly" => JustifyContent::SpaceEvenly, _ => JustifyContent::FlexStart },
        "align-items" => style.align_items = match value.trim() { "flex-start" => AlignItems::FlexStart, "flex-end" => AlignItems::FlexEnd, "center" => AlignItems::Center, "baseline" => AlignItems::Baseline, _ => AlignItems::Stretch },
        "align-self" => style.align_self = match value.trim() { "flex-start" => AlignItems::FlexStart, "flex-end" => AlignItems::FlexEnd, "center" => AlignItems::Center, "baseline" => AlignItems::Baseline, _ => AlignItems::Stretch },
        "flex-grow" => style.flex_grow = value.parse::<f32>().unwrap_or(0.0),
        "flex-shrink" => style.flex_shrink = value.parse::<f32>().unwrap_or(1.0),
        "flex-basis" => {
            style.flex_basis = if value == "auto" { FlexBasis::Auto }
            else if value == "content" { FlexBasis::Content }
            else if let Some(p) = value.trim().strip_suffix('%') { FlexBasis::Percentage(p.parse().unwrap_or(0.0)) }
            else { FlexBasis::Length(parse_length(value).unwrap_or(0.0)) };
        }
        "flex" => {
            let parts: Vec<&str> = value.split_whitespace().collect();
            if let Some(first) = parts.first() {
                if *first == "none" { style.flex_grow = 0.0; style.flex_shrink = 0.0; style.flex_basis = FlexBasis::Length(0.0); }
                else if *first == "auto" { style.flex_grow = 1.0; style.flex_shrink = 1.0; style.flex_basis = FlexBasis::Auto; }
                else if let Ok(g) = first.parse::<f32>() {
                    style.flex_grow = g;
                    style.flex_shrink = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(1.0);
                    style.flex_basis = if let Some(third) = parts.get(2) {
                        if *third == "auto" { FlexBasis::Auto }
                        else if let Some(p) = third.strip_suffix('%') { FlexBasis::Percentage(p.parse().unwrap_or(0.0)) }
                        else { FlexBasis::Length(parse_length(third).unwrap_or(0.0)) }
                    } else { FlexBasis::Length(0.0) };
                }
            }
        }
        "gap" => style.gap = parse_length(value).unwrap_or(0.0),
        "z-index" => style.z_index = value.parse::<i32>().unwrap_or(0),
        "list-style" | "list-style-type" => { style.list_style = match value.trim() { "disc" => ListStyle::Disc, "circle" => ListStyle::Circle, "square" => ListStyle::Square, "decimal" => ListStyle::Decimal, "none" => ListStyle::None, _ => ListStyle::Disc }; }
        "cursor" => style.cursor = match value.trim() { "pointer" => CursorType::Pointer, "text" => CursorType::Text, "not-allowed" => CursorType::NotAllowed, _ => CursorType::Default },
        _ => {}
    }
}

fn parse_display(value: &str) -> DisplayType {
    match value.trim().to_ascii_lowercase().as_str() {
        "block" => DisplayType::Block, "inline" => DisplayType::Inline,
        "inline-block" => DisplayType::InlineBlock, "flex" => DisplayType::Flex,
        "inline-flex" => DisplayType::InlineFlex, "grid" => DisplayType::Grid,
        "inline-grid" => DisplayType::InlineGrid,
        "list-item" => DisplayType::ListItem, "table" => DisplayType::Table,
        "table-row" => DisplayType::TableRow, "table-cell" => DisplayType::TableCell,
        "none" => DisplayType::None, _ => DisplayType::Block,
    }
}

fn parse_position(value: &str) -> PositionType {
    match value.trim() { "relative" => PositionType::Relative, "absolute" => PositionType::Absolute, "fixed" => PositionType::Fixed, _ => PositionType::Static }
}

fn parse_float(value: &str) -> FloatType {
    match value.trim() { "left" => FloatType::Left, "right" => FloatType::Right, _ => FloatType::None }
}

pub fn inline_display_for_tag(tag: &str) -> DisplayType {
    match tag {
        "span" | "a" | "strong" | "b" | "em" | "i" | "u" | "small" | "sub"
        | "sup" | "code" | "abbr" | "cite" | "q" | "mark" | "time" => DisplayType::Inline,
        "input" | "button" | "textarea" | "select" | "img" => DisplayType::InlineBlock,
        _ => DisplayType::Block,
    }
}

pub fn parse_classes(class_attr: &str) -> Vec<String> {
    class_attr.split_whitespace().map(|s| s.to_ascii_lowercase()).filter(|s| !s.is_empty()).collect()
}
