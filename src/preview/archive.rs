use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use tar::Archive;
use zip::ZipArchive;

const MAX_ARCHIVE_ENTRIES: usize = 200;

#[derive(Debug, Clone)]
pub struct ArchiveItem {
    pub name: String,
    pub size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct ArchivePreview {
    pub format: String,
    pub total_entries: usize,
    pub entries: Vec<ArchiveItem>,
    pub truncated: bool,
}

pub fn load_archive_preview(path: &Path) -> Result<ArchivePreview> {
    let lower_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if lower_name.ends_with(".zip") {
        return read_zip(path);
    }
    if lower_name.ends_with(".tar") {
        return read_tar(path);
    }
    if lower_name.ends_with(".tar.gz") || lower_name.ends_with(".tgz") {
        return read_tar_gz(path);
    }
    if lower_name.ends_with(".tar.bz2")
        || lower_name.ends_with(".tbz2")
        || lower_name.ends_with(".tar.xz")
        || lower_name.ends_with(".txz")
        || lower_name.ends_with(".tar.zst")
        || lower_name.ends_with(".tzst")
    {
        return read_tar_cli(path);
    }

    bail!("archive listing not supported for '{}'", lower_name)
}

fn read_zip(path: &Path) -> Result<ArchivePreview> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("invalid ZIP archive {}", path.display()))?;

    let total_entries = archive.len();
    let truncated = total_entries > MAX_ARCHIVE_ENTRIES;
    let mut entries = Vec::with_capacity(total_entries.min(MAX_ARCHIVE_ENTRIES));

    for idx in 0..total_entries.min(MAX_ARCHIVE_ENTRIES) {
        if let Ok(item) = archive.by_index(idx) {
            entries.push(ArchiveItem {
                name: item
                    .name()
                    .map(|n| n.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(item.name_raw()).into_owned()),
                size: (!item.is_dir()).then_some(item.size()),
                is_dir: item.is_dir(),
            });
        }
    }

    Ok(ArchivePreview {
        format: "ZIP".to_string(),
        total_entries,
        entries,
        truncated,
    })
}

fn read_tar(path: &Path) -> Result<ArchivePreview> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    read_tar_reader(Archive::new(file), "TAR")
}

fn read_tar_gz(path: &Path) -> Result<ArchivePreview> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let decoder = GzDecoder::new(file);
    read_tar_reader(Archive::new(decoder), "TAR.GZ")
}

fn read_tar_reader<R: std::io::Read>(
    mut archive: Archive<R>,
    format: &str,
) -> Result<ArchivePreview> {
    let mut entries = Vec::new();
    let mut total_entries = 0usize;
    let mut truncated = false;

    for entry in archive.entries().context("failed to read TAR entries")? {
        let Ok(entry) = entry else { continue };
        total_entries += 1;
        if entries.len() < MAX_ARCHIVE_ENTRIES {
            let name = entry
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "<invalid utf-8>".to_string());
            let is_dir = entry.header().entry_type().is_dir();
            let size = (!is_dir).then(|| entry.size());
            entries.push(ArchiveItem { name, size, is_dir });
        } else {
            truncated = true;
        }
    }

    Ok(ArchivePreview {
        format: format.to_string(),
        total_entries,
        entries,
        truncated,
    })
}

fn read_tar_cli(path: &Path) -> Result<ArchivePreview> {
    let output = Command::new("tar")
        .arg("-tf")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("tar command unavailable")?;

    if !output.status.success() {
        bail!("tar exited with status {}", output.status);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    let mut total_entries = 0usize;
    let mut truncated = false;

    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        total_entries += 1;
        if entries.len() < MAX_ARCHIVE_ENTRIES {
            let is_dir = line.ends_with('/');
            entries.push(ArchiveItem {
                name: line.to_string(),
                size: None,
                is_dir,
            });
        } else {
            truncated = true;
        }
    }

    Ok(ArchivePreview {
        format: "TAR".to_string(),
        total_entries,
        entries,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    #[test]
    fn lists_zip_archive_entries() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bundle.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file("hello.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hello world").unwrap();
            writer
                .add_directory("subdir/", SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }

        let preview = load_archive_preview(&zip_path).unwrap();
        assert_eq!(preview.format, "ZIP");
        assert_eq!(preview.total_entries, 2);
        assert!(!preview.truncated);
        assert_eq!(preview.entries[0].name, "hello.txt");
        assert_eq!(preview.entries[0].size, Some(11));
        assert!(preview.entries[1].is_dir);
    }

    #[test]
    fn lists_tar_gz_archive_entries() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("note.txt");
        std::fs::write(&src, "archive body").unwrap();

        let tar_gz_path = dir.path().join("pack.tar.gz");
        {
            let file = File::create(&tar_gz_path).unwrap();
            let enc = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder
                .append_path_with_name(&src, "docs/note.txt")
                .unwrap();
            builder.finish().unwrap();
        }

        let preview = load_archive_preview(&tar_gz_path).unwrap();
        assert_eq!(preview.format, "TAR.GZ");
        assert_eq!(preview.total_entries, 1);
        assert_eq!(preview.entries[0].name, "docs/note.txt");
        assert_eq!(preview.entries[0].size, Some(12));
    }
}
