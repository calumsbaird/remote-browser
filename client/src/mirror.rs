//! The mirrored page: rebuilds the host's DOM in a sandboxed iframe.
//!
//! Safety comes in three layers, so that no page script runs here and nothing is
//! loaded from the site (which would leak this device's address and cookies):
//!
//! 1. The iframe is sandboxed without `allow-scripts`, `allow-forms`, popups or
//!    navigation, and its content security policy allows only blob: and data: images
//!    and fonts and inline styles: nothing from the network.
//! 2. Every element and attribute goes through `rb_proto::mirror`'s sanitizer:
//!    scripts, handlers, frames' sources and links' targets never get in.
//! 3. Images, fonts and stylesheets come from the host, which reads them from what
//!    the page already loaded, and are shown from blob: URLs.
//!
//! Input goes back as "this node, at this offset", so it lands on the same thing on
//! the host even if the layout here differs a little. Scrolling is local.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use rb_proto::mirror::{
    clean_attr, clean_tag, defined_everything, hole_in_view, rewrite_css, AttrAction, Hole, MNode, Mirror, NodeId, Ns, Op, TagAction, VIEWPORT,
};
use rb_proto::{Button, Mouse, MouseKind, ToHost};
use wasm_bindgen::prelude::*;
use web_sys::{Blob, BlobPropertyBag, Document, Element, EventTarget, HtmlIFrameElement, MouseEvent, Node, PointerEvent, ShadowRootInit, ShadowRootMode, Url, Window};

use crate::listen;

/// What the mirror needs from the rest of the client.
pub trait Sink {
    fn send(&self, m: ToHost);
    /// Modifier bits for a mouse event, as the host should see them.
    fn mods(&self, e: &MouseEvent) -> u8;
    /// Put keyboard focus back on the client's key field.
    fn focus_keys(&self);
    /// The mirror became usable or unusable (a snapshot, holes moving, a stop).
    fn changed(&self);
}

/// Something waiting for a resource.
enum Wait {
    /// An attribute to set to the resource's blob URL.
    Attr(Element, String),
    /// A stylesheet to fetch and put in this `style` element.
    Sheet(Element),
}

/// CSS that refers to resources not here yet; rewritten again as they arrive.
struct CssUse {
    /// The element whose `style` attribute this is, or the text node of a `style` element.
    node: Node,
    attr: bool,
    css: String,
    /// For relative URLs in stylesheets fetched from the host.
    base: Option<String>,
}

const KEY: &str = "__rb";

// The mirror's nodes belong to the iframe's own window, so `instanceof Element` (what
// `dyn_into` checks) is false for them here. These check the node type instead.
fn node_type(v: &JsValue) -> Option<u16> {
    js_sys::Reflect::get(v, &"nodeType".into()).ok()?.as_f64().map(|t| t as u16)
}

fn as_element(v: &JsValue) -> Option<Element> {
    (node_type(v) == Some(Node::ELEMENT_NODE)).then(|| v.clone().unchecked_into())
}

fn is_document(v: &JsValue) -> bool {
    node_type(v) == Some(Node::DOCUMENT_NODE)
}
/// Our own styles in the mirror: holes are visibly blank, links look like links.
const OWN_CSS: &str = "[data-rb-hole]{background:repeating-linear-gradient(45deg,rgba(128,128,128,.12) 0 10px,rgba(128,128,128,.22) 10px 20px)!important}[data-rb-href]{cursor:pointer}";

pub struct MirrorView {
    win: Window,
    frame: HtmlIFrameElement,
    sink: Rc<dyn Sink>,
    ready: Cell<bool>,
    queued: RefCell<Vec<Mirror>>,
    doc_gen: Cell<u32>,
    has_doc: Cell<bool>,
    stopped: Cell<bool>,
    nodes: RefCell<HashMap<NodeId, Node>>,
    blobs: RefCell<HashMap<String, (String, Vec<u8>)>>,
    missing: RefCell<HashSet<String>>,
    requested: RefCell<HashSet<String>>,
    waits: RefCell<HashMap<String, Vec<Wait>>>,
    css: RefCell<Vec<CssUse>>,
    css_timer: Cell<Option<i32>>,
    holes: RefCell<Vec<Hole>>,
    /// Scroll positions we set ourselves, so their scroll events are not sent back.
    expect_scroll: RefCell<HashMap<NodeId, (i32, i32)>>,
    /// When the user last scrolled each node here; the host's echoes are ignored for a moment.
    local_scroll: RefCell<HashMap<NodeId, f64>>,
    /// A finger down on a node: (node, where it went down, its offset in the node).
    touch: Cell<Option<TouchStart>>,
    me: Weak<MirrorView>,
}

