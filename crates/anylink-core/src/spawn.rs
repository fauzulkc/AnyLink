//! The single child-process gate for AnyLink.
//!
//! - **Marked:** every child carries `ANYLINK_CHILD=1`. For `wsl` / `wsl.exe`,
//!   `WSLENV` forwards `ANYLINK_CHILD/u` while preserving existing entries.
//! - **Quiet:** sets `CREATE_NO_WINDOW` on Windows so background helpers never flash consoles.
//!
//! A structural test (`every_child_process_uses_spawn_helper`) scans all workspace crates
//! and fails if any product source file invokes `Command::new` directly.

use std::ffi::OsStr;
use std::process::Command;

/// Environment marker propagated to every spawned child process.
pub const MARKER: &str = "ANYLINK_CHILD";

/// Win32 `CREATE_NO_WINDOW` flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Constructs a `std::process::Command` marked with `ANYLINK_CHILD=1`, forwarding
/// `WSLENV` for `wsl.exe`, and hiding console windows on Windows.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let mut cmd = Command::new(program);
    cmd.env(MARKER, "1");
    if is_wsl(program) {
        cmd.env(
            "WSLENV",
            merge_wslenv(std::env::var("WSLENV").ok().as_deref()),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = CREATE_NO_WINDOW;
    cmd
}

/// Constructs a `tokio::process::Command` marked with `ANYLINK_CHILD=1`, forwarding
/// `WSLENV` for `wsl.exe`, and hiding console windows on Windows.
pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let program = program.as_ref();
    let mut cmd = tokio::process::Command::new(program);
    cmd.env(MARKER, "1");
    if is_wsl(program) {
        cmd.env(
            "WSLENV",
            merge_wslenv(std::env::var("WSLENV").ok().as_deref()),
        );
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Returns `true` if `program` refers to `wsl` or `wsl.exe`.
pub fn is_wsl(program: &OsStr) -> bool {
    let p = program
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    let name = p.rsplit('\\').next().unwrap_or(&p);
    name == "wsl.exe" || name == "wsl"
}

/// Merges `ANYLINK_CHILD/u` into an existing `WSLENV` value without duplicating it.
pub fn merge_wslenv(existing: Option<&str>) -> String {
    let entry = format!("{MARKER}/u");
    match existing.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) if e.split(':').any(|x| x.split('/').next() == Some(MARKER)) => e.to_string(),
        Some(e) => format!("{e}:{entry}"),
        None => entry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_and_wslenv_forwarding() {
        let c = command("git");
        assert!(
            c.get_envs()
                .any(|(k, v)| k == MARKER && v == Some(OsStr::new("1")))
        );
        assert!(!c.get_envs().any(|(k, _)| k == "WSLENV"));

        let w = command(r"C:\Windows\System32\wsl.exe");
        assert!(w.get_envs().any(|(k, v)| {
            k == "WSLENV" && v.is_some_and(|v| v.to_string_lossy().contains("ANYLINK_CHILD/u"))
        }));

        let tw = tokio_command("wsl");
        assert!(
            tw.as_std()
                .get_envs()
                .any(|(k, v)| k == MARKER && v == Some(OsStr::new("1")))
        );
        assert!(tw.as_std().get_envs().any(|(k, v)| {
            k == "WSLENV" && v.is_some_and(|v| v.to_string_lossy().contains("ANYLINK_CHILD/u"))
        }));

        assert_eq!(merge_wslenv(None), "ANYLINK_CHILD/u");
        assert_eq!(
            merge_wslenv(Some("USERPROFILE/p")),
            "USERPROFILE/p:ANYLINK_CHILD/u"
        );
        assert_eq!(
            merge_wslenv(Some("ANYLINK_CHILD/u:FOO")),
            "ANYLINK_CHILD/u:FOO"
        );
    }

    #[cfg(windows)]
    #[test]
    fn marker_reaches_windows_child_process() {
        let out = command("cmd")
            .args(["/C", "echo", "%ANYLINK_CHILD%"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
    }

    /// Structural gate: every child process started in product code across `crates/*/src/**/*.rs`
    /// MUST go through `anylink_core::spawn::{command, tokio_command}`.
    #[test]
    fn every_child_process_uses_spawn_helper() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let crates_dir = root.join("crates");
        let mut offenders = Vec::new();
        let mut scanned = 0usize;

        let mut stack = vec![crates_dir];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    if name != "target" {
                        stack.push(path);
                    }
                    continue;
                }
                if !name.ends_with(".rs") {
                    continue;
                }
                let norm = path.to_string_lossy().replace('\\', "/");
                if norm.ends_with("anylink-core/src/spawn.rs") {
                    continue;
                }
                // Only scan `src/` files inside each crate
                if !norm.contains("/src/") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                scanned += 1;
                let product = strip_test_sections(&text);
                let needle = ["Command", "::new("].concat();
                for (idx, line) in product.lines().enumerate() {
                    let trimmed = line.trim_start();
                    if trimmed.starts_with("//") {
                        continue;
                    }
                    if line.contains(&needle) {
                        offenders.push(format!(
                            "{}:{}: {}",
                            path.strip_prefix(&root).unwrap_or(&path).display(),
                            idx + 1,
                            trimmed
                        ));
                    }
                }
            }
        }

        assert!(
            scanned >= 5,
            "expected to scan workspace crate sources (got {scanned})"
        );
        assert!(
            offenders.is_empty(),
            "Use anylink_core::spawn::command / tokio_command instead of Command::new:\n{}",
            offenders.join("\n")
        );
    }

    fn strip_test_sections(text: &str) -> &str {
        let cuts = [
            text.find("#[cfg(test)]"),
            text.find("mod tests"),
            text.find("mod testing"),
        ];
        cuts.into_iter()
            .flatten()
            .min()
            .map(|i| &text[..i])
            .unwrap_or(text)
    }
}
