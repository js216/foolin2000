// SPDX-License-Identifier: GPL-3.0-only
//! Settings (a plain `key = value` file) and where things are stored.

use std::collections::BTreeMap;
use std::path::PathBuf;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("foolin2000")
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("foolin2000")
}

#[derive(Default)]
pub struct Settings {
    map: BTreeMap<String, String>,
}

impl Settings {
    pub fn path() -> PathBuf {
        config_dir().join("settings.conf")
    }

    pub fn load() -> Settings {
        let mut map = BTreeMap::new();
        if let Ok(s) = std::fs::read_to_string(Self::path()) {
            for line in s.lines() {
                let line = line.trim();
                if line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
        Settings { map }
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        let mut s = String::from("# foolin2000 settings\n");
        for (k, v) in &self.map {
            s.push_str(&format!("{k} = {v}\n"));
        }
        let _ = write_durably(&Self::path(), s.as_bytes());
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.map.get(k).map(|s| s.as_str())
    }

    pub fn str(&self, k: &str, def: &str) -> String {
        self.get(k).unwrap_or(def).to_string()
    }

    pub fn f32(&self, k: &str, def: f32) -> f32 {
        self.get(k).and_then(|v| v.parse().ok()).unwrap_or(def)
    }

    pub fn set(&mut self, k: &str, v: impl ToString) {
        self.map.insert(k.to_string(), v.to_string());
    }

    /// A list stored as `key.0`, `key.1`, ...
    pub fn list(&self, k: &str) -> Vec<String> {
        let mut out = Vec::new();
        for i in 0.. {
            match self.get(&format!("{k}.{i}")) {
                Some(v) => out.push(v.to_string()),
                None => break,
            }
        }
        out
    }

    pub fn set_list(&mut self, k: &str, v: &[String]) {
        let prefix = format!("{k}.");
        self.map.retain(|key, _| !key.starts_with(&prefix));
        for (i, s) in v.iter().enumerate() {
            self.set(&format!("{k}.{i}"), s);
        }
    }
}

/// Replaces `path` with `data` so that a crash or power cut leaves either
/// the old file or the new one, never a truncated one: the data goes to a
/// temporary file, is flushed to the disk, then renamed over `path`.
pub fn write_durably(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    sync_dir(path);
    Ok(())
}

/// Flushes the directory entry of `path` (so a rename survives a power cut).
pub fn sync_dir(path: &std::path::Path) {
    if let Some(d) = path.parent()
        && let Ok(f) = std::fs::File::open(d)
    {
        let _ = f.sync_all();
    }
}