type TouchStart = (NodeId, f64, f64, f64, f64);

impl MirrorView {
    pub fn new(win: Window, frame: HtmlIFrameElement, sink: Rc<dyn Sink>) -> Rc<Self> {
        let m = Rc::new_cyclic(|me| MirrorView {
            me: me.clone(),
            win,
            frame,
            sink,
            ready: Cell::new(false),
            queued: RefCell::new(vec![]),
            doc_gen: Cell::new(0),
            has_doc: Cell::new(false),
            stopped: Cell::new(false),
            nodes: RefCell::new(HashMap::new()),
            blobs: RefCell::new(HashMap::new()),
            missing: RefCell::new(HashSet::new()),
            requested: RefCell::new(HashSet::new()),
            waits: RefCell::new(HashMap::new()),
            css: RefCell::new(vec![]),
            css_timer: Cell::new(None),
            holes: RefCell::new(vec![]),
            expect_scroll: RefCell::new(HashMap::new()),
            local_scroll: RefCell::new(HashMap::new()),
            touch: Cell::new(None),
        });
        let me = m.clone();
        let ready = move || {
            if !me.ready.get() && me.doc().is_some() {
                me.ready.set(true);
                me.clone().wire();
                let q: Vec<Mirror> = me.queued.borrow_mut().drain(..).collect();
                for msg in q {
                    me.clone().handle(msg);
                }
            }
        };
        let r = ready.clone();
        listen::<web_sys::Event>(m.frame.as_ref(), "load", true, move |_| r());
        // The srcdoc may have loaded before we got here.
        if m.doc().map(|d| d.ready_state() == "complete").unwrap_or(false) {
            ready();
        }
        m
    }

    fn doc(&self) -> Option<Document> {
        self.frame.content_document()
    }

    /// Whether the mirror can be shown now: it has a page, mirroring was not
    /// stopped, and no hole worth showing (video, canvas, a frame) is in view.
    pub fn usable(&self, w: f32, h: f32) -> bool {
        self.has_doc.get() && !self.stopped.get() && !hole_in_view(&self.holes.borrow(), w, h)
    }

    /// Forget the page (mirroring turned off).
    pub fn reset(&self) {
        self.has_doc.set(false);
        self.nodes.borrow_mut().clear();
        self.css.borrow_mut().clear();
        self.waits.borrow_mut().clear();
        self.holes.borrow_mut().clear();
        if let Some(d) = self.doc() {
            if let Some(b) = d.body() {
                b.set_inner_html("");
            }
        }
    }

    pub fn handle(self: Rc<Self>, msg: Mirror) {
        if !self.ready.get() {
            self.queued.borrow_mut().push(msg);
            return;
        }
        match msg {
            Mirror::Snapshot { doc, url: _, root } => {
                self.doc_gen.set(doc);
                self.stopped.set(false);
                self.snapshot(&root);
                self.has_doc.set(true);
                self.sink.changed();
            }
            Mirror::Ops { doc, ops } => {
                if doc != self.doc_gen.get() || !self.has_doc.get() {
                    return;
                }
                for op in ops {
                    self.op(op);
                }
            }
            Mirror::Resource { url, mime, bytes } => self.arrived(url, Some((mime, bytes))),
            Mirror::Missing { url } => self.arrived(url, None),
            Mirror::Stopped { reason } => {
                web_sys::console::info_1(&format!("page mirroring stopped: {reason}").into());
                self.stopped.set(true);
                self.sink.changed();
            }
        }
    }

