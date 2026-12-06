//! Minimal HTML subset engine: tokenizer → tree → layout.
//!
//! This is deliberately *not* a full HTML/CSS engine — it renders a practical
//! subset into a caller-provided pixel buffer using the UI font:
//!
//! - Block: `<h1>`–`<h6>`, `<p>`, `<div>`, `<ul>`, `<ol>`, `<li>`, `<hr>`, `<br>`, `<form>`
//! - Inline: `<strong>`/`<b>`, `<em>`/`<i>`, `<u>`, `<a href>`, `<span>`
//! - Controls: `<input>` (text fields + submit buttons) and `<button>`
//! - Skipped: `<head>`, `<style>`, `<script>`, `<title>`, comments, `<!doctype>`
//!
//! Headings are "faux bold" (drawn twice with a 1px offset) in the accent
//! color, links are underlined in the link color, and text wraps at the right
//! margin. The single-size font means no true type scaling, but the visual
//! hierarchy (spacing, weight, color, rules, bullets) still reads like a page.

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use crate::css;
use crate::framebuffer;

/// Left/right page margin, in pixels.
const MARGIN: usize = 12;
/// Full DOM construction is intentionally limited. Modern sites commonly
/// deliver hundreds of kilobytes of JavaScript scaffolding; building a node
/// for every wrapper in a 16 MiB kernel heap can stall or exhaust the browser.
/// The cap sits at the HTTP layer's own response limit (see `net.rs`), so any
/// page the network stack can fetch can be DOM-rendered; pages larger than
/// the cap fall back to the raw-text renderer instead.
const MAX_DOM_HTML: usize = 256 * 1024;
/// Horizontal indent for list-item text (from the list's left edge).
const LIST_INDENT: usize = 16;

// ── DOM ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Text(String),
    Element(Element),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Element {
    pub tag: Tag,
    pub children: Vec<Node>,
    /// 0 = default, 1 = left, 2 = center, 3 = right.
    pub align: u8,
    /// Common selector metadata retained for lightweight CSS/layout rules.
    pub id: String,
    pub class_name: String,
    pub style: String,
    /// `aria-label` — the accessible name. Used as the label fallback for
    /// icon-only buttons (Google's tool chips are `<button aria-label=…>`
    /// with just an SVG + emoji inside), so they read as their name instead
    /// of the generic "Submit".
    pub aria_label: String,
    /// `aria-hidden="true"` marks purely decorative content (icons, emoji)
    /// that must be excluded from button labels and rendered text.
    pub aria_hidden: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tag {
    H1,
    H2,
    H3,
    H4,
    H5,
    H6,
    P,
    Div,
    Ul,
    Ol,
    Li,
    Br,
    Hr,
    Strong,
    B,
    Em,
    I,
    U,
    A(String),
    Span,
    Html,
    Body,
    Center,
    Footer,
    Table,
    Tr,
    Td,
    Th,
    Form(String),
    Input {
        ty: String,
        name: String,
        value: String,
        placeholder: String,
    },
    Button(String),
    TextArea {
        name: String,
        placeholder: String,
    },
    Image {
        src: String,
        alt: String,
        width: usize,
        height: usize,
    },
    /// Any tag we don't model explicitly; children are still rendered.
    Other,
}

/// Horizontal alignment carried from common HTML attributes and inline CSS.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Align {
    #[default]
    Default,
    Left,
    Center,
    Right,
}

// ── Tokenizer / parser ────────────────────────────────────────────────────────

/// Parse an HTML document into a node tree.
pub fn parse(html: &str) -> Vec<Node> {
    parse_document(html).0
}

fn parse_document(html: &str) -> (Vec<Node>, css::Stylesheet) {
    let mut p = Parser {
        src: html.as_bytes(),
        pos: 0,
        styles: Vec::new(),
    };
    let nodes = p.parse_nodes(None);
    // Merge all <style> blocks into one stylesheet
    let combined: String = p.styles.join("\n");
    (nodes, css::parse_stylesheet(&combined))
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    styles: Vec<String>,
}

impl Parser<'_> {
    /// Parse sibling nodes until `</until>` (when `Some`) or end of input.
    fn parse_nodes(&mut self, until: Option<&[u8]>) -> Vec<Node> {
        let mut nodes = Vec::new();
        while self.pos < self.src.len() {
            if self.src[self.pos] != b'<' {
                self.parse_text(&mut nodes);
                continue;
            }
            if self.src[self.pos..].starts_with(b"<!--") {
                self.skip_raw_until(b"-->");
                continue;
            }
            if self.src[self.pos..].starts_with(b"<!") {
                self.skip_raw_until(b">");
                continue;
            }
            if self.src[self.pos..].starts_with(b"</") {
                let name = self.read_tag_name(self.pos + 2);
                let end = self.skip_tag_end();
                if until.map(|expected| name.eq_ignore_ascii_case(expected)).unwrap_or(false) {
                    self.pos = end;
                    return nodes;
                }
                self.pos = end;
                continue;
            }
            if let Some(el) = self.parse_element() {
                nodes.push(el);
            }
        }
        nodes
    }

    /// Consume raw text up to the next `<`, decode entities and collapse
    /// whitespace, and append it as a text node.
    fn parse_text(&mut self, nodes: &mut Vec<Node>) {
        let start = self.pos;
        while self.pos < self.src.len() && self.src[self.pos] != b'<' {
            self.pos += 1;
        }
        // Text nodes carry the same entities as attribute values (`&amp;`,
        // `&nbsp;`, numeric refs…), so run them through `decode_entities` too.
        let text = decode_entities(&self.src[start..self.pos]);
        let text = collapse_ws(text.as_bytes());
        if !text.is_empty() {
            nodes.push(Node::Text(text));
        }
    }

    /// Parse an opening tag (`<name ...>` or `<name .../>`) and its contents.
    fn parse_element(&mut self) -> Option<Node> {
        let raw_tag_name = self.read_tag_name(self.pos + 1);
        if raw_tag_name.is_empty() {
            // A stray `<` in malformed markup or text must not make the parser
            // spin while looking for an empty tag name.
            self.pos += 1;
            return None;
        }
        let tag_name = String::from_utf8(raw_tag_name.to_vec())
            .ok()?
            .to_ascii_lowercase();
        self.pos += 1 + raw_tag_name.len();

        // Collect all attributes until `>` (or `/>`).
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        loop {
            if self.pos >= self.src.len() {
                return None;
            }
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.pos >= self.src.len() {
                return None;
            }
            if self.src[self.pos] == b'>' {
                self.pos += 1;
                break;
            }
            if self.src[self.pos] == b'/' && self.pos + 1 < self.src.len() && self.src[self.pos + 1] == b'>' {
                self.pos += 2;
                self_closing = true;
                break;
            }
            // Attribute name. Note: this must *always* advance `pos`, or the
            // loop below spins forever pushing empty attrs — which happened
            // when a `<` inside JavaScript (e.g. `a<b`) was misparsed as a tag
            // and the name scan stopped at a bare `/` or `=`.
            let an_start = self.pos;
            while self.pos < self.src.len()
                && !self.src[self.pos].is_ascii_whitespace()
                && self.src[self.pos] != b'='
                && self.src[self.pos] != b'>'
                && self.src[self.pos] != b'/'
            {
                self.pos += 1;
            }
            let attr = String::from_utf8(self.src[an_start..self.pos].to_vec())
                .ok()?
                .to_ascii_lowercase();
            while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            let mut value = String::new();
            if self.pos < self.src.len() && self.src[self.pos] == b'=' {
                self.pos += 1;
                while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
                    self.pos += 1;
                }
                if self.pos < self.src.len() && (self.src[self.pos] == b'"' || self.src[self.pos] == b'\'') {
                    let q = self.src[self.pos];
                    self.pos += 1;
                    let vs = self.pos;
                    while self.pos < self.src.len() && self.src[self.pos] != q {
                        self.pos += 1;
                    }
                    value = decode_entities(&self.src[vs..self.pos]);
                    if self.pos < self.src.len() {
                        self.pos += 1;
                    }
                } else {
                    let vs = self.pos;
                    while self.pos < self.src.len()
                        && !self.src[self.pos].is_ascii_whitespace()
                        && self.src[self.pos] != b'>'
                    {
                        self.pos += 1;
                    }
                    value = decode_entities(&self.src[vs..self.pos]);
                }
            }
            attrs.push((attr, value));
            // Guarantee forward progress: a bare `/` or `=` that the name scan
            // stopped on (division operators inside script content misparsed as
            // HTML, etc.) must not trap the loop at the same position.
            if self.pos <= an_start {
                self.pos = an_start + 1;
            }
        }

        // Pull out the handful of attributes the renderer cares about.
        let get = |attrs: &[(String, String)], name: &str| -> Option<String> {
            attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        let href = get(&attrs, "href");
        let action = get(&attrs, "action").unwrap_or_default();
        let ty = get(&attrs, "type").unwrap_or_default().to_ascii_lowercase();
        let name = get(&attrs, "name").unwrap_or_default();
        let value = get(&attrs, "value").unwrap_or_default();
        let placeholder = get(&attrs, "placeholder").unwrap_or_default();
        let style = get(&attrs, "style").unwrap_or_default();
        let align = parse_align(get(&attrs, "align").as_deref(), Some(&style));
        let id = get(&attrs, "id").unwrap_or_default();
        let class = get(&attrs, "class").unwrap_or_default();
        let src = get(&attrs, "src").unwrap_or_default();
        let alt = get(&attrs, "alt")
            .or_else(|| get(&attrs, "aria-label"))
            .unwrap_or_default();
        let width = get(&attrs, "width")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let height = get(&attrs, "height")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let aria_label = get(&attrs, "aria-label").unwrap_or_default();
        let aria_hidden = get(&attrs, "aria-hidden")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        // Elements we skip entirely, along with their raw contents. Note this
        // checks `tag_name` (from the tag itself), *not* the `name` attribute
        // above — the two used to be conflated, which meant `<script>` bodies
        // were never skipped and got parsed as HTML.
        if tag_name == "style" {
            if !self_closing {
                let body_start = self.pos;
                let body_end = find_close_tag(self.src, body_start, b"</style");
                if let Some(end) = body_end {
                    if let Ok(css) = String::from_utf8(self.src[body_start..end].to_vec()) {
                        self.styles.push(css);
                    }
                    // `self.pos` still points at the style body. Move to the
                    // closing tag before skipping its `>`; otherwise a `>`
                    // inside CSS can terminate the document early.
                    self.pos = end;
                    self.pos = self.skip_tag_end();
                } else {
                    self.pos = self.src.len();
                }
            }
            return None;
        }
        if tag_name == "head" {
            // Head content is not visible, but parsing it lets us retain
            // inline `<style>` blocks for lightweight layout rules.
            if !self_closing {
                let _ = self.parse_nodes(Some(tag_name.as_bytes()));
            }
            return None;
        }
        if matches!(tag_name.as_str(), "script" | "title" | "noscript" | "template") {
            if !self_closing {
                self.skip_close_tag(tag_name.as_bytes());
            }
            return None;
        }

        let tag = match tag_name.as_str() {
            "h1" => Tag::H1,
            "h2" => Tag::H2,
            "h3" => Tag::H3,
            "h4" => Tag::H4,
            "h5" => Tag::H5,
            "h6" => Tag::H6,
            "p" => Tag::P,
            "div" => Tag::Div,
            "ul" => Tag::Ul,
            "ol" => Tag::Ol,
            "li" => Tag::Li,
            "br" => Tag::Br,
            "hr" => Tag::Hr,
            "table" => Tag::Table,
            "tr" => Tag::Tr,
            "td" | "th" => if tag_name == "th" { Tag::Th } else { Tag::Td },
            "strong" => Tag::Strong,
            "b" => Tag::B,
            "em" => Tag::Em,
            "i" => Tag::I,
            "u" => Tag::U,
            "a" => Tag::A(href.unwrap_or_default()),
            "span" => Tag::Span,
            "html" => Tag::Html,
            "body" => Tag::Body,
            "center" => Tag::Center,
            "footer" => Tag::Footer,
            "form" => Tag::Form(action),
            "input" => Tag::Input {
                ty,
                name: name.clone(),
                value,
                placeholder,
            },
            "button" => Tag::Button(value),
            "textarea" => Tag::TextArea { name: name.clone(), placeholder },
            "img" | "svg" => {
                let is_logo = id.eq_ignore_ascii_case("logo")
                    || class.split_whitespace().any(|c| c.eq_ignore_ascii_case("logo"))
                    || alt.eq_ignore_ascii_case("google")
                    || alt.to_ascii_lowercase().contains("google logo");
                let image_src = if tag_name == "svg" && is_logo {
                    String::from("__google_logo_svg__")
                } else {
                    src
                };
                Tag::Image { src: image_src, alt, width, height }
            }
            _ if id.eq_ignore_ascii_case("fbar") || class.split_whitespace().any(|c| c.eq_ignore_ascii_case("fbar")) => Tag::Footer,
            _ => Tag::Other,
        };

        let void = matches!(tag, Tag::Br | Tag::Hr) || is_void_element(&tag_name);
        let children = if self_closing || void {
            Vec::new()
        } else {
            self.parse_nodes(Some(tag_name.as_bytes()))
        };
        Some(Node::Element(Element {
            tag,
            children,
            align,
            id,
            class_name: class,
            style,
            aria_label,
            aria_hidden,
        }))
    }

    /// Read a tag name starting at `pos`, returning the raw bytes.
    fn read_tag_name(&self, mut pos: usize) -> &[u8] {
        let start = pos;
        while pos < self.src.len()
            && (self.src[pos].is_ascii_alphanumeric() || self.src[pos] == b'-' || self.src[pos] == b':')
        {
            pos += 1;
        }
        &self.src[start..pos]
    }

    /// Advance past the rest of a tag (`...>`), returning the new position.
    fn skip_tag_end(&self) -> usize {
        self.src
            .iter()
            .enumerate()
            .skip(self.pos)
            .find(|(_, &b)| b == b'>')
            .map(|(i, _)| i + 1)
            .unwrap_or(self.src.len())
    }

    /// Advance until the literal byte sequence `needle` (inclusive), or EOF.
    fn skip_raw_until(&mut self, needle: &[u8]) {
        while self.pos < self.src.len() {
            if self.src[self.pos..].starts_with(needle) {
                self.pos += needle.len();
                return;
            }
            self.pos += 1;
        }
    }

    /// Advance until the closing tag `</name>`, skipping past its `>`.
    fn skip_close_tag(&mut self, name: &[u8]) {
        self.skip_raw_until(&format_needle(name));
    }
}

