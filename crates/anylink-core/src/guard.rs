//! Pure-function security boundary for AnyLink.
//!
//! Every CLI handler, daemon endpoint, and orchestrator action passes through
//! these checks before creating containers, binding ports, removing symlinks,
//! or cleaning up managed workspace directories.

use crate::error::{AnyLinkError, Result};
use regex::Regex;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Windows file attribute marking symlinks and NTFS directory junctions.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Strict alias regex matching `scripts/sandbox_manager.py`.
pub const ALIAS_PATTERN: &str = r"^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,62}$";

/// Strict container SSH bind address. Never bind `0.0.0.0`.
pub const LOOPBACK_ADDR: &str = "127.0.0.1";

fn alias_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(ALIAS_PATTERN).expect("valid alias regex"))
}

/// Returns `true` if `alias` satisfies `^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,62}$`.
pub fn is_valid_alias(alias: &str) -> bool {
    !alias.is_empty() && alias_regex().is_match(alias)
}

/// Validates a sandbox or link alias against command injection, traversal, and invalid Docker names.
pub fn validate_alias(alias: &str) -> Result<()> {
    if is_valid_alias(alias) {
        return Ok(());
    }
    Err(AnyLinkError::Validation(format!(
        "Invalid alias '{alias}'. Must match {ALIAS_PATTERN} (alphanumeric start, allowed: letters, digits, _, ., -, max 63 chars)."
    )))
}

/// Formats a Docker SSH port binding strictly on loopback (`127.0.0.1:{port}:22`).
/// Rejects port `0`.
pub fn format_loopback_port_binding(port: u16) -> Result<String> {
    if port == 0 {
        return Err(AnyLinkError::Validation(
            "Port must be non-zero for loopback SSH binding.".to_string(),
        ));
    }
    Ok(format!("{LOOPBACK_ADDR}:{port}:22"))
}

/// Returns `true` if `meta` represents a symlink (or an NTFS directory junction on Windows).
pub fn is_symlink_or_junction_metadata(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Verifies that `path` is a symlink (or Windows directory junction) using `symlink_metadata`,
/// NEVER a regular file or directory. Calling this before removal guarantees regular data is never deleted.
pub fn assert_safe_symlink_removal(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            AnyLinkError::NotFound(format!("Link path '{}' does not exist.", path.display()))
        } else {
            AnyLinkError::Io(e)
        }
    })?;
    if !is_symlink_or_junction_metadata(&meta) {
        return Err(AnyLinkError::Safety(format!(
            "'{}' is a regular file or directory, not a symbolic link or junction. Refusing to remove.",
            path.display()
        )));
    }
    Ok(())
}

/// Returns `true` if `path` currently exists as a symlink or Windows directory junction.
pub fn is_symlink_or_junction(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| is_symlink_or_junction_metadata(&m))
        .unwrap_or(false)
}

/// Safely removes a symlink or NTFS junction. Never deletes regular directories or files.
/// Returns `Ok(true)` if removed, `Ok(false)` if path does not exist.
pub fn safe_remove_symlink(path: &Path) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(AnyLinkError::Io(e)),
    };
    if !is_symlink_or_junction_metadata(&meta) {
        return Err(AnyLinkError::Safety(format!(
            "'{}' is a regular file or directory, not a symbolic link or junction. Refusing to remove.",
            path.display()
        )));
    }
    #[cfg(windows)]
    {
        if std::fs::remove_dir(path).is_err() {
            std::fs::remove_file(path)?;
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)?;
    }
    Ok(true)
}

/// Ensures `candidate` resolves strictly as a direct child of canonical `root`,
/// preventing path traversal (`..`), root deletion, and symlink escapes.
pub fn assert_contained_workspace(candidate: &Path, root: &Path) -> Result<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return Err(AnyLinkError::Safety(
            "Workspace path must not be empty.".to_string(),
        ));
    }
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(AnyLinkError::Safety(format!(
            "Workspace path '{}' contains parent traversal ('..').",
            candidate.display()
        )));
    }

    let root_canon = std::fs::canonicalize(root).map_err(|e| {
        AnyLinkError::Safety(format!(
            "Cannot canonicalize workspace root '{}': {e}",
            root.display()
        ))
    })?;

    let cand_canon = match std::fs::canonicalize(candidate) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = candidate.parent().ok_or_else(|| {
                AnyLinkError::Safety(format!(
                    "Workspace path '{}' has no parent directory.",
                    candidate.display()
                ))
            })?;
            let name = candidate.file_name().ok_or_else(|| {
                AnyLinkError::Safety(format!(
                    "Workspace path '{}' has no leaf directory name.",
                    candidate.display()
                ))
            })?;
            let parent_canon = std::fs::canonicalize(parent).map_err(|pe| {
                AnyLinkError::Safety(format!(
                    "Workspace parent '{}' cannot be canonicalized: {pe}",
                    parent.display()
                ))
            })?;
            parent_canon.join(name)
        }
        Err(e) => {
            return Err(AnyLinkError::Safety(format!(
                "Cannot canonicalize workspace path '{}': {e}",
                candidate.display()
            )));
        }
    };

    if cand_canon == root_canon {
        return Err(AnyLinkError::Safety(format!(
            "Workspace path '{}' must not equal the root directory '{}'.",
            cand_canon.display(),
            root_canon.display()
        )));
    }
    if cand_canon.parent() != Some(root_canon.as_path()) {
        return Err(AnyLinkError::Safety(format!(
            "Workspace path '{}' escapes root directory '{}'.",
            cand_canon.display(),
            root_canon.display()
        )));
    }
    Ok(cand_canon)
}