    fn snapshot(&self, root: &MNode) {
        let Some(doc) = self.doc() else { return };
        self.nodes.borrow_mut().clear();
        self.css.borrow_mut().clear();
        self.waits.borrow_mut().clear();
        self.holes.borrow_mut().clear();
        self.expect_scroll.borrow_mut().clear();
        self.local_scroll.borrow_mut().clear();
        if self.blobs.borrow().len() > 400 {
            for (_, (u, _)) in self.blobs.borrow_mut().drain() {
                let _ = Url::revoke_object_url(&u);
            }
        }
        let Some(html) = self.build(&doc, root, false) else { return };
        // Our own head content first: the policy again (it stays in force anyway) and our styles.
        if let Some(e) = as_element(&html) {
            let head = match e.query_selector("head").ok().flatten() {
                Some(h) => Some(h),
                None => doc.create_element("head").ok().inspect(|h| {
                    let _ = e.insert_before(h, e.first_child().as_ref());
                }),
            };
            if let Some(head) = head {
                let _ = self.prepend_own(&doc, &head);
            }
        }
        match doc.document_element() {
            Some(old) => {
                let _ = doc.replace_child(&html, &old);
            }
            None => {
                let _ = doc.append_child(&html);
            }
        }
    }

    fn prepend_own(&self, doc: &Document, head: &Element) -> Result<(), JsValue> {
        let meta = doc.create_element("meta")?;
        meta.set_attribute("http-equiv", "Content-Security-Policy")?;
        meta.set_attribute("content", CSP)?;
        let style = doc.create_element("style")?;
        style.set_text_content(Some(OWN_CSS));
        head.insert_before(&style, head.first_child().as_ref())?;
        head.insert_before(&meta, head.first_child().as_ref())?;
        Ok(())
    }

    fn register(&self, id: NodeId, n: &Node) {
        let _ = js_sys::Reflect::set(n, &KEY.into(), &JsValue::from(id));
        self.nodes.borrow_mut().insert(id, n.clone());
    }

    fn node(&self, id: NodeId) -> Option<Node> {
        self.nodes.borrow().get(&id).cloned()
    }

    /// Drop the ids of a removed subtree.
    fn forget(&self, n: &Node) {
        if let Some(id) = js_sys::Reflect::get(n, &KEY.into()).ok().and_then(|v| v.as_f64()) {
            let mut nodes = self.nodes.borrow_mut();
            if nodes.get(&(id as NodeId)).map(|m| m == n).unwrap_or(false) {
                nodes.remove(&(id as NodeId));
            }
        }
        if let Some(e) = as_element(n) {
            if let Some(s) = e.shadow_root() {
                self.forget(&s);
            }
        }
        let kids = n.child_nodes();
        for i in 0..kids.length() {
            if let Some(k) = kids.item(i) {
                self.forget(&k);
            }
        }
    }

    /// Build a node and its subtree, sanitized. `in_style`: this is the text of a `style` element.
    fn build(&self, doc: &Document, n: &MNode, in_style: bool) -> Option<Node> {
        match n {
            MNode::Text { id, text } => {
                let t: Node = doc.create_text_node(if in_style { "" } else { text }).into();
                if in_style {
                    self.set_css(CssUse { node: t.clone(), attr: false, css: text.clone(), base: None });
                }
                self.register(*id, &t);
                Some(t)
            }
            MNode::Element { id, tag, ns, attrs, children, shadow } => {
                let action = clean_tag(tag, *ns, attrs);
                if action == TagAction::Drop {
                    return None;
                }
                let name = match &action {
                    TagAction::ExternalCss(_) => "style",
                    _ => tag.as_str(),
                };
                let el = doc.create_element_ns(Some(ns.uri()), name).ok()?;
                let ltag = if *ns == Ns::Html { tag.to_ascii_lowercase() } else { tag.clone() };
                for (k, v) in attrs {
                    if matches!(action, TagAction::ExternalCss(_)) && !k.eq_ignore_ascii_case("media") {
                        continue;
                    }
                    self.set_attr(&el, &ltag, *ns, k, v);
                }
                match &action {
                    TagAction::ExternalCss(url) => self.want(url, Wait::Sheet(el.clone())),
                    TagAction::Hole(_) => {
                        // Keep the hole the size it is on the host, unless the page's own attributes say.
                        let get = |n: &str| attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
                        for (a, d) in [("width", "data-rb-w"), ("height", "data-rb-h")] {
                            if !el.has_attribute(a) {
                                if let Some(v) = get(d) {
                                    let _ = el.set_attribute(a, &v);
                                }
                            }
                        }
                        if ltag == "iframe" {
                            let _ = el.set_attribute("sandbox", "");
                        }
                    }
                    _ => {
                        let is_style = *ns == Ns::Html && ltag == "style";
                        for c in children {
                            if let Some(k) = self.build(doc, c, is_style) {
                                let _ = el.append_child(&k);
                            }
                        }
                        if let Some((sid, kids)) = shadow {
                            if let Ok(root) = el.attach_shadow(&ShadowRootInit::new(ShadowRootMode::Open)) {
                                self.register(*sid, &root);
                                for c in kids {
                                    if let Some(k) = self.build(doc, c, false) {
                                        let _ = root.append_child(&k);
                                    }
                                }
                            }
                        }
                    }
                }
                let node: Node = el.into();
                self.register(*id, &node);
                Some(node)
            }
        }
    }

