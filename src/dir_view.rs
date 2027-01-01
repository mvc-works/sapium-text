use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::binary_view::{
    BinaryKind, detect_magic_summary, format_hex_snippet, parse_wasm_file, probe_binary_file,
};
use crate::bookmarks::{dir_basename, short_dir_label};
use crate::dir_query::{
    DirQuery, EvalEntry, QueryEntryDto, SortField, evaluate_pred, format_local_datetime,
    is_cirru_query_text, local_tz_offset_secs, parse_cirru_query,
};
use crate::env_view::{ENV_PROTECTED_MARKER, is_env_file};
use crate::ipc::DirViewStatusDto;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    ".next",
    ".turbo",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".vscode",
    "build",
];

const MAX_RECURSIVE_FILES: usize = 5000;
const MAX_TREE_DEPTH: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirViewMode {
    Recent,
    Columns,
    Tree,
    Git,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitStageKind {
    Conflict,
    Staged,
    PartiallyStaged,
    Unstaged,
    Untracked,
}

impl GitStageKind {
    fn section_title(self) -> &'static str {
        match self {
            Self::Conflict => "CONFLICTS",
            Self::Staged => "STAGED",
            Self::PartiallyStaged => "STAGED + UNSTAGED",
            Self::Unstaged => "UNSTAGED",
            Self::Untracked => "UNTRACKED",
        }
    }

    fn short_badge(self) -> &'static str {
        match self {
            Self::Conflict => "Conflict",
            Self::Staged => "Staged",
            Self::PartiallyStaged => "Staged+Unstaged",
            Self::Unstaged => "Unstaged",
            Self::Untracked => "Untracked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitStageFilter {
    All,
    Staged,
    Unstaged,
    Untracked,
    Conflict,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub added: usize,
    pub deleted: usize,
    pub is_binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawPorcelainItem {
    index_code: char,
    worktree_code: char,
    repo_rel_path: String,
    orig_repo_rel_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GitChangeEntry {
    pub abs_path: PathBuf,
    /// Path relative to the Git repository root (`--show-toplevel`).
    pub repo_rel_path: String,
    /// Path relative to `DirectoryView.root_dir` when inside `root_dir`, or `None` when outside.
    pub local_rel_path: Option<String>,
    pub orig_repo_rel_path: Option<String>,
    pub name: String,
    pub ext: String,
    pub type_label: &'static str,
    pub index_code: char,
    pub worktree_code: char,
    pub stage_kind: GitStageKind,
    pub staged_stat: Option<DiffStat>,
    pub unstaged_stat: Option<DiffStat>,
    pub total_added: usize,
    pub total_deleted: usize,
    pub is_binary: bool,
    pub is_deleted: bool,
    pub size_bytes: u64,
    pub modified: Option<SystemTime>,
}

impl GitChangeEntry {
    fn display_path(&self, show_parent: bool) -> &str {
        if show_parent {
            &self.repo_rel_path
        } else {
            self.local_rel_path.as_deref().unwrap_or(&self.repo_rel_path)
        }
    }

    fn code_pair(&self) -> String {
        match self.stage_kind {
            GitStageKind::Untracked => "?".to_string(),
            GitStageKind::Staged => self.index_code.to_string(),
            GitStageKind::Unstaged => self.worktree_code.to_string(),
            GitStageKind::PartiallyStaged | GitStageKind::Conflict => {
                format!("{}{}", self.index_code, self.worktree_code)
            }
        }
    }

    fn action_verb(&self) -> &'static str {
        let code = match self.stage_kind {
            GitStageKind::Untracked => '?',
            GitStageKind::Conflict => 'U',
            GitStageKind::Staged | GitStageKind::PartiallyStaged => self.index_code,
            GitStageKind::Unstaged => self.worktree_code,
        };
        match code {
            'M' => "Modified",
            'A' => "Added",
            'D' => "Deleted",
            'R' => "Renamed",
            'C' => "Copied",
            'T' => "TypeChanged",
            '?' => "Untracked",
            'U' => "Conflicted",
            _ => "Changed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitRepoStatus {
    pub repo_root: PathBuf,
    pub branch: String,
    /// True when `DirectoryView.root_dir` is a subdirectory inside a parent Git repository.
    pub has_parent_repo: bool,
    pub entries: Vec<GitChangeEntry>,
}

pub fn classify_git_stage(x: char, y: char) -> GitStageKind {
    if matches!(
        (x, y),
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
    ) {
        return GitStageKind::Conflict;
    }
    if x == '?' && y == '?' {
        return GitStageKind::Untracked;
    }
    match (x != ' ', y != ' ') {
        (true, true) => GitStageKind::PartiallyStaged,
        (true, false) => GitStageKind::Staged,
        (false, true) => GitStageKind::Unstaged,
        (false, false) => GitStageKind::Unstaged,
    }
}

fn parse_porcelain_v1_z(bytes: &[u8]) -> Vec<RawPorcelainItem> {
    let mut out = Vec::new();
    let tokens: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        i += 1;
        if tok.len() < 4 || tok[2] != b' ' {
            continue;
        }
        let x = tok[0] as char;
        let y = tok[1] as char;
        if x == '!' && y == '!' {
            continue;
        }
        let path = String::from_utf8_lossy(&tok[3..]).to_string();
        let orig = if (x == 'R' || x == 'C' || y == 'R' || y == 'C') && i < tokens.len() {
            let orig_tok = tokens[i];
            i += 1;
            if orig_tok.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(orig_tok).to_string())
            }
        } else {
            None
        };
        out.push(RawPorcelainItem {
            index_code: x,
            worktree_code: y,
            repo_rel_path: path,
            orig_repo_rel_path: orig,
        });
    }
    out
}

fn parse_numstat_z(bytes: &[u8]) -> HashMap<String, DiffStat> {
    let mut map = HashMap::new();
    let tokens: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        i += 1;
        if tok.is_empty() {
            continue;
        }
        let Ok(s) = std::str::from_utf8(tok) else {
            continue;
        };
        let mut parts = s.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path_part)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let stat = if add_s == "-" || del_s == "-" {
            DiffStat {
                added: 0,
                deleted: 0,
                is_binary: true,
            }
        } else {
            DiffStat {
                added: add_s.parse::<usize>().unwrap_or(0),
                deleted: del_s.parse::<usize>().unwrap_or(0),
                is_binary: false,
            }
        };
        let path = if path_part.is_empty() {
            // Rename/copy format in `git diff --numstat -z`: "<add>\t<del>\t\0<old>\0<new>\0"
            if i + 1 < tokens.len() {
                let new_tok = tokens[i + 1];
                i += 2;
                String::from_utf8_lossy(new_tok).to_string()
            } else {
                continue;
            }
        } else {
            path_part.to_string()
        };
        if !path.is_empty() {
            map.insert(path, stat);
        }
    }
    map
}

fn inspect_untracked_file_stat(path: &Path, size_bytes: u64) -> DiffStat {
    const MAX_LINE_SCAN_BYTES: u64 = 512 * 1024;
    if size_bytes == 0 {
        return DiffStat::default();
    }
    if size_bytes > MAX_LINE_SCAN_BYTES {
        let is_bin = probe_binary_file(path).is_some();
        return DiffStat {
            added: 0,
            deleted: 0,
            is_binary: is_bin,
        };
    }
    let Ok(bytes) = fs::read(path) else {
        return DiffStat::default();
    };
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return DiffStat {
            added: 0,
            deleted: 0,
            is_binary: true,
        };
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => {
            let lines = text.lines().count();
            DiffStat {
                added: lines,
                deleted: 0,
                is_binary: false,
            }
        }
        Err(_) => DiffStat {
            added: 0,
            deleted: 0,
            is_binary: true,
        },
    }
}

/// Probe Git status for `view_root`.
/// - Returns `None` if `view_root` is NOT inside a Git repository (child `.git` repos are ignored).
/// - When `view_root` is a subdirectory of a parent Git repository, sets `has_parent_repo = true`
///   and populates `local_rel_path` only for files residing inside `view_root`.
pub fn probe_git_repo_status(view_root: &Path) -> Option<GitRepoStatus> {
    let canon_view = fs::canonicalize(view_root).unwrap_or_else(|_| view_root.to_path_buf());
    let top_out = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(&canon_view)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !top_out.status.success() {
        return None;
    }
    let top_str = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    if top_str.is_empty() {
        return None;
    }
    let repo_root = fs::canonicalize(Path::new(&top_str)).unwrap_or_else(|_| PathBuf::from(&top_str));
    let has_parent_repo = canon_view != repo_root && canon_view.starts_with(&repo_root);

    let branch = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(&repo_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["--no-optional-locks", "-C"])
                .arg(&repo_root)
                .args(["symbolic-ref", "--short", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "HEAD".to_string());

    let status_out = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(&repo_root)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }

    let raw_items = parse_porcelain_v1_z(&status_out.stdout);

    let staged_stats = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(&repo_root)
        .args(["diff", "--cached", "--numstat", "-z"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_numstat_z(&o.stdout))
        .unwrap_or_default();

    let unstaged_stats = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(&repo_root)
        .args(["diff", "--numstat", "-z"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_numstat_z(&o.stdout))
        .unwrap_or_default();

    let mut entries = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let abs_path = repo_root.join(&raw.repo_rel_path);
        let local_rel_path = if !has_parent_repo {
            Some(raw.repo_rel_path.clone())
        } else {
            abs_path
                .strip_prefix(&canon_view)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        };
        let stage_kind = classify_git_stage(raw.index_code, raw.worktree_code);
        let is_deleted = raw.worktree_code == 'D'
            || (raw.index_code == 'D' && raw.worktree_code == ' ');

        let meta = fs::metadata(&abs_path).ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta.and_then(|m| m.modified().ok());

        let staged_stat = staged_stats.get(&raw.repo_rel_path).copied();
        let unstaged_stat = if stage_kind == GitStageKind::Untracked {
            Some(inspect_untracked_file_stat(&abs_path, size_bytes))
        } else {
            unstaged_stats.get(&raw.repo_rel_path).copied()
        };

        let total_added = staged_stat.map(|s| s.added).unwrap_or(0)
            + unstaged_stat.map(|s| s.added).unwrap_or(0);
        let total_deleted = staged_stat.map(|s| s.deleted).unwrap_or(0)
            + unstaged_stat.map(|s| s.deleted).unwrap_or(0);
        let is_binary = staged_stat.is_some_and(|s| s.is_binary)
            || unstaged_stat.is_some_and(|s| s.is_binary);

        let name = abs_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&raw.repo_rel_path)
            .to_string();
        let (ext, type_label) = classify_file_ext(Some(&abs_path), &name);

        entries.push(GitChangeEntry {
            abs_path,
            repo_rel_path: raw.repo_rel_path,
            local_rel_path,
            orig_repo_rel_path: raw.orig_repo_rel_path,
            name,
            ext,
            type_label,
            index_code: raw.index_code,
            worktree_code: raw.worktree_code,
            stage_kind,
            staged_stat,
            unstaged_stat,
            total_added,
            total_deleted,
            is_binary,
            is_deleted,
            size_bytes,
            modified,
        });
    }

    entries.sort_by(|a, b| {
        a.stage_kind
            .cmp(&b.stage_kind)
            .then_with(|| a.repo_rel_path.cmp(&b.repo_rel_path))
    });

    Some(GitRepoStatus {
        repo_root,
        branch,
        has_parent_repo,
        entries,
    })
}

