// Tests for host/src/capture.js in a simulated DOM.
//
//   npm install --no-save jsdom   (once, anywhere on NODE_PATH or next to this repo)
//   node --test host/tests/capture.test.mjs
//
// jsdom has no layout, so sizes and positions are zero here; real Chrome runs
// are in host/README.md. These pin what the script sends and the JSON shape that
// rb_proto::mirror expects (see capture_json_contract in proto).
import { test as nodeTest, after } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
let JSDOM;
try {
  ({ JSDOM } = require("jsdom"));
} catch {
  ({ JSDOM } = require(require.resolve("jsdom", { paths: [process.cwd(), ...(process.env.NODE_PATH || "").split(":")] })));
}
const SOURCE = readFileSync(new URL("../src/capture.js", import.meta.url), "utf8");

const windows = [];
after(() => windows.forEach((w) => w.close()));
const test = (name, f) => nodeTest(name, { timeout: 5000 }, f);

function page(html, url = "https://site.test/dir/page.html") {
  const dom = new JSDOM(html, { url, runScripts: "outside-only", pretendToBeVisual: true });
  const w = dom.window;
  windows.push(w);
  w.eval(SOURCE);
  return { w, d: w.document, m: w.__rbMirror };
}

// The shapes of rb_proto::mirror, as serde writes them.
const KEYS = {
  Insert: ["before", "node", "parent"],
  Remove: ["id"],
  Attr: ["id", "name", "value"],
  Text: ["id", "text"],
  Value: ["checked", "id", "value"],
  Scroll: ["id", "x", "y"],
};
function checkNode(n) {
  const [k] = Object.keys(n);
  assert.equal(Object.keys(n).length, 1);
  const v = n[k];
  if (k === "Text") {
    assert.deepEqual(Object.keys(v).sort(), ["id", "text"]);
    assert.equal(typeof v.text, "string");
  } else {
    assert.equal(k, "Element");
    assert.deepEqual(Object.keys(v).sort(), ["attrs", "children", "id", "ns", "shadow", "tag"]);
    assert.ok(["Html", "Svg", "MathMl"].includes(v.ns));
    for (const a of v.attrs) assert.ok(Array.isArray(a) && a.length === 2 && typeof a[1] === "string", JSON.stringify(a));
    v.children.forEach(checkNode);
    if (v.shadow) v.shadow[1].forEach(checkNode);
  }
  assert.ok(Number.isInteger(v.id) && v.id > 0);
}
function checkBatch(b) {
  assert.deepEqual(Object.keys(b).sort(), ["ops", "snapshot"]);
  if (b.snapshot) {
    assert.equal(typeof b.snapshot.url, "string");
    checkNode(b.snapshot.root);
  }
  for (const op of b.ops) {
    const [k] = Object.keys(op);
    if (k === "Holes") {
      assert.ok(Array.isArray(op.Holes));
      continue;
    }
    assert.deepEqual(Object.keys(op[k]).sort(), KEYS[k], k);
    if (k === "Insert") checkNode(op.Insert.node);
  }
  // It goes through CDP as JSON; compare as plain objects from here on.
  return JSON.parse(JSON.stringify(b));
}
const next = async (m) => checkBatch(await m.next());

function find(n, pred) {
  if (pred(n)) return n;
  const v = n.Element;
  if (!v) return null;
  for (const c of [...v.children, ...(v.shadow ? v.shadow[1] : [])]) {
    const f = find(c, pred);
    if (f) return f;
  }
  return null;
}
const el = (root, tag) => find(root, (n) => n.Element && n.Element.tag === tag)?.Element;
const attr = (e, name) => e.attrs.find(([n]) => n === name)?.[1];