    fn set_attr(&self, el: &Element, tag: &str, ns: Ns, name: &str, value: &str) {
        match clean_attr(tag, ns, name, value) {
            AttrAction::Keep(n, v) => {
                let _ = el.set_attribute(&n, &v);
            }
            AttrAction::Resource(n, url) => {
                let blob = self.blobs.borrow().get(&url).map(|(b, _)| b.clone());
                match blob {
                    Some(b) => {
                        let _ = el.set_attribute(&n, &b);
                    }
                    None => {
                        let _ = el.remove_attribute(&n);
                        self.want(&url, Wait::Attr(el.clone(), n));
                    }
                }
            }
            AttrAction::Css(_, css) => self.set_css(CssUse { node: el.clone().into(), attr: true, css, base: None }),
            AttrAction::Drop => {}
        }
    }

    /// Ask the host for a resource once, and remember who wants it.
    fn want(&self, url: &str, w: Wait) {
        if self.blobs.borrow().contains_key(url) || self.missing.borrow().contains(url) {
            // Already here (a stylesheet arriving again) or known to be unavailable.
            let res = self.blobs.borrow().get(url).map(|(_, b)| b.clone());
            self.fill(url, w, res.as_deref());
            return;
        }
        self.waits.borrow_mut().entry(url.to_string()).or_default().push(w);
        if self.requested.borrow_mut().insert(url.to_string()) {
            self.sink.send(ToHost::MirrorFetch { url: url.to_string() });
        }
    }

    fn fill(&self, url: &str, w: Wait, bytes: Option<&[u8]>) {
        match w {
            Wait::Attr(el, name) => {
                if let Some((b, _)) = self.blobs.borrow().get(url) {
                    let _ = el.set_attribute(&name, b);
                }
            }
            Wait::Sheet(el) => {
                let text = bytes.map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                let t: Node = self.doc().map(|d| d.create_text_node("").into()).unwrap_or_else(|| el.clone().into());
                let _ = el.append_child(&t);
                self.set_css(CssUse { node: t, attr: false, css: text, base: Some(url.to_string()) });
            }
        }
    }

    fn arrived(&self, url: String, res: Option<(String, Vec<u8>)>) {
        self.requested.borrow_mut().remove(&url);
        match res {
            Some((mime, bytes)) => {
                let opts = BlobPropertyBag::new();
                opts.set_type(&mime);
                let arr = js_sys::Array::of1(&js_sys::Uint8Array::from(bytes.as_slice()));
                if let Ok(b) = Blob::new_with_u8_array_sequence_and_options(&arr, &opts).and_then(|b| Url::create_object_url_with_blob(&b)) {
                    self.blobs.borrow_mut().insert(url.clone(), (b, bytes));
                }
            }
            None => {
                self.missing.borrow_mut().insert(url.clone());
            }
        }
        let waits = self.waits.borrow_mut().remove(&url).unwrap_or_default();
        let bytes = self.blobs.borrow().get(&url).map(|(_, b)| b.clone());
        for w in waits {
            self.fill(&url, w, bytes.as_deref());
        }
        self.schedule_css();
    }

    /// Apply CSS with what has arrived; keep it for later if it still waits on something.
    fn set_css(&self, mut u: CssUse) {
        if self.apply_css(&mut u) {
            return;
        }
        self.css.borrow_mut().push(u);
    }

