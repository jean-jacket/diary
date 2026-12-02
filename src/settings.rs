//! Optional, non-essential settings. Nothing here is needed to decrypt or
//! recover a diary; deleting these files only resets preferences.
//!
//! * `<config dir>/diary/config.json` remembers the diary directory chosen at setup.
//! * `<diary>/settings.json` stores per-diary preferences (semantic model on/off).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalConfig {
    pub diary_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiarySettings {
    /// The user consented to download and use the local embedding model.
    #[serde(default)]
    pub semantic_model: bool,
}

pub fn config_path() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(x).join("diary").join("config.json"));
    }
    home_dir().map(|h| h.join(".config").join("diary").join("config.json"))
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn load_global() -> GlobalConfig {
    config_path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_global(cfg: &GlobalConfig) -> anyhow::Result<()> {
    let p = config_path().ok_or_else(|| anyhow::anyhow!("no config directory"))?;
    crate::storage::atomic_write(&p, &serde_json::to_vec_pretty(cfg)?)
}

/// `--dir` > `$DIARY_DIR` > config file > `~/diary`.
pub fn resolve_diary_dir(cli: Option<PathBuf>) -> PathBuf {
    if let Some(d) = cli {
        return expand_tilde(&d);
    }
    if let Some(d) = std::env::var_os("DIARY_DIR").filter(|v| !v.is_empty()) {
        return expand_tilde(Path::new(&d));
    }
    if let Some(d) = load_global().diary_dir {
        return d;
    }
    home_dir().unwrap_or_else(|| PathBuf::from(".")).join("diary")
}

pub fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s == "~" {
        return home_dir().unwrap_or_default();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home_dir().unwrap_or_default().join(rest);
    }
    p.to_path_buf()
}

impl DiarySettings {
    pub fn path(diary: &Path) -> PathBuf {
        diary.join("settings.json")
    }
    pub fn load(diary: &Path) -> Self {
        std::fs::read(Self::path(diary)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self, diary: &Path) -> anyhow::Result<()> {
        crate::storage::atomic_write(&Self::path(diary), &serde_json::to_vec_pretty(self)?)
    }
}
