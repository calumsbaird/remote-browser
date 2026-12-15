//! Finding Chrome: the one installed on this machine, or a copy downloaded on first use,
//! as Puppeteer and Playwright do. The copy is Chrome for Testing, kept in the cache folder.
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tracing::{info, warn};

use crate::display::find_on_path;

/// Where Google lists the current Chrome for Testing builds.
pub const INDEX: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

/// The browsers the host knows by name, in the order it picks one when none is given: each
/// with its commands and the places its packages put it.
pub const KINDS: &[(&str, &str, &[&str], &[&str])] = &[
    ("chrome", "Google Chrome", &["google-chrome", "google-chrome-stable"], &["/opt/google/chrome/chrome"]),
    (
        "chromium",
        "Chromium",
        &["chromium", "chromium-browser"],
        &["/usr/lib/chromium/chromium", "/usr/lib/chromium-browser/chromium-browser"],
    ),
    ("edge", "Microsoft Edge", &["microsoft-edge", "microsoft-edge-stable"], &["/opt/microsoft/msedge/msedge"]),
    ("brave", "Brave", &["brave-browser", "brave"], &["/opt/brave.com/brave/brave"]),
    ("vivaldi", "Vivaldi", &["vivaldi", "vivaldi-stable"], &["/opt/vivaldi/vivaldi"]),
];

/// How to install Google Chrome, which the host prefers to a downloaded copy: it comes with
/// Google's package repository, so it updates with the system, and with an AppArmor profile
/// and a setuid sandbox helper, so its sandbox runs where a downloaded copy's is blocked.
pub const INSTALL_GOOGLE_CHROME: &str = "Install Google Chrome (or Brave) to get updates and a working sandbox; the host uses it by itself. \
       The installer does it (curl -fsSL https://browser.csbaird.com/install.sh | RB_BROWSER=chrome sh, or RB_BROWSER=brave), or:\n\
       Debian, Ubuntu: curl -fLO https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb \\\n\
                       && sudo apt install ./google-chrome-stable_current_amd64.deb\n\
       Fedora:         sudo dnf install https://dl.google.com/linux/direct/google-chrome-stable_current_x86_64.rpm";

/// Whether `browser` is a copy of Chrome for Testing that the host downloaded.
pub fn is_downloaded(browser: &Path) -> bool {
    browser.starts_with(cache_dir())
}

/// Where the browser of one kind is installed, if it is.
fn find_kind(names: &[&str], paths: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|n| find_on_path(n)).or_else(|| paths.iter().map(PathBuf::from).find(|p| p.is_file()))
}

/// The browser installed on this machine, if any: Google Chrome first, then the others in
/// the order of [`KINDS`].
pub fn installed() -> Option<PathBuf> {
    KINDS.iter().find_map(|(_, _, names, paths)| find_kind(names, paths))
}

/// Every browser installed that the host knows by name: (name, label, path).
pub fn all_installed() -> Vec<(&'static str, &'static str, PathBuf)> {
    KINDS.iter().filter_map(|(k, label, names, paths)| find_kind(names, paths).map(|p| (*k, *label, p))).collect()
}

/// What to call a browser: "Brave" for a name or a path where Brave is installed, else the file's name.
pub fn label(browser: &str) -> String {
    let key = browser.to_ascii_lowercase();
    if let Some((_, label, _, _)) = KINDS.iter().find(|(k, _, names, _)| *k == key || names.contains(&key.as_str())) {
        return label.to_string();
    }
    let path = Path::new(browser);
    if is_downloaded(path) {
        return "Chrome for Testing".into();
    }
    if let Some((_, label, _, _)) = KINDS.iter().find(|(_, _, names, paths)| find_kind(names, paths).as_deref() == Some(path)) {
        return label.to_string();
    }
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| browser.to_string())
}

/// What `--browser` names: a browser by name (chrome, chromium, edge, brave, vivaldi), or a path.
pub fn resolve(given: &str) -> Result<PathBuf> {
    if given.contains('/') {
        return Ok(PathBuf::from(given));
    }
    let key = given.to_ascii_lowercase();
    match KINDS.iter().find(|(k, _, names, _)| *k == key || names.contains(&key.as_str())) {
        Some((k, label, names, paths)) => find_kind(names, paths).with_context(|| {
            if matches!(*k, "chrome" | "brave") {
                format!(
                    "{label} isn't installed. Install it (the installer can: curl -fsSL https://browser.csbaird.com/install.sh | RB_BROWSER={k} sh), \
                     or pass the browser's path to --browser"
                )
            } else {
                format!("{label} isn't installed. Install it with your package manager, or pass the browser's path to --browser")
            }
        }),
        None => find_on_path(given).with_context(|| {
            let known: Vec<&str> = KINDS.iter().map(|k| k.0).collect();
            format!("no browser called {given}: use one of {}, or a path", known.join(", "))
        }),
    }
}