    /// Returns true when nothing in it is still on its way.
    fn apply_css(&self, u: &mut CssUse) -> bool {
        let mut done = true;
        let mut wanted = vec![];
        let out = {
            let blobs = self.blobs.borrow();
            let missing = self.missing.borrow();
            rewrite_css(&u.css, |raw| {
                let abs = match &u.base {
                    Some(b) => Url::new_with_base(raw, b).ok()?.href(),
                    None => raw.to_string(),
                };
                if let Some((b, _)) = blobs.get(&abs) {
                    return Some(b.clone());
                }
                let l = abs.to_ascii_lowercase();
                if l.starts_with("data:image/") || l.starts_with("data:font/") || l.starts_with("data:application/font") {
                    return Some(abs);
                }
                if (l.starts_with("https://") || l.starts_with("http://")) && !missing.contains(&abs) {
                    done = false;
                    wanted.push(abs);
                }
                None
            })
        };
        let out = defined_everything(&out);
        if u.attr {
            if let Some(e) = as_element(&u.node) {
                let _ = e.set_attribute("style", &out);
            }
        } else {
            u.node.set_text_content(Some(&out));
        }
        for url in wanted {
            if self.requested.borrow_mut().insert(url.clone()) {
                self.sink.send(ToHost::MirrorFetch { url });
            }
        }
        done
    }

    /// Rewrite waiting CSS again shortly, once for a burst of arrivals.
    fn schedule_css(&self) {
        if self.css_timer.get().is_some() || self.css.borrow().is_empty() {
            return;
        }
        let me = self.me.clone();
        let f = Closure::once_into_js(move || {
            let Some(me) = me.upgrade() else { return };
            me.css_timer.set(None);
            let mut list = std::mem::take(&mut *me.css.borrow_mut());
            list.retain_mut(|u| u.node.is_connected() && !me.apply_css(u));
            me.css.borrow_mut().extend(list);
        });
        self.css_timer.set(self.win.set_timeout_with_callback_and_timeout_and_arguments_0(f.unchecked_ref(), 60).ok());
    }

    fn op(&self, op: Op) {
        let Some(doc) = self.doc() else { return };
        match op {
            Op::Insert { parent, before, node } => {
                let Some(p) = self.node(parent) else { return };
                if let Some(old) = self.node(node.id()) {
                    if let Some(op) = old.parent_node() {
                        let _ = op.remove_child(&old);
                    }
                    self.forget(&old);
                }
                let in_style = p.node_name().eq_ignore_ascii_case("style");
                let Some(n) = self.build(&doc, &node, in_style) else { return };
                let b = before.and_then(|b| self.node(b)).filter(|b| b.parent_node().map(|bp| bp == p).unwrap_or(false));
                let _ = p.insert_before(&n, b.as_ref());
            }
            Op::Remove { id } => {
                if let Some(n) = self.node(id) {
                    if let Some(p) = n.parent_node() {
                        let _ = p.remove_child(&n);
                    }
                    self.forget(&n);
                }
            }
            Op::Attr { id, name, value } => {
                let Some(el) = self.node(id).and_then(|n| as_element(&n)) else { return };
                let ns = match el.namespace_uri().as_deref() {
                    Some("http://www.w3.org/2000/svg") => Ns::Svg,
                    Some("http://www.w3.org/1998/Math/MathML") => Ns::MathMl,
                    _ => Ns::Html,
                };
                let tag = el.local_name();
                if el.has_attribute("data-rb-hole") && matches!(name.as_str(), "width" | "height" | "src" | "srcdoc") {
                    return;
                }
                match value {
                    Some(v) => {
                        if name.eq_ignore_ascii_case("style") {
                            self.css.borrow_mut().retain(|u| !(u.attr && u.node == *AsRef::<Node>::as_ref(&el)));
                        }
                        self.set_attr(&el, &tag, ns, &name, &v);
                    }
                    None => {
                        // Whatever the sanitizer would have called it.
                        let n = match clean_attr(&tag, ns, &name, "") {
                            AttrAction::Keep(n, _) | AttrAction::Resource(n, _) | AttrAction::Css(n, _) => n,
                            AttrAction::Drop => return,
                        };
                        let _ = el.remove_attribute(&n);
                    }
                }
            }
            Op::Text { id, text } => {
                let Some(n) = self.node(id) else { return };
                let in_style = n.parent_node().map(|p| p.node_name().eq_ignore_ascii_case("style")).unwrap_or(false);
                if in_style {
                    self.css.borrow_mut().retain(|u| u.node != n);
                    self.set_css(CssUse { node: n, attr: false, css: text, base: None });
                } else {
                    n.set_text_content(Some(&text));
                }
            }
            Op::Value { id, value, checked } => {
                let Some(n) = self.node(id) else { return };
                let Some(e) = as_element(&n) else { return };
                match e.local_name().as_str() {
                    "input" => {
                        let i: &web_sys::HtmlInputElement = e.unchecked_ref();
                        i.set_value(&value);
                        i.set_checked(checked);
                    }
                    "textarea" => e.unchecked_ref::<web_sys::HtmlTextAreaElement>().set_value(&value),
                    "select" => e.unchecked_ref::<web_sys::HtmlSelectElement>().set_selected_index(value.parse().unwrap_or(-1)),
                    _ => {}
                }
            }
            Op::Scroll { id, x, y } => self.apply_scroll(id, x, y),
            Op::Holes(h) => {
                *self.holes.borrow_mut() = h;
                self.sink.changed();
            }
        }
    }

