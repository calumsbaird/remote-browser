// remote-browser page capture.
//
// Runs inside the page in an isolated world: the host creates one over CDP
// (Page.createIsolatedWorld), and an extension would load this same file as a
// content script, which is also an isolated world. Either way the page's own
// scripts cannot see it, and it never touches the page's JavaScript objects.
//
// It serializes the DOM and then its changes, in the shapes of rb_proto::mirror
// (serde's JSON for those types), and hands them over when asked:
//
//   __rbMirror.next()            -> Promise<Batch>: the next batch of news
//   __rbMirror.rect(id)          -> {x, y, w, h} of a node in the viewport, scrolling it into view if needed
//   __rbMirror.scrollTo(id, x, y)
//   __rbMirror.stop()
//
// What it does not do: run anything from the page on the client, or send what the
// client cannot show safely. Canvas, video, frames and embeds go across as "holes"
// (the element and its size), and the client shows pixels while one is in view.
(() => {
  "use strict";
  const G = globalThis;
  if (G.__rbMirror) G.__rbMirror.stop();

  const SVG = "http://www.w3.org/2000/svg";
  const MATH = "http://www.w3.org/1998/Math/MathML";
  const HOLES = { canvas: "Canvas", video: "Video", audio: "Video", iframe: "Frame", frame: "Frame", portal: "Frame", fencedframe: "Frame", object: "Embed", embed: "Embed" };
  const SKIP = new Set(["script", "noscript", "template"]);
  const URL_ATTRS = new Set(["src", "href", "xlink:href", "poster", "background", "action", "formaction", "cite", "data"]);
  const FIELDS = new Set(["input", "textarea", "select"]);
  const OBSERVE = { childList: true, subtree: true, attributes: true, characterData: true };

  // Node ids. Synthetic nodes (a stylesheet's text, adopted stylesheets) use plain objects as keys.
  let nextId = 1;
  const ids = new WeakMap();
  const byId = new Map(); // id -> WeakRef
  const idOf = (n) => {
    let i = ids.get(n);
    if (!i) {
      i = nextId++;
      ids.set(n, i);
      byId.set(i, new WeakRef(n));
    }
    return i;
  };
  const lookup = (id) => {
    const r = byId.get(id);
    const n = r && r.deref();
    if (!n) byId.delete(id);
    return n;
  };
  const keys = new WeakMap();
  const keyOf = (o, name) => {
    let k = keys.get(o);
    if (!k) keys.set(o, (k = {}));
    return k[name] || (k[name] = {});
  };

  let sent = new WeakSet(); // nodes the client has
  const opaque = new WeakSet(); // holes and stylesheets: their children are not mirrored
  const linkForm = new WeakSet(); // stylesheets sent as <link> because their rules were unreadable
  const watched = new WeakSet(); // shadow roots being observed
  const holes = new Set(); // WeakRefs
  const sheets = new Set(); // WeakRefs to <style> and <link> elements
  const lateShadow = new Set(); // WeakRefs to custom elements sent before they had a shadow root
  const imgs = new Set(); // WeakRefs to <img>, to follow currentSrc
  const sigs = new WeakMap(); // stylesheet owner -> rule count when last sent
  const imgSrc = new WeakMap();
  const roots = new Set(); // WeakRefs to watched shadow roots, for adopted stylesheets

  const nsOf = (el) => (el.namespaceURI === SVG ? "Svg" : el.namespaceURI === MATH ? "MathMl" : "Html");

  const absUrl = (u, base) => {
    const t = (u || "").trim();
    if (!t || t[0] === "#" || /^data:/i.test(t)) return u;
    try {
      return new URL(t, base || document.baseURI).href;
    } catch {
      return u;
    }
  };
  const absCss = (css, base) =>
    css.replace(/url\(\s*(['"]?)([^'")]*)\1\s*\)/gi, (m, q, u) => (u ? `url("${absUrl(u, base).replace(/["\\\n]/g, "\\$&")}")` : m));

  // A stylesheet's rules as text, with readable @imports inlined. null when the
  // browser will not let us read it (cross-origin).
  function rulesText(sheet, depth) {
    let rules;
    try {
      rules = sheet.cssRules;
    } catch {
      return null;
    }
    if (!rules) return null;
    const base = sheet.href || document.baseURI;
    let out = "";
    for (const r of rules) {
      if (r.constructor.name === "CSSImportRule" || r.type === 3) {
        const t = depth < 4 && r.styleSheet ? rulesText(r.styleSheet, depth + 1) : null;
        const m = r.media && r.media.mediaText;
        if (t != null) out += m ? `@media ${m}{${t}}\n` : t;
        continue;
      }
      out += absCss(r.cssText, base) + "\n";
    }
    return out;
  }
  const sheetSig = (sheet) => {
    try {
      return sheet ? sheet.cssRules.length : -1;
    } catch {
      return -1;
    }
  };
  const isSheetLink = (el) => {
    const rel = (el.getAttribute("rel") || "").toLowerCase().split(/\s+/);
    return rel.includes("stylesheet") && !rel.includes("alternate");
  };

  function attrValue(el, name, tag) {
    let v = el.getAttribute(name);
    if (v == null) return null;
    if (URL_ATTRS.has(name)) v = absUrl(v);
    else if (name === "style") v = absCss(v, document.baseURI);
    if (tag === "input" && name === "value" && (el.type || "").toLowerCase() === "password") return null;
    return v;
  }

  function attrsOf(el, tag) {
    const out = [];
    for (const a of el.attributes) {
      const v = attrValue(el, a.name, tag);
      if (v != null) out.push([a.name, v]);
    }
    if (tag === "img") {
      const cur = el.currentSrc;
      if (cur) {
        const i = out.findIndex(([n]) => n === "src");
        if (i >= 0) out[i][1] = cur;
        else out.push(["src", cur]);
      }
      imgSrc.set(el, cur || el.getAttribute("src") || "");
      imgs.add(new WeakRef(el));
    }
    return out;
  }

  // A <style>, or a stylesheet <link>, as one <style> with its rules as text.
  function serSheet(el, tag) {
    opaque.add(el);
    sheets.add(new WeakRef(el));
    const text = el.sheet ? rulesText(el.sheet, 0) : null;
    const media = el.getAttribute("media");
    if (tag === "link" && text == null) {
      linkForm.add(el);
      const attrs = [["rel", "stylesheet"], ["href", absUrl(el.getAttribute("href"))]];
      if (media) attrs.push(["media", media]);
      return { Element: { id: idOf(el), tag: "link", ns: "Html", attrs, children: [], shadow: null } };
    }
    linkForm.delete(el);
    sigs.set(el, sheetSig(el.sheet));
    const attrs = [];
    if (media) attrs.push(["media", media]);
    if (tag === "style" && el.getAttribute("type")) attrs.push(["type", el.getAttribute("type")]);
    if (tag === "link") attrs.push(["data-rb-from", absUrl(el.getAttribute("href"))]);
    const t = text != null ? text : absCss(el.textContent, document.baseURI);
    return { Element: { id: idOf(el), tag: "style", ns: "Html", attrs, children: [{ Text: { id: idOf(keyOf(el, "text")), text: t } }], shadow: null } };
  }

  // Constructed stylesheets of a document or shadow root, as a <style> of our own.
  function adoptedText(root) {
    let t = "";
    for (const s of root.adoptedStyleSheets || []) t += rulesText(s, 0) || "";
    return t;
  }
  const adoptedSig = (root) => (root.adoptedStyleSheets || []).reduce((n, s) => n + sheetSig(s) + 1, 0);
  function serAdopted(root) {
    sigs.set(keyOf(root, "adopted"), adoptedSig(root));
    return {
      Element: {
        id: idOf(keyOf(root, "adopted")), tag: "style", ns: "Html", attrs: [["data-rb-adopted", ""]],
        children: [{ Text: { id: idOf(keyOf(root, "adoptedText")), text: adoptedText(root) } }], shadow: null,
      },
    };
  }

  function serShadow(root) {
    sent.add(root);
    watch(root);
    const kids = [serAdopted(root)];
    for (let c = root.firstChild; c; c = c.nextSibling) {
      const s = ser(c);
      if (s) kids.push(s);
    }
    return [idOf(root), kids];
  }

  function ser(n) {
    if (n.nodeType === 3) {
      sent.add(n);
      return { Text: { id: idOf(n), text: n.data } };
    }
    if (n.nodeType !== 1) return null; // comments, processing instructions
    const el = n;
    const ns = nsOf(el);
    const tag = el.localName;
    if (ns === "Html" && SKIP.has(tag)) return null;
    if (ns === "Svg" && tag === "script") return null;
    const id = idOf(el);
    sent.add(el);
    if (ns === "Html" && (tag === "style" || (tag === "link" && isSheetLink(el)))) return serSheet(el, tag);
    const attrs = attrsOf(el, ns === "Html" ? tag : "");
    const kind = ns === "Html" && HOLES[tag];
    if (kind) {
      const r = el.getBoundingClientRect();
      attrs.push(["data-rb-hole", kind], ["data-rb-w", String(Math.round(r.width))], ["data-rb-h", String(Math.round(r.height))]);
      opaque.add(el);
      holes.add(new WeakRef(el));
      return { Element: { id, tag, ns, attrs, children: [], shadow: null } };
    }
    const children = [];
    for (let c = el.firstChild; c; c = c.nextSibling) {
      const s = ser(c);
      if (s) children.push(s);
    }
    const shadow = el.shadowRoot ? serShadow(el.shadowRoot) : null;
    if (!shadow && tag.includes("-")) lateShadow.add(new WeakRef(el));
    if (ns === "Html" && FIELDS.has(tag)) values.add(el);
    if (el.scrollTop || el.scrollLeft) scrolls.add(el);
    return { Element: { id, tag, ns, attrs, children, shadow } };
  }

  // What changed since the last batch.
  let records = [];
  const values = new Set();
  const scrolls = new Set();
  const dirtySheets = new Set();
  const resends = new Set();
  let wantSnapshot = true;
  let lastHoles = "";
  let out = { snapshot: null, ops: [] };
  let waiter = null;
  let timer = 0;

  const observer = new MutationObserver((rs) => {
    for (const r of rs) records.push(r);
    schedule();
  });

  function watch(root) {
    if (watched.has(root)) return;
    watched.add(root);
    observer.observe(root, OBSERVE);
    if (root !== document) {
      roots.add(new WeakRef(root));
      for (const t of ["input", "change", "scroll"]) root.addEventListener(t, onEvent, { capture: true, passive: true });
    }
  }

  function onEvent(e) {
    const t = e.composedPath ? e.composedPath()[0] : e.target;
    if (e.type === "scroll") scrolls.add(t === document || t === document.documentElement ? document : t);
    else if (t && t.nodeType === 1) values.add(t);
    schedule();
  }
  const onResize = () => schedule();

  function schedule() {
    if (!timer) timer = setTimeout(flush, 16);
  }

  const parentOf = (n) => n.parentNode;
  // The stylesheet owner a mutation happened inside, if any.
  function sheetOwner(n) {
    for (let p = n, i = 0; p && i < 3; p = p.parentNode, i++) {
      if (p.nodeType === 1 && opaque.has(p) && (p.localName === "style" || p.localName === "link")) return p;
    }
    return null;
  }

  function snapshot() {
    const html = document.documentElement;
    if (!html) return false;
    sent = new WeakSet();
    records = [];
    observer.takeRecords();
    const root = ser(html);
    if (!root) return false;
    root.Element.children.push(serAdopted(document));
    out = { snapshot: { url: location.href, root }, ops: [] };
    scrolls.add(document);
    lastHoles = "";
    wantSnapshot = false;
    return true;
  }

  function valueOp(el) {
    const tag = el.localName;
    let value = "";
    if (tag === "select") value = String(el.selectedIndex);
    else if (tag === "input" && (el.type || "").toLowerCase() === "password") value = "*".repeat((el.value || "").length);
    else value = el.value == null ? "" : String(el.value);
    return { Value: { id: idOf(el), value, checked: !!el.checked } };
  }

  // Turn what happened since the last call into ops.
  function flush() {
    clearTimeout(timer);
    timer = 0;
    for (const r of observer.takeRecords()) records.push(r);
    if (wantSnapshot || !document.documentElement || !sent.has(document.documentElement)) {
      wantSnapshot = true;
      snapshot();
    }
    const ops = out.ops;
    const added = new Set();
    const attrs = new Map();
    const texts = new Set();
    for (const r of records) {
      const t = r.target;
      if (t === document && r.type === "childList") {
        // document.open(), or the <html> element replaced: start over.
        if ([...r.addedNodes, ...r.removedNodes].some((n) => n.nodeType === 1)) {
          wantSnapshot = true;
          records = [];
          return flush();
        }
        continue;
      }
      const owner = sheetOwner(t);
      if (owner && owner !== t) {
        dirtySheets.add(owner);
        continue;
      }
      if (r.type === "childList") {
        if (owner) {
          dirtySheets.add(owner);
          continue;
        }
        for (const n of r.removedNodes) {
          if (sent.has(n)) {
            ops.push({ Remove: { id: idOf(n) } });
            sent.delete(n);
          }
        }
        for (const n of r.addedNodes) added.add(n);
      } else if (r.type === "attributes") {
        if (owner) resends.add(owner);
        else {
          if (!attrs.has(t)) attrs.set(t, new Set());
          attrs.get(t).add(r.attributeName);
        }
      } else if (r.type === "characterData") texts.add(t);
    }
    records = [];

    for (const el of resends) {
      if (sent.has(el)) ops.push({ Remove: { id: idOf(el) } });
      sent.delete(el);
      added.add(el);
    }
    resends.clear();

    // New subtrees, outermost only, in document order, each before the next sibling the client has.
    const isAddedBelow = (n) => {
      for (let p = parentOf(n); p; p = parentOf(p)) if (added.has(p) && p.isConnected) return true;
      return false;
    };
    const fresh = [...added].filter((n) => n.isConnected && !sent.has(n) && !isAddedBelow(n));
    fresh.sort((a, b) => (a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1));
    for (const n of fresh) {
      const p = n.parentNode;
      if (!p || !sent.has(p) || opaque.has(p)) continue;
      let before = n.nextSibling;
      while (before && !sent.has(before)) before = before.nextSibling;
      const node = ser(n);
      if (node) ops.push({ Insert: { parent: idOf(p), before: before ? idOf(before) : null, node } });
    }

    for (const [el, names] of attrs) {
      if (!sent.has(el) || !el.isConnected) continue;
      const tag = el.namespaceURI === SVG || el.namespaceURI === MATH ? "" : el.localName;
      for (const name of names) ops.push({ Attr: { id: idOf(el), name, value: attrValue(el, name, tag) } });
      if (tag === "input" && names.has("type")) values.add(el);
    }
    for (const t of texts) if (sent.has(t) && t.isConnected && t.nodeType === 3) ops.push({ Text: { id: idOf(t), text: t.data } });

    for (const el of dirtySheets) {
      if (!sent.has(el) || !el.isConnected) continue;
      if (linkForm.has(el) || el.localName === "link") resends.add(el);
      else {
        sigs.set(el, sheetSig(el.sheet));
        const text = el.sheet ? rulesText(el.sheet, 0) : null;
        ops.push({ Text: { id: idOf(keyOf(el, "text")), text: text != null ? text : absCss(el.textContent, document.baseURI) } });
      }
    }
    dirtySheets.clear();
    if (resends.size) schedule();

    for (const el of values) if (sent.has(el) && el.isConnected && FIELDS.has(el.localName)) ops.push(valueOp(el));
    values.clear();
    for (const t of scrolls) {
      if (t === document) ops.push({ Scroll: { id: 0, x: scrollX, y: scrollY } });
      else if (sent.has(t) && t.isConnected) ops.push({ Scroll: { id: idOf(t), x: t.scrollLeft, y: t.scrollTop } });
    }
    scrolls.clear();

    const inView = [];
    for (const ref of holes) {
      const el = ref.deref();
      if (!el || !el.isConnected || !sent.has(el)) {
        if (!el || !el.isConnected) holes.delete(ref);
        continue;
      }
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0 && r.bottom > 0 && r.right > 0 && r.top < innerHeight && r.left < innerWidth) {
        inView.push({ id: idOf(el), kind: HOLES[el.localName], x: r.left, y: r.top, w: r.width, h: r.height });
      }
    }
    const h = JSON.stringify(inView);
    if (h !== lastHoles) {
      lastHoles = h;
      ops.push({ Holes: inView });
    }
    deliver();
  }

  function deliver() {
    if (waiter && (out.snapshot || out.ops.length)) {
      const w = waiter;
      waiter = null;
      const b = out;
      out = { snapshot: null, ops: [] };
      w(b);
    }
  }

  // Changes that fire no mutation: CSSOM rule edits, shadow roots attached after
  // the element was sent, responsive images picking a source, adopted stylesheets.
  let ticks = 0;
  function poll() {
    let changed = false;
    for (const ref of sheets) {
      const el = ref.deref();
      if (!el || !el.isConnected) {
        if (!el) sheets.delete(ref);
        continue;
      }
      if (!sent.has(el)) continue;
      if (linkForm.has(el) ? el.sheet && rulesText(el.sheet, 0) != null : sheetSig(el.sheet) !== sigs.get(el)) {
        dirtySheets.add(el);
        changed = true;
      }
    }
    for (const ref of lateShadow) {
      const el = ref.deref();
      if (!el || !el.isConnected) {
        if (!el) lateShadow.delete(ref);
        continue;
      }
      if (el.shadowRoot && sent.has(el)) {
        lateShadow.delete(ref);
        resends.add(el);
        changed = true;
      }
    }
    for (const ref of imgs) {
      const el = ref.deref();
      if (!el) {
        imgs.delete(ref);
        continue;
      }
      if (sent.has(el) && el.isConnected && el.currentSrc && el.currentSrc !== imgSrc.get(el)) {
        imgSrc.set(el, el.currentSrc);
        out.ops.push({ Attr: { id: idOf(el), name: "src", value: el.currentSrc } });
        changed = true;
      }
    }
    for (const root of [document, ...[...roots].map((r) => r.deref()).filter(Boolean)]) {
      const key = keyOf(root, "adopted");
      if (sent.has(root === document ? document.documentElement : root) && adoptedSig(root) !== sigs.get(key)) {
        sigs.set(key, adoptedSig(root));
        out.ops.push({ Text: { id: idOf(keyOf(root, "adoptedText")), text: adoptedText(root) } });
        changed = true;
      }
    }
    if (++ticks % 30 === 0) for (const [id, r] of byId) if (!r.deref()) byId.delete(id);
    if (changed) schedule();
  }

  const box = (n) => {
    if (n.nodeType === 1) return n.getBoundingClientRect();
    const r = document.createRange();
    r.selectNodeContents(n);
    return r.getBoundingClientRect();
  };
  const outside = (r) => r.bottom <= 0 || r.right <= 0 || r.top >= innerHeight || r.left >= innerWidth;

  const pollTimer = setInterval(poll, 300);
  watch(document);
  for (const t of ["input", "change", "scroll"]) document.addEventListener(t, onEvent, { capture: true, passive: true });
  addEventListener("resize", onResize, { passive: true });

  G.__rbMirror = {
    next() {
      flush();
      const b = out;
      if (b.snapshot || b.ops.length) {
        out = { snapshot: null, ops: [] };
        return Promise.resolve(b);
      }
      return new Promise((resolve) => (waiter = resolve));
    },
    rect(id) {
      const n = lookup(id);
      if (!n || !n.isConnected) return null;
      let r = box(n);
      if (outside(r)) {
        const el = n.nodeType === 1 ? n : n.parentElement;
        if (el) el.scrollIntoView({ block: "nearest", inline: "nearest" });
        r = box(n);
      }
      return { x: r.left, y: r.top, w: r.width, h: r.height };
    },
    scrollTo(id, x, y) {
      if (id === 0) return scrollTo({ left: x, top: y, behavior: "instant" });
      const el = lookup(id);
      if (el && el.nodeType === 1) el.scrollTo({ left: x, top: y, behavior: "instant" });
    },
    stop() {
      observer.disconnect();
      clearInterval(pollTimer);
      clearTimeout(timer);
      document.removeEventListener("input", onEvent, true);
      document.removeEventListener("change", onEvent, true);
      document.removeEventListener("scroll", onEvent, true);
      removeEventListener("resize", onResize);
      if (waiter) waiter({ snapshot: null, ops: [] });
      waiter = null;
      if (G.__rbMirror === api) delete G.__rbMirror;
    },
  };
  const api = G.__rbMirror;
})();