/// HTML void elements (no closing tag): their contents are always empty.
fn parse_align(attribute: Option<&str>, style: Option<&str>) -> u8 {
    let value = attribute
        .or_else(|| {
            style.and_then(|s| {
                s.split(';').find_map(|declaration| {
                    let mut parts = declaration.splitn(2, ':');
                    let property = parts.next()?.trim();
                    let value = parts.next()?.trim();
                    if property.eq_ignore_ascii_case("text-align") {
                        Some(value)
                    } else if (property.eq_ignore_ascii_case("justify-content")
                        || property.eq_ignore_ascii_case("align-items"))
                        && value.to_ascii_lowercase().contains("center")
                    {
                        Some("center")
                    } else if property.eq_ignore_ascii_case("float") && value.eq_ignore_ascii_case("right") {
                        Some("right")
                    } else if property.starts_with("margin")
                        && value.to_ascii_lowercase().contains("auto")
                    {
                        Some("center")
                    } else {
                        None
                    }
                })
            })
        })
        .unwrap_or("");
    if value.eq_ignore_ascii_case("center") || value.to_ascii_lowercase().contains("center") {
        2
    } else if value.eq_ignore_ascii_case("right") {
        3
    } else if value.eq_ignore_ascii_case("left") {
        1
    } else {
        0
    }
}

fn find_close_tag(src: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    src.get(start..)?.windows(needle.len()).position(|window| {
        window.eq_ignore_ascii_case(needle)
    }).map(|offset| start + offset)
}



fn tag_name(tag: &Tag) -> &'static str {
    match tag {
        Tag::H1 => "h1", Tag::H2 => "h2", Tag::H3 => "h3", Tag::H4 => "h4",
        Tag::H5 => "h5", Tag::H6 => "h6", Tag::P => "p", Tag::Div => "div",
        Tag::Ul => "ul", Tag::Ol => "ol", Tag::Li => "li", Tag::Br => "br",
        Tag::Hr => "hr", Tag::Strong => "strong", Tag::B => "b", Tag::Em => "em",
        Tag::I => "i", Tag::U => "u", Tag::Span => "span", Tag::Html => "html",
        Tag::Body => "body", Tag::Center => "center", Tag::Footer => "footer",
        Tag::Table => "table", Tag::Tr => "tr", Tag::Td => "td", Tag::Th => "th",
        Tag::Form(_) => "form", Tag::Input { .. } => "input", Tag::Button(_) => "button",
        Tag::TextArea { .. } => "textarea",
        Tag::A(_) => "a", Tag::Image { .. } => "img", Tag::Other => "div",
    }
}

/// Parsed inline style declarations for an element.
fn parse_inline_declarations(style_attr: &str) -> Vec<css::Declaration> {
    let mut decls = Vec::new();
    for part in style_attr.split(';') {
        let part = part.trim();
        if let Some(colon) = part.find(':') {
            let prop = part[..colon].trim().to_ascii_lowercase();
            let val = part[colon + 1..].trim().to_string();
            if !prop.is_empty() && !val.is_empty() {
                decls.push(css::Declaration { property: prop, value: val, important: false });
            }
        }
    }
    decls
}

/// Compute page-level background/foreground from body/html CSS rules.
fn page_colors_css(nodes: &[Node], stylesheet: &css::Stylesheet) -> (Option<u32>, Option<u32>) {
    let mut bg = None;
    let mut fg = None;
    // Check stylesheet rules for body/html selectors
    for rule in &stylesheet.rules {
        let is_page_rule = rule.selectors.iter().any(|s| {
            s.parts.iter().any(|p| {
                p.compound.type_name.as_deref().map_or(false, |t| t == "body" || t == "html")
            })
        });
        if !is_page_rule { continue; }
        for decl in &rule.declarations {
            if decl.property == "background-color" || decl.property == "background" {
                if let Some(c) = css::parse_color(&decl.value) { bg = Some(c); }
            }
            if decl.property == "color" {
                if let Some(c) = css::parse_color(&decl.value) { fg = Some(c); }
            }
        }
    }
    // Also check inline styles on body/html elements
    fn scan(nodes: &[Node], bg: &mut Option<u32>, fg: &mut Option<u32>) {
        for node in nodes {
            if let Node::Element(el) = node {
                if matches!(el.tag, Tag::Body | Tag::Html) {
                    for decl in parse_inline_declarations(&el.style) {
                        if decl.property == "background-color" || decl.property == "background" {
                            if let Some(c) = css::parse_color(&decl.value) { *bg = Some(c); }
                        }
                        if decl.property == "color" {
                            if let Some(c) = css::parse_color(&decl.value) { *fg = Some(c); }
                        }
                    }
                }
                scan(&el.children, bg, fg);
            }
        }
    }
    scan(nodes, &mut bg, &mut fg);
    (bg, fg)
}

/// Compute a full CSS computed style for an element by matching it against
/// the stylesheet, layering the inline `style=` attribute on top, and
/// inheriting from `parent`. This is the single style path for the renderer:
/// everything the box model / text drawing consults flows out of here.
fn compute_element_style(
    el: &Element,
    stylesheet: &css::Stylesheet,
    parent: &css::ComputedStyle,
    ancestors: &[css::AncestorInfo],
) -> css::ComputedStyle {
    let inline = parse_inline_declarations(&el.style);
    let classes = css::parse_classes(&el.class_name);
    let el_info = css::ElementInfo {
        tag_name: tag_name(&el.tag),
        id: &el.id,
        classes: &classes,
        nth_child: 0,
        nth_of_type: 0,
        child_count: el.children.len(),
        is_focused: false,
        ancestors,
    };
    let mut matched: Vec<(css::Specificity, usize, &[css::Declaration])> = Vec::new();
    // Presentational hints (`align` attribute, and the `<center>` / `<form>`
    // tags, which center by default) enter the cascade as the lowest-priority
    // "rule", so any stylesheet `text-align` still overrides them — the same
    // priority real browsers give presentational attributes.
    let mut hint_decls: Vec<css::Declaration> = Vec::new();
    let hint = match el.align {
        1 => Some("left"),
        2 => Some("center"),
        3 => Some("right"),
        _ if matches!(el.tag, Tag::Center | Tag::Form(_)) => Some("center"),
        _ => None,
    };
    if let Some(h) = hint {
        hint_decls.push(css::Declaration {
            property: "text-align".into(),
            value: h.into(),
            important: false,
        });
        matched.push((css::Specificity { a: 0, b: 0, c: 0 }, 0, &hint_decls));
    }
    for rule in &stylesheet.rules {
        if css::matches_any(&rule.selectors, &el_info) {
            let spec = rule
                .selectors
                .iter()
                .map(|s| css::selector_specificity(s))
                .max()
                .unwrap_or(css::Specificity { a: 0, b: 0, c: 0 });
            // `+ 1` keeps the attribute hint (source order 0) strictly below
            // every stylesheet rule regardless of the rule's own order.
            matched.push((spec, rule.source_order + 1, &rule.declarations));
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let display_set = matched
        .iter()
        .any(|(_, _, d)| d.iter().any(|decl| decl.property == "display"))
        || inline.iter().any(|decl| decl.property == "display");
    let mut style = css::resolve_style(&inline, &matched, parent);
    if !display_set {
        // No rule (or inline style) set `display`, so fall back to the tag's
        // default — `span`/`a`/`strong` are inline, `input`/`button`/`img`
        // inline-block, everything else block — instead of the engine's
        // blanket block default.
        style.display = css::inline_display_for_tag(tag_name(&el.tag));
    }
    style
}

fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn format_needle(name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(name.len() + 3);
    v.extend_from_slice(b"</");
    v.extend_from_slice(name);
    v.push(b'>');
    v
}

// ── Text handling ─────────────────────────────────────────────────────────────

/// Collapse any run of ASCII whitespace into a single space, preserving whether
/// whitespace appears at the start/end of the text (so inline element spacing
/// survives — `a <b>b</b>` and `a<b>b</b>` render differently).
fn collapse_ws(input: &[u8]) -> String {
    let mut out = String::new();
    let mut ws = false;
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b.is_ascii_whitespace() {
            ws = true;
            i += 1;
            continue;
        }
        if ws {
            out.push(' ');
            ws = false;
        }
        if b.is_ascii() {
            out.push(b as char);
            i += 1;
        } else if let Some((ch, len)) = next_utf8_char(&input[i..]) {
            push_ascii_fallback(&mut out, ch);
            i += len;
        } else {
            out.push('?');
            i += 1;
        }
    }
    if ws {
        out.push(' ');
    }
    out
}

/// The bundled Inter atlas is intentionally ASCII-only. Transliterate the
/// common Latin characters used by real pages instead of rendering each UTF-8
/// byte as a separate `?` glyph.
fn next_utf8_char(input: &[u8]) -> Option<(char, usize)> {
    let max = input.len().min(4);
    for len in 2..=max {
        if let Ok(text) = core::str::from_utf8(&input[..len]) {
            return text.chars().next().map(|ch| (ch, len));
        }
    }
    None
}

fn push_ascii_fallback(out: &mut String, ch: char) {
    // Typographic punctuation (smart quotes, dashes, ellipsis, …) is common
    // on real pages — Google, Wikipedia, news sites all use it constantly —
    // and none of it has a glyph in this UI font's atlas. Without these,
    // every such character fell through to the generic '?' below, littering
    // ordinary text with question marks (e.g. "you're" -> "you?re").
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '´' | '`' => {
            out.push('\'');
            return;
        }
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => {
            out.push('"');
            return;
        }
        '\u{2013}' | '\u{2014}' | '\u{2011}' | '\u{2212}' => {
            out.push('-');
            return;
        }
        '\u{2026}' => {
            out.push_str("...");
            return;
        }
        '\u{2022}' | '\u{00B7}' => {
            out.push('*');
            return;
        }
        '\u{00A0}' => {
            out.push(' ');
            return;
        }
        _ => {}
    }
    let replacement = match ch {
        'A' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => 'A',
        'a' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'C' | 'Ç' | 'Ć' | 'Č' => 'C',
        'c' | 'ç' | 'ć' | 'č' => 'c',
        'E' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ė' | 'Ę' => 'E',
        'e' | 'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' => 'e',
        'Ğ' | 'Ģ' => 'G',
        'ğ' | 'ģ' => 'g',
        'I' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ī' | 'Į' => 'I',
        'i' | 'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' => 'i',
        'N' | 'Ñ' | 'Ń' | 'Ň' => 'N',
        'n' | 'ñ' | 'ń' | 'ň' => 'n',
        'O' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' => 'O',
        'o' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => 'o',
        'U' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ū' => 'U',
        'u' | 'ù' | 'ú' | 'û' | 'ü' | 'ū' => 'u',
        'Y' | 'Ý' | 'Ÿ' => 'Y',
        'y' | 'ý' | 'ÿ' => 'y',
        'S' | 'Š' => 'S',
        's' | 'š' => 's',
        'Z' | 'Ž' => 'Z',
        'z' | 'ž' => 'z',
        'Ð' => 'D',
        'ð' => 'd',
        'Þ' => 'T',
        'þ' => 't',
        'ß' => 's',
        'Æ' => 'A',
        'æ' => 'a',
        'Œ' => 'O',
        'œ' => 'o',
        '€' => '$',
        _ if ch.is_ascii() => ch,
        _ => '?',
    };
    out.push(replacement);
}

