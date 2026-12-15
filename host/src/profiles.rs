//! Profiles: a browser's own folder of logins, history and settings, with a name and the
//! browser it runs in. The host runs one browser for each profile that is open
//! ([`crate::hub`]), so profiles in different browsers, or the same browser, run side by side.
//!
//! The list lives in `profiles.json` in the host's data folder. The profile called
//! [`DEFAULT`] always exists and keeps the folder `--profile` names, so a host that predates
//! profiles keeps its logins; the others are folders under `profiles/`.
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

pub const DEFAULT: &str = "Default";

/// Most profiles a host keeps, so a client can't fill the disk with them.
const MAX: usize = 32;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    /// A browser by name (chrome, brave, …) or path; empty for the host's own choice.
    #[serde(default)]
    pub browser: String,
    /// Unix seconds it was last opened.
    #[serde(default)]
    pub used: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    profiles: Vec<Entry>,
}

pub struct Profiles {
    /// profiles.json; `None` keeps the list in memory only (tests).
    path: Option<PathBuf>,
    /// Where new profiles' folders go.
    root: PathBuf,
    /// The Default profile's folder.
    default_dir: PathBuf,
    saved: Saved,
}

impl Profiles {
    /// Read the list from `data`/profiles.json. `default_dir` is the Default profile's folder.
    pub fn load(data: &Path, default_dir: PathBuf) -> Profiles {
        let path = data.join("profiles.json");
        let saved = match std::fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                warn!("{} is not readable ({e}); starting a new list of profiles", path.display());
                Saved::default()
            }),
            Err(_) => Saved::default(),
        };
        let mut p = Profiles { path: Some(path), root: data.join("profiles"), default_dir, saved };
        p.tidy();
        p
    }

    /// A list that is not saved, for tests.
    pub fn in_memory(root: PathBuf, default_dir: PathBuf) -> Profiles {
        let mut p = Profiles { path: None, root, default_dir, saved: Saved::default() };
        p.tidy();
        p
    }

    /// Default first and always there; names unique; the default one exists.
    fn tidy(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.saved.profiles.retain(|e| valid(&e.name).is_ok() && seen.insert(slug(&e.name)));
        match self.saved.profiles.iter().position(|e| slug(&e.name) == slug(DEFAULT)) {
            Some(0) => {}
            Some(i) => {
                let d = self.saved.profiles.remove(i);
                self.saved.profiles.insert(0, d);
            }
            None => self.saved.profiles.insert(0, Entry { name: DEFAULT.into(), browser: String::new(), used: 0 }),
        }
        self.saved.profiles[0].name = DEFAULT.into();
        if self.saved.default.as_deref().and_then(|d| self.get(d)).is_none() {
            self.saved.default = None;
        }
    }

    pub fn list(&self) -> &[Entry] {
        &self.saved.profiles
    }

    /// A profile by name, in any case.
    pub fn get(&self, name: &str) -> Option<&Entry> {
        let s = slug(name);
        self.saved.profiles.iter().find(|e| slug(&e.name) == s)
    }

    /// The profile tabs open in when none is named.
    pub fn default(&self) -> &str {
        self.saved.default.as_deref().and_then(|d| self.get(d)).map(|e| e.name.as_str()).unwrap_or(DEFAULT)
    }

    /// A profile's folder.
    pub fn dir(&self, name: &str) -> PathBuf {
        if slug(name) == slug(DEFAULT) {
            self.default_dir.clone()
        } else {
            self.root.join(slug(name))
        }
    }

    pub fn create(&mut self, name: &str, browser: &str) -> Result<String> {
        let name = valid(name)?;
        if self.get(&name).is_some() {
            bail!("there is a profile called {name} already");
        }
        if self.saved.profiles.len() >= MAX {
            bail!("the host keeps at most {MAX} profiles");
        }
        let browser = browser.trim();
        if !browser.is_empty() {
            crate::chrome::resolve(browser)?;
        }
        self.saved.profiles.push(Entry { name: name.clone(), browser: browser.into(), used: 0 });
        self.save();
        Ok(name)
    }

    pub fn set_default(&mut self, name: &str) -> Result<()> {
        let e = self.get(name).with_context(|| format!("no profile called {name}"))?;
        self.saved.default = Some(e.name.clone());
        self.save();
        Ok(())
    }

    /// Note that a profile was opened now.
    pub fn touch(&mut self, name: &str) {
        let s = slug(name);
        if let Some(e) = self.saved.profiles.iter_mut().find(|e| slug(&e.name) == s) {
            e.used = crate::state::now();
        }
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let text = serde_json::to_string_pretty(&self.saved).expect("profiles serialize");
        let write = || -> Result<()> {
            if let Some(d) = path.parent() {
                std::fs::create_dir_all(d)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        };
        if let Err(e) = write() {
            warn!("could not save the profiles to {}: {e:#}", path.display());
        }
    }
}

/// A profile name, trimmed, or why it can't be one.
pub fn valid(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("give the profile a name");
    }
    if name.chars().count() > 40 {
        bail!("a profile name has at most 40 characters");
    }
    if !name.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.')) || name.starts_with('.') {
        bail!("a profile name has letters, digits, spaces, dashes, dots and underscores only");
    }
    Ok(name.to_string())
}

/// The profile's folder name: lower case, spaces as dashes.
pub fn slug(name: &str) -> String {
    name.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_always_there_and_keeps_its_folder() {
        let mut p = Profiles::in_memory("/d/profiles".into(), "/d/profile".into());
        assert_eq!(p.list()[0].name, DEFAULT);
        assert_eq!(p.default(), DEFAULT);
        assert_eq!(p.dir("default"), PathBuf::from("/d/profile"));
        p.create("Work stuff", "").unwrap();
        assert_eq!(p.dir("work STUFF"), PathBuf::from("/d/profiles/work-stuff"));
        assert!(p.create("work stuff", "").is_err());
        assert!(p.create("../x", "").is_err());
        assert!(p.create("  ", "").is_err());
        assert!(p.create("x", "netscape").is_err());
        p.set_default("work stuff").unwrap();
        assert_eq!(p.default(), "Work stuff");
        assert!(p.set_default("nope").is_err());
    }

    #[test]
    fn saved_list_is_read_back() {
        let dir = std::env::temp_dir().join(format!("rb-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut p = Profiles::load(&dir, dir.join("profile"));
        p.create("Personal", "").unwrap();
        p.set_default("Personal").unwrap();
        p.touch("personal");
        let q = Profiles::load(&dir, dir.join("profile"));
        assert_eq!(q.list().len(), 2);
        assert_eq!(q.default(), "Personal");
        assert!(q.get("Personal").unwrap().used > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
