use std::cmp::Ordering;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use jiff::ZonedDateTime;

use crate::dir_size::DirSizeValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Directory,
    Image,
    Video,
    Audio,
    Archive,
    Pdf,
    Text,
    Binary,
}

impl FileKind {
    pub fn classify(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Directory;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());

        match ext.as_deref() {
            Some(
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "avif"
                | "pnm" | "pbm" | "pgm" | "ppm" | "qoi" | "tga",
            ) => Self::Image,
            Some(
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "flv" | "wmv" | "m4v" | "mpeg" | "mpg"
                | "ts" | "3gp" | "ogv",
            ) => Self::Video,
            Some("mp3" | "flac" | "ogg" | "wav" | "opus" | "m4a" | "aac" | "wma") => Self::Audio,
            Some(
                "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" | "deb" | "rpm"
                | "iso",
            ) => Self::Archive,
            Some("pdf") => Self::Pdf,
            Some(
                "exe" | "dll" | "so" | "dylib" | "o" | "a" | "bin" | "wasm" | "pyc" | "class"
                | "sqlite" | "db" | "ttf" | "otf" | "woff" | "woff2",
            ) => Self::Binary,
            _ => Self::Text,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Directory => "Directory",
            Self::Image => "Image",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Archive => "Archive",
            Self::Pdf => "PDF",
            Self::Text => "Text",
            Self::Binary => "Binary",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub symlink_target: Option<PathBuf>,
    pub size: u64,
    pub dir_size: Option<DirSizeValue>,
    pub modified: Option<SystemTime>,
    pub mode: u32,
    pub kind: FileKind,
}

impl FileEntry {
    pub fn from_path(path: PathBuf) -> Result<Self> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());

        let sym_meta = fs::symlink_metadata(&path)
            .with_context(|| format!("failed to read metadata for {}", path.display()))?;
        let is_symlink = sym_meta.file_type().is_symlink();
        let symlink_target = if is_symlink {
            fs::read_link(&path).ok()
        } else {
            None
        };

        // Follow symlink if valid to determine directory status and target size;
        // fall back to symlink metadata for broken links.
        let effective_meta = if is_symlink {
            fs::metadata(&path).unwrap_or(sym_meta)
        } else {
            sym_meta
        };

        let is_dir = effective_meta.is_dir();
        let size = effective_meta.len();
        let modified = effective_meta.modified().ok();
        let mode = effective_meta.permissions().mode();
        let kind = FileKind::classify(&path, is_dir);

        Ok(Self {
            path,
            name,
            is_dir,
            is_symlink,
            symlink_target,
            size,
            dir_size: None,
            modified,
            mode,
            kind,
        })
    }

    pub fn display_size(&self) -> String {
        if self.is_dir {
            self.dir_size
                .map(DirSizeValue::format)
                .unwrap_or_else(|| "<DIR>".to_string())
        } else {
            format_size(self.size)
        }
    }

    pub fn is_executable(&self) -> bool {
        !self.is_dir && !self.is_symlink && (self.mode & 0o111) != 0
    }

    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.')
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Name,
    Size,
    Modified,
    Extension,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Size,
            Self::Size => Self::Modified,
            Self::Modified => Self::Extension,
            Self::Extension => Self::Name,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "mtime",
            Self::Extension => "ext",
        }
    }
}

pub fn read_dir_entries(
    dir: &Path,
    show_hidden: bool,
    sort_mode: SortMode,
) -> Result<Vec<FileEntry>> {
    let read_dir =
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?;

    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else { continue };
        let path = entry.path();
        if let Ok(fe) = FileEntry::from_path(path) {
            if !show_hidden && fe.is_hidden() {
                continue;
            }
            entries.push(fe);
        }
    }

    sort_entries(&mut entries, sort_mode);
    Ok(entries)
}

