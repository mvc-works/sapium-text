use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::bookmarks::{DirectoryBookmarks, short_dir_label};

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
    "Library",
    "Applications",
    "Movies",
    "Music",
    "Pictures",
];

#[derive(Debug, Clone)]
pub struct QuickFileEntry {
    pub rel_path: String,
    pub abs_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirSource {
    Pinned,
    Recent,
    Discovered,
}

#[derive(Debug, Clone)]
pub struct DirCandidate {
    pub path: PathBuf,
    pub display: String,
    pub source: DirSource,
}

#[derive(Debug, Clone)]
pub struct TreeNode {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub children: Vec<TreeNode>,
    pub truncated_children: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DirTree {
    pub nodes: Vec<TreeNode>,
    pub truncated_top: usize,
}

/// Scan up to 2 levels of `root` for the sidebar directory tree.
/// Skips dotfiles and noisy build directories, sorts folders before files,
/// and caps entries per level with overflow counts.
pub fn scan_dir_tree(root: &Path, max_top: usize, max_children: usize) -> DirTree {
    fn read_level(dir: &Path) -> Vec<(String, PathBuf, bool)> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') && name != ".env" && !name.starts_with(".env.") {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            if is_dir && IGNORED_DIRS.contains(&name) {
                continue;
            }
            if is_dir || ft.is_file() {
                items.push((name.to_string(), path, is_dir));
            }
        }
        items.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });
        items
    }

    let top_items = read_level(root);
    let truncated_top = top_items.len().saturating_sub(max_top);
    let mut nodes = Vec::new();

    for (name, path, is_dir) in top_items.into_iter().take(max_top) {
        let (children, truncated_children) = if is_dir {
            let sub = read_level(&path);
            let trunc = sub.len().saturating_sub(max_children);
            let child_nodes = sub
                .into_iter()
                .take(max_children)
                .map(|(cname, cpath, cis_dir)| TreeNode {
                    name: cname,
                    path: cpath,
                    is_dir: cis_dir,
                    children: Vec::new(),
                    truncated_children: 0,
                })
                .collect();
            (child_nodes, trunc)
        } else {
            (Vec::new(), 0)
        };

        nodes.push(TreeNode {
            name,
            path,
            is_dir,
            children,
            truncated_children,
        });
    }

    DirTree {
        nodes,
        truncated_top,
    }
}

/// Non-recursive first-level file listing of `root` for `Cmd+P` Quick Open.
pub fn scan_directory_files(root: &Path, max_files: usize) -> Vec<QuickFileEntry> {
    let mut results = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return results;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == ".DS_Store" {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            results.push(QuickFileEntry {
                rel_path: name.to_string(),
                abs_path: path,
            });
            if results.len() >= max_files {
                break;
            }
        }
    }

    results.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    results
}

/// Build the searchable directory pool: Pinned -> Recent -> shallow discovered dirs
/// under `current_dir`, its parent, and `~` / `~/repo`.
pub fn collect_directory_candidates(
    current_dir: &Path,
    bookmarks: &DirectoryBookmarks,
    max_discovered: usize,
) -> Vec<DirCandidate> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();

    let current_canonical = fs::canonicalize(current_dir).unwrap_or_else(|_| current_dir.to_path_buf());
    seen.insert(current_canonical.clone());

    let format_display = |path: &Path| -> String {
        if let Ok(rel) = path.strip_prefix(&current_canonical)
            && !rel.as_os_str().is_empty()
        {
            return rel.display().to_string();
        }
        short_dir_label(path)
    };

    let mut push_dir = |path: PathBuf, source: DirSource| {
        if seen.insert(path.clone()) {
            let display = format_display(&path);
            out.push(DirCandidate {
                path,
                display,
                source,
            });
        }
    };

    for p in &bookmarks.pinned {
        if p.is_dir() {
            push_dir(p.clone(), DirSource::Pinned);
        }
    }
    for r in &bookmarks.recent {
        if r.is_dir() {
            push_dir(r.clone(), DirSource::Recent);
        }
    }

    // Shallow-scan roots for fast unbookmarked directory discovery.
    let mut scan_roots: Vec<(PathBuf, usize)> = Vec::new();
    scan_roots.push((current_dir.to_path_buf(), 2));
    if let Some(parent) = current_dir.parent() {
        scan_roots.push((parent.to_path_buf(), 2));
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(&home);
        for common in ["repo", "repos", "projects", "code", "work", "workspace", "Documents", "Desktop"] {
            let p = home_path.join(common);
            if p.is_dir() {
                scan_roots.push((p, 2));
            }
        }
        scan_roots.push((home_path, 1));
    }

    let mut discovered_count = 0usize;
    for (root, max_depth) in scan_roots {
        if discovered_count >= max_discovered {
            break;
        }
        let mut stack = vec![(root, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if discovered_count >= max_discovered {
                break;
            }
            if depth > 0 {
                if seen.insert(dir.clone()) {
                    let display = format_display(&dir);
                    out.push(DirCandidate {
                        path: dir.clone(),
                        display,
                        source: DirSource::Discovered,
                    });
                    discovered_count += 1;
                }
            }
            if depth >= max_depth {
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with('.') || IGNORED_DIRS.contains(&name) {
                    continue;
                }
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    stack.push((path, depth + 1));
                }
            }
        }
    }

    out
}