/// Decode the handful of HTML entities that appear in real documents.
fn decode_entities(input: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'&' {
            if let Some((rep, next)) = match_entity(&input[i..]) {
                out.push_str(&rep);
                i += next;
                continue;
            }
        }
        if input[i].is_ascii() {
            out.push(input[i] as char);
            i += 1;
        } else if let Some((ch, len)) = next_utf8_char(&input[i..]) {
            push_ascii_fallback(&mut out, ch);
            i += len;
        } else {
            out.push('?');
            i += 1;
        }
    }
    out
}

fn match_entity(s: &[u8]) -> Option<(String, usize)> {
    // `s` starts at the ampersand. The old matcher compared names such as
    // `amp;` against the string `&amp;`, so every entity was left visible in
    // the page. Keep the returned length inclusive of `&` so the caller can
    // advance past the complete reference.
    if !s.starts_with(b"&") {
        return None;
    }
    const NAMED: &[(&str, &str)] = &[
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
        ("&copy;", "(c)"),
        ("&reg;", "(r)"),
        ("&bull;", "*"),
        ("&middot;", "."),
        ("&hellip;", "..."),
        ("&aacute;", "a"),
        ("&Aacute;", "A"),
        ("&agrave;", "a"),
        ("&Agrave;", "A"),
        ("&eacute;", "e"),
        ("&Eacute;", "E"),
        ("&egrave;", "e"),
        ("&Egrave;", "E"),
        ("&iacute;", "i"),
        ("&Iacute;", "I"),
        ("&oacute;", "o"),
        ("&Oacute;", "O"),
        ("&uacute;", "u"),
        ("&Uacute;", "U"),
        ("&ntilde;", "n"),
        ("&Ntilde;", "N"),
        ("&ccedil;", "c"),
        ("&Ccedil;", "C"),
    ];
    for (name, rep) in NAMED {
        if s.starts_with(name.as_bytes()) {
            return Some((String::from(*rep), name.len()));
        }
    }
    // Decimal (`&#NNN;`) and hexadecimal (`&#xNN;`) references.
    if s.starts_with(b"&#") {
        let mut j = 2;
        let hex = s.get(j) == Some(&b'x') || s.get(j) == Some(&b'X');
        if hex {
            j += 1;
        }
        let start = j;
        let mut v: u32 = 0;
        while j < s.len() && j - start < 8 {
            let digit = match s[j] {
                b'0'..=b'9' => (s[j] - b'0') as u32,
                b'a'..=b'f' if hex => (s[j] - b'a' + 10) as u32,
                b'A'..=b'F' if hex => (s[j] - b'A' + 10) as u32,
                _ => break,
            };
            v = if hex { v * 16 + digit } else { v * 10 + digit };
            j += 1;
        }
        if j > start && s.get(j) == Some(&b';') {
            if let Some(c) = char::from_u32(v) {
                // The embedded UI font covers printable ASCII only. Use the
                // same transliteration as raw UTF-8 text instead of turning
                // accented numeric references into visible question marks.
                let mut replacement = String::new();
                push_ascii_fallback(&mut replacement, c);
                return Some((replacement, j + 1));
            }
        }
    }
    None
}

// ── Layout / render ───────────────────────────────────────────────────────────

/// Colors used by the renderer, supplied by the caller so the same engine can
/// style light and dark pages.
#[derive(Clone, Copy)]
pub struct Palette {
    pub text: u32,
    pub text_dim: u32,
    pub link: u32,
    pub heading: u32,
    pub accent: u32,
    /// Fill of a text field / button.
    pub field_bg: u32,
    /// Border of a text field / button.
    pub field_border: u32,
    /// Default page background (before any page CSS). Text drawn at
    /// `opacity < 1` is blended toward whatever sits behind it — an element's
    /// own `background-color`, the enclosing block's, then this.
    pub bg: u32,
}

/// A clickable link region produced by a render, in buffer coordinates, for
/// hit-testing clicks in a browser's content area.
pub struct LinkRegion {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub href: String,
}

/// A text-field region produced by a render, for hit-testing + editing.
#[derive(Clone)]
pub struct FieldRegion {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    /// The field's `name` attribute — used to carry its typed value across
    /// re-renders and as the query-string key on submit.
    pub name: String,
    /// The enclosing form's `action` (may be relative; the browser resolves
    /// it against the page URL on submit).
    pub action: String,
}

/// A submit button region produced by a render, for hit-testing clicks.
#[derive(Clone)]
pub struct ButtonRegion {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub action: String,
}

/// Result of a render, mainly for tests/status.
#[derive(Default)]
pub struct RenderOutput {
    /// The text of each visual line, in order.
    pub lines: Vec<String>,
    /// Bottom-most pixel row touched (vertical extent used).
    pub height: usize,
    /// Clickable link regions (one per rendered link word).
    pub links: Vec<LinkRegion>,
    /// Text-field regions (clickable + editable).
    pub fields: Vec<FieldRegion>,
    /// Submit-button regions (clickable).
    pub buttons: Vec<ButtonRegion>,
}

#[derive(Clone, Copy)]
struct Style {
    bold: bool,
    underline: bool,
    color: u32,
}

impl Style {
    fn new(pal: &Palette) -> Style {
        Style {
            bold: false,
            underline: false,
            color: pal.text,
        }
    }

    /// The style currently inherited from enclosing blocks (`color`/
    /// `font-weight` set by CSS on a container flow down to its text, the
    /// way real inheritance works, instead of every block always resetting
    /// to the palette default).
    fn inherited(ctx: &Ctx) -> Style {
        Style {
            bold: ctx.text_bold,
            underline: false,
            color: ctx.text_color,
        }
    }
}

struct Ctx<'a> {
    buf: &'a mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    max_y: usize,
    needs_space: bool,
    lines: Vec<String>,
    cur_line: String,
    links: Vec<LinkRegion>,
    fields: Vec<FieldRegion>,
    buttons: Vec<ButtonRegion>,
    /// `Some(href)` while rendering inside an `<a>`, so drawn words can be
    /// recorded as clickable link regions.
    link_href: Option<String>,
    /// The enclosing `<form>`'s `action`, threaded down to inputs so fields
    /// and buttons know where a submit should go.
    form_action: Option<String>,
    /// Name of the focused text field (drawn with a caret).
    focused: Option<String>,
    /// Current typed values of the page's text fields, keyed by field name.
    values: &'a [(String, String)],
    /// Alignment inherited from the current block container.
    align: Align,
    /// Text color inherited from the current block container's CSS `color`
    /// (falls back to `pal.text` when nothing overrides it).
    text_color: u32,
    /// Bold/normal inherited from the current block container's CSS
    /// `font-weight`.
    text_bold: bool,
    /// Parsed stylesheet for this document.
    stylesheet: &'a css::Stylesheet,
    /// Default (body) computed style, used as parent for top-level elements.
    root_style: css::ComputedStyle,
    /// Left edge of the current block's content box (defaults to the page
    /// margin; block `padding-left` / `margin` inset it).
    left: usize,
    /// Right edge (exclusive) of the current block's content box, from which
    /// text wraps (`width` / `max-width` / `padding-right` clamp it).
    right: usize,
    /// Active block background: filled behind each text row so boxes with
    /// arbitrary heights get their `background-color` without a second pass.
    bg: Option<BgBox>,
    /// Default page background (page CSS `body`/`html` background, else the
    /// palette's `bg`) — the fallback blend target for `opacity`.
    page_bg: u32,
    /// Ancestor chain (nearest first) of the element currently being
    /// rendered, for descendant/child selector matching. Pushed when a block
    /// renders its children, popped afterwards.
    ancestors: Vec<css::AncestorInfo>,
    /// Inside a row flex container (`display:flex` with the default row
    /// direction): children (controls, images, text) lay out left-to-right
    /// on one line and only wrap at the right edge, instead of each child
    /// starting a new block line. `flex_row_h` tracks the tallest child so
    /// the container can advance past the whole row once it ends.
    flex_row: bool,
    flex_row_h: usize,
    pal: &'a Palette,
}