pub fn sort_entries(entries: &mut [FileEntry], sort_mode: SortMode) {
    entries.sort_by(|a, b| {
        // Directories always precede files.
        match (a.is_dir, b.is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }

        let primary = match sort_mode {
            SortMode::Name => Ordering::Equal,
            SortMode::Size => b.size.cmp(&a.size),
            SortMode::Modified => b.modified.cmp(&a.modified),
            SortMode::Extension => {
                let ext_a = a
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let ext_b = b
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                ext_a.cmp(&ext_b)
            }
        };

        primary.then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    let mut unit_idx = 0;
    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }
    if size >= 100.0 {
        format!("{size:.0} {}", UNITS[unit_idx])
    } else {
        format!("{size:.1} {}", UNITS[unit_idx])
    }
}

pub fn format_permissions(mode: u32, is_dir: bool, is_symlink: bool) -> String {
    let mut out = String::with_capacity(10);
    out.push(if is_symlink {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    });
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    for (mask, ch) in bits {
        out.push(if mode & mask != 0 { ch } else { '-' });
    }
    out
}

pub fn format_time(time: Option<SystemTime>) -> String {
    let Some(t) = time else {
        return "-".to_string();
    };
    ZonedDateTime::try_from(t)
        .map(|dt| dt.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| "-".to_string())
}

pub fn abbreviate_home(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME") {
        let home_path = Path::new(&home);
        if let Ok(stripped) = path.strip_prefix(home_path) {
            if stripped.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn classifies_file_kinds() {
        assert_eq!(
            FileKind::classify(Path::new("foo"), true),
            FileKind::Directory
        );
        assert_eq!(
            FileKind::classify(Path::new("photo.PNG"), false),
            FileKind::Image
        );
        assert_eq!(
            FileKind::classify(Path::new("clip.mkv"), false),
            FileKind::Video
        );
        assert_eq!(
            FileKind::classify(Path::new("song.flac"), false),
            FileKind::Audio
        );
        assert_eq!(
            FileKind::classify(Path::new("bundle.tar.gz"), false),
            FileKind::Archive
        );
        assert_eq!(
            FileKind::classify(Path::new("main.rs"), false),
            FileKind::Text
        );
        assert_eq!(
            FileKind::classify(Path::new("Makefile"), false),
            FileKind::Text
        );
        assert_eq!(
            FileKind::classify(Path::new("app.wasm"), false),
            FileKind::Binary
        );
    }

    #[test]
    fn reads_filters_and_sorts_entries() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("z_dir")).unwrap();
        fs::create_dir(dir.path().join("a_dir")).unwrap();
        File::create(dir.path().join(".secret")).unwrap();

        let mut small = File::create(dir.path().join("b_small.txt")).unwrap();
        small.write_all(b"hi").unwrap();
        let mut large = File::create(dir.path().join("a_large.rs")).unwrap();
        large.write_all(&vec![b'x'; 2048]).unwrap();

        let hidden_off = read_dir_entries(dir.path(), false, SortMode::Name).unwrap();
        let names: Vec<_> = hidden_off.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a_dir", "z_dir", "a_large.rs", "b_small.txt"]);

        let hidden_on = read_dir_entries(dir.path(), true, SortMode::Name).unwrap();
        assert!(hidden_on.iter().any(|e| e.name == ".secret"));

        let by_size = read_dir_entries(dir.path(), false, SortMode::Size).unwrap();
        let file_names: Vec<_> = by_size
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(file_names, vec!["a_large.rs", "b_small.txt"]);

        let by_ext = read_dir_entries(dir.path(), false, SortMode::Extension).unwrap();
        let ext_names: Vec<_> = by_ext
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(ext_names, vec!["a_large.rs", "b_small.txt"]);
    }

    #[test]
    fn formats_local_timestamps_to_the_minute() {
        assert_eq!(format_time(None), "-");
        let timestamp = format_time(Some(SystemTime::UNIX_EPOCH));
        assert_eq!(timestamp.len(), 16);
        assert_eq!(&timestamp[10..11], " ");
        assert_eq!(&timestamp[13..14], ":");
    }

    #[test]
    fn formats_size_and_permissions() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(format_permissions(0o755, true, false), "drwxr-xr-x");
        assert_eq!(format_permissions(0o644, false, false), "-rw-r--r--");
        assert_eq!(format_permissions(0o777, false, true), "lrwxrwxrwx");
    }
}
