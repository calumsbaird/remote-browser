//! Messages between the remote-browser host and its web client.
//!
//! Both sides are Rust: the host natively, the client compiled to WebAssembly.
//! Messages are encoded with postcard and carried by any [`ToHost`]/[`ToClient`]
//! byte transport (a local WebSocket today, HP2P later).
use serde::{Deserialize, Serialize};

pub mod mirror;

/// Bump when a message changes shape.
pub const VERSION: u16 = 3;

/// Keyboard and mouse modifier bits. The values match the Chrome DevTools Protocol.
pub mod mods {
    pub const ALT: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const META: u8 = 4;
    pub const SHIFT: u8 = 8;
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ToClient {
    Hello { version: u16 },
    /// One JPEG frame of the page. `width`/`height` are the page size in CSS pixels
    /// it was taken at, so the client can map pointer positions even mid-resize.
    /// The client sends [`ToHost::FrameAck`] once it has drawn it; until then the
    /// host sends no more frames.
    Frame {
        seq: u32,
        width: u32,
        height: u32,
        #[serde(with = "serde_bytes")]
        jpeg: Vec<u8>,
    },
    /// One picture of H.264 video (Annex-B, every NAL unit of the picture), sent instead of
    /// [`ToClient::Frame`] when the client said it can decode video. `codec` is the WebCodecs
    /// codec string, on key pictures. `width`/`height` are the page size in CSS pixels.
    Video {
        key: bool,
        codec: Option<String>,
        width: u32,
        height: u32,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// The page the client is looking at changed.
    Page { url: String, title: String, tabs: u32 },
    Error { message: String },
    /// Page mirroring, once the client has asked for it with [`ToHost::Mirror`].
    Mirror(mirror::Mirror),
    // Native tabs. New variants go at the end, so a host and a client of different versions
    // still understand each other's older messages and skip the newer ones.
    /// The remote tab this viewer shows, sent when it is bound ([`ToHost::Tab`]) and whenever
    /// it changes. `index` is its place in the tab's history, for the native back button.
    Tab { id: String, url: String, title: String, index: u32 },
    /// The page opened a new tab (a link with `target=_blank`, `window.open`): open a native
    /// tab for it, which binds to `id`.
    Opened { id: String, url: String },
    /// The remote tab this viewer showed was closed.
    Closed,
    /// Another native tab or device is being shown now, so this viewer gets no pictures until
    /// it is shown again or used.
    Idle,
    // Profiles: the host runs a browser for each profile that is open, each on a display of its
    // own, so tabs in different profiles are drawn and streamed at the same time.
    /// The host's profiles, the browsers installed and every open tab: sent when a viewer
    /// connects (which also tells the client the host knows profiles), and when asked
    /// ([`ToHost::Browsers`]).
    Browsers(Browsers),
    /// Which profile this viewer's tab is in, sent when it binds ([`ToHost::Open`],
    /// [`ToHost::Tab`]). `None`: it is in none, so the client shows its start page (the
    /// profile's browser was quit, or would not start). `default` is the host's default profile.
    Bound { profile: Option<String>, default: String },
    /// Something worth showing in the client's status line that is not an error, such as a
    /// browser starting.
    Status { message: String },
}

/// A profile: a browser's own folder of logins, history and settings. The host runs one browser
/// for each profile that is open.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Profile {
    pub name: String,
    /// The browser it runs in, as [`BrowserKind::id`]; empty for the host's own choice.
    pub browser: String,
    /// What to show for that browser, e.g. "Brave".
    pub label: String,
    pub running: bool,
    pub starting: bool,
    /// Unix seconds it was last opened; 0 for never.
    pub used: u64,
}

/// A browser installed on the host.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct BrowserKind {
    /// chrome, chromium, edge, brave or vivaldi.
    pub id: String,
    pub label: String,
}

