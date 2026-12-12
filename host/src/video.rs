//! Video of the private Wayland display: the compositor's output encoded as H.264.
//!
//! The encoder runs on a thread of its own. It takes the compositor's latest frame each
//! time there is a new one, so a slow encoder or link skips pictures rather than falling
//! behind. It encodes on the GPU where it can: VA-API on Intel and AMD ([`vaapi`]), NVENC
//! on Nvidia ([`nvenc`]). OpenH264, in software, is the fallback that always works.
//! [`AuSplitter`] cuts what an encoder writes into access units (one picture each) for the client.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use openh264::encoder::{BitRate, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode, UsageType, VuiConfig};
use openh264::formats::YUVSlices;
use openh264::OpenH264API;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::compositor::{Compositor, Frame, Frames};

mod h264;
mod nvenc;
#[allow(clippy::all)]
mod nvenc_sys;
mod vaapi;
#[allow(clippy::all)]
mod va_sys;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    /// VA-API on this render node (Intel, AMD).
    Vaapi(PathBuf),
    /// NVENC on the first Nvidia GPU.
    Nvenc,
    Software,
}

/// What the encoder sends the driver. `gen` tells apart encoders that have since been replaced.
#[derive(Debug)]
pub enum Out {
    Picture { gen: u64, au: Au },
    /// The encoder stopped. `pictures` is how many it produced.
    Ended { gen: u64, pictures: u64 },
}

/// One access unit: every NAL unit of one picture, start codes included.
#[derive(Debug, Clone, PartialEq)]
pub struct Au {
    pub key: bool,
    /// The WebCodecs codec string from the stream's SPS, e.g. avc1.42c01f. Set on key pictures.
    pub codec: Option<String>,
    pub data: Vec<u8>,
}

/// The codecs to try, best first: the GPU the compositor draws on, the machine's other GPUs,
/// then software. `RB_ENCODER` (software, vaapi or nvenc) narrows the choice.
pub fn codecs(c: &Compositor) -> Vec<Codec> {
    let mut nodes = crate::display::render_nodes();
    if let Some(g) = &c.gpu {
        nodes.sort_by_key(|n| n != g);
    }
    let mut v = vec![];
    for n in nodes {
        let codec = if gpu_vendor(&n) == Some(NVIDIA) { Codec::Nvenc } else { Codec::Vaapi(n) };
        if !v.contains(&codec) {
            v.push(codec);
        }
    }
    v.push(Codec::Software);
    match std::env::var("RB_ENCODER").as_deref() {
        Ok("software") => v.retain(|c| *c == Codec::Software),
        Ok("vaapi") => v.retain(|c| matches!(c, Codec::Vaapi(_))),
        Ok("nvenc") => v.retain(|c| *c == Codec::Nvenc),
        _ => {}
    }
    v
}

const NVIDIA: u32 = 0x10de;

/// The PCI vendor of a render node's GPU.
fn gpu_vendor(node: &Path) -> Option<u32> {
    let name = node.file_name()?.to_str()?;
    let v = std::fs::read_to_string(format!("/sys/class/drm/{name}/device/vendor")).ok()?;
    u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
}

pub fn available() -> bool {
    true
}

/// A running encoder. Dropping it stops it.
pub struct Encoder {
    stop: Arc<AtomicBool>,
    frames: Arc<Frames>,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.frames.wake();
    }
}

impl Encoder {
    pub fn start(c: &Arc<Compositor>, codec: &Codec, gen: u64, out: mpsc::Sender<Out>) -> Result<Encoder> {
        let stop = Arc::new(AtomicBool::new(false));
        let (frames, s, codec2) = (c.frames.clone(), stop.clone(), codec.clone());
        std::thread::Builder::new().name("encoder".into()).spawn(move || {
            let mut pictures = 0;
            if let Err(e) = encode(&codec2, &frames, &s, gen, &out, &mut pictures) {
                warn!("video encoder: {e:#}");
            }
            debug!(gen, pictures, "video encoder ended");
            let _ = out.blocking_send(Out::Ended { gen, pictures });
        })?;
        info!(?codec, "video encoder started");
        Ok(Encoder { stop, frames: c.frames.clone() })
    }
}