/// Classification of the host drive backing a workspace path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveType {
    Fixed,
    Remote,
    Other(u32),
    NonWindows,
}

/// Pure classifier for Windows `GetDriveTypeW` return values.
/// `DRIVE_FIXED == 3`, `DRIVE_REMOTE == 4`.
pub fn classify_windows_drive_type(raw_type: u32) -> Result<DriveType> {
    match raw_type {
        4 => Err(AnyLinkError::Safety(
            "Destination drive is a remote/network drive (DRIVE_REMOTE). Use a local fixed drive (e.g. C:\\ or D:\\) to avoid UNC path issues.".to_string(),
        )),
        3 => Ok(DriveType::Fixed),
        other => Ok(DriveType::Other(other)),
    }
}

/// Verifies on Windows that `path` resides on a local fixed drive rather than `DRIVE_REMOTE`.
/// On non-Windows platforms, returns `Ok(DriveType::NonWindows)`.
pub fn validate_drive_fixed(path: &Path) -> Result<DriveType> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let mut root = None;
        for comp in abs.components() {
            if let Component::Prefix(prefix) = comp {
                let s = prefix.as_os_str().to_string_lossy();
                if s.starts_with(r"\\?\UNC\") || s.starts_with(r"\\") {
                    return classify_windows_drive_type(4);
                }
                let trimmed = s.trim_start_matches(r"\\?\");
                if trimmed.len() == 2 && trimmed.ends_with(':') {
                    root = Some(format!(r"{trimmed}\"));
                }
                break;
            }
        }
        let Some(root_str) = root else {
            return Ok(DriveType::Other(0));
        };
        let wide: Vec<u16> = std::ffi::OsStr::new(&root_str)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string living for the duration of the call.
        let raw = unsafe { GetDriveTypeW(wide.as_ptr()) };
        classify_windows_drive_type(raw)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(DriveType::NonWindows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn alias_validation_accepts_valid_and_rejects_traversal_or_injection() {
        for ok in ["sandbox1", "my-app_v2.0", "A", "a.b-c_d", &"x".repeat(63)] {
            assert!(validate_alias(ok).is_ok(), "should accept {ok}");
        }
        for bad in [
            "",
            ".hidden",
            "-flag",
            "_lead",
            "../escape",
            "a/b",
            "a\\b",
            "name;rm -rf /",
            "name space",
            &"x".repeat(64),
        ] {
            assert!(validate_alias(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn loopback_port_binding_enforces_127_0_0_1() {
        assert_eq!(
            format_loopback_port_binding(2222).unwrap(),
            "127.0.0.1:2222:22"
        );
        assert!(format_loopback_port_binding(0).is_err());
    }

    #[test]
    fn safe_symlink_removal_refuses_regular_dirs_and_files() {
        let dir = tempdir().unwrap();
        let regular_dir = dir.path().join("real_dir");
        let regular_file = dir.path().join("real_file.txt");
        std::fs::create_dir(&regular_dir).unwrap();
        std::fs::write(&regular_file, "important data").unwrap();

        assert!(assert_safe_symlink_removal(&regular_dir).is_err());
        assert!(assert_safe_symlink_removal(&regular_file).is_err());
        assert!(safe_remove_symlink(&regular_dir).is_err());
        assert!(safe_remove_symlink(&regular_file).is_err());
        assert!(regular_dir.exists());
        assert_eq!(
            std::fs::read_to_string(&regular_file).unwrap(),
            "important data"
        );
        assert!(!safe_remove_symlink(&dir.path().join("missing")).unwrap());
    }

    #[test]
    fn contained_workspace_blocks_traversal_root_and_outside_paths() {
        let root_dir = tempdir().unwrap();
        let other_dir = tempdir().unwrap();
        let child = root_dir.path().join("sandbox-a");
        std::fs::create_dir(&child).unwrap();

        assert!(assert_contained_workspace(&child, root_dir.path()).is_ok());
        assert!(
            assert_contained_workspace(&root_dir.path().join("new-sb"), root_dir.path()).is_ok()
        );
        assert!(assert_contained_workspace(root_dir.path(), root_dir.path()).is_err());
        assert!(
            assert_contained_workspace(&root_dir.path().join("../escape"), root_dir.path())
                .is_err()
        );
        assert!(assert_contained_workspace(other_dir.path(), root_dir.path()).is_err());
        let nested = child.join("sub");
        std::fs::create_dir(&nested).unwrap();
        assert!(assert_contained_workspace(&nested, root_dir.path()).is_err());
    }

    #[test]
    fn drive_type_classifier_blocks_remote() {
        assert_eq!(classify_windows_drive_type(3).unwrap(), DriveType::Fixed);
        assert_eq!(classify_windows_drive_type(2).unwrap(), DriveType::Other(2));
        assert!(classify_windows_drive_type(4).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_unc_path_is_blocked_as_remote() {
        assert!(validate_drive_fixed(Path::new(r"\\server\share\folder")).is_err());
        assert!(validate_drive_fixed(Path::new(r"\\wsl.localhost\Ubuntu\home")).is_err());
    }
}