    fn now(&self) -> f64 {
        self.win.performance().map(|p| p.now()).unwrap_or(0.0)
    }

    fn apply_scroll(&self, id: NodeId, x: f32, y: f32) {
        if self.local_scroll.borrow().get(&id).map(|t| self.now() - t < 500.0).unwrap_or(false) {
            return; // the user is scrolling here; theirs wins
        }
        let (xi, yi) = (x.round() as i32, y.round() as i32);
        if id == VIEWPORT {
            if let Some(w) = self.frame.content_window() {
                let cur = (w.scroll_x().unwrap_or(0.0).round() as i32, w.scroll_y().unwrap_or(0.0).round() as i32);
                if cur != (xi, yi) {
                    self.expect_scroll.borrow_mut().insert(id, (xi, yi));
                    w.scroll_to_with_x_and_y(x as f64, y as f64);
                }
            }
        } else if let Some(e) = self.node(id).and_then(|n| as_element(&n)) {
            if ((e.scroll_left() as f64).round() as i32, (e.scroll_top() as f64).round() as i32) != (xi, yi) {
                self.expect_scroll.borrow_mut().insert(id, (xi, yi));
                e.set_scroll_left(xi as _);
                e.set_scroll_top(yi as _);
            }
        }
    }

    /// The mirrored node an event is on, and its box.
    fn target(e: &web_sys::Event) -> Option<(NodeId, Element)> {
        let path = e.composed_path();
        for i in 0..path.length() {
            let v = path.get(i);
            if let Some(id) = js_sys::Reflect::get(&v, &KEY.into()).ok().and_then(|v| v.as_f64()) {
                if let Some(el) = as_element(&v) {
                    return Some((id as NodeId, el));
                }
            }
        }
        None
    }

    fn pointer(&self, kind: MouseKind, e: &MouseEvent, button: Button, clicks: u8, buttons: u8) {
        let Some((node, el)) = Self::target(e) else { return };
        let r = el.get_bounding_client_rect();
        let (ox, oy) = ((e.client_x() as f64 - r.left()) as f32, (e.client_y() as f64 - r.top()) as f32);
        let mouse = Mouse { kind, x: 0.0, y: 0.0, button, buttons, clicks, mods: self.sink.mods(e), dx: 0.0, dy: 0.0 };
        self.sink.send(ToHost::MirrorMouse { node, ox, oy, mouse });
    }