test("snapshot leaves out scripts and makes URLs absolute", async () => {
  const { m } = page(`<!doctype html><html lang="en"><head><title>T</title><script>x()</script><style>a{background:url(bg.png)}</style></head>
    <body><p class="x">Hello <b>there</b></p><img src="../i.png" onerror="x()"><a href="/next">n</a><noscript>no</noscript><!-- c --></body></html>`);
  const b = await next(m);
  assert.ok(b.snapshot);
  const root = b.snapshot.root;
  assert.equal(root.Element.tag, "html");
  assert.equal(el(root, "script"), undefined);
  assert.equal(el(root, "noscript"), undefined);
  assert.equal(attr(el(root, "img"), "src"), "https://site.test/i.png");
  assert.equal(attr(el(root, "img"), "onerror"), "x()", "the client's sanitizer drops handlers; the capture sends attributes as they are");
  assert.equal(attr(el(root, "a"), "href"), "https://site.test/next");
  const style = el(root, "style");
  assert.match(style.children[0].Text.text, /url\("https:\/\/site\.test\/dir\/bg\.png"\)/);
  assert.ok(find(root, (n) => n.Text && n.Text.text === "Hello "));
  assert.ok(b.ops.some((o) => o.Scroll && o.Scroll.id === 0), "page scroll position");
});

test("holes keep the element, not its content", async () => {
  const { m } = page(`<body><canvas width="300" height="150">fallback</canvas><iframe src="https://other.test/"></iframe><video src="v.mp4"></video></body>`);
  const root = (await next(m)).snapshot.root;
  const c = el(root, "canvas");
  assert.equal(attr(c, "data-rb-hole"), "Canvas");
  assert.deepEqual(c.children, []);
  assert.equal(attr(el(root, "iframe"), "data-rb-hole"), "Frame");
  assert.equal(attr(el(root, "video"), "data-rb-hole"), "Video");
});

test("mutations come as ops in order", async () => {
  const { d, m } = page(`<body><ul id="l"><li id="c">c</li></ul><p id="p" class="a">old</p></body>`);
  const snap = (await next(m)).snapshot.root;
  const ul = find(snap, (n) => n.Element && attr(n.Element, "id") === "l").Element;
  const c = ul.children[0].Element;

  const l = d.getElementById("l");
  const a = d.createElement("li");
  a.textContent = "a";
  const b2 = d.createElement("li");
  b2.textContent = "b";
  l.insertBefore(a, l.firstChild);
  l.insertBefore(b2, d.getElementById("c"));
  d.getElementById("p").className = "b";
  d.getElementById("p").firstChild.data = "new";
  const b = await next(m);
  const inserts = b.ops.filter((o) => o.Insert).map((o) => o.Insert);
  assert.equal(inserts.length, 2);
  // Both go before "c", which the client has; "a" first, so the order comes out a, b, c.
  assert.deepEqual(inserts.map((i) => [i.parent, i.before]), [[ul.id, c.id], [ul.id, c.id]]);
  assert.equal(inserts[0].node.Element.children[0].Text.text, "a");
  assert.ok(b.ops.some((o) => o.Attr && o.Attr.name === "class" && o.Attr.value === "b"));
  assert.ok(b.ops.some((o) => o.Text && o.Text.text === "new"));

  d.getElementById("c").remove();
  d.getElementById("p").removeAttribute("class");
  const r = await next(m);
  assert.ok(r.ops.some((o) => o.Remove && o.Remove.id === c.id));
  assert.ok(r.ops.some((o) => o.Attr && o.Attr.name === "class" && o.Attr.value === null));
});

test("a node added and removed in one batch is not sent", async () => {
  const { d, m } = page(`<body><div id="x"></div></body>`);
  await next(m);
  const t = d.createElement("span");
  d.getElementById("x").append(t);
  t.remove();
  d.getElementById("x").title = "y";
  const b = await next(m);
  assert.equal(b.ops.filter((o) => o.Insert || o.Remove).length, 0);
});

test("a moved node is removed and inserted again", async () => {
  const { d, m } = page(`<body><div id="a"><i id="i">i</i></div><div id="b"></div></body>`);
  await next(m);
  d.getElementById("b").append(d.getElementById("i"));
  const b = await next(m);
  const kinds = b.ops.filter((o) => o.Insert || o.Remove).map((o) => Object.keys(o)[0]);
  assert.deepEqual(kinds, ["Remove", "Insert"]);
});