/// Render `html` into `buf` (a `width` × `height` pixel buffer, stride = width),
/// starting the page at origin `(x0, y0)` so callers can render into a sub-region
/// of a larger buffer (e.g. below a browser's toolbar).
pub fn render(
    buf: &mut [u32],
    width: usize,
    height: usize,
    x0: usize,
    y0: usize,
    html: &str,
    values: &[(String, String)],
    focused: Option<&str>,
    pal: &Palette,
) -> RenderOutput {
    let (nodes, stylesheet) = if html.len() <= MAX_DOM_HTML {
        parse_document(html)
    } else {
        (Vec::new(), css::parse_stylesheet(""))
    };
    // Compute page-level colors from body/html rules + inline styles
    let (page_bg, page_fg) = page_colors_css(&nodes, &stylesheet);
    let mut root_style = css::ComputedStyle::default();
    root_style.color = page_fg.unwrap_or(pal.text);
    if let Some(bg) = page_bg {
        root_style.background_color = Some(bg);
    }
    // Auth-style pages (a login form + password field, no navigation chrome)
    // read better centered; the heuristic seeds the root style so everything
    // inherits it, like a real page-wide `text-align`.
    if page_default_align(html) == css::TextAlign::Center {
        root_style.text_align = css::TextAlign::Center;
    }
    let mut ctx = Ctx {
        buf,
        width,
        height,
        x: x0 + MARGIN,
        y: y0 + MARGIN,
        max_y: y0 + MARGIN,
        needs_space: false,
        lines: Vec::new(),
        cur_line: String::new(),
        links: Vec::new(),
        fields: Vec::new(),
        buttons: Vec::new(),
        link_href: None,
        form_action: None,
        focused: focused.map(String::from),
        values,
        align: Align::Default,
        text_color: page_fg.unwrap_or(pal.text),
        text_bold: false,
        stylesheet: &stylesheet,
        root_style,
        left: x0 + MARGIN,
        right: width.saturating_sub(MARGIN),
        bg: None,
        page_bg: page_bg.unwrap_or(pal.bg),
        ancestors: Vec::new(),
        flex_row: false,
        flex_row_h: 0,
        pal,
    };
    if let Some(bg) = page_bg {
        fill(&mut ctx, x0, y0, width.saturating_sub(x0), height.saturating_sub(y0), bg);
    }
    let root = ctx.root_style.clone();
    render_blocks(&mut ctx, &nodes, &root);
    flush_line(&mut ctx);

    if ctx.lines.is_empty() && !html.trim().is_empty() {
        ctx.x = x0 + MARGIN;
        ctx.y = y0 + MARGIN;
        ctx.max_y = ctx.y;
        ctx.cur_line.clear();
        ctx.needs_space = false;
        render_fallback_text(&mut ctx, html);
        flush_line(&mut ctx);
    }

    RenderOutput {
        lines: ctx.lines,
        height: ctx.max_y,
        links: ctx.links,
        fields: ctx.fields,
        buttons: ctx.buttons,
    }
}

/// Find a real `<body ...>` opening tag, ignoring JavaScript strings such as
/// `"<body class=...>"` that are common in modern pages.
fn find_real_body_start(lower: &str, original: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = lower.get(from..)?.find("<body") {
        let start = from + rel;
        let after = start + 5;
        let boundary = lower.as_bytes().get(after).copied();
        if matches!(boundary, Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            let end = original.get(start..)?.find('>')?;
            return Some(start + end + 1);
        }
        from = after;
    }
    None
}

/// Render visible text directly from raw HTML when malformed/custom markup
/// defeats the normal tree parser. Scripts, styles, head, and title contents
/// are omitted so the fallback does not turn page implementation details into
/// thousands of lines of visible text.
/// Pull a `href="..."` (or `'...'`/unquoted) value out of a raw tag's
/// contents, e.g. `a href="/search?q=x" class="y"`.
fn extract_href(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let pos = lower.find("href")?;
    let after = pos + "href".len();
    // Reject a match that's actually part of a longer attribute name, e.g.
    // `data-href` or `hreflang` (checking the byte before/after `href`).
    if lower.as_bytes().get(pos.wrapping_sub(1)).is_some_and(|b| !b.is_ascii_whitespace()) {
        return None;
    }
    let rest = tag[after..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let value = if let Some(q) = rest.strip_prefix('"') {
        q.split('"').next().unwrap_or("")
    } else if let Some(q) = rest.strip_prefix('\'') {
        q.split('\'').next().unwrap_or("")
    } else {
        rest.split(|c: char| c.is_ascii_whitespace() || c == '>').next().unwrap_or("")
    };
    if value.is_empty() {
        None
    } else {
        Some(decode_entities(value.as_bytes()))
    }
}

/// Flush accumulated fallback-path text as one run, styled/linked according
/// to `ctx.link_href` at the time of the call.
fn flush_fallback_run(ctx: &mut Ctx, run: &mut Vec<u8>) {
    if run.is_empty() {
        return;
    }
    let text = collapse_ws(decode_entities(run).as_bytes());
    run.clear();
    if text.trim().is_empty() {
        return;
    }
    let style = if ctx.link_href.is_some() {
        Style { bold: false, underline: true, color: ctx.pal.link }
    } else {
        Style::new(ctx.pal)
    };
    draw_text_wrapped(ctx, &text, style);
}

fn render_fallback_text(ctx: &mut Ctx, html: &str) {
    // Modern search pages can put hundreds of kilobytes in `<head>` before
    // the visible content. Start at `<body>` when available so a truncated
    // response or an unclosed head block cannot hide the entire page.
    let lower = html.to_ascii_lowercase();
    let body_start = find_real_body_start(&lower, html);
    let bytes = body_start
        .map(|start| &html.as_bytes()[start..])
        .unwrap_or(html.as_bytes());
    let mut run = Vec::<u8>::new();
    let mut skip: u8 = 0; // 2 = script, 3 = style
    let mut i = 0;
    let mut total = 0usize;
    const MAX_FALLBACK_BYTES: usize = 64 * 1024;
    // Skipping the full DOM/CSS pipeline for a huge page must not also break
    // its links: flush the buffered text (and swap `ctx.link_href`) on every
    // `<a href>`/`</a>` boundary, so `draw_word` still records a clickable
    // region for each word the same way the normal renderer does.
    while i < bytes.len() && total < MAX_FALLBACK_BYTES {
        if bytes[i] == b'<' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'>' {
                end += 1;
            }
            let tag = core::str::from_utf8(&bytes[start..end]).unwrap_or("").trim();
            let closing = tag.starts_with('/');
            let name = tag
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '>')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if closing {
                if name == "a" && ctx.link_href.is_some() {
                    flush_fallback_run(ctx, &mut run);
                    ctx.link_href = None;
                }
                if (skip == 1 && (name == "head" || name == "title"))
                    || (skip == 2 && name == "script")
                    || (skip == 3 && name == "style")
                {
                    skip = 0;
                }
            } else if name == "head" || name == "title" {
                skip = 1;
            } else if name == "script" {
                skip = 2;
            } else if name == "style" {
                skip = 3;
            } else if skip == 0 {
                if name == "a" {
                    flush_fallback_run(ctx, &mut run);
                    ctx.link_href = extract_href(tag);
                }
                run.push(b' ');
            }
            i = end.saturating_add(1);
            continue;
        }
        if skip == 0 {
            run.push(bytes[i]);
            total += 1;
        }
        i += 1;
    }
    flush_fallback_run(ctx, &mut run);
    ctx.link_href = None;
}

fn page_default_align(html: &str) -> css::TextAlign {
    let lower = html.to_ascii_lowercase();
    let has_input = lower.contains("<input") || lower.contains("<form");
    // A real login/account page nearly always has a password field — that's
    // the strong signal. The weaker word checks alone (`login`, `sign in`)
    // match ordinary pages too: Google's homepage has a "Sign in" button and
    // `<input type="submit">` buttons, and centering on that made the whole
    // page read centered. `log in` / `create new account` never appear on a
    // search page, so they stay as secondary signals.
    let has_password = lower.contains("type=\"password\"")
        || lower.contains("type='password'")
        || lower.contains("type=password")
        || lower.contains("name=\"password\"")
        || lower.contains("name='password'");
    let auth_text = has_password
        || lower.contains("log in")
        || lower.contains("create new account");
    if has_input && auth_text {
        css::TextAlign::Center
    } else {
        css::TextAlign::Left
    }
}

// ── Layout (CSS cascade → box model → renderer state) ────────────────────────

/// An active block background: filled behind each text row drawn inside the
/// block, so `background-color` covers the block's full height without a
/// second layout pass (which this single-pass renderer can't do).
#[derive(Clone, Copy)]
struct BgBox {
    color: u32,
    /// Content-box left edge minus padding/border — the box's outer left.
    x0: usize,
    /// Content-box right edge plus padding/border — the box's outer right.
    x1: usize,
}

/// Convert a CSS pixel length to a renderer pixel offset, clamping negatives
/// (negative margins exist on real pages but have no meaning here) to 0.
fn px(v: f32) -> usize {
    if v > 0.0 {
        // `f32::round` is unavailable in this `no_std` target; adding 0.5 and
        // truncating rounds to nearest for positive values (the only ones
        // `px` is called with).
        (v + 0.5) as usize
    } else {
        0
    }
}

/// A signed CSS pixel offset (negative values allowed, unlike [`px`]), for
/// `position: relative` shifts.
fn px_signed(v: f32) -> isize {
    if v > 0.0 {
        (v + 0.5) as isize
    } else if v < 0.0 {
        -((0.5 - v) as isize)
    } else {
        0
    }
}

/// Shift the current block's content box and cursor by `(dx, dy)` signed
/// pixels (from `position: relative`), so the box paints offset from its
/// static position without reflowing siblings.
fn shift_box(ctx: &mut Ctx, left: &mut usize, right: &mut usize, dx: isize, dy: isize) {
    if dx > 0 {
        let n = dx as usize;
        *left += n;
        *right = right.saturating_add(n);
        ctx.x = ctx.x.saturating_add(n);
    } else if dx < 0 {
        let n = (-dx) as usize;
        *left = left.saturating_sub(n);
        *right = right.saturating_sub(n);
        ctx.x = ctx.x.saturating_sub(n);
    }
    if dy > 0 {
        ctx.y += dy as usize;
    } else if dy < 0 {
        ctx.y = ctx.y.saturating_sub((-dy) as usize);
    }
}

/// The color an element's text visually sits on — the blend target for
/// `opacity`. An element's own `background-color` wins (its text is drawn
/// over it), then the enclosing block's background, then the page default.
fn blend_target(ctx: &Ctx, style: &css::ComputedStyle) -> u32 {
    if let Some(bg) = style.background_color {
        bg
    } else if let Some(b) = ctx.bg {
        b.color
    } else {
        ctx.page_bg
    }
}

/// What's behind the element being drawn: the enclosing block's background
/// fill, else the page default. Controls and images blend their *own*
/// palette colors (field fills, borders, logo pixels) toward this — unlike
/// text they don't paint their CSS `background-color`, so [`blend_target`]'s
/// first choice doesn't apply to them.
fn behind_color(ctx: &Ctx) -> u32 {
    if let Some(b) = ctx.bg {
        b.color
    } else {
        ctx.page_bg
    }
}

/// Mix `fg` toward `bg` by `1 - t` (`t` = opacity in [0, 1]). The line
/// renderer has no per-pixel alpha compositing, so translucent text is
/// approximated by blending its color with what's behind it — the same
/// result alpha compositing produces over a solid background.
fn fade(fg: u32, bg: u32, t: f32) -> u32 {
    let t = if t < 0.0 { 0.0 } else if t > 1.0 { 1.0 } else { t };
    if t >= 1.0 {
        return fg;
    }
    let inv = 1.0 - t;
    let mix = |c: u32| ((c as f32) * t + (bg as f32) * inv) as u32;
    let r = mix(fg >> 16 & 0xFF);
    let g = mix(fg >> 8 & 0xFF);
    let b = mix(fg & 0xFF);
    (r << 16) | (g << 8) | b
}

/// Stroke a rectangle border from the four `border-width` sides.
fn draw_border_box(
    ctx: &mut Ctx,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    w: css::Sides<f32>,
    color: u32,
) {
    let top = px(w.top);
    let right = px(w.right);
    let bottom = px(w.bottom);
    let left = px(w.left);
    if top > 0 {
        fill(ctx, x0, y0, x1.saturating_sub(x0), top, color);
    }
    if bottom > 0 {
        fill(ctx, x0, y1.saturating_sub(bottom), x1.saturating_sub(x0), bottom, color);
    }
    if left > 0 {
        fill(ctx, x0, y0, left, y1.saturating_sub(y0), color);
    }
    if right > 0 {
        fill(ctx, x1.saturating_sub(right), y0, right, y1.saturating_sub(y0), color);
    }
}

