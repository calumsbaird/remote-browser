//! Page mirroring: the host sends the page's DOM and its changes, and the client
//! rebuilds it locally, so text stays sharp and scrolling is local.
//!
//! The capture script (`host/src/capture.js`) produces these types as JSON, the host
//! forwards them, and the client rebuilds the page in a sandboxed iframe that runs no
//! script and loads nothing from the network. [`clean_attr`], [`clean_tag`] and
//! [`rewrite_css`] are the client's sanitizer: page content is untrusted.
//!
//! Some things cannot be mirrored: canvas, video, embeds and frames. They arrive as
//! "holes" (the element with its size, no content) and the client falls back to
//! pixels while one is in view.
use serde::{Deserialize, Serialize};

/// The capture script's id for a node. Ids are stable for the life of a document.
pub type NodeId = u32;

/// Scroll target id for the page itself (the viewport).
pub const VIEWPORT: NodeId = 0;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ns {
    Html,
    Svg,
    MathMl,
}

impl Ns {
    pub fn uri(self) -> &'static str {
        match self {
            Ns::Html => "http://www.w3.org/1999/xhtml",
            Ns::Svg => "http://www.w3.org/2000/svg",
            Ns::MathMl => "http://www.w3.org/1998/Math/MathML",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum MNode {
    Element {
        id: NodeId,
        /// Lower case for HTML, as written for SVG and MathML.
        tag: String,
        ns: Ns,
        /// As on the page, except: URLs are absolute, `img` carries its `currentSrc`
        /// as `src`, and same-origin stylesheets arrive as `style` elements with their
        /// rules as text. Holes carry `data-rb-hole`, `data-rb-w` and `data-rb-h`.
        attrs: Vec<(String, String)>,
        children: Vec<MNode>,
        /// An open shadow root: its own id, then its children.
        shadow: Option<(NodeId, Vec<MNode>)>,
    },
    Text {
        id: NodeId,
        text: String,
    },
}

impl MNode {
    pub fn id(&self) -> NodeId {
        match self {
            MNode::Element { id, .. } | MNode::Text { id, .. } => *id,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoleKind {
    Canvas,
    Video,
    Frame,
    Embed,
}

impl HoleKind {
    /// The hole kind for an element the client cannot mirror, if it is one.
    pub fn of(tag: &str) -> Option<HoleKind> {
        Some(match tag {
            "canvas" => HoleKind::Canvas,
            "video" | "audio" => HoleKind::Video,
            "iframe" | "frame" | "portal" | "fencedframe" => HoleKind::Frame,
            "object" | "embed" => HoleKind::Embed,
            _ => return None,
        })
    }
}

/// Where a hole is, in viewport CSS pixels on the host.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Hole {
    pub id: NodeId,
    pub kind: HoleKind,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Op {
    /// Insert `node` (and its subtree) under `parent`, before `before` or at the end.
    /// `parent` may be a shadow root's id. If `node.id` is already known it moves.
    Insert { parent: NodeId, before: Option<NodeId>, node: MNode },
    Remove { id: NodeId },
    /// Set an attribute, or remove it when `value` is `None`.
    Attr { id: NodeId, name: String, value: Option<String> },
    /// New text for a text node (also a stylesheet's rules, which are one text node).
    Text { id: NodeId, text: String },
    /// A form field's live value. Password fields only ever send their length.
    Value { id: NodeId, value: String, checked: bool },
    /// Scroll position of an element, or of the page when `id` is [`VIEWPORT`].
    Scroll { id: NodeId, x: f32, y: f32 },
    /// The holes in view now. Replaces the previous list.
    Holes(Vec<Hole>),
}

/// What the capture script returns each time the host asks for news.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Batch {
    pub snapshot: Option<Snapshot>,
    #[serde(default)]
    pub ops: Vec<Op>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub url: String,
    /// The `html` element.
    pub root: MNode,
}

/// Host to client.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Mirror {
    /// A new document: throw away the old one. `doc` counts documents, so ops from
    /// an older one can be told apart and dropped.
    Snapshot { doc: u32, url: String, root: MNode },
    Ops { doc: u32, ops: Vec<Op> },
    /// A resource the page already loaded (image, font, stylesheet), as the client asked.
    Resource {
        url: String,
        mime: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// The host could not give that resource.
    Missing { url: String },
    /// This page cannot be mirrored now; show pixels.
    Stopped { reason: String },
}

/// What a sanitized attribute becomes on the client.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrAction {
    /// Set as is (possibly renamed).
    Keep(String, String),
    /// Set to a blob URL for this page resource once it has arrived.
    Resource(String, String),
    /// CSS (a `style` attribute): set after [`rewrite_css`].
    Css(String, String),
    Drop,
}

/// What the client does with an element.
#[derive(Debug, Clone, PartialEq)]
pub enum TagAction {
    Keep,
    /// Keep the element, without content or source, as a hole.
    Hole(HoleKind),
    /// A stylesheet the capture could not read (cross-origin): the client fetches
    /// it from the host and puts its rules in a `style` element.
    ExternalCss(String),
    /// Leave it and its subtree out.
    Drop,
}

/// Elements that never make it into the mirror. Scripts ran on the host; `base`,
/// `meta` and other `link`s would change how the mirror loads or navigates.
pub fn clean_tag(tag: &str, ns: Ns, attrs: &[(String, String)]) -> TagAction {
    let t = tag.to_ascii_lowercase();
    if ns == Ns::Svg && matches!(t.as_str(), "script" | "animate" | "set" | "animatemotion" | "animatetransform" | "discard" | "handler") {
        return TagAction::Drop;
    }
    if ns != Ns::Html {
        return TagAction::Keep;
    }
    if let Some(k) = HoleKind::of(&t) {
        return TagAction::Hole(k);
    }
    match t.as_str() {
        "script" | "noscript" | "base" | "meta" | "template" | "source" | "track" | "dialog-polyfill" => TagAction::Drop,
        "link" => {
            let get = |n: &str| attrs.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str());
            let is_sheet = get("rel").map(|r| r.split_ascii_whitespace().any(|w| w.eq_ignore_ascii_case("stylesheet"))).unwrap_or(false);
            let alternate = get("rel").map(|r| r.split_ascii_whitespace().any(|w| w.eq_ignore_ascii_case("alternate"))).unwrap_or(false);
            match get("href") {
                Some(h) if is_sheet && !alternate && is_http(h) => TagAction::ExternalCss(h.to_string()),
                _ => TagAction::Drop,
            }
        }
        _ => TagAction::Keep,
    }
}

fn is_http(u: &str) -> bool {
    let l = u.trim_start().get(..8).unwrap_or(u).to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

/// A `data:` URL that is safe to use as an image as is.
fn is_data_image(u: &str) -> bool {
    u.trim_start().get(..11).map(|p| p.eq_ignore_ascii_case("data:image/")).unwrap_or(false)
}

/// Decide what one attribute becomes. `tag` is lower case for HTML.
pub fn clean_attr(tag: &str, ns: Ns, name: &str, value: &str) -> AttrAction {
    let n = name.to_ascii_lowercase();
    let keep = || AttrAction::Keep(name.to_string(), value.to_string());
    // Event handlers, and attributes that load, navigate, submit or steal focus.
    if n.starts_with("on")
        || matches!(
            n.as_str(),
            "srcdoc" | "srcset" | "imagesrcset" | "sizes" | "formaction" | "action" | "ping" | "http-equiv" | "nonce"
                | "integrity" | "autofocus" | "contenteditable" | "target" | "download" | "referrerpolicy"
                | "crossorigin" | "allow" | "manifest" | "codebase" | "archive" | "classid" | "dynsrc" | "lowsrc"
                | "attributionsrc" | "is" | "slot-assign" | "inert"
        )
    {
        return AttrAction::Drop;
    }
    if n == "style" {
        return AttrAction::Css(name.to_string(), value.to_string());
    }
    let url_attr = matches!(n.as_str(), "href" | "xlink:href" | "src" | "poster" | "background" | "data" | "cite" | "longdesc" | "usemap" | "icon" | "profile" | "xml:base");
    if !url_attr {
        return keep();
    }
    let v = value.trim();
    // Same-document references (SVG <use href="#icon">, image maps) load nothing.
    if v.starts_with('#') && matches!(n.as_str(), "href" | "xlink:href" | "usemap") {
        return keep();
    }
    match (ns, tag, n.as_str()) {
        // Links are shown, not followed: clicks go to the host.
        (Ns::Html, "a" | "area", "href") | (Ns::Svg, "a", "href" | "xlink:href") => AttrAction::Keep("data-rb-href".into(), value.to_string()),
        (Ns::Html, "img" | "input", "src") | (Ns::Html, "video", "poster") | (Ns::Svg, "image" | "feimage" | "feImage", "href" | "xlink:href") | (Ns::Html, "table" | "td" | "th" | "body", "background") => {
            if is_data_image(v) {
                keep()
            } else if is_http(v) {
                AttrAction::Resource(if n == "xlink:href" { "href".into() } else { name.to_string() }, v.to_string())
            } else {
                AttrAction::Drop
            }
        }
        _ => AttrAction::Drop,
    }
}

/// The URLs a piece of CSS refers to with `url(...)`, in order.
pub fn css_urls(css: &str) -> Vec<String> {
    let mut out = vec![];
    rewrite_css(css, |u| {
        out.push(u.to_string());
        None
    });
    out
}

/// Rewrite CSS so it loads nothing: every `url(...)` becomes what `map` returns for
/// it (a blob URL), or an empty `url()` when it returns `None`. `@import` rules are
/// removed; the capture inlines the ones it can read. Comments are kept as is.
pub fn rewrite_css(css: &str, mut map: impl FnMut(&str) -> Option<String>) -> String {
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;
    let mut last = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..].find("*/").map(|e| i + 2 + e + 2).unwrap_or(b.len());
            }
            q @ (b'"' | b'\'') => {
                i = skip_string(b, i, q);
            }
            b'@' if b.len() >= i + 7 && b[i + 1..i + 7].eq_ignore_ascii_case(b"import") => {
                out.push_str(&css[last..i]);
                // Up to the end of the rule, skipping strings.
                let mut j = i + 7;
                while j < b.len() && b[j] != b';' {
                    j = if b[j] == b'"' || b[j] == b'\'' { skip_string(b, j, b[j]) } else { j + 1 };
                }
                i = (j + 1).min(b.len());
                last = i;
            }
            b'(' if i >= 3 && b[i - 3..i].eq_ignore_ascii_case(b"url") && !b.get(i.wrapping_sub(4)).map(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_').unwrap_or(false) => {
                // url( ... ): quoted or bare, up to the closing paren.
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                let (raw, end) = if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                    let e = skip_string(b, j, b[j]);
                    let close = if e > j + 1 && b[e - 1] == b[j] { e - 1 } else { e };
                    let inner = &css[j + 1..close];
                    let mut k = e;
                    while k < b.len() && b[k] != b')' {
                        k += 1;
                    }
                    (inner.to_string(), (k + 1).min(b.len()))
                } else {
                    let k = css[j..].find(')').map(|e| j + e).unwrap_or(b.len());
                    (css[j..k].trim().to_string(), (k + 1).min(b.len()))
                };
                out.push_str(&css[last..i - 3]);
                let raw = unescape_css(&raw);
                match map(&raw) {
                    Some(u) => {
                        out.push_str("url(\"");
                        out.push_str(&escape_css_string(&u));
                        out.push_str("\")");
                    }
                    None => out.push_str("url()"),
                }
                i = end;
                last = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[last.min(css.len())..]);
    out
}