test("form values, with passwords masked", async () => {
  const { d, w, m } = page(`<body><input id="u" value="me"><input id="pw" type="password" value="secret"><select id="s"><option>a<option>b</select></body>`);
  const first = await next(m);
  const pwEl = find(first.snapshot.root, (n) => n.Element && attr(n.Element, "id") === "pw").Element;
  assert.equal(attr(pwEl, "value"), undefined, "a password's value attribute is not sent");
  const pwVal = first.ops.find((o) => o.Value && o.Value.id === pwEl.id).Value;
  assert.equal(pwVal.value, "******");
  const u = d.getElementById("u");
  u.value = "typed";
  u.dispatchEvent(new w.Event("input", { bubbles: true }));
  d.getElementById("s").selectedIndex = 1;
  d.getElementById("s").dispatchEvent(new w.Event("change", { bubbles: true }));
  const b = await next(m);
  const vals = b.ops.filter((o) => o.Value).map((o) => o.Value.value);
  assert.ok(vals.includes("typed"));
  assert.ok(vals.includes("1"), "a select sends its selected index");
  assert.ok(!JSON.stringify(b).includes("secret"));
});

test("stylesheet edits through the CSSOM are picked up", async () => {
  const { d, m } = page(`<head><style id="s"></style></head><body></body>`);
  const root = (await next(m)).snapshot.root;
  const textId = el(root, "style").children[0].Text.id;
  d.getElementById("s").sheet.insertRule(".x{color:red}", 0);
  const b = await new Promise((res) => setTimeout(async () => res(await next(m)), 400));
  const op = b.ops.find((o) => o.Text && o.Text.id === textId);
  assert.ok(op, JSON.stringify(b.ops));
  assert.match(op.Text.text, /\.x/);
});

test("rect and scrollTo find nodes by id", async () => {
  const { m, w } = page(`<body><p id="p">x</p></body>`);
  let scrolled = 0;
  w.Element.prototype.scrollIntoView = () => scrolled++; // jsdom has no layout
  w.scrollTo = () => {};
  const root = (await next(m)).snapshot.root;
  const p = find(root, (n) => n.Element && n.Element.tag === "p").Element;
  assert.deepEqual(Object.keys(m.rect(p.id)).sort(), ["h", "w", "x", "y"]);
  assert.equal(scrolled, 1, "a node out of view (all of them, in jsdom) is scrolled into view");
  assert.equal(m.rect(999999), null);
  m.scrollTo(0, 0, 10);
});

test("next waits for news, and stop releases it", async () => {
  const { d, m, w } = page(`<body><div id="x"></div></body>`);
  await next(m);
  const pending = m.next();
  d.getElementById("x").textContent = "later";
  const b = checkBatch(await pending);
  assert.ok(b.ops.some((o) => o.Insert));
  const waiting = m.next();
  m.stop();
  assert.equal(JSON.stringify(await waiting), JSON.stringify({ snapshot: null, ops: [] }));
  assert.equal(w.__rbMirror, undefined);
});

test("running it again replaces the old instance", async () => {
  const { w } = page(`<body></body>`);
  const old = w.__rbMirror;
  w.eval(SOURCE);
  assert.notEqual(w.__rbMirror, old);
  const b = await next(w.__rbMirror);
  assert.ok(b.snapshot);
});

test("open shadow roots are mirrored, also ones attached later", async () => {
  const { d, m } = page(`<body><x-a id="a"></x-a><x-b id="b"></x-b></body>`);
  const a = d.getElementById("a");
  a.attachShadow({ mode: "open" }).innerHTML = "<span>inside</span>";
  const root = (await next(m)).snapshot.root;
  const xa = el(root, "x-a");
  assert.ok(xa.shadow, "shadow root sent");
  assert.equal(attr(xa.shadow[1][0].Element, "data-rb-adopted"), "", "its adopted stylesheets come first");
  assert.ok(find(root, (n) => n.Text && n.Text.text === "inside"));
  const xb = el(root, "x-b");
  assert.equal(xb.shadow, null);

  // A custom element upgrading attaches its shadow root with no mutation to see.
  d.getElementById("b").attachShadow({ mode: "open" }).innerHTML = "<i>late</i>";
  const b = await new Promise((res) => setTimeout(async () => res(await next(m)), 400));
  const kinds = b.ops.filter((o) => o.Insert || o.Remove).map((o) => Object.keys(o)[0]);
  assert.deepEqual(kinds, ["Remove", "Insert"]);
  assert.ok(b.ops.find((o) => o.Insert).Insert.node.Element.shadow);

  // Changes inside a shadow root are seen too.
  a.shadowRoot.querySelector("span").textContent = "changed";
  const c = await next(m);
  assert.ok(c.ops.some((o) => o.Insert && JSON.stringify(o).includes("changed")), JSON.stringify(c.ops));
});