/// Bits a second to aim for: enough for sharp text at desktop sizes.
const BITRATE: u32 = 8_000_000;
/// Pictures between key pictures. A viewer that falls behind gets one sooner, as the encoder restarts.
const IDR_PERIOD: u32 = 600;

fn config() -> EncoderConfig {
    let threads = std::thread::available_parallelism().map(|n| n.get().min(4)).unwrap_or(1) as u16;
    EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(BITRATE))
        .max_frame_rate(FrameRate::from_hz(60.0))
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(IDR_PERIOD))
        .num_threads(threads)
        .vui(VuiConfig::bt709())
}

/// One open encoder, for one picture size. One at a time, so its size does not matter.
#[allow(clippy::large_enum_variant)]
enum Backend {
    Software(openh264::encoder::Encoder, I420),
    Vaapi(vaapi::Encoder),
    Nvenc(nvenc::Encoder),
}

impl Backend {
    fn open(codec: &Codec, w: usize, h: usize) -> Result<Backend> {
        Ok(match codec {
            Codec::Software => Backend::Software(
                openh264::encoder::Encoder::with_api_config(OpenH264API::from_source(), config()).map_err(|e| anyhow!("OpenH264: {e}"))?,
                I420::default(),
            ),
            Codec::Vaapi(node) => Backend::Vaapi(vaapi::Encoder::new(node, w as u32, h as u32)?),
            Codec::Nvenc => Backend::Nvenc(nvenc::Encoder::new(w as u32, h as u32)?),
        })
    }

    /// Encode the top-left `w`×`h` pixels of a frame into `bits`.
    fn encode(&mut self, f: &Frame, w: usize, h: usize, bits: &mut Vec<u8>) -> Result<()> {
        bits.clear();
        match self {
            Backend::Software(e, yuv) => {
                yuv.read(f, w, h);
                let src = YUVSlices::new((&yuv.y, &yuv.u, &yuv.v), (w, h), (w, w / 2, w / 2));
                e.encode(&src).map_err(|e| anyhow!("OpenH264: {e}"))?.write_vec(bits);
            }
            Backend::Vaapi(e) => *bits = e.encode(&cropped(f, w, h))?,
            Backend::Nvenc(e) => *bits = e.encode(&cropped(f, w, h))?,
        }
        Ok(())
    }
}

/// The top-left `w`×`h` pixels of a frame: all of it, unless its width or height is odd.
fn cropped(f: &Frame, w: usize, h: usize) -> Frame {
    if (f.width as usize, f.height as usize) == (w, h) {
        return f.clone();
    }
    let mut bgra = Vec::with_capacity(w * h * 4);
    for row in f.bgra.chunks_exact(f.width as usize * 4).take(h) {
        bgra.extend_from_slice(&row[..w * 4]);
    }
    Frame { seq: f.seq, width: w as u32, height: h as u32, bgra: Arc::new(bgra) }
}