/// Split a 5-segment diff proportion bar into (green_added, red_deleted, neutral_rest).
fn diff_bar_segments(added: usize, deleted: usize) -> (usize, usize, usize) {
    const SLOTS: usize = 5;
    let total = added + deleted;
    if total == 0 {
        return (0, 0, SLOTS);
    }
    let active = if total <= 2 {
        1
    } else if total <= 10 {
        2
    } else if total <= 40 {
        3
    } else if total <= 150 {
        4
    } else {
        SLOTS
    };
    let mut green = ((added as f64 / total as f64) * active as f64).round() as usize;
    if added > 0 && green == 0 {
        green = 1;
    }
    if deleted > 0 && green == active && active > 1 {
        green = active - 1;
    }
    let red = active.saturating_sub(green);
    let neutral = SLOTS.saturating_sub(green + red);
    (green, red, neutral)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFilter {
    All,
    Hours24,
    Days7,
    Days30,
}

impl TimeFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All Time",
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
        }
    }

    fn max_age(self) -> Option<Duration> {
        match self {
            Self::All => None,
            Self::Hours24 => Some(Duration::from_secs(24 * 3600)),
            Self::Days7 => Some(Duration::from_secs(7 * 24 * 3600)),
            Self::Days30 => Some(Duration::from_secs(30 * 24 * 3600)),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DirViewEvent {
    OpenFile(PathBuf),
    OpenDirAsTab(PathBuf),
    AddAsWorkspace(PathBuf),
    Renamed { from: PathBuf, to: PathBuf },
    Trashed(PathBuf),
    TreeMutated,
    Status(String),
}

#[derive(Debug, Clone)]
pub struct FlatFileEntry {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub parent_rel: String,
    pub name: String,
    pub ext: String,
    pub type_label: &'static str,
    pub size_bytes: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct DirEntryItem {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub ext: String,
    pub type_label: &'static str,
    pub size_bytes: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct ColumnFilePreview {
    path: PathBuf,
    name: String,
    rel_path: String,
    ext: String,
    type_label: &'static str,
    size_bytes: u64,
    modified: Option<SystemTime>,
    snippet: String,
}

#[derive(Debug, Clone)]
struct VisibleTreeRow {
    depth: usize,
    item: DirEntryItem,
    expanded: bool,
}

pub fn classify_file_ext(path: Option<&Path>, name: &str) -> (String, &'static str) {
    if is_env_file(path, name) {
        return ("env".to_string(), "Env");
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let label = match ext.as_str() {
        "rs" => "Rust",
        "md" | "markdown" | "mdx" => "Markdown",
        "cirru" => "Cirru",
        "env" => "Env",
        "json" | "jsonc" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "sh" | "bash" | "zsh" => "Shell",
        "swift" => "Swift",
        "ts" | "tsx" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "html" | "htm" => "HTML",
        "css" | "scss" => "CSS",
        "py" => "Python",
        "go" => "Go",
        "c" | "h" => "C",
        "cpp" | "cc" | "hpp" => "C++",
        "txt" | "log" => "Text",
        "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "flv" | "wmv" | "m2ts" | "3gp" => {
            "Video"
        }
        "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "aiff" | "caf" => "Audio",
        "png" | "jpg" | "jpeg" | "webp" | "svg" | "gif" | "icns" | "bmp" | "ico" | "tif"
        | "tiff" | "avif" | "heic" | "heif" | "tga" | "qoi" => "Image",
        "wasm" => "Wasm",
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "dmg" | "pkg" => "Archive",
        "exe" | "dll" | "so" | "dylib" | "a" | "o" | "rlib" | "class" | "pyc" | "sqlite"
        | "sqlite3" | "db" | "ttf" | "otf" | "woff" | "woff2" => "Binary",
        "pdf" => "PDF",
        "" => "File",
        _ => "File",
    };
    (ext, label)
}

pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.1} GB", b / GB)
    }
}

pub fn format_relative_time(mtime: Option<SystemTime>, now: SystemTime) -> String {
    let Some(t) = mtime else {
        return "—".to_string();
    };
    let Ok(elapsed) = now.duration_since(t) else {
        return "just now".to_string();
    };
    let secs = elapsed.as_secs();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 30 * 86_400 {
        format!("{}d ago", secs / 86_400)
    } else if secs < 365 * 86_400 {
        format!("{}mo ago", secs / (30 * 86_400))
    } else {
        format!("{}y ago", secs / (365 * 86_400))
    }
}

fn should_skip_entry(name: &str, is_dir: bool, path: &Path, include_dotfiles: bool) -> bool {
    if name == ".DS_Store" {
        return true;
    }
    if is_dir && IGNORED_DIRS.contains(&name) {
        return true;
    }
    if !include_dotfiles && name.starts_with('.') && !is_env_file(Some(path), name) {
        return true;
    }
    false
}

pub fn scan_recursive_files(
    root: &Path,
    include_dotfiles: bool,
    max_files: usize,
) -> Vec<FlatFileEntry> {
    let mut results = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        if results.len() >= max_files {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if results.len() >= max_files {
                break;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Avoid following symlink cycles.
            if ft.is_symlink() {
                continue;
            }
            let is_dir = ft.is_dir();
            if should_skip_entry(name, is_dir, &path, include_dotfiles) {
                continue;
            }
            if is_dir {
                stack.push(path);
            } else if ft.is_file() {
                let meta = entry.metadata().ok();
                let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let modified = meta.and_then(|m| m.modified().ok());
                let rel = path.strip_prefix(root).unwrap_or(&path);
                let rel_path = rel.to_string_lossy().replace('\\', "/");
                let parent_rel = rel
                    .parent()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("{s}/"))
                    .unwrap_or_default();
                let (ext, type_label) = classify_file_ext(Some(&path), name);
                let name_owned = name.to_string();
                results.push(FlatFileEntry {
                    abs_path: path,
                    rel_path,
                    parent_rel,
                    name: name_owned,
                    ext,
                    type_label,
                    size_bytes,
                    modified,
                });
            }
        }
    }

    results.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    results
}

pub fn read_dir_sorted(dir: &Path, include_dotfiles: bool) -> Vec<DirEntryItem> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        if should_skip_entry(name, is_dir, &path, include_dotfiles) {
            continue;
        }
        if !is_dir && !ft.is_file() {
            continue;
        }
        let meta = entry.metadata().ok();
        let size_bytes = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let modified = meta.and_then(|m| m.modified().ok());
        let (ext, type_label) = if is_dir {
            (String::new(), "Folder")
        } else {
            classify_file_ext(Some(&path), name)
        };
        let name_owned = name.to_string();
        items.push(DirEntryItem {
            name: name_owned,
            path,
            is_dir,
            ext,
            type_label,
            size_bytes,
            modified,
        });
    }
    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    items
}

pub fn next_duplicate_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());

    let candidate_name = |idx: usize| -> String {
        let suffix = if idx == 1 {
            " copy".to_string()
        } else {
            format!(" copy {idx}")
        };
        match ext {
            Some(e) if !e.is_empty() => format!("{stem}{suffix}.{e}"),
            _ => format!("{stem}{suffix}"),
        }
    };

    for idx in 1..1000 {
        let cand = parent.join(candidate_name(idx));
        if !cand.exists() {
            return cand;
        }
    }
    parent.join(candidate_name(1000))
}

pub fn next_trash_dest(trash_dir: &Path, file_name: &str) -> PathBuf {
    let direct = trash_dir.join(file_name);
    if !direct.exists() {
        return direct;
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let ext = p.extension().and_then(|e| e.to_str());
    for idx in 2..1000 {
        let name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} {idx}.{e}"),
            _ => format!("{stem} {idx}"),
        };
        let cand = trash_dir.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    trash_dir.join(format!("{file_name}.trashed"))
}

pub fn reveal_in_finder(path: &Path) {
    let _ = Command::new("open").arg("-R").arg(path).spawn();
}

pub fn move_to_trash(path: &Path) -> Result<(), String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid path".to_string())?;
    if let Ok(home) = std::env::var("HOME") {
        let trash_dir = PathBuf::from(home).join(".Trash");
        if trash_dir.is_dir() {
            let dest = next_trash_dest(&trash_dir, file_name);
            if fs::rename(path, &dest).is_ok() {
                return Ok(());
            }
        }
    }
    // Cross-volume fallback via Finder AppleScript.
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let script = format!("tell application \"Finder\" to delete POSIX file \"{escaped}\"");
    let out = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|e| format!("Failed to invoke Finder Trash: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn load_safe_file_preview(root_dir: &Path, item: &DirEntryItem) -> ColumnFilePreview {
    let rel_path = item
        .path
        .strip_prefix(root_dir)
        .unwrap_or(&item.path)
        .to_string_lossy()
        .replace('\\', "/");

    let snippet = if is_env_file(Some(&item.path), &item.name) {
        ENV_PROTECTED_MARKER.to_string()
    } else if let Some(bin_kind) = probe_binary_file(&item.path) {
        match bin_kind {
            BinaryKind::Wasm => match parse_wasm_file(&item.path) {
                Ok(s) => {
                    let exports_preview: Vec<String> = s
                        .exports
                        .iter()
                        .take(8)
                        .map(|e| format!("{} {}", e.kind, e.name))
                        .collect();
                    let mut out = format!(
                        "WebAssembly v{}\nSections: {} · Imports: {} · Exports: {}",
                        s.version,
                        s.sections.len(),
                        s.total_imports,
                        s.total_exports
                    );
                    if !exports_preview.is_empty() {
                        out.push_str("\n\nExports:\n  ");
                        out.push_str(&exports_preview.join("\n  "));
                    }
                    out
                }
                Err(_) => "WebAssembly binary (open tab for Hex View)".to_string(),
            },
            _ => {
                let mut buf = vec![0u8; 128];
                let n = fs::File::open(&item.path)
                    .and_then(|mut f| f.read(&mut buf))
                    .unwrap_or(0);
                buf.truncate(n);
                let magic = detect_magic_summary(&buf, bin_kind);
                if buf.is_empty() {
                    format!("{magic} (0 bytes)")
                } else {
                    format!("{magic}\n\n{}", format_hex_snippet(&buf, 8))
                }
            }
        }
    } else {
        match fs::File::open(&item.path) {
            Ok(mut f) => {
                let mut buf = vec![0u8; 4096];
                match f.read(&mut buf) {
                    Ok(n) => {
                        buf.truncate(n);
                        if buf.contains(&0) {
                            "(Binary file)".to_string()
                        } else {
                            match String::from_utf8(buf) {
                                Ok(s) => {
                                    let lines: Vec<&str> = s.lines().take(30).collect();
                                    if lines.is_empty() {
                                        "(Empty file)".to_string()
                                    } else {
                                        lines.join("\n")
                                    }
                                }
                                Err(_) => "(Binary or non-UTF-8 file)".to_string(),
                            }
                        }
                    }
                    Err(e) => format!("(Unreadable: {e})"),
                }
            }
            Err(e) => format!("(Unreadable: {e})"),
        }
    };

    ColumnFilePreview {
        path: item.path.clone(),
        name: item.name.clone(),
        rel_path,
        ext: item.ext.clone(),
        type_label: item.type_label,
        size_bytes: item.size_bytes,
        modified: item.modified,
        snippet,
    }
}

/// Split a filename for Columns view across up to 2 lines:
/// - `<= line_chars`: 1 line
/// - `<= line_chars * 2`: 2 lines showing 100% of the filename (preferring `_`, `-`, `.`, ` ` break)
/// - `> line_chars * 2`: 2 lines with middle ellipsis (`head` on line 1, `…tail.ext` on line 2)
///   so both the start AND the ending + extension are always visible.
pub fn format_column_filename_two_lines(name: &str, line_chars: usize) -> (String, Option<String>) {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= line_chars || line_chars < 6 {
        return (name.to_string(), None);
    }
    if chars.len() <= line_chars * 2 {
        let min_break = line_chars.saturating_sub(8).max(4);
        let break_pos = (min_break..=line_chars)
            .rev()
            .find(|&idx| {
                matches!(
                    chars.get(idx.saturating_sub(1)),
                    Some('_' | '-' | '.' | ' ')
                )
            })
            .unwrap_or(line_chars);
        let l1: String = chars[..break_pos].iter().collect();
        let l2: String = chars[break_pos..].iter().collect();
        return (l1, Some(l2));
    }
    let l1: String = chars[..line_chars].iter().collect();
    let tail_len = line_chars.saturating_sub(1);
    let tail_start = chars.len().saturating_sub(tail_len);
    let l2 = format!("…{}", chars[tail_start..].iter().collect::<String>());
    (l1, Some(l2))
}

pub struct DirectoryView {
    root_dir: PathBuf,
    mode: DirViewMode,
    show_dotfiles: bool,
    time_filter: TimeFilter,
    ext_filter: Option<String>,
    cirru_mode: bool,
    filter_input: Entity<InputState>,
    filter_query: String,
    flat_files: Vec<FlatFileEntry>,
    column_dirs: Vec<PathBuf>,
    selected_in_col: Vec<PathBuf>,
    inspector_file: Option<ColumnFilePreview>,
    expanded_tree_dirs: HashSet<PathBuf>,
    selected_tree_dir: Option<PathBuf>,
    git_status: Option<GitRepoStatus>,
    show_parent_git_changes: bool,
    git_stage_filter: GitStageFilter,
    rename_target: Option<PathBuf>,
    rename_input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<DirViewEvent> for DirectoryView {}

fn collapse_newlines_to_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_break = false;
    for ch in s.chars() {
        if ch == '\r' || ch == '\n' {
            if !last_was_break {
                out.push(' ');
                last_was_break = true;
            }
        } else {
            last_was_break = false;
            out.push(ch);
        }
    }
    out
}

fn set_input_value_cursor_end(
    input: &mut InputState,
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut Context<InputState>,
) {
    let value: SharedString = value.into();
    if value.is_empty() {
        input.set_value("", window, cx);
        return;
    }
    if input.value() != value {
        input.select_all(window, cx);
        input.replace(value, window, cx);
    }
    let end = input.text().len();
    if input.selected_range() != (end..end) {
        input.set_selected_range(end..end, cx);
    }
}

impl DirectoryView {
    pub fn new(root_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter by filename or path…")
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("New name…"));

