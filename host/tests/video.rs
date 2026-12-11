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
    if ["sway", "wf-recorder", "ffprobe"].iter().any(|t| find_on_path(t).is_none()) {
        eprintln!("skipped: needs sway, wf-recorder and ffprobe");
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
    rb_host::proc::stop_all(&mut children, Duration::from_secs(3));
}