fn encode(codec: &Codec, frames: &Frames, stop: &AtomicBool, gen: u64, out: &mpsc::Sender<Out>, pictures: &mut u64) -> Result<()> {
    let mut seq = 0;
    // A new encoder starts with a key picture, so one is made for each picture size.
    let mut enc: Option<(Backend, usize, usize)> = None;
    let mut split = AuSplitter::default();
    let mut bits = vec![];
    while !stop.load(Ordering::Relaxed) {
        let Some(f) = frames.newer_than(seq, Duration::from_millis(250)) else {
            if frames.closed() {
                break;
            }
            continue;
        };
        seq = f.seq;
        let (w, h) = (f.width as usize & !1, f.height as usize & !1);
        if w < 16 || h < 16 {
            continue;
        }
        if enc.as_ref().map(|(_, ew, eh)| (*ew, *eh) != (w, h)).unwrap_or(true) {
            // Close the old one first, so a GPU encoder's session is free for the new one.
            drop(enc.take());
            enc = Some((Backend::open(codec, w, h)?, w, h));
        }
        let (e, _, _) = enc.as_mut().unwrap();
        e.encode(&f, w, h, &mut bits)?;
        if bits.is_empty() {
            continue;
        }
        let mut aus = split.push(&bits);
        aus.extend(split.flush());
        for au in aus {
            *pictures += 1;
            if out.blocking_send(Out::Picture { gen, au }).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// A picture in the planar 4:2:0 YUV the encoder takes, with BT.709 limited-range colours.
#[derive(Default)]
struct I420 {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl I420 {
    /// Convert the top-left `w`×`h` pixels (both even) of a BGRA frame.
    fn read(&mut self, f: &Frame, w: usize, h: usize) {
        let stride = f.width as usize * 4;
        self.y.resize(w * h, 0);
        self.u.resize(w * h / 4, 0);
        self.v.resize(w * h / 4, 0);
        let px = |x: usize, y: usize| {
            let i = y * stride + x * 4;
            (f.bgra[i + 2] as i32, f.bgra[i + 1] as i32, f.bgra[i] as i32)
        };
        // Fixed-point BT.709: Y = 16 + (47R + 157G + 16B) / 256, and so on.
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let (mut rs, mut gs, mut bs) = (0, 0, 0);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (r, g, b) = px(x + dx, y + dy);
                    self.y[(y + dy) * w + x + dx] = ((47 * r + 157 * g + 16 * b + 128) >> 8) as u8 + 16;
                    (rs, gs, bs) = (rs + r, gs + g, bs + b);
                }
                let (r, g, b) = (rs / 4, gs / 4, bs / 4);
                let c = (y / 2) * (w / 2) + x / 2;
                self.u[c] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128) as u8;
                self.v[c] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
            }
        }
    }
}

/// Cuts an H.264 Annex-B byte stream into access units.
#[derive(Default)]
pub struct AuSplitter {
    /// Bytes not yet known to be a whole NAL unit.
    buf: Vec<u8>,
    cur: Vec<u8>,
    cur_vcl: bool,
    cur_key: bool,
    codec: Option<String>,
}

/// Position of the next start code (00 00 01) at or after `from`, and where the NAL unit
/// begins (one byte earlier for a four-byte start code).
fn next_start(b: &[u8], from: usize) -> Option<(usize, usize)> {
    let i = b.get(from..)?.windows(3).position(|w| w == [0, 0, 1])? + from;
    Some((if i > 0 && b[i - 1] == 0 { i - 1 } else { i }, i + 3))
}

impl AuSplitter {
    /// Whether some bytes wait for the rest of their picture.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty() || self.cur_vcl
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Au> {
        self.buf.extend_from_slice(data);
        let mut out = vec![];
        let Some((mut start, mut body)) = next_start(&self.buf, 0) else { return out };
        while let Some((next, next_body)) = next_start(&self.buf, body) {
            let nal = self.buf[start..next].to_vec();
            self.nal(nal, body - start, &mut out);
            (start, body) = (next, next_body);
        }
        self.buf.drain(..start);
        out
    }

    /// Treat what is buffered as complete: the stream paused or ended.
    pub fn flush(&mut self) -> Vec<Au> {
        let mut out = vec![];
        let buf = std::mem::take(&mut self.buf);
        if let Some((start, body)) = next_start(&buf, 0) {
            self.nal(buf[start..].to_vec(), body - start, &mut out);
        }
        self.end_au(&mut out);
        out
    }

    fn end_au(&mut self, out: &mut Vec<Au>) {
        if self.cur_vcl {
            let key = self.cur_key;
            out.push(Au { key, codec: if key { self.codec.clone() } else { None }, data: std::mem::take(&mut self.cur) });
        }
        self.cur.clear();
        self.cur_vcl = false;
        self.cur_key = false;
    }