fn render_blocks(ctx: &mut Ctx, nodes: &[Node], parent: &css::ComputedStyle) {
    if ctx.flex_row {
        render_flex_children(ctx, nodes, parent);
        return;
    }
    for node in nodes {
        match node {
            Node::Text(t) => {
                if !t.trim().is_empty() {
                    // Stray text at block level renders as a bare paragraph.
                    render_inline(ctx, &[Node::Text(t.clone())], parent, Style::inherited(ctx));
                }
            }
            Node::Element(el) => render_block(ctx, el, parent),
        }
    }
}

/// Render children of a row-flex container left-to-right on the current
/// line. Controls and images advance `ctx.x` (tracking the tallest child in
/// `ctx.flex_row_h`) instead of each starting a new block line; nested
/// container divs are transparent — their children flow inline with the row.
fn render_flex_children(ctx: &mut Ctx, nodes: &[Node], parent: &css::ComputedStyle) {
    for node in nodes {
        match node {
            Node::Text(t) => {
                if !t.trim().is_empty() {
                    draw_text_wrapped(ctx, t, Style::inherited(ctx));
                }
            }
            Node::Element(el) => {
                if matches!(el.tag, Tag::Br) {
                    newline(ctx);
                    continue;
                }
                let style = compute_element_style(el, ctx.stylesheet, parent, &ctx.ancestors);
                if style.display == css::DisplayType::None || !style.visibility {
                    continue;
                }
                ctx.ancestors.push(ancestor_info(el));
                match &el.tag {
                    Tag::Input { .. } | Tag::Button(_) | Tag::TextArea { .. } => {
                        render_control(ctx, el, &style);
                    }
                    Tag::Image { .. } => render_image(ctx, el, &style),
                    Tag::A(href) => {
                        // Inline link inside a flex row: same styling (tinted,
                        // underlined, clickable) and horizontal margins as
                        // block-level links, so `...>About</a><a>Store</a>`
                        // keeps its gap and color instead of merging.
                        ctx.x += px(style.margin.left);
                        let saved = ctx.link_href.clone();
                        ctx.link_href = Some(href.clone());
                        let base = Style::inherited(ctx);
                        render_inline(
                            ctx,
                            &el.children,
                            &style,
                            inline_style(ctx, &el.tag, &style, parent, base),
                        );
                        ctx.link_href = saved;
                        ctx.x += px(style.margin.right);
                    }
                    _ => render_flex_children(ctx, &el.children, &style),
                }
                ctx.ancestors.pop();
            }
        }
    }
}

fn render_block(ctx: &mut Ctx, el: &Element, parent: &css::ComputedStyle) {
    let style = compute_element_style(el, ctx.stylesheet, parent, &ctx.ancestors);
    if style.display == css::DisplayType::None || !style.visibility {
        return;
    }
    // Push this element as an ancestor so its children can be matched by
    // descendant/child selectors (`A B`, `A > B`).
    ctx.ancestors.push(ancestor_info(el));
    let saved_left = ctx.left;
    let saved_right = ctx.right;
    let saved_align = ctx.align;
    let saved_color = ctx.text_color;
    let saved_bold = ctx.text_bold;
    let saved_bg = ctx.bg;

    // Computed style → the renderer's inherited text state. `text-align` is
    // inherited down the cascade, so a centered container centers its text;
    // `justify-content`/`align-items: center` (flex containers) do the same
    // for the common centered-logo/centered-box case. `opacity` fades the
    // text toward what's behind it (its own background, the enclosing
    // block's, or the page).
    ctx.text_color = fade(style.color, blend_target(ctx, &style), style.opacity);
    ctx.text_bold = style.font_weight >= 600;
    ctx.align = match style.text_align {
        css::TextAlign::Center => Align::Center,
        css::TextAlign::Right => Align::Right,
        css::TextAlign::Left | css::TextAlign::Justify => {
            // Flex centering: `justify-content` acts on the main axis
            // (horizontal for row flex), `align-items` on the cross axis
            // (horizontal for column flex). Treating `align-items: center`
            // on a *row* flex as horizontal centering (Google's header is
            // `.CoM3Df{display:flex;align-items:center}` — vertical centering)
            // made whole pages read centered.
            let column = matches!(
                style.flex_direction,
                css::FlexDirection::Column | css::FlexDirection::ColumnReverse
            );
            let centers = if column {
                style.align_items == css::AlignItems::Center
            } else {
                style.justify_content == css::JustifyContent::Center
            };
            if centers {
                Align::Center
            } else {
                Align::Left
            }
        }
    };

    // Horizontal box model: padding insets the content box, `width` /
    // `max-width` clamp it, `min-width` floors it. Desktop pages routinely
    // pad containers 96px+ per side (`padding: 20px 96px`) — on our ~460px
    // window that would shrink the content box to a sliver. Real browsers
    // drop such paddings via narrow-viewport media queries we don't
    // implement, so cap each side at a third of the line so the content box
    // keeps at least a third of the width.
    let pad = style.padding;
    let bw = style.border_width;
    let line_w = ctx.right.saturating_sub(ctx.left);
    // Cap each side at a third of the line *and* at 32px: desktop pages pad
    // containers 96px+ per side (`padding: 20px 96px`), which on our ~460px
    // window would shrink the content box to a sliver. Real browsers drop
    // such paddings via narrow-viewport media queries we don't implement.
    let max_side_pad = (line_w / 3).min(32);
    let pad_left = px(pad.left).min(max_side_pad);
    let pad_right = px(pad.right).min(max_side_pad);
    let mut content_left = ctx.left + pad_left;
    let mut content_right = ctx.right.saturating_sub(pad_right);
    if let Some(w) = style.width {
        content_right = content_right.min(content_left + px(w));
    }
    if let Some(mw) = style.max_width {
        content_right = content_right.min(content_left + px(mw));
    }
    if let Some(mw) = style.min_width {
        content_right = content_right.max(content_left + px(mw));
    }
    ctx.left = content_left;
    ctx.right = content_right;

    // `position: relative` shifts the whole box (content edges, cursor, and
    // vertical position) by its `top`/`left`/`right`/`bottom` insets without
    // reflowing siblings — the same paint-only behavior real CSS gives it.
    // `top`/`left` win over `bottom`/`right` when both are set, per CSS.
    if style.position == css::PositionType::Relative {
        let dx = if let Some(l) = style.left {
            px_signed(l)
        } else if let Some(r) = style.right {
            -px_signed(r)
        } else {
            0
        };
        let dy = if let Some(t) = style.top {
            px_signed(t)
        } else if let Some(b) = style.bottom {
            -px_signed(b)
        } else {
            0
        };
        shift_box(ctx, &mut content_left, &mut content_right, dx, dy);
    }

    // Vertical box model: margins/padding push the cursor down before and
    // after the block's content. Inline-flow elements (a stray `<a>`/`<span>`
    // at block level, inline-blocks) don't take vertical margins/padding —
    // applying them made Google's header links (`.w5hRs` has `padding:5px`)
    // staircase downward, one line per link, instead of sitting on one row.
    let inline_flow = matches!(
        style.display,
        css::DisplayType::Inline | css::DisplayType::InlineBlock
    );
    if !inline_flow {
        ctx.y += px(style.margin.top) + px(pad.top);
    }
    let content_top = ctx.y;

    // Row-flex containers (`display:flex` with the default row direction, or
    // the presentational `<center>` tag) lay their children out left-to-right
    // on one line instead of as stacked blocks. The flag stays set while
    // children render; controls/images/text then advance `ctx.x` and report
    // the tallest child through `flex_row_h`, which this container commits
    // once its children are done.
    let row_flex_container = !ctx.flex_row
        && (matches!(el.tag, Tag::Center)
            || (matches!(
                style.display,
                css::DisplayType::Flex | css::DisplayType::InlineFlex
            ) && !matches!(
                style.flex_direction,
                css::FlexDirection::Column | css::FlexDirection::ColumnReverse
            )));
    let saved_flex = ctx.flex_row;
    let saved_flex_h = ctx.flex_row_h;
    if row_flex_container {
        ctx.flex_row = true;
        ctx.flex_row_h = 0;
    }

    // Background is filled per text row (in `draw_word`); borders are stroked
    // once the block's vertical extent is known, below.
    let has_border = style.border_style != css::BorderStyle::None
        && (bw.top > 0.0 || bw.right > 0.0 || bw.bottom > 0.0 || bw.left > 0.0);
    if let Some(bg) = style.background_color {
        ctx.bg = Some(BgBox {
            color: bg,
            x0: content_left.saturating_sub(pad_left + px(bw.left)),
            x1: content_right.saturating_add(pad_right + px(bw.right)),
        });
    }

    match &el.tag {
        Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6 => {
            let level = match el.tag {
                Tag::H1 => 1,
                Tag::H2 => 2,
                Tag::H3 => 3,
                _ => 4,
            };
            let top = 14 - level * 2; // h1 → 12, h2 → 10, h3 → 8, h4+ → 6
            newline(ctx);
            ctx.y += top;
            // Headings keep their accent color / faux-bold tag defaults unless
            // the page set `color` / `font-weight` on this heading itself.
            // `opacity` fades the resolved color toward the background.
            let color = fade(
                if style.color == parent.color {
                    ctx.pal.heading
                } else {
                    style.color
                },
                blend_target(ctx, &style),
                style.opacity,
            );
            let bold = if style.font_weight == parent.font_weight {
                true
            } else {
                style.font_weight >= 600
            };
            render_inline(
                ctx,
                &el.children,
                &style,
                Style {
                    bold,
                    underline: false,
                    color,
                },
            );
            newline(ctx);
            if level <= 2 {
                // A rule under the biggest headings.
                let y = ctx.y;
                fill(ctx, ctx.left, y, content_right.saturating_sub(ctx.left), 1, ctx.pal.field_border);
                ctx.y = y + 6;
            } else {
                ctx.y += 3;
            }
        }
        Tag::P => {
            newline(ctx);
            render_inline(ctx, &el.children, &style, Style::inherited(ctx));
            newline(ctx);
        }
        Tag::Div => {
            // A `div` is a block-level *container*, not a spaced paragraph:
            // real CSS gives it no vertical margin, so nested divs (which
            // real pages use liberally) must not each add a blank line — that
            // used to compound into hundreds of pixels of phantom space. Start
            // on a fresh line only if this line already has content, and let
            // children handle their own block layout.
            if ctx.x > ctx.left && !ctx.flex_row {
                newline(ctx);
            }
            render_blocks(ctx, &el.children, &style);
        }
        Tag::Footer => {
            // Google-style footers use `#fbar`/`.fbar` and are visually
            // anchored to the viewport bottom by CSS. Reproduce that one
            // common viewport behavior in the small renderer.
            newline(ctx);
            ctx.y = ctx.height.saturating_sub(framebuffer::text_height() * 2 + MARGIN);
            fill(ctx, 0, ctx.y.saturating_sub(8), ctx.width, framebuffer::text_height() * 2 + 8, ctx.pal.field_bg);
            ctx.x = ctx.left;
            render_blocks(ctx, &el.children, &style);
            newline(ctx);
        }
        Tag::Table | Tag::Tr | Tag::Td | Tag::Th => {
            // Tables are treated as block containers. This preserves the
            // content of old table-based pages without pretending to be a
            // full table layout engine.
            if matches!(el.tag, Tag::Table | Tag::Tr) {
                newline(ctx);
            }
            render_blocks(ctx, &el.children, &style);
            if matches!(el.tag, Tag::Td | Tag::Th) {
                // Preserve spacing between adjacent table cells/links.
                ctx.x += framebuffer::char_advance(b' ');
                trace_str(ctx, " ");
            }
            if matches!(el.tag, Tag::Table | Tag::Tr) {
                newline(ctx);
            }
        }
        Tag::Ul | Tag::Ol => {
            let ordered = matches!(el.tag, Tag::Ol);
            newline(ctx);
            let mut n = 0usize;
            for child in &el.children {
                if let Node::Element(li) = child {
                    if matches!(li.tag, Tag::Li) {
                        render_list_item(ctx, li, &style, ordered, n);
                        n += 1;
                    }
                }
            }
            newline(ctx);
        }
        Tag::Li => render_list_item(ctx, el, &style, false, 0),
        Tag::Form(action) => {
            // `<form>` centers by default (seeded as a presentational hint in
            // `compute_element_style`); just thread the action through.
            newline(ctx);
            let saved = ctx.form_action.clone();
            ctx.form_action = Some(action.clone());
            render_blocks(ctx, &el.children, &style);
            ctx.form_action = saved;
            newline(ctx);
        }
        Tag::Input { .. } | Tag::Button(_) | Tag::TextArea { .. } => render_control(ctx, el, &style),
        Tag::Image { .. } => render_image(ctx, el, &style),
        Tag::Br => newline(ctx),
        Tag::Hr => {
            newline(ctx);
            // `height` sets the rule's thickness (real pages do `hr { height:
            // 2px }` or a thick `border-top`); `background-color` / border
            // color tint it, falling back to the palette border.
            let h = px(style.height.unwrap_or(1.0)).max(1);
            let color = style.background_color.unwrap_or_else(|| {
                if has_border {
                    // No explicit border color → `currentColor` (the text
                    // color), like CSS.
                    style.border_color.unwrap_or(style.color)
                } else {
                    ctx.pal.field_border
                }
            });
            let y = ctx.y + framebuffer::text_height() / 2;
            fill(ctx, ctx.left, y, content_right.saturating_sub(ctx.left), h, color);
            ctx.y = y + 6 + h.saturating_sub(1);
            newline(ctx);
        }
        Tag::Html | Tag::Body | Tag::Center | Tag::Other => {
            render_blocks(ctx, &el.children, &style)
        }
        // Stray inline element at block level.
        _ => {
            let base = Style::inherited(ctx);
            // Inline elements' horizontal margins space them apart even when
            // the source has no whitespace between adjacent tags (Google's
            // header links are `...>About</a><a ...>Store</a>` with the gap
            // supplied by `margin: 0 5px`). Also record link regions: a
            // block-level `<a>` previously drew tinted, underlined text that
            // wasn't clickable.
            ctx.x += px(style.margin.left);
            let saved_link = ctx.link_href.clone();
            if let Tag::A(href) = &el.tag {
                ctx.link_href = Some(href.clone());
            }
            render_inline(
                ctx,
                &el.children,
                &style,
                inline_style(ctx, &el.tag, &style, parent, base),
            );
            ctx.link_href = saved_link;
            ctx.x += px(style.margin.right);
        }
    }

    // A row-flex container's children advance `ctx.x` (not `ctx.y`) and
    // report their height through `flex_row_h`; advance past the whole row
    // here, before the container's own bottom padding/border box.
    if ctx.flex_row {
        ctx.y += ctx.flex_row_h;
        ctx.x = ctx.left;
    }
    ctx.flex_row = saved_flex;
    ctx.flex_row_h = saved_flex_h;
    // Bottom padding/margin, then the border box once the extent is known
    // (skipped for inline-flow elements, matching the top).
    if !inline_flow {
        ctx.y += px(pad.bottom) + px(style.margin.bottom);
    }
    if has_border {
        let x0 = content_left.saturating_sub(pad_left + px(bw.left));
        let x1 = content_right.saturating_add(pad_right + px(bw.right));
        let y0 = content_top.saturating_sub(px(pad.top) + px(bw.top));
        let y1 = ctx.y.saturating_add(px(pad.bottom) + px(bw.bottom));
        // No explicit `border-color` → `currentColor` (the element's text
        // color), matching CSS.
        draw_border_box(ctx, x0, y0, x1, y1, bw, style.border_color.unwrap_or(style.color));
    }

    ctx.left = saved_left;
    ctx.right = saved_right;
    ctx.align = saved_align;
    ctx.text_color = saved_color;
    ctx.text_bold = saved_bold;
    ctx.bg = saved_bg;
    ctx.ancestors.pop();
}