/// The folder downloaded copies go in.
pub fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| ".".into());
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".cache")).join("remote-browser/chrome")
}

/// The newest copy already downloaded into `cache`.
pub fn cached(cache: &Path) -> Option<PathBuf> {
    let mut versions: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let v: Vec<u32> = name.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
            let bin = e.path().join("chrome-linux64/chrome");
            bin.is_file().then_some((v, bin))
        })
        .collect();
    versions.sort();
    versions.pop().map(|(_, p)| p)
}

/// The browser to run: the installed one, else a downloaded copy, downloading it if needed.
pub async fn find_or_download(download: bool) -> Result<PathBuf> {
    if let Some(p) = installed() {
        return Ok(p);
    }
    let cache = cache_dir();
    if let Some(p) = cached(&cache) {
        warn!(
            chrome = %p.display(),
            "using the Chrome for Testing downloaded earlier. It never updates itself. {}",
            INSTALL_GOOGLE_CHROME
        );
        return Ok(p);
    }
    if !download {
        bail!("no Chrome or Chromium found; install one, or pass --browser PATH");
    }
    info!("no Chrome or Chromium installed; downloading Chrome for Testing into {}", cache.display());
    tokio::task::spawn_blocking(move || download_into(INDEX, &cache)).await?
}

#[derive(Deserialize)]
struct Index {
    channels: Channels,
}
#[derive(Deserialize)]
struct Channels {
    #[serde(rename = "Stable")]
    stable: Channel,
}
#[derive(Deserialize)]
struct Channel {
    version: String,
    downloads: Downloads,
}
#[derive(Deserialize)]
struct Downloads {
    chrome: Vec<Download>,
}
#[derive(Deserialize)]
struct Download {
    platform: String,
    url: String,
}

/// Download the current stable Chrome for Testing listed at `index` into `cache`/VERSION.
pub fn download_into(index: &str, cache: &Path) -> Result<PathBuf> {
    if std::env::consts::ARCH != "x86_64" {
        bail!("Chrome for Testing has Linux builds for x86-64 only; install Chromium from your distribution");
    }
    let idx: Index = ureq::get(index).call().context("fetching the Chrome for Testing index")?.into_json()?;
    let ch = idx.channels.stable;
    if ch.version.is_empty() || !ch.version.chars().all(|c| c.is_ascii_digit() || c == '.') {
        bail!("unexpected Chrome version {:?}", ch.version);
    }
    let url = &ch.downloads.chrome.iter().find(|d| d.platform == "linux64").context("no linux64 build listed")?.url;
    info!(version = %ch.version, "downloading Chrome");
    let mut zip = vec![];
    ureq::get(url).call().with_context(|| format!("downloading {url}"))?.into_reader().take(1 << 30).read_to_end(&mut zip)?;

    // Unpack next to the final place, then move it in, so a half-done download is never used.
    std::fs::create_dir_all(cache)?;
    let tmp = cache.join(format!(".{}.partial-{}", ch.version, std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    unzip(&zip, &tmp).context("unpacking Chrome")?;
    let dest = cache.join(&ch.version);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&tmp, &dest)?;
    let bin = dest.join("chrome-linux64/chrome");
    if !bin.is_file() {
        bail!("the download has no chrome-linux64/chrome");
    }
    info!(chrome = %bin.display(), "Chrome downloaded");
    Ok(bin)
}

fn unzip(data: &[u8], into: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(data))?;
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        // enclosed_name refuses absolute paths and "..", so nothing lands outside `into`.
        let Some(rel) = f.enclosed_name() else { bail!("unsafe path in the download: {}", f.name()) };
        let out = into.join(rel);
        if f.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut w = std::fs::File::create(&out)?;
        std::io::copy(&mut f, &mut w)?;
        if let Some(mode) = f.unix_mode() {
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o755))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn browser_by_name_or_path() {
        assert_eq!(resolve("/opt/x/brave").unwrap(), PathBuf::from("/opt/x/brave"));
        assert!(resolve("netscape").unwrap_err().to_string().contains("chrome, chromium, edge, brave, vivaldi"));
        if find_kind(&["brave-browser", "brave"], &["/opt/brave.com/brave/brave"]).is_none() {
            assert!(resolve("Brave").unwrap_err().to_string().contains("RB_BROWSER=brave"));
        }
    }

    use super::*;

    #[test]
    fn newest_cached_copy() {
        let dir = std::env::temp_dir().join(format!("rb-cache-{}", std::process::id()));
        for v in ["9.0.1.2", "120.0.6099.109", "121.0.1.1", "not-a-version"] {
            let d = dir.join(v).join("chrome-linux64");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("chrome"), "").unwrap();
        }
        std::fs::create_dir_all(dir.join("200.0.0.0")).unwrap(); // no binary: a half-done one
        assert_eq!(cached(&dir).unwrap(), dir.join("121.0.1.1/chrome-linux64/chrome"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
