//! Downloads a stand-in "Chrome" from a local server, the way Chrome for Testing is fetched.
use std::io::{Read, Write};
use std::net::TcpListener;

fn zip_with_chrome() -> Vec<u8> {
    let mut buf = std::io::Cursor::new(vec![]);
    let mut z = zip::ZipWriter::new(&mut buf);
    let exe = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
    z.add_directory("chrome-linux64/", exe).unwrap();
    z.start_file("chrome-linux64/chrome", exe).unwrap();
    z.write_all(b"#!/bin/sh\necho fake\n").unwrap();
    z.finish().unwrap();
    buf.into_inner()
}

/// Serves `index.json` and `chrome.zip` until the test ends.
fn serve(zip: Vec<u8>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let index = format!(
        r#"{{"timestamp":"x","channels":{{"Stable":{{"channel":"Stable","version":"131.0.6778.85","revision":"1","downloads":{{"chrome":[{{"platform":"mac-arm64","url":"{base}/wrong.zip"}},{{"platform":"linux64","url":"{base}/chrome.zip"}}]}}}}}}}}"#
    );
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut req = [0u8; 2048];
            let n = s.read(&mut req).unwrap();
            let path = String::from_utf8_lossy(&req[..n]).split_whitespace().nth(1).unwrap_or("").to_string();
            let (status, body): (&str, Vec<u8>) = match path.as_str() {
                "/index.json" => ("200 OK", index.clone().into_bytes()),
                "/chrome.zip" => ("200 OK", zip.clone()),
                _ => ("404 Not Found", vec![]),
            };
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(&body);
        }
    });
    format!("{base}/index.json")
}

#[test]
fn downloads_and_unpacks_chrome() {
    use std::os::unix::fs::PermissionsExt;
    let index = serve(zip_with_chrome());
    let cache = std::env::temp_dir().join(format!("rb-dl-{}", std::process::id()));
    let bin = rb_host::chrome::download_into(&index, &cache).unwrap();
    assert_eq!(bin, cache.join("131.0.6778.85/chrome-linux64/chrome"));
    assert!(std::fs::metadata(&bin).unwrap().permissions().mode() & 0o111 != 0, "executable");
    assert_eq!(rb_host::chrome::cached(&cache).unwrap(), bin);
    // Nothing half-done is left beside it.
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
    std::fs::remove_dir_all(&cache).unwrap();
}
