use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub enum Clipboard {
    Copy(Vec<PathBuf>),
    Cut(Vec<PathBuf>),
}

impl Clipboard {
    pub fn len(&self) -> usize {
        match self {
            Self::Copy(v) | Self::Cut(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, path: &Path) -> bool {
        match self {
            Self::Copy(v) | Self::Cut(v) => v.iter().any(|p| p == path),
        }
    }

    pub fn is_cut(&self) -> bool {
        matches!(self, Self::Cut(_))
    }
}

pub fn unique_dest_path(dest_dir: &Path, name: &OsStr) -> PathBuf {
    let candidate = dest_dir.join(name);
    if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }

    let name_str = name.to_string_lossy();
    let (stem, ext) = split_stem_ext(&name_str);

    for idx in 1..10_000 {
        let numbered = match ext {
            Some(e) => format!("{stem} ({idx}).{e}"),
            None => format!("{stem} ({idx})"),
        };
        let next = dest_dir.join(numbered);
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }

    dest_dir.join(format!("{name_str}.copy"))
}

fn split_stem_ext(name: &str) -> (&str, Option<&str>) {
    if let Some(dot) = name.rfind('.') {
        // Treat leading dot (e.g. ".gitignore") as having no extension.
        if dot > 0 && dot < name.len() - 1 {
            return (&name[..dot], Some(&name[dot + 1..]));
        }
    }
    (name, None)
}

fn is_descendant_or_same(src: &Path, dest: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return false;
    };
    let Ok(canon_dest) = fs::canonicalize(dest) else {
        return false;
    };
    canon_dest == canon_src || canon_dest.starts_with(&canon_src)
}

pub fn copy_path_recursive(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("failed to inspect {}", src.display()))?;

    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)
            .with_context(|| format!("failed to read symlink {}", src.display()))?;
        symlink(&target, dst)
            .with_context(|| format!("failed to create symlink {}", dst.display()))?;
        return Ok(());
    }

    if meta.is_dir() {
        fs::create_dir_all(dst)
            .with_context(|| format!("failed to create directory {}", dst.display()))?;
        for entry in
            fs::read_dir(src).with_context(|| format!("failed to read {}", src.display()))?
        {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_path_recursive(&child_src, &child_dst)?;
        }
        return Ok(());
    }

    fs::copy(src, dst)
        .with_context(|| format!("failed to copy {} to {}", src.display(), dst.display()))?;
    Ok(())
}

pub fn remove_path(target: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(target)
        .with_context(|| format!("failed to inspect {}", target.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        fs::remove_file(target)
            .with_context(|| format!("failed to remove {}", target.display()))?;
    } else {
        fs::remove_dir_all(target)
            .with_context(|| format!("failed to remove directory {}", target.display()))?;
    }
    Ok(())
}

pub fn copy_entries(sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
    let mut count = 0;
    for src in sources {
        if src.is_dir() && is_descendant_or_same(src, dest_dir) {
            bail!("cannot copy directory '{}' into itself", src.display());
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = unique_dest_path(dest_dir, name);
        copy_path_recursive(src, &dst)?;
        count += 1;
    }
    Ok(count)
}

pub fn move_entries(sources: &[PathBuf], dest_dir: &Path) -> Result<usize> {
    let mut count = 0;
    for src in sources {
        if src.parent() == Some(dest_dir) {
            continue;
        }
        if src.is_dir() && is_descendant_or_same(src, dest_dir) {
            bail!("cannot move directory '{}' into itself", src.display());
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = unique_dest_path(dest_dir, name);
        match fs::rename(src, &dst) {
            Ok(()) => {}
            Err(err) if err.raw_os_error() == Some(18) => {
                // EXDEV: cross-filesystem move fallback.
                copy_path_recursive(src, &dst)?;
                remove_path(src)?;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to move {} to {}", src.display(), dst.display())
                });
            }
        }
        count += 1;
    }
    Ok(count)
}

pub fn delete_entries(targets: &[PathBuf]) -> Result<usize> {
    let mut count = 0;
    for target in targets {
        remove_path(target)?;
        count += 1;
    }
    Ok(count)
}

fn validate_entry_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("name cannot be empty");
    }
    if trimmed == "." || trimmed == ".." {
        bail!("invalid name '{trimmed}'");
    }
    if trimmed.contains('/') || trimmed.contains('\0') {
        bail!("name cannot contain path separators");
    }
    Ok(trimmed)
}

pub fn rename_entry(src: &Path, new_name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(new_name)?;
    let parent = src.parent().context("cannot rename root path")?;
    let dst = parent.join(valid);
    if dst == src {
        return Ok(dst);
    }
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    fs::rename(src, &dst)
        .with_context(|| format!("failed to rename {} to {}", src.display(), dst.display()))?;
    Ok(dst)
}

pub fn create_file(dir: &Path, name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(name)?;
    let dst = dir.join(valid);
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    fs::File::create(&dst).with_context(|| format!("failed to create file {}", dst.display()))?;
    Ok(dst)
}

pub fn create_dir(dir: &Path, name: &str) -> Result<PathBuf> {
    let valid = validate_entry_name(name)?;
    let dst = dir.join(valid);
    if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
        bail!("'{}' already exists", valid);
    }
    fs::create_dir(&dst)
        .with_context(|| format!("failed to create directory {}", dst.display()))?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn copy_handles_files_dirs_and_collisions() {
        let root = TempDir::new().unwrap();
        let src_file = root.path().join("hello.txt");
        fs::write(&src_file, "world").unwrap();

        // Copy into same directory triggers collision renaming.
        let count = copy_entries(std::slice::from_ref(&src_file), root.path()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            fs::read_to_string(root.path().join("hello (1).txt")).unwrap(),
            "world"
        );

        // Copy recursive directory into destination.
        let nested = root.path().join("folder/sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("a.txt"), "nested").unwrap();
        let dest = root.path().join("dest");
        fs::create_dir(&dest).unwrap();

        copy_entries(&[root.path().join("folder")], &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("folder/sub/a.txt")).unwrap(),
            "nested"
        );

        // Copying a directory into itself must error.
        assert!(copy_entries(&[root.path().join("folder")], &nested).is_err());
    }

    #[test]
    fn move_rename_create_and_delete_work() {
        let root = TempDir::new().unwrap();
        let created = create_file(root.path(), "note.md").unwrap();
        assert!(created.exists());

        let renamed = rename_entry(&created, "notes.md").unwrap();
        assert!(!created.exists());
        assert!(renamed.exists());

        let sub = create_dir(root.path(), "sub").unwrap();
        move_entries(&[renamed], &sub).unwrap();
        let moved = sub.join("notes.md");
        assert!(moved.exists());

        assert!(rename_entry(&moved, "bad/name").is_err());
        assert!(create_file(&sub, "notes.md").is_err());

        delete_entries(std::slice::from_ref(&sub)).unwrap();
        assert!(!sub.exists());
    }
}
