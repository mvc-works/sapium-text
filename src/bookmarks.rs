use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_RECENT_DIRS: usize = 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectoryBookmarks {
    /// High-frequency directories pinned to the left sidebar.
    #[serde(default)]
    pub pinned: Vec<PathBuf>,
    /// Recently visited directories (even if not bookmarked), MRU order.
    #[serde(default)]
    pub recent: Vec<PathBuf>,
    /// Last active working directory restored on startup.
    #[serde(default)]
    pub last_working_dir: Option<PathBuf>,
    /// Persisted dark mode preference (`None` defaults to dark).
    #[serde(default)]
    pub dark_mode: Option<bool>,
    /// Persisted soft wrap preference (`None` defaults to true).
    #[serde(default)]
    pub soft_wrap: Option<bool>,
}

impl DirectoryBookmarks {
    pub fn config_path() -> PathBuf {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config/sapium-text/bookmarks.json");
        }
        std::env::temp_dir().join("sapium-text-bookmarks.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<Self>(&raw)
        {
            return parsed;
        }
        Self::default()
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(&path, json);
        }
    }

    pub fn record_visit(&mut self, dir: &Path) {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.last_working_dir = Some(canonical.clone());
        self.recent.retain(|p| p != &canonical);
        self.recent.insert(0, canonical);
        self.recent.truncate(MAX_RECENT_DIRS);
        self.save();
    }

    pub fn is_pinned(&self, dir: &Path) -> bool {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.pinned.iter().any(|p| p == &canonical)
    }

    pub fn toggle_pin(&mut self, dir: &Path) -> bool {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if let Some(pos) = self.pinned.iter().position(|p| p == &canonical) {
            self.pinned.remove(pos);
            self.save();
            false
        } else {
            self.pinned.push(canonical);
            self.save();
            true
        }
    }

    pub fn remove_pin(&mut self, dir: &Path) {
        self.pinned.retain(|p| p != dir);
        self.save();
    }
}

/// Short human-friendly label for a directory path (replaces `$HOME` with `~`).
pub fn short_dir_label(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME")
        && let Ok(stripped) = path.strip_prefix(&home)
    {
        if stripped.as_os_str().is_empty() {
            return "~".into();
        }
        return format!("~/{}", stripped.display());
    }
    path.display().to_string()
}

pub fn dir_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| short_dir_label(path))
}
