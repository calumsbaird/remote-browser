//! Messages between the remote-browser host and its web client.
//!
//! Both sides are Rust: the host natively, the client compiled to WebAssembly.
//! Messages are encoded with postcard and carried by any [`ToHost`]/[`ToClient`]
//! byte transport (a local WebSocket today, HP2P later).
use serde::{Deserialize, Serialize};

/// Bump when a message changes shape.
pub const VERSION: u16 = 1;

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
    /// The page the client is looking at changed.
    Page { url: String, title: String, tabs: u32 },
    Error { message: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ToHost {
    /// First message. Size is the client's view in CSS pixels; `scale` is its devicePixelRatio.
    Hello { version: u16, width: u32, height: u32, scale: f32 },
    Resize { width: u32, height: u32, scale: f32 },
    FrameAck { seq: u32 },
    Mouse(Mouse),
    Key(Key),
    /// Insert text as if typed (paste, mobile keyboards, IME).
    Text { text: String },
    Navigate { url: String },
    Go(NavAction),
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
