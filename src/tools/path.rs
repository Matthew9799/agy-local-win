//! Tool argument path extraction and workspace-confined path resolution.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

const PATH_ARG_KEYS: &[&str] = &[
    "path",
    "Path",
    "TargetFile",
    "TargetPath",
    "file_path",
    "filepath",
    "AbsolutePath",
    "FilePath",
    "file",
    "filename",
    "Path_",
];

pub(crate) fn extract_raw_path(args: &Value) -> Option<&str> {
    PATH_ARG_KEYS.iter().find_map(|k| {
        args.get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            let rest = raw
                .strip_prefix("~/")
                .or_else(|| raw.strip_prefix("~\\"))
                .unwrap_or("");
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Strip Windows verbatim UNC prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\...` -> `\\...`)
/// so paths produced by `std::fs::canonicalize` compare cleanly against non-verbatim paths.
pub fn strip_windows_verbatim(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{}", rest));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

/// Cross-platform prefix check: exact component match on Unix, ASCII case-insensitive on Windows.
pub fn path_starts_with_root(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let pc: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let rc: Vec<String> = root
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        pc.len() >= rc.len() && pc[..rc.len()] == rc[..]
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

#[derive(Clone)]
enum PathSeg {
    Root,
    Prefix(OsString),
    Cur,
    Parent,
    Normal(OsString),
}

fn path_to_segs(path: &Path) -> Vec<PathSeg> {
    path.components()
        .map(|c| match c {
            Component::RootDir => PathSeg::Root,
            Component::Prefix(p) => PathSeg::Prefix(p.as_os_str().to_os_string()),
            Component::CurDir => PathSeg::Cur,
            Component::ParentDir => PathSeg::Parent,
            Component::Normal(s) => PathSeg::Normal(s.to_os_string()),
        })
        .collect()
}

/// Strictly resolve existing components and any symlinks (including dangling
/// symlinks) while lexically resolving non-existent trailing segments.
pub fn canonicalize_partial_strict(target: &Path) -> Result<PathBuf, String> {
    let abs = if target.is_absolute() {
        strip_windows_verbatim(target)
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("Error resolving current directory: {e}"))?;
        strip_windows_verbatim(&cwd).join(target)
    };

    let mut queue: VecDeque<PathSeg> = path_to_segs(&abs).into_iter().collect();
    let mut resolved = PathBuf::new();
    let mut missing_depth: usize = 0;
    let mut hops: usize = 0;

    while let Some(seg) = queue.pop_front() {
        match seg {
            PathSeg::Root => {
                resolved.push(Component::RootDir.as_os_str());
            }
            PathSeg::Prefix(p) => {
                resolved.push(p);
            }
            PathSeg::Cur => {}
            PathSeg::Parent => {
                if missing_depth > 0 {
                    resolved.pop();
                    missing_depth -= 1;
                } else if !matches!(
                    resolved.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    resolved.pop();
                }
            }
            PathSeg::Normal(s) => {
                if missing_depth > 0 {
                    resolved.push(&s);
                    missing_depth += 1;
                    continue;
                }
                resolved.push(&s);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            hops += 1;
                            if hops > 40 {
                                return Err(
                                    "Error resolving path: too many levels of symbolic links."
                                        .to_string(),
                                );
                            }
                            let link = std::fs::read_link(&resolved)
                                .map_err(|e| format!("Error resolving symlink: {e}"))?;
                            let link_clean = strip_windows_verbatim(&link);
                            let link_segs = path_to_segs(&link_clean);
                            if link_clean.is_absolute() {
                                resolved.clear();
                            } else {
                                resolved.pop();
                            }
                            for ls in link_segs.into_iter().rev() {
                                queue.push_front(ls);
                            }
                        } else if let Ok(canon) = std::fs::canonicalize(&resolved) {
                            // Resolves Windows 8.3 short paths (e.g. RUNNER~1) and case consistently.
                            resolved = strip_windows_verbatim(&canon);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        missing_depth = 1;
                    }
                    Err(e) => {
                        return Err(format!("Error resolving path: {e}"));
                    }
                }
            }
        }
    }
    Ok(strip_windows_verbatim(&resolved))
}

pub fn extract_file_path_from_args(args: &Value, workspace: &Path) -> Option<PathBuf> {
    let raw = extract_raw_path(args)?;
    let p = expand_tilde(raw);
    let full = if p.is_absolute() {
        p
    } else {
        workspace.join(p)
    };
    Some(canonicalize_partial_strict(&full).unwrap_or(full))
}

pub fn resolve_workspace_path(
    raw: &str,
    workspace: &str,
    allow_outside_reads: bool,
    for_write: bool,
    skills_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: path is required.".to_string());
    }
    let p = expand_tilde(trimmed);
    let ws_root = canonicalize_partial_strict(Path::new(workspace))?;
    let target = if p.is_absolute() { p } else { ws_root.join(p) };
    let resolved = canonicalize_partial_strict(&target)?;

    if !allow_outside_reads {
        let mut allowed = vec![ws_root.clone()];
        if !for_write {
            if let Some(sk_dir) = skills_dir {
                if let Ok(sk) = canonicalize_partial_strict(sk_dir) {
                    allowed.push(sk);
                }
            }
        }
        if !allowed
            .iter()
            .any(|root| path_starts_with_root(&resolved, root))
        {
            return Err(format!(
                "Error: path {} is outside the active workspace {}.",
                resolved.display(),
                ws_root.display()
            ));
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::resolve_workspace_path;

    #[test]
    fn non_existent_parent_traversal_cannot_escape_workspace() {
        let ws = std::env::temp_dir().join("agy_win_test_ws_path_iso");
        let _ = std::fs::create_dir_all(&ws);
        let err = resolve_workspace_path(
            "missing/../../../etc/passwd",
            ws.to_str().unwrap(),
            false,
            false,
            None,
        )
        .expect_err("expected outside-workspace traversal error");
        assert!(err.contains("outside the active workspace"), "got {err}");
        let _ = std::fs::remove_dir_all(&ws);
    }
}