    /// One NAL unit, start code included; its header is at `hdr`.
    fn nal(&mut self, nal: Vec<u8>, hdr: usize, out: &mut Vec<Au>) {
        let Some(&h) = nal.get(hdr) else { return };
        let kind = h & 0x1f;
        match kind {
            // A slice. first_mb_in_slice is ue(v), so it is 0 exactly when the first bit is 1:
            // that slice starts a new picture.
            1 | 5 => {
                let first = nal.get(hdr + 1).map(|b| b & 0x80 != 0).unwrap_or(true);
                if self.cur_vcl && first {
                    self.end_au(out);
                }
                self.cur_vcl = true;
                self.cur_key |= kind == 5;
            }
            // SEI, SPS, PPS, access unit delimiter and the like come before a picture's slices.
            6..=9 | 14..=18 => {
                if self.cur_vcl {
                    self.end_au(out);
                }
                if kind == 7 && nal.len() >= hdr + 4 {
                    self.codec = Some(format!("avc1.{:02x}{:02x}{:02x}", nal[hdr + 1], nal[hdr + 2], nal[hdr + 3]));
                }
            }
            _ => {}
        }
        self.cur.extend_from_slice(&nal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_convert_to_limited_range() {
        let mut bgra = vec![];
        for (b, g, r) in [(255u8, 255u8, 255u8), (0, 0, 0)] {
            bgra.extend([b, g, r, 255].repeat(2));
        }
        let f = Frame { seq: 1, width: 2, height: 2, bgra: Arc::new(bgra) };
        let mut yuv = I420::default();
        yuv.read(&f, 2, 2);
        assert_eq!(yuv.y, [235, 235, 16, 16]);
        assert_eq!((yuv.u[0], yuv.v[0]), (128, 128));
    }

    fn nal(kind: u8, first_slice: bool) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, kind, if first_slice { 0x88 } else { 0x08 }, 0x11, 0x22];
        if kind == 7 {
            v = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0x99];
        }
        v
    }

    fn stream() -> (Vec<u8>, usize) {
        let mut s = vec![];
        for n in [nal(7, true), nal(8, true), nal(6, true), nal(0x65, true), nal(0x65, false)] {
            s.extend(n);
        }
        let first = s.len();
        for n in [nal(0x41, true), nal(0x41, false), nal(0x41, true)] {
            s.extend(n);
        }
        (s, first)
    }

    #[test]
    fn splits_pictures_and_reads_codec() {
        let (s, first) = stream();
        let mut sp = AuSplitter::default();
        let mut aus = sp.push(&s);
        // The last NAL unit waits for more, so the second picture is not known to be whole yet.
        assert_eq!(aus.len(), 1);
        aus.extend(sp.flush());
        assert_eq!(aus.len(), 3);
        assert!(aus[0].key && !aus[1].key && !aus[2].key);
        assert_eq!(aus[0].codec.as_deref(), Some("avc1.42c01f"));
        assert_eq!(aus[0].data, s[..first]);
        assert_eq!(aus.iter().map(|a| a.data.len()).sum::<usize>(), s.len());
        assert!(!sp.pending());
    }

    #[test]
    fn same_result_byte_by_byte() {
        let (s, _) = stream();
        let mut whole = AuSplitter::default();
        let mut a = whole.push(&s);
        a.extend(whole.flush());
        let mut sp = AuSplitter::default();
        let mut b = vec![];
        for byte in &s {
            b.extend(sp.push(std::slice::from_ref(byte)));
        }
        b.extend(sp.flush());
        assert_eq!(a, b);
    }

    /// A test card that moves: a white square on a coloured background, `t` pixels across.
    fn card(w: u32, h: u32, t: u32) -> Frame {
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let inside = (x + w - t % w) % w < 64 && y < 64;
                bgra.extend(if inside { [255, 255, 255, 255] } else { [200, 80, 30, 255] });
            }
        }
        Frame { seq: t as u64 + 1, width: w, height: h, bgra: Arc::new(bgra) }
    }

    /// Encode a few moving pictures, then decode them and look at the last. Returns the
    /// stream's codec string.
    fn round_trip(codec: &Codec) -> String {
        // 360 is not a whole number of macroblocks, so the stream is cropped.
        let (w, h) = (640, 360);
        let mut e = Backend::open(codec, w, h).unwrap();
        let (mut split, mut bits, mut aus) = (AuSplitter::default(), vec![], vec![]);
        for t in 0..10 {
            e.encode(&card(w as u32, h as u32, t * 8), w, h, &mut bits).unwrap();
            aus.extend(split.push(&bits));
            aus.extend(split.flush());
        }
        assert_eq!(aus.len(), 10, "one access unit a picture");
        assert!(aus[0].key && aus[1..].iter().all(|a| !a.key), "a key picture, then P pictures");
        let codec = aus[0].codec.clone().unwrap();
        let stream: Vec<u8> = aus.iter().flat_map(|a| a.data.clone()).collect();
        let y = last_luma(&stream, &codec, w, h);
        // The background is (R 30, G 80, B 200): Y 82 in BT.709 limited range. The square,
        // 72 pixels across by the last picture, is white: 235.
        let (bg, square) = (y[200 * w + 320], y[10 * w + 82]);
        assert!((bg as i32 - 82).abs() <= 6, "background Y {bg}");
        assert!(square >= 220, "square Y {square}");
        codec
    }

    /// The luma plane of a stream's last picture. OpenH264's decoder takes only Constrained
    /// Baseline, so the GPU encoders' High profile goes through GStreamer's libav decoder.
    fn last_luma(stream: &[u8], codec: &str, w: usize, h: usize) -> Vec<u8> {
        use openh264::formats::YUVSource;
        if codec.starts_with("avc1.42") {
            let mut split = AuSplitter::default();
            let aus: Vec<Au> = split.push(stream).into_iter().chain(split.flush()).collect();
            let mut d = openh264::decoder::Decoder::new().unwrap();
            let mut last = None;
            for au in aus {
                if let Some(y) = d.decode(&au.data).unwrap() {
                    assert_eq!(y.dimensions(), (w, h));
                    let (ys, _, _) = y.strides();
                    last = Some(y.y().chunks(ys).take(h).flat_map(|r| r[..w].to_vec()).collect());
                }
            }
            return last.expect("decoded pictures");
        }
        let dir = std::env::temp_dir().join(format!("rb-video-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, raw) = (dir.join("in.h264"), dir.join("out.i420"));
        std::fs::write(&src, stream).unwrap();
        let ok = std::process::Command::new("gst-launch-1.0")
            .args(["-q", "filesrc", &format!("location={}", src.display()), "!", "h264parse", "!", "avdec_h264", "!", "videoconvert", "!"])
            .args(["video/x-raw,format=I420", "!", "filesink", &format!("location={}", raw.display())])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let out = std::fs::read(&raw).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "checking a High profile stream needs gst-launch-1.0 with avdec_h264 (gstreamer1.0-libav)");
        let pic = w * h * 3 / 2;
        assert_eq!(out.len(), 10 * pic, "ten {w}x{h} pictures");
        out[9 * pic..9 * pic + w * h].to_vec()
    }

    #[test]
    fn software_round_trip() {
        assert!(round_trip(&Codec::Software).starts_with("avc1."));
    }

    #[test]
    #[ignore = "needs an Intel or AMD GPU with VA-API"]
    fn vaapi_round_trip() {
        let nodes: Vec<_> = crate::display::render_nodes().into_iter().filter(|n| gpu_vendor(n) != Some(NVIDIA)).collect();
        assert!(!nodes.is_empty(), "no Intel or AMD render node");
        let codec = round_trip(&Codec::Vaapi(nodes[0].clone()));
        // The SPS is the one written here: High profile.
        assert!(codec.starts_with("avc1.64"), "{codec}");
    }

    #[test]
    #[ignore = "needs an Nvidia GPU and driver"]
    fn nvenc_round_trip() {
        assert!(round_trip(&Codec::Nvenc).starts_with("avc1.64"));
    }
}
