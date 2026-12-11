//! Video of the private Wayland display: the compositor's output encoded as H.264,
//! on the GPU (VAAPI) where there is one, otherwise in software (x264).
//!
//! wf-recorder does the capture and encoding and writes a raw Annex-B stream to a pipe.
//! [`AuSplitter`] cuts that stream into access units (one picture each) for the client.
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::display::{find_on_path, Compositor};
use crate::proc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Hardware encoding on this render node.
    Vaapi(PathBuf),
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

/// The codecs to try, best first.
pub fn codecs(c: &Compositor) -> Vec<Codec> {
    let mut v = vec![];
    if let Some(node) = &c.gpu {
        v.push(Codec::Vaapi(node.clone()));
    }
    v.push(Codec::Software);
    v
}

pub fn available() -> bool {
    find_on_path("wf-recorder").is_some()
}

/// A running encoder. Dropping it stops it.
pub struct Encoder {
    child: Option<Child>,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(c) = self.child.take() {
            proc::kill_now(c);
        }
    }
}

impl Encoder {
    pub fn start(c: &Arc<Compositor>, codec: &Codec, gen: u64, out: mpsc::Sender<Out>) -> Result<Encoder> {
        let wfr = find_on_path("wf-recorder").context("wf-recorder not found")?;
        let mut cmd = Command::new(wfr);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("XDG_RUNTIME_DIR", &c.runtime_dir)
            .env("WAYLAND_DISPLAY", &c.wayland_display)
            .args(["-y", "-o", &c.output, "-m", "h264", "-f", "/dev/fd/3", "-b", "0"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match codec {
            Codec::Vaapi(node) => {
                cmd.arg("-c").arg("h264_vaapi").arg("-d").arg(node).args(["-p", "g=600"]);
            }
            Codec::Software => {
                // 4:2:0 so every browser can decode it; tuned for latency over size.
                cmd.args(["-c", "libx264", "-x", "yuv420p", "-p", "preset=ultrafast", "-p", "tune=zerolatency", "-p", "g=600"]);
            }
        }
        let (r, w) = std::io::pipe()?;
        proc::own(&mut cmd);
        proc::map_fds(&mut cmd, vec![(w.as_raw_fd(), 3)]);
        let child = cmd.spawn().context("starting wf-recorder")?;
        drop(w);
        let pipe = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(r))?;
        info!(?codec, output = %c.output, "video encoder started");
        tokio::spawn(read(pipe, gen, out));
        Ok(Encoder { child: Some(child) })
    }
}

/// wf-recorder writes each encoded picture as soon as it is ready. A picture's last NAL unit
/// only ends where the next one starts, so a pause in the stream also ends a picture.
const IDLE: Duration = Duration::from_millis(4);

async fn read(mut pipe: tokio::net::unix::pipe::Receiver, gen: u64, out: mpsc::Sender<Out>) {
    let mut s = AuSplitter::default();
    let mut buf = vec![0u8; 1 << 16];
    let mut pictures = 0u64;
    loop {
        let n = if s.pending() {
            match tokio::time::timeout(IDLE, pipe.read(&mut buf)).await {
                Ok(r) => r,
                Err(_) => {
                    for au in s.flush() {
                        pictures += 1;
                        if out.send(Out::Picture { gen, au }).await.is_err() {
                            return;
                        }
                    }
                    continue;
                }
            }
        } else {
            pipe.read(&mut buf).await
        };
        let n = match n {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for au in s.push(&buf[..n]) {
            pictures += 1;
            if out.send(Out::Picture { gen, au }).await.is_err() {
                return;
            }
        }
    }
    debug!(gen, pictures, "video encoder ended");
    let _ = out.send(Out::Ended { gen, pictures }).await;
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
}