    /// Input in the mirror goes to the host; nothing happens locally except scrolling.
    fn wire(self: Rc<Self>) {
        let Some(doc) = self.doc() else { return };
        let t: &EventTarget = doc.as_ref();
        for name in ["click", "auxclick", "dblclick", "contextmenu", "dragstart", "submit", "selectstart"] {
            listen::<web_sys::Event>(t, name, false, |e| e.prevent_default());
        }
        // Keep focus (and so the keyboard) on the client's key field, not in the mirror.
        listen::<MouseEvent>(t, "mousedown", false, |e| e.prevent_default());
        let a = self.clone();
        listen::<PointerEvent>(t, "pointerdown", true, move |e| {
            if e.pointer_type() == "touch" {
                if let Some((node, el)) = Self::target(&e) {
                    let r = el.get_bounding_client_rect();
                    a.touch.set(Some((node, e.client_x() as f64, e.client_y() as f64, e.client_x() as f64 - r.left(), e.client_y() as f64 - r.top())));
                }
                return;
            }
            // On a phone, focusing the field opens the keyboard, so that waits for the keyboard button.
            a.sink.focus_keys();
            let clicks = e.detail().clamp(1, 3) as u8;
            // Move there first, with nothing pressed yet, so hover effects happen as they would.
            a.pointer(MouseKind::Move, &e, Button::None, 0, 0);
            a.pointer(MouseKind::Down, &e, Button::from_dom(e.button()), clicks, e.buttons() as u8);
        });
        let a = self.clone();
        listen::<PointerEvent>(t, "pointermove", true, move |e| {
            if e.pointer_type() == "touch" {
                if let Some((_, x, y, _, _)) = a.touch.get() {
                    if (e.client_x() as f64 - x).abs() > 8.0 || (e.client_y() as f64 - y).abs() > 8.0 {
                        a.touch.set(None); // a scroll, not a tap
                    }
                }
            } else if e.buttons() != 0 {
                a.pointer(MouseKind::Move, &e, Button::None, 0, e.buttons() as u8);
            }
        });
        let a = self.clone();
        listen::<PointerEvent>(t, "pointerup", true, move |e| {
            if e.pointer_type() == "touch" {
                if let Some((node, _, _, ox, oy)) = a.touch.take() {
                    let m = |kind, buttons| Mouse { kind, x: 0.0, y: 0.0, button: Button::Left, buttons, clicks: 1, mods: 0, dx: 0.0, dy: 0.0 };
                    for (kind, b) in [(MouseKind::Move, 0), (MouseKind::Down, 1), (MouseKind::Up, 0)] {
                        a.sink.send(ToHost::MirrorMouse { node, ox: ox as f32, oy: oy as f32, mouse: m(kind, b) });
                    }
                }
                return;
            }
            a.pointer(MouseKind::Up, &e, Button::from_dom(e.button()), e.detail().clamp(1, 3) as u8, e.buttons() as u8);
        });
        let a = self.clone();
        listen::<PointerEvent>(t, "pointercancel", true, move |_| a.touch.set(None));
        let a = self.clone();
        listen::<web_sys::Event>(t, "keydown", false, move |e| {
            // Focus belongs on the key field; if it got here, send it back there.
            e.prevent_default();
            a.sink.focus_keys();
        });
        // Scrolling is local; the host follows.
        let a = self.clone();
        let opts = web_sys::AddEventListenerOptions::new();
        opts.set_capture(true);
        opts.set_passive(true);
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
            let Some(target) = e.target() else { return };
            let (id, x, y) = if is_document(&target) {
                let Some(w) = a.frame.content_window() else { return };
                (VIEWPORT, w.scroll_x().unwrap_or(0.0), w.scroll_y().unwrap_or(0.0))
            } else {
                let Some(id) = js_sys::Reflect::get(&target, &KEY.into()).ok().and_then(|v| v.as_f64()) else { return };
                let Some(el) = as_element(&target) else { return };
                (id as NodeId, el.scroll_left() as f64, el.scroll_top() as f64)
            };
            let pos = (x.round() as i32, y.round() as i32);
            if a.expect_scroll.borrow().get(&id) == Some(&pos) {
                a.expect_scroll.borrow_mut().remove(&id);
                return;
            }
            a.local_scroll.borrow_mut().insert(id, a.now());
            a.sink.send(ToHost::MirrorScroll { node: id, x: x as f32, y: y as f32 });
            a.sink.changed();
        });
        let _ = t.add_event_listener_with_callback_and_add_event_listener_options("scroll", cb.as_ref().unchecked_ref(), &opts);
        cb.forget();
    }
}

/// The mirror's content security policy: no scripts, no network, nothing to frame.
pub const CSP: &str = "default-src 'none'; img-src blob: data:; style-src 'unsafe-inline' blob:; font-src blob: data:; media-src 'none'; frame-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'";