/// Build the [`css::AncestorInfo`] for an element (its tag, id, classes) for
/// the selector matcher's ancestor chain.
fn ancestor_info(el: &Element) -> css::AncestorInfo {
    css::AncestorInfo {
        tag_name: tag_name(&el.tag).to_string(),
        id: el.id.clone(),
        classes: css::parse_classes(&el.class_name),
    }
}

fn render_list_item(
    ctx: &mut Ctx,
    el: &Element,
    parent: &css::ComputedStyle,
    ordered: bool,
    index: usize,
) {
    // `<ul>`/`<ol>` call this directly per `<li>` rather than through
    // `render_block`, so this `<li>`'s own `color`/`font-weight` (as opposed
    // to what it inherited from the list) has to be applied here too.
    let style = compute_element_style(el, ctx.stylesheet, parent, &ctx.ancestors);
    if style.display == css::DisplayType::None || !style.visibility {
        return;
    }
    ctx.ancestors.push(ancestor_info(el));
    let saved_color = ctx.text_color;
    let saved_bold = ctx.text_bold;
    ctx.text_color = fade(style.color, blend_target(ctx, &style), style.opacity);
    ctx.text_bold = style.font_weight >= 600;
    newline(ctx);
    let bullet_x = ctx.x;
    let line_h = framebuffer::text_height();
    if ordered {
        let label = alloc::format!("{}.", index + 1);
        framebuffer::draw_text(ctx.buf, ctx.width, bullet_x, ctx.y, &label, ctx.pal.text);
        trace_str(ctx, &label);
        trace_str(ctx, " ");
    } else if style.list_style != css::ListStyle::None {
        // A small filled square, vertically centered on the text line.
        let s = 4;
        fill(ctx, bullet_x, ctx.y + (line_h - s) / 2, s, s, ctx.pal.accent);
        trace_str(ctx, "o ");
    }
    ctx.x = bullet_x + LIST_INDENT;
    render_inline(ctx, &el.children, &style, Style::inherited(ctx));
    ctx.text_color = saved_color;
    ctx.text_bold = saved_bold;
    ctx.ancestors.pop();
}

fn render_inline(ctx: &mut Ctx, nodes: &[Node], parent: &css::ComputedStyle, base: Style) {
    for node in nodes {
        match node {
            Node::Text(t) => draw_text_wrapped(ctx, t, base),
            Node::Element(el) => {
                if matches!(el.tag, Tag::Br) {
                    newline(ctx);
                    continue;
                }
                let style = compute_element_style(el, ctx.stylesheet, parent, &ctx.ancestors);
                // The computed `display` (seeded from the tag, overridable by
                // CSS) decides how the element flows: inline stays on the
                // line, inline-block becomes a control/image, block breaks out.
                match style.display {
                    css::DisplayType::None => continue,
                    css::DisplayType::Inline => {
                        ctx.ancestors.push(ancestor_info(el));
                        let s = inline_style(ctx, &el.tag, &style, parent, base);
                        let saved = ctx.link_href.clone();
                        if let Tag::A(href) = &el.tag {
                            ctx.link_href = Some(href.clone());
                        }
                        ctx.x += px(style.margin.left);
                        render_inline(ctx, &el.children, &style, s);
                        ctx.x += px(style.margin.right);
                        ctx.link_href = saved;
                        ctx.ancestors.pop();
                    }
                    css::DisplayType::InlineBlock => {
                        ctx.ancestors.push(ancestor_info(el));
                        ctx.x += px(style.margin.left);
                        if matches!(el.tag, Tag::Input { .. } | Tag::Button(_) | Tag::TextArea { .. }) {
                            render_control(ctx, el, &style);
                        } else if matches!(el.tag, Tag::Image { .. }) {
                            render_image(ctx, el, &style);
                        } else {
                            render_inline(ctx, &el.children, &style, Style::inherited(ctx));
                        }
                        ctx.x += px(style.margin.right);
                        ctx.ancestors.pop();
                    }
                    _ => render_block(ctx, el, &style),
                }
            }
        }
    }
}

/// A control's effective border: the four side widths in pixels (minimum
/// 1px so the control keeps a visible edge) and the border color (unfaded —
/// callers blend it against the control's fill by opacity). CSS
/// `border-width`/`border-color` (or the `border` shorthand) apply when the
/// page declared a border; otherwise the palette's 1px chrome border is
/// used. A page-declared color wins over the focus accent.
fn control_border(ctx: &Ctx, style: &css::ComputedStyle, focused: bool) -> (usize, usize, usize, usize, u32) {
    let declared = style.border_style != css::BorderStyle::None || style.border_color.is_some();
    let (wt, wb, wl, wr) = if declared {
        let bw = style.border_width;
        (px(bw.top).max(1), px(bw.bottom).max(1), px(bw.left).max(1), px(bw.right).max(1))
    } else {
        (1, 1, 1, 1)
    };
    let color = if focused && style.border_color.is_none() {
        ctx.pal.accent
    } else {
        style.border_color.unwrap_or(ctx.pal.field_border)
    };
    (wt, wb, wl, wr, color)
}

/// Dimensions shared by text fields and buttons.
const CONTROL_H: usize = 26;
/// Width of a text field (fixed — real pages use `size`/CSS, which we don't
/// model).
const FIELD_W: usize = 200;

/// Draw one `<input>` / `<button>` element.
fn render_control(ctx: &mut Ctx, el: &Element, style: &css::ComputedStyle) {
    // Every color the control paints (box, border, label) fades toward what's
    // behind it by `opacity`, the renderer's stand-in for a translucent
    // control over a solid background. A CSS `background-color` on the
    // element tints its fill (falling back to the palette field fill).
    let behind = behind_color(ctx);
    let t = style.opacity;
    match &el.tag {
        Tag::Input { ty, name, value, placeholder } => {
            match ty.as_str() {
                // Invisible; contributes nothing to layout.
                "hidden" => {}
                "submit" | "button" => {
                    let action = ctx.form_action.clone().unwrap_or_default();
                    let label = if value.is_empty() { "Submit" } else { value.as_str() };
                    draw_button(ctx, label, &action, style, behind, t);
                }
                "checkbox" | "radio" => {
                    let s = 14;
                    let x = ctx.x;
                    let y = ctx.y + 4;
                    let box_fill = fade(style.background_color.unwrap_or(ctx.pal.field_bg), behind, t);
                    let (wt, wb, wl, wr, border_color) = control_border(ctx, style, false);
                    let border = fade(border_color, box_fill, t);
                    fill(ctx, x, y, s, s, box_fill);
                    fill(ctx, x, y, s, wt, border);
                    fill(ctx, x, y + s - wb, s, wb, border);
                    fill(ctx, x, y, wl, s, border);
                    fill(ctx, x + s - wr, y, wr, s, border);
                    if ctx.flex_row {
                        ctx.x += s + 10;
                        ctx.flex_row_h = ctx.flex_row_h.max(s);
                    } else {
                        ctx.x = ctx.left;
                        ctx.y += s + 10;
                    }
                    ctx.max_y = ctx.max_y.max(ctx.y + framebuffer::text_height());
                }
                // Everything else is a text-ish field (missing `type`
                // defaults to text).
                _ => draw_text_field(ctx, name, value, placeholder, style, behind, t),
            }
        }
        Tag::TextArea { name, placeholder } => {
            draw_text_field(ctx, name, "", placeholder, style, behind, t);
        }
        Tag::Button(value) => {
            let action = ctx.form_action.clone().unwrap_or_default();
            let label = if value.is_empty() {
                // No `value` attr: fall back to the button's text children
                // (skipping `display:none`, `aria-hidden`, and icon markup),
                // then to the `aria-label` accessible name, then "Submit".
                let mut s = String::new();
                collect_text(ctx, &el.children, style, &mut s);
                let s = collapse_ws(s.as_bytes());
                if s.trim().is_empty() {
                    if !el.aria_label.is_empty() {
                        el.aria_label.clone()
                    } else {
                        "Submit".to_string()
                    }
                } else {
                    s
                }
            } else {
                value.clone()
            };
            draw_button(ctx, &label, &action, style, behind, t);
        }
        _ => {}
    }
}

