//! Streams a private Wayland display as H.264 and checks the pictures decode, at the size set.
use std::time::Duration;

use rb_host::display::{find_on_path, Display, Mode};
use rb_host::video::{Codec, Encoder, Out};
use tokio::sync::mpsc;

async fn first_picture(rx: &mut mpsc::Receiver<Out>, gen: u64) -> rb_host::video::Au {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("no picture within 10 s").unwrap() {
            Out::Picture { gen: g, au } if g == gen => return au,
            Out::Ended { gen: g, .. } if g == gen => panic!("encoder ended"),
            _ => {}
        }
    }
}

/// Width and height of an H.264 picture, as ffprobe decodes it.
fn decoded_size(data: &[u8]) -> (u32, u32) {
    let f = std::env::temp_dir().join(format!("rb-video-{}-{}.h264", std::process::id(), data.len()));
    std::fs::write(&f, data).unwrap();
    let o = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_frames", "-show_entries", "stream=width,height,nb_read_frames", "-of", "csv=p=0"])
        .arg(&f)
        .output()
        .unwrap();
    std::fs::remove_file(&f).unwrap();
    let s = String::from_utf8_lossy(&o.stdout);
    let v: Vec<u32> = s.trim().split(',').map(|x| x.parse().unwrap()).collect();
    assert_eq!(v[2], 1, "one picture decoded");
    (v[0], v[1])
}

#[tokio::test]
async fn software_video_of_the_display() {
    if find_on_path("ffprobe").is_none() {
        eprintln!("skipped: needs ffprobe");
        return;
    }
    let mut children = vec![];
    let d = Display::start(Mode::Wayland, 640, 480, &mut children).await.unwrap();
    let c = d.compositor().unwrap();
    let (tx, mut rx) = mpsc::channel(16);

    let e = Encoder::start(&c, &Codec::Software, 1, tx.clone()).unwrap();
    let au = first_picture(&mut rx, 1).await;
    assert!(au.key && au.codec.as_deref().unwrap().starts_with("avc1.42"), "{:?}", au.codec);
    assert_eq!(decoded_size(&au.data), (640, 480));
    drop(e);

    // A new size, then a new encoder: its first picture is a key picture at that size.
    c.set_size(400, 300, 2.0).await.unwrap();
    let _e = Encoder::start(&c, &Codec::Software, 2, tx).unwrap();
    let au = first_picture(&mut rx, 2).await;
    assert!(au.key);
    assert_eq!(decoded_size(&au.data), (800, 600));

    drop(_e);
    drop(d);
    assert!(children.is_empty(), "the built-in compositor starts no processes");
}

/// Whether the frame is dark at each of `points` (fractions of its size).
fn dark_at(f: &rb_host::compositor::Frame, points: &[(f32, f32)]) -> bool {
    points.iter().all(|&(fx, fy)| {
        let (x, y) = ((f.width as f32 * fx) as usize, (f.height as f32 * fy) as usize);
        let i = (y * f.width as usize + x) * 4;
        f.bgra[i..i + 3].iter().all(|&c| c < 128)
    })
}

/// A real Wayland client (the foot terminal, which draws a dark background) fills the output,
/// and fills it again at the new size after a resize.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_fills_the_output() {
    let Some(foot) = find_on_path("foot") else {
        eprintln!("skipped: needs foot");
        return;
    };
    let mut children = vec![];
    let d = Display::start(Mode::Wayland, 640, 480, &mut children).await.unwrap();
    let c = d.compositor().unwrap();
    let mut cmd = std::process::Command::new(foot);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", std::env::var_os("HOME").unwrap())
        .env("XDG_RUNTIME_DIR", &c.runtime_dir)
        .env("WAYLAND_DISPLAY", &c.wayland_display)
        .args(["-o", "colors.background=000000", "sleep", "30"])
        .stdout(std::process::Stdio::null());
    let mut child = cmd.spawn().unwrap();

    // Not the top-left corner: the terminal's cursor is there.
    let corners = [(0.98, 0.02), (0.5, 0.5), (0.02, 0.98), (0.98, 0.98)];
    let wait_for = |w: u32, h: u32| {
        let frames = c.frames.clone();
        let mut seq = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Some(f) = frames.newer_than(seq, Duration::from_millis(200)) {
                seq = f.seq;
                if (f.width, f.height) == (w, h) && dark_at(&f, &corners) {
                    return true;
                }
            }
        }
        false
    };
    assert!(tokio::task::block_in_place(|| wait_for(640, 480)), "foot did not fill the output");
    c.set_size(500, 300, 1.5).await.unwrap();
    assert!(tokio::task::block_in_place(|| wait_for(750, 450)), "foot did not fill the resized output");
    let _ = child.kill();
    let _ = child.wait();
}