        let filter_sub =
            cx.subscribe_in(&filter_input, window, |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    let raw = input.read(cx).value().to_string();
                    if raw.contains(['\r', '\n']) {
                        let cleaned = collapse_newlines_to_spaces(&raw);
                        this.filter_query = cleaned.clone();
                        input.update(cx, |st, cx| {
                            set_input_value_cursor_end(st, cleaned, window, cx);
                        });
                    } else {
                        this.filter_query = raw;
                    }
                    cx.notify();
                }
            });
        let rename_sub =
            cx.subscribe_in(&rename_input, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename(cx);
                }
            });

        let flat_files = scan_recursive_files(&root_dir, false, MAX_RECURSIVE_FILES);
        let git_status = probe_git_repo_status(&root_dir);
        let mut expanded_tree_dirs = HashSet::new();
        for item in read_dir_sorted(&root_dir, false) {
            if item.is_dir {
                expanded_tree_dirs.insert(item.path);
            }
        }

        Self {
            column_dirs: vec![root_dir.clone()],
            root_dir,
            mode: DirViewMode::Recent,
            show_dotfiles: false,
            time_filter: TimeFilter::All,
            ext_filter: None,
            cirru_mode: false,
            filter_input,
            filter_query: String::new(),
            flat_files,
            selected_in_col: Vec::new(),
            inspector_file: None,
            expanded_tree_dirs,
            selected_tree_dir: None,
            git_status,
            show_parent_git_changes: false,
            git_stage_filter: GitStageFilter::All,
            rename_target: None,
            rename_input,
            _subs: vec![filter_sub, rename_sub],
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.flat_files =
            scan_recursive_files(&self.root_dir, self.show_dotfiles, MAX_RECURSIVE_FILES);
        self.git_status = probe_git_repo_status(&self.root_dir);
        if self.git_status.is_none() && self.mode == DirViewMode::Git {
            self.mode = DirViewMode::Recent;
        }
        // Prune any column dirs or inspector target that no longer exist.
        self.column_dirs.retain(|d| d.is_dir());
        if self.column_dirs.is_empty() {
            self.column_dirs.push(self.root_dir.clone());
        }
        self.selected_in_col.retain(|p| p.exists());
        if let Some(insp) = &self.inspector_file
            && !insp.path.exists()
        {
            self.inspector_file = None;
        }
        if let Some(sel_dir) = &self.selected_tree_dir
            && !sel_dir.is_dir()
        {
            self.selected_tree_dir = None;
        }
        cx.notify();
    }

    pub fn refresh_git(&mut self, cx: &mut Context<Self>) {
        self.git_status = probe_git_repo_status(&self.root_dir);
        if self.git_status.is_none() && self.mode == DirViewMode::Git {
            self.mode = DirViewMode::Recent;
        }
        cx.notify();
    }

    pub fn has_git_repo(&self) -> bool {
        self.git_status.is_some()
    }

    pub fn set_show_parent_git_changes(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_parent_git_changes != show {
            self.show_parent_git_changes = show;
            cx.notify();
        }
    }

    fn scoped_git_entries(&self) -> Vec<&GitChangeEntry> {
        let Some(git) = &self.git_status else {
            return Vec::new();
        };
        git.entries
            .iter()
            .filter(|e| self.show_parent_git_changes || e.local_rel_path.is_some())
            .collect()
    }

    fn filtered_git_entries(&self, now: SystemTime) -> Vec<&GitChangeEntry> {
        let scoped = self.scoped_git_entries();
        let cirru_parsed = self.effective_cirru_query();
        let plain_query = if cirru_parsed.is_none() {
            self.filter_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };

        scoped
            .into_iter()
            .filter(|e| {
                match self.git_stage_filter {
                    GitStageFilter::All => {}
                    GitStageFilter::Staged => {
                        if !matches!(
                            e.stage_kind,
                            GitStageKind::Staged | GitStageKind::PartiallyStaged
                        ) {
                            return false;
                        }
                    }
                    GitStageFilter::Unstaged => {
                        if !matches!(
                            e.stage_kind,
                            GitStageKind::Unstaged | GitStageKind::PartiallyStaged
                        ) {
                            return false;
                        }
                    }
                    GitStageFilter::Untracked => {
                        if e.stage_kind != GitStageKind::Untracked {
                            return false;
                        }
                    }
                    GitStageFilter::Conflict => {
                        if e.stage_kind != GitStageKind::Conflict {
                            return false;
                        }
                    }
                }
                let disp = e.display_path(self.show_parent_git_changes);
                if let Some(Ok(ref cq)) = cirru_parsed {
                    let eval = EvalEntry {
                        rel_path: disp,
                        name: &e.name,
                        is_dir: false,
                        ext: &e.ext,
                        type_label: e.type_label,
                        depth: disp.matches('/').count(),
                        size_bytes: e.size_bytes,
                        modified: e.modified,
                    };
                    if !evaluate_pred(&cq.pred, &eval, now) {
                        return false;
                    }
                } else if !plain_query.is_empty()
                    && !disp.to_ascii_lowercase().contains(&plain_query)
                    && !e.stage_kind.short_badge().to_ascii_lowercase().contains(&plain_query)
                {
                    return false;
                }
                true
            })
            .collect()
    }

    pub fn active_directory(&self) -> PathBuf {
        match self.mode {
            DirViewMode::Columns => self
                .column_dirs
                .last()
                .cloned()
                .unwrap_or_else(|| self.root_dir.clone()),
            DirViewMode::Tree => self
                .selected_tree_dir
                .clone()
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| self.root_dir.clone()),
            DirViewMode::Recent | DirViewMode::Git => self.root_dir.clone(),
        }
    }

    fn start_rename(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        self.rename_target = Some(path);
        self.rename_input.update(cx, |input, cx| {
            set_input_value_cursor_end(input, name, window, cx);
            let fh = input.focus_handle(cx);
            window.focus(&fh, cx);
        });
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(old_path) = self.rename_target.clone() else {
            return;
        };
        let new_name = self.rename_input.read(cx).value().trim().to_string();
        if new_name.is_empty() || new_name.contains('/') || new_name.contains('\0') {
            cx.emit(DirViewEvent::Status("Invalid filename".into()));
            return;
        }
        let parent = old_path.parent().unwrap_or_else(|| Path::new("."));
        let new_path = parent.join(&new_name);
        if new_path == old_path {
            self.rename_target = None;
            cx.notify();
            return;
        }
        if new_path.exists() {
            cx.emit(DirViewEvent::Status(format!(
                "Cannot rename: '{new_name}' already exists"
            )));
            return;
        }
        match fs::rename(&old_path, &new_path) {
            Ok(()) => {
                self.rename_target = None;
                self.refresh(cx);
                cx.emit(DirViewEvent::Renamed {
                    from: old_path,
                    to: new_path,
                });
                cx.emit(DirViewEvent::Status(format!("Renamed to {new_name}")));
            }
            Err(err) => {
                cx.emit(DirViewEvent::Status(format!("Rename failed: {err}")));
            }
        }
    }

    fn duplicate_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !path.is_file() {
            return;
        }
        let dest = next_duplicate_path(&path);
        match fs::copy(&path, &dest) {
            Ok(_) => {
                let name = dest
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("copy")
                    .to_string();
                self.refresh(cx);
                cx.emit(DirViewEvent::TreeMutated);
                cx.emit(DirViewEvent::Status(format!("Duplicated as {name}")));
            }
            Err(err) => {
                cx.emit(DirViewEvent::Status(format!("Duplicate failed: {err}")));
            }
        }
    }

    fn trash_entry(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("item")
            .to_string();
        match move_to_trash(&path) {
            Ok(()) => {
                self.refresh(cx);
                cx.emit(DirViewEvent::Trashed(path));
                cx.emit(DirViewEvent::Status(format!("Moved '{name}' to Trash")));
            }
            Err(err) => {
                cx.emit(DirViewEvent::Status(format!("Move to Trash failed: {err}")));
            }
        }
    }

    fn build_context_menu(
        &self,
        path: PathBuf,
        is_dir: bool,
        weak: WeakEntity<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let root_dir = self.root_dir.clone();
        move |mut menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>| {
            let p_open = path.clone();
            let w_open = weak.clone();
            if is_dir {
                let p_ws = path.clone();
                let w_ws = weak.clone();
                menu = menu
                    .item(
                        PopupMenuItem::new("Add as New Workspace")
                            .icon(IconName::Plus)
                            .on_click(move |_, _, cx| {
                                if let Some(view) = w_ws.upgrade() {
                                    view.update(cx, |_, cx| {
                                        cx.emit(DirViewEvent::AddAsWorkspace(p_ws.clone()));
                                    });
                                }
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Open Folder View")
                            .icon(IconName::LayoutDashboard)
                            .on_click(move |_, _, cx| {
                                if let Some(view) = w_open.upgrade() {
                                    view.update(cx, |_, cx| {
                                        cx.emit(DirViewEvent::OpenDirAsTab(p_open.clone()));
                                    });
                                }
                            }),
                    );
            } else {
                menu = menu.item(
                    PopupMenuItem::new("Open in Buffer")
                        .icon(IconName::FileText)
                        .on_click(move |_, _, cx| {
                            if let Some(view) = w_open.upgrade() {
                                view.update(cx, |_, cx| {
                                    cx.emit(DirViewEvent::OpenFile(p_open.clone()));
                                });
                            }
                        }),
                );
                if let Some(parent) = path.parent()
                    && parent != root_dir
                {
                    let p_ws = parent.to_path_buf();
                    let w_ws = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Add Parent Folder as Workspace")
                            .icon(IconName::Plus)
                            .on_click(move |_, _, cx| {
                                if let Some(view) = w_ws.upgrade() {
                                    view.update(cx, |_, cx| {
                                        cx.emit(DirViewEvent::AddAsWorkspace(p_ws.clone()));
                                    });
                                }
                            }),
                    );
                }
            }

            let p_finder = path.clone();
            let p_copy = path.clone();
            let p_rel = path
                .strip_prefix(&root_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let w_copy1 = weak.clone();
            let w_copy2 = weak.clone();

            menu = menu
                .separator()
                .item(
                    PopupMenuItem::new("Reveal in Finder")
                        .icon(IconName::ExternalLink)
                        .on_click(move |_, _, _| {
                            reveal_in_finder(&p_finder);
                        }),
                )
                .item(
                    PopupMenuItem::new("Copy Path")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            let s = p_copy.display().to_string();
                            cx.write_to_clipboard(ClipboardItem::new_string(s));
                            if let Some(view) = w_copy1.upgrade() {
                                view.update(cx, |_, cx| {
                                    cx.emit(DirViewEvent::Status("Copied path".into()));
                                });
                            }
                        }),
                )
                .item(PopupMenuItem::new("Copy Relative Path").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(p_rel.clone()));
                    if let Some(view) = w_copy2.upgrade() {
                        view.update(cx, |_, cx| {
                            cx.emit(DirViewEvent::Status("Copied relative path".into()));
                        });
                    }
                }));

            let p_rename = path.clone();
            let w_rename = weak.clone();
            menu = menu.separator().item(
                PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                    if let Some(view) = w_rename.upgrade() {
                        view.update(cx, |this, cx| {
                            this.start_rename(p_rename.clone(), window, cx);
                        });
                    }
                }),
            );

            if !is_dir {
                let p_dup = path.clone();
                let w_dup = weak.clone();
                menu = menu.item(PopupMenuItem::new("Duplicate").on_click(move |_, _, cx| {
                    if let Some(view) = w_dup.upgrade() {
                        view.update(cx, |this, cx| {
                            this.duplicate_file(p_dup.clone(), cx);
                        });
                    }
                }));
            }

            let p_trash = path.clone();
            let w_trash = weak.clone();
            menu = menu.separator().item(
                PopupMenuItem::new("Move to Trash")
                    .icon(IconName::Delete)
                    .danger()
                    .on_click(move |_, _, cx| {
                        if let Some(view) = w_trash.upgrade() {
                            view.update(cx, |this, cx| {
                                this.trash_entry(p_trash.clone(), cx);
                            });
                        }
                    }),
            );

            menu
        }
    }

    fn compute_top_extensions(&self) -> Vec<(String, usize)> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for f in &self.flat_files {
            *counts.entry(f.ext.clone()).or_insert(0) += 1;
        }
        let mut vec: Vec<(String, usize)> = counts.into_iter().collect();
        vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        vec.truncate(8);
        vec
    }

    pub fn set_mode(&mut self, mode: DirViewMode, cx: &mut Context<Self>) {
        self.mode = mode;
        cx.notify();
    }

    pub fn set_dotfiles(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_dotfiles != show {
            self.show_dotfiles = show;
            self.refresh(cx);
        }
    }

    pub fn clear_all_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_query.clear();
        self.ext_filter = None;
        self.time_filter = TimeFilter::All;
        self.cirru_mode = false;
        self.filter_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder("Filter by filename or path…", window, cx);
        });
        cx.notify();
    }

    pub fn apply_cirru_query_str(
        &mut self,
        query_str: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let trimmed = query_str.trim();
        if trimmed.is_empty() {
            self.clear_all_filters(window, cx);
            return Ok(());
        }
        let parsed = parse_cirru_query(trimmed)?;
        let canonical = parsed.to_canonical_cirru();
        if parsed.include_dotfiles == Some(true) && !self.show_dotfiles {
            self.show_dotfiles = true;
            self.refresh(cx);
        }
        self.cirru_mode = true;
        self.ext_filter = None;
        self.time_filter = TimeFilter::All;
        self.filter_query = canonical.clone();
        self.filter_input.update(cx, |input, cx| {
            set_input_value_cursor_end(input, canonical, window, cx);
            input.set_placeholder("filter (type video) (within 7d) (sort mtime desc)", window, cx);
        });
        cx.notify();
        Ok(())
    }

    fn effective_cirru_query(&self) -> Option<Result<DirQuery, String>> {
        let trimmed = self.filter_query.trim();
        if trimmed.is_empty() {
            return None;
        }
        if self.cirru_mode || is_cirru_query_text(trimmed) {
            Some(parse_cirru_query(trimmed))
        } else {
            None
        }
    }

    pub fn short_status_label(&self, now: SystemTime) -> String {
        let mode_str = match self.mode {
            DirViewMode::Recent => "recent",
            DirViewMode::Columns => "columns",
            DirViewMode::Tree => "tree",
            DirViewMode::Git => "git",
        };
        let total = self.flat_files.len();
        if self.mode == DirViewMode::Recent {
            let matched = self.filtered_recent_files(now).len();
            format!("dir:{mode_str} ({matched}/{total})")
        } else if self.mode == DirViewMode::Git {
            let visible = self.filtered_git_entries(now).len();
            format!("dir:git ({visible} uncommitted)")
        } else {
            format!("dir:{mode_str} ({total})")
        }
    }

    pub fn active_query_text(&self) -> &str {
        self.filter_query.trim()
    }

    fn visible_entries_for_current_mode(
        &self,
        now: SystemTime,
        limit: Option<usize>,
    ) -> (usize, Vec<QueryEntryDto>) {
        let tz = local_tz_offset_secs();
        match self.mode {
            DirViewMode::Recent => {
                let matched = self.filtered_recent_files(now);
                let total = matched.len();
                let take_n = limit.unwrap_or(total);
                let entries = matched
                    .into_iter()
                    .take(take_n)
                    .enumerate()
                    .map(|(i, f)| {
                        let depth = f.rel_path.matches('/').count();
                        let modified_unix = f
                            .modified
                            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs());
                        QueryEntryDto {
                            ref_id: format!("entry:{}", i + 1),
                            abs_path: f.abs_path.display().to_string(),
                            rel_path: f.rel_path.clone(),
                            name: f.name.clone(),
                            is_dir: false,
                            ext: f.ext.clone(),
                            type_label: f.type_label.to_string(),
                            depth,
                            size_bytes: f.size_bytes,
                            modified_unix,
                            modified_local: format_local_datetime(f.modified, tz),
                        }
                    })
                    .collect();
                (total, entries)
            }
            DirViewMode::Columns => {
                let active_dir = self
                    .column_dirs
                    .last()
                    .cloned()
                    .unwrap_or_else(|| self.root_dir.clone());
                let cirru_parsed = self.effective_cirru_query();
                let plain_query = if cirru_parsed.is_none() {
                    self.filter_query.trim().to_ascii_lowercase()
                } else {
                    String::new()
                };
                let filtered: Vec<DirEntryItem> = read_dir_sorted(&active_dir, self.show_dotfiles)
                    .into_iter()
                    .filter(|item| {
                        if let Some(Ok(ref cq)) = cirru_parsed {
                            if !item.is_dir {
                                let rel = item
                                    .path
                                    .strip_prefix(&self.root_dir)
                                    .unwrap_or(&item.path)
                                    .to_string_lossy()
                                    .replace('\\', "/");
                                let eval = EvalEntry {
                                    rel_path: &rel,
                                    name: &item.name,
                                    is_dir: false,
                                    ext: &item.ext,
                                    type_label: item.type_label,
                                    depth: rel.matches('/').count(),
                                    size_bytes: item.size_bytes,
                                    modified: item.modified,
                                };
                                return evaluate_pred(&cq.pred, &eval, now);
                            }
                            true
                        } else if !plain_query.is_empty() {
                            item.name.to_ascii_lowercase().contains(&plain_query)
                        } else {
                            true
                        }
                    })
                    .collect();
                let total = filtered.len();
                let take_n = limit.unwrap_or(total);
                let entries = filtered
                    .into_iter()
                    .take(take_n)
                    .enumerate()
                    .map(|(i, item)| {
                        let rel_path = item
                            .path
                            .strip_prefix(&self.root_dir)
                            .unwrap_or(&item.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let depth = rel_path.matches('/').count();
                        let modified_unix = item
                            .modified
                            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs());
                        QueryEntryDto {
                            ref_id: format!("entry:{}", i + 1),
                            abs_path: item.path.display().to_string(),
                            rel_path,
                            name: item.name,
                            is_dir: item.is_dir,
                            ext: item.ext,
                            type_label: item.type_label.to_string(),
                            depth,
                            size_bytes: item.size_bytes,
                            modified_unix,
                            modified_local: format_local_datetime(item.modified, tz),
                        }
                    })
                    .collect();
                (total, entries)
            }
            DirViewMode::Tree => {
                let rows = self.collect_visible_tree_rows();
                let total = rows.len();
                let take_n = limit.unwrap_or(total);
                let entries = rows
                    .into_iter()
                    .take(take_n)
                    .enumerate()
                    .map(|(i, row)| {
                        let rel_path = row
                            .item
                            .path
                            .strip_prefix(&self.root_dir)
                            .unwrap_or(&row.item.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let modified_unix = row
                            .item
                            .modified
                            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs());
                        QueryEntryDto {
                            ref_id: format!("entry:{}", i + 1),
                            abs_path: row.item.path.display().to_string(),
                            rel_path,
                            name: row.item.name,
                            is_dir: row.item.is_dir,
                            ext: row.item.ext,
                            type_label: row.item.type_label.to_string(),
                            depth: row.depth,
                            size_bytes: row.item.size_bytes,
                            modified_unix,
                            modified_local: format_local_datetime(row.item.modified, tz),
                        }
                    })
                    .collect();
                (total, entries)
            }
            DirViewMode::Git => {
                let rows = self.filtered_git_entries(now);
                let total = rows.len();
                let take_n = limit.unwrap_or(total);
                let entries = rows
                    .into_iter()
                    .take(take_n)
                    .enumerate()
                    .map(|(i, e)| {
                        let rel_path = e.display_path(self.show_parent_git_changes).to_string();
                        let depth = rel_path.matches('/').count();
                        let modified_unix = e
                            .modified
                            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs());
                        QueryEntryDto {
                            ref_id: format!("entry:{}", i + 1),
                            abs_path: e.abs_path.display().to_string(),
                            rel_path,
                            name: e.name.clone(),
                            is_dir: false,
                            ext: e.ext.clone(),
                            type_label: format!(
                                "{} · {}",
                                e.stage_kind.short_badge(),
                                e.action_verb()
                            ),
                            depth,
                            size_bytes: e.size_bytes,
                            modified_unix,
                            modified_local: format_local_datetime(e.modified, tz),
                        }
                    })
                    .collect();
                (total, entries)
            }
        }
    }

    pub fn resolve_open_target(
        &self,
        raw_target: &str,
        now: SystemTime,
    ) -> Result<(PathBuf, bool), String> {
        let trimmed = raw_target.trim();
        if trimmed.is_empty() {
            return Err("Target cannot be empty (e.g. `entry:1`, `1`, `selected`, or a relative path)".into());
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "selected" || lower == "sel" {
            let p = match self.mode {
                DirViewMode::Columns => self
                    .selected_in_col
                    .last()
                    .cloned()
                    .or_else(|| self.column_dirs.last().cloned()),
                DirViewMode::Tree => self.selected_tree_dir.clone(),
                DirViewMode::Recent | DirViewMode::Git => None,
            };
            if let Some(path) = p
                && path.exists()
            {
                let is_dir = path.is_dir();
                return Ok((path, is_dir));
            }
            return Err("No item is currently selected in the Directory View".into());
        }

        // Parse `entry:N`, `buf:X#entry:N`, `#N`, or `N`
        let idx_part = if let Some((_, rhs)) = trimmed.split_once("#entry:") {
            Some(rhs)
        } else if let Some(rhs) = trimmed.strip_prefix("entry:") {
            Some(rhs)
        } else if let Some(rhs) = trimmed.strip_prefix("ENTRY:") {
            Some(rhs)
        } else if let Some(rhs) = trimmed.strip_prefix('#') {
            Some(rhs)
        } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
            Some(trimmed)
        } else {
            None
        };

        if let Some(num_str) = idx_part
            && let Ok(one_based) = num_str.parse::<usize>()
        {
            if one_based == 0 {
                return Err("Entry index is 1-based (start at `entry:1`)".into());
            }
            let (total, entries) = self.visible_entries_for_current_mode(now, None);
            if let Some(e) = entries.get(one_based - 1) {
                return Ok((PathBuf::from(&e.abs_path), e.is_dir));
            }
            return Err(format!(
                "Entry `entry:{one_based}` out of range ({total} visible entries)"
            ));
        }

        // Fallback: relative or absolute path
        let cand = PathBuf::from(trimmed);
        let abs = if cand.is_absolute() {
            cand
        } else {
            self.root_dir.join(cand)
        };
        if abs.exists() {
            let is_dir = abs.is_dir();
            Ok((abs, is_dir))
        } else {
            Err(format!("Path not found in Directory View: {}", abs.display()))
        }
    }

    pub fn status_dto(&self, tab_id: u64, now: SystemTime) -> DirViewStatusDto {
        let (matched_count, entries) = self.visible_entries_for_current_mode(now, Some(50));
        let mode_str = match self.mode {
            DirViewMode::Recent => "recent",
            DirViewMode::Columns => "columns",
            DirViewMode::Tree => "tree",
            DirViewMode::Git => "git",
        };
        let time_filter = match self.time_filter {
            TimeFilter::All => "all",
            TimeFilter::Hours24 => "24h",
            TimeFilter::Days7 => "7d",
            TimeFilter::Days30 => "30d",
        };
        let (canonical_query, query_error) = match self.effective_cirru_query() {
            Some(Ok(q)) => (Some(q.to_canonical_cirru()), None),
            Some(Err(e)) => (None, Some(e)),
            None => (None, None),
        };
        let active_column_dir = if self.mode == DirViewMode::Columns {
            self.column_dirs.last().map(|p| p.display().to_string())
        } else {
            None
        };
        let selected_path_buf = match self.mode {
            DirViewMode::Columns => self.selected_in_col.last().cloned(),
            DirViewMode::Tree => self.selected_tree_dir.clone(),
            DirViewMode::Recent | DirViewMode::Git => None,
        };
        let selected_path = selected_path_buf.as_ref().map(|p| p.display().to_string());
        let selected_ref = selected_path.as_deref().and_then(|sp| {
            entries
                .iter()
                .find(|e| e.abs_path == sp)
                .map(|e| e.ref_id.clone())
        });
        let git_uncommitted_count = self.scoped_git_entries().len();

        DirViewStatusDto {
            ref_id: format!("buf:{tab_id}"),
            tab_id,
            root_dir: self.root_dir.display().to_string(),
            active_dir: self.active_directory().display().to_string(),
            mode: mode_str.to_string(),
            cirru_mode: self.cirru_mode || is_cirru_query_text(&self.filter_query),
            query: self.filter_query.clone(),
            canonical_query,
            query_error,
            time_filter: time_filter.to_string(),
            ext_filter: self.ext_filter.clone(),
            dotfiles: self.show_dotfiles,
            active_column_dir,
            selected_ref,
            selected_path,
            total_files: self.flat_files.len(),
            matched_count,
            has_git: self.git_status.is_some(),
            git_branch: self.git_status.as_ref().map(|g| g.branch.clone()),
            git_repo_root: self
                .git_status
                .as_ref()
                .map(|g| g.repo_root.display().to_string()),
            git_has_parent_repo: self.git_status.as_ref().is_some_and(|g| g.has_parent_repo),
            git_show_parent: self.show_parent_git_changes,
            git_uncommitted_count,
            entries,
        }
    }

    fn filtered_recent_files(&self, now: SystemTime) -> Vec<&FlatFileEntry> {
        let max_age = self.time_filter.max_age();
        let cirru_parsed = self.effective_cirru_query();
        let plain_query = if cirru_parsed.is_none() {
            self.filter_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };

        let mut list: Vec<&FlatFileEntry> = self
            .flat_files
            .iter()
            .filter(|f| {
                if let Some(ext) = &self.ext_filter
                    && &f.ext != ext
                {
                    return false;
                }
                if let Some(limit) = max_age {
                    let Some(m) = f.modified else {
                        return false;
                    };
                    if let Ok(elapsed) = now.duration_since(m)
                        && elapsed > limit
                    {
                        return false;
                    }
                }
                if let Some(Ok(ref cq)) = cirru_parsed {
                    let depth = f.rel_path.matches('/').count();
                    let eval = EvalEntry {
                        rel_path: &f.rel_path,
                        name: &f.name,
                        is_dir: false,
                        ext: &f.ext,
                        type_label: f.type_label,
                        depth,
                        size_bytes: f.size_bytes,
                        modified: f.modified,
                    };
                    if !evaluate_pred(&cq.pred, &eval, now) {
                        return false;
                    }
                } else if !plain_query.is_empty()
                    && !f.rel_path.to_ascii_lowercase().contains(&plain_query)
                    && !f.type_label.to_ascii_lowercase().contains(&plain_query)
                {
                    return false;
                }
                true
            })
            .collect();

        if let Some(Ok(ref cq)) = cirru_parsed {
            list.sort_by(|a, b| {
                let ord = match cq.sort_field {
                    SortField::Mtime => a.modified.cmp(&b.modified),
                    SortField::Size => a.size_bytes.cmp(&b.size_bytes),
                    SortField::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    SortField::Path => a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()),
                    SortField::Ext => a.ext.cmp(&b.ext),
                };
                let ord = if cq.sort_desc { ord.reverse() } else { ord };
                ord.then_with(|| a.rel_path.cmp(&b.rel_path))
            });
            if let Some(lim) = cq.limit {
                list.truncate(lim);
            }
        }

        list
    }

    fn collect_visible_tree_rows(&self) -> Vec<VisibleTreeRow> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        let mut rows = Vec::new();
        self.walk_tree_rows(&self.root_dir, 0, &query, &mut rows);
        rows
    }

    fn walk_tree_rows(
        &self,
        dir: &Path,
        depth: usize,
        query: &str,
        out: &mut Vec<VisibleTreeRow>,
    ) {
        if depth > MAX_TREE_DEPTH || out.len() >= 1500 {
            return;
        }
        for item in read_dir_sorted(dir, self.show_dotfiles) {
            let expanded = item.is_dir && self.expanded_tree_dirs.contains(&item.path);
            let matches_query =
                query.is_empty() || item.name.to_ascii_lowercase().contains(query);
            if item.is_dir {
                out.push(VisibleTreeRow {
                    depth,
                    item: item.clone(),
                    expanded,
                });
                if expanded {
                    self.walk_tree_rows(&item.path, depth + 1, query, out);
                }
            } else if matches_query {
                out.push(VisibleTreeRow {
                    depth,
                    item,
                    expanded: false,
                });
            }
        }
    }

    fn render_recent_view(&self, now: SystemTime, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;

        let filtered = self.filtered_recent_files(now);
        let weak = cx.entity().downgrade();

        let table_header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_4()
            .py_1p5()
            .bg(tab_bar.opacity(0.65))
            .border_b_1()
            .border_color(border.opacity(0.75))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted_fg)
            .child(div().w(px(28.0)).flex_shrink_0().text_right().child("#"))
            .child(div().flex_1().min_w_0().child("FILE"))
            .child(div().w(px(120.0)).flex_shrink_0().child("TYPE"))
            .child(div().w(px(70.0)).flex_shrink_0().text_right().child("SIZE"))
            .child(
                div()
                    .w(px(76.0))
                    .flex_shrink_0()
                    .text_right()
                    .child("MODIFIED"),
            );

        let mut list = div()
            .id("recent-files-scroll")
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col();

        if filtered.is_empty() {
            list = list.child(
                div()
                    .px_4()
                    .py_8()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("No matching files."),
            );
        } else {
            for (idx, entry) in filtered.iter().enumerate() {
                let path_click = entry.abs_path.clone();
                let ext_badge = if entry.ext.is_empty() {
                    "—".to_string()
                } else {
                    format!(".{}", entry.ext)
                };
                let size_str = format_file_size(entry.size_bytes);
                let time_str = format_relative_time(entry.modified, now);
                let entry_num = idx + 1;
                let tip = format!("entry:{entry_num} · {}", entry.abs_path.display());
                let menu_fn = self.build_context_menu(entry.abs_path.clone(), false, weak.clone());

                list = list.child(
                    div()
                        .id(ElementId::Name(format!("recent-row-{idx}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_1p5()
                        .border_b_1()
                        .border_color(border.opacity(0.35))
                        .cursor_pointer()
                        .hover(move |s| s.bg(muted.opacity(0.3)))
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DirViewEvent::OpenFile(path_click.clone()));
                        }))
                        .child(
                            div()
                                .w(px(28.0))
                                .flex_shrink_0()
                                .text_right()
                                .font_family("Menlo")
                                .text_size(px(10.5))
                                .text_color(muted_fg.opacity(0.55))
                                .child(format!("{entry_num}")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .mr_2()
                                        .flex_shrink_0()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(12.0))
                                                .text_color(muted_fg.opacity(0.75)),
                                        ),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_middle()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(fg)
                                        .child(entry.name.clone()),
                                )
                                .when(!entry.parent_rel.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .pl_2()
                                                    .w_full()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_ellipsis()
                                                    .font_family("Menlo")
                                                    .text_size(px(11.0))
                                                    .text_color(muted_fg.opacity(0.65))
                                                    .child(entry.parent_rel.clone()),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w(px(120.0))
                                .flex_shrink_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(secondary)
                                        .font_family("Menlo")
                                        .text_size(px(10.5))
                                        .text_color(fg.opacity(0.85))
                                        .flex_shrink_0()
                                        .child(ext_badge),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(muted_fg.opacity(0.8))
                                        .truncate()
                                        .child(entry.type_label),
                                ),
                        )
                        .child(
                            div()
                                .w(px(70.0))
                                .flex_shrink_0()
                                .text_right()
                                .font_family("Menlo")
                                .text_size(px(11.0))
                                .text_color(muted_fg.opacity(0.75))
                                .child(size_str),
                        )
                        .child(
                            div()
                                .w(px(76.0))
                                .flex_shrink_0()
                                .text_right()
                                .font_family("Menlo")
                                .text_size(px(11.0))
                                .text_color(muted_fg)
                                .child(time_str),
                        )
                        .context_menu(menu_fn),
                );
            }
        }

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(table_header)
            .child(list)
            .into_any_element()
    }

    fn render_columns_view(&self, now: SystemTime, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let tab_bar = theme.tab_bar;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;
        let accent = theme.primary;

        let cirru_parsed = self.effective_cirru_query();
        let query = if cirru_parsed.is_none() {
            self.filter_query.trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let weak = cx.entity().downgrade();

        let mut row = div()
            .id("columns-view-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_x_scroll()
            .flex()
            .flex_row();

        for (col_idx, dir_path) in self.column_dirs.iter().enumerate() {
            let entries = read_dir_sorted(dir_path, self.show_dotfiles);
            let selected_path = self.selected_in_col.get(col_idx).cloned();

            let mut col_list = div()
                .id(ElementId::Name(format!("col-scroll-{col_idx}").into()))
                .flex_1()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_0p5()
                .p_1p5();

            let mut rendered_count = 0usize;
            for (item_idx, item) in entries.into_iter().enumerate() {
                if let Some(Ok(ref cq)) = cirru_parsed {
                    if !item.is_dir {
                        let rel = item
                            .path
                            .strip_prefix(&self.root_dir)
                            .unwrap_or(&item.path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        let eval = EvalEntry {
                            rel_path: &rel,
                            name: &item.name,
                            is_dir: false,
                            ext: &item.ext,
                            type_label: item.type_label,
                            depth: rel.matches('/').count(),
                            size_bytes: item.size_bytes,
                            modified: item.modified,
                        };
                        if !evaluate_pred(&cq.pred, &eval, now) {
                            continue;
                        }
                    }
                } else if !query.is_empty() && !item.name.to_ascii_lowercase().contains(&query) {
                    continue;
                }
                rendered_count += 1;
                let is_selected = selected_path.as_ref() == Some(&item.path);
                let item_clone = item.clone();
                let menu_fn = self.build_context_menu(item.path.clone(), item.is_dir, weak.clone());
                let (line1, line2) = format_column_filename_two_lines(&item.name, 28);
                let full_tip = if item.is_dir {
                    format!("{}/", item.name)
                } else {
                    format!(
                        "{}  ({} · {})",
                        item.name,
                        format_file_size(item.size_bytes),
                        format_relative_time(item.modified, now)
                    )
                };

                col_list = col_list.child(
                    div()
                        .id(ElementId::Name(format!("col-{col_idx}-{item_idx}").into()))
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap_1p5()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if is_selected {
                            accent.opacity(0.18)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(move |s| {
                            s.bg(if is_selected {
                                accent.opacity(0.24)
                            } else {
                                muted.opacity(0.35)
                            })
                        })
                        .tooltip(move |window, cx| Tooltip::new(full_tip.clone()).build(window, cx))
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                            let already_selected =
                                this.selected_in_col.get(col_idx) == Some(&item_clone.path);
                            this.column_dirs.truncate(col_idx + 1);
                            this.selected_in_col.truncate(col_idx);
                            this.selected_in_col.push(item_clone.path.clone());

                            if item_clone.is_dir {
                                this.column_dirs.push(item_clone.path.clone());
                                this.inspector_file = None;
                            } else if already_selected || event.click_count() >= 2 {
                                cx.emit(DirViewEvent::OpenFile(item_clone.path.clone()));
                            } else {
                                this.inspector_file =
                                    Some(load_safe_file_preview(&this.root_dir, &item_clone));
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap_1p5()
                                .child(
                                    div().pt(px(2.0)).child(
                                        Icon::new(if item.is_dir {
                                            IconName::Folder
                                        } else {
                                            IconName::FileText
                                        })
                                        .size(px(12.0))
                                        .text_color(if is_selected {
                                            accent
                                        } else {
                                            muted_fg.opacity(0.75)
                                        }),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .text_xs()
                                        .text_color(if is_selected { fg } else { fg.opacity(0.9) })
                                        .child(line1)
                                        .when_some(line2, |el, l2| {
                                            el.child(
                                                div()
                                                    .text_color(if is_selected {
                                                        fg.opacity(0.9)
                                                    } else {
                                                        muted_fg
                                                    })
                                                    .child(l2),
                                            )
                                        }),
                                ),
                        )
                        .when(item.is_dir, |el| {
                            el.child(
                                div().pt(px(2.0)).child(
                                    Icon::new(IconName::ChevronRight)
                                        .size(px(11.0))
                                        .text_color(muted_fg.opacity(0.6)),
                                ),
                            )
                        })
                        .context_menu(menu_fn),
                );
            }

            if rendered_count == 0 {
                col_list = col_list.child(
                    div()
                        .px_2()
                        .py_3()
                        .text_xs()
                        .text_color(muted_fg.opacity(0.6))
                        .child("(Empty)"),
                );
            }

            row = row.child(
                div()
                    .w(px(256.0))
                    .flex_shrink_0()
                    .h_full()
                    .border_r_1()
                    .border_color(border.opacity(0.7))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_2p5()
                            .py_1p5()
                            .bg(tab_bar.opacity(0.55))
                            .border_b_1()
                            .border_color(border.opacity(0.55))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted_fg)
                            .truncate()
                            .child(dir_basename(dir_path)),
                    )
                    .child(col_list),
            );
        }

        if let Some(info) = &self.inspector_file {
            let open_path = info.path.clone();
            let ext_badge = if info.ext.is_empty() {
                "—".to_string()
            } else {
                format!(".{}", info.ext)
            };
            let meta_line = format!(
                "{} · {} · {}",
                info.type_label,
                format_file_size(info.size_bytes),
                format_relative_time(info.modified, now)
            );
            row = row.child(
                div()
                    .id("columns-inspector")
                    .min_w(px(280.0))
                    .flex_1()
                    .h_full()
                    .overflow_y_scroll()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis_middle()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(fg)
                                            .child(info.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .font_family("Menlo")
                                            .text_size(px(11.0))
                                            .text_color(muted_fg)
                                            .truncate()
                                            .child(info.rel_path.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .id("inspector-open-btn")
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(border)
                                    .bg(secondary)
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(fg)
                                    .hover(move |s| s.bg(muted))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(DirViewEvent::OpenFile(open_path.clone()));
                                    }))
                                    .child(Icon::new(IconName::FileText).size(px(12.0)))
                                    .child("Open in Buffer"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(secondary)
                                    .font_family("Menlo")
                                    .text_size(px(10.5))
                                    .text_color(fg)
                                    .child(ext_badge),
                            )
                            .child(meta_line),
                    )
                    .child(
                        div()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(border.opacity(0.75))
                            .bg(tab_bar.opacity(0.6))
                            .font_family("Menlo")
                            .text_xs()
                            .text_color(fg.opacity(0.85))
                            .child(info.snippet.clone()),
                    ),
            );
        }

        let selected_footer_path = self
            .selected_in_col
            .last()
            .cloned()
            .unwrap_or_else(|| self.root_dir.clone());
        let footer_rel = selected_footer_path
            .strip_prefix(&self.root_dir)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short_dir_label(&selected_footer_path));
        let footer_copy = selected_footer_path.display().to_string();

        let path_bar = div()
            .id("columns-path-bar")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .h(px(24.0))
            .px_3()
            .border_t_1()
            .border_color(border.opacity(0.6))
            .bg(tab_bar.opacity(0.5))
            .cursor_pointer()
            .tooltip(|window, cx| Tooltip::new("Click to copy full path").build(window, cx))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(footer_copy.clone()));
                cx.emit(DirViewEvent::Status("Copied path".into()));
            }))
            .child(
                div()
                    .font_family("Menlo")
                    .text_size(px(11.0))
                    .text_color(muted_fg)
                    .truncate()
                    .child(footer_rel),
            );

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(row)
            .child(path_bar)
            .into_any_element()
    }

    fn render_tree_view(&self, now: SystemTime, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;

        let rows = self.collect_visible_tree_rows();
        let weak = cx.entity().downgrade();

        let mut list = div()
            .id("center-tree-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .py_1();

        if rows.is_empty() {
            list = list.child(
                div()
                    .px_4()
                    .py_8()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("Directory is empty."),
            );
        } else {
            for (idx, row) in rows.into_iter().enumerate() {
                let indent = px(12.0 + (row.depth as f32) * 16.0);
                let path_click = row.item.path.clone();
                let is_dir = row.item.is_dir;
                let ext_badge = if row.item.ext.is_empty() {
                    String::new()
                } else {
                    format!(".{}", row.item.ext)
                };
                let size_str = if is_dir {
                    String::new()
                } else {
                    format_file_size(row.item.size_bytes)
                };
                let time_str = format_relative_time(row.item.modified, now);
                let menu_fn =
                    self.build_context_menu(row.item.path.clone(), is_dir, weak.clone());

                list = list.child(
                    div()
                        .id(ElementId::Name(format!("dir-tree-row-{idx}").into()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .pl(indent)
                        .pr_4()
                        .py_1()
                        .border_b_1()
                        .border_color(border.opacity(0.25))
                        .cursor_pointer()
                        .hover(move |s| s.bg(muted.opacity(0.3)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_dir {
                                this.selected_tree_dir = Some(path_click.clone());
                                if !this.expanded_tree_dirs.remove(&path_click) {
                                    this.expanded_tree_dirs.insert(path_click.clone());
                                }
                                cx.notify();
                            } else {
                                cx.emit(DirViewEvent::OpenFile(path_click.clone()));
                            }
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .w(px(12.0))
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(muted_fg.opacity(0.65))
                                        .child(if is_dir {
                                            if row.expanded { "▾" } else { "▸" }
                                        } else {
                                            ""
                                        }),
                                )
                                .child(
                                    div().flex_shrink_0().child(
                                        Icon::new(if is_dir {
                                            IconName::Folder
                                        } else {
                                            IconName::FileText
                                        })
                                        .size(px(12.0))
                                        .text_color(muted_fg.opacity(0.75)),
                                    ),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_middle()
                                        .text_xs()
                                        .text_color(if is_dir { fg } else { fg.opacity(0.9) })
                                        .child(row.item.name.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .when(!ext_badge.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(secondary)
                                            .font_family("Menlo")
                                            .text_size(px(10.0))
                                            .text_color(muted_fg)
                                            .child(ext_badge),
                                    )
                                })
                                .child(
                                    div()
                                        .w(px(68.0))
                                        .text_right()
                                        .font_family("Menlo")
                                        .text_size(px(11.0))
                                        .text_color(muted_fg.opacity(0.7))
                                        .child(size_str),
                                )
                                .child(
                                    div()
                                        .w(px(80.0))
                                        .text_right()
                                        .font_family("Menlo")
                                        .text_size(px(11.0))
                                        .text_color(muted_fg.opacity(0.85))
                                        .child(time_str),
                                ),
                        )
                        .context_menu(menu_fn),
                );
            }
        }

        list.into_any_element()
    }

    fn render_git_view(&self, now: SystemTime, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let muted = theme.muted;
        let secondary = theme.secondary;
        let tab_bar = theme.tab_bar;
        let accent = theme.primary;
        let danger = theme.danger;

        let Some(git) = &self.git_status else {
            return div()
                .flex_1()
                .px_4()
                .py_8()
                .text_xs()
                .text_color(muted_fg)
                .child("Not a Git repository.")
                .into_any_element();
        };

        let green = hsla(152.0 / 360.0, 0.68, 0.50, 1.0);
        let amber = hsla(36.0 / 360.0, 0.88, 0.56, 1.0);
        let sky = hsla(204.0 / 360.0, 0.72, 0.58, 1.0);

        let scoped_all = self.scoped_git_entries();
        let filtered = self.filtered_git_entries(now);

        let count_staged = scoped_all
            .iter()
            .filter(|e| {
                matches!(
                    e.stage_kind,
                    GitStageKind::Staged | GitStageKind::PartiallyStaged
                )
            })
            .count();
        let count_unstaged = scoped_all
            .iter()
            .filter(|e| {
                matches!(
                    e.stage_kind,
                    GitStageKind::Unstaged | GitStageKind::PartiallyStaged
                )
            })
            .count();
        let count_untracked = scoped_all
            .iter()
            .filter(|e| e.stage_kind == GitStageKind::Untracked)
            .count();
        let count_conflicts = scoped_all
            .iter()
            .filter(|e| e.stage_kind == GitStageKind::Conflict)
            .count();

        let sum_added: usize = filtered.iter().map(|e| e.total_added).sum();
        let sum_deleted: usize = filtered.iter().map(|e| e.total_deleted).sum();

        let parent_extra_count = git
            .entries
            .iter()
            .filter(|e| e.local_rel_path.is_none())
            .count();

        let stage_pill = |id: &'static str,
                          label: String,
                          filter: GitStageFilter,
                          dot_color: Option<Hsla>,
                          active: bool,
                          cx: &mut Context<Self>| {
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(if active {
                    accent.opacity(0.55)
                } else {
                    border.opacity(0.55)
                })
                .bg(if active {
                    accent.opacity(0.14)
                } else {
                    gpui_kit::transparent_black()
                })
                .cursor_pointer()
                .text_xs()
                .text_color(if active { fg } else { muted_fg })
                .hover(move |s| s.bg(muted.opacity(0.4)).text_color(fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.git_stage_filter = filter;
                    cx.notify();
                }))
                .when_some(dot_color, |el, col| {
                    el.child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(col))
                })
                .child(label)
        };

        let summary_bar = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_1p5()
            .border_b_1()
            .border_color(border.opacity(0.6))
            .bg(tab_bar.opacity(0.45))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(secondary)
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .text_color(fg)
                            .child(format!("⎇ {}", git.branch)),
                    )
                    .when(sum_added > 0 || sum_deleted > 0, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .font_family("Menlo")
                                .text_size(px(11.0))
                                .child(div().text_color(green).child(format!("+{sum_added}")))
                                .child(div().text_color(danger).child(format!("-{sum_deleted}"))),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(stage_pill(
                        "git-filter-all",
                        format!("All ({})", scoped_all.len()),
                        GitStageFilter::All,
                        None,
                        self.git_stage_filter == GitStageFilter::All,
                        cx,
                    ))
                    .child(stage_pill(
                        "git-filter-staged",
                        format!("Staged ({count_staged})"),
                        GitStageFilter::Staged,
                        Some(green),
                        self.git_stage_filter == GitStageFilter::Staged,
                        cx,
                    ))
                    .child(stage_pill(
                        "git-filter-unstaged",
                        format!("Unstaged ({count_unstaged})"),
                        GitStageFilter::Unstaged,
                        Some(amber),
                        self.git_stage_filter == GitStageFilter::Unstaged,
                        cx,
                    ))
                    .child(stage_pill(
                        "git-filter-untracked",
                        format!("Untracked ({count_untracked})"),
                        GitStageFilter::Untracked,
                        Some(sky),
                        self.git_stage_filter == GitStageFilter::Untracked,
                        cx,
                    ))
                    .when(count_conflicts > 0, |el| {
                        el.child(stage_pill(
                            "git-filter-conflict",
                            format!("Conflicts ({count_conflicts})"),
                            GitStageFilter::Conflict,
                            Some(danger),
                            self.git_stage_filter == GitStageFilter::Conflict,
                            cx,
                        ))
                    }),
            );

        let table_header = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .border_b_1()
            .border_color(border.opacity(0.6))
            .bg(tab_bar.opacity(0.35))
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted_fg.opacity(0.7))
            .child(div().w(px(28.0)).flex_shrink_0().text_right().child("#"))
            .child(div().flex_1().min_w_0().child("FILE"))
            .child(div().w(px(164.0)).flex_shrink_0().child("STATUS"))
            .child(
                div()
                    .w(px(156.0))
                    .flex_shrink_0()
                    .text_right()
                    .child("CHANGES"),
            );

        let weak = cx.entity().downgrade();
        let mut list = div()
            .id("git-changes-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();

        if filtered.is_empty() {
            let clean_msg = if scoped_all.is_empty() {
                format!(
                    "Working tree clean in {}",
                    short_dir_label(&self.root_dir)
                )
            } else {
                "No uncommitted files match the current filter.".to_string()
            };
            list = list.child(
                div()
                    .px_4()
                    .py_8()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(clean_msg)
                    .when(
                        git.has_parent_repo
                            && !self.show_parent_git_changes
                            && parent_extra_count > 0,
                        |el| {
                            el.child(
                                div()
                                    .text_color(muted_fg.opacity(0.75))
                                    .child(format!(
                                        "{parent_extra_count} uncommitted file(s) exist in parent repository ({}). Use the toggle below to view them.",
                                        dir_basename(&git.repo_root)
                                    )),
                            )
                        },
                    ),
            );
        } else {
            let mut last_stage: Option<GitStageKind> = None;
            for (idx, entry) in filtered.iter().enumerate() {
                if self.git_stage_filter == GitStageFilter::All
                    && last_stage != Some(entry.stage_kind)
                {
                    last_stage = Some(entry.stage_kind);
                    let group_count = filtered
                        .iter()
                        .filter(|e| e.stage_kind == entry.stage_kind)
                        .count();
                    let section_color = match entry.stage_kind {
                        GitStageKind::Conflict => danger,
                        GitStageKind::Staged => green,
                        GitStageKind::PartiallyStaged => amber,
                        GitStageKind::Unstaged => amber,
                        GitStageKind::Untracked => sky,
                    };
                    list = list.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_4()
                            .py_1()
                            .bg(tab_bar.opacity(0.45))
                            .border_b_1()
                            .border_color(border.opacity(0.45))
                            .child(
                                div()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(section_color),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted_fg.opacity(0.85))
                                    .child(format!(
                                        "{} · {group_count}",
                                        entry.stage_kind.section_title()
                                    )),
                            ),
                    );
                }

                let entry_num = idx + 1;
                let disp_path = entry.display_path(self.show_parent_git_changes).to_string();
                let (dir_prefix, file_name) = match disp_path.rsplit_once('/') {
                    Some((d, f)) => (format!("{d}/"), f.to_string()),
                    None => (String::new(), disp_path.clone()),
                };
                let is_outside_current = entry.local_rel_path.is_none();

                let (badge_bg, badge_fg) = match entry.stage_kind {
                    GitStageKind::Conflict => (danger.opacity(0.18), danger),
                    GitStageKind::Staged => (green.opacity(0.16), green),
                    GitStageKind::PartiallyStaged => (amber.opacity(0.18), amber),
                    GitStageKind::Unstaged => (amber.opacity(0.15), amber),
                    GitStageKind::Untracked => (sky.opacity(0.15), sky),
                };

                let status_badge_label = format!(
                    "{} · {}",
                    entry.stage_kind.short_badge(),
                    entry.code_pair()
                );

                let tip = {
                    let mut parts = vec![format!(
                        "entry:{entry_num} · {} ({})",
                        entry.abs_path.display(),
                        entry.action_verb()
                    )];
                    if let Some(s) = entry.staged_stat {
                        if s.is_binary {
                            parts.push("Staged: binary".to_string());
                        } else {
                            parts.push(format!("Staged: +{} -{}", s.added, s.deleted));
                        }
                    }
                    if let Some(u) = entry.unstaged_stat {
                        if entry.stage_kind == GitStageKind::Untracked {
                            if u.is_binary {
                                parts.push(format!(
                                    "Untracked binary ({})",
                                    format_file_size(entry.size_bytes)
                                ));
                            } else {
                                parts.push(format!(
                                    "Untracked: +{} lines ({})",
                                    u.added,
                                    format_file_size(entry.size_bytes)
                                ));
                            }
                        } else if u.is_binary {
                            parts.push("Unstaged: binary".to_string());
                        } else {
                            parts.push(format!("Unstaged: +{} -{}", u.added, u.deleted));
                        }
                    }
                    parts.join("  |  ")
                };

                let (g_bars, r_bars, n_bars) =
                    diff_bar_segments(entry.total_added, entry.total_deleted);

                let mut diff_bar = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(1.5))
                    .flex_shrink_0();
                for _ in 0..g_bars {
                    diff_bar = diff_bar.child(div().w(px(5.0)).h(px(6.0)).rounded(px(1.0)).bg(green));
                }
                for _ in 0..r_bars {
                    diff_bar = diff_bar.child(div().w(px(5.0)).h(px(6.0)).rounded(px(1.0)).bg(danger));
                }
                for _ in 0..n_bars {
                    diff_bar = diff_bar.child(
                        div()
                            .w(px(5.0))
                            .h(px(6.0))
                            .rounded(px(1.0))
                            .bg(muted_fg.opacity(0.22)),
                    );
                }

                let changes_cell = if entry.is_binary {
                    div()
                        .w(px(156.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .font_family("Menlo")
                        .text_size(px(11.0))
                        .text_color(muted_fg)
                        .child(format!("bin · {}", format_file_size(entry.size_bytes)))
                } else if entry.total_added == 0 && entry.total_deleted == 0 {
                    let fallback = if entry.is_deleted {
                        "deleted".to_string()
                    } else if entry.size_bytes > 0 {
                        format_file_size(entry.size_bytes)
                    } else {
                        "—".to_string()
                    };
                    div()
                        .w(px(156.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .font_family("Menlo")
                        .text_size(px(11.0))
                        .text_color(muted_fg.opacity(0.7))
                        .child(fallback)
                } else {
                    div()
                        .w(px(156.0))
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .font_family("Menlo")
                                .text_size(px(11.0))
                                .when(entry.total_added > 0, |el| {
                                    el.child(
                                        div()
                                            .text_color(green)
                                            .child(format!("+{}", entry.total_added)),
                                    )
                                })
                                .when(entry.total_deleted > 0, |el| {
                                    el.child(
                                        div()
                                            .text_color(danger)
                                            .child(format!("-{}", entry.total_deleted)),
                                    )
                                }),
                        )
                        .child(diff_bar)
                };

                let openable = !entry.is_deleted && entry.abs_path.is_file();
                let path_click = entry.abs_path.clone();
                let orig_label = entry.orig_repo_rel_path.clone();

                let row = div()
                    .id(ElementId::Name(format!("git-row-{idx}").into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_1p5()
                    .border_b_1()
                    .border_color(border.opacity(0.35))
                    .when(openable, |el| el.cursor_pointer())
                    .hover(move |s| s.bg(muted.opacity(0.3)))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .when(openable, |el| {
                        el.on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DirViewEvent::OpenFile(path_click.clone()));
                        }))
                    })
                    .child(
                        div()
                            .w(px(28.0))
                            .flex_shrink_0()
                            .text_right()
                            .font_family("Menlo")
                            .text_size(px(10.5))
                            .text_color(muted_fg.opacity(0.55))
                            .child(format!("{entry_num}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .flex_row()
                            .items_center()
                            .child(
                                div()
                                    .mr_1p5()
                                    .flex_shrink_0()
                                    .child(
                                        Icon::new(IconName::FileText)
                                            .size(px(12.0))
                                            .text_color(if entry.is_deleted {
                                                danger.opacity(0.65)
                                            } else {
                                                muted_fg.opacity(0.75)
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis_middle()
                                    .font_family("Menlo")
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if entry.is_deleted {
                                        muted_fg.opacity(0.65)
                                    } else {
                                        fg
                                    })
                                    .child(file_name),
                            )
                            .when(!dir_prefix.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .pl_2()
                                                .w_full()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .font_family("Menlo")
                                                .text_size(px(11.0))
                                                .text_color(muted_fg.opacity(0.65))
                                                .child(dir_prefix),
                                        ),
                                )
                            })
                            .when_some(orig_label, |el, orig| {
                                el.child(
                                    div()
                                        .flex_shrink_1()
                                        .min_w_0()
                                        .pl_1p5()
                                        .font_family("Menlo")
                                        .text_size(px(10.5))
                                        .text_color(muted_fg.opacity(0.6))
                                        .truncate()
                                        .child(format!("← {orig}")),
                                )
                            })
                            .when(is_outside_current, |el| {
                                el.child(
                                    div()
                                        .ml_1p5()
                                        .px_1()
                                        .rounded_sm()
                                        .bg(secondary)
                                        .font_family("Menlo")
                                        .text_size(px(9.5))
                                        .text_color(muted_fg)
                                        .flex_shrink_0()
                                        .child("parent"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w(px(164.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(badge_bg)
                                    .font_family("Menlo")
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(badge_fg)
                                    .child(status_badge_label),
                            ),
                    )
                    .child(changes_cell);

                if entry.abs_path.exists() {
                    let menu_fn =
                        self.build_context_menu(entry.abs_path.clone(), false, weak.clone());
                    list = list.child(row.context_menu(menu_fn));
                } else {
                    list = list.child(row);
                }
            }
        }

        let parent_footer = if git.has_parent_repo {
            let repo_label = short_dir_label(&git.repo_root);
            let show_parent = self.show_parent_git_changes;
            let toggle_text = if show_parent {
                "✓ Showing parent directory changes".to_string()
            } else if parent_extra_count > 0 {
                format!("Show parent directory changes (+{parent_extra_count})")
            } else {
                "Show parent directory changes".to_string()
            };
            Some(
                div()
                    .id("dir-git-parent-bar")
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(border.opacity(0.75))
                    .bg(tab_bar.opacity(0.65))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_size(px(11.0))
                                    .truncate()
                                    .child(format!("Git root: {repo_label}")),
                            )
                            .when(!show_parent, |el| {
                                el.child(
                                    div()
                                        .text_color(muted_fg.opacity(0.7))
                                        .child("· current directory only"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("dir-git-parent-toggle")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(if show_parent {
                                accent.opacity(0.65)
                            } else {
                                border
                            })
                            .bg(if show_parent {
                                accent.opacity(0.16)
                            } else {
                                secondary
                            })
                            .cursor_pointer()
                            .text_xs()
                            .text_color(if show_parent { accent } else { fg })
                            .hover(move |s| s.bg(muted.opacity(0.6)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_parent_git_changes = !this.show_parent_git_changes;
                                cx.notify();
                            }))
                            .child(toggle_text),
                    ),
            )
        } else {
            None
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(summary_bar)
            .child(table_header)
            .child(list)
            .when_some(parent_footer, |el, bar| el.child(bar))
            .into_any_element()
    }
}

impl Render for DirectoryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let tab_bar = theme.tab_bar;
        let border = theme.border;
        let fg = theme.foreground;
        let muted_fg = theme.muted_foreground;
        let secondary = theme.secondary;
        let muted = theme.muted;
        let accent = theme.primary;
        let danger = theme.danger;

        let now = SystemTime::now();
        let total_files = self.flat_files.len();
        let matched_count = self.filtered_recent_files(now).len();
        let top_exts = self.compute_top_extensions();
        let has_filters = !self.filter_query.trim().is_empty()
            || self.ext_filter.is_some()
            || self.time_filter != TimeFilter::All;

        let scoped_git_count = self.scoped_git_entries().len();
        let filtered_git_count = if self.mode == DirViewMode::Git {
            self.filtered_git_entries(now).len()
        } else {
            scoped_git_count
        };
        let has_git = self.git_status.is_some();

        let mode_pill = |id: &'static str,
                         label: &'static str,
                         mode: DirViewMode,
                         active: bool,
                         cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if active {
                    secondary
                } else {
                    gpui_kit::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    border
                } else {
                    gpui_kit::transparent_black()
                })
                .text_color(if active { fg } else { muted_fg })
                .hover(move |s| s.bg(muted.opacity(0.5)).text_color(fg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mode = mode;
                    cx.notify();
                }))
                .child(label)
        };

        let ws_target = self.active_directory();
        let ws_target_label = short_dir_label(&ws_target);

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(border.opacity(0.75))
            .bg(tab_bar.opacity(0.65))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(px(13.0))
                                    .text_color(muted_fg),
                            )
                            .child(
                                div()
                                    .font_family("Menlo")
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .truncate()
                                    .child(ws_target_label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .child(mode_pill(
                                "dir-mode-recent",
                                "Recent",
                                DirViewMode::Recent,
                                self.mode == DirViewMode::Recent,
                                cx,
                            ))
                            .child(mode_pill(
                                "dir-mode-columns",
                                "Columns",
                                DirViewMode::Columns,
                                self.mode == DirViewMode::Columns,
                                cx,
                            ))
                            .child(mode_pill(
                                "dir-mode-tree",
                                "Tree",
                                DirViewMode::Tree,
                                self.mode == DirViewMode::Tree,
                                cx,
                            ))
                            .when(has_git, |el| {
                                let git_active = self.mode == DirViewMode::Git;
                                let git_label = if scoped_git_count > 0 {
                                    format!("Git · {scoped_git_count}")
                                } else {
                                    "Git".to_string()
                                };
                                el.child(
                                    div()
                                        .id("dir-mode-git")
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_xs()
                                        .bg(if git_active {
                                            secondary
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .border_1()
                                        .border_color(if git_active {
                                            border
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .text_color(if git_active { fg } else { muted_fg })
                                        .hover(move |s| s.bg(muted.opacity(0.5)).text_color(fg))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.mode = DirViewMode::Git;
                                            this.refresh_git(cx);
                                        }))
                                        .child(git_label),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(if self.mode == DirViewMode::Git {
                        if filtered_git_count != scoped_git_count {
                            format!("{filtered_git_count} / {scoped_git_count} uncommitted")
                        } else {
                            format!("{scoped_git_count} uncommitted")
                        }
                    } else if self.mode == DirViewMode::Recent && has_filters {
                        format!("{matched_count} / {total_files} files")
                    } else {
                        format!("{total_files} files")
                    })
                    .child(
                        div()
                            .id("dir-add-workspace-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg)
                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                            .tooltip(move |window, cx| {
                                Tooltip::new(format!(
                                    "Add '{ws_target_label}' as New Workspace"
                                ))
                                .build(window, cx)
                            })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DirViewEvent::AddAsWorkspace(ws_target.clone()));
                            }))
                            .child(Icon::new(IconName::Plus).size(px(13.0))),
                    )
                    .child(
                        div()
                            .id("dir-dotfiles-toggle")
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(if self.show_dotfiles {
                                accent.opacity(0.5)
                            } else {
                                border.opacity(0.6)
                            })
                            .bg(if self.show_dotfiles {
                                accent.opacity(0.14)
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .cursor_pointer()
                            .text_color(if self.show_dotfiles { accent } else { muted_fg })
                            .hover(move |s| s.bg(muted.opacity(0.4)).text_color(fg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_dotfiles = !this.show_dotfiles;
                                this.refresh(cx);
                            }))
                            .child("Dotfiles"),
                    )
                    .child(
                        div()
                            .id("dir-refresh-btn")
                            .p_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_color(muted_fg)
                            .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                            .tooltip(|window, cx| Tooltip::new("Refresh Directory").build(window, cx))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh(cx);
                            }))
                            .child(Icon::new(IconName::RefreshCw).size(px(12.0))),
                    ),
            );

        let rename_bar = self.rename_target.as_ref().map(|target| {
            let old_name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_4()
                .py_1p5()
                .border_b_1()
                .border_color(border.opacity(0.75))
                .bg(secondary.opacity(0.65))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child(format!("Rename '{old_name}' →")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family("Menlo")
                        .child(Input::new(&self.rename_input)),
                )
                .child(
                    div()
                        .id("dir-rename-save")
                        .px_2p5()
                        .py_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .bg(secondary)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(fg)
                        .hover(move |s| s.bg(muted))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.commit_rename(cx);
                        }))
                        .child("Save"),
                )
                .child(
                    div()
                        .id("dir-rename-cancel")
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(muted_fg)
                        .hover(move |s| s.text_color(fg))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.rename_target = None;
                            cx.notify();
                        }))
                        .child("Cancel"),
                )
        });

        let time_pills = [
            TimeFilter::All,
            TimeFilter::Hours24,
            TimeFilter::Days7,
            TimeFilter::Days30,
        ];

        let mut time_row = div().flex().flex_row().items_center().gap_1();
        for (i, tf) in time_pills.into_iter().enumerate() {
            let active = self.time_filter == tf;
            time_row = time_row.child(
                div()
                    .id(ElementId::Name(format!("dir-time-{i}").into()))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .bg(if active {
                        secondary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        border
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_color(if active { fg } else { muted_fg })
                    .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.time_filter = tf;
                        cx.notify();
                    }))
                    .child(tf.label()),
            );
        }

        let mut ext_row = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap_1();
        let all_ext_active = self.ext_filter.is_none();
        ext_row = ext_row.child(
            div()
                .id("dir-ext-all")
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if all_ext_active {
                    secondary
                } else {
                    gpui_kit::transparent_black()
                })
                .border_1()
                .border_color(if all_ext_active {
                    border
                } else {
                    gpui_kit::transparent_black()
                })
                .text_color(if all_ext_active { fg } else { muted_fg })
                .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.ext_filter = None;
                    cx.notify();
                }))
                .child(format!("All ({total_files})")),
        );

        for (i, (ext, count)) in top_exts.into_iter().enumerate() {
            let active = self.ext_filter.as_deref() == Some(ext.as_str());
            let label = if ext.is_empty() {
                format!("no-ext ({count})")
            } else {
                format!(".{ext} ({count})")
            };
            let ext_val = ext.clone();
            ext_row = ext_row.child(
                div()
                    .id(ElementId::Name(format!("dir-ext-{i}").into()))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .font_family("Menlo")
                    .text_size(px(11.0))
                    .bg(if active {
                        accent.opacity(0.16)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        accent.opacity(0.45)
                    } else {
                        border.opacity(0.45)
                    })
                    .text_color(if active { accent } else { muted_fg })
                    .hover(move |s| s.bg(muted.opacity(0.45)).text_color(fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.ext_filter.as_deref() == Some(ext_val.as_str()) {
                            this.ext_filter = None;
                        } else {
                            this.ext_filter = Some(ext_val.clone());
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        let cirru_active = self.cirru_mode || is_cirru_query_text(&self.filter_query);
        let cirru_err = match self.effective_cirru_query() {
            Some(Err(e)) => Some(e),
            _ => None,
        };

        let filter_bar = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(border.opacity(0.65))
            .bg(bg)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("dir-filter-syntax-btn")
                            .px_1p5()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(if cirru_active {
                                accent.opacity(0.5)
                            } else {
                                border.opacity(0.75)
                            })
                            .bg(if cirru_active {
                                accent.opacity(0.14)
                            } else {
                                secondary
                            })
                            .cursor_pointer()
                            .font_family("Menlo")
                            .text_size(px(11.0))
                            .text_color(if cirru_active { accent } else { muted_fg })
                            .hover(move |s| s.bg(muted.opacity(0.5)).text_color(fg))
                            .tooltip(|window, cx| {
                                Tooltip::new(
                                    "Toggle Text filter vs Cirru query — e.g. filter (type video) (within 7d) (sort mtime desc)",
                                )
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cirru_mode = !this.cirru_mode;
                                let ph = if this.cirru_mode {
                                    "filter (type video) (within 7d) (sort mtime desc)"
                                } else {
                                    "Filter by filename or path…"
                                };
                                this.filter_input.update(cx, |input, cx| {
                                    input.set_placeholder(ph, window, cx);
                                });
                                cx.notify();
                            }))
                            .child(if cirru_active { "Cirru" } else { "Text" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family("Menlo")
                            .child(Input::new(&self.filter_input)),
                    )
                    .when(self.mode == DirViewMode::Recent, |el| el.child(time_row))
                    .when(has_filters, |el| {
                        el.child(
                            div()
                                .id("dir-clear-filters")
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .text_color(muted_fg)
                                .hover(move |s| s.text_color(fg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_all_filters(window, cx);
                                }))
                                .child("Clear"),
                        )
                    }),
            )
            .when_some(cirru_err, |el, err_msg| {
                el.child(
                    div()
                        .font_family("Menlo")
                        .text_size(px(11.0))
                        .text_color(danger)
                        .child(err_msg),
                )
            })
            .when(self.mode == DirViewMode::Recent, |el| el.child(ext_row));

        let body = match self.mode {
            DirViewMode::Recent => self.render_recent_view(now, cx),
            DirViewMode::Columns => self.render_columns_view(now, cx),
            DirViewMode::Tree => self.render_tree_view(now, cx),
            DirViewMode::Git => self.render_git_view(now, cx),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .child(header)
            .when_some(rename_bar, |el, bar| el.child(bar))
            .child(filter_bar)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn scans_recursive_files_newest_first_and_respects_filters() {
        let tmp = std::env::temp_dir().join(format!(
            "sapium-dir-view-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("a/b")).unwrap();
        fs::create_dir_all(tmp.join("target")).unwrap();
        fs::create_dir_all(tmp.join(".git")).unwrap();

        fs::write(tmp.join("a/older.md"), "old").unwrap();
        std::thread::sleep(Duration::from_millis(25));
        fs::write(tmp.join("a/b/newer.rs"), "fn main() {}").unwrap();
        fs::write(tmp.join(".env"), "API_KEY=secret").unwrap();
        fs::write(tmp.join(".hidden"), "skip").unwrap();
        fs::write(tmp.join("target/ignored.rs"), "skip").unwrap();
        fs::write(tmp.join(".git/HEAD"), "ref: refs/heads/main").unwrap();

        let files = scan_recursive_files(&tmp, false, 100);
        let rels: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"a/b/newer.rs"));
        assert!(rels.contains(&"a/older.md"));
        assert!(rels.contains(&".env"));
        assert!(!rels.contains(&".hidden"));
        assert!(!rels.iter().any(|r| r.starts_with("target/") || r.starts_with(".git/")));

        let newer_pos = rels.iter().position(|r| *r == "a/b/newer.rs").unwrap();
        let older_pos = rels.iter().position(|r| *r == "a/older.md").unwrap();
        assert!(newer_pos <= older_pos);

        let with_dotfiles = scan_recursive_files(&tmp, true, 100);
        assert!(with_dotfiles.iter().any(|f| f.rel_path == ".hidden"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[::core::prelude::v1::test]
    fn formats_file_size_and_relative_time() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2.0 KB");
        assert_eq!(format_file_size(3 * 1024 * 1024), "3.0 MB");

        let now = SystemTime::now();
        assert_eq!(format_relative_time(Some(now - Duration::from_secs(10)), now), "just now");
        assert_eq!(format_relative_time(Some(now - Duration::from_secs(180)), now), "3m ago");
        assert_eq!(format_relative_time(Some(now - Duration::from_secs(7200)), now), "2h ago");
        assert_eq!(format_relative_time(Some(now - Duration::from_secs(3 * 86_400)), now), "3d ago");
    }

    #[::core::prelude::v1::test]
    fn computes_unique_duplicate_and_trash_paths() {
        let tmp = std::env::temp_dir().join(format!(
            "sapium-dir-dup-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let orig = tmp.join("notes.md");
        fs::write(&orig, "hi").unwrap();
        let dup1 = next_duplicate_path(&orig);
        assert_eq!(dup1.file_name().unwrap(), "notes copy.md");
        fs::write(&dup1, "hi").unwrap();
        let dup2 = next_duplicate_path(&orig);
        assert_eq!(dup2.file_name().unwrap(), "notes copy 2.md");

        let trash1 = next_trash_dest(&tmp, "notes.md");
        assert_eq!(trash1.file_name().unwrap(), "notes 2.md");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[::core::prelude::v1::test]
    fn formats_long_column_filenames_across_two_lines_preserving_head_and_tail() {
        assert_eq!(
            format_column_filename_two_lines("workspace.rs", 28),
            ("workspace.rs".to_string(), None)
        );
        let (l1, l2) = format_column_filename_two_lines(
            "sapium_winter_branch_s_icon_v2_final.png",
            28,
        );
        assert!(l2.is_some());
        assert_eq!(format!("{l1}{}", l2.unwrap()), "sapium_winter_branch_s_icon_v2_final.png");

        let ultra = "sapium_winter_branch_s_icon_v4_heavy_attempt3_1798728134071.jpg";
        let (u1, u2) = format_column_filename_two_lines(ultra, 28);
        let u2 = u2.expect("two lines");
        assert!(u1.starts_with("sapium_winter_branch"));
        assert!(u2.starts_with('…'));
        assert!(u2.ends_with("_1798728134071.jpg"));
    }

    #[::core::prelude::v1::test]
    fn parses_git_porcelain_v1_z_and_classifies_staging_states() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"M  src/staged.rs\0");
        raw.extend_from_slice(b" M src/unstaged.rs\0");
        raw.extend_from_slice(b"MM src/both.rs\0");
        raw.extend_from_slice(b"R  src/new_name.rs\0src/old_name.rs\0");
        raw.extend_from_slice("?? docs/中文说明.md\0".as_bytes());
        raw.extend_from_slice(b"UU src/conflict.rs\0");

        let items = parse_porcelain_v1_z(&raw);
        assert_eq!(items.len(), 6);
        assert_eq!(
            classify_git_stage(items[0].index_code, items[0].worktree_code),
            GitStageKind::Staged
        );
        assert_eq!(
            classify_git_stage(items[1].index_code, items[1].worktree_code),
            GitStageKind::Unstaged
        );
        assert_eq!(
            classify_git_stage(items[2].index_code, items[2].worktree_code),
            GitStageKind::PartiallyStaged
        );
        assert_eq!(items[3].repo_rel_path, "src/new_name.rs");
        assert_eq!(items[3].orig_repo_rel_path.as_deref(), Some("src/old_name.rs"));
        assert_eq!(items[4].repo_rel_path, "docs/中文说明.md");
        assert_eq!(
            classify_git_stage(items[4].index_code, items[4].worktree_code),
            GitStageKind::Untracked
        );
        assert_eq!(
            classify_git_stage(items[5].index_code, items[5].worktree_code),
            GitStageKind::Conflict
        );
    }

    #[::core::prelude::v1::test]
    fn parses_git_numstat_z_regular_binary_and_renames() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"12\t3\tsrc/main.rs\0");
        raw.extend_from_slice(b"-\t-\tassets/icon.png\0");
        raw.extend_from_slice(b"4\t1\t\0src/old.rs\0src/new.rs\0");

        let stats = parse_numstat_z(&raw);
        assert_eq!(
            stats.get("src/main.rs"),
            Some(&DiffStat {
                added: 12,
                deleted: 3,
                is_binary: false,
            })
        );
        assert_eq!(
            stats.get("assets/icon.png"),
            Some(&DiffStat {
                added: 0,
                deleted: 0,
                is_binary: true,
            })
        );
        assert_eq!(
            stats.get("src/new.rs"),
            Some(&DiffStat {
                added: 4,
                deleted: 1,
                is_binary: false,
            })
        );
    }

    #[::core::prelude::v1::test]
    fn probes_git_repo_ignoring_child_git_and_scoping_parent_repo() {
        let base = std::env::temp_dir().join(format!(
            "sapium-git-view-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("child_repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-C"])
                .arg(&repo)
                .args(args)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);

        fs::write(repo.join("root.txt"), "line1\nline2\n").unwrap();
        fs::write(sub.join("inside.txt"), "a\nb\nc\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Create staged change at repo root and unstaged + untracked changes inside `sub/`
        fs::write(repo.join("root.txt"), "line1\nline2\nline3\n").unwrap();
        run_git(&["add", "root.txt"]);
        fs::write(sub.join("inside.txt"), "a\nb_mod\nc\nd\n").unwrap();
        fs::write(sub.join("fresh.txt"), "x\ny\n").unwrap();

        // 1. Parent non-git folder containing a child git repo -> must return None!
        assert!(probe_git_repo_status(&base).is_none());

        // 2. Repo root itself -> has_parent_repo == false, all 3 entries are local.
        let at_root = probe_git_repo_status(&repo).expect("repo root status");
        assert!(!at_root.has_parent_repo);
        assert_eq!(at_root.entries.len(), 3);
        assert!(at_root.entries.iter().all(|e| e.local_rel_path.is_some()));

        // 3. Subdirectory inside parent repo -> has_parent_repo == true, only 2 entries are local.
        let at_sub = probe_git_repo_status(&sub).expect("sub dir status");
        assert!(at_sub.has_parent_repo);
        assert_eq!(at_sub.entries.len(), 3);
        let local_entries: Vec<&GitChangeEntry> = at_sub
            .entries
            .iter()
            .filter(|e| e.local_rel_path.is_some())
            .collect();
        assert_eq!(local_entries.len(), 2);
        let inside = local_entries
            .iter()
            .find(|e| e.local_rel_path.as_deref() == Some("inside.txt"))
            .expect("inside.txt");
        assert_eq!(inside.stage_kind, GitStageKind::Unstaged);
        assert_eq!(inside.total_added, 2);
        assert_eq!(inside.total_deleted, 1);

        let fresh = local_entries
            .iter()
            .find(|e| e.local_rel_path.as_deref() == Some("fresh.txt"))
            .expect("fresh.txt");
        assert_eq!(fresh.stage_kind, GitStageKind::Untracked);
        assert_eq!(fresh.total_added, 2);

        let _ = fs::remove_dir_all(&base);
    }
}