/// Draw a text field (bordered box, value or placeholder text, blinking
/// caret when focused) and record it as a [`FieldRegion`]. The displayed
/// text is the caller-provided typed value when present, else the `value`
/// attribute, else the placeholder — all clipped to the field so long
/// contents never spill past the border.
fn draw_text_field(ctx: &mut Ctx, name: &str, value: &str, placeholder: &str, style: &css::ComputedStyle, behind: u32, t: f32) {
    let line_w = ctx.right.saturating_sub(ctx.left);
    let field_w = FIELD_W.min(line_w);
    let x = if ctx.flex_row {
        // Flex row: sit at the flowing position.
        ctx.x
    } else {
        match ctx.align {
            Align::Center => ctx.left + line_w.saturating_sub(field_w) / 2,
            Align::Right => ctx.left + line_w.saturating_sub(field_w),
            _ => ctx.x,
        }
    };
    // Flex rows wrap: an item that would cross the right edge moves to the
    // next line instead of running off-window (like `flex-wrap: wrap`).
    if ctx.flex_row && x > 0 && x + field_w > ctx.right {
        ctx.y += ctx.flex_row_h;
        ctx.x = ctx.left;
        ctx.flex_row_h = 0;
    }
    let x = if ctx.flex_row { ctx.x } else { x };
    let y = ctx.y;
    let focused = ctx.focused.as_deref() == Some(name);
    // A CSS `background-color` on the field tints its fill (falling back to
    // the palette fill); the border and text sit on that fill, so they blend
    // toward it (faded by the element's opacity) rather than the raw
    // background behind the control. CSS `border-width`/`border-color` (or
    // the `border` shorthand) shape the border when the page declared one.
    let box_fill = fade(style.background_color.unwrap_or(ctx.pal.field_bg), behind, t);
    let (wt, wb, wl, wr, border_color) = control_border(ctx, style, focused);
    let border = fade(border_color, box_fill, t);
    if let Some(bg) = ctx.bg {
        fill(ctx, bg.x0, y, bg.x1.saturating_sub(bg.x0), CONTROL_H, bg.color);
    }
    fill(ctx, x, y, field_w, CONTROL_H, box_fill);
    fill(ctx, x, y, field_w, wt, border);
    fill(ctx, x, y + CONTROL_H - wb, field_w, wb, border);
    fill(ctx, x, y, wl, CONTROL_H, border);
    fill(ctx, x + field_w - wr, y, wr, CONTROL_H, border);
    if focused && field_w > wl + wr + 2 {
        fill(ctx, x + wl, y + wt, field_w - wl - wr, 2, border);
        fill(ctx, x + wl, y + CONTROL_H - wb - 2, field_w - wl - wr, 2, border);
        fill(ctx, x + wl, y + wt, 2, CONTROL_H - wt - wb, border);
        fill(ctx, x + field_w - wr - 2, y + wt, 2, CONTROL_H - wt - wb, border);
    }

    let typed = ctx
        .values
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or(value);
    let empty = typed.is_empty();
    let text = if empty { placeholder } else { typed };
    let color = fade(if empty { ctx.pal.text_dim } else { ctx.pal.text }, box_fill, t);
    // 8px padding on each side; the box is FIELD_W wide.
    let text = clip_to_fit(text, field_w.saturating_sub(16));
    let ty = y + (CONTROL_H - framebuffer::text_height()) / 2;
    framebuffer::draw_text(ctx.buf, ctx.width, x + 8, ty, text, color);
    if focused {
        // The caret sits at the insertion point: after the typed text, or at
        // the start of the field when it's empty (the placeholder doesn't
        // move it). It blinks at ~2 Hz (PIT runs at 100 Hz → 25 ticks on,
        // 25 off), same rhythm as the compositor's own caret.
        let caret_x = x + 8 + if empty { 0 } else { framebuffer::text_width(text) };
        if (crate::interrupts::ticks() / 25) % 2 == 0 {
            fill(ctx, caret_x, ty, 1, framebuffer::text_height(), fade(ctx.pal.text, box_fill, t));
        }
    }

    ctx.fields.push(FieldRegion {
        x,
        y,
        w: field_w,
        h: CONTROL_H,
        name: name.to_string(),
        action: ctx.form_action.clone().unwrap_or_default(),
    });
    if ctx.flex_row {
        ctx.x += field_w + 8;
        ctx.flex_row_h = ctx.flex_row_h.max(CONTROL_H);
    } else {
        ctx.x = ctx.left;
        ctx.y += CONTROL_H + 8;
    }
    ctx.max_y = ctx.max_y.max(ctx.y + framebuffer::text_height());
}

/// Truncate `s` at the last whole character that still fits within `max_px`
/// pixels of the UI font, so long field contents stay inside their box.
fn clip_to_fit(s: &str, max_px: usize) -> &str {
    let mut w = 0usize;
    for (i, c) in s.char_indices() {
        // Only printable ASCII has real glyphs; anything else renders as '?'.
        let b = if (0x20..=0x7E).contains(&(c as u8)) { c as u8 } else { b'?' };
        let a = framebuffer::char_advance(b);
        if w + a > max_px {
            return &s[..i];
        }
        w += a;
    }
    s
}

/// Draw a submit button (bordered box with a centered label) and record it
/// as a [`ButtonRegion`].
/// Collect the visible text of `nodes` into `out`, for building button
/// labels. Skips subtrees the page hides (`display:none`, `visibility:
/// hidden`), `aria-hidden` decorative icons, `<svg>`/`<img>` markup, and
/// non-ASCII glyphs (emoji) that would render as a stray `?` in the ASCII
/// atlas — Google's tool chips are `<button><span aria-hidden>🍒</span>
/// Create<span style="display:none">Remove…</span></button>`, which without
/// these skips read as "?CreateRemove Create Images".
fn collect_text(ctx: &Ctx, nodes: &[Node], parent: &css::ComputedStyle, out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(text) => {
                for ch in text.chars() {
                    if ch.is_ascii() {
                        out.push(ch);
                    }
                }
            }
            Node::Element(el) => {
                if el.aria_hidden || matches!(el.tag, Tag::Image { .. }) {
                    continue;
                }
                let style = compute_element_style(el, ctx.stylesheet, parent, &ctx.ancestors);
                if style.display == css::DisplayType::None || !style.visibility {
                    continue;
                }
                collect_text(ctx, &el.children, &style, out);
            }
        }
    }
}

fn draw_button(ctx: &mut Ctx, label: &str, action: &str, style: &css::ComputedStyle, behind: u32, t: f32) {
    let line_w = ctx.right.saturating_sub(ctx.left);
    let w = (framebuffer::text_width(label) + 24).min(line_w);
    let x = if ctx.flex_row {
        // Flex row: sit at the flowing position, not centered within the line.
        ctx.x
    } else {
        match ctx.align {
            Align::Center => ctx.left + line_w.saturating_sub(w) / 2,
            Align::Right => ctx.left + line_w.saturating_sub(w),
            _ => ctx.x,
        }
    };
    // Flex rows wrap: an item that would cross the right edge moves to the
    // next line instead of running off-window (like `flex-wrap: wrap`).
    if ctx.flex_row && x > 0 && x + w > ctx.right {
        ctx.y += ctx.flex_row_h;
        ctx.x = ctx.left;
        ctx.flex_row_h = 0;
    }
    let x = if ctx.flex_row { ctx.x } else { x };
    let y = ctx.y;
    if let Some(bg) = ctx.bg {
        fill(ctx, bg.x0, y, bg.x1.saturating_sub(bg.x0), CONTROL_H, bg.color);
    }
    // A CSS `background-color` on the button tints its fill; the whole
    // control (fill, border, label) fades toward what's behind it by the
    // element's opacity, with the border/label blending against the fill.
    // CSS `border-width`/`border-color` shape the border when declared.
    let box_fill = fade(style.background_color.unwrap_or(ctx.pal.field_bg), behind, t);
    let (wt, wb, wl, wr, border_color) = control_border(ctx, style, false);
    let border = fade(border_color, box_fill, t);
    fill(ctx, x, y, w, CONTROL_H, box_fill);
    fill(ctx, x, y, w, wt, border);
    fill(ctx, x, y + CONTROL_H - wb, w, wb, border);
    fill(ctx, x, y, wl, CONTROL_H, border);
    fill(ctx, x + w - wr, y, wr, CONTROL_H, border);
    let ty = y + (CONTROL_H - framebuffer::text_height()) / 2;
    framebuffer::draw_text(ctx.buf, ctx.width, x + 12, ty, label, fade(ctx.pal.text, box_fill, t));

    ctx.buttons.push(ButtonRegion {
        x,
        y,
        w,
        h: CONTROL_H,
        action: action.to_string(),
    });
    if ctx.flex_row {
        // Row flex: the next control sits to the right; the container tracks
        // the tallest child and advances past the whole row when it ends.
        ctx.x += w + 8;
        ctx.flex_row_h = ctx.flex_row_h.max(CONTROL_H);
    } else {
        ctx.x = ctx.left;
        ctx.y += CONTROL_H + 8;
    }
    ctx.max_y = ctx.max_y.max(ctx.y + framebuffer::text_height());
}

/// The renderer's inline [`Style`] for an element, from its computed style:
/// tag defaults (`<strong>`/`<b>` bold, `<u>`/`<a>` underline, links tinted)
/// overridden by anything the cascade resolved on this element itself.
fn inline_style(
    ctx: &Ctx,
    tag: &Tag,
    style: &css::ComputedStyle,
    parent: &css::ComputedStyle,
    base: Style,
) -> Style {
    let mut s = match tag {
        Tag::Strong | Tag::B => Style {
            bold: true,
            ..base
        },
        Tag::U => Style {
            underline: true,
            ..base
        },
        Tag::A(_) => Style {
            underline: true,
            ..base
        },
        Tag::Em | Tag::I => base, // no italic face in the atlas
        _ => base,
    };
    // An explicit `font-weight`/`color`/`text-decoration` on this element
    // (detected by differing from the inherited parent value) wins over both
    // the tag defaults above and inherited ancestry.
    if style.font_weight != parent.font_weight {
        s.bold = style.font_weight >= 600;
    }
    if style.color != parent.color {
        s.color = style.color;
    }
    if style.text_decoration & 1 != 0 {
        s.underline = true;
    }
    if let Tag::A(_) = tag {
        // Links are tinted link-blue unless the page gave them their own color.
        if style.color == parent.color {
            s.color = ctx.pal.link;
        }
    }
    // `opacity` fades the element's text toward what's behind it (the
    // renderer approximates per-pixel alpha by blending the color).
    if style.opacity < 1.0 {
        s.color = fade(s.color, blend_target(ctx, style), style.opacity);
    }
    s
}