/// Filter directory candidates by `/` separated fragments (case-insensitive, in-order).
/// If `query` looks like an explicit filesystem path (`~/...`, `/...`, `./...`, `../...`),
/// dynamically reads matching subdirectories from disk so the user can jump anywhere.
pub fn filter_dirs_by_slash_query(
    candidates: &[DirCandidate],
    current_dir: &Path,
    query: &str,
) -> Vec<DirCandidate> {
    let trimmed = query.trim();

    // 1. Live filesystem path completion for explicit path prefixes (`~/`, `./`, `../`, `/...`)
    if trimmed.starts_with("~/")
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || (trimmed.starts_with('/') && trimmed.len() > 1)
    {
        let live = complete_explicit_dir_path(current_dir, trimmed);
        if !live.is_empty() {
            return live;
        }
    }

    let segments: Vec<String> = trimmed
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "~")
        .map(|s| s.to_ascii_lowercase())
        .collect();

    if segments.is_empty() {
        return candidates.to_vec();
    }

    let mut matched: Vec<DirCandidate> = candidates
        .iter()
        .filter(|c| matches_segments_in_order(&c.display.to_ascii_lowercase(), &segments))
        .cloned()
        .collect();

    let direct = resolve_dir_target(current_dir, trimmed.trim_end_matches('/'));
    if direct.is_dir() && !matched.iter().any(|m| m.path == direct) {
        matched.insert(
            0,
            DirCandidate {
                display: short_dir_label(&direct),
                path: direct,
                source: DirSource::Discovered,
            },
        );
    }

    matched
}

fn complete_explicit_dir_path(current_dir: &Path, query: &str) -> Vec<DirCandidate> {
    let ends_with_slash = query.ends_with('/');
    let resolved = resolve_dir_target(current_dir, query);

    let (scan_dir, prefix_lower) = if ends_with_slash {
        (resolved.clone(), String::new())
    } else {
        let parent = resolved
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let partial = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        (parent, partial)
    };

    let show_hidden = prefix_lower.starts_with('.');
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    // If the typed path itself is already an existing directory, put it first so Enter jumps straight there.
    if let Ok(canon) = fs::canonicalize(&resolved)
        && canon.is_dir()
        && seen.insert(canon.clone())
    {
        results.push(DirCandidate {
            display: short_dir_label(&canon),
            path: canon,
            source: DirSource::Discovered,
        });
    }

    if let Ok(entries) = fs::read_dir(&scan_dir) {
        let mut children: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = p.file_name()?.to_str()?;
                if !show_hidden && name.starts_with('.') {
                    return None;
                }
                if !prefix_lower.is_empty() && !name.to_ascii_lowercase().contains(&prefix_lower) {
                    return None;
                }
                if e.file_type().ok()?.is_dir() {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        children.sort();
        for child in children.into_iter().take(80) {
            let canon = fs::canonicalize(&child).unwrap_or(child);
            if seen.insert(canon.clone()) {
                results.push(DirCandidate {
                    display: short_dir_label(&canon),
                    path: canon,
                    source: DirSource::Discovered,
                });
            }
        }
    }

    results
}

fn matches_segments_in_order(haystack: &str, segments: &[String]) -> bool {
    let mut pos = 0usize;
    for seg in segments {
        if let Some(found) = haystack[pos..].find(seg.as_str()) {
            pos += found + seg.len();
        } else {
            return false;
        }
    }
    true
}

/// Expand leading `~` and resolve relative paths against `base`.
pub fn resolve_dir_target(base: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" || trimmed.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") {
            let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
            return if rest.is_empty() {
                PathBuf::from(home)
            } else {
                PathBuf::from(home).join(rest)
            };
        }
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() { p } else { base.join(p) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_top_level_files() {
        let dir = std::env::temp_dir().join(format!("sapium-qo-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("README.md"), "# hi").unwrap();
        fs::write(dir.join("notes.txt"), "hello").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();

        let files = scan_directory_files(&dir, 100);
        let rels: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(rels, vec!["README.md", "notes.txt"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_directories_by_slash_segments_in_order() {
        let pool = vec![
            DirCandidate {
                path: PathBuf::from("/Users/me/repo/mvc-works/sapium-text"),
                display: "~/repo/mvc-works/sapium-text".into(),
                source: DirSource::Pinned,
            },
            DirCandidate {
                path: PathBuf::from("/Users/me/repo/calcit-lang"),
                display: "~/repo/calcit-lang".into(),
                source: DirSource::Recent,
            },
        ];

        let m1 = filter_dirs_by_slash_query(&pool, Path::new("/tmp"), "mvc/sap");
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].display, "~/repo/mvc-works/sapium-text");

        let m2 = filter_dirs_by_slash_query(&pool, Path::new("/tmp"), "/cal");
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].display, "~/repo/calcit-lang");

        let m3 = filter_dirs_by_slash_query(&pool, Path::new("/tmp"), "/");
        assert_eq!(m3.len(), 2);
    }

    #[test]
    fn completes_explicit_relative_and_parent_paths() {
        let base = std::env::temp_dir().join(format!("sapium-pathcomp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("alpha")).unwrap();
        fs::create_dir_all(base.join("beta")).unwrap();

        let matches = filter_dirs_by_slash_query(&[], &base.join("alpha"), "../b");
        assert!(matches.iter().any(|m| m.path.ends_with("beta")));

        let _ = fs::remove_dir_all(&base);
    }
}
