//! In-memory tar archive builder for uploading `src` directories directly
//! via the Docker Engine API (`upload_tar`), avoiding `docker cp` shelling.

use crate::error::Result;
use std::path::Path;
use tar::Builder;

/// Packs a local file or directory tree into an uncompressed in-memory tar archive.
///
/// Directories are archived by their contents (relative to `src`), matching
/// `docker cp <src>/. <container>:<workdir>`.
pub fn build_tar_from_path(src: &Path) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut builder = Builder::new(&mut buf);
        if src.is_dir() {
            append_dir_contents(&mut builder, src, Path::new(""))?;
        } else {
            let name = src.file_name().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Source path has no file name",
                )
            })?;
            builder.append_path_with_name(src, name)?;
        }
        builder.finish()?;
    }
    Ok(buf)
}

fn append_dir_contents<W: std::io::Write>(
    builder: &mut Builder<W>,
    abs_dir: &Path,
    rel_prefix: &Path,
) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(abs_dir)?.collect::<std::result::Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let rel_path = rel_prefix.join(&file_name);
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            builder.append_dir(&rel_path, &path)?;
            append_dir_contents(builder, &path, &rel_path)?;
        } else if meta.is_file() {
            builder.append_path_with_name(&path, &rel_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn builds_valid_tar_from_directory_tree() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("pkg");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("app.py"), "print('ok')\n").unwrap();
        std::fs::write(sub.join("mod.py"), "VALUE = 42\n").unwrap();

        let bytes = build_tar_from_path(dir.path()).unwrap();
        assert!(!bytes.is_empty());

        let mut archive = tar::Archive::new(bytes.as_slice());
        let mut files = std::collections::HashMap::new();
        for entry in archive.entries().unwrap() {
            let mut e = entry.unwrap();
            let path = e.path().unwrap().to_string_lossy().replace('\\', "/");
            if e.header().entry_type().is_file() {
                let mut content = String::new();
                e.read_to_string(&mut content).unwrap();
                files.insert(path, content);
            }
        }
        assert_eq!(
            files.get("app.py").map(String::as_str),
            Some("print('ok')\n")
        );
        assert_eq!(
            files.get("pkg/mod.py").map(String::as_str),
            Some("VALUE = 42\n")
        );
    }
}