/// An open remote tab.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct TabSummary {
    pub profile: String,
    pub id: String,
    pub url: String,
    pub title: String,
    /// A native tab shows it now.
    pub shown: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Browsers {
    pub profiles: Vec<Profile>,
    /// The profile a tab opens in when none is named.
    pub default: String,
    pub installed: Vec<BrowserKind>,
    pub tabs: Vec<TabSummary>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ToHost {
    /// First message. Size is the client's view in CSS pixels; `scale` is its devicePixelRatio.
    /// `video` says the client can decode H.264 ([`ToClient::Video`]).
    Hello { version: u16, width: u32, height: u32, scale: f32, video: bool },
    Resize { width: u32, height: u32, scale: f32 },
    FrameAck { seq: u32 },
    /// The client lost its place in the video (a decode error, or it joined late): send a key picture.
    NeedKeyframe,
    Mouse(Mouse),
    Key(Key),
    /// Insert text as if typed (paste, mobile keyboards, IME).
    Text { text: String },
    Navigate { url: String },
    Go(NavAction),
    /// Send a fresh frame now (the client is showing pixels again after the mirror).
    Refresh,
    /// Start or stop mirroring the page.
    Mirror { on: bool },
    /// A pointer event on a mirrored node. `ox`/`oy` is the offset in CSS pixels from
    /// the node's top left corner; the host turns it into a position on the real page.
    MirrorMouse { node: mirror::NodeId, ox: f32, oy: f32, mouse: Mouse },
    /// The client scrolled the mirror; scroll the real page to match.
    MirrorScroll { node: mirror::NodeId, x: f32, y: f32 },
    /// Ask for a resource the page loaded (image, font, stylesheet).
    MirrorFetch { url: String },
    // Native tabs: each native tab of the client shows one remote tab. Sent before
    // [`ToHost::Hello`], and again to bind to another tab. A host that predates these skips them.
    /// Which remote tab to show: `id` from an earlier [`ToClient::Tab`] (kept by the native tab
    /// across reloads), else a new tab at `url`, else the most recent tab no viewer shows.
    /// `visible`: the native tab is on screen.
    Tab { id: Option<String>, url: Option<String>, visible: bool },
    /// The native tab was shown or hidden. The shown one gets the pictures.
    Visible { on: bool },
    /// Go to entry `index` of the tab's history (the native back and forward buttons).
    History { index: u32 },
    // Profiles. A host that predates these skips them.
    /// [`ToHost::Tab`], in a profile: its browser starts if it is not running. `profile: None`
    /// is the profile that has the tab `id`, else the default one.
    Open { profile: Option<String>, id: Option<String>, url: Option<String>, visible: bool },
    /// Send [`ToClient::Browsers`].
    Browsers,
    /// Make a profile. `browser`: a [`BrowserKind::id`], or empty for the host's own choice.
    NewProfile { name: String, browser: String },
    /// Open tabs in this profile when none is named.
    SetDefault { profile: String },
    /// Stop a profile's browser. Its tabs go with it, as when a browser is quit.
    Quit { profile: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum MouseKind {
    Move,
    Down,
    Up,
    Wheel,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Button {
    None,
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

impl Button {
    /// From a DOM `MouseEvent.button`.
    pub fn from_dom(b: i16) -> Self {
        match b {
            0 => Button::Left,
            1 => Button::Middle,
            2 => Button::Right,
            3 => Button::Back,
            4 => Button::Forward,
            _ => Button::None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Mouse {
    pub kind: MouseKind,
    /// Page position in CSS pixels.
    pub x: f32,
    pub y: f32,
    pub button: Button,
    /// Pressed buttons, as DOM `MouseEvent.buttons` (same bits as CDP).
    pub buttons: u8,
    pub clicks: u8,
    pub mods: u8,
    pub dx: f32,
    pub dy: f32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Key {
    pub down: bool,
    /// DOM `KeyboardEvent.key`, `.code` and `.keyCode`.
    pub key: String,
    pub code: String,
    pub key_code: u32,
    pub mods: u8,
    pub repeat: bool,
    /// Text the key types, if any. See [`key_text`].
    pub text: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum NavAction {
    Back,
    Forward,
    Reload,
    Stop,
}

pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    postcard::to_allocvec(m).expect("encoding to a Vec cannot fail")
}

pub fn decode<'a, T: Deserialize<'a>>(b: &'a [u8]) -> Result<T, postcard::Error> {
    postcard::from_bytes(b)
}

/// Largest message a viewer may send on a stream transport (HP2P), as on the WebSocket.
pub const MAX_FRAME: usize = 1 << 20;

/// A message for a stream transport (HP2P): its length as a little-endian u32, then the
/// message as [`encode`] makes it. A WebSocket keeps message boundaries itself and needs no frame.
pub fn frame<T: Serialize>(m: &T) -> Vec<u8> {
    let body = encode(m);
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// The text a key press types on the host, if any.
pub fn key_text(key: &str, mods: u8) -> Option<String> {
    if mods & (mods::CTRL | mods::META) != 0 {
        return None;
    }
    match key {
        "Enter" => Some("\r".into()),
        k if k.chars().count() == 1 => Some(k.into()),
        _ => None,
    }
}

/// On a Mac client, Command does what Ctrl does on the Linux host.
pub fn host_mods(mods: u8, client_is_mac: bool) -> u8 {
    if client_is_mac && mods & mods::META != 0 {
        (mods & !mods::META) | mods::CTRL
    } else {
        mods
    }
}

/// Turn what was typed in the address bar into a URL: a URL as is, something that
/// looks like a host gets https://, anything else becomes a search.
pub fn fixup_url(input: &str) -> String {
    let s = input.trim();
    if s.is_empty() {
        return "about:blank".into();
    }
    let lower = s.to_ascii_lowercase();
    if ["http://", "https://", "about:", "chrome://", "file://", "data:"].iter().any(|p| lower.starts_with(p)) {
        return s.into();
    }
    let host = s.split(['/', '?', '#']).next().unwrap_or("");
    let looks_like_host = !s.contains(char::is_whitespace)
        && (host.contains('.') || host.starts_with("localhost"))
        && !host.starts_with('.')
        && !host.ends_with('.');
    if looks_like_host {
        return format!("https://{s}");
    }
    let mut q = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => q.push(b as char),
            b' ' => q.push('+'),
            _ => q.push_str(&format!("%{b:02X}")),
        }
    }
    format!("https://duckduckgo.com/?q={q}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let m = ToClient::Frame { seq: 7, width: 800, height: 600, jpeg: vec![1, 2, 3] };
        assert_eq!(decode::<ToClient>(&encode(&m)).unwrap(), m);
        let k = ToHost::Key(Key { down: true, key: "a".into(), code: "KeyA".into(), key_code: 65, mods: 0, repeat: false, text: Some("a".into()) });
        assert_eq!(decode::<ToHost>(&encode(&k)).unwrap(), k);
    }

    #[test]
    fn tab_messages_keep_older_ones_where_they_were() {
        // Older hosts and clients still read these: their place in the enum must not move.
        assert_eq!(encode(&ToHost::Navigate { url: String::new() })[0], 7);
        assert_eq!(encode(&ToHost::MirrorFetch { url: String::new() })[0], 13);
        assert_eq!(encode(&ToClient::Mirror(mirror::Mirror::Stopped { reason: String::new() }))[0], 5);
        for m in [ToHost::Tab { id: Some("T".into()), url: None, visible: true }, ToHost::Visible { on: false }, ToHost::History { index: 2 }] {
            assert_eq!(decode::<ToHost>(&encode(&m)).unwrap(), m);
        }
        for m in [ToClient::Tab { id: "T".into(), url: "https://x.test/".into(), title: "x".into(), index: 1 }, ToClient::Opened { id: "U".into(), url: String::new() }, ToClient::Closed, ToClient::Idle] {
            assert_eq!(decode::<ToClient>(&encode(&m)).unwrap(), m);
        }
    }

    #[test]
    fn profile_messages_come_after_the_tab_ones() {
        assert_eq!(encode(&ToHost::History { index: 0 })[0], 16);
        assert_eq!(encode(&ToHost::Browsers)[0], 18);
        assert_eq!(encode(&ToClient::Idle)[0], 9);
        assert_eq!(encode(&ToClient::Status { message: String::new() })[0], 12);
        let b = Browsers {
            profiles: vec![Profile { name: "Work".into(), browser: "brave".into(), label: "Brave".into(), running: true, starting: false, used: 5 }],
            default: "Work".into(),
            installed: vec![BrowserKind { id: "brave".into(), label: "Brave".into() }],
            tabs: vec![TabSummary { profile: "Work".into(), id: "T".into(), url: "https://x.test/".into(), title: "x".into(), shown: false }],
        };
        for m in [ToClient::Browsers(b), ToClient::Bound { profile: Some("Work".into()), default: "Default".into() }, ToClient::Bound { profile: None, default: String::new() }] {
            assert_eq!(decode::<ToClient>(&encode(&m)).unwrap(), m);
        }
        for m in [
            ToHost::Open { profile: Some("Work".into()), id: None, url: Some("https://x.test/".into()), visible: true },
            ToHost::NewProfile { name: "Work".into(), browser: "brave".into() },
            ToHost::SetDefault { profile: "Work".into() },
            ToHost::Quit { profile: "Work".into() },
        ] {
            assert_eq!(decode::<ToHost>(&encode(&m)).unwrap(), m);
        }
    }

    #[test]
    fn mirror_roundtrip() {
        use mirror::*;
        let root = MNode::Element {
            id: 1,
            tag: "html".into(),
            ns: Ns::Html,
            attrs: vec![("lang".into(), "en".into())],
            children: vec![MNode::Text { id: 2, text: "hi".into() }],
            shadow: Some((3, vec![])),
        };
        let m = ToClient::Mirror(Mirror::Snapshot { doc: 1, url: "https://x.test/".into(), root });
        assert_eq!(decode::<ToClient>(&encode(&m)).unwrap(), m);
        let m = ToClient::Mirror(Mirror::Ops {
            doc: 1,
            ops: vec![
                Op::Remove { id: 2 },
                Op::Attr { id: 1, name: "class".into(), value: None },
                Op::Scroll { id: VIEWPORT, x: 0.0, y: 10.5 },
                Op::Holes(vec![Hole { id: 4, kind: HoleKind::Canvas, x: 1.0, y: 2.0, w: 3.0, h: 4.0 }]),
            ],
        });
        assert_eq!(decode::<ToClient>(&encode(&m)).unwrap(), m);
        let mouse = Mouse { kind: MouseKind::Down, x: 0.0, y: 0.0, button: Button::Left, buttons: 1, clicks: 1, mods: 0, dx: 0.0, dy: 0.0 };
        let m = ToHost::MirrorMouse { node: 9, ox: 1.5, oy: 2.5, mouse };
        assert_eq!(decode::<ToHost>(&encode(&m)).unwrap(), m);
    }

    /// The capture script hands the host JSON in serde's default shape for these
    /// types. This pins that shape; host/tests/capture.test.mjs checks the script's side.
    #[test]
    fn capture_json_contract() {
        use mirror::*;
        let json = r#"{
            "snapshot": { "url": "https://x.test/", "root": { "Element": { "id": 1, "tag": "html", "ns": "Html",
                "attrs": [["lang", "en"]], "shadow": null, "children": [
                    { "Element": { "id": 2, "tag": "svg", "ns": "Svg", "attrs": [], "shadow": null, "children": [] } },
                    { "Element": { "id": 3, "tag": "x-card", "ns": "Html", "attrs": [], "shadow": [4, [{ "Text": { "id": 5, "text": "in shadow" } }]], "children": [] } }
                ] } } },
            "ops": [
                { "Insert": { "parent": 1, "before": null, "node": { "Text": { "id": 6, "text": "x" } } } },
                { "Insert": { "parent": 1, "before": 6, "node": { "Text": { "id": 7, "text": "y" } } } },
                { "Remove": { "id": 6 } },
                { "Attr": { "id": 1, "name": "class", "value": null } },
                { "Attr": { "id": 1, "name": "lang", "value": "fr" } },
                { "Text": { "id": 7, "text": "z" } },
                { "Value": { "id": 3, "value": "abc", "checked": false } },
                { "Scroll": { "id": 0, "x": 0, "y": 120.5 } },
                { "Holes": [{ "id": 2, "kind": "Canvas", "x": 0, "y": 0, "w": 10, "h": 10 }] }
            ]
        }"#;
        let b: Batch = serde_json::from_str(json).unwrap();
        assert_eq!(b.ops.len(), 9);
        assert_eq!(b.snapshot.unwrap().root.id(), 1);
        let empty: Batch = serde_json::from_str(r#"{"snapshot": null}"#).unwrap();
        assert!(empty.ops.is_empty());
    }

    #[test]
    fn frame_bytes_are_compact() {
        let m = ToClient::Frame { seq: 1, width: 1, height: 1, jpeg: vec![0; 1000] };
        assert!(encode(&m).len() < 1010);
    }

    #[test]
    fn text() {
        assert_eq!(key_text("a", 0).as_deref(), Some("a"));
        assert_eq!(key_text("A", mods::SHIFT).as_deref(), Some("A"));
        assert_eq!(key_text("a", mods::CTRL), None);
        assert_eq!(key_text("Enter", 0).as_deref(), Some("\r"));
        assert_eq!(key_text("ArrowLeft", 0), None);
    }

    #[test]
    fn mac() {
        assert_eq!(host_mods(mods::META | mods::SHIFT, true), mods::CTRL | mods::SHIFT);
        assert_eq!(host_mods(mods::META, false), mods::META);
    }

    #[test]
    fn urls() {
        assert_eq!(fixup_url("example.com"), "https://example.com");
        assert_eq!(fixup_url("http://x.y/a"), "http://x.y/a");
        assert_eq!(fixup_url("localhost:3000/a"), "https://localhost:3000/a");
        assert_eq!(fixup_url("rust wasm"), "https://duckduckgo.com/?q=rust+wasm");
        assert_eq!(fixup_url("c++"), "https://duckduckgo.com/?q=c%2B%2B");
    }
}