/// Index just past the string that starts at `i` with quote `q`.
fn skip_string(b: &[u8], i: usize, q: u8) -> usize {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            c if c == q => return j + 1,
            b'\n' => return j + 1,
            _ => j += 1,
        }
    }
    b.len()
}

fn unescape_css(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && it.peek().map(|c| c.is_ascii_hexdigit()).unwrap_or(false) {
            hex.push(it.next().unwrap());
        }
        if hex.is_empty() {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            if it.peek() == Some(&' ') {
                it.next();
            }
            out.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
        }
    }
    out
}

fn escape_css_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' | '\r' | '\u{c}' => out.push_str(&format!("\\{:x} ", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

/// Custom elements never get defined in the mirror (no script runs there), and
/// many sites hide undefined ones until their script upgrades them. On the host
/// they are defined, so treat every element as defined.
pub fn defined_everything(css: &str) -> String {
    const NOT: &str = ":not(:defined)";
    const DEF: &str = ":defined";
    if !css.as_bytes().windows(DEF.len()).any(|w| w.eq_ignore_ascii_case(DEF.as_bytes())) {
        return css.to_string();
    }
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if b[i..].len() >= NOT.len() && b[i..i + NOT.len()].eq_ignore_ascii_case(NOT.as_bytes()) {
            out.push_str(&css[last..i]);
            out.push_str(":not(*)");
            i += NOT.len();
            last = i;
        } else if b[i..].len() >= DEF.len() && b[i..i + DEF.len()].eq_ignore_ascii_case(DEF.as_bytes()) && !b.get(i + DEF.len()).map(|c| c.is_ascii_alphanumeric() || *c == b'-').unwrap_or(false) {
            out.push_str(&css[last..i]);
            out.push_str(":is(*)");
            i += DEF.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&css[last..]);
    out
}