/// Draw one collapsed string's words, wrapping at the right margin.
///
/// Whitespace is significant but collapsed to single spaces by [`collapse_ws`],
/// so every gap between two words in a string is exactly one space. Leading and
/// trailing spaces are carried across node boundaries via `ctx.needs_space` so
/// `emphasis</em>.` stays "emphasis." while `a</b> b</b>` keeps its space.
fn draw_text_wrapped(ctx: &mut Ctx, s: &str, style: Style) {
    let space = framebuffer::char_advance(b' ');
    let right = ctx.right;
    let line_w = right.saturating_sub(ctx.left); // usable width of one line
    let words: Vec<&str> = s.split(' ').filter(|w| !w.is_empty()).collect();
    let mut first_word = true;
    let leading = s.starts_with(' ');
    let trailing = s.ends_with(' ');
    if words.is_empty() {
        ctx.needs_space = true; // a pure-whitespace node is just a pending space
        return;
    }
    for (i, word) in words.iter().enumerate() {
        let space_before = i > 0 || (leading || ctx.needs_space);
        let w = framebuffer::text_width(word) + style.bold as usize;
        if first_word && !space_before && ctx.x == ctx.left && ctx.align != Align::Default {
            let full_w = framebuffer::text_width(s).saturating_add(style.bold as usize * words.len());
            ctx.x = match ctx.align {
                Align::Center => ctx.left + line_w.saturating_sub(full_w) / 2,
                Align::Right => ctx.left + line_w.saturating_sub(full_w),
                _ => ctx.left,
            };
        }
        if space_before && ctx.x > ctx.left && ctx.x + space + w > right {
            newline(ctx); // the leading space is dropped at a line break
        } else if space_before && ctx.x > ctx.left {
            ctx.x += space;
            trace_str(ctx, " ");
        }
        if w > line_w {
            // A single unbroken token (URL, base64, minified payload) wider
            // than the line: hard-break it at the margin instead of letting
            // it run off the right edge as its own clipped line. Real pages
            // are full of such tokens (class names, JSON, `&nbsp;` runs), and
            // without this they render as "one word per line" noise.
            newline(ctx);
            let mut chunk = String::new();
            let mut cw = 0usize;
            for c in word.chars() {
                let a = framebuffer::char_advance(if (0x20..=0x7E).contains(&(c as u8)) {
                    c as u8
                } else {
                    b'?'
                }) + style.bold as usize;
                if !chunk.is_empty() && cw + a > line_w {
                    draw_word(ctx, &chunk, style);
                    ctx.x = ctx.left;
                    ctx.y += framebuffer::text_height();
                    ctx.max_y = ctx.max_y.max(ctx.y + framebuffer::text_height());
                    trace_str(ctx, &chunk);
                    flush_line(ctx);
                    chunk.clear();
                    cw = 0;
                }
                chunk.push(c);
                cw += a;
            }
            draw_word(ctx, &chunk, style);
            ctx.x = ctx.left + cw;
            trace_str(ctx, &chunk);
        } else {
            draw_word(ctx, word, style);
            ctx.x += w;
            trace_str(ctx, word);
        }
        first_word = false;
    }
    ctx.needs_space = trailing;
}

/// Render an image or SVG placeholder. The kernel has no external image
/// decoder, but a deterministic Google-logo fallback keeps common pages
/// recognizable and preserves the image's layout footprint. Logo pixels and
/// alt text fade toward what's behind the image by `opacity`.
fn render_image(ctx: &mut Ctx, el: &Element, style: &css::ComputedStyle) {
    let Tag::Image { src, alt, width, height } = &el.tag else {
        return;
    };
    let behind = behind_color(ctx);
    let t = style.opacity;
    let src_lower = src.to_ascii_lowercase();
    let alt_lower = alt.to_ascii_lowercase();
    let is_google_logo = src_lower.contains("google")
        || alt_lower == "google"
        || alt_lower.contains("google logo");
    let is_meta_logo = src_lower.contains("meta")
        || alt_lower.contains("meta logo")
        || alt_lower == "meta";
    if is_google_logo || is_meta_logo {
        let scale = if *width >= 250 || *height >= 80 { 5 } else { 4 };
        let logo = if is_meta_logo { "Meta" } else { "Google" };
        let logo_w = framebuffer::text_width(logo) * scale;
        let logo_h = framebuffer::text_height() * scale;
        if ctx.x != ctx.left {
            newline(ctx);
        }
        let x = match ctx.align {
            Align::Center | Align::Default => ctx.left + (ctx.right.saturating_sub(ctx.left + logo_w)) / 2,
            Align::Right => ctx.right.saturating_sub(logo_w),
            Align::Left => ctx.left,
        };
        if is_meta_logo {
            draw_scaled_text(ctx, x, ctx.y, logo, scale, fade(0x0866FF, behind, t));
        } else {
            draw_pixel_logo(ctx, x, ctx.y, scale, behind, t);
        }
        if ctx.flex_row {
            ctx.x += logo_w + 12;
            ctx.flex_row_h = ctx.flex_row_h.max(logo_h);
        } else {
            ctx.y += logo_h + 12;
            ctx.x = ctx.left;
        }
        ctx.max_y = ctx.max_y.max(ctx.y);
        ctx.needs_space = false;
        return;
    }
    if !alt.is_empty() {
        let color = fade(ctx.pal.text_dim, behind, t);
        draw_text_wrapped(ctx, alt, Style { color, ..Style::new(ctx.pal) });
    }
}

/// Draw a scaled ASCII wordmark using the public 8x8 bitmap font.
fn draw_scaled_text(ctx: &mut Ctx, x: usize, y: usize, text: &str, scale: usize, color: u32) {
    let mut ox = x;
    for &byte in text.as_bytes() {
        let glyph = framebuffer::FONT[byte as usize];
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..8 {
                if bits & (1 << col) != 0 {
                    fill(ctx, ox + col * scale, y + row * scale, scale, scale, color);
                }
            }
        }
        ox += 8 * scale;
    }
}

/// Draw a compact colored Google wordmark using the public 8x8 bitmap font.
/// Each letter's color fades toward `behind` by `opacity`.
fn draw_pixel_logo(ctx: &mut Ctx, x: usize, y: usize, scale: usize, behind: u32, opacity: f32) {
    let colors = [
        0x4285F4, // G
        0xDB4437, // o
        0xF4B400, // o
        0x4285F4, // g
        0x0F9D58, // l
        0xDB4437, // e
    ];
    for (i, (&byte, &color)) in b"Google".iter().zip(colors.iter()).enumerate() {
        let glyph = framebuffer::FONT[byte as usize];
        let ox = x + i * 8 * scale;
        let color = fade(color, behind, opacity);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..8 {
                if bits & (1 << col) != 0 {
                    fill(ctx, ox + col * scale, y + row * scale, scale, scale, color);
                }
            }
        }
    }
}

fn draw_word(ctx: &mut Ctx, word: &str, style: Style) {
    // Fill the active block background behind this text row first, so the
    // block's `background-color` shows through even behind glyphs.
    if let Some(bg) = ctx.bg {
        fill(ctx, bg.x0, ctx.y, bg.x1.saturating_sub(bg.x0), framebuffer::text_height(), bg.color);
    }
    if style.bold {
        framebuffer::draw_text(ctx.buf, ctx.width, ctx.x, ctx.y, word, style.color);
        framebuffer::draw_text(ctx.buf, ctx.width, ctx.x + 1, ctx.y, word, style.color);
    } else {
        framebuffer::draw_text(ctx.buf, ctx.width, ctx.x, ctx.y, word, style.color);
    }
    if style.underline {
        let w = framebuffer::text_width(word);
        let y = ctx.y + framebuffer::text_height() - 2;
        fill(ctx, ctx.x, y, w, 1, style.color);
    }
    // Record a clickable region while inside an <a>.
    if let Some(href) = ctx.link_href.clone() {
        ctx.links.push(LinkRegion {
            x: ctx.x,
            y: ctx.y,
            w: framebuffer::text_width(word),
            h: framebuffer::text_height(),
            href,
        });
    }
}

/// Fill a rectangle in the context's pixel buffer (clipped).
fn fill(ctx: &mut Ctx, x: usize, y: usize, w: usize, h: usize, color: u32) {
    let x1 = x.saturating_add(w).min(ctx.width);
    let y1 = y.saturating_add(h).min(ctx.height);
    for yy in y..y1 {
        for xx in x..x1 {
            let idx = yy * ctx.width + xx;
            if idx < ctx.buf.len() {
                ctx.buf[idx] = color;
            }
        }
    }
}

/// End the current visual line and move the cursor down one line. The cursor
/// returns to the current content box's left edge (`ctx.left`), which is the
/// page margin at top level and a block's padded/indented edge inside one.
fn newline(ctx: &mut Ctx) {
    flush_line(ctx);
    ctx.x = ctx.left;
    ctx.y += framebuffer::text_height();
    ctx.max_y = ctx.max_y.max(ctx.y + framebuffer::text_height());
    ctx.needs_space = false;
}

fn trace_str(ctx: &mut Ctx, s: &str) {
    ctx.cur_line.push_str(s);
}

fn flush_line(ctx: &mut Ctx) {
    if !ctx.cur_line.is_empty() {
        ctx.lines.push(core::mem::take(&mut ctx.cur_line));
    }
}

// ── Debug / test ──────────────────────────────────────────────────────────────

/// Extract the first `<title>...</title>` contents from an HTML document, if
/// any — used for browser tab titles.
pub fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_gt = html[start..].find('>')?;
    let content = &html[start + after_gt + 1..];
    let end = content.to_ascii_lowercase().find("</title")?;
    let title = collapse_ws(decode_entities(content[..end].trim().as_bytes()).as_bytes());
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// A readable, indented dump of a parsed tree (for serial debugging).
pub fn dump(nodes: &[Node], indent: usize) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(t) => {
                out.push_str(&"  ".repeat(indent));
                out.push_str("text: ");
                out.push_str(t);
                out.push('\n');
            }
            Node::Element(el) => {
                out.push_str(&"  ".repeat(indent));
                out.push_str(&alloc::format!("<{:?}>", el.tag));
                out.push('\n');
                out.push_str(&dump(&el.children, indent + 1));
            }
        }
    }
    out
}

/// Render a representative document and report the parse tree and layout.
#[allow(dead_code)] // retained as a debug utility; the browser drives rendering now
pub fn self_test() {
    let html = "\
<h1>Our OS Browser</h1>\
<p>This is a <strong>paragraph</strong> with <a href=\"https://example.com\">a link</a> and <em>emphasis</em>.</p>\
<ul><li>First item</li><li>Second item</li></ul>\
<ol><li>Step one</li><li>Step two</li></ol>\
<hr>\
<p>Wrap test: this is a long paragraph that should wrap onto multiple lines when the window is narrow enough to force line breaking.</p>";

    let nodes = parse(html);
    crate::serial_println!("[html] parse tree:");
    crate::serial_println!("{}", dump(&nodes, 0));

    let pal = Palette {
        text: 0xFFFFFF,
        text_dim: 0x999999,
        link: 0x4CC2FF,
        heading: 0x4CC2FF,
        accent: 0x4CC2FF,
        field_bg: 0x222222,
        field_border: 0x444444,
        bg: 0x000000,
    };
    let mut buf = alloc::vec![0u32; 360 * 400];
    let out = render(&mut buf, 360, 400, 0, 0, html, &[], None, &pal);
    crate::serial_println!("[html] rendered {} lines, height {}px:", out.lines.len(), out.height);
    for (i, line) in out.lines.iter().enumerate() {
        crate::serial_println!("[html]   {:2}: {}", i, line);
    }
}