/// A MIME type for a resource's bytes. The client needs it for SVG images, which
/// do not show from a blob without it; other images and fonts are sniffed anyway.
pub fn sniff_mime(b: &[u8]) -> &'static str {
    let starts = |p: &[u8]| b.len() >= p.len() && &b[..p.len()] == p;
    if starts(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if starts(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        "image/gif"
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.len() >= 12 && &b[4..8] == b"ftyp" && (&b[8..12] == b"avif" || &b[8..12] == b"avis") {
        "image/avif"
    } else if starts(b"\x00\x00\x01\x00") {
        "image/x-icon"
    } else if starts(b"wOF2") {
        "font/woff2"
    } else if starts(b"wOFF") {
        "font/woff"
    } else if starts(b"\x00\x01\x00\x00") || starts(b"true") {
        "font/ttf"
    } else if starts(b"OTTO") {
        "font/otf"
    } else {
        let head = String::from_utf8_lossy(&b[..b.len().min(512)]).to_ascii_lowercase();
        let head = head.trim_start_matches('\u{feff}').trim_start();
        if head.contains("<svg") && (head.starts_with("<svg") || head.starts_with("<?xml") || head.starts_with("<!--") || head.starts_with("<!doctype svg")) {
            "image/svg+xml"
        } else {
            "application/octet-stream"
        }
    }
}

/// The smallest hole that makes the client show pixels while it is in view, in CSS
/// pixels squared. Smaller ones (tracking pixels, tiny icons) are left blank.
pub const HOLE_MIN_AREA: f32 = 64.0 * 64.0;

/// Whether any hole worth showing is in a `w` by `h` viewport.
pub fn hole_in_view(holes: &[Hole], w: f32, h: f32) -> bool {
    holes.iter().any(|o| {
        let x0 = o.x.max(0.0);
        let y0 = o.y.max(0.0);
        let x1 = (o.x + o.w).min(w);
        let y1 = (o.y + o.h).min(h);
        x1 > x0 && y1 > y0 && (x1 - x0) * (y1 - y0) >= HOLE_MIN_AREA
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep(n: &str, v: &str) -> AttrAction {
        AttrAction::Keep(n.into(), v.into())
    }

    #[test]
    fn drops_script_and_friends() {
        for t in ["script", "SCRIPT", "noscript", "base", "meta", "template"] {
            assert_eq!(clean_tag(t, Ns::Html, &[]), TagAction::Drop, "{t}");
        }
        assert_eq!(clean_tag("script", Ns::Svg, &[]), TagAction::Drop);
        assert_eq!(clean_tag("animate", Ns::Svg, &[]), TagAction::Drop);
        assert_eq!(clean_tag("set", Ns::Svg, &[]), TagAction::Drop);
        assert_eq!(clean_tag("div", Ns::Html, &[]), TagAction::Keep);
        assert_eq!(clean_tag("path", Ns::Svg, &[]), TagAction::Keep);
    }

    #[test]
    fn holes() {
        assert_eq!(clean_tag("canvas", Ns::Html, &[]), TagAction::Hole(HoleKind::Canvas));
        assert_eq!(clean_tag("video", Ns::Html, &[]), TagAction::Hole(HoleKind::Video));
        assert_eq!(clean_tag("iframe", Ns::Html, &[]), TagAction::Hole(HoleKind::Frame));
        assert_eq!(clean_tag("embed", Ns::Html, &[]), TagAction::Hole(HoleKind::Embed));
    }

    #[test]
    fn links_to_stylesheets_only() {
        let a = |rel: &str, href: &str| vec![("rel".to_string(), rel.to_string()), ("href".to_string(), href.to_string())];
        assert_eq!(clean_tag("link", Ns::Html, &a("stylesheet", "https://x.test/a.css")), TagAction::ExternalCss("https://x.test/a.css".into()));
        assert_eq!(clean_tag("link", Ns::Html, &a("Stylesheet preload", "https://x.test/a.css")), TagAction::ExternalCss("https://x.test/a.css".into()));
        assert_eq!(clean_tag("link", Ns::Html, &a("alternate stylesheet", "https://x.test/a.css")), TagAction::Drop);
        assert_eq!(clean_tag("link", Ns::Html, &a("stylesheet", "javascript:alert(1)")), TagAction::Drop);
        assert_eq!(clean_tag("link", Ns::Html, &a("prefetch", "https://x.test/")), TagAction::Drop);
        assert_eq!(clean_tag("link", Ns::Html, &a("icon", "https://x.test/i.png")), TagAction::Drop);
    }

    #[test]
    fn attributes() {
        assert_eq!(clean_attr("div", Ns::Html, "onclick", "x()"), AttrAction::Drop);
        assert_eq!(clean_attr("div", Ns::Html, "ONLOAD", "x()"), AttrAction::Drop);
        assert_eq!(clean_attr("iframe", Ns::Html, "srcdoc", "<script>"), AttrAction::Drop);
        assert_eq!(clean_attr("button", Ns::Html, "formaction", "javascript:x"), AttrAction::Drop);
        assert_eq!(clean_attr("input", Ns::Html, "autofocus", ""), AttrAction::Drop);
        assert_eq!(clean_attr("div", Ns::Html, "class", "a b"), keep("class", "a b"));
        assert_eq!(clean_attr("div", Ns::Html, "aria-label", "x"), keep("aria-label", "x"));
        assert_eq!(clean_attr("div", Ns::Html, "style", "color:red"), AttrAction::Css("style".into(), "color:red".into()));
    }

    #[test]
    fn urls() {
        assert_eq!(clean_attr("a", Ns::Html, "href", "https://x.test/"), keep("data-rb-href", "https://x.test/"));
        assert_eq!(clean_attr("a", Ns::Html, "href", "javascript:alert(1)"), keep("data-rb-href", "javascript:alert(1)"));
        assert_eq!(clean_attr("img", Ns::Html, "src", "https://x.test/a.png"), AttrAction::Resource("src".into(), "https://x.test/a.png".into()));
        assert_eq!(clean_attr("img", Ns::Html, "src", "data:image/png;base64,AA"), keep("src", "data:image/png;base64,AA"));
        assert_eq!(clean_attr("img", Ns::Html, "src", "data:text/html,<script>"), AttrAction::Drop);
        assert_eq!(clean_attr("img", Ns::Html, "src", "javascript:x"), AttrAction::Drop);
        assert_eq!(clean_attr("img", Ns::Html, "src", " JaVaScRiPt:x"), AttrAction::Drop);
        assert_eq!(clean_attr("img", Ns::Html, "srcset", "a.png 1x"), AttrAction::Drop);
        assert_eq!(clean_attr("iframe", Ns::Html, "src", "https://x.test/"), AttrAction::Drop);
        assert_eq!(clean_attr("form", Ns::Html, "action", "https://x.test/"), AttrAction::Drop);
        assert_eq!(clean_attr("use", Ns::Svg, "href", "#icon"), keep("href", "#icon"));
        assert_eq!(clean_attr("use", Ns::Svg, "href", "https://x.test/s.svg#icon"), AttrAction::Drop);
        assert_eq!(clean_attr("image", Ns::Svg, "xlink:href", "https://x.test/a.png"), AttrAction::Resource("href".into(), "https://x.test/a.png".into()));
        assert_eq!(clean_attr("blockquote", Ns::Html, "cite", "https://x.test/"), AttrAction::Drop);
    }

    #[test]
    fn css() {
        let map = |u: &str| Some(format!("blob:{u}"));
        assert_eq!(rewrite_css("a{background:url(x.png)}", map), r#"a{background:url("blob:x.png")}"#);
        assert_eq!(rewrite_css("a{background:URL( 'x y.png' )}", map), r#"a{background:url("blob:x y.png")}"#);
        assert_eq!(rewrite_css(r#"a{b:url("q\"r")}"#, map), r#"a{b:url("blob:q\"r")}"#);
        assert_eq!(rewrite_css("a{b:url(x)}", |_| None), "a{b:url()}");
        assert_eq!(rewrite_css("@import url(x.css); a{}", map), " a{}");
        assert_eq!(rewrite_css("@IMPORT 'x;y.css' screen;a{}", map), "a{}");
        // Not a url(): part of another name, inside a string or a comment.
        assert_eq!(rewrite_css("a{b:myurl(x)}", map), "a{b:myurl(x)}");
        assert_eq!(rewrite_css("a{content:'url(x)'}", map), "a{content:'url(x)'}");
        assert_eq!(rewrite_css("/* url(x) */a{}", map), "/* url(x) */a{}");
        assert_eq!(rewrite_css(r"a{b:url(\68 ttp://x)}", map), r#"a{b:url("blob:http://x")}"#);
        assert_eq!(css_urls("a{b:url(1)}c{d:url('2')}"), vec!["1", "2"]);
        // Unterminated input does not panic.
        for s in ["url(", "url('", "a{b:url(x", "@import", "/*", "'", "url(\"\\"] {
            let _ = rewrite_css(s, map);
        }
    }

    #[test]
    fn undefined_elements_show() {
        assert_eq!(defined_everything("x-a:not(:defined){display:none}"), "x-a:not(*){display:none}");
        assert_eq!(defined_everything("x-a:DEFINED{color:red}"), "x-a:is(*){color:red}");
        assert_eq!(defined_everything(":definedness{}"), ":definedness{}");
        assert_eq!(defined_everything("a{}"), "a{}");
    }

    #[test]
    fn mime() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(sniff_mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(sniff_mime(b"<?xml version='1.0'?><svg xmlns='x'/>"), "image/svg+xml");
        assert_eq!(sniff_mime(b"  <svg/>"), "image/svg+xml");
        assert_eq!(sniff_mime(b"<html><svg/>"), "application/octet-stream");
        assert_eq!(sniff_mime(b"wOF2...."), "font/woff2");
        assert_eq!(sniff_mime(b""), "application/octet-stream");
    }

    #[test]
    fn hole_visibility() {
        let h = |x, y, w, h| Hole { id: 1, kind: HoleKind::Video, x, y, w, h };
        assert!(hole_in_view(&[h(0.0, 0.0, 300.0, 200.0)], 800.0, 600.0));
        assert!(!hole_in_view(&[h(0.0, 700.0, 300.0, 200.0)], 800.0, 600.0), "below the fold");
        assert!(!hole_in_view(&[h(10.0, 10.0, 1.0, 1.0)], 800.0, 600.0), "tracking pixel");
        assert!(!hole_in_view(&[h(0.0, 590.0, 300.0, 200.0)], 800.0, 600.0), "a sliver in view");
        assert!(hole_in_view(&[h(-100.0, -100.0, 300.0, 300.0)], 800.0, 600.0));
    }
}
